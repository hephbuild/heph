//! How a child process ended, and the signals heph sends to one.
//!
//! These types are in the leaf crate because two layers need them that do not
//! depend on each other. One is the driver contract (`hplugin`:
//! `ProcessFailed.exit`, `RunStdio::Inherit`). The other is the subprocess layer
//! (`execrunner`'s foreground spawn), which makes `kill` and `sigaction` calls
//! from them.
//!
//! Every signal number here is **local to the OS** and has a meaning only on the
//! host that produced it: SIGUSR1 is 10 on Linux and 30 on macOS. It passes
//! between heph and a plugin library in the same process, but never to another
//! machine. It is never stored: no cache entry, event or hash holds one.

/// How a process ended, when it did not succeed or when the caller needs the
/// status itself (an entrypoint's code is heph's exit code).
///
/// Not std's `ExitStatus`: that has no portable constructor, so it cannot be built
/// from a plugin's message, and its `Display` text can change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Exit {
    /// Exited with this status.
    Code(i32),
    /// Killed by this signal number.
    Signal(i32),
}

impl Exit {
    /// The status of a finished `std` child. `None` for a stopped process, which
    /// `wait` does not report without `WUNTRACED`.
    pub fn from_std(status: std::process::ExitStatus) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt as _;
        match (status.code(), status.signal()) {
            (Some(code), _) => Some(Exit::Code(code)),
            (None, Some(sig)) => Some(Exit::Signal(sig)),
            (None, None) => None,
        }
    }

    /// Whether a process can end a failed run with this status. That is a code from
    /// 1 to 255, which is all a wait status can hold, or a signal whose default
    /// action terminates.
    ///
    /// A driver, for example a plugin's, can report another status: code 0 or 300,
    /// or a SIGSTOP or SIGCHLD, which end no process. Then it reports a failure of
    /// heph and not of the process.
    pub fn is_failure_status(self) -> bool {
        match self {
            Exit::Code(code) => (1..=255).contains(&code),
            Exit::Signal(sig) => (1..=MAX_SIGNAL).contains(&sig) && !NON_TERMINATING.contains(&sig),
        }
    }

    /// How an entrypoint's tool ended, as `heph run` prints it on stderr after
    /// `✗ //t · `. It is `exit status: N` or `killed by signal N (NAME)`, without
    /// the name for a signal that has no common one.
    ///
    /// This format is documented (`docs/ENTRYPOINTS.md`) and must not change. heph
    /// exits 1 or 130 whatever the tool's status is, so only this line tells it.
    pub fn tool_end(self) -> String {
        match self {
            Exit::Code(code) => format!("exit status: {code}"),
            Exit::Signal(sig) => match crate::failure::signal_name(sig) {
                Some(name) => format!("killed by signal {sig} ({name})"),
                None => format!("killed by signal {sig}"),
            },
        }
    }
}

/// The text of a status, in std's words: `exit status: 3` or `signal: 9`.
/// `ProcessFailed.status` and the `exit_status` event field use it, whether heph
/// or a plugin ran the process. It has no signal name and no `(core dumped)`,
/// because a status that comes from a plugin does not hold them.
impl std::fmt::Display for Exit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Exit::Code(code) => write!(f, "exit status: {code}"),
            Exit::Signal(sig) => write!(f, "signal: {sig}"),
        }
    }
}

/// Signals whose default action is to stop, to continue or to do nothing. They
/// terminate no process.
const NON_TERMINATING: &[libc::c_int] = &[
    libc::SIGSTOP,
    libc::SIGTSTP,
    libc::SIGTTIN,
    libc::SIGTTOU,
    libc::SIGCONT,
    libc::SIGCHLD,
    libc::SIGWINCH,
    libc::SIGURG,
    #[cfg(target_os = "macos")]
    libc::SIGINFO,
];

/// An OS signal number. It is a type of its own, so that code cannot confuse it
/// with an exit code or a pid. It is local to the OS (see the module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Signal(i32);

impl Signal {
    /// Wrap a raw signal number (`libc::SIGTERM`, …). It checks nothing: `kill`
    /// and `sigaction` refuse a number that is out of range.
    pub const fn from_raw(signo: i32) -> Self {
        Self(signo)
    }

    /// The raw signal number, for `kill(2)` and `sigaction(2)`.
    pub const fn as_raw(self) -> i32 {
        self.0
    }
}

/// What a signal's disposition is set to in a child before it execs.
///
/// These are the only two that survive `execve`: the kernel resets a handler to
/// the default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Disposition {
    /// `SIG_DFL`.
    Default,
    /// `SIG_IGN`: the child inherits the signal ignored, as under `nohup`.
    Ignore,
}

/// The state of heph's caller that a program gets back when it runs in the caller's
/// terminal.
///
/// The host records it at startup and sends it with the run, in the driver
/// contract's `Foreground`, which implements this trait. The foreground spawn
/// restores it in the child (`ForegroundCommand::with_foreground`). The trait is in
/// the leaf crate because neither of those two crates depends on the other.
pub trait CallerState {
    /// Dispositions to set in the child before it execs.
    fn dispositions(&self) -> &[(Signal, Disposition)];
    /// The `RLIMIT_NOFILE` soft limit to set. `None` leaves the limit as it is.
    fn nofile(&self) -> Option<u64>;
    /// The signals to block in the child.
    fn blocked(&self) -> &[Signal];
    /// What to run once the child has been reaped ([`ToolExited`]), if anything.
    fn on_exit(&self) -> Option<&ToolExited> {
        None
    }
}

/// A hook that runs once, when the program that heph gave the terminal to has
/// exited. After it, a signal that heph receives does not change how heph exits,
/// even while the run still cleans up.
///
/// The code that reaps the program fires the hook. That is the foreground wait
/// (`ForegroundChild::wait`), which drivers of plugin libraries use too, or a
/// driver that decides its outcome after the wait and fires the hook itself. It
/// must not wait until the run returns: a TERM that arrives after the tool's exit
/// would then look as if the user had cancelled the tool.
///
/// Clones share one hook: the first [`fire`](Self::fire) runs it, and every later
/// one does nothing. So the run's `Foreground` and the spawn that took it from
/// there can both hold it.
#[derive(Clone)]
pub struct ToolExited(std::sync::Arc<std::sync::Mutex<Option<ToolExitedFn>>>);

type ToolExitedFn = Box<dyn FnOnce() + Send>;

impl ToolExited {
    pub fn new(f: impl FnOnce() + Send + 'static) -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Some(Box::new(
            f,
        )))))
    }

    /// Run the hook, unless a clone already did.
    pub fn fire(&self) {
        // Taken out before it runs: the hook never runs under the lock.
        let f = self.0.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(f) = f {
            f();
        }
    }
}

impl std::fmt::Debug for ToolExited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ToolExited")
    }
}

/// The signals whose inherited disposition heph records. They are the signals that
/// heph itself changes, and PIPE (see [`record_inherited`]). heph ignores TTOU and
/// TTIN at startup, handles INT, QUIT, USR1 and USR2, and its relay handles TERM,
/// HUP and WINCH.
const RECORDED_SIGNALS: [libc::c_int; 10] = [
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGHUP,
    libc::SIGTERM,
    libc::SIGPIPE,
    libc::SIGTTOU,
    libc::SIGTTIN,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGWINCH,
];

/// What heph was started with, before it changed any of it.
#[derive(Debug)]
struct Inherited {
    dispositions: Vec<(Signal, Disposition)>,
    /// The soft `RLIMIT_NOFILE`, or `None` when it could not be read.
    nofile: Option<libc::rlim_t>,
    /// The signals that heph's caller blocked, read from the thread's mask.
    /// `execve` keeps the mask, and nothing in heph changes it before `main`.
    blocked: Vec<Signal>,
}

static INHERITED: std::sync::OnceLock<Inherited> = std::sync::OnceLock::new();

/// SIGPIPE's disposition as the caller gave it: 0 for not noted, 1 for default, 2
/// for ignored. See [`note_inherited_sigpipe`].
static INHERITED_SIGPIPE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Note SIGPIPE's disposition before std's runtime setup sets it to `SIG_IGN`.
///
/// Call it from a constructor that runs before `main`: an `.init_array` or
/// `__mod_init_func` entry. The loader runs those before std's `lang_start`
/// ignores SIGPIPE. It only reads the disposition and stores an atomic, so it is
/// sound that early. Where nothing calls it (a library, a test binary), SIGPIPE is
/// recorded as [`Disposition::Default`].
pub fn note_inherited_sigpipe() {
    let noted = if is_ignored(libc::SIGPIPE) { 2 } else { 1 };
    INHERITED_SIGPIPE.store(noted, std::sync::atomic::Ordering::Relaxed);
}

/// The highest signal number that a mask can hold.
#[cfg(target_os = "linux")]
const MAX_SIGNAL: libc::c_int = 64;
#[cfg(target_os = "macos")]
const MAX_SIGNAL: libc::c_int = 31;

/// Record the signal dispositions, the signal mask and the open-file soft limit
/// that this process inherited. A program that heph runs in the caller's terminal
/// gets them back, and not the ones that heph set for itself.
///
/// Call it once at the start of `main`, on the main thread, before anything
/// changes a signal or the limit. A later call keeps the first record. Rust
/// ignores SIGPIPE before `main`, so its record is what
/// [`note_inherited_sigpipe`] saw, or [`Disposition::Default`] if nothing called
/// that.
pub fn record_inherited() {
    INHERITED.get_or_init(|| {
        let dispositions = RECORDED_SIGNALS
            .iter()
            .map(|&sig| {
                let ignored = if sig == libc::SIGPIPE {
                    INHERITED_SIGPIPE.load(std::sync::atomic::Ordering::Relaxed) == 2
                } else {
                    is_ignored(sig)
                };
                let disposition = if ignored {
                    Disposition::Ignore
                } else {
                    Disposition::Default
                };
                (Signal::from_raw(sig), disposition)
            })
            .collect();
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid resource and a pointer to a live `rlimit`.
        let nofile = (unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0)
            .then_some(lim.rlim_cur);
        Inherited {
            dispositions,
            nofile,
            blocked: current_mask(),
        }
    });
}

/// The calling thread's blocked signals.
fn current_mask() -> Vec<Signal> {
    // SAFETY: an all-zero `sigset_t` is a valid out-parameter.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: a null new set only queries; `set` is live and writable.
    if unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut set) } != 0 {
        return Vec::new();
    }
    (1..=MAX_SIGNAL)
        // SAFETY: `set` was filled in above; an out-of-range number is 0 or -1.
        .filter(|&sig| unsafe { libc::sigismember(&set, sig) } == 1)
        .map(Signal::from_raw)
        .collect()
}

/// A signal mask that holds exactly `blocked`. The parent builds it, so a
/// `pre_exec` only has to install it ([`set_mask_for_exec`]).
pub fn mask_of(blocked: &[Signal]) -> libc::sigset_t {
    // SAFETY: an all-zero `sigset_t` is valid storage for `sigemptyset`.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is live and writable.
    unsafe { libc::sigemptyset(&mut set) };
    for sig in blocked {
        // SAFETY: as above; an invalid number is refused with EINVAL, leaving
        // the set as it was.
        unsafe { libc::sigaddset(&mut set, sig.as_raw()) };
    }
    set
}

/// Install `mask` as the calling thread's signal mask. It is async-signal-safe and
/// does not allocate, so a `pre_exec` can call it. std clears the mask in every
/// child before its `pre_exec` closures run, so one must put the caller's back.
pub fn set_mask_for_exec(mask: &libc::sigset_t) {
    // SAFETY: `mask` is a live, initialized set; a failure leaves the mask as
    // it was, which is all a caller could do anyway.
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, mask, std::ptr::null_mut()) };
}

/// Whether `sig` is currently `SIG_IGN`. Reads the disposition without
/// changing it.
fn is_ignored(sig: libc::c_int) -> bool {
    // SAFETY: an all-zero `sigaction` is a valid out-parameter.
    let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: a null new action only queries; `old` is live and writable.
    let rc = unsafe { libc::sigaction(sig, std::ptr::null(), &mut old) };
    rc == 0 && old.sa_sigaction == libc::SIG_IGN
}

/// The dispositions [`record_inherited`] recorded. Empty when nothing was recorded
/// (a library, a test, a cdylib).
pub fn inherited_dispositions() -> &'static [(Signal, Disposition)] {
    INHERITED.get().map_or(&[], |i| i.dispositions.as_slice())
}

/// The open-file soft limit [`record_inherited`] recorded.
pub fn inherited_nofile() -> Option<libc::rlim_t> {
    INHERITED.get()?.nofile
}

/// The blocked signals [`record_inherited`] recorded. Empty when nothing was
/// recorded.
pub fn inherited_blocked() -> &'static [Signal] {
    INHERITED.get().map_or(&[], |i| i.blocked.as_slice())
}

/// Put back what [`record_inherited`] recorded in *this* process: the
/// dispositions, the signal mask and the open-file soft limit. The self-upgrade
/// calls it right before it replaces the process with `execve`. The new image then
/// records what the caller gave, and not what this process changed.
///
/// It allocates nothing and calls only async-signal-safe functions, so a
/// `pre_exec` can call it. It does nothing when nothing was recorded.
pub fn restore_inherited_for_exec() {
    let Some(inherited) = INHERITED.get() else {
        return;
    };
    for &(sig, disposition) in &inherited.dispositions {
        let handler = match disposition {
            Disposition::Default => libc::SIG_DFL,
            Disposition::Ignore => libc::SIG_IGN,
        };
        // SAFETY: `signal(2)` with a default or ignore disposition.
        unsafe { libc::signal(sig.as_raw(), handler) };
    }
    set_mask_for_exec(&mask_of(&inherited.blocked));
    if let Some(cur) = inherited.nofile {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid resource and a pointer to a live `rlimit`.
        if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) } == 0 {
            lim.rlim_cur = cur.min(lim.rlim_max);
            // SAFETY: lowering the soft limit under the hard one.
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt as _;

    /// The run's `Foreground` and the spawn that took the hook from it may both
    /// fire it.
    #[test]
    fn tool_exited_runs_once_across_clones() {
        let runs = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook = ToolExited::new({
            let runs = std::sync::Arc::clone(&runs);
            move || {
                runs.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        });
        let clone = hook.clone();
        clone.fire();
        hook.fire();
        clone.fire();
        assert_eq!(runs.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn tool_end_names_the_signal() {
        assert_eq!(Exit::Code(4).tool_end(), "exit status: 4");
        assert_eq!(
            Exit::Signal(libc::SIGINT).tool_end(),
            format!("killed by signal {} (SIGINT)", libc::SIGINT)
        );
        assert_eq!(
            Exit::Signal(libc::SIGKILL).tool_end(),
            format!("killed by signal {} (SIGKILL)", libc::SIGKILL)
        );
        assert_eq!(Exit::Signal(64).tool_end(), "killed by signal 64");
    }

    /// Which statuses a failed process can end with, and which it cannot.
    #[test]
    fn failure_status_table() {
        let rows = [
            (Exit::Code(1), true),
            (Exit::Code(255), true),
            (Exit::Code(0), false),
            (Exit::Code(256), false),
            (Exit::Code(300), false),
            (Exit::Code(-1), false),
            (Exit::Signal(libc::SIGTERM), true),
            (Exit::Signal(libc::SIGKILL), true),
            (Exit::Signal(libc::SIGSEGV), true),
            (Exit::Signal(libc::SIGSTOP), false),
            (Exit::Signal(libc::SIGTSTP), false),
            (Exit::Signal(libc::SIGCHLD), false),
            (Exit::Signal(libc::SIGWINCH), false),
            (Exit::Signal(0), false),
            (Exit::Signal(-15), false),
            (Exit::Signal(MAX_SIGNAL + 1), false),
        ];
        for (exit, want) in rows {
            assert_eq!(exit.is_failure_status(), want, "{exit:?}");
        }
    }

    /// Set in the re-executed copy of this test binary, which changes its own
    /// dispositions. In the shared test process, that would affect every parallel
    /// test.
    const RECORD_CHILD: &str = "HEPH_CORE_RECORD_INHERITED_CHILD";

    /// The record holds what the caller gave. Later changes do not affect it, and
    /// restoring puts the recorded state back.
    ///
    /// SIGPIPE is recorded as default here. Rust ignores it before `main`, and only
    /// heph's binary notes it before that. `entrypoint_keeps_inherited_dispositions`
    /// in `bin-e2e` tests that case.
    #[test]
    fn record_inherited_reads_what_the_caller_gave() {
        if std::env::var_os(RECORD_CHILD).is_some() {
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        use std::os::unix::process::CommandExt as _;
        // As under `nohup`, the child starts with ignored signals: SIGINT and
        // SIGTTOU. SIGUSR1 is blocked, because `sh` and `exec` keep the mask.
        let mut cmd = std::process::Command::new("/bin/sh");
        let mask = mask_of(&[Signal::from_raw(libc::SIGUSR1)]);
        // SAFETY: only installs a mask built before the fork.
        unsafe {
            cmd.pre_exec(move || {
                set_mask_for_exec(&mask);
                Ok(())
            })
        };
        let out = cmd
            .args(["-c", "trap '' INT TTOU; exec \"$0\" \"$@\""])
            .arg(exe)
            .args([
                "--exact",
                "process::tests::record_inherited_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RECORD_CHILD, "1")
            .output()
            .expect("re-exec the test binary");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "{}\nstdout: {stdout}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("1 passed"), "child ran nothing: {stdout}");
    }

    /// Does something only in the re-executed binary (see [`RECORD_CHILD`]).
    #[test]
    fn record_inherited_child() {
        if std::env::var_os(RECORD_CHILD).is_none() {
            return;
        }
        record_inherited();
        let get = |sig| {
            inherited_dispositions()
                .iter()
                .find(|(s, _)| s.as_raw() == sig)
                .map(|&(_, d)| d)
        };
        assert_eq!(get(libc::SIGINT), Some(Disposition::Ignore));
        assert_eq!(get(libc::SIGTTOU), Some(Disposition::Ignore));
        assert_eq!(get(libc::SIGTTIN), Some(Disposition::Default));
        assert_eq!(get(libc::SIGTERM), Some(Disposition::Default));
        assert_eq!(get(libc::SIGPIPE), Some(Disposition::Default), "not noted");
        assert_eq!(inherited_dispositions().len(), RECORDED_SIGNALS.len());
        assert!(inherited_nofile().is_some());
        assert_eq!(
            inherited_blocked(),
            &[Signal::from_raw(libc::SIGUSR1)],
            "the caller's mask"
        );

        // heph changes signals after the record, for example TTIN and INT.
        // SAFETY: this re-executed process runs only this test.
        unsafe { libc::signal(libc::SIGTTIN, libc::SIG_IGN) };
        // SAFETY: as above.
        unsafe { libc::signal(libc::SIGINT, libc::SIG_DFL) };
        record_inherited();
        assert_eq!(
            get(libc::SIGTTIN),
            Some(Disposition::Default),
            "first record wins"
        );

        restore_inherited_for_exec();
        assert!(is_ignored(libc::SIGINT), "INT back to ignored");
        assert!(!is_ignored(libc::SIGTTIN), "TTIN back to default");
        assert!(is_ignored(libc::SIGTTOU), "TTOU stays ignored");

        // A mask changed after the record is put back too.
        set_mask_for_exec(&mask_of(&[]));
        assert!(current_mask().is_empty());
        restore_inherited_for_exec();
        assert_eq!(current_mask(), [Signal::from_raw(libc::SIGUSR1)]);
    }

    #[test]
    fn exit_from_std_reads_code_and_signal() {
        // Raw wait statuses: code 3 is `3 << 8`, signal 15 is `15`.
        assert_eq!(
            Exit::from_std(std::process::ExitStatus::from_raw(3 << 8)),
            Some(Exit::Code(3))
        );
        assert_eq!(
            Exit::from_std(std::process::ExitStatus::from_raw(15)),
            Some(Exit::Signal(15))
        );
    }
}
