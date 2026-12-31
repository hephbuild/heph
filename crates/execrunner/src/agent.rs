//! Agent mode: running a target inside an environment that another process
//! keeps open.
//!
//! A wrap runner pays its environment's startup cost on every exec. For a
//! `devenv shell` that is seconds, per target. Agent mode pays it once: a
//! long-lived process runs *inside* the environment and forks targets on
//! request.
//!
//! # Why there are two hidden subcommands
//!
//! Only something already inside the environment can create a process there, so
//! heph starts exactly one helper in it: `heph __runner-agent --socket S`.
//! That is the agent.
//!
//! But then heph did not fork the target. It cannot `waitpid` it, cannot put
//! it in a process group, and cannot hand it a pipe or a PTY. heph's output
//! streaming and cancellation need the target to be *this* process's child.
//! So, exactly where it would have forked the target, heph forks a small
//! client, `heph __runner-exec`, with stdio already connected. The client
//! hands those descriptors to the agent over `SCM_RIGHTS`, and the agent
//! `dup2`s them onto the target's 0/1/2.
//!
//! ```text
//! heph ──fork──▶ __runner-exec ──socket──▶ __runner-agent ──fork──▶ target
//!                      │          SCM_RIGHTS        │
//!                      └────── its own fds 0,1,2 ───┘
//! ```
//!
//! **Passed, not proxied.** The output bytes never travel through the socket,
//! so the bounded drain and the PTY line discipline need no second
//! implementation. To heph an agent-mode target looks like every other target:
//! one process it forked, whose output it reads and whose exit code it trusts.
//! The client stands in for the target, and costs one small process per target.
//!
//! # Framing
//!
//! `SOCK_STREAM` on both platforms, **not** `SOCK_SEQPACKET`, which macOS does
//! not support on `AF_UNIX`. Descriptors passed over a byte stream attach to
//! the byte they were sent with, so a reader that reads past that byte
//! associates them with the wrong request. To make this safe, the descriptors
//! are sent with a single-byte `sendmsg`, and the receiver's `recvmsg` asks for
//! exactly one byte. Everything after is ordinary length-prefixed reads.
//!
//! Frames are binary rather than JSON because argv and env are `OsString`s: a
//! non-UTF-8 argument or environment value is legal on every supported target,
//! and a text encoding would either corrupt it or bloat it several-fold.

use hproc::proc_exec;
use rustix::fd::{AsFd, BorrowedFd, OwnedFd};
use rustix::net::{
    RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, SendAncillaryBuffer,
    SendAncillaryMessage, SendFlags, recvmsg, sendmsg,
};
use std::ffi::OsString;
use std::io::{IoSlice, IoSliceMut, Read, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Environment variable carrying the agent socket path to the client.
///
/// One of exactly two control values that travel in the environment, with
/// [`PATH_SUFFIX_ENV`]. Everything else (cwd, the ctty flag, argv) travels in
/// the request frame. So the agent removes exact keys and does not scan for a
/// prefix. A prefix scan could silently remove a variable that the target
/// declared, and the target's environment would then differ from the one its
/// cache key describes.
pub const SOCK_ENV: &str = "HEPH_RUNNER_SOCK";

/// Environment variable carrying the `PATH` entries that go **behind** the
/// agent's own: heph's builtin utilities.
///
/// The client cannot place them: it does not know the agent's `PATH`, and
/// anything on the `PATH` it forwards goes before the agent's. So they travel
/// separately and [`agent_environment`] appends them last. They travel in the
/// environment, not in the request frame, because the host composes them after
/// the runner has prepared the spec. The environment is the one part of the
/// spec that reaches the client unchanged.
pub const PATH_SUFFIX_ENV: &str = "HEPH_RUNNER_PATH_SUFFIX";

/// The `heph __runner-agent` subcommand name.
pub const AGENT_SUBCOMMAND: &str = "__runner-agent";
/// Tells the agent that heph wrote a plan beside the socket, so that a missing
/// one is an error.
pub const PLAN_FLAG: &str = "--plan";
/// The `heph __runner-exec` subcommand name.
pub const CLIENT_SUBCOMMAND: &str = "__runner-exec";

/// Cap on a single frame, so a corrupt length cannot make either side try to
/// allocate the address space.
const MAX_FRAME: u32 = 64 * 1024 * 1024;

// ---------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------

/// What the client asks the agent to run.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecRequest {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
    /// Make the passed stdin the target's controlling terminal, for `--shell`.
    /// Mirrors `proc_exec::Spec::ctty`.
    pub ctty: bool,
}

/// How the target ended.
#[derive(Debug, Clone, PartialEq)]
pub enum ExecOutcome {
    Exited(i32),
    /// Killed by a signal. The client re-raises it on itself so heph's
    /// `ExitStatus` reports `WIFSIGNALED` exactly as a local spawn would.
    Signaled(i32),
    /// The agent could not run it at all.
    Failed(String),
}

fn put_bytes(out: &mut Vec<u8>, b: &[u8]) {
    out.extend_from_slice(&(b.len() as u32).to_le_bytes());
    out.extend_from_slice(b);
}

fn take_u32(r: &mut impl Read) -> std::io::Result<u32> {
    let mut buf = [0u8; 4];
    r.read_exact(&mut buf)?;
    Ok(u32::from_le_bytes(buf))
}

fn take_bytes(r: &mut impl Read) -> std::io::Result<Vec<u8>> {
    let n = take_u32(r)?;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("exec-runner frame field of {n} bytes exceeds the {MAX_FRAME} cap"),
        ));
    }
    let mut buf = vec![0u8; n as usize];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

impl ExecRequest {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(4096);
        put_bytes(&mut out, self.program.as_os_str().as_bytes());
        out.extend_from_slice(&(self.args.len() as u32).to_le_bytes());
        for a in &self.args {
            put_bytes(&mut out, a.as_bytes());
        }
        out.extend_from_slice(&(self.env.len() as u32).to_le_bytes());
        for (k, v) in &self.env {
            put_bytes(&mut out, k.as_bytes());
            put_bytes(&mut out, v.as_bytes());
        }
        put_bytes(&mut out, self.cwd.as_os_str().as_bytes());
        out.push(u8::from(self.ctty));
        out
    }

    pub fn decode(mut r: impl Read) -> std::io::Result<Self> {
        let program = PathBuf::from(OsString::from_vec(take_bytes(&mut r)?));
        let argc = take_u32(&mut r)?;
        let mut args = Vec::with_capacity(argc.min(1024) as usize);
        for _ in 0..argc {
            args.push(OsString::from_vec(take_bytes(&mut r)?));
        }
        let envc = take_u32(&mut r)?;
        let mut env = Vec::with_capacity(envc.min(4096) as usize);
        for _ in 0..envc {
            let k = OsString::from_vec(take_bytes(&mut r)?);
            let v = OsString::from_vec(take_bytes(&mut r)?);
            env.push((k, v));
        }
        let cwd = PathBuf::from(OsString::from_vec(take_bytes(&mut r)?));
        let mut ctty = [0u8; 1];
        r.read_exact(&mut ctty)?;
        Ok(Self {
            program,
            args,
            env,
            cwd,
            ctty: ctty[0] != 0,
        })
    }
}

impl ExecOutcome {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16);
        match self {
            Self::Exited(c) => {
                out.push(0);
                out.extend_from_slice(&c.to_le_bytes());
            }
            Self::Signaled(s) => {
                out.push(1);
                out.extend_from_slice(&s.to_le_bytes());
            }
            Self::Failed(m) => {
                out.push(2);
                put_bytes(&mut out, m.as_bytes());
            }
        }
        out
    }

    pub fn decode(mut r: impl Read) -> std::io::Result<Self> {
        let mut kind = [0u8; 1];
        r.read_exact(&mut kind)?;
        let mut n = [0u8; 4];
        let k = kind[0];
        match k {
            0 => {
                r.read_exact(&mut n)?;
                Ok(Self::Exited(i32::from_le_bytes(n)))
            }
            1 => {
                r.read_exact(&mut n)?;
                Ok(Self::Signaled(i32::from_le_bytes(n)))
            }
            2 => Ok(Self::Failed(
                String::from_utf8_lossy(&take_bytes(&mut r)?).into_owned(),
            )),
            other => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unknown exec-runner outcome tag {other}"),
            )),
        }
    }
}

fn write_frame(sock: &mut UnixStream, body: &[u8]) -> std::io::Result<()> {
    sock.write_all(&(body.len() as u32).to_le_bytes())?;
    sock.write_all(body)?;
    sock.flush()
}

fn read_frame(sock: &mut UnixStream) -> std::io::Result<Vec<u8>> {
    let n = take_u32(sock)?;
    if n > MAX_FRAME {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("exec-runner frame of {n} bytes exceeds the {MAX_FRAME} cap"),
        ));
    }
    let mut buf = vec![0u8; n as usize];
    sock.read_exact(&mut buf)?;
    Ok(buf)
}

// ---------------------------------------------------------------------
// Descriptor passing
// ---------------------------------------------------------------------

/// Send stdio over `sock`, attached to a single byte.
fn send_fds(sock: &UnixStream, fds: [BorrowedFd<'_>; 3]) -> std::io::Result<()> {
    let mut space = [std::mem::MaybeUninit::<u8>::uninit(); 256];
    let mut buf = SendAncillaryBuffer::new(&mut space);
    if !buf.push(SendAncillaryMessage::ScmRights(&fds)) {
        return Err(std::io::Error::other(
            "exec-runner: control buffer too small for three descriptors",
        ));
    }
    let iov = [IoSlice::new(&[0u8])];
    let sent = retry_eintr(|| sendmsg(sock.as_fd(), &iov, &mut buf, SendFlags::empty()))?;
    if sent != 1 {
        return Err(std::io::Error::other(format!(
            "exec-runner: descriptor handshake wrote {sent} bytes, expected 1"
        )));
    }
    Ok(())
}

/// The descriptors arrive close-on-exec, in the same syscall. An earlier
/// request's target may be forked at any moment (see [`serve`]). If it
/// inherited this request's pipes, heph's reader would not see EOF for as long
/// as that target runs.
#[cfg(target_os = "linux")]
const RECV_FLAGS: RecvFlags = RecvFlags::CMSG_CLOEXEC;
/// macOS has no such flag. [`recv_fds`] marks them right after, and a target
/// forked in between marks them on its own way to `exec`
/// ([`hproc::descriptors`]).
#[cfg(not(target_os = "linux"))]
const RECV_FLAGS: RecvFlags = RecvFlags::empty();

/// Receive exactly the three stdio descriptors.
///
/// Reads **one** byte. A longer read could go past that byte and associate the
/// descriptors with the wrong request.
fn recv_fds(sock: &UnixStream) -> std::io::Result<[OwnedFd; 3]> {
    let mut space = [std::mem::MaybeUninit::<u8>::uninit(); 256];
    let mut buf = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0u8; 1];
    let mut iov = [IoSliceMut::new(&mut byte)];
    let msg = retry_eintr(|| recvmsg(sock.as_fd(), &mut iov, &mut buf, RECV_FLAGS))?;
    if msg.bytes == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            "exec-runner: client closed before the descriptor handshake",
        ));
    }

    let mut fds: Vec<OwnedFd> = Vec::with_capacity(3);
    for m in buf.drain() {
        if let RecvAncillaryMessage::ScmRights(rights) = m {
            fds.extend(rights);
        }
    }

    // A truncated control message means the kernel closed the descriptors it
    // could not fit. Without this check, the target could get the wrong
    // descriptors: the agent's own stdio, or another connection's pipe.
    if fds.len() != 3 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "exec-runner: expected 3 descriptors from the client, got {}",
                fds.len()
            ),
        ));
    }

    // Linux received them close-on-exec already (`RECV_FLAGS`).
    #[cfg(not(target_os = "linux"))]
    for fd in &fds {
        rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC)?;
    }

    let mut it = fds.into_iter();
    match (it.next(), it.next(), it.next()) {
        (Some(a), Some(b), Some(c)) => Ok([a, b, c]),
        _ => Err(std::io::Error::other(
            "exec-runner: descriptor count changed under us",
        )),
    }
}

fn retry_eintr<T>(mut f: impl FnMut() -> rustix::io::Result<T>) -> std::io::Result<T> {
    loop {
        match f() {
            Ok(v) => return Ok(v),
            Err(rustix::io::Errno::INTR) => continue,
            Err(e) => return Err(std::io::Error::from(e)),
        }
    }
}

// ---------------------------------------------------------------------
// The client — `heph __runner-exec`
// ---------------------------------------------------------------------

/// Everything the client needs, read from its own process.
///
/// Its argv *is* the target's argv and its environ *is* the target's
/// environment, so heph encodes neither for the client.
fn client_request(argv: Vec<OsString>) -> anyhow::Result<ExecRequest> {
    let mut it = argv.into_iter();
    let program = it
        .next()
        .ok_or_else(|| anyhow::anyhow!("{CLIENT_SUBCOMMAND}: no program after `--`"))?;
    let env = std::env::vars_os()
        .filter(|(k, _)| k != SOCK_ENV)
        .collect::<Vec<_>>();
    Ok(ExecRequest {
        program: PathBuf::from(program),
        args: it.collect(),
        env,
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        ctty: false,
    })
}

/// The `heph __runner-exec` entry point. Never returns.
///
/// Dispatched at the start of `main`, before clap, logging or any runtime, like
/// `__supervisor`. Its argv is the *target's* argv. So, unlike `__supervisor`,
/// `main` must only strip a prefix and never parse flags. It must also read
/// `args_os`, because a non-UTF-8 filename would panic `args()`.
pub fn client_main(argv_after_sep: Vec<OsString>) -> ! {
    match client_run(argv_after_sep) {
        Ok(outcome) => finish(outcome),
        Err(e) => {
            eprintln!("heph {CLIENT_SUBCOMMAND}: {e:#}");
            std::process::exit(126);
        }
    }
}

/// The socket a forwarded signal is written to, for the handler to reach.
///
/// A signal handler may touch almost nothing. So it reads the fd from an atomic
/// and does one `write(2)`, which is async-signal-safe.
static SIGNAL_SOCKET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Relay a terminal signal to the agent instead of dying of it.
extern "C" fn forward_signal(sig: i32) {
    let fd = SIGNAL_SOCKET.load(std::sync::atomic::Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // Signal numbers are small positive integers. A value that does not fit is
    // dropped, because a truncated byte would name a different signal to the
    // agent.
    let Ok(byte) = u8::try_from(sig) else {
        return;
    };
    let byte = [byte];
    // SAFETY: `write` is async-signal-safe, and the fd is this process's live
    // socket to the agent. The result is ignored on purpose: a failed write
    // loses one keystroke, but exiting would lose the session.
    unsafe {
        libc::write(fd, byte.as_ptr().cast(), 1);
    }
}

/// Send terminal signals on to the target rather than letting them kill this
/// process.
///
/// The client owns the controlling terminal: the exec driver asks for `setsid` +
/// `ctty`, and under a session runner the client is what gets them. So Ctrl+C
/// is delivered *here*. The target runs in another session and can never
/// receive it from the kernel, because a process group does not span sessions.
///
/// Without this, the client dies of the signal and the target never sees it.
/// The agent then reads the client's death as "the client is gone" and
/// escalates to `SIGKILL`. A Ctrl+C at an interactive prompt under `--shell`
/// would kill the whole session instead of interrupting the command in it.
///
/// `SIGTSTP` is not forwarded. It would suspend the target while this process
/// stays running, and the agent has no way to complete that job control.
fn forward_terminal_signals(sock: &UnixStream) {
    use std::os::fd::AsRawFd as _;
    SIGNAL_SOCKET.store(sock.as_raw_fd(), std::sync::atomic::Ordering::Relaxed);
    for sig in [libc::SIGINT, libc::SIGQUIT] {
        // SAFETY: installing a handler that is async-signal-safe by
        // construction (one `write`), on this process.
        unsafe {
            libc::signal(
                sig,
                forward_signal as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
}

fn client_run(argv_after_sep: Vec<OsString>) -> anyhow::Result<ExecOutcome> {
    let sock_path = std::env::var_os(SOCK_ENV).ok_or_else(|| {
        anyhow::anyhow!(
            "{SOCK_ENV} is not set. `heph {CLIENT_SUBCOMMAND}` is an internal subcommand heph \
             spawns for a target running under an agent exec runner; it is not meant to be run \
             by hand."
        )
    })?;
    let req = client_request(argv_after_sep)?;

    // SAFETY: fd 0 is this process's own stdin, open for the whole call.
    let stdin = unsafe { BorrowedFd::borrow_raw(0) };
    // SAFETY: fd 1 is this process's own stdout, open for the whole call.
    let stdout = unsafe { BorrowedFd::borrow_raw(1) };
    // SAFETY: fd 2 is this process's own stderr, open for the whole call.
    let stderr = unsafe { BorrowedFd::borrow_raw(2) };
    let fds = [stdin, stdout, stderr];
    exec_via_agent_inner(Path::new(&sock_path), &req, fds, true)
}

/// Run one request against an agent and wait for its outcome.
///
/// The whole client protocol is in one function, so the `__runner-exec`
/// subcommand and the protocol tests run the same code. A test with its own
/// handshake would not test the client.
pub fn exec_via_agent(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
) -> anyhow::Result<ExecOutcome> {
    exec_via_agent_inner(socket, req, fds, false)
}

/// [`exec_via_agent`], additionally relaying this process's terminal signals to
/// the target. Only the `__runner-exec` subcommand asks for that, because it
/// installs process-wide handlers. That is right for a process that stands in
/// for one target, and wrong for a test harness that shares its process.
fn exec_via_agent_inner(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
    relay_signals: bool,
) -> anyhow::Result<ExecOutcome> {
    let mut sock = start_via_agent(socket, req, fds)?;
    if relay_signals {
        forward_terminal_signals(&sock);
    }
    let body = read_frame(&mut sock).map_err(|e| {
        anyhow::anyhow!(
            "await the target's exit status from the agent: {e}. If the agent died, the target's \
             fate is unknown."
        )
    })?;
    Ok(ExecOutcome::decode(&body[..])?)
}

/// The request half of [`exec_via_agent`]: connect, hand over the descriptors,
/// send the request, and return the live connection without waiting.
///
/// It is separate so that a test can *drop* the returned socket. To the agent
/// that is exactly what a killed client looks like.
pub fn start_via_agent(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
) -> anyhow::Result<UnixStream> {
    let mut sock = UnixStream::connect(socket).map_err(|e| {
        anyhow::anyhow!(
            "connect to exec-runner agent at {socket:?}: {e}. The session that owns it may have \
             died."
        )
    })?;
    send_fds(&sock, fds).map_err(|e| anyhow::anyhow!("hand stdio to the agent: {e}"))?;
    write_frame(&mut sock, &req.encode())
        .map_err(|e| anyhow::anyhow!("send exec request to the agent: {e}"))?;
    Ok(sock)
}

/// Start an agent on `socket` in this process, for tests.
///
/// The real agent is a subcommand of the heph binary; this is the same
/// [`serve`] loop without the process boundary, so a test can exercise the
/// descriptor handshake, the fork, and the cancellation escalation without a
/// release build. `in_flight` is the registry the agent's own teardown kills
/// (see [`InFlight::kill_all`]); a test holds a handle to it to do the same.
pub fn serve_for_test(socket: &Path, in_flight: Arc<InFlight>) -> anyhow::Result<()> {
    serve(socket, in_flight)
}

/// The process groups of the targets an agent has started and not yet
/// finished with. The agent's teardown kills them.
///
/// Every target runs in a session of its own (`setsid` in [`run_one`]), so a
/// `killpg` on the agent's own group reaches none of them. An agent can exit
/// while a target is still running: heph was killed, or it finished while a
/// timed-out target was inside the agent's cancel grace. Without this, the
/// target and every worker it forked would keep running. They would hold heph's
/// pipes and write into a sandbox that is being deleted.
#[derive(Debug, Default)]
pub struct InFlight(std::sync::Mutex<Vec<i32>>);

impl InFlight {
    /// Record `pgid` until the returned guard is dropped.
    fn track(self: &Arc<Self>, pgid: i32) -> Tracked {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(pgid);
        Tracked {
            set: Arc::clone(self),
            pgid,
        }
    }

    /// `SIGKILL` the process group of every target in flight.
    ///
    /// There is no `SIGINT` and grace first: the agent is about to exit, and
    /// nothing is left to escalate after that. A group stays listed until
    /// [`run_one`] is done with it, which is after its leader is reaped. So a
    /// group can be signalled just after the reap, which `proc_exec`'s own
    /// group kill accepts too. The lock is held throughout, so no entry is
    /// removed during the walk.
    pub fn kill_all(&self) {
        let groups = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for &pgid in groups.iter() {
            killpg(pgid, libc::SIGKILL);
        }
    }
}

/// One entry in an [`InFlight`], removed when dropped.
struct Tracked {
    set: Arc<InFlight>,
    pgid: i32,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        let mut groups = self
            .set
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(i) = groups.iter().position(|&p| p == self.pgid) {
            groups.swap_remove(i);
        }
    }
}

/// Exit exactly the way the target did.
fn finish(outcome: ExecOutcome) -> ! {
    match outcome {
        ExecOutcome::Exited(code) => std::process::exit(code),
        ExecOutcome::Signaled(sig) => {
            // Re-raise so heph's `ExitStatus` reports `WIFSIGNALED`, not an
            // exit code that encodes the signal. Cores are disabled first:
            // re-raising SIGSEGV would otherwise write a multi-MB core per
            // crashing target, and on macOS start ReportCrash.
            let lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: setrlimit on this process, at the very end of its life,
            // single-threaded.
            unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) };
            // SAFETY: as above. This restores the default disposition, so the
            // raise terminates this process the way the target was terminated.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
            }
            // SAFETY: as above.
            unsafe {
                libc::raise(sig);
            }
            // Reached when the raise did not end this process, for example
            // because the signal is blocked. The exit must still differ from
            // success.
            std::process::exit(128 + sig)
        }
        ExecOutcome::Failed(msg) => {
            eprintln!("heph {CLIENT_SUBCOMMAND}: agent could not run the target: {msg}");
            std::process::exit(126)
        }
    }
}

// ---------------------------------------------------------------------
// The agent — `heph __runner-agent`
// ---------------------------------------------------------------------

/// The `heph __runner-agent --socket <path>` entry point.
///
/// Runs until its stdin closes ([`watch_parent`]) or it gets a `SIGTERM`
/// ([`on_sigterm`]). Like the client it is dispatched before clap, so `main`
/// parses its `--socket` flag and [`PLAN_FLAG`] by hand.
pub fn agent_main(socket: PathBuf, has_plan: bool) -> ! {
    // This comes before `serve` opens the socket, because heph reads the answer
    // as soon as it can connect.
    // SAFETY: no other thread exists. `main` starts none before it calls this,
    // and the threads below start later.
    let handoff = unsafe { crate::machine::handoff::take_over(&socket) };
    // SAFETY: as above.
    let opened = has_plan.then(|| unsafe { crate::opened::take_over(&socket) });
    if let Some(Err(e)) = opened {
        eprintln!("heph {AGENT_SUBCOMMAND}: {e:#}");
        std::process::exit(1);
    }
    let answered = handoff.and_then(|answer| answer.map_or(Ok(()), |answer| answer.write()));
    if let Err(e) = answered {
        // The agent serves all the same, and heph warns that there is no answer.
        // heph shows this line only if the launch fails.
        eprintln!("heph {AGENT_SUBCOMMAND}: take over the CA variables: {e:#}");
    }
    // Only here, never in `serve`: `serve_for_test` runs that loop in the test's
    // process. A test harness's stdin is closed, so watching it there would read
    // EOF immediately and kill the test runner's own process group.
    let in_flight = Arc::new(InFlight::default());
    watch_parent(socket.clone(), Arc::clone(&in_flight));
    on_sigterm(socket.clone(), Arc::clone(&in_flight));

    let code = match serve(&socket, in_flight) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("heph {AGENT_SUBCOMMAND}: {e:#}");
            1
        }
    };
    std::process::exit(code)
}

/// Undo the signal state that the launching shell left in place.
///
/// The agent's parent is whatever `devenv shell` (or any other environment
/// wrapper) runs commands under, and two pieces of signal state survive
/// `execve`:
///
/// - `SIGCHLD` set to `SIG_IGN` makes the kernel reap children on its own, so
///   `waitpid` returns `ECHILD` and **every** target's exit status is lost.
/// - A blocked `SIGINT` breaks the agent's own cancellation escalation.
fn reset_inherited_signal_state() {
    // SAFETY: called once, before any thread is spawned or any child forked.
    unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) };
    // SAFETY: as above. Writing to a closed client socket must be an `EPIPE`
    // this loop can report, not a signal that kills the whole agent.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };

    // SAFETY: `sigset_t` is a plain bitmask; zeroing then `sigemptyset` is the
    // documented way to build an empty set.
    let mut empty: libc::sigset_t = unsafe { std::mem::zeroed() };
    // SAFETY: `empty` is a live, correctly-sized `sigset_t`.
    unsafe { libc::sigemptyset(&mut empty) };
    // SAFETY: as above; a null oldset is allowed.
    unsafe { libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut()) };
}

fn serve(socket: &Path, in_flight: Arc<InFlight>) -> anyhow::Result<()> {
    reset_inherited_signal_state();

    // Dispatched at the top of `main`, the agent never reaches heph's own
    // `raise_open_file_limit`. It holds ~4 descriptors per in-flight target,
    // against a macOS soft limit of 256.
    raise_fd_limit();

    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| anyhow::anyhow!("create agent socket dir {parent:?}: {e}"))?;
    }
    // A session killed with `SIGKILL` leaves its socket file behind. Binding
    // over it is safe only because the path carries the session's fingerprint
    // and pid. The file is normally absent, so the error is not reported.
    _ = std::fs::remove_file(socket);

    let listener = UnixListener::bind(socket)
        .map_err(|e| anyhow::anyhow!("bind agent socket {socket:?}: {e}"))?;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| anyhow::anyhow!("agent runtime: {e}"))?;

    for conn in listener.incoming() {
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, "exec-runner agent: accept failed");
                continue;
            }
        };
        // Received here, on the accept thread, before this request's own spawn.
        // Earlier requests may spawn on the runtime at the same time, so the
        // order does not keep these descriptors out of their targets.
        // `RECV_FLAGS` does on Linux, and the forked child's own marking does on
        // macOS.
        let fds = match recv_fds(&conn) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "exec-runner agent: descriptor handshake failed");
                continue;
            }
        };
        rt.spawn(handle_conn(conn, fds, Arc::clone(&in_flight)));
    }
    Ok(())
}

/// Exit when heph goes away.
///
/// stdin is a pipe whose write end heph holds for the session's lifetime, so
/// EOF here means the parent is gone. This is the only teardown that cannot be
/// skipped: the OS closes descriptors at process exit whether or not the parent
/// ran any destructor. So it covers a panic, a `process::exit`, and a
/// `SIGKILL`, which a teardown hook would never see.
///
/// Without it a session agent outlives the heph that started it. Each one left
/// behind holds a socket, its own process group, and the descriptors it was
/// handed, and every build adds one more.
///
/// It exits through [`teardown`].
fn watch_parent(socket: PathBuf, in_flight: Arc<InFlight>) {
    std::thread::spawn(move || {
        let mut sink = [0u8; 64];
        loop {
            match std::io::stdin().read(&mut sink) {
                // EOF: the parent's write end is closed.
                Ok(0) => break,
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        teardown(&socket, &in_flight);
    });
}

/// The write end of the pipe [`on_sigterm`]'s thread reads, for the handler to
/// reach. As with [`SIGNAL_SOCKET`], a handler may do little more than one
/// `write(2)`, so it reads the fd from an atomic.
static SIGTERM_PIPE: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

extern "C" fn sigterm_to_pipe(_sig: i32) {
    let fd = SIGTERM_PIPE.load(std::sync::atomic::Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // SAFETY: `write` is async-signal-safe, and the fd is this process's own
    // pipe, never closed once published. A second SIGTERM finding the pipe
    // full loses nothing: the first byte already started the teardown.
    unsafe {
        libc::write(fd, [1u8].as_ptr().cast(), 1);
    }
}

/// Run [`teardown`] on `SIGTERM` rather than dying of it.
///
/// To end a session normally, heph sends `SIGTERM` to the agent's group, and
/// [`teardown`] sends that group one itself. The default action would end the
/// agent and leave the targets in flight running: they are in sessions of their
/// own, so they never get the signal.
///
/// The handler only writes a byte to a pipe. A thread reads it and does the
/// work, which takes a lock and so cannot happen in the handler. If the pipe
/// cannot be made, the default action stays.
fn on_sigterm(socket: PathBuf, in_flight: Arc<InFlight>) {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a live two-element array, as `pipe` requires.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        tracing::warn!(
            error = %std::io::Error::last_os_error(),
            "exec-runner agent: no SIGTERM pipe; a SIGTERM will not reach the targets in flight"
        );
        return;
    }
    use std::os::fd::FromRawFd as _;
    let [read, write] = fds;
    // SAFETY: `pipe` just returned this descriptor, owned by nobody else.
    let read = unsafe { OwnedFd::from_raw_fd(read) };
    // SAFETY: as above.
    let write = unsafe { OwnedFd::from_raw_fd(write) };
    // Close-on-exec, or every target inherits both ends.
    for fd in [&read, &write] {
        if rustix::io::fcntl_setfd(fd, rustix::io::FdFlags::CLOEXEC).is_err() {
            return;
        }
    }
    // Published for the life of the process: the handler may run at any time,
    // so the descriptor is never closed.
    SIGTERM_PIPE.store(
        std::os::fd::IntoRawFd::into_raw_fd(write),
        std::sync::atomic::Ordering::Relaxed,
    );
    // SAFETY: the handler only loads an atomic and calls `write`, both
    // async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGTERM,
            sigterm_to_pipe as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
    std::thread::spawn(move || {
        let mut read = std::fs::File::from(read);
        let mut byte = [0u8; 1];
        loop {
            match read.read(&mut byte) {
                Ok(0) => return,
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
        teardown(&socket, &in_flight);
    });
}

/// Ends the agent, for a closed stdin and for a `SIGTERM` alike.
///
/// Every target still in flight is killed first: each runs in a session of its
/// own, so no signal to the agent's group reaches it. Then the agent's own
/// group is signalled, which includes the launch wrapper, so nothing the agent
/// started is left running.
fn teardown(socket: &Path, in_flight: &InFlight) {
    // Once only: the `killpg` below delivers a SIGTERM to this process too. With
    // [`on_sigterm`] installed, that calls this function on another thread, and
    // two threads must not race to `exit`.
    static TORN_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if TORN_DOWN.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    remove_files(socket);
    in_flight.kill_all();
    // SAFETY: reads this process's own process-group id.
    let pgrp = unsafe { libc::getpgrp() };
    // SAFETY: our own process group, which `setsid` in the parent made us
    // the leader of.
    unsafe { libc::killpg(pgrp, libc::SIGTERM) };
    std::process::exit(0);
}

/// Delete `socket` and the files beside it. A heph that was killed deletes none of
/// them, and the files hold values of environment variables.
fn remove_files(socket: &Path) {
    _ = std::fs::remove_file(socket);
    drop(crate::machine::handoff::Files::beside(socket));
    drop(crate::opened::Files::beside(socket));
}

fn raise_fd_limit() {
    // SAFETY: `rlimit` is a plain struct of integers.
    let mut lim: libc::rlimit = unsafe { std::mem::zeroed() };
    // SAFETY: `lim` is a live, correctly-sized `rlimit`.
    let got = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) };
    if got == 0 {
        lim.rlim_cur = lim.rlim_max;
        // SAFETY: as above; raising the soft limit to the hard one always
        // validates.
        unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &lim) };
    }
}

async fn handle_conn(conn: UnixStream, fds: [OwnedFd; 3], in_flight: Arc<InFlight>) {
    let mut conn = conn;
    let outcome = match run_one(&mut conn, fds, &in_flight).await {
        Ok(o) => o,
        Err(e) => ExecOutcome::Failed(format!("{e:#}")),
    };
    if let Err(e) = write_frame(&mut conn, &outcome.encode()) {
        tracing::warn!(error = %e, "exec-runner agent: could not report the outcome");
    }
}

/// The variable with the user's id and language that macOS adds to a process by
/// itself.
const MACOS_USER_ENV: &str = "__CF_USER_TEXT_ENCODING";

/// `env_clear` + the runner's environment + the target's.
///
/// The runner's half is this process's own `environ`: the environment the
/// launch command (`devenv shell --`, `docker run …`) put the agent in, after
/// [`crate::opened`] checked and changed it as the session config asks. The
/// launch itself starts from `env_clear` plus the session config's hashed
/// `launch_env` ([`crate::session`]), so heph's own environment is no part of
/// it. The target's half is `request`, which is the client's `environ` and
/// therefore exactly the environment heph built for the target.
///
/// The agent handles three keys itself:
///
/// - [`SOCK_ENV`], which is how the client found this agent, is removed.
/// - `PATH` is a list both sides contribute to. The target's entries (its
///   tools, then anything it declared) come first, then the environment's.
/// - [`PATH_SUFFIX_ENV`] is what heph supplies. It goes behind both on `PATH`.
fn agent_environment(request: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    let find = |key: &str| {
        request
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let target_path = find("PATH");
    let suffix = find(PATH_SUFFIX_ENV);

    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| k != SOCK_ENV && k != PATH_SUFFIX_ENV && k != "PATH")
        .collect();
    let runner_path = std::env::var_os("PATH");

    for (k, v) in request {
        if k == "PATH" || k == SOCK_ENV || k == PATH_SUFFIX_ENV {
            continue;
        }
        match env.iter_mut().find(|(existing, _)| *existing == k) {
            Some(slot) => slot.1 = v,
            None => env.push((k, v)),
        }
    }

    if let Some(path) = crate::join_path(target_path.into_iter().chain(runner_path).chain(suffix)) {
        env.push((OsString::from("PATH"), path));
    }
    // Both this process and the client can have it.
    env.retain(|(name, _)| name != MACOS_USER_ENV);
    env
}

async fn run_one(
    conn: &mut UnixStream,
    fds: [OwnedFd; 3],
    in_flight: &Arc<InFlight>,
) -> anyhow::Result<ExecOutcome> {
    let body = read_frame(conn).map_err(|e| anyhow::anyhow!("read exec request: {e}"))?;
    let req = ExecRequest::decode(&body[..]).map_err(|e| anyhow::anyhow!("decode request: {e}"))?;

    let [stdin, stdout, stderr] = fds;
    // Use `hproc`, not a second fork/dup2 here. `Spec`'s `pre_exec` already does
    // the `setsid` + `TIOCSCTTY` this needs, on both backends and
    // async-signal-safely, and `Handle` already owns the SIGCHLD bookkeeping.
    let spec = proc_exec::Spec {
        program: req.program.clone(),
        args: req.args,
        // `env_clear`, then the runner's environment, then the target's.
        //
        // The runner's environment is this agent's own `environ`, because the
        // launch put the agent inside it. So there is nothing to declare and
        // nothing to keep in sync. It is in the consumer's cache key already: a
        // consumer names the runner target, and that target's hashout is one of
        // its hashed inputs.
        //
        // The target's own values go on top, so a target that declares a
        // variable, a dep or a tool gets what it declared even when the
        // environment it runs in sets the same variable.
        env: agent_environment(req.env),
        cwd: req.cwd,
        stdin: proc_exec::StdioSpec::Fd(stdin),
        stdout: proc_exec::StdioSpec::Fd(stdout),
        stderr: proc_exec::StdioSpec::Fd(stderr),
        // Its own session, so cancelling one target cannot reach another's
        // process group, and this agent's `killpg` reaches the whole tree.
        setsid: true,
        ctty: req.ctty,
    };

    let handle =
        proc_exec::spawn(spec).map_err(|e| anyhow::anyhow!("spawn {:?}: {e}", req.program))?;
    let pgid = handle.pid();
    // Listed until this function returns, which is after the last `killpg`
    // below. So the agent's teardown reaches the group for as long as this
    // function might still have to kill it.
    let _tracked = in_flight.track(pgid);

    let cancel = Arc::new(hcore::hasync::StdCancellationToken::new());
    let waiter = handle.spawn_wait(cancel.clone());

    // Two things arrive on this socket after the handshake, and they mean
    // opposite things.
    //
    // **A byte is a signal to forward.** The kernel can never deliver a terminal
    // signal to the target: the controlling terminal belongs to the *client's*
    // session, the target is in another one, and a process group cannot span
    // sessions. Ctrl+C therefore reaches only the client. The client relays the
    // signal number here, and only this code can send it to the target's process
    // group. Without it, Ctrl+C in `--shell` would kill the client, and that
    // would end the whole session instead of interrupting the command in it.
    //
    // **EOF means the client is gone.** The kernel guarantees it even when the
    // client is killed with `SIGKILL`, and this agent must escalate from there.
    //
    // A relayed signal is a cancel too, and is remembered as one. Once the
    // target exits, whatever is left of its group is killed, as `proc_exec` does
    // for a cancelled local target. This has a cost at a `--shell` prompt: a
    // background job that ignores SIGINT dies when a Ctrl+C ends the shell.
    let relayed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let eof = tokio::task::spawn_blocking({
        let peer = conn.try_clone().ok();
        let relayed = Arc::clone(&relayed);
        move || {
            let Some(mut peer) = peer else {
                return;
            };
            let mut byte = [0u8; 1];
            loop {
                match peer.read(&mut byte) {
                    // The client is gone: the cancel path below runs.
                    Ok(0) | Err(_) => return,
                    // `killpg`, not `kill`: the target is a process-group
                    // leader, and a Ctrl+C is usually meant for a shell's own
                    // children. `relayed` is set before the signal is sent, so
                    // a target that the signal ends is never seen exiting
                    // without it.
                    Ok(_) => {
                        relayed.store(true, std::sync::atomic::Ordering::Release);
                        killpg(pgid, i32::from(byte[0]));
                    }
                }
            }
        }
    });

    // `&mut waiter` in the select, so the cancel arm can still await it. That arm
    // must reap the target it just signalled. Otherwise the client is told the
    // target is gone while it is still running.
    let mut waiter = waiter;
    tokio::select! {
        status = &mut waiter => {
            // The target is reaped, which is what makes its id safe to signal
            // (see `hproc::process_supervisor::kill_group`). Kill what a
            // relayed signal left of its group: a descendant that ignored the
            // SIGINT, as a shell's `&` job does.
            if relayed.load(std::sync::atomic::Ordering::Acquire) {
                killpg(pgid, libc::SIGKILL);
            }
            match status {
                Ok(Ok(st)) => Ok(outcome_of(st)),
                Ok(Err(e)) => Ok(ExecOutcome::Failed(format!("wait for target: {e}"))),
                Err(e) => Ok(ExecOutcome::Failed(format!("target wait task: {e}"))),
            }
        }
        _ = eof => {
            // The same steps as `proc_exec`'s own cancel, so a cancelled agent
            // target dies the way a cancelled local one does. SIGINT the group,
            // then SIGKILL it if the target outlives the grace. Once the target
            // is reaped, SIGKILL what is left of the group either way.
            killpg(pgid, libc::SIGINT);
            let status = match tokio::time::timeout(proc_exec::CANCEL_GRACE, &mut waiter).await {
                Ok(status) => status,
                Err(_elapsed) => {
                    killpg(pgid, libc::SIGKILL);
                    // Reap it before answering. heph queues the sandbox for
                    // removal as soon as the client is reaped, so replying
                    // while the target is still alive leaves a process writing
                    // into a directory the cleaner is deleting.
                    waiter.await
                }
            };
            killpg(pgid, libc::SIGKILL);
            match status {
                Ok(Ok(st)) => Ok(outcome_of(st)),
                _ => Ok(ExecOutcome::Signaled(libc::SIGKILL)),
            }
        }
    }
}

fn outcome_of(status: std::process::ExitStatus) -> ExecOutcome {
    use std::os::unix::process::ExitStatusExt as _;
    if let Some(sig) = status.signal() {
        ExecOutcome::Signaled(sig)
    } else {
        ExecOutcome::Exited(status.code().unwrap_or(1))
    }
}

fn killpg(pgid: i32, sig: i32) {
    if pgid <= 0 {
        return;
    }
    // SAFETY: killpg on a pgid this agent created via `setsid`.
    unsafe {
        libc::killpg(pgid, sig);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req() -> ExecRequest {
        ExecRequest {
            program: PathBuf::from("/bin/echo"),
            args: vec![OsString::from("a"), OsString::from("b")],
            env: vec![(OsString::from("K"), OsString::from("V"))],
            cwd: PathBuf::from("/sandbox"),
            ctty: true,
        }
    }

    #[test]
    fn a_teardown_leaves_no_file_of_the_session() {
        let dir = tempfile::tempdir().expect("tempdir");
        for name in [
            "s.sock",
            "s.env",
            "s.cas",
            "s.plan",
            "s.refusal",
            "s.applied",
            "other.env",
        ] {
            std::fs::write(dir.path().join(name), "").expect("write");
        }
        remove_files(&dir.path().join("s.sock"));
        let left = std::fs::read_dir(dir.path()).expect("list");
        let left: Vec<_> = left.map(|e| e.expect("entry").file_name()).collect();
        assert_eq!(left, ["other.env"]);
    }

    /// On Linux only `RECV_FLAGS` does this; nothing sets the flag afterwards.
    #[test]
    fn received_descriptors_are_close_on_exec() {
        let (client, agent) = UnixStream::pair().expect("socketpair");
        let null = std::fs::File::open("/dev/null").expect("open /dev/null");
        send_fds(&client, [null.as_fd(), null.as_fd(), null.as_fd()]).expect("send");
        for fd in recv_fds(&agent).expect("receive") {
            let flags = rustix::io::fcntl_getfd(&fd).expect("flags");
            assert!(flags.contains(rustix::io::FdFlags::CLOEXEC));
        }
    }

    #[test]
    fn request_round_trips() {
        let r = req();
        let decoded = ExecRequest::decode(&r.encode()[..]).expect("decode");
        assert_eq!(decoded, r);
    }

    /// argv and env stay `OsString` through the whole wire format, because a
    /// non-UTF-8 argument or value is legal on every supported target. A text
    /// encoding would silently corrupt it.
    #[test]
    fn request_preserves_non_utf8_bytes() {
        let raw = OsString::from_vec(vec![0xff, 0xfe, b'x']);
        let mut r = req();
        r.args = vec![raw.clone()];
        r.env = vec![(OsString::from("K"), raw.clone())];
        r.program = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));

        let decoded = ExecRequest::decode(&r.encode()[..]).expect("decode");
        assert_eq!(decoded.args, vec![raw.clone()]);
        assert_eq!(decoded.env, vec![(OsString::from("K"), raw)]);
        assert_eq!(decoded.program, r.program);
    }

    #[test]
    fn empty_argv_and_env_round_trip() {
        let r = ExecRequest {
            program: PathBuf::from("/bin/true"),
            args: vec![],
            env: vec![],
            cwd: PathBuf::from("/"),
            ctty: false,
        };
        assert_eq!(ExecRequest::decode(&r.encode()[..]).expect("decode"), r);
    }

    #[test]
    fn outcomes_round_trip() {
        for o in [
            ExecOutcome::Exited(0),
            ExecOutcome::Exited(42),
            ExecOutcome::Signaled(11),
            ExecOutcome::Failed("nope".to_string()),
        ] {
            assert_eq!(ExecOutcome::decode(&o.encode()[..]).expect("decode"), o);
        }
    }

    #[test]
    fn a_corrupt_length_is_rejected_rather_than_allocated() {
        let mut bytes = (MAX_FRAME + 1).to_le_bytes().to_vec();
        bytes.extend_from_slice(b"junk");
        let err = ExecRequest::decode(&bytes[..]).expect_err("must reject");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn a_truncated_frame_is_an_error_not_a_partial_request() {
        let full = req().encode();
        let err = ExecRequest::decode(&full[..full.len() / 2]).expect_err("must reject");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// The socket path is a control value, not a part of the target's
    /// environment. The client must strip it, so that the target's environment
    /// is exactly what its cache key describes.
    #[test]
    fn the_client_strips_the_socket_variable() {
        // SAFETY: single-threaded test.
        unsafe { std::env::set_var(SOCK_ENV, "/tmp/whatever.sock") };
        let r = client_request(vec![OsString::from("/bin/true")]).expect("request");
        assert!(!r.env.iter().any(|(k, _)| k == SOCK_ENV));
        // SAFETY: as above.
        unsafe { std::env::remove_var(SOCK_ENV) };
    }

    fn path_of(env: &[(OsString, OsString)]) -> Option<OsString> {
        env.iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
    }

    /// macOS adds this variable to the client, which sends its environment. Without
    /// the filter, each target of a session gets the id of the user, which is in no
    /// cache key.
    #[test]
    fn a_target_does_not_get_the_variable_that_macos_adds_for_the_user() {
        let var = |name: &str, value: &str| (OsString::from(name), OsString::from(value));
        let env = agent_environment(vec![var(MACOS_USER_ENV, "0x1F5:0:2"), var("OUT", "a.txt")]);
        assert!(env.contains(&var("OUT", "a.txt")));
        assert!(!env.iter().any(|(name, _)| name == MACOS_USER_ENV));
    }

    /// The order a devenv or nix runner must produce: the target's own entries,
    /// then the environment's, then heph's builtins. If the builtins came before
    /// the environment's entries, heph's `sed` would shadow the one the
    /// environment pins, under a cache key that names that environment.
    #[test]
    fn heph_builtins_follow_the_agents_own_path() {
        let env = agent_environment(vec![
            (OsString::from("PATH"), OsString::from("/sandbox/bin")),
            (
                OsString::from(PATH_SUFFIX_ENV),
                OsString::from("/heph/coreutils/bin"),
            ),
        ]);
        let expected = crate::join_path(
            [OsString::from("/sandbox/bin")]
                .into_iter()
                .chain(std::env::var_os("PATH"))
                .chain([OsString::from("/heph/coreutils/bin")]),
        );
        assert_eq!(path_of(&env), expected);
        assert!(
            !env.iter().any(|(k, _)| k == PATH_SUFFIX_ENV),
            "a control value must not reach the target"
        );
    }
}
