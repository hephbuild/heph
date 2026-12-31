//! Integration tests for the process supervisor sidecar.
//!
//! These spawn the actual `heph __supervisor` subprocess (path resolved via
//! `CARGO_BIN_EXE_heph`) with a socketpair, then verify that:
//!   1. Tracked process-groups are reaped when the parent's socket end closes.
//!   2. Untracked groups are *not* killed on EOF.
//!   3. Grandchildren are reaped via the process-group kill (setsid → killpg).
//!   4. A child registered through a `SupervisorSink` reaches the same sidecar
//!      and is reaped too. A dlopen'd cdylib plugin uses this path, because
//!      nothing initialises its own copy of the tracker static.
//!
//! Tests use `tempfile::TempDir` for any filesystem state and unique pids
//! everywhere so concurrent runs cannot collide.

#![cfg(unix)]

use heph::process_supervisor::{ProcessTracker, TrackGuard};
use std::io::Write as _;
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// Serializes every `Command::spawn` in this test binary.
///
/// Under plain `cargo test`, the tests run as threads of one process. A spawn is
/// fork+exec, and a fork copies the whole fd table. For a short time, a
/// socketpair fd of one thread has no `CLOEXEC`: on macOS `socketpair` + `fcntl`
/// is not atomic, and the test clears the flag on the supervisor end so that it
/// survives `exec`. A fork on another thread during that time inherits the fd.
///
/// If that fd is the *parent* end of a supervisor socket, the supervisor never
/// sees EOF when its test drops the parent. It blocks in `read`, and the tracked
/// child is not reaped before the timeout. Each spawn holds this gate while it
/// sets up its fds, so no fork overlaps that time and no socket end leaks
/// between tests.
static SPAWN_GATE: Mutex<()> = Mutex::new(());

fn spawn_gate() -> MutexGuard<'static, ()> {
    SPAWN_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How long to wait for the supervisor subprocess to observe socket EOF and
/// SIGKILL its tracked targets. It normally takes milliseconds. On a loaded CI
/// runner, where `cargo nextest` runs one process per test on every core, the
/// supervisor can wait seconds before it is scheduled.
const REAP_TIMEOUT: Duration = Duration::from_secs(15);

fn heph_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_heph"))
}

fn set_cloexec(fd: i32, on: bool) {
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "fcntl get + set are paired"
    )]
    // SAFETY: fcntl on a fd we own; F_GETFD/F_SETFD are total functions.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFD);
        assert!(flags >= 0, "F_GETFD failed");
        let new = if on {
            flags | libc::FD_CLOEXEC
        } else {
            flags & !libc::FD_CLOEXEC
        };
        let r = libc::fcntl(fd, libc::F_SETFD, new);
        assert!(r >= 0, "F_SETFD failed");
    }
}

/// Spawn `sleep <secs>` in its own session/pgid so `killpg(pid, SIGKILL)`
/// reaps the whole tree without touching this test process.
fn spawn_sleep_session_leader(secs: u64) -> std::process::Child {
    let mut cmd = Command::new("sleep");
    cmd.arg(secs.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "pre_exec install + setsid syscall"
    )]
    // SAFETY: setsid is async-signal-safe in the post-fork pre-exec window.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let _gate = spawn_gate();
    cmd.spawn().expect("spawn sleep")
}

/// Spawn the heph supervisor with one end of a fresh socketpair. Returns the
/// parent's end and the supervisor's `Child` handle. The parent end has
/// CLOEXEC set; the supervisor's end has CLOEXEC cleared.
fn spawn_supervisor() -> (UnixStream, std::process::Child) {
    // Hold the gate for the whole fd setup: socketpair creation, the CLOEXEC
    // changes, the supervisor fork, and the close of our copy of the child end.
    // No other thread may fork while one of these fds has no CLOEXEC.
    let _gate = spawn_gate();
    let (parent, child) = UnixStream::pair().expect("socketpair");
    set_cloexec(parent.as_raw_fd(), true);
    let child_fd = child.into_raw_fd();
    set_cloexec(child_fd, false);

    let mut cmd = Command::new(heph_bin());
    cmd.arg("__supervisor")
        .arg("--ipc-fd")
        .arg(child_fd.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let fd_for_child = child_fd;
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "pre_exec install + fcntl pair"
    )]
    // SAFETY: pre_exec runs between fork and exec; fcntl is async-signal-safe.
    unsafe {
        cmd.pre_exec(move || {
            let flags = libc::fcntl(fd_for_child, libc::F_GETFD);
            if flags < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::fcntl(fd_for_child, libc::F_SETFD, flags & !libc::FD_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let supervisor = cmd.spawn().expect("spawn supervisor");
    // SAFETY: we transferred ownership of child_fd via into_raw_fd; close once.
    unsafe {
        libc::close(child_fd);
    }
    (parent, supervisor)
}

/// Poll up to `timeout` for the child to exit (reaping it). Returns true on
/// success. Uses `try_wait` so that the test reaps the zombie itself:
/// `kill(pid, 0)` reports a zombie as still alive.
fn await_child_exit(child: &mut std::process::Child, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return true,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return false;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return false,
        }
    }
}

/// True if no process has the given pid. Use it for a grandchild. An unreaped
/// child of this process still counts as present.
fn pid_gone(pid: u32) -> bool {
    // SAFETY: kill(pid, 0) is a probe with no side effects.
    let r = unsafe { libc::kill(pid as i32, 0) };
    if r == 0 {
        return false;
    }
    let err = std::io::Error::last_os_error().raw_os_error();
    matches!(err, Some(libc::ESRCH))
}

fn await_pid_gone(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if pid_gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    pid_gone(pid)
}

#[test]
fn supervisor_reaps_tracked_pgid_on_eof() {
    let mut sleep_child = spawn_sleep_session_leader(120);
    let sleep_pid = sleep_child.id();
    let (mut parent, mut supervisor) = spawn_supervisor();

    // Tell supervisor to track our sleep's pgid (== pid because of setsid).
    writeln!(parent, "TRACK {sleep_pid}").expect("write TRACK");
    parent.flush().expect("flush");

    // Give the supervisor time to read the line before we close.
    std::thread::sleep(Duration::from_millis(100));

    // Close our end of the socket → supervisor reads EOF → kills the pgid.
    drop(parent);

    assert!(
        await_child_exit(&mut sleep_child, REAP_TIMEOUT),
        "supervisor should have SIGKILLed pid {sleep_pid} after socket EOF"
    );

    drop(supervisor.wait());
}

/// The host's end of the plugin interface: a sink whose `track`/`untrack` write
/// the wire protocol on the supervisor socket, exactly as the host's own tracker
/// does. The tracker of a cdylib plugin forwards to such a sink.
#[derive(Debug)]
struct SocketSink(Mutex<UnixStream>);

impl SocketSink {
    fn send(&self, line: &str) -> anyhow::Result<()> {
        let mut sock = self
            .0
            .lock()
            .map_err(|_poisoned| anyhow::anyhow!("socket mutex poisoned"))?;
        writeln!(sock, "{line}")?;
        sock.flush()?;
        Ok(())
    }
}

impl heph::process_supervisor::SupervisorSink for SocketSink {
    fn track(&self, pgid: i32) -> anyhow::Result<()> {
        self.send(&format!("TRACK {pgid}"))
    }

    fn untrack(&self, pgid: i32) -> anyhow::Result<()> {
        self.send(&format!("UNTRACK {pgid}"))
    }

    fn register_fuse_root(&self, _root: &std::path::Path) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn sink_backed_tracker_registers_child_with_supervisor() {
    // A plugin cdylib links its own `proc`, so the host's `init` never fills its
    // `TRACKER` static. It gets a sink-backed tracker instead. The host's sidecar
    // must still reap a child registered through that tracker.
    let mut sleep_child = spawn_sleep_session_leader(120);
    let sleep_pid = sleep_child.id();
    let (parent, mut supervisor) = spawn_supervisor();

    let tracker = std::sync::Arc::new(ProcessTracker::from_sink(Box::new(SocketSink(Mutex::new(
        parent,
    )))));
    tracker
        .track(sleep_pid as i32)
        .expect("sink-backed track must reach the host socket");

    std::thread::sleep(Duration::from_millis(100));

    // Dropping the tracker drops the socket → supervisor sees EOF → reaps.
    drop(tracker);

    assert!(
        await_child_exit(&mut sleep_child, REAP_TIMEOUT),
        "child tracked via a SupervisorSink must be SIGKILLed on socket EOF (pid {sleep_pid})"
    );

    drop(supervisor.wait());
}

#[test]
fn sink_backed_tracker_untracks_on_guard_drop() {
    // `TrackGuard` must release the pgid through the sink too. Otherwise a
    // plugin's finished children stay tracked, and the supervisor sends SIGKILL
    // to their pgids at host exit although they were already reaped.
    let mut sleep_child = spawn_sleep_session_leader(120);
    let sleep_pid = sleep_child.id();
    let (parent, mut supervisor) = spawn_supervisor();

    let tracker = std::sync::Arc::new(ProcessTracker::from_sink(Box::new(SocketSink(Mutex::new(
        parent,
    )))));
    tracker.track(sleep_pid as i32).expect("track");
    drop(TrackGuard::new(
        std::sync::Arc::clone(&tracker),
        sleep_pid as i32,
    ));

    std::thread::sleep(Duration::from_millis(100));
    drop(tracker);

    // The UNTRACK from the guard's drop removed it: EOF must leave it alive.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        sleep_child.try_wait().expect("try_wait").is_none(),
        "untracked pid {sleep_pid} must survive supervisor EOF"
    );

    drop(sleep_child.kill());
    drop(sleep_child.wait());
    drop(supervisor.wait());
}

#[test]
fn supervisor_does_not_kill_untracked_pgid_on_eof() {
    let mut sleep_child = spawn_sleep_session_leader(120);
    let (parent, mut supervisor) = spawn_supervisor();

    // Close immediately without sending any TRACK lines.
    drop(parent);

    // Give the supervisor time to read EOF and exit. If it kills untracked
    // groups, it does so in this time.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        sleep_child.try_wait().expect("try_wait").is_none(),
        "untracked process must not be killed on supervisor EOF"
    );

    // Clean up.
    drop(sleep_child.kill());
    drop(sleep_child.wait());
    drop(supervisor.wait());
}

#[test]
fn supervisor_reaps_non_setsid_child_via_direct_kill() {
    // Drivers that do not setsid (plugingo, pluginnix) register the direct
    // pid. Supervisor must SIGKILL the pid even though it is not a group
    // leader.
    let mut cmd = Command::new("sleep");
    cmd.arg("120")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut sleep_child = {
        let _gate = spawn_gate();
        cmd.spawn().expect("spawn sleep without setsid")
    };
    let sleep_pid = sleep_child.id();

    let (mut parent, mut supervisor) = spawn_supervisor();
    writeln!(parent, "TRACK {sleep_pid}").expect("write TRACK");
    parent.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(100));
    drop(parent);

    assert!(
        await_child_exit(&mut sleep_child, REAP_TIMEOUT),
        "supervisor must kill non-setsid pid {sleep_pid}"
    );
    drop(supervisor.wait());
}

#[test]
fn supervisor_reaps_grandchildren_via_pgid_kill() {
    // Spawn an sh that itself forks another sleep, all in one session.
    // Killing the pgid must reap both the sh and the inner sleep.
    //
    // The grandchild pid comes back in a file, not through a pipe. The
    // background sleep inherits all of sh's open fds, so a read from a pipe
    // would block until that sleep exits, after 120s.
    let dir = tempfile::tempdir().expect("tempdir");
    let pid_file = dir.path().join("gc.pid");
    let script = format!("sleep 120 & echo $! > '{}'; wait", pid_file.display());
    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(&script)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[expect(
        clippy::multiple_unsafe_ops_per_block,
        reason = "pre_exec install + setsid syscall"
    )]
    // SAFETY: setsid in pre_exec is async-signal-safe.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut sh = {
        let _gate = spawn_gate();
        cmd.spawn().expect("spawn sh")
    };
    let sh_pid = sh.id();

    // Poll for the pid file to appear.
    let deadline = Instant::now() + REAP_TIMEOUT;
    let gc_pid: u32 = loop {
        if let Ok(contents) = std::fs::read_to_string(&pid_file)
            && let Ok(pid) = contents.trim().parse::<u32>()
        {
            break pid;
        }
        assert!(
            Instant::now() < deadline,
            "grandchild pid file never appeared"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    let (mut parent, mut supervisor) = spawn_supervisor();
    writeln!(parent, "TRACK {sh_pid}").expect("write TRACK");
    parent.flush().expect("flush");
    std::thread::sleep(Duration::from_millis(100));
    drop(parent);

    // sh is our direct child. Reap it with try_wait, because a zombie is still
    // in the kernel's process table.
    assert!(
        await_child_exit(&mut sh, REAP_TIMEOUT),
        "sh leader {sh_pid} must die"
    );
    // init became the parent of the grandchild when sh exited, and init reaps
    // it. So `kill(pid, 0)` tells whether it is gone.
    assert!(
        await_pid_gone(gc_pid, REAP_TIMEOUT),
        "grandchild {gc_pid} must die"
    );
    drop(supervisor.wait());
}

/// Env var that turns this test binary into the "heph" process of
/// [`lazy_supervisor_reaps_children_spawned_at_startup_on_sigkill`].
const LAZY_CHILD_ENV: &str = "HEPH_TEST_LAZY_SUPERVISOR_CHILD";
/// How many children the child process spawns at once, while the supervisor
/// starts.
const LAZY_CHILDREN: usize = 4;

/// The child process of
/// [`lazy_supervisor_reaps_children_spawned_at_startup_on_sigkill`]. It does
/// nothing in a normal test run.
///
/// It behaves like heph at startup. It calls `init` and reports that there is no
/// supervisor process yet. Then several threads spawn a session-leader `sleep`
/// through `proc_exec` at the same time, so they race to start the supervisor.
/// It prints every pid and SIGKILLs itself as soon as the spawns return. No
/// destructor runs, so only the supervisor can reap the children.
#[test]
fn lazy_supervisor_child_process() {
    if std::env::var_os(LAZY_CHILD_ENV).is_none() {
        return;
    }
    heph::process_supervisor::init_with_exe(heph_bin()).expect("init");
    println!(
        "SIDECAR_AT_INIT {}",
        heph::process_supervisor::sidecar_pid().unwrap_or(-1)
    );
    let rt = child_runtime();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(LAZY_CHILDREN));
    let threads: Vec<_> = (0..LAZY_CHILDREN)
        .map(|_| {
            let barrier = std::sync::Arc::clone(&barrier);
            let rt = rt.handle().clone();
            std::thread::spawn(move || {
                let _rt = rt.enter();
                barrier.wait();
                heph::proc_exec::spawn(heph::proc_exec::Spec {
                    program: PathBuf::from("/bin/sleep"),
                    args: vec!["120".into()],
                    env: vec![],
                    cwd: PathBuf::from("/"),
                    stdin: heph::proc_exec::StdioSpec::Null,
                    stdout: heph::proc_exec::StdioSpec::Null,
                    stderr: heph::proc_exec::StdioSpec::Null,
                    setsid: true,
                    ctty: false,
                })
                .expect("spawn sleep")
            })
        })
        .collect();
    // Keep every handle: dropping one would kill its child ourselves.
    let handles: Vec<_> = threads
        .into_iter()
        .map(|t| t.join().expect("spawn thread"))
        .collect();
    for h in &handles {
        println!("CHILD {}", h.pid());
    }
    println!(
        "SIDECAR {}",
        heph::process_supervisor::sidecar_pid().unwrap_or(-1)
    );
    std::io::stdout().flush().expect("flush");
    let me = i32::try_from(std::process::id()).expect("pid fits");
    // SAFETY: kill(2) on our own pid; nothing after this runs.
    unsafe {
        libc::kill(me, libc::SIGKILL);
    }
}

/// Env var naming the scratch dir of
/// [`failed_supervisor_start_spawns_nothing_and_a_later_spawn_retries`].
const RETRY_CHILD_ENV: &str = "HEPH_TEST_SUPERVISOR_RETRY_CHILD";

/// The runtime under which a test child process spawns its children. heph always
/// calls `proc_exec::spawn` on a runtime worker, and on Linux it must: the
/// child is a `tokio::process::Child`, whose reaper registers with the current
/// runtime and panics without one. Keep the runtime alive until the process is
/// killed, because the returned handles are bound to it.
fn child_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("build tokio runtime")
}

/// A command that creates `marker`, so that a test can see whether it ran.
fn touch_spec(marker: &std::path::Path) -> heph::proc_exec::Spec {
    heph::proc_exec::Spec {
        program: PathBuf::from("/bin/sh"),
        args: vec!["-c".into(), format!("touch '{}'", marker.display()).into()],
        env: vec![],
        cwd: PathBuf::from("/"),
        stdin: heph::proc_exec::StdioSpec::Null,
        stdout: heph::proc_exec::StdioSpec::Null,
        stderr: heph::proc_exec::StdioSpec::Null,
        setsid: true,
        ctty: false,
    }
}

/// The child process of
/// [`failed_supervisor_start_spawns_nothing_and_a_later_spawn_retries`]. It does
/// nothing in a normal test run.
///
/// `init` gets the path of a binary that does not exist yet. This happens when
/// the heph binary is replaced, because the supervisor starts at the first
/// child and not at startup. The first spawn must fail without running its
/// command. Then the binary appears, and a later spawn (after the backoff) must
/// start the supervisor and its command. The process prints what it saw and
/// SIGKILLs itself while that child is alive.
#[test]
fn supervisor_retry_child_process() {
    let Some(dir) = std::env::var_os(RETRY_CHILD_ENV).map(PathBuf::from) else {
        return;
    };
    let exe = dir.join("heph-installed-later");
    heph::process_supervisor::init_with_exe(exe.clone()).expect("init");
    let rt = child_runtime();
    let _rt = rt.enter();

    let marker = dir.join("ran");
    let err = heph::proc_exec::spawn(touch_spec(&marker))
        .err()
        .expect("no supervisor binary: the spawn must fail");
    println!(
        "FIRST_ERR_HAS_HINT {}",
        u8::from(err.to_string().contains("ulimit"))
    );
    println!(
        "FIRST_ERR_IS_NOT_NOTFOUND {}",
        u8::from(err.kind() != std::io::ErrorKind::NotFound)
    );
    // Long enough for a `touch` that did run to create the file.
    std::thread::sleep(Duration::from_millis(300));
    println!("MARKER_PRESENT {}", u8::from(marker.exists()));
    println!(
        "SIDECAR_AFTER_FAILURE {}",
        heph::process_supervisor::sidecar_pid().unwrap_or(-1)
    );

    std::os::unix::fs::symlink(heph_bin(), &exe).expect("install the binary");
    let deadline = Instant::now() + REAP_TIMEOUT;
    let handle = loop {
        match heph::proc_exec::spawn(heph::proc_exec::Spec {
            program: PathBuf::from("/bin/sleep"),
            args: vec!["120".into()],
            ..touch_spec(&marker)
        }) {
            Ok(h) => break h,
            // During the backoff, a spawn returns the stored error and does not
            // try again.
            Err(e) if Instant::now() < deadline => {
                drop(e);
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("the supervisor start was never retried: {e}"),
        }
    };
    println!("CHILD {}", handle.pid());
    println!(
        "SIDECAR {}",
        heph::process_supervisor::sidecar_pid().unwrap_or(-1)
    );
    std::io::stdout().flush().expect("flush");
    let me = i32::try_from(std::process::id()).expect("pid fits");
    // SAFETY: kill(2) on our own pid; nothing after this runs.
    unsafe {
        libc::kill(me, libc::SIGKILL);
    }
}

/// A failed supervisor start is not permanent. The first spawn fails with a
/// hint, and does not run its command. Once the binary is there, a later spawn
/// starts the supervisor over the same socket. The child of that spawn is reaped
/// when the process is SIGKILLed.
#[test]
fn failed_supervisor_start_spawns_nothing_and_a_later_spawn_retries() {
    let dir = tempfile::tempdir().expect("tempdir");
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = {
        let _gate = spawn_gate();
        Command::new(exe)
            .args([
                "--exact",
                "supervisor_retry_child_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RETRY_CHILD_ENV, dir.path())
            .env_remove("heph_DISABLE_REAPER")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child process")
    };
    let mut out = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().expect("stdout"), &mut out)
        .expect("read child stdout");
    let status = child.wait().expect("wait child");
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "the child must die by SIGKILL; stdout:\n{out}"
        );
    }

    let tokens: Vec<&str> = out.split_whitespace().collect();
    let field = |key: &str| -> Vec<i64> {
        tokens
            .windows(2)
            .filter(|w| w.first() == Some(&key))
            .filter_map(|w| w.get(1)?.parse().ok())
            .collect()
    };
    assert_eq!(field("FIRST_ERR_HAS_HINT"), vec![1], "stdout:\n{out}");
    assert_eq!(
        field("FIRST_ERR_IS_NOT_NOTFOUND"),
        vec![1],
        "stdout:\n{out}"
    );
    assert_eq!(
        field("MARKER_PRESENT"),
        vec![0],
        "a spawn whose supervisor failed to start must not run; stdout:\n{out}"
    );
    assert_eq!(field("SIDECAR_AFTER_FAILURE"), vec![-1], "stdout:\n{out}");
    let sidecar = field("SIDECAR");
    assert!(
        sidecar.len() == 1 && sidecar[0] > 0,
        "the retry must have started the supervisor; stdout:\n{out}"
    );
    let children = field("CHILD");
    assert_eq!(children.len(), 1, "stdout:\n{out}");
    let pid = u32::try_from(children[0]).expect("pid");
    assert!(
        await_pid_gone(pid, REAP_TIMEOUT),
        "child {pid}, spawned after a retried supervisor start, survived heph's SIGKILL"
    );
}

/// The supervisor starts lazily, but every child must still die with heph, also
/// a child that is spawned while the supervisor starts. The child process
/// reports no supervisor after `init`, because a command that spawns nothing
/// never starts one. Then it spawns several children at once and is SIGKILLed as
/// soon as they exist. Every one must be reaped.
#[test]
fn lazy_supervisor_reaps_children_spawned_at_startup_on_sigkill() {
    let exe = std::env::current_exe().expect("current_exe");
    let mut child = {
        let _gate = spawn_gate();
        Command::new(exe)
            .args([
                "--exact",
                "lazy_supervisor_child_process",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(LAZY_CHILD_ENV, "1")
            .env_remove("heph_DISABLE_REAPER")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn child process")
    };
    let mut out = String::new();
    std::io::Read::read_to_string(child.stdout.as_mut().expect("stdout"), &mut out)
        .expect("read child stdout");
    let status = child.wait().expect("wait child");
    {
        use std::os::unix::process::ExitStatusExt as _;
        assert_eq!(
            status.signal(),
            Some(libc::SIGKILL),
            "the child must die by SIGKILL; stdout:\n{out}"
        );
    }

    // Read token pairs and not line prefixes, because the harness prints the
    // test name on the same line as the first `println!`.
    let tokens: Vec<&str> = out.split_whitespace().collect();
    let field = |key: &str| -> Vec<i64> {
        tokens
            .windows(2)
            .filter(|w| w.first() == Some(&key))
            .filter_map(|w| w.get(1)?.parse().ok())
            .collect()
    };
    assert_eq!(
        field("SIDECAR_AT_INIT"),
        vec![-1],
        "init must not start the supervisor; stdout:\n{out}"
    );
    let sidecar = field("SIDECAR");
    assert!(
        sidecar.len() == 1 && sidecar[0] > 0,
        "the first spawn must have started the supervisor; stdout:\n{out}"
    );
    let children = field("CHILD");
    assert_eq!(children.len(), LAZY_CHILDREN, "stdout:\n{out}");
    for pid in children {
        let pid = u32::try_from(pid).expect("pid");
        assert!(
            await_pid_gone(pid, REAP_TIMEOUT),
            "child {pid}, spawned while the supervisor started, survived heph's SIGKILL"
        );
    }
}
