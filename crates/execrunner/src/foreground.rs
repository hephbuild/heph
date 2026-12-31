//! Running a program in the caller's terminal, the way `system(3)` does.
//!
//! This is the only kind of spawn in heph that is *not* captured. The program
//! inherits heph's stdin, stdout and stderr: no pipe, no tee, no new session. It
//! runs in the cwd and with the env it is handed, and its exit status is reported
//! as a structured [`Exit`].
//!
//! A driver calls [`spawn_foreground`] when a run asks for `RunStdio::Inherit` or
//! `RunStdio::Pty`. The plugin SDK re-exports this module, so a third-party driver
//! gets the same terminal and signal behaviour as the exec driver.
//!
//! Every subprocess heph spawns goes through this crate. This module is the part
//! for the ones that run in the foreground.
//!
//! # The shared process group
//!
//! The child stays in heph's process group, exactly as under `system(3)`, so
//! terminal-generated signals (Ctrl-C, Ctrl-\, Ctrl-Z, the SIGHUP when the
//! terminal closes) reach it straight from the kernel. A signal addressed to
//! heph's *pid* alone does not. For those, the caller hands
//! [`ForegroundChild::wait`] a channel of signals to relay. The wait delivers each
//! with `kill(child.id(), signo)`, and skips the ones the terminal already
//! delivered to the shared group ([`should_relay`]).
//!
//! This process model is temporary: the plan is to give the tool a group of its
//! own. Every place that depends on the shared group has a comment that starts
//! with `Shared group:` and says what changes then.
//!
//! # On a PTY the host owns
//!
//! A command given a slave ([`ForegroundCommand::with_slave`]) runs in a session
//! of its own, with that slave as its fds 0–2 and its controlling terminal. The
//! kernel's terminal signals come from the PTY then, so the limits of the shared
//! group do not apply. Every relayed signal goes to the tool's group with
//! `killpg`, exactly once. [`ForegroundChild::wait_pty`] reports the tool's stops,
//! because nothing else can wake a tool that stopped itself in an orphaned group.

use crate::{PathPolicy, RunnerRef, SpawnedAs};
use hcore::hasync::Cancellable;
use hproc::proc_exec;
use std::ffi::OsString;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

pub use hcore::process::{Disposition, Exit, Signal, ToolExited};

/// The receiving end of a run's signal relay: the same type as the driver
/// contract's `SignalReceiver`. A closed channel means "no more signals",
/// never a cancel.
pub type SignalReceiver = tokio::sync::mpsc::UnboundedReceiver<Signal>;

/// Tells the host the tool stopped: the driver contract's `StopSender`.
pub type StopSender = tokio::sync::mpsc::UnboundedSender<()>;
/// The host's "continue the tool's group": the driver contract's
/// `ContinueReceiver`.
pub type ContinueReceiver = tokio::sync::mpsc::UnboundedReceiver<()>;

/// A program to run in the caller's terminal.
///
/// `#[non_exhaustive]`: built with [`ForegroundCommand::new`] and the `with_*`
/// setters, so a later field is not a source break for a third-party driver.
/// Not `Clone`: it can own a PTY slave, which moves exactly once.
#[derive(Debug)]
#[non_exhaustive]
pub struct ForegroundCommand {
    /// `argv[0]`. Without a `/` it is looked up on the `PATH` in `env` (after
    /// [`PathPolicy`] composed it), never on heph's.
    pub program: PathBuf,
    pub args: Vec<OsString>,
    /// The whole environment: nothing of heph's leaks in.
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Dispositions set in the child before it execs, after the defaults this
    /// spawn applies itself (see [`spawn_foreground`]). The caller's, as the
    /// host recorded them at startup.
    pub dispositions: Vec<(Signal, Disposition)>,
    /// The `RLIMIT_NOFILE` soft limit set in the child before it execs (capped
    /// at the hard limit): the caller's, as the host recorded it. `None`
    /// leaves the process's current limit.
    pub nofile: Option<u64>,
    /// The signals blocked in the child before it execs: the caller's mask.
    /// std clears the mask in every child, so empty means "none blocked".
    pub blocked: Vec<Signal>,
    /// Run on this PTY slave rather than heph's fds. [`spawn_foreground`]
    /// consumes it, closing heph's copy before it returns, however it returns.
    pub slave: Option<OwnedFd>,
    /// Tells the host that the tool has exited. [`ForegroundChild::wait`] fires
    /// it right after it reaps the child, unless the run's token was cancelled
    /// by then. [`with_foreground`](Self::with_foreground) takes it from the
    /// run's `Foreground`.
    ///
    /// A driver that still reads its token after the wait, as exec does, takes
    /// the hook out of the `Foreground` before that call. It then fires the hook
    /// itself once its outcome is settled, so a late signal cannot turn that
    /// outcome into a cancel.
    pub on_exit: Option<ToolExited>,
}

impl ForegroundCommand {
    pub fn new(
        program: impl Into<PathBuf>,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        cwd: impl Into<PathBuf>,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            env,
            cwd: cwd.into(),
            dispositions: Vec::new(),
            nofile: None,
            blocked: Vec::new(),
            slave: None,
            on_exit: None,
        }
    }

    /// Run on `slave`, in a session of its own: see the module docs.
    pub fn with_slave(mut self, slave: OwnedFd) -> Self {
        self.slave = Some(slave);
        self
    }

    /// Set everything of the caller's that the run carries in one call,
    /// `.with_foreground(&fg)` with the run's `Foreground`: dispositions,
    /// open-file limit, signal mask and the exit hook. A driver should set them
    /// this way, so that it also passes on a field added later.
    pub fn with_foreground(self, fg: &impl hcore::process::CallerState) -> Self {
        self.with_dispositions(fg.dispositions().to_vec())
            .with_nofile(fg.nofile())
            .with_blocked(fg.blocked().to_vec())
            .with_on_exit(fg.on_exit().cloned())
    }

    /// See [`on_exit`](Self::on_exit).
    pub fn with_on_exit(mut self, on_exit: Option<ToolExited>) -> Self {
        self.on_exit = on_exit;
        self
    }

    pub fn with_dispositions(mut self, dispositions: Vec<(Signal, Disposition)>) -> Self {
        self.dispositions = dispositions;
        self
    }

    pub fn with_nofile(mut self, nofile: Option<u64>) -> Self {
        self.nofile = nofile;
        self
    }

    pub fn with_blocked(mut self, blocked: Vec<Signal>) -> Self {
        self.blocked = blocked;
        self
    }
}

/// Signals reset to `SIG_DFL` in every foreground child before
/// [`ForegroundCommand::dispositions`] apply. heph ignores SIGTTOU/SIGTTIN for
/// its whole life, and an ignored disposition survives `exec`. SIGINT/SIGQUIT
/// are listed so that an ignore of them in heph cannot reach the child either.
/// A recorded `Ignore` for any of them (a `nohup`'d SIGINT) is applied again
/// after.
// Shared group: with the tool in its own group and the terminal handed over
// with `tcsetpgrp`, recheck SIGTTOU/SIGTTIN against the job-control setup.
const RESET_TO_DEFAULT: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGQUIT, libc::SIGTTOU, libc::SIGTTIN];

/// The `rlimit` to set in the child, computed in the parent so `pre_exec` only
/// makes the syscall. `recorded` is the soft limit the caller gave heph, not the
/// one heph raised: the host records it at the top of `main` and sends it with
/// the run. `None` when none was sent or nothing would change.
fn nofile_to_restore(recorded: Option<u64>) -> Option<libc::rlimit> {
    let recorded: libc::rlim_t = recorded?;
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid resource and a pointer to a live `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) } != 0 {
        return None;
    }
    let cur = recorded.min(now.rlim_max);
    (cur != now.rlim_cur).then_some(libc::rlimit {
        rlim_cur: cur,
        rlim_max: now.rlim_max,
    })
}

/// Spawn `cmd` in the caller's terminal under `runner`, composing `PATH` by
/// `path` exactly as a captured spawn would (`prefix ++ env's PATH ++ suffix`).
///
/// There are two error channels, as in [`crate::spawn_io_with_path`]. A failure to
/// resolve the runner is an `anyhow` error. A failure of the `execve` (or `chdir`)
/// stays a typed [`std::io::Error`], so the caller can branch on `NotFound` or
/// `E2BIG` and name what it configured.
///
/// The child inherits fds 0–2 as heph has them (a closed one stays closed),
/// does not `setsid`, and stays in heph's process group. In the child, before
/// exec, it resets [`RESET_TO_DEFAULT`] to `SIG_DFL`, applies `cmd`'s
/// dispositions, installs its signal mask and sets its `RLIMIT_NOFILE` soft
/// limit. Those are the caller's: the host recorded them
/// ([`hcore::process::record_inherited`]) and sent them with the run.
///
/// A cancel seen after the runner's prepare spawns nothing. The process
/// supervisor tracks the pid, so a SIGKILLed heph does not orphan the child. It
/// tracks the pid and not a pgid, because the child leads no group.
///
/// With a slave ([`ForegroundCommand::with_slave`]) the child's fds 0–2 are that
/// slave instead. The child calls `setsid`, takes the slave as its controlling
/// terminal, and is tracked by the group it then leads. A failure of the `setsid`
/// or of taking the terminal is the spawn's own error. Everything else above
/// holds.
pub async fn spawn_foreground(
    runner: RunnerRef<'_>,
    mut cmd: ForegroundCommand,
    path: &PathPolicy,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(std::io::Result<ForegroundChild>, SpawnedAs)> {
    // The runner rewrites a `proc_exec::Spec`, so what it can rewrite moves into
    // one. What the child restores stays in `cmd`. Nothing spawns this spec
    // through `proc_exec`: its stdio and group flags only satisfy the type.
    let mut spec = proc_exec::Spec {
        program: std::mem::take(&mut cmd.program),
        args: std::mem::take(&mut cmd.args),
        env: std::mem::take(&mut cmd.env),
        cwd: std::mem::take(&mut cmd.cwd),
        stdin: proc_exec::StdioSpec::Inherit,
        stdout: proc_exec::StdioSpec::Inherit,
        stderr: proc_exec::StdioSpec::Inherit,
        setsid: false,
        ctty: false,
    };
    // On a slave the three fds are the PTY. Inherited, they are heph's own, and
    // count as a terminal only when all three are one. Each matters to a runner
    // that allocates a terminal (`docker exec -it`):
    // - a stdin that is not a tty fails the run ("the input device is not a
    //   TTY");
    // - a redirected stdout would get a tty's `\r\n` instead of the bytes;
    // - a redirected stderr would be merged into the terminal's output, since a
    //   tty has only one output.
    let tty = cmd.slave.is_some() || stdio_is_a_terminal();
    crate::prepare(runner, &mut spec, path, tty, ctoken).await?;
    // The last point a cancel can still mean "the tool never ran": the runner's
    // prepare can take a while, and nothing after this awaits.
    if ctoken.is_cancelled() {
        anyhow::bail!("cancelled");
    }
    let spawned_as = SpawnedAs {
        program: spec.program.clone(),
        cwd: spec.cwd.clone(),
    };
    let slave = cmd.slave.take();
    let on_exit = cmd.on_exit.take();
    let child = spawn_inherited(&spec.program, &spec.args, &spec.env, &spec.cwd, &cmd, slave).map(
        |mut child| {
            child.on_exit = on_exit;
            child
        },
    );
    Ok((child, spawned_as))
}

/// Whether this process's own stdin, stdout and stderr are all terminals: what
/// an inherited spawn hands the target.
fn stdio_is_a_terminal() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && std::io::stderr().is_terminal()
}

fn spawn_inherited(
    program: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    cwd: &Path,
    restore: &ForegroundCommand,
    slave: Option<OwnedFd>,
) -> std::io::Result<ForegroundChild> {
    use std::os::unix::process::CommandExt as _;

    // The child must never exist without the supervisor that reaps it.
    hproc::process_supervisor::ensure_started().map_err(|e| {
        std::io::Error::other(format!(
            "not spawning {program:?}: {e}\n\
             hint: heph cannot track child processes without its supervisor; \
             check `ulimit -n` and the process limit (`ulimit -u`)"
        ))
    })?;

    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .current_dir(cwd);
    // The slave is moved out of `restore`, so this function closes heph's copy.
    // `cmd` holds the three clones until it drops, on return. After that only the
    // tool has the slave open, so the master sees EOF when the tool exits.
    let on_pty = slave.is_some();
    match slave {
        Some(slave) => {
            let stdin = slave.try_clone()?;
            let stdout = slave.try_clone()?;
            cmd.stdin(stdin).stdout(stdout).stderr(slave);
        }
        None => {
            cmd.stdin(std::process::Stdio::inherit())
                .stdout(std::process::Stdio::inherit())
                .stderr(std::process::Stdio::inherit());
        }
    }

    // Before the closure below, which lowers the open-file limit.
    hproc::descriptors::pass_only_stdio(&mut cmd);

    // Everything the child needs is computed here, in the parent: the closure
    // below runs between fork and exec and must not allocate.
    let handlers: Vec<(libc::c_int, libc::sighandler_t)> = RESET_TO_DEFAULT
        .iter()
        .map(|&sig| (sig, libc::SIG_DFL))
        .chain(restore.dispositions.iter().map(|(sig, d)| {
            (
                sig.as_raw(),
                match d {
                    Disposition::Default => libc::SIG_DFL,
                    Disposition::Ignore => libc::SIG_IGN,
                },
            )
        }))
        .collect();
    let nofile = nofile_to_restore(restore.nofile);
    let mask = hcore::process::mask_of(&restore.blocked);
    let pre_exec = move || {
        if on_pty {
            // std has already duplicated the slave onto fds 0–2. Only a session
            // leader can acquire a controlling terminal, so `setsid` comes first.
            // The slave was opened with `O_NOCTTY`, so the ioctl is needed on both
            // OSes.
            // SAFETY: `setsid` and `ioctl` are async-signal-safe.
            if unsafe { libc::setsid() } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: as above; fd 0 is the slave.
            if unsafe { libc::ioctl(0, libc::TIOCSCTTY as _, 0) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        for &(sig, handler) in &handlers {
            // SAFETY: `signal(2)` is async-signal-safe, as the code between
            // fork and exec must be. A failure (an invalid number) leaves the
            // disposition as inherited, which is all a caller could do anyway.
            unsafe { libc::signal(sig, handler) };
        }
        // std has just cleared the mask; put the caller's back.
        hcore::process::set_mask_for_exec(&mask);
        if let Some(lim) = &nofile {
            // SAFETY: a plain syscall on a live `rlimit`; lowering the soft
            // limit (or keeping it under the hard one) is always permitted.
            unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, lim) };
        }
        Ok(())
    };
    // SAFETY: the closure runs between fork and exec, calls only
    // async-signal-safe functions on data computed before the fork, and
    // allocates nothing.
    unsafe { cmd.pre_exec(pre_exec) };

    // Shared group: with its own group the child would `setpgid(0, 0)` here and
    // heph would hand it the terminal with `tcsetpgrp`, taking it back on exit.
    let child = cmd.spawn()?;
    // Shared group: report and track the pgid instead (`track(pgid)`), as every
    // captured spawn does.
    let track = i32::try_from(child.id())
        .ok()
        .and_then(hproc::process_supervisor::register_child);
    tracing::debug!(
        pid = child.id(),
        tracked = track.is_some(),
        "foreground child spawned"
    );
    Ok(ForegroundChild {
        child,
        track,
        on_pty,
        on_exit: None,
    })
}

/// A program running in the caller's terminal. Wait for it with
/// [`ForegroundChild::wait`]; dropping it unwaited kills it.
#[derive(Debug)]
pub struct ForegroundChild {
    child: std::process::Child,
    track: Option<hproc::process_supervisor::TrackGuard>,
    /// On a PTY, in a session and group of its own: its pid is that group's id.
    on_pty: bool,
    /// [`ForegroundCommand::on_exit`], fired once the wait has reaped it.
    on_exit: Option<ToolExited>,
}

/// What the observer thread saw of the child.
enum Observed {
    Stopped,
    Exited(std::io::Result<()>),
}

impl ForegroundChild {
    /// The child's pid, while it is not yet reaped. Only for reporting: the
    /// relay signals through the child handle itself.
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Wait for the program to end, relaying `signals` to it meanwhile.
    ///
    /// It never signals a reaped pid, because one task selects over the signals
    /// and the child's exit. The exit is *observed* without reaping
    /// (`waitid(WNOWAIT)`, the same on Linux and macOS), then relaying stops,
    /// the pid is untracked, and only then is the child reaped. A signal sent
    /// before the spawn waits in the channel and is delivered on the first
    /// turn. One still queued when the exit is observed is dropped.
    ///
    /// Cancellation kills the child with `kill(pid, SIGKILL)` (not `killpg`:
    /// it leads no group) and still waits for it, so the result is the status
    /// it died with. heph does not cancel a run in the caller's terminal once
    /// it has started. This is the hard stop for a host going down.
    pub async fn wait(
        self,
        signals: SignalReceiver,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> std::io::Result<Exit> {
        self.wait_observing(signals, None, ctoken).await
    }

    /// [`wait`](Self::wait) for a child spawned on a PTY. Its signals and
    /// SIGKILL go to the tool's group. It also reports each stop of the tool on
    /// `stops`, and continues the tool's group for each message on `continues`.
    /// The wait does this itself so that it can never signal a reaped group.
    pub async fn wait_pty(
        self,
        signals: SignalReceiver,
        stops: StopSender,
        continues: ContinueReceiver,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> std::io::Result<Exit> {
        self.wait_observing(signals, Some((stops, continues)), ctoken)
            .await
    }

    async fn wait_observing(
        mut self,
        mut signals: SignalReceiver,
        pty: Option<(StopSender, ContinueReceiver)>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> std::io::Result<Exit> {
        let pid = self.pid()?;
        let (stops, mut continues) = match pty {
            Some((stops, continues)) => (Some(stops), Some(continues)),
            None => (None, None),
        };
        let report_stops = stops.is_some();
        let (observed_tx, mut observed_rx) = tokio::sync::mpsc::unbounded_channel();
        // A plain thread rather than `spawn_blocking`: this also runs inside a
        // plugin cdylib, whose runtime has no blocking pool to rely on. One
        // thread per foreground run, which is one per `heph run`.
        std::thread::Builder::new()
            .name("heph-fg-wait".to_string())
            .spawn(move || observe(pid, report_stops, &observed_tx))?;

        let mut signals_open = true;
        let mut killed = false;
        let mut cancelled = ctoken.cancelled();
        let observed = loop {
            tokio::select! {
                // Exit first: once it is observed, nothing more is sent.
                biased;
                observed = observed_rx.recv() => match observed {
                    Some(Observed::Exited(res)) => break Some(res),
                    Some(Observed::Stopped) => {
                        if let Some(stops) = &stops {
                            // A host that went away has nothing to answer with,
                            // and the wait goes on regardless.
                            let _reported = stops.send(());
                        }
                    }
                    None => break None,
                },
                cont = async { continues.as_mut()?.recv().await }, if continues.is_some() => {
                    match cont {
                        Some(()) => self.continue_group(),
                        None => continues = None,
                    }
                }
                sig = signals.recv(), if signals_open => match sig {
                    Some(sig) => self.relay(sig),
                    None => signals_open = false,
                },
                () = &mut cancelled, if !killed => {
                    killed = true;
                    if self.on_pty {
                        // SAFETY: not reaped, and it leads this group.
                        unsafe { libc::killpg(pid, libc::SIGKILL) };
                    } else {
                        // SAFETY: the child is not reaped (only this function
                        // reaps it, below), so its pid is still its own.
                        unsafe { libc::kill(pid, libc::SIGKILL) };
                    }
                }
            }
        };
        // Stop relaying, then untrack, then reap.
        drop(signals);
        drop(self.track.take());
        match observed {
            Some(Ok(())) => {}
            Some(Err(e)) => return Err(e),
            None => return Err(std::io::Error::other("exit observer thread vanished")),
        }
        // A zombie by now, so this returns at once.
        let status = self.child.wait()?;
        // The child is reaped, so tell the host before the driver does anything
        // else. Not after a cancel: the host decides that such a run is
        // cancelled, and marks the exit itself when the run returns.
        if let Some(on_exit) = self.on_exit.take()
            && !ctoken.is_cancelled()
        {
            on_exit.fire();
        }
        // Neither exited nor signalled is a stop, which `wait` does not report.
        Ok(Exit::from_std(status).unwrap_or(Exit::Code(1)))
    }

    fn pid(&self) -> std::io::Result<libc::pid_t> {
        self.child
            .id()
            .try_into()
            .map_err(|e| std::io::Error::other(format!("child pid out of range: {e}")))
    }

    /// Deliver `sig` to the child unless [`should_relay`] says the terminal
    /// already did.
    fn relay(&self, sig: Signal) {
        let Ok(pid) = self.pid() else { return };
        if self.on_pty {
            // The kernel delivers a resize once the host has copied the new size
            // to the PTY. Relaying it too would deliver two, one possibly before
            // the size changed. Nothing else is skipped: the caller's terminal
            // cannot deliver the signals it generates to another session.
            if sig.as_raw() == libc::SIGWINCH {
                return;
            }
            // SAFETY: the child is not reaped yet (see `wait`), and it leads
            // this group, so the number cannot have been reused.
            if unsafe { libc::killpg(pid, sig.as_raw()) } != 0 {
                tracing::debug!(
                    signo = sig.as_raw(),
                    pid,
                    error = %std::io::Error::last_os_error(),
                    "relay: killpg failed"
                );
            }
            return;
        }
        if !should_relay(sig, &RelayContext::probe(pid)) {
            tracing::debug!(
                signo = sig.as_raw(),
                pid,
                "relay: skipped, the terminal delivered it"
            );
            return;
        }
        // SAFETY: the child is not reaped yet (see `wait`), so `pid` is still
        // this child's; signalling it is the point.
        // Shared group: `killpg(pgid, sig)` once the tool leads its own group.
        if unsafe { libc::kill(pid, sig.as_raw()) } != 0 {
            tracing::debug!(
                signo = sig.as_raw(),
                pid,
                error = %std::io::Error::last_os_error(),
                "relay: kill failed"
            );
        }
    }

    /// Wake the tool's group after the host resumed. ESRCH (a tool that died
    /// while heph was stopped) is fine: its exit is what `wait` observes next.
    fn continue_group(&self) {
        let Ok(pid) = self.pid() else { return };
        // SAFETY: as in `relay`: not reaped yet, and it leads the group.
        unsafe { libc::killpg(pid, libc::SIGCONT) };
    }
}

impl Drop for ForegroundChild {
    fn drop(&mut self) {
        // The child is unwaited here only when `wait`'s future was dropped, or
        // `wait` was never called. Only `wait` reaps the child, so its pid is
        // still its own (a zombie at worst) and killing it is safe. Then
        // untrack, then reap, as in `wait`: once reaped the pid can be reused,
        // and the supervisor must never hold a pid that is not ours.
        if self.track.is_some() || matches!(self.child.try_wait(), Ok(None)) {
            if self.on_pty
                && let Ok(pid) = self.pid()
            {
                // SAFETY: as above; it leads this group.
                unsafe { libc::killpg(pid, libc::SIGKILL) };
            }
            drop(self.child.kill());
            drop(self.track.take());
            drop(self.child.wait());
        }
    }
}

/// Report what becomes of `pid` until it exits, without reaping it. Stops only
/// when `report_stops`.
///
/// `WNOWAIT` leaves a stop to be reported again, which would make this loop spin.
/// So a second `waitid(WSTOPPED | WNOHANG)` consumes the stop. That call cannot
/// reap, because `WEXITED` is not in its flags: a tool that died in between stays
/// a zombie for the next turn to see.
fn observe(
    pid: libc::pid_t,
    report_stops: bool,
    out: &tokio::sync::mpsc::UnboundedSender<Observed>,
) {
    #[expect(clippy::cast_sign_loss, reason = "pid is a live child's, so positive")]
    let id = pid as libc::id_t;
    let flags = if report_stops {
        libc::WEXITED | libc::WSTOPPED | libc::WNOWAIT
    } else {
        libc::WEXITED | libc::WNOWAIT
    };
    let result = loop {
        // SAFETY: zeroed `siginfo_t` is a valid out-parameter.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid idtype/id pair and a live, writable `siginfo_t`.
        let rc = unsafe { libc::waitid(libc::P_PID, id, &mut info, flags) };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break Err(err);
        }
        if !report_stops || info.si_code != libc::CLD_STOPPED {
            break Ok(());
        }
        // SAFETY: as above.
        let mut consumed: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: as above.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &mut consumed,
                libc::WSTOPPED | libc::WNOHANG,
            )
        };
        // A pid of 0 is nothing to consume: the tool was continued in between,
        // so the stop that was reported is over and answering it would stop heph.
        // SAFETY: the field is valid for what `waitid` writes, and zero otherwise.
        if rc != 0 || unsafe { consumed.si_pid() } == 0 {
            continue;
        }
        if out.send(Observed::Stopped).is_err() {
            return;
        }
    };
    // Receiver dropped only if the wait's future was dropped.
    drop(out.send(Observed::Exited(result)));
}

/// The signals a relay forwards to a foreground child.
pub const RELAYED_SIGNALS: [libc::c_int; 7] = [
    libc::SIGTERM,
    libc::SIGUSR1,
    libc::SIGUSR2,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGHUP,
    libc::SIGWINCH,
];

/// Signals a terminal generates for its foreground group: relaying one of
/// these while the tool shares that group would deliver it twice.
const TERMINAL_SIGNALS: [libc::c_int; 4] =
    [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGWINCH];

/// What [`should_relay`] decides on: the process groups at the moment a
/// signal arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelayContext {
    /// The controlling terminal's foreground group, or `None` with no
    /// controlling terminal (ENXIO opening `/dev/tty`, ENOTTY, EBADF).
    pub terminal_pgrp: Option<libc::pid_t>,
    /// heph's own process group.
    pub own_pgrp: libc::pid_t,
    /// The tool's process group, or `None` when it cannot be read.
    pub tool_pgrp: Option<libc::pid_t>,
}

impl RelayContext {
    /// Read the groups now, for the tool at `tool_pid`.
    pub fn probe(tool_pid: libc::pid_t) -> Self {
        Self {
            terminal_pgrp: controlling_terminal_pgrp(),
            // SAFETY: no preconditions.
            own_pgrp: unsafe { libc::getpgrp() },
            tool_pgrp: {
                // SAFETY: no preconditions; a bad pid is an ESRCH return.
                let g = unsafe { libc::getpgid(tool_pid) };
                (g >= 0).then_some(g)
            },
        }
    }
}

fn controlling_terminal_pgrp() -> Option<libc::pid_t> {
    use std::os::fd::AsRawFd as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOCTTY)
        .open("/dev/tty")
        .ok()?;
    // SAFETY: a live fd.
    let g = unsafe { libc::tcgetpgrp(tty.as_raw_fd()) };
    (g >= 0).then_some(g)
}

/// Whether a signal addressed to heph should be forwarded to its foreground
/// tool. TERM, USR1 and USR2 always are. INT, QUIT, HUP and WINCH are
/// skipped only when a terminal exists, heph's group is its foreground group,
/// and the tool is in heph's group. The kernel already delivered the signal to
/// the tool then, and forwarding it would deliver it twice. Anything outside
/// [`RELAYED_SIGNALS`] is never forwarded.
///
/// Known limit: a `kill -INT/-QUIT/-HUP <heph pid>` from elsewhere while heph is
/// the interactive foreground is dropped, because it cannot be told apart from
/// the terminal's own.
// Shared group: with the tool in a group of its own the terminal never signals it
// directly, so this skip goes and every relayed signal is forwarded.
pub fn should_relay(sig: Signal, ctx: &RelayContext) -> bool {
    let raw = sig.as_raw();
    if !RELAYED_SIGNALS.contains(&raw) {
        return false;
    }
    if !TERMINAL_SIGNALS.contains(&raw) {
        return true;
    }
    let terminal_delivered =
        ctx.terminal_pgrp == Some(ctx.own_pgrp) && ctx.tool_pgrp == Some(ctx.own_pgrp);
    !terminal_delivered
}

/// Die of `sig`, as the program did. This is for `heph run --raw` of an
/// entrypoint, whose exit is the tool's.
///
/// It restores the signal's default disposition, unblocks it and raises it. heph
/// dumps no core, whatever the caller's limit: the program already dumped its
/// own, if any. If the signal does not kill, which it always should, this exits
/// with `128 + sig`.
pub fn reraise(sig: i32) -> ! {
    let no_core = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid resource and a pointer to a live `rlimit`.
    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &no_core) };
    // The limit is not enough on Linux. When `core_pattern` pipes to a collector
    // (apport, systemd-coredump: every stock Ubuntu, CI runners included), the
    // kernel does not apply RLIMIT_CORE and dumps anyway. A non-dumpable process
    // is never dumped, whatever the pattern. macOS has no such pipe, so the limit
    // is enough there. heph writes no core file on either OS.
    //
    // Crash reports differ. On macOS, ReportCrash still writes an `EXC_CRASH`
    // report (`~/Library/Logs/DiagnosticReports/`) for a signal whose default
    // action dumps core (SEGV, ABRT, QUIT, BUS, ILL, FPE, TRAP, SYS), because the
    // limit does not apply to it. On Linux the non-dumpable process leaves
    // nothing. This difference is deliberate: to stop the report, heph would have
    // to exit `128 + sig` instead of dying of the signal, or own the task's Mach
    // exception port.
    #[cfg(target_os = "linux")]
    // SAFETY: a plain prctl on this process, which is about to die.
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    // SAFETY: restoring a default disposition.
    unsafe { libc::signal(sig, libc::SIG_DFL) };
    // SAFETY: a zeroed `sigset_t` is initialized by `sigemptyset` just below.
    let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a live, writable `sigset_t`.
    unsafe { libc::sigemptyset(&mut set) };
    // SAFETY: as above.
    unsafe { libc::sigaddset(&mut set, sig) };
    // SAFETY: `set` is initialized; a null old-mask pointer is allowed.
    unsafe { libc::pthread_sigmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut()) };
    // SAFETY: raising a signal at this process.
    unsafe { libc::raise(sig) };
    std::process::exit(128 + sig)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;

    fn host_path() -> Vec<(OsString, OsString)> {
        std::env::var_os("PATH")
            .map(|p| (OsString::from("PATH"), p))
            .into_iter()
            .collect()
    }

    fn sh(script: &str) -> ForegroundCommand {
        ForegroundCommand::new(
            "sh",
            vec![OsString::from("-c"), OsString::from(script)],
            host_path(),
            std::env::temp_dir(),
        )
    }

    async fn spawn(cmd: ForegroundCommand) -> ForegroundChild {
        let ctoken = StdCancellationToken::new();
        let (child, _) = spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), &ctoken)
            .await
            .expect("runner");
        child.expect("spawn")
    }

    const SIGNALS: [(libc::c_int, &str); 8] = [
        (libc::SIGTERM, "TERM"),
        (libc::SIGUSR1, "USR1"),
        (libc::SIGUSR2, "USR2"),
        (libc::SIGINT, "INT"),
        (libc::SIGQUIT, "QUIT"),
        (libc::SIGHUP, "HUP"),
        (libc::SIGWINCH, "WINCH"),
        (libc::SIGCHLD, "CHLD"),
    ];

    /// The four terminal-generated signals are skipped only when a tty exists,
    /// heph's group is its foreground group, and the tool is in heph's group.
    /// `kill 0` and `kill -<pgid>` from a shell reach heph and the tool alike, and
    /// look here exactly like the terminal's own signals, so that row covers them
    /// too.
    #[test]
    fn relay_skip_table() {
        const HEPH: libc::pid_t = 100;
        const OTHER: libc::pid_t = 200;
        let ctx = |terminal_pgrp, tool_pgrp| RelayContext {
            terminal_pgrp,
            own_pgrp: HEPH,
            tool_pgrp,
        };
        // (row, context, signals forwarded)
        let rows: &[(&str, RelayContext, &[&str])] = &[
            (
                "tty, heph in the foreground, tool in heph's group",
                ctx(Some(HEPH), Some(HEPH)),
                &["TERM", "USR1", "USR2"],
            ),
            (
                "tty, heph in the background",
                ctx(Some(OTHER), Some(HEPH)),
                &["TERM", "USR1", "USR2", "INT", "QUIT", "HUP", "WINCH"],
            ),
            (
                "no tty (ENXIO/ENOTTY/EBADF)",
                ctx(None, Some(HEPH)),
                &["TERM", "USR1", "USR2", "INT", "QUIT", "HUP", "WINCH"],
            ),
            (
                "tool moved to another group or session",
                ctx(Some(HEPH), Some(OTHER)),
                &["TERM", "USR1", "USR2", "INT", "QUIT", "HUP", "WINCH"],
            ),
            (
                "tool's group unreadable",
                ctx(Some(HEPH), None),
                &["TERM", "USR1", "USR2", "INT", "QUIT", "HUP", "WINCH"],
            ),
            (
                "tty foreground is the tool's own group",
                ctx(Some(OTHER), Some(OTHER)),
                &["TERM", "USR1", "USR2", "INT", "QUIT", "HUP", "WINCH"],
            ),
        ];
        for (row, ctx, want) in rows {
            let got: Vec<&str> = SIGNALS
                .iter()
                .filter(|(sig, _)| should_relay(Signal::from_raw(*sig), ctx))
                .map(|(_, name)| *name)
                .collect();
            assert_eq!(&got, want, "row: {row}");
        }
    }

    #[test]
    fn relay_context_probe_reads_this_process() {
        // SAFETY: no preconditions.
        let me = unsafe { libc::getpid() };
        let ctx = RelayContext::probe(me);
        // SAFETY: no preconditions.
        assert_eq!(ctx.own_pgrp, unsafe { libc::getpgrp() });
        assert_eq!(ctx.tool_pgrp, Some(ctx.own_pgrp));
    }

    #[tokio::test]
    async fn foreground_spawn_signal_before_spawn() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // Queued before the child exists: it must wait in the channel and be
        // delivered once there is a child to deliver it to.
        tx.send(Signal::from_raw(libc::SIGTERM)).expect("send");
        let child = spawn(sh("exec sleep 30")).await;
        let started = std::time::Instant::now();
        let exit = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            child.wait(rx, &StdCancellationToken::new()),
        )
        .await
        .expect("the queued TERM must end the child")
        .expect("wait");
        assert_eq!(exit, Exit::Signal(libc::SIGTERM));
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[tokio::test]
    async fn foreground_spawn_signal_after_exit() {
        // USR1 is ignored in the child (a recorded disposition), so a delivery
        // while it lives is harmless. The wait must report the child's own
        // status. Once it returns nothing can be relayed any more, because the
        // receiver is gone with the child.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cmd = sh("exit 3")
            .with_dispositions(vec![(Signal::from_raw(libc::SIGUSR1), Disposition::Ignore)]);
        let child = spawn(cmd).await;
        let spam = {
            let tx = tx.clone();
            std::thread::spawn(move || {
                while tx.send(Signal::from_raw(libc::SIGUSR1)).is_ok() {
                    std::thread::yield_now();
                }
            })
        };
        let exit = child
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(3));
        spam.join().expect("spammer");
        assert!(
            tx.send(Signal::from_raw(libc::SIGTERM)).is_err(),
            "a signal after the exit must have nowhere to go"
        );
    }

    /// The hook that `with_foreground` captured fires inside the wait, once,
    /// after the reap (the pid is gone, not a zombie) and before the wait
    /// returns. A wait whose token was cancelled does not fire it: the host
    /// marks the exit when the run returns.
    #[tokio::test]
    async fn foreground_wait_fires_the_exit_hook_after_the_reap() {
        use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
        let pid = std::sync::Arc::new(AtomicI32::new(0));
        let fires = std::sync::Arc::new(AtomicUsize::new(0));
        // Whether the tool's pid was gone each time the hook ran.
        let reaped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let hook = ToolExited::new({
            let (pid, fires, reaped) = (pid.clone(), fires.clone(), reaped.clone());
            move || {
                let p = pid.load(Ordering::SeqCst);
                // SAFETY: signal 0 sends nothing; it only checks the pid.
                let gone = p > 0 && unsafe { libc::kill(p, 0) } == -1;
                reaped.lock().expect("lock").push(gone);
                fires.fetch_add(1, Ordering::SeqCst);
            }
        });
        let child = spawn(sh("exit 3").with_on_exit(Some(hook.clone()))).await;
        pid.store(i32::try_from(child.id()).expect("pid"), Ordering::SeqCst);
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let exit = child
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(3));
        assert_eq!(fires.load(Ordering::SeqCst), 1, "fired inside the wait");
        assert_eq!(*reaped.lock().expect("lock"), vec![true], "after the reap");
        // A clone the driver still holds cannot fire it a second time.
        hook.fire();
        assert_eq!(fires.load(Ordering::SeqCst), 1, "once across clones");

        // Cancelled: the host marks the exit, so the wait does not fire the hook.
        let fired = std::sync::Arc::new(AtomicUsize::new(0));
        let hook = ToolExited::new({
            let fired = fired.clone();
            move || {
                fired.fetch_add(1, Ordering::SeqCst);
            }
        });
        let child = spawn(sh("exit 0").with_on_exit(Some(hook))).await;
        let ctoken = StdCancellationToken::new();
        ctoken.cancel();
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let _status = child.wait(rx, &ctoken).await.expect("wait");
        assert_eq!(fired.load(Ordering::SeqCst), 0, "not after a cancel");
    }

    #[tokio::test]
    async fn foreground_spawn_applies_dispositions() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        // Ignored: the self-signal is a no-op and the script runs on.
        let cmd = sh("kill -USR1 $$; exit 4")
            .with_dispositions(vec![(Signal::from_raw(libc::SIGUSR1), Disposition::Ignore)]);
        let exit = spawn(cmd)
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(4));
        // Default: it dies of it.
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let exit = spawn(sh("kill -USR1 $$; exit 4"))
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Signal(libc::SIGUSR1));
    }

    /// The child gets the open-file soft limit that the run carries, not the one
    /// heph raised. Without one it keeps the process's limit.
    #[tokio::test]
    async fn foreground_spawn_restores_nofile() {
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid resource and a pointer to a live `rlimit`.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) };
        assert_eq!(rc, 0, "getrlimit");
        // Below the current soft limit, so it differs from what the child
        // would otherwise inherit.
        let want = now.rlim_cur.min(1024) - 1;
        let run = |nofile: Option<u64>, expect: u64| async move {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let script = format!("[ \"$(ulimit -n)\" = {expect} ] || exit 9; exit 0");
            spawn(sh(&script).with_nofile(nofile))
                .await
                .wait(rx, &StdCancellationToken::new())
                .await
                .expect("wait")
        };
        assert_eq!(run(Some(want), want).await, Exit::Code(0), "restored");
        assert_eq!(run(None, now.rlim_cur).await, Exit::Code(0), "untouched");
    }

    /// The caller's mask is the child's: std clears it in every child, and a
    /// blocked SIGUSR1 sent to itself stays pending instead of killing it.
    #[tokio::test]
    async fn foreground_spawn_restores_signal_mask() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let cmd = sh("kill -USR1 $$; exit 6").with_blocked(vec![Signal::from_raw(libc::SIGUSR1)]);
        let exit = spawn(cmd)
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(6), "blocked: pending, not delivered");
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let exit = spawn(sh("kill -USR1 $$; exit 6"))
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Signal(libc::SIGUSR1), "not blocked: delivered");
    }

    /// On a slave the tool is a session leader whose controlling tty is that PTY,
    /// and it still gets the caller's dispositions, mask and open-file limit,
    /// which the extra steps in `pre_exec` must not lose.
    #[tokio::test]
    async fn spawn_foreground_on_a_slave() {
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid resource and a pointer to a live `rlimit`.
        let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) };
        assert_eq!(rc, 0, "getrlimit");
        let want = now.rlim_cur.min(1024) - 1;

        // Held open so that the slave does not hang up under the tool.
        let (master, slave) = hproc::pty::open_pty().expect("open_pty");
        let dir = tempfile::tempdir().expect("tempdir");
        let answers = dir.path().join("answers");
        // `/dev/tty` opens only with a controlling tty, and `tty` names the fd's.
        // The answers go to a file, because the size of the PTY's buffer is not
        // what this tests. An ignored signal stays ignored through `sh`. USR1 is
        // blocked, so it stays pending rather than killing the tool.
        let script = format!(
            r#"
            {{ : < /dev/tty; }} 2>/dev/null || exit 3
            [ "$(ulimit -n)" = {want} ] || exit 4
            kill -TERM $$
            kill -USR1 $$
            tty > '{answers}'
            exit 6
            "#,
            answers = answers.display(),
        );
        let cmd = sh(&script)
            .with_slave(slave)
            .with_nofile(Some(want))
            .with_blocked(vec![Signal::from_raw(libc::SIGUSR1)])
            .with_dispositions(vec![(Signal::from_raw(libc::SIGTERM), Disposition::Ignore)]);
        let child = spawn(cmd).await;
        let pid = libc::pid_t::try_from(child.id()).expect("a pid");

        // SAFETY: no preconditions; the unreaped child's pid stays valid.
        let sid = unsafe { libc::getsid(pid) };
        assert_eq!(sid, pid, "the tool leads its own session");
        // SAFETY: no preconditions.
        let ours = unsafe { libc::getsid(0) };
        assert_ne!(sid, ours, "not heph's session");

        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let (stops, _stopped) = tokio::sync::mpsc::unbounded_channel();
        let (_continue, continues) = tokio::sync::mpsc::unbounded_channel();
        let exit = child
            .wait_pty(rx, stops, continues, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(6));
        let name = std::fs::read_to_string(&answers).expect("the tool's answers");
        assert!(name.starts_with("/dev/"), "stdin is the slave: {name}");
        drop(master);
    }

    /// A cancel that lands before the spawn spawns nothing.
    #[tokio::test]
    async fn foreground_spawn_cancelled_before_spawn_spawns_nothing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let marker = dir.path().join("ran");
        let ctoken = StdCancellationToken::new();
        ctoken.cancel();
        let Err(err) = spawn_foreground(
            RunnerRef::local(),
            sh(&format!("touch '{}'", marker.display())),
            &PathPolicy::default(),
            &ctoken,
        )
        .await
        else {
            panic!("a cancelled spawn must fail");
        };
        assert!(format!("{err:#}").contains("cancelled"), "{err:#}");
        assert!(!marker.exists(), "the program must never have run");
    }

    #[tokio::test]
    async fn foreground_spawn_closed_channel_is_not_a_cancel() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(tx);
        let exit = spawn(sh("sleep 0.2; exit 5"))
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait");
        assert_eq!(exit, Exit::Code(5));
    }

    #[tokio::test]
    async fn foreground_spawn_cancel_kills_the_pid() {
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let ctoken = StdCancellationToken::new();
        let child = spawn(sh("exec sleep 30")).await;
        ctoken.cancel();
        let exit =
            tokio::time::timeout(std::time::Duration::from_secs(20), child.wait(rx, &ctoken))
                .await
                .expect("cancel must end the child")
                .expect("wait");
        assert_eq!(exit, Exit::Signal(libc::SIGKILL));
    }

    #[tokio::test]
    async fn foreground_spawn_missing_program_is_not_found() {
        let ctoken = StdCancellationToken::new();
        let (child, _) = spawn_foreground(
            RunnerRef::local(),
            ForegroundCommand::new("heph-no-such-program", vec![], host_path(), "/"),
            &PathPolicy::default(),
            &ctoken,
        )
        .await
        .expect("runner");
        let err = child.expect_err("must not spawn");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    /// An entrypoint can run for hours: a pipe it was given by accident would
    /// keep another target's output open for as long (`hproc::descriptors`).
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_foreground_child_is_not_given_a_half_open_pipe() {
        let pipe = hproc::descriptors::testing::HalfOpenPipe::open();
        let _child = spawn(sh("exec sleep 30")).await;
        assert!(
            pipe.ends_once_closed(),
            "the foreground child holds a stranger's pipe"
        );
    }

    /// Set in the re-executed copy of this test binary that re-raises a signal.
    const RERAISE_CHILD: &str = "HEPH_EXECRUNNER_RERAISE_CHILD";

    /// `reraise` dies of the signal and dumps no core, even with the core limit at
    /// its maximum. On Linux this holds even when `core_pattern` pipes to a
    /// collector, as on CI's runners, where the kernel ignores RLIMIT_CORE.
    #[test]
    fn reraise_dies_of_the_signal_without_a_core() {
        use std::os::unix::process::ExitStatusExt as _;
        if std::env::var_os(RERAISE_CHILD).is_some() {
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let dir = tempfile::tempdir().expect("tempdir");
        for (name, sig) in [("QUIT", libc::SIGQUIT), ("ABRT", libc::SIGABRT)] {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--exact",
                "foreground::tests::reraise_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(RERAISE_CHILD, sig.to_string())
            // A core written to the cwd lands in the tempdir, not the tree.
            .current_dir(dir.path());
            fn core_limit_to_max() -> std::io::Result<()> {
                let mut lim = libc::rlimit {
                    rlim_cur: 0,
                    rlim_max: 0,
                };
                // SAFETY: a valid resource and a pointer to a live `rlimit`.
                if unsafe { libc::getrlimit(libc::RLIMIT_CORE, &mut lim) } == 0 {
                    lim.rlim_cur = lim.rlim_max;
                    // SAFETY: raising the soft limit to the hard one.
                    unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) };
                }
                Ok(())
            }
            // SAFETY: the closure only makes two async-signal-safe syscalls.
            unsafe { std::os::unix::process::CommandExt::pre_exec(&mut cmd, core_limit_to_max) };
            let out = cmd.output().expect("re-exec the test binary");
            assert_eq!(
                out.status.signal(),
                Some(sig),
                "SIG{name}: {:?}",
                out.status
            );
            assert!(!out.status.core_dumped(), "SIG{name}: dumped core");
        }
    }

    /// Only does anything in the re-executed binary (see above).
    #[test]
    fn reraise_child() {
        let Some(sig) = std::env::var(RERAISE_CHILD)
            .ok()
            .and_then(|s| s.parse().ok())
        else {
            return;
        };
        reraise(sig);
    }

    /// Set in the re-executed copies of this test binary that race two first
    /// foreground spawns (see below).
    const FIRST_FORKS_CHILD: &str = "HEPH_EXECRUNNER_FIRST_FORKS_CHILD";

    /// Two foreground spawns that race in a fresh process must both reach `exec`:
    /// one of a program that does not exist, one of a short `sh`.
    ///
    /// Without `hproc::fork_safety`, on macOS, a child forked while the process's
    /// libnotify globals are still being initialized dies in libSystem's `atfork`
    /// handler with SIGKILL, and std reports the missing program as spawned. That
    /// makes `foreground_spawn_missing_program_is_not_found` fail in about 1 of 3
    /// runs of the whole test binary. The race exists only before the first
    /// initialization, so each attempt is a fresh process.
    #[test]
    fn first_concurrent_foreground_spawns_reach_exec() {
        if std::env::var_os(FIRST_FORKS_CHILD).is_some() {
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        // The race is macOS's (libSystem's atfork handler); Linux has none, so
        // one attempt there keeps the spawn path covered without 30 re-execs.
        let attempts = if cfg!(target_os = "macos") { 30 } else { 1 };
        for attempt in 0..attempts {
            let out = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "foreground::tests::first_forks_child",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env(FIRST_FORKS_CHILD, "1")
                .output()
                .expect("re-exec the test binary");
            let stdout = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success(),
                "attempt {attempt}: {}\nstdout: {stdout}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(stdout.contains("1 passed"), "child ran nothing: {stdout}");
        }
    }

    /// Only does anything in a re-executed binary (see above).
    #[test]
    fn first_forks_child() {
        if std::env::var_os(FIRST_FORKS_CHILD).is_none() {
            return;
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .expect("runtime")
        };
        let missing = {
            let barrier = std::sync::Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                runtime().block_on(async {
                    spawn_foreground(
                        RunnerRef::local(),
                        ForegroundCommand::new("heph-no-such-program", vec![], host_path(), "/"),
                        &PathPolicy::default(),
                        &StdCancellationToken::new(),
                    )
                    .await
                    .expect("runner")
                    .0
                    .map(drop)
                })
            })
        };
        let sh_exit = std::thread::spawn(move || {
            barrier.wait();
            runtime().block_on(async {
                let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                drop(tx);
                spawn(sh("exit 5"))
                    .await
                    .wait(rx, &StdCancellationToken::new())
                    .await
                    .expect("wait")
            })
        });
        let err = missing
            .join()
            .expect("missing-program thread")
            .expect_err("a missing program must not spawn");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        assert_eq!(sh_exit.join().expect("sh thread"), Exit::Code(5));
    }

    /// Set in the re-executed copy of this test binary, which closes fds 0–2
    /// itself: closing them in the shared test process would hand the next
    /// `open` of any parallel test fd 0.
    const CLOSED_FDS_CHILD: &str = "HEPH_EXECRUNNER_CLOSED_FDS_CHILD";

    #[test]
    fn foreground_spawn_keeps_closed_fds_closed() {
        if std::env::var_os(CLOSED_FDS_CHILD).is_some() {
            return;
        }
        let exe = std::env::current_exe().expect("current_exe");
        let out = std::process::Command::new(exe)
            .args([
                "--exact",
                "foreground::tests::closed_fds_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CLOSED_FDS_CHILD, "1")
            .output()
            .expect("re-exec the test binary");
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "child failed: {}\nstdout: {stdout}\nstderr: {stderr}",
            out.status
        );
        assert!(stdout.contains("1 passed"), "child ran nothing: {stdout}");
    }

    /// Only does anything in the re-executed binary (see above).
    #[test]
    fn closed_fds_child() {
        if std::env::var_os(CLOSED_FDS_CHILD).is_none() {
            return;
        }
        // SAFETY: closing this process's own stdin; nothing else runs here.
        unsafe { libc::close(0) };
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let exit = rt.block_on(async {
            let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
            // Duplicating fd 0 fails with EBADF when it stayed closed. It would
            // succeed for anything heph opened in its place (a pipe, /dev/null).
            // `<&0` alone does nothing in sh, so the script duplicates to fd 3.
            spawn(sh(
                "if { true 3<&0; } 2>/dev/null; then exit 1; else exit 0; fi",
            ))
            .await
            .wait(rx, &StdCancellationToken::new())
            .await
            .expect("wait")
        });
        assert_eq!(exit, Exit::Code(0), "fd 0 must reach the child closed");
    }
}
