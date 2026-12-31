//! On-demand CPU profiling for diagnosing hangs.
//!
//! A profile written only at process exit is useless for a run that hangs: it
//! never exits, and a CI timeout `SIGKILL`s it. Locked-down CI containers also
//! block ptrace, so gdb, perf and core dumps are unavailable. This module keeps
//! the profiler guard on a watcher thread, which writes the profile accumulated so
//! far on `SIGUSR2`. So `kill -USR2 <pid>` snapshots a stuck process in place (to a
//! writable tmpfs path). The watcher writes the filtered final report at shutdown.
//!
//! Sampling happens in a `SIGPROF` handler, so a wrong way to walk the stack can
//! crash the process. [`start`] documents why this build walks frame pointers and
//! does not call the DWARF unwinder.

use anyhow::Context;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{info, warn};

/// Set by the `SIGUSR2` handler, polled by the watcher: request an on-demand dump.
static DUMP_REQUESTED: AtomicBool = AtomicBool::new(false);
/// Set by [`Watcher::shutdown`]: write the final report and stop the watcher.
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

/// Sampling frequency, Hz.
///
/// The rate is low to limit what each sample costs heph while it is profiled. This
/// diagnostic shows *which loop* keeps a worker busy, and 199 Hz cannot miss a hang
/// that lasts minutes, so 1000 Hz would add cost for nothing. The rate has no
/// effect on safety, because the stack walk is signal-safe at any rate (see
/// [`start`]).
const SAMPLE_HZ: libc::c_int = 199;

/// Libraries the sampler must not walk into.
///
/// `pprof` resolves these names against the loaded shared objects and applies
/// them twice. It drops a whole sample whose *interrupted PC* is in one of them.
/// With the `frame-pointer` tracer, which this build enables (see [`start`]), it
/// also ends the walk at the first frame that reaches one. Both checks read this
/// one list, so an entry also costs every sample interrupted inside that library.
///
/// **The C library is deliberately not here.** heph is in libc constantly:
/// `malloc`, `free`, `memcpy`, every syscall stub. An entry for it drops roughly
/// half of every profile, and nothing in the output says so. A warm 85k-target
/// resolution spends ~15% of its CPU inside the allocator and ~10% in `memmove`,
/// and the profile would report none of it.
///
/// To keep those samples is safe, because the frame-pointer walk never starts
/// inside the interrupted function. It starts at the return address in the
/// innermost frame record, which for a sample taken in `malloc` is heph's own code.
/// This is the same shift by one frame that makes `flat` read as "time in the
/// callee" (see [`start`]). The walk climbs heph frames from there and never enters
/// libc. The `libc_only` half of
/// [`tests::sampling_a_busy_process_yields_a_profile_without_crashing`] asserts
/// this, and goes to zero if the C library is added here.
///
/// On **x86_64 only**, some of those samples carry a wrong name. There is no `cfg`
/// here: all three targets keep the sample and attribute it to the caller. The walk
/// reads the frame-pointer register that the interrupted function left behind. On
/// both aarch64 targets the procedure call standard reserves `x29` for the frame
/// record, so it is heph's frame and the stack is real. On x86_64, glibc is built
/// `-fomit-frame-pointer` and `%rbp` is only callee-saved. A libc routine that uses
/// `%rbp` as a scratch register when `SIGPROF` lands gives a stack that is false,
/// not only shifted by one frame. It cannot fault, because every frame address is
/// probed before it is dereferenced ([`start`]). An entry for the C library on
/// x86_64 alone would avoid those wrong names, but would silently omit half of the
/// profile, which is worse.
///
/// The entries are the libraries whose unwind state is dangerous to walk: the
/// loader, the unwinder, and GCD.
///
/// The names are matched as substrings of shared-object paths, and `str::contains`
/// is **case-sensitive**. macOS ships `/usr/lib/libSystem.B.dylib`, which lowercase
/// `libsystem` does not match, so a name that needs both spellings must list both.
///
/// Entries are specific (`ld-linux`, not `ld`) because a short substring blocks too
/// much. The samples it blocks disappear from every profile without a message.
const UNWIND_BLOCKLIST: &[&str] = &[
    // The unwinder itself: a walk that meets libgcc's `object_mutex` or libunwind's
    // loader reads can fault the process being profiled.
    "libgcc_s",
    "libunwind",
    // The dynamic loader, on both platforms.
    "ld-linux",
    "libdyld",
    "vdso",
    // GCD frames are their own unwind hazard on Darwin.
    "libdispatch",
];

/// Handle to the running pprof watcher thread.
#[derive(Debug)]
pub struct Watcher {
    handle: JoinHandle<()>,
}

impl Watcher {
    /// Signal the watcher to write its final (filtered) report, then join it.
    pub fn shutdown(self) {
        SHUTDOWN.store(true, Ordering::Relaxed);
        if let Err(e) = self.handle.join() {
            warn!("pprof watcher thread panicked: {e:?}");
        }
    }
}

/// Whether this build keeps a frame record in every function, which is what the
/// sampler's stack walk follows (see [`start`]). Set by `build.rs::frame_pointers`
/// from the rustflags this build was compiled with.
fn have_frame_pointers() -> bool {
    cfg!(heph_frame_pointers)
}

/// Start CPU sampling plus the `SIGUSR2`-driven dump watcher, writing profiles to
/// `path`. Call [`Watcher::shutdown`] at exit for the final report.
///
/// # How the stack is walked, and why it is not the unwinder
///
/// Every sample runs inside a `SIGPROF` handler, on whichever thread the kernel
/// picked, at whatever instruction it interrupted. Only async-signal-safe code may
/// run there. `_Unwind_Backtrace`, which `pprof` uses by default (via the
/// `backtrace` crate), is not async-signal-safe. It takes libgcc's global
/// `object_mutex`, re-enters `dl_iterate_phdr`, and reads loader state that the
/// interrupted thread may have half changed. On a wide build it can segfault the
/// process being profiled within seconds of startup.
///
/// [`UNWIND_BLOCKLIST`] alone cannot prevent that, because with the unwinder it
/// tests only the *interrupted PC*. A sample that starts in heph code and climbs
/// into a listed library still goes to the unwinder in full.
///
/// So the `frame-pointer` feature makes `pprof` walk the frame-pointer chain
/// instead. That walk cannot fault:
///
///   - it takes no lock and calls nothing in the loader,
///   - every candidate frame address is probed with a `write(2)` to a pipe
///     (`EFAULT` ⇒ unreadable) *before* it is dereferenced, so a garbage frame
///     pointer truncates the stack instead of segfaulting,
///   - the chain must climb (a frame pointer below its predecessor ends the
///     walk), so a corrupt chain cannot loop,
///   - and [`UNWIND_BLOCKLIST`] is applied to every frame, not just the leaf.
///
/// The walk needs frame pointers, which `-Cforce-frame-pointers=yes` in
/// `.cargo/config.toml` provides. Without that flag the walk does not crash, but it
/// silently reports garbage. [`tests::this_build_has_frame_pointers`] fails if the
/// flag is dropped.
///
/// The cost is one frame of resolution. The walk starts at the return address in
/// the innermost frame record, so the interrupted function is attributed to its
/// caller. The caller chain still shows which loop keeps a worker busy, and that is
/// what this flag is for.
pub fn start(path: PathBuf) -> anyhow::Result<Watcher> {
    // Refuse to profile a build without frame pointers: the walk would read whatever
    // the register held and report a false stack that looks real.
    if !have_frame_pointers() {
        anyhow::bail!(
            "this heph was built without frame pointers, so CPU profiles would report \
             fabricated stacks; rebuild with `-Cforce-frame-pointers=yes` (the workspace \
             `.cargo/config.toml` sets it — an explicit RUSTFLAGS replaces it)"
        );
    }

    // Fail here, where `main` shows the error. At dump time an unwritable path is
    // only a `warn!`, which the user may see after a hang of many minutes, or never.
    // The probe removes the file, so nobody mistakes an empty file for a profile.
    std::fs::write(&path, b"")
        .and_then(|()| std::fs::remove_file(&path))
        .with_context(|| format!("prepare CPU profile path {}", path.display()))?;

    // These outlive any single `Watcher`. Without the reset, a second `start` in one
    // process inherits a set `SHUTDOWN`: its watcher exits on the first tick and
    // silently ignores every `SIGUSR2`.
    SHUTDOWN.store(false, Ordering::Relaxed);
    DUMP_REQUESTED.store(false, Ordering::Relaxed);

    let guard = pprof::ProfilerGuardBuilder::default()
        .frequency(SAMPLE_HZ)
        .blocklist(UNWIND_BLOCKLIST)
        // `pprof::Error` wraps `nix`/`io` errors, so keep it as a source rather
        // than stringifying it away.
        .build()
        .context("start CPU profiler")?;
    install_signal();
    Ok(Watcher {
        handle: spawn_watcher(guard, path),
    })
}

/// Ask the watcher to write a snapshot of the profile accumulated so far.
///
/// The `SIGUSR2` handler is one caller. The test is the other: it calls this
/// directly and does not raise a signal at its own process.
fn request_dump() {
    DUMP_REQUESTED.store(true, Ordering::Relaxed);
}

/// `SIGUSR2` handler: request a dump. Only stores to an atomic, so it is
/// async-signal-safe.
extern "C" fn on_sigusr2(_sig: libc::c_int) {
    // While an entrypoint runs, heph acts on no signal itself. A SIGUSR2 sent to
    // heph is then for the tool, and the relay forwards it.
    if hcore::shutdown::is_transparent() {
        return;
    }
    request_dump();
}

fn install_signal() {
    let handler = on_sigusr2 as extern "C" fn(libc::c_int);
    // SAFETY: the handler only stores to an `AtomicBool` (async-signal-safe), and
    // this runs once at startup before the tokio runtime matters.
    unsafe {
        libc::signal(libc::SIGUSR2, handler as libc::sighandler_t);
    }
}

/// Own the profiler guard on a dedicated thread: poll for `SIGUSR2` dump requests
/// (mid-run snapshots) and, on shutdown, write a final filtered report.
fn spawn_watcher(guard: pprof::ProfilerGuard<'static>, path: PathBuf) -> JoinHandle<()> {
    std::thread::Builder::new()
        .name("pprof-dump".to_string())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(200));
                if DUMP_REQUESTED.swap(false, Ordering::Relaxed) {
                    // Unfiltered on purpose: a hang might be *in* the runtime, so
                    // keep every frame.
                    dump(&guard, &path, false);
                }
                if SHUTDOWN.load(Ordering::Relaxed) {
                    break;
                }
            }
            dump(&guard, &path, true);
        })
        .expect("spawn pprof-dump thread")
}

/// Build the current pprof report and write it to `path`. When `filter_runtime`
/// is set, drop pure tokio/std scheduler frames (the exit-time report); the
/// on-demand dump keeps everything.
fn dump(guard: &pprof::ProfilerGuard<'_>, path: &Path, filter_runtime: bool) {
    use pprof::protos::Message;
    let report = if filter_runtime {
        guard
            .report()
            .frames_post_processor(filter_runtime_frames)
            .build()
    } else {
        guard.report().build()
    };
    let report = match report {
        Ok(r) => r,
        Err(e) => {
            warn!(error = %e, "Failed to build CPU profile report");
            return;
        }
    };
    let profile = match report.pprof() {
        Ok(p) => p,
        Err(e) => {
            warn!(error = %e, "Failed to build pprof profile");
            return;
        }
    };
    let mut content = Vec::new();
    if let Err(e) = profile.encode(&mut content) {
        warn!(error = %e, "Failed to encode pprof profile");
        return;
    }
    match write_atomic(path, &content) {
        Ok(()) => info!(path = %path.display(), "CPU profile written"),
        Err(e) => warn!(path = %path.display(), error = %e, "Failed to write pprof file"),
    }
}

/// Write `content` to `path` via a sibling temp file plus a rename.
///
/// Someone reads an on-demand dump while the process is still stuck. A plain
/// `fs::write` truncates the file and then fills it, so a read during the write
/// would get an empty or half-written profile. The temp file is a sibling so the
/// rename stays within one filesystem and is therefore atomic.
fn write_atomic(path: &Path, content: &[u8]) -> std::io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".partial");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, content)?;
    std::fs::rename(&tmp, path)
}

/// Retain only frames that aren't pure tokio/std scheduler machinery, so the
/// final report shows application work rather than runtime noise.
fn filter_runtime_frames(frames: &mut pprof::Frames) {
    frames.frames.retain(|syms| {
        syms.iter().all(|s| {
            let name = s.name();
            !name.starts_with("tokio::runtime")
                && !name.starts_with("tokio::task")
                && !name.starts_with("tokio::park")
                && !name.starts_with("tokio::loom")
                && !name.starts_with("tokio::time::driver")
                && !name.starts_with("std::thread")
                && !name.starts_with("std::panicking")
                && !name.starts_with("_pthread")
                && !name.starts_with("__pthread")
        })
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use pprof::Symbol;
    use pprof::protos::Message;
    use std::time::Instant;

    /// CPU burned entirely inside this binary's own text: an integer mix that
    /// calls nothing, allocates nothing, and enters no shared object, so a sample
    /// that interrupts it has a leaf PC no [`UNWIND_BLOCKLIST`] entry can match.
    ///
    /// `black_box` on the accumulator and the loop variable keeps the compiler
    /// from folding the work to a constant, so the test can assert on it by name.
    ///
    /// The loop and its per-round callee are separate functions, both
    /// `#[inline(never)]`, on purpose. One `#[inline(never)]` leaf is not enough:
    /// in an optimized build the interrupted leaf can be frameless, and the sample
    /// is then attributed to its caller. With a single leaf, an `opt-level=3` build
    /// of this test binary named `cpu_only` in **zero** samples and failed 10/10.
    /// With the round in a callee, `cpu_only` is a *caller*, recovered from a return
    /// address on the stack, and either name satisfies [`CPU_NEEDLE`].
    #[inline(never)]
    fn cpu_only_round(acc: u64, i: u64) -> u64 {
        let acc = acc
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(std::hint::black_box(i) | 1);
        std::hint::black_box(acc ^ (acc >> 29))
    }

    #[inline(never)]
    fn cpu_only(rounds: u64) -> u64 {
        let mut acc = std::hint::black_box(0x9E37_79B9_7F4A_7C15_u64);
        for i in 0..rounds {
            acc = cpu_only_round(acc, i);
        }
        std::hint::black_box(acc)
    }

    /// Rounds of [`cpu_only`] per `burn` iteration.
    ///
    /// The two assertions share one burn window: every `burn` iteration spends time
    /// in [`cpu_only`] *and* in [`libc_only`], so time for one half is taken from
    /// the other. A higher value gives more margin to the in-binary assertion. A
    /// lower value leaves more of the window inside libc.
    ///
    /// The value affects how long the test takes, not whether it passes. The window
    /// grows until both halves have been sampled (see the test), so a half with few
    /// samples costs more slices of [`BURN_SLICE`]. Keep it near the balance point
    /// all the same: a value that leaves one half two orders of magnitude smaller
    /// spends most of [`CONVERGE_TIMEOUT`].
    ///
    /// Measured with 3 runs per cell, darwin/arm64, opt0, `burn(4, 1500ms)`, idle.
    /// The events are sample *events* (`Sample::value`, not distinct stacks) in a
    /// window of ~1000 events:
    ///
    /// | rounds | `cpu_only` stacks | `cpu_only` events | `libc_only` events |
    /// |---|---|---|---|
    /// | 25_000 | 6-14 | 6-20 | 155-169 |
    /// | 100_000 | 22-25 | 50-85 | 125-130 |
    /// | **250_000** | **27** | **142-164** | **70-87** |
    /// | 500_000 | 28 | 229-247 | 33-43 |
    /// | 1_000_000 | 28 | 227-281 | 21-31 |
    ///
    /// At 250_000 the two halves are within ~2x of each other. 25_000 leaves
    /// `cpu_only` at ~1% of the window. 500_000 takes `libc_only` down toward the
    /// level that can give zero stacks on a linux/amd64 runner (see
    /// [`LIBC_COPY_BYTES`]).
    ///
    /// The split depends on the allocator and on memory bandwidth, so it differs on
    /// the Linux targets. For that reason the test does not depend on this value to
    /// pass.
    const CPU_ROUNDS: u64 = 250_000;

    /// Substring identifying an in-binary frame: matches both [`cpu_only`] and
    /// [`cpu_only_round`], because which of the two a given build surfaces
    /// depends on the optimization level (see [`cpu_only`]).
    const CPU_NEEDLE: &str = "cpu_only";

    /// CPU burned with the leaf PC *inside the C library* for essentially the
    /// whole call: a large `memcpy` per round, with no heph instruction between
    /// the two ends of it.
    ///
    /// A sample here is interrupted inside `memmove`, so an [`UNWIND_BLOCKLIST`]
    /// that named the C library would match its PC and drop it before the walk.
    /// Without such an entry the sample survives. The frame-pointer walk starts at
    /// the return address in the innermost frame record, never inside the
    /// interrupted function, so it attributes the sample to this function.
    ///
    /// `#[inline(never)]` so there is a frame to name, and `black_box` on both
    /// buffers so the copy is not elided or hoisted out of the loop.
    #[inline(never)]
    fn libc_only(src: &[u8], dst: &mut [u8]) {
        for _ in 0..LIBC_COPIES_PER_ROUND {
            dst.copy_from_slice(std::hint::black_box(src));
            std::hint::black_box(&dst[0]);
        }
    }

    /// Substring identifying the libc-leaf frame ([`libc_only`]).
    const LIBC_NEEDLE: &str = "libc_only";

    /// Bytes per copy, and copies per [`burn`] round.
    ///
    /// They make the libc half a large share of the window. 8 x 4 MiB = 32 MiB per
    /// round puts the two halves within the same order of magnitude. A single 1 MiB
    /// copy per round is too little: it is roughly 30k cycles, and it gave **zero**
    /// stacks on a linux/amd64 runner, where the whole profile has fewer samples
    /// than on darwin/arm64.
    ///
    /// Both halves run in the same round, so **changing this changes the split**.
    /// Measure [`CPU_ROUNDS`] again after a change here, or the test gets slow.
    const LIBC_COPY_BYTES: usize = 4 << 20;
    const LIBC_COPIES_PER_ROUND: usize = 8;

    /// Keep `threads` threads busy for `at_least`, in two deliberately different
    /// places: **inside libc** (allocator churn, syscalls, thread create/join) and
    /// **inside this binary's own text** ([`cpu_only`]).
    ///
    /// Each part serves a different assertion:
    ///
    /// - The libc churn interrupts a thread that is already inside `malloc`, the
    ///   dynamic loader, or a syscall stub. Those are the states in which an
    ///   unwinder-based tracer can fault. A pure integer loop, with a shallow stack
    ///   and its leaf PC in this binary, does not reach them. This does *not*
    ///   reproduce that fault: it fires on neither darwin/arm64 nor linux/arm64,
    ///   blocklist off, under 32 threads of concurrent `Backtrace::force_capture` +
    ///   `dlopen`/`dlclose` + allocator churn for 20s. The test shows only that the
    ///   process survives being profiled, so keep the churn large.
    /// - [`cpu_only`] serves the assertion that the profile has heph frames in it.
    ///   It is the one leaf whose attribution does not depend on the blocklist. So
    ///   it separates "the sampler stopped working" from "libc samples are being
    ///   dropped".
    /// - [`libc_only`] is a leaf that stays inside libc for essentially its whole
    ///   duration, and it checks what the blocklist holds. If the C library is added
    ///   to [`UNWIND_BLOCKLIST`], it disappears from the profile, while [`cpu_only`]
    ///   stays.
    ///
    /// Every thread runs all the parts in turn, so it does not matter which thread
    /// gets `SIGPROF`. The kernel delivers a process-directed timer signal to *some*
    /// eligible thread, and on Darwin that is often not the one that burns the most
    /// CPU.
    ///
    /// The test calls this once per slice of its loop, so `at_least` is
    /// [`BURN_SLICE`] and not the whole sampling budget.
    fn burn(threads: usize, at_least: Duration) {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::spawn(move || {
                    let start = Instant::now();
                    let src = vec![0xA5u8; LIBC_COPY_BYTES];
                    let mut dst = vec![0u8; LIBC_COPY_BYTES];
                    while start.elapsed() < at_least {
                        // The libc-leaf half: a leaf PC that stays inside
                        // `memmove`. See this function's docs.
                        libc_only(&src, &mut dst);
                        // Allocator churn across size classes: malloc/free, and
                        // large sizes push glibc into mmap/munmap.
                        let mut kept: Vec<Vec<u8>> = Vec::new();
                        for i in 0..64usize {
                            let byte = u8::try_from(i % 256).unwrap_or(0);
                            kept.push(vec![byte; 1 << (6 + (i % 12))]);
                        }
                        kept.retain(|v| v.len() % 3 == 0);
                        // Syscalls, and string formatting on top of the allocator.
                        for _ in 0..16 {
                            drop(std::fs::metadata(
                                std::env::current_exe().unwrap_or_default(),
                            ));
                        }
                        // Nested thread create/join: pthread + loader paths, and
                        // it deepens the stack the sampler has to walk.
                        let inner = std::thread::spawn(|| format!("{:?}", Instant::now()));
                        drop(inner.join());
                        // The in-binary half: a leaf that no blocklist entry can
                        // match. See this function's docs.
                        std::hint::black_box(cpu_only(CPU_ROUNDS));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("burn thread must not panic");
        }
    }

    /// How many of `profile`'s **sample entries** name a function containing
    /// `needle` anywhere in their stack.
    ///
    /// Entries, not sampling events: pprof collapses identical stacks into one
    /// `Sample` carrying a count, so this is a count of *distinct stacks* and the
    /// number of `SIGPROF` deliveries behind it is larger.
    ///
    /// Walks pprof's id indirection (sample → location → line → function → string
    /// table) rather than indexing by position: ids are not promised to be their
    /// index plus one, and a profile that renumbered them would otherwise make
    /// this silently answer zero.
    fn stacks_naming(profile: &pprof::protos::Profile, needle: &str) -> usize {
        use std::collections::{HashMap, HashSet};
        let names: HashMap<u64, &str> = profile
            .function
            .iter()
            .filter_map(|f| {
                let idx = usize::try_from(f.name).ok()?;
                Some((f.id, profile.string_table.get(idx)?.as_str()))
            })
            .collect();
        let hits: HashSet<u64> = profile
            .location
            .iter()
            .filter(|loc| {
                loc.line.iter().any(|l| {
                    names
                        .get(&l.function_id)
                        .is_some_and(|n| n.contains(needle))
                })
            })
            .map(|loc| loc.id)
            .collect();
        profile
            .sample
            .iter()
            .filter(|s| s.location_id.iter().any(|id| hits.contains(id)))
            .count()
    }

    /// Resolve the shared object owning `sym`, as the dynamic loader sees it. This
    /// is the name `pprof` matches [`UNWIND_BLOCKLIST`] against.
    fn owning_object(sym: *const std::ffi::c_void) -> Option<String> {
        // SAFETY: `Dl_info` is a plain C struct of pointers and integers, for
        // which all-zero is a valid initial state; `dladdr` fills it.
        let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
        // SAFETY: `sym` is a code address and `info` is a live, correctly-typed
        // out-param. `dladdr` only writes through it.
        let found = unsafe { libc::dladdr(sym, &mut info) };
        if found == 0 || info.dli_fname.is_null() {
            return None;
        }
        // SAFETY: `dladdr` succeeded and `dli_fname` is non-null, so it points at
        // a NUL-terminated string owned by the loader and valid for this read.
        let name = unsafe { std::ffi::CStr::from_ptr(info.dli_fname) };
        Some(name.to_string_lossy().into_owned())
    }

    fn blocklisted(path: &str) -> bool {
        UNWIND_BLOCKLIST.iter().any(|b| path.contains(b))
    }

    /// This build must carry frame pointers, and heph must know that it does.
    ///
    /// The whole stack walk depends on it (see [`start`]), and nothing else reports
    /// a break in the wiring. Without `-Cforce-frame-pointers=yes` in
    /// `.cargo/config.toml`, the frame chain is whatever the register held. If
    /// `build.rs::frame_pointers` breaks, the cfg goes missing while the flag is
    /// still passed. `--pprof-cpu` is then a hard error on a build that could be
    /// profiled.
    ///
    /// The test asserts the cfg and not the codegen on purpose. The test binary is
    /// built at `opt-level = 0`, where rustc keeps frame pointers anyway, so a test
    /// that walked its own frame chain would pass with the flag removed. The cfg
    /// follows the flag.
    ///
    /// Only the **Linux** runs of this test can fail. On aarch64-apple-darwin the
    /// platform ABI reserves x29 for the frame record, so `build.rs` sets the cfg
    /// unconditionally. A green macOS run therefore proves nothing.
    #[test]
    fn this_build_has_frame_pointers() {
        assert!(
            have_frame_pointers(),
            "cfg(heph_frame_pointers) is unset: either `.cargo/config.toml` no longer \
             passes -Cforce-frame-pointers=yes (CPU profiles would be fabricated), or \
             build.rs stopped recognising the flag (--pprof-cpu now refuses to start)"
        );
    }

    /// The blocklist must name neither the C library nor the main binary.
    ///
    /// Both mistakes are silent. `pprof` applies these substrings to the
    /// *interrupted PC* as well as to each walked frame, and discards a sample whose
    /// PC matches. So an entry that names the C library deletes every sample taken
    /// in `malloc`, `memcpy`, or a syscall stub. On a warm 85k-target resolution
    /// that is roughly half the profile. An entry that names the main binary deletes
    /// every heph frame, so `--pprof-cpu` writes empty profiles.
    ///
    /// `str::contains` is case-sensitive, so a lowercase `libsystem` entry does not
    /// match `libSystem.B.dylib`. The C library is checked under both spellings, so
    /// an entry in either case fails this test.
    ///
    /// The walk is safe without an entry for the C library: see
    /// [`UNWIND_BLOCKLIST`]. This test checks only the list.
    /// [`sampling_a_busy_process_yields_a_profile_without_crashing`] asserts the
    /// behaviour.
    ///
    /// A static build resolves `malloc` to the executable itself, which satisfies
    /// both halves here for the wrong reason; that build has no separate C library
    /// to distinguish.
    #[test]
    fn blocklist_spares_the_c_library_and_the_main_binary() {
        let libc_obj = owning_object(libc::malloc as *const std::ffi::c_void)
            .expect("dladdr must resolve malloc");
        assert!(
            !blocklisted(&libc_obj),
            "UNWIND_BLOCKLIST covers the loaded C library ({libc_obj}); every sample \
             interrupted in malloc/memcpy/a syscall stub — about half of a warm \
             resolution's CPU — is discarded before it is ever walked"
        );

        let own_obj = owning_object(blocklisted as *const std::ffi::c_void)
            .expect("dladdr must resolve a local function");
        assert!(
            !blocklisted(&own_obj),
            "UNWIND_BLOCKLIST matches the main binary ({own_obj}); \
             every heph sample would be dropped"
        );
    }

    fn sym(name: &str) -> Symbol {
        Symbol {
            name: Some(name.as_bytes().to_vec()),
            addr: None,
            lineno: None,
            filename: None,
        }
    }

    fn frames(groups: Vec<Vec<Symbol>>) -> pprof::Frames {
        pprof::Frames {
            frames: groups,
            thread_name: "test".to_string(),
            thread_id: 0,
            sample_timestamp: std::time::SystemTime::UNIX_EPOCH,
        }
    }

    /// The exit-time report drops pure-runtime frames and keeps heph's own.
    ///
    /// That report is what `--pprof-cpu` writes when nobody sends a signal.
    #[test]
    fn filter_runtime_frames_drops_runtime_and_keeps_app_frames() {
        let mut f = frames(vec![
            vec![sym("tokio::runtime::park::park")],
            vec![sym("heph::engine::result::result_addr")],
            vec![sym("std::thread::spawn")],
        ]);
        filter_runtime_frames(&mut f);
        let kept: Vec<String> = f.frames.iter().map(|g| g[0].name()).collect();
        assert_eq!(kept, vec!["heph::engine::result::result_addr".to_string()]);
    }

    /// The rules are matched against `Symbol::name()`, which demangles first, so
    /// they must match the mangled symbols that a real profile carries.
    #[test]
    fn filter_runtime_frames_matches_mangled_symbols() {
        let mut f = frames(vec![vec![sym(
            "_ZN5tokio7runtime4park4park17h0123456789abcdefE",
        )]]);
        filter_runtime_frames(&mut f);
        assert!(
            f.frames.is_empty(),
            "mangled runtime symbol survived the filter: demangling is not being applied"
        );
    }

    /// An inline group is dropped if *any* symbol in it is runtime, so a heph
    /// frame with an inlined tokio call disappears from the exit-time report. The
    /// test records this surprising result of `all()`. It does not claim that the
    /// result is the right choice.
    #[test]
    fn filter_runtime_frames_drops_a_whole_inline_group() {
        let mut f = frames(vec![vec![
            sym("heph::engine::execute::run"),
            sym("tokio::task::spawn_blocking"),
        ]]);
        filter_runtime_frames(&mut f);
        assert!(f.frames.is_empty());
    }

    /// Threads kept busy while sampling.
    const BURN_THREADS: usize = 4;

    /// How long [`burn`] runs before the profile is re-read.
    ///
    /// `SIGPROF` is *process*-directed, so 199 Hz is 199 deliveries per second no
    /// matter how many threads burn. A slice is ~100 samples, split between the two
    /// halves and then deduped into distinct stacks. It is short so that a healthy
    /// run stops early, and long enough that the watcher's 200ms tick and the encode
    /// are not most of the slice.
    const BURN_SLICE: Duration = Duration::from_millis(500);

    /// How long to wait for the watcher to write a *new* profile after a dump
    /// request, before burning another slice and asking again.
    ///
    /// The watcher polls on a 200ms tick and then encodes, so a request that lands
    /// just after a tick waits for the next one. When this timeout expires, the test
    /// does not fail: it burns one more slice, and [`CONVERGE_TIMEOUT`] bounds the
    /// loop.
    const DUMP_WAIT: Duration = Duration::from_secs(3);

    /// Limit on the whole loop that burns, dumps and looks at the profile.
    ///
    /// Only a broken sampler reaches it, and the test then fails in bounded time. A
    /// healthy run on any supported target finishes in the first slice or two.
    const CONVERGE_TIMEOUT: Duration = Duration::from_secs(30);

    /// Wait for a dump *newer than* `previous` to land at `path`, up to `deadline`.
    ///
    /// Only the bytes can tell a new dump from the old one. The watcher clears the
    /// request flag before it builds the report, so the flag says "seen", not
    /// "written". The bytes are enough, because the profile accumulates over the
    /// guard's whole lifetime: a dump with a new sample differs in the encoding. Two
    /// identical dumps mean that no new samples were recorded.
    fn await_dump(path: &Path, previous: Option<&[u8]>, deadline: Instant) -> Option<Vec<u8>> {
        while Instant::now() < deadline {
            if let Ok(content) = std::fs::read(path)
                && previous != Some(content.as_slice())
            {
                return Some(content);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        None
    }

    /// Profiling a busy multi-threaded process must produce a decodable profile
    /// with heph's own frames in it.
    ///
    /// A `SIGPROF` handler that calls the DWARF unwinder can segfault the process it
    /// profiles, within seconds of startup on a wide run. Such a crash takes this
    /// whole test binary down, so the test needs no assertion for it.
    ///
    /// The assertions on names catch two silent failures. An [`UNWIND_BLOCKLIST`]
    /// that matches the main binary drops every sample. A frame-pointer walk on a
    /// build without frame pointers reports stacks that never name this binary's own
    /// functions. In both cases `--pprof-cpu` writes a useless profile and reports
    /// no error.
    ///
    /// The test asserts on [`cpu_only`] by name, not on "the profile is non-empty".
    /// A single libc sample makes a profile non-empty even when every heph frame is
    /// dropped.
    ///
    /// **The sampling window grows until both names appear.** With a fixed window
    /// the test would be flaky: 199 process-directed deliveries per second give a
    /// 1.5s window ~300 samples, split between two workloads. Their relative sizes
    /// depend on the allocator, on memory bandwidth, and on what else the runner
    /// does, so the smaller half can get zero samples in a healthy profile. No value
    /// of [`CPU_ROUNDS`] or [`LIBC_COPY_BYTES`] fixes that, because the halves share
    /// one window.
    ///
    /// So the test burns a [`BURN_SLICE`], dumps and looks, until both names appear
    /// or [`CONVERGE_TIMEOUT`] expires. A slow or loaded runner takes more slices,
    /// and a broken sampler still fails in bounded time.
    ///
    /// **Only one test in this binary may call [`start`].** pprof's `PROFILER` is
    /// a process singleton: a concurrent second `start` fails with
    /// `Error::Running`, and a sequential one would silently profile under the
    /// previous run's state. The other tests check the deterministic properties
    /// without the sampler, so that this stays the only one.
    #[test]
    fn sampling_a_busy_process_yields_a_profile_without_crashing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("cpu.pb");

        let watcher = start(path.clone()).expect("start profiler");

        let started = Instant::now();
        let deadline = started + CONVERGE_TIMEOUT;
        let mut snapshot: Option<Vec<u8>> = None;
        let mut profile: Option<pprof::protos::Profile> = None;
        let mut slices = 0usize;
        let (mut in_binary, mut in_libc) = (0usize, 0usize);
        while Instant::now() < deadline {
            slices += 1;
            burn(BURN_THREADS, BURN_SLICE);
            request_dump();

            // A slice whose dump never lands is not a failure: burn another and ask
            // again, until the outer deadline.
            let wait_until = deadline.min(Instant::now() + DUMP_WAIT);
            let Some(content) = await_dump(&path, snapshot.as_deref(), wait_until) else {
                continue;
            };
            // Unlike a missing dump, this is a failure. `write_atomic` renames into
            // place, so every read sees one whole profile or the previous one.
            let decoded = pprof::protos::Profile::decode(content.as_slice())
                .expect("on-demand dump must be a decodable pprof profile — never a partial write");
            in_binary = stacks_naming(&decoded, CPU_NEEDLE);
            in_libc = stacks_naming(&decoded, LIBC_NEEDLE);
            snapshot = Some(content);
            profile = Some(decoded);
            if in_binary > 0 && in_libc > 0 {
                break;
            }
        }
        let elapsed = started.elapsed();

        // Shut down before any assertion. An `assert!` that fails first would leave
        // the watcher thread looping with the `ProfilerGuard`, so SIGPROF would keep
        // firing for the rest of this test binary's life. The `TempDir` it writes to
        // would also be deleted.
        watcher.shutdown();
        let final_report = std::fs::read(&path);

        let profile = profile.unwrap_or_else(|| {
            panic!(
                "no profile at {} after {slices} slice(s) over {elapsed:?}: the watcher \
                 never wrote one, so no sample was ever taken and nothing else here can \
                 be judged",
                path.display()
            )
        });
        // The message depends on whether *anything* was sampled, because the two
        // states have different causes.
        assert!(
            in_binary > 0,
            "no stack named `{}` after {slices} slice(s) over {elapsed:?}, all of them \
             burning a large share of this process's CPU inside the main binary. {}",
            CPU_NEEDLE,
            if profile.sample.is_empty() {
                "The profile is empty: either UNWIND_BLOCKLIST now matches the main \
                 binary and every heph frame is being dropped, or the sampler \
                 collected nothing at all."
                    .to_string()
            } else {
                format!(
                    "The profile has {} distinct stack(s), so the sampler is \
                     working, but none of them is heph's: UNWIND_BLOCKLIST now \
                     matches the main binary (check \
                     `blocklist_spares_the_c_library_and_the_main_binary`, which \
                     goes red with this), the frames did not symbolize (a stripped \
                     build), `cpu_only`/`cpu_only_round` was renamed without \
                     updating CPU_NEEDLE, or this build folded both frames away. A \
                     merely unlucky split cannot get here: the window kept growing \
                     until CONVERGE_TIMEOUT.",
                    profile.sample.len()
                )
            }
        );

        // This checks what [`UNWIND_BLOCKLIST`] holds. A leaf that stays inside libc
        // for essentially its whole duration must still be sampled, and attributed
        // to the heph frame that called into libc. If the C library is added to the
        // blocklist, this goes to zero while the `cpu_only` assertion above still
        // passes.
        assert!(
            in_libc > 0,
            "no stack named `{LIBC_NEEDLE}` after {slices} slice(s) over {elapsed:?}, in \
             every one of which each thread spent most of its time inside \
             {LIBC_COPIES_PER_ROUND} x {LIBC_COPY_BYTES}-byte memmoves. The profile has \
             {} distinct stack(s) and {in_binary} naming `{CPU_NEEDLE}`, so the sampler \
             is working: UNWIND_BLOCKLIST covers the C library again, and every sample \
             interrupted in malloc/memcpy/a syscall is being discarded.",
            profile.sample.len()
        );

        // `shutdown` writes the filtered exit-time report, which is the profile the
        // flag produces when nobody sends a signal. It turns a watcher panic into a
        // `warn!`, so only this check can catch a failure there.
        let final_report = final_report.expect("exit-time report must be written on shutdown");
        pprof::protos::Profile::decode(final_report.as_slice())
            .expect("exit-time report must be a decodable pprof profile");
    }
}
