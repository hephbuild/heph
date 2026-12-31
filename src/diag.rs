//! On-demand in-flight state for diagnosing hangs. Always installed.
//!
//! When a run hangs in a locked-down CI container, no external tool works:
//! ptrace is denied (no gdb/perf/`gcore`), and the root fs is read-only (kernel
//! core dumps are dropped). `--pprof-cpu` only samples a run that was started
//! with it, and nobody passes it to a run they do not expect to hang. So the
//! process has to report on itself.
//!
//! To dump a stuck process, send it `SIGQUIT`. At the terminal that is
//! `Ctrl-\\`, and it needs no flag:
//! ```sh
//! kill -QUIT <pid>          # or just press Ctrl-\\
//! cat <home>/diag/dump-<pid>.txt
//! ```
//! `<home>` is the resolved heph home (`.heph` under the workspace root by
//! default). A process that is still loading the config has no resolved home yet.
//! It writes to `<temp dir>/heph-diag-<uid>/dump-<pid>.txt` instead. The warning
//! it logs names the path in both cases.
//!
//! `SIGQUIT` follows the Go/JVM convention. `SIGUSR1` makes a thread dump its
//! own stack ([`DUMP_SIGNAL`]), and `SIGUSR2` belongs to the pprof sampler. The
//! handler sets one atomic and returns. The sweeper thread does the work, and
//! the process keeps running.
//!
//! # What the dump contains, and why backtraces are opt-in
//!
//! By default, the dump holds the **in-flight report**: every memoized
//! computation that is open, how long it has been open, and what it waits on.
//! This part names the stuck work. [`write_inventory`] produces it on an
//! ordinary thread, where allocating and locking are safe. See
//! [`inventory_report`].
//!
//! With `--diag-backtrace`, the dump also holds the stack of every thread. Each
//! stack is captured *inside a signal handler* ([`on_dump_signal`]). It calls
//! `Backtrace::force_capture`, the DWARF unwinder, which takes libgcc's global
//! `object_mutex` and re-enters `dl_iterate_phdr`. Then it calls `format!`,
//! which allocates. Neither is async-signal-safe.
//!
//! This can deadlock the process. The engine allocates and frees all the time (a
//! real run spent ~11% of its CPU in drop glue alone), so at any instant some
//! worker is very likely inside `malloc`. When the signal interrupts that
//! thread, the handler re-enters the allocator, waits for the arena lock that
//! its own thread holds, and never returns. Every other thread then blocks on
//! the same lock, and the process freezes with all threads at 0% CPU.
//!
//! Signalling one thread at a time does not prevent this, and neither do
//! [`MAX_THREADS`] and [`THREAD_GAP`]: *one* thread interrupted in the wrong
//! place is enough. `--pprof-cpu` avoids the problem because it walks frame
//! pointers instead of calling the unwinder. The same change here would make
//! the backtraces safe. Without it, they stay behind a flag that says what they
//! cost.
//!
//! Backtraces resolve to function names only when the binary keeps its symbol
//! table (the `debug` release flavour; the stripped `std` one yields addresses).

use std::backtrace::Backtrace;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Once};
use tracing::warn;

use crate::tui::session::SessionSlot;

/// File descriptor the handler appends dumps to. It is `-1` until [`sweep`] opens
/// the first dump.
static DIAG_FD: AtomicI32 = AtomicI32::new(-1);

/// Whether this run also dumps per-thread backtraces. [`install`] sets it from
/// `--diag-backtrace`, and [`sweep`] reads it. The module docs say why the
/// backtraces can deadlock the process and the in-flight report cannot.
static BACKTRACES: AtomicBool = AtomicBool::new(false);

/// Install the `SIGQUIT` → dump handler. Called unconditionally at startup.
///
/// The handler is not opt-in, because nobody passes a diagnostic flag to a run
/// they do not expect to hang. Without the handler, `SIGQUIT` *terminates* the
/// process, so asking for a dump would kill the build. The cost is one
/// `signal(2)`.
///
/// `backtraces` changes only what the dump contains: `SIGQUIT` always writes the
/// in-flight report, which is safe to produce.
///
/// `session` is the session of this process. Once a run has opened it, the
/// sweeper answers the in-flight requests of its viewers.
pub fn install(backtraces: bool, session: Arc<SessionSlot>) {
    BACKTRACES.store(backtraces, Ordering::Relaxed);
    let handler = on_sigquit as extern "C" fn(libc::c_int);
    // SAFETY: the handler only stores to an `AtomicBool` (async-signal-safe);
    // installed once at startup before the runtime matters.
    unsafe {
        libc::signal(libc::SIGQUIT, handler as libc::sighandler_t);
    }
    spawn_sweeper(session);
}

/// Set by the `SIGQUIT` handler, polled by the sweeper thread.
static DUMP_REQUESTED: AtomicBool = AtomicBool::new(false);

/// `SIGQUIT` handler: request a dump and return. Stores to one atomic, so it is
/// async-signal-safe. The process keeps running, where the default `SIGQUIT`
/// action would terminate it.
extern "C" fn on_sigquit(_sig: libc::c_int) {
    // While an entrypoint holds the terminal, a `Ctrl-\` (or a QUIT sent to
    // heph) is meant for the tool, and heph itself acts on no signal.
    if hcore::shutdown::is_transparent() {
        return;
    }
    DUMP_REQUESTED.store(true, Ordering::Relaxed);
}

/// The directory dumps go to, once the engine has resolved its home.
static DUMP_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Send dumps to `<home>/diag` of the resolved home, beside the stall log and the
/// in-flight report.
///
/// Called once the home is known. Before that, [`dump_dir`] returns
/// [`fallback_dump_dir`], under the system temp dir, because a hang during
/// startup must also produce a dump that can be found.
pub fn set_dump_dir(home: &hengine::engine::HomeDir) {
    drop(DUMP_DIR.set(home.join("diag")));
}

/// Where dumps go before [`set_dump_dir`] has run: `<temp dir>/heph-diag-<uid>`.
///
/// Absolute and independent of the cwd. There is one per uid. The temp dir is
/// shared, so the directory is created `0700` and then *checked*
/// ([`ensure_private_dir`]). If another user created it first, if it is a
/// symlink, or if it has group/other access, no dump is written: someone else
/// could read or redirect it. Dump files are also opened `O_NOFOLLOW`.
///
/// `heph tool gc` does not clean it, because it is outside every workspace.
fn fallback_dump_dir() -> std::path::PathBuf {
    // SAFETY: `getuid` cannot fail and has no preconditions.
    let uid = unsafe { libc::getuid() };
    absolute(&std::env::temp_dir().join(format!("heph-diag-{uid}")))
}

/// Make `path` absolute without touching the filesystem.
///
/// `std::path::absolute` rather than `canonicalize`: the directory does not
/// exist yet on the first dump, and `canonicalize` fails on a path that does not
/// exist. The reader only needs a path to paste, so symlinks can stay.
fn absolute(path: &std::path::Path) -> std::path::PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

fn dump_dir() -> std::path::PathBuf {
    DUMP_DIR.get().cloned().unwrap_or_else(fallback_dump_dir)
}

/// The path of a dump: in the home of the workspace once it is resolved (so
/// `heph tool gc` can clean it), under the temp dir before that.
///
/// **Absolute**, because someone who reads the path in a log later cannot know
/// the cwd of the process, which may be gone by then.
fn dump_path() -> std::path::PathBuf {
    dump_dir().join(format!("dump-{}.txt", std::process::id()))
}

/// Poll for a requested dump and perform the sweep off the signal handler.
///
/// The sweep must not run *in* the handler: it opens files, allocates, and takes
/// locks. On a plain thread, the in-flight report cannot cause the deadlock that
/// keeps `--diag-backtrace` behind a flag (module docs).
fn spawn_sweeper(session: Arc<SessionSlot>) {
    // `main` calls `install` once. A second call starts no sweeper, so its
    // session is ignored.
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        drop(
            std::thread::Builder::new()
                .name("heph-diag-sweeper".to_string())
                .spawn(move || {
                    loop {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                        // A request that raced the handover is dropped too:
                        // the dump's `warn!` would land in the tool's output.
                        if DUMP_REQUESTED.swap(false, Ordering::Relaxed)
                            && !hcore::shutdown::is_transparent()
                        {
                            sweep(&dump_path());
                        }
                        if let Some(dir) = session.dir()
                            && answer_inflight_request(&dir, || {
                                inventory_report(&hcore::hmemoizer::capture_report())
                            })
                        {
                            session.record_inflight_written();
                        }
                    }
                }),
        );
    });
}

/// Answer a session viewer's `heph session inflight`.
///
/// A viewer never signals a process. It creates `inflight.request` in the session
/// directory. This function checks for that file, with one `stat` per sweeper
/// tick. It writes the in-flight report of a `SIGQUIT` dump to `inflight.txt`
/// (temp + rename) and removes the request. It returns `true` when it answered a
/// request: the caller then records `InflightWritten`, which tells the viewer.
fn answer_inflight_request(dir: &std::path::Path, render: impl FnOnce() -> String) -> bool {
    use crate::tui::session::files;
    let request = dir.join(files::INFLIGHT_REQUEST);
    if !request.exists() {
        return false;
    }
    let written = crate::tui::session::recorder::write_bytes_atomically(
        dir,
        files::INFLIGHT_REPORT,
        render().as_bytes(),
    );
    // Removed whatever happened: a request that cannot be answered must not
    // be retried every 200ms for the rest of the run.
    if let Err(e) = std::fs::remove_file(&request) {
        tracing::debug!(error = %e, "cannot remove the in-flight request");
    }
    match written {
        Ok(()) => true,
        Err(e) => {
            tracing::debug!(error = %e, "cannot write the in-flight report for a session viewer");
            false
        }
    }
}

/// Max threads dumped in one sweep. Each dump is an unwind that takes the
/// unwinder lock, so a process with many hundreds of threads would spend a long
/// time on it.
const MAX_THREADS: usize = 256;

/// Pause between signalling successive threads.
const THREAD_GAP: std::time::Duration = std::time::Duration::from_millis(2);

/// Write a dump to `path`.
///
/// The path is a parameter because [`dump_path`] reads a process-global
/// `OnceLock`. A test that set the global to get its own file would also change
/// where every other test in the binary sends its dumps.
fn sweep(path: &std::path::Path) {
    let fd = match open_dump(path) {
        Ok(fd) => fd,
        Err(error) => {
            warn!(path = %path.display(), %error, "Cannot write thread dump");
            return;
        }
    };
    DIAG_FD.store(fd, Ordering::Relaxed);

    // Opt-in, and *before* the inventory. The backtraces can deadlock the process
    // (module docs). If they do, the file still shows how far the sweep got.
    let n = if BACKTRACES.load(Ordering::Relaxed) && install_dump_handler() {
        sweep_threads()
    } else {
        0
    };
    write_inventory(fd);
    // `warn!`, not `info!`: someone who pressed `Ctrl-\` on a frozen build needs to
    // know where the dump is. At `info!` the line is lost among the ordinary build
    // output.
    //
    // The message names the flag because a reader who needed stacks and got none
    // has no other way to learn that they are available.
    if n == 0 {
        warn!(
            path = %path.display(),
            "Wrote in-flight report (no thread backtraces; pass --diag-backtrace to add them, \
             at the risk of deadlocking the process)"
        );
    } else {
        warn!(threads = n, path = %path.display(), "Wrote thread backtraces and in-flight report");
    }
}

/// Create the dump's directory and open the dump for writing.
///
/// The [`fallback_dump_dir`] is in the shared temp dir, so it must be private to
/// this user: see [`ensure_private_dir`]. Under the resolved home, the directory
/// is created with default permissions, like the stall log beside it. Only the
/// last directory of the fallback is made `0700`, never a parent: a new `<home>`
/// created here must not become private.
///
/// `O_NOFOLLOW`: never write a dump through a symlink that someone else created.
fn open_dump(path: &std::path::Path) -> Result<libc::c_int, String> {
    if let Some(dir) = path.parent() {
        if dir == fallback_dump_dir() {
            ensure_private_dir(dir)?;
        } else {
            std::fs::create_dir_all(dir).map_err(|e| format!("creating {}: {e}", dir.display()))?;
        }
    }
    let cpath = CString::new(path.as_os_str().as_bytes())
        .map_err(|e| format!("dump path {}: {e}", path.display()))?;
    // SAFETY: opening a file by C path; the fd is stored for the handler.
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC | libc::O_APPEND | libc::O_NOFOLLOW,
            0o644,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(fd)
}

/// Create `dir` (its parents with default permissions, `dir` itself `0700`)
/// and check that what is there now is a real directory, owned by this user,
/// with no group/other access.
///
/// The check is what makes it safe, not the creation. In a shared temp dir,
/// another user can create the directory first (with any mode) or put a symlink
/// there, and `mkdir` on an existing path changes nothing.
fn ensure_private_dir(dir: &std::path::Path) -> Result<(), String> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("creating {}: {e}", parent.display()))?;
    }
    match std::fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("creating {}: {e}", dir.display())),
    }
    let md =
        std::fs::symlink_metadata(dir).map_err(|e| format!("inspecting {}: {e}", dir.display()))?;
    if !md.file_type().is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    // SAFETY: `getuid` cannot fail and has no preconditions.
    let uid = unsafe { libc::getuid() };
    if md.uid() != uid {
        return Err(format!(
            "{} is owned by uid {}, not {uid}",
            dir.display(),
            md.uid()
        ));
    }
    if md.mode() & 0o077 != 0 {
        return Err(format!(
            "{} has mode {:o}; it must not be accessible to group or others",
            dir.display(),
            md.mode() & 0o777
        ));
    }
    Ok(())
}

/// Render the state of the parked futures, which the dump holds after the thread
/// backtraces.
///
/// Thread backtraces say what each *thread* does, but the work of this engine is
/// in futures parked on the heap. In a stuck build, every worker is idle in
/// `futex_wait` and every blocking-pool thread waits on an empty queue. No frame
/// names the thousands of awaits that are stuck. After a lost wake-up, this
/// report is the only part of the dump that shows the problem.
///
/// Runs on the sweeper thread, after every signalled thread has written its
/// frames. It never runs inside the signal handler, and never takes a blocking
/// lock (see `hmemoizer::inventory`).
///
/// The caller takes the snapshot, so it decides when. A test can also give one
/// snapshot to this and to the watchdog's renderer, and compare the two.
fn inventory_report(snapshot: &hcore::hmemoizer::ReportSnapshot) -> String {
    // The stall watchdog writes its companion file with the same renderer, so the
    // two texts are identical. There is no size cap: the report is read once, on a
    // build that has already failed.
    format!("\n{}", hcore::hmemoizer::render_report(snapshot))
}

fn write_inventory(fd: libc::c_int) {
    let text = inventory_report(&hcore::hmemoizer::capture_report());
    let bytes = text.as_bytes();
    // SAFETY: appending an owned, initialised byte buffer to the diag fd.
    unsafe {
        libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
    }
}

/// Signal used to make each thread dump itself. `SIGUSR1` is free here:
/// `SIGUSR2` belongs to the pprof sampler, and `SIGQUIT` is the trigger.
const DUMP_SIGNAL: libc::c_int = libc::SIGUSR1;

/// Signal every thread of this process in turn, pausing between each so no two
/// are inside the unwinder at once.
#[cfg(target_os = "linux")]
fn sweep_threads() -> usize {
    let pid = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return 0;
    };
    let mut n = 0;
    for entry in entries.flatten().take(MAX_THREADS) {
        let Ok(tid) = entry.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        // SAFETY: `tgkill` on our own process group with a handler installed.
        // `SYS_tgkill` rather than a hardcoded number: it is 234 on x86_64 but
        // 131 on aarch64, and a wrong number silently calls something else.
        unsafe {
            libc::syscall(libc::SYS_tgkill, pid as i32, tid, DUMP_SIGNAL);
        }
        n += 1;
        std::thread::sleep(THREAD_GAP);
    }
    n
}

/// macOS has no `tgkill`, so this uses the Mach API.
///
/// `task_threads` returns a port for every thread in the task, and
/// `pthread_from_mach_thread_np` converts each to the `pthread_t` that
/// `pthread_kill` needs. Mach allocates the port array, and the caller must free
/// it with `vm_deallocate`. The pause between threads and the cap are the same as
/// on Linux, for the same reason: no two threads inside the unwinder at once.
#[cfg(target_os = "macos")]
fn sweep_threads() -> usize {
    let mut ports: mach2::mach_types::thread_act_array_t = std::ptr::null_mut();
    let mut count: mach2::message::mach_msg_type_number_t = 0;

    // SAFETY: names our own task.
    let task = unsafe { mach2::traps::mach_task_self() };
    // SAFETY: `ports`/`count` are valid out-params; `task_threads` fills them.
    let kr = unsafe { mach2::task::task_threads(task, &mut ports, &mut count) };
    if kr != 0 || ports.is_null() {
        warn!(kern_return = kr, "Cannot enumerate threads for the dump");
        return 0;
    }

    // SAFETY: `ports` points to `count` thread ports owned by us until the
    // `vm_deallocate` below.
    let list = unsafe { std::slice::from_raw_parts(ports, count as usize) };
    let mut n = 0;
    for &port in list.iter().take(MAX_THREADS) {
        // SAFETY: `port` came from `task_threads`; a port that no longer names a
        // live thread yields a null `pthread_t`, which we skip rather than
        // signal.
        let pt = unsafe { libc::pthread_from_mach_thread_np(port) };
        // `pthread_t` is an opaque integer here; 0 means the port no longer
        // names a live thread.
        if pt == 0 {
            continue;
        }
        // SAFETY: `pt` is a live pthread of this process and the handler for
        // `DUMP_SIGNAL` is installed before this runs.
        unsafe {
            libc::pthread_kill(pt, DUMP_SIGNAL);
        }
        n += 1;
        std::thread::sleep(THREAD_GAP);
    }

    // Mach-allocated; leaking it on every dump would grow the task's address
    // space each time someone asks for one.
    let bytes = (count as usize * std::mem::size_of::<mach2::mach_types::thread_act_t>())
        as mach2::vm_types::mach_vm_size_t;
    // SAFETY: returning the exact region `task_threads` allocated.
    let _kr = unsafe {
        mach2::vm::mach_vm_deallocate(task, ports as mach2::vm_types::mach_vm_address_t, bytes)
    };
    n
}

/// Neither Linux nor macOS: there is no portable way to signal a specific thread.
/// Dump only the caller, and warn, because the reader expects every thread.
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn sweep_threads() -> usize {
    warn!("Per-thread sweep is unsupported on this platform; dumping the calling thread only");
    on_dump_signal(DUMP_SIGNAL);
    1
}

/// The OS thread id, which matches a backtrace to the signalled thread. Only
/// Linux has one here. It is `-1` elsewhere.
#[cfg(target_os = "linux")]
fn os_tid() -> i64 {
    // SAFETY: gettid is a plain syscall, async-signal-safe.
    unsafe { libc::syscall(libc::SYS_gettid) as i64 }
}
#[cfg(not(target_os = "linux"))]
fn os_tid() -> i64 {
    -1
}

/// Install [`on_dump_signal`] for [`DUMP_SIGNAL`], once, and only over the
/// default disposition. It never replaces the handler of someone else, such as
/// the SIGUSR1 listener of the entrypoint relay: the SIGUSR1s meant for the tool
/// would then arrive here. Returns `false` when another handler has the signal,
/// and the sweep then dumps no per-thread stacks.
fn install_dump_handler() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    if hcore::shutdown::is_transparent() {
        return false;
    }
    // SAFETY: an all-zero `sigaction` is a valid out-parameter.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only queries; `old` is live and writable.
    if unsafe { libc::sigaction(DUMP_SIGNAL, std::ptr::null(), &mut old) } != 0
        || old.sa_sigaction != libc::SIG_DFL
    {
        return false;
    }
    let handler = on_dump_signal as extern "C" fn(libc::c_int);
    // SAFETY: installed before any thread is signalled by the sweep.
    unsafe {
        libc::signal(DUMP_SIGNAL, handler as libc::sighandler_t);
    }
    INSTALLED.store(true, Ordering::Release);
    true
}

extern "C" fn on_dump_signal(_sig: libc::c_int) {
    // Once installed, this handler stays. A SIGUSR1 sent to heph while an
    // entrypoint runs is meant for the tool (the relay forwards it). It is not a
    // request for the stacks of heph.
    if hcore::shutdown::is_transparent() {
        return;
    }
    let fd = DIAG_FD.load(Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    let tid = os_tid();
    let bt = Backtrace::force_capture();
    let msg = format!("\n=== heph SIGUSR1 backtrace (tid {tid}) ===\n{bt}\n");
    let bytes = msg.as_bytes();
    // SAFETY: appending an owned, initialised byte buffer to the diag fd.
    unsafe {
        libc::write(fd, bytes.as_ptr() as *const libc::c_void, bytes.len());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The dump holds the state of the parked futures, and says how to turn on the
    /// two sections that are off by default.
    ///
    /// On a stuck run, thread backtraces only show that every thread is idle. The
    /// inventory names the stuck work. A section that is off must say so, or the
    /// reader cannot know that it exists.
    #[test]
    fn the_dump_carries_the_in_flight_state_and_names_its_gated_sections() {
        let text = inventory_report(&hcore::hmemoizer::capture_report());
        assert!(text.contains("in-flight inventory"), "{text}");
        assert!(text.contains("memoizer wait-for graph"), "{text}");
        assert!(text.contains("memoizer phases"), "{text}");
        // Both variables are unset in a test process, so the dump must name them.
        assert!(text.contains("HEPH_DEBUG_MEMOIZER_CYCLE"), "{text}");
        assert!(text.contains("HEPH_PHASE_TRACE"), "{text}");
    }

    /// `SIGQUIT` writes the in-flight report and installs **no** signal handler
    /// unless `--diag-backtrace` asked for one.
    ///
    /// The handler captures a backtrace (DWARF unwinder) and `format!`s it
    /// (allocator) from inside a signal, so a thread interrupted in `malloc`
    /// deadlocks the process. The test asserts on the disposition of `SIGUSR1`,
    /// not on the file contents: a sweep that ran and found no thread would also
    /// write no backtrace text.
    ///
    /// Only the *off* path runs end to end. The on path would signal every thread
    /// of the test binary, and could cause that deadlock. For the same reason,
    /// this test also checks that the flag is stored: `BACKTRACES` is
    /// process-global, and another test that set it to `true` in parallel would
    /// turn the backtraces on for the `sweep()` below.
    #[test]
    fn a_dump_installs_no_handler_unless_backtraces_were_asked_for() {
        fn sigusr1_disposition() -> libc::sighandler_t {
            // SAFETY: all-zero is a valid initial `sigaction`; it is only an
            // out-param here.
            let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
            // SAFETY: a null `act` queries the disposition without installing
            // anything; `old` is a valid out-param `sigaction` only writes to.
            unsafe {
                libc::sigaction(DUMP_SIGNAL, std::ptr::null(), &mut old);
            }
            old.sa_sigaction
        }

        // The flag reaches the sweeper. Without this check, the test would also
        // pass if `install` ignored its argument.
        install(true, Arc::new(SessionSlot::new()));
        assert!(BACKTRACES.load(Ordering::Relaxed));
        install(false, Arc::new(SessionSlot::new()));
        assert!(!BACKTRACES.load(Ordering::Relaxed));

        let before = sigusr1_disposition();

        // Its own path, never `set_dump_dir`: that writes a process-global
        // `OnceLock`, so it would change where every other test in the binary
        // sends its dumps, and `the_dump_path_is_absolute` would depend on the
        // order of the tests.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("dump.txt");

        sweep(&path);

        assert_eq!(
            sigusr1_disposition(),
            before,
            "the default dump installed a handler for signal {DUMP_SIGNAL}; that is \
             the path that deadlocks a process interrupted inside the allocator"
        );

        // The in-flight report is always safe to produce, so it must be there
        // without the flag.
        let text = std::fs::read_to_string(&path).expect("dump written");
        assert!(
            text.contains("in-flight inventory"),
            "the default dump must still carry the in-flight report: {text}"
        );
    }

    /// A relative path would only make sense to someone who knows the cwd of the
    /// process, which may be gone when they read the path.
    #[test]
    fn the_dump_path_is_absolute() {
        let path = dump_path();
        assert!(path.is_absolute(), "dump path must be absolute: {path:?}");
        assert!(
            path.ends_with(format!("dump-{}.txt", std::process::id())),
            "{path:?}"
        );
        // No test sets `DUMP_DIR` (it is process-global), but this accepts both
        // cases: the dump is in a diag dir either way.
        assert!(
            path.parent()
                .is_some_and(|p| p.ends_with("diag") || p == fallback_dump_dir()),
            "it sits in a diag dir: {path:?}"
        );
    }

    /// Before the home is resolved, dumps go under the system temp dir. A home dir
    /// guessed from the cwd may not be the home of the workspace.
    ///
    /// Tests the fallback itself rather than [`dump_dir`], which reads the
    /// process-global `DUMP_DIR` and would race with any test that sets it.
    #[test]
    fn the_fallback_dump_dir_is_under_the_temp_dir() {
        let dir = fallback_dump_dir();
        assert!(dir.is_absolute(), "{dir:?}");
        assert!(
            dir.starts_with(absolute(&std::env::temp_dir())),
            "fallback must be under the temp dir: {dir:?}"
        );
        // SAFETY: `getuid` cannot fail.
        let uid = unsafe { libc::getuid() };
        assert!(
            dir.ends_with(format!("heph-diag-{uid}")),
            "per-uid: {dir:?}"
        );
    }

    #[test]
    fn a_dump_is_not_written_through_a_symlink() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join("diag");

        let fd = open_dump(&dir.join("dump.txt")).expect("open");
        // SAFETY: closing the fd this test opened.
        unsafe { libc::close(fd) };

        let target = tmp.path().join("victim");
        std::fs::write(&target, "untouched").expect("write");
        let link = dir.join("dump-link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        open_dump(&link).expect_err("a symlinked dump path must be refused");
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "untouched");
    }

    #[test]
    fn a_fresh_private_dir_is_0700_and_its_parents_are_not() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let parent = tmp.path().join("p");
        let dir = parent.join("heph-diag-x");
        ensure_private_dir(&dir).expect("private dir");
        let mode =
            |p: &std::path::Path| std::fs::metadata(p).expect("stat").permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_ne!(
            mode(&parent),
            0o700,
            "a parent must keep default permissions"
        );
    }

    #[test]
    fn a_preexisting_open_or_symlinked_private_dir_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");

        let open = tmp.path().join("open");
        std::fs::create_dir(&open).expect("mkdir");
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).expect("chmod");
        let err = ensure_private_dir(&open).expect_err("0777 must be refused");
        assert!(err.contains("group or others"), "{err}");

        let group = tmp.path().join("group");
        std::fs::create_dir(&group).expect("mkdir");
        std::fs::set_permissions(&group, std::fs::Permissions::from_mode(0o750)).expect("chmod");
        ensure_private_dir(&group).expect_err("group access must be refused");

        let real = tmp.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).expect("chmod");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let err = ensure_private_dir(&link).expect_err("a symlink must be refused");
        assert!(err.contains("not a directory"), "{err}");
    }

    /// The `SIGQUIT` dump and the watchdog's companion file must be the same
    /// text. With two formats, a reader would have to find out which of them is
    /// incomplete.
    ///
    /// The test compares the two *writers*: `inventory_report` is what the
    /// `SIGQUIT` sweeper appends to the dump, and `InflightLog::render` is what
    /// the stall watchdog of `heph run` writes to the companion file. A change to
    /// only one of them fails here.
    ///
    /// Both render *one* snapshot. The memoizer state is process-wide, so with
    /// two snapshots, another test that builds a request between them would make
    /// this test fail.
    #[test]
    fn the_dump_and_the_watchdog_companion_file_render_identically() {
        let snapshot = hcore::hmemoizer::capture_report();
        assert_eq!(
            inventory_report(&snapshot).trim(),
            hengine::engine::diag::InflightLog::render(&snapshot).trim()
        );
    }

    #[test]
    fn an_inflight_request_is_answered_once() {
        use crate::tui::session::files;
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!answer_inflight_request(dir.path(), String::new));
        std::fs::write(dir.path().join(files::INFLIGHT_REQUEST), b"").expect("request");
        assert!(answer_inflight_request(dir.path(), || "REPORT".to_owned()));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(files::INFLIGHT_REPORT)).expect("report"),
            "REPORT"
        );
        assert!(!dir.path().join(files::INFLIGHT_REQUEST).exists());
        assert!(!answer_inflight_request(dir.path(), String::new));
        assert_eq!(
            std::fs::read_to_string(dir.path().join(files::INFLIGHT_REPORT)).expect("report"),
            "REPORT",
            "not rewritten without a request"
        );
    }
}
