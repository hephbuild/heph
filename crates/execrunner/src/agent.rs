//! Agent mode: running a target inside an environment somebody else is holding
//! open.
//!
//! A wrap runner pays its environment's startup cost on every exec. For a
//! `devenv shell` that is seconds, per target. Agent mode pays it once: a
//! long-lived process lives *inside* the environment and forks targets on
//! request.
//!
//! # Why there are two hidden subcommands
//!
//! Only something already inside the environment can create a process there, so
//! heph starts exactly one helper in it — `heph __runner-agent --socket S`.
//! That is the agent.
//!
//! But heph now has a target it did not fork: it cannot `waitpid` it, cannot
//! put it in a process group, and cannot hand it a pipe or a PTY. Everything
//! heph's output streaming and cancellation is built on assumes the target is
//! *this* process's child. So heph forks a small client — `heph
//! __runner-exec` — exactly where it would have forked the target, with stdio
//! already wired. The client hands those descriptors to the agent over
//! `SCM_RIGHTS`, and the agent `dup2`s them onto the target's 0/1/2.
//!
//! ```text
//! heph ──fork──▶ __runner-exec ──socket──▶ __runner-agent ──fork──▶ target
//!                      │          SCM_RIGHTS        │
//!                      └────── its own fds 0,1,2 ───┘
//! ```
//!
//! **Passed, not proxied.** The output bytes never travel through the socket,
//! so none of the bounded-drain or PTY line-discipline handling is re-derived
//! on a new transport. From heph's side an agent-mode target looks like every
//! other target: one process it forked, whose output it reads and whose exit
//! code it trusts. The client is that illusion, and it costs one small process
//! per target.
//!
//! # Framing
//!
//! `SOCK_STREAM` on both platforms — **not** `SOCK_SEQPACKET`, which macOS does
//! not support on `AF_UNIX`. Descriptors passed over a byte stream attach to
//! the byte they rode with, so a reader that reads past that byte associates
//! them with the wrong request. The discipline that makes this safe: the
//! descriptors ride on a single-byte `sendmsg`, and the receiver's `recvmsg`
//! asks for exactly one byte. Everything after is ordinary length-prefixed
//! reads.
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
/// One of exactly three control values that ride the environment, with
/// [`PATH_SUFFIX_ENV`] and [`REPORT_ENV`]; the client forwards none of them but
/// [`PATH_SUFFIX_ENV`]. Everything else — cwd, the ctty flag, argv, the report
/// path — travels in the request frame, so the agent's strip is exact keys rather than a prefix
/// scan. A prefix scan would silently rob a target of a legitimately-named
/// variable, and the target's environment would then differ from the one its
/// cache key describes.
pub const SOCK_ENV: &str = "HEPH_RUNNER_SOCK";

/// Environment variable carrying the `PATH` entries that go **behind** the
/// agent's own — heph's builtin utilities.
///
/// The client cannot place them: it does not know the agent's `PATH`, and
/// anything on the `PATH` it forwards leads the agent's. So they ride
/// separately and [`agent_environment`] appends them last. Rides the
/// environment rather than the request frame because the host composes it
/// after the runner has prepared the spec, and the environment is the one part
/// of the spec that reaches the client unchanged.
pub const PATH_SUFFIX_ENV: &str = "HEPH_RUNNER_PATH_SUFFIX";

/// Environment variable naming the file the agent writes its verdict on the
/// target's process group to ([`AgentReport`]).
///
/// Set by the spawning side ([`crate::spawn_io_with_path`]) on the client's own
/// environment, after the runner prepared the spec: a per-spawn path, so it
/// must reach no hash and no target. The client takes it out of the
/// environment it forwards, as it does [`SOCK_ENV`], and sends the path in
/// [`ExecRequest::report`] instead: an agent that predates the report ignores
/// that field, where it would have passed an environment entry on to the
/// target. The agent strips the key as well, in case a client ever forwards it.
///
/// The agent writes the file itself rather than replying and leaving it to
/// the client, because the client may be gone: a cancelled or timed-out run's
/// client is `SIGKILL`ed after its grace, while the agent is still killing
/// and confirming the target's group.
pub const REPORT_ENV: &str = "HEPH_RUNNER_REPORT";

/// What the agent writes to [`REPORT_ENV`]'s file when it confirmed the
/// target's group empty. Anything else — an empty file, no file, other
/// bytes — is "not confirmed".
const REPORT_GROUP_EMPTY: &[u8] = b"group-empty\n";

/// The prefix of every report file's name, which the agent checks before it
/// writes one.
const REPORT_PREFIX: &str = "report-";

/// How long a failed target's leftover group gets to die once `SIGKILL`ed
/// before the agent reports it not confirmed empty.
const LEFTOVER_KILL_WITHIN: std::time::Duration = std::time::Duration::from_secs(2);

/// The `heph __runner-agent` subcommand name.
pub const AGENT_SUBCOMMAND: &str = "__runner-agent";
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
    /// Make the passed stdin the target's controlling terminal — the `--shell`
    /// path. Mirrors `proc_exec::Spec::ctty`.
    pub ctty: bool,
    /// The file the agent writes its verdict on the target's group to
    /// ([`AgentReport`]), when the spawning side armed one.
    ///
    /// On the wire it is the last field, present only when set. Additive both
    /// ways: an older agent decodes the request up to `ctty` and never looks
    /// past it, and an older client's request ends there, which reads as no
    /// report.
    pub report: Option<PathBuf>,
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

/// The agent's whole answer to one request: how the target ended, and whether
/// the agent then confirmed that nothing it started is still running.
///
/// On the wire the confirmation is one byte **inside** the outcome's frame,
/// after the outcome. Additive both ways: an older client decodes the outcome
/// from the front of the body and never looks past it, and an older agent's
/// body simply ends there, which reads as not confirmed. A byte after the
/// frame instead would hang a newer client on an older agent, which keeps its
/// end of the socket open until the client closes it.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecReply {
    pub outcome: ExecOutcome,
    /// The target exited non-zero (or of a signal), and the agent then
    /// `SIGKILL`ed what was left of its process group, reaped what it could
    /// and saw the group gone. False in every other case, including an agent
    /// that predates the report.
    pub group_confirmed_empty: bool,
}

impl ExecReply {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = self.outcome.encode();
        out.push(u8::from(self.group_confirmed_empty));
        out
    }

    /// The outcome, then the confirmation byte if there is one: a body that
    /// ends after the outcome is an older agent's, not confirmed.
    pub fn decode(body: &[u8]) -> std::io::Result<Self> {
        let mut r = body;
        let outcome = ExecOutcome::decode(&mut r)?;
        Ok(Self {
            outcome,
            group_confirmed_empty: r.first() == Some(&1),
        })
    }
}

/// Where the agent leaves what it found of a target's process group, for the
/// driver that spawned the client to read (engine-retry I6 case b).
///
/// Created empty, exclusively, next to the agent's socket (a directory private
/// to this user) when the spawn is armed, and removed when this is dropped.
/// Empty, absent or anything but the confirmation reads as not confirmed, so
/// an agent that never writes it fails safe.
#[derive(Debug)]
pub struct AgentReport {
    path: tempfile::TempPath,
}

/// How often [`AgentReport::wait_group_confirmed_empty`] looks at the file.
const REPORT_POLL: std::time::Duration = std::time::Duration::from_millis(20);

impl AgentReport {
    /// Arm a spawn the runner turned into an agent client (its environment
    /// carries [`SOCK_ENV`]): create the report file and name it in `env` under
    /// [`REPORT_ENV`]. `None`, with `env` untouched, for any other spawn.
    /// `Some(Err)`, with `env` untouched, when the file cannot be created —
    /// the report is only ever a reason to retry, so its absence costs a
    /// retry, never the run.
    pub fn arm(env: &mut Vec<(OsString, OsString)>) -> Option<std::io::Result<Self>> {
        let socket = env.iter().find(|(k, _)| k == SOCK_ENV).map(|(_, v)| v)?;
        let Some(dir) = Path::new(socket).parent() else {
            return Some(Err(std::io::Error::other(format!(
                "the agent socket {socket:?} has no directory"
            ))));
        };
        let file = match tempfile::Builder::new()
            .prefix(REPORT_PREFIX)
            .tempfile_in(dir)
        {
            Ok(f) => f,
            Err(e) => {
                tracing::debug!(dir = %dir.display(), error = %e, "exec-runner: cannot create the agent report file; the group will read as not confirmed");
                return Some(Err(e));
            }
        };
        let path = file.into_temp_path();
        env.retain(|(k, _)| k != REPORT_ENV);
        env.push((OsString::from(REPORT_ENV), path.as_os_str().to_owned()));
        Some(Ok(Self { path }))
    }

    /// Whether the agent confirmed the target's process group empty. Before
    /// the agent has written it, "not confirmed".
    pub fn group_confirmed_empty(&self) -> bool {
        std::fs::read(&self.path).is_ok_and(|b| b == REPORT_GROUP_EMPTY)
    }

    /// [`group_confirmed_empty`](Self::group_confirmed_empty), waiting up to
    /// `within` for the agent to write it. Blocking: for a cancelled run,
    /// whose client was killed while the agent may still be killing and
    /// confirming the target's group. Returns at once when it is confirmed.
    pub fn wait_group_confirmed_empty(&self, within: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + within;
        loop {
            if self.group_confirmed_empty() {
                return true;
            }
            if std::time::Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(REPORT_POLL);
        }
    }

    /// The file's path: what the agent writes to.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

/// The report file a request names ([`ExecRequest::report`]), when it is one
/// this agent may write: a `report-` file directly in `report_dir`, the
/// agent's socket directory, where [`AgentReport::arm`] creates it. Anything
/// else is not written; the group then reads as not confirmed.
fn report_path(named: Option<&Path>, report_dir: &Path) -> Option<PathBuf> {
    let path = named?;
    let prefixed = path
        .file_name()
        .is_some_and(|n| n.as_bytes().starts_with(REPORT_PREFIX.as_bytes()));
    (prefixed && path.parent() == Some(report_dir)).then(|| path.to_path_buf())
}

/// Write the agent's verdict on a target's group where [`report_path`] said.
/// Best effort — a write that fails leaves the file empty, which reads as not
/// confirmed. Nothing is written for an unconfirmed group, which reads the
/// same.
///
/// No `create`: the file is the spawn's, made by [`AgentReport::arm`] and
/// removed when the driver is done with the run. A verdict that lands after
/// that, for a run the driver dropped, must not leave a file behind.
fn write_report(path: Option<&Path>, group_confirmed_empty: bool) {
    let Some(path) = path.filter(|_| group_confirmed_empty) else {
        return;
    };
    let written = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(path)
        .and_then(|mut f| f.write_all(REPORT_GROUP_EMPTY));
    if let Err(e) = written {
        tracing::debug!(path = %path.display(), error = %e, "exec-runner agent: could not write the group report; it reads as not confirmed");
    }
}

/// `SIGKILL` what is left of the reaped target's group `pgid`, reap what the
/// agent adopted, and confirm the group gone; then write the verdict to the
/// request's report file. The group is this agent's, out of the driver's
/// reach, so only the agent can (engine-retry I6 case b).
async fn confirm_group_empty(pgid: i32, report: Option<PathBuf>) -> bool {
    tokio::task::spawn_blocking(move || {
        let empty = hproc::process_supervisor::kill_group_until_empty(pgid, LEFTOVER_KILL_WITHIN);
        write_report(report.as_deref(), empty);
        empty
    })
    .await
    .unwrap_or(false)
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
        if let Some(report) = &self.report {
            put_bytes(&mut out, report.as_os_str().as_bytes());
        }
        out
    }

    /// One request frame's body. Takes the whole body rather than a reader
    /// because the last field, [`report`](Self::report), is optional: it is
    /// there when bytes remain after `ctty`.
    pub fn decode(mut r: &[u8]) -> std::io::Result<Self> {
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
        let report = if r.is_empty() {
            None
        } else {
            Some(PathBuf::from(OsString::from_vec(take_bytes(&mut r)?)))
        };
        Ok(Self {
            program,
            args,
            env,
            cwd,
            ctty: ctty[0] != 0,
            report,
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

/// Send stdio over `sock`, riding on a single byte.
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

/// Receive exactly the three stdio descriptors.
///
/// Reads **one** byte, which is what keeps the descriptors associated with this
/// request rather than whichever one the reader happened to buffer past.
fn recv_fds(sock: &UnixStream) -> std::io::Result<[OwnedFd; 3]> {
    let mut space = [std::mem::MaybeUninit::<u8>::uninit(); 256];
    let mut buf = RecvAncillaryBuffer::new(&mut space);
    let mut byte = [0u8; 1];
    let mut iov = [IoSliceMut::new(&mut byte)];
    let msg = retry_eintr(|| recvmsg(sock.as_fd(), &mut iov, &mut buf, RecvFlags::empty()))?;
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
    // could not fit. Left unchecked, we would `dup2` whatever happened to land
    // in the array — the agent's own stdio, or another connection's pipe.
    if fds.len() != 3 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "exec-runner: expected 3 descriptors from the client, got {}",
                fds.len()
            ),
        ));
    }

    // Mark them close-on-exec before any other connection can fork.
    //
    // Linux could have done this atomically in `recvmsg` via `MSG_CMSG_CLOEXEC`;
    // macOS has no such flag, so it is a separate syscall on both for one
    // implementation. Without it a concurrently-forked target inherits this
    // request's pipes — heph's reader then never sees EOF, because a process it
    // knows nothing about is holding the write end — and inherits the control
    // socket too, which is what cancellation's EOF depends on. The agent
    // serialises receive-and-spawn (see `serve`) so nothing forks inside this
    // window.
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
/// environment, so nothing is re-encoded on the way in.
fn client_request(argv: Vec<OsString>) -> anyhow::Result<ExecRequest> {
    let mut it = argv.into_iter();
    let program = it
        .next()
        .ok_or_else(|| anyhow::anyhow!("{CLIENT_SUBCOMMAND}: no program after `--`"))?;
    // `REPORT_ENV` leaves the environment for its own field, which an older
    // agent ignores rather than handing on to the target.
    let mut report = None;
    let env = std::env::vars_os()
        .filter(|(k, v)| {
            if k == REPORT_ENV {
                report = Some(PathBuf::from(v));
                return false;
            }
            k != SOCK_ENV
        })
        .collect::<Vec<_>>();
    Ok(ExecRequest {
        program: PathBuf::from(program),
        args: it.collect(),
        env,
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        ctty: false,
        report,
    })
}

/// The `heph __runner-exec` entry point. Never returns.
///
/// Dispatched from the first statement of `main`, before clap, logging or any
/// runtime — the same shape `__supervisor` uses. Its argv is the *target's*
/// argv, so unlike `__supervisor` it must be a pure prefix strip rather than a
/// flag parse, and it must read `args_os` (a non-UTF-8 filename would panic
/// `args()`).
pub fn client_main(argv_after_sep: Vec<OsString>) -> ! {
    match client_run(argv_after_sep) {
        // The agent wrote the group report itself, before replying.
        Ok(reply) => finish(reply.outcome),
        Err(e) => {
            eprintln!("heph {CLIENT_SUBCOMMAND}: {e:#}");
            std::process::exit(126);
        }
    }
}

/// The socket a forwarded signal is written to, for the handler to reach.
///
/// A signal handler may touch almost nothing, so the fd travels through an
/// atomic and the handler does one `write(2)` — which is async-signal-safe.
static SIGNAL_SOCKET: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

/// Relay a terminal signal to the agent instead of dying of it.
extern "C" fn forward_signal(sig: i32) {
    let fd = SIGNAL_SOCKET.load(std::sync::atomic::Ordering::Relaxed);
    if fd < 0 {
        return;
    }
    // Signal numbers are small positive integers; a value that does not fit is
    // not one this relay knows how to name, and dropping it is better than
    // writing a byte that means a different signal on the far side.
    let Ok(byte) = u8::try_from(sig) else {
        return;
    };
    let byte = [byte];
    // SAFETY: `write` is async-signal-safe, and the fd is this process's live
    // socket to the agent. Best effort on purpose: a short or failed write
    // loses one keystroke, where the alternative — dying — loses the session.
    unsafe {
        libc::write(fd, byte.as_ptr().cast(), 1);
    }
}

/// Send terminal signals on to the target rather than letting them kill this
/// process.
///
/// The client owns the controlling terminal — the exec driver asks for
/// `setsid` + `ctty`, and under a session runner it is the client that gets
/// them — so Ctrl+C is delivered *here*. The target is in the agent's session
/// and can never receive it from the kernel: a process group does not span
/// sessions.
///
/// Dying was therefore the wrong answer twice over. The target never saw the
/// interrupt, and the client's death is exactly what the agent reads as "the
/// client is gone", so it escalated to `SIGKILL` — a Ctrl+C at an interactive
/// prompt under `--shell` killed the whole session instead of interrupting the
/// command running in it.
///
/// `SIGTSTP` is deliberately not forwarded: suspending the target while this
/// process stays running is job control the agent has no way to complete, and
/// half of it is worse than none.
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

fn client_run(argv_after_sep: Vec<OsString>) -> anyhow::Result<ExecReply> {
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
/// The whole client protocol in one function, so the `__runner-exec` binary and
/// the protocol tests drive exactly the same code — a test that reimplemented
/// the handshake would prove the test right, not the client.
pub fn exec_via_agent(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
) -> anyhow::Result<ExecOutcome> {
    Ok(exec_via_agent_reply(socket, req, fds)?.outcome)
}

/// [`exec_via_agent`], with the agent's whole [`ExecReply`].
pub fn exec_via_agent_reply(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
) -> anyhow::Result<ExecReply> {
    exec_via_agent_inner(socket, req, fds, false)
}

/// [`exec_via_agent`], additionally relaying this process's terminal signals to
/// the target. Only the `__runner-exec` subcommand asks for that: it installs
/// process-wide handlers, which is right for a process that exists to stand in
/// for one target and wrong for a test harness sharing its process.
fn exec_via_agent_inner(
    socket: &Path,
    req: &ExecRequest,
    fds: [BorrowedFd<'_>; 3],
    relay_signals: bool,
) -> anyhow::Result<ExecReply> {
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
    Ok(ExecReply::decode(&body)?)
}

/// The request half of [`exec_via_agent`]: connect, hand over the descriptors,
/// send the request, and return the live connection without waiting.
///
/// Split out because *dropping* the returned socket is precisely what a killed
/// client looks like from the agent's side, and that is the case worth testing
/// deliberately rather than approximating.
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
/// finished with: what its teardown kills on the way out.
///
/// Every target runs in a session of its own (`setsid` in [`run_one`]), so a
/// `killpg` on the agent's own group reaches none of them. Without this, an
/// agent that exits while a target is still running — heph gone, hard-killed
/// or simply finished while a timed-out target sat inside the agent's cancel
/// grace — leaves the target and every worker it forked reparented and running,
/// holding heph's pipes and writing into a sandbox that is being deleted.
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
    /// No `SIGINT` and grace first: this runs on the agent's way out, and
    /// nothing is left to escalate once the agent is gone. A group stays
    /// listed until [`run_one`] is done with it, which is after its leader is
    /// reaped — the same "right after the reap" window `proc_exec`'s own
    /// group kill accepts. The lock is held throughout, so no entry is
    /// removed mid-walk.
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
            // Re-raise so heph's `ExitStatus` reports `WIFSIGNALED` rather than
            // an exit code that merely encodes one. Cores are suppressed first:
            // re-raising SIGSEGV would otherwise write a multi-MB core per
            // crashing target, and on macOS spawn ReportCrash.
            //
            let lim = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            // SAFETY: setrlimit on this process, at the very end of its life,
            // single-threaded.
            unsafe { libc::setrlimit(libc::RLIMIT_CORE, &lim) };
            // SAFETY: as above — restore the default disposition so the raise
            // actually terminates us the way the target was terminated.
            unsafe {
                libc::signal(sig, libc::SIG_DFL);
            }
            // SAFETY: as above.
            unsafe {
                libc::raise(sig);
            }
            // A signal we could not re-raise (blocked, or SIGKILL, which never
            // reaches us) still has to be distinguishable from success.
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
/// Runs until the socket is removed or the process is killed. Dispatched before
/// clap like the client, but it *does* take flags, so it parses its own tiny
/// argument list.
pub fn agent_main(socket: PathBuf) -> ! {
    // Only here, never in `serve` — `serve_for_test` shares that loop in-process,
    // and a test harness's stdin is closed, so watching it there would read EOF
    // immediately and kill the test runner's own process group.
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

/// Undo what the shell that launched us left in place.
///
/// The agent's parent is whatever `devenv shell` (or any other environment
/// wrapper) runs commands under, and two pieces of signal state survive
/// `execve`:
///
/// - `SIGCHLD` set to `SIG_IGN` makes the kernel auto-reap, so `waitpid`
///   returns `ECHILD` and **every** target's exit status is unobtainable.
/// - A blocked or ignored `SIGINT` breaks the agent's own cancellation
///   escalation.
///
/// "Assume nothing about the environment" applies most sharply here, because
/// this is the one place heph puts a process inside somebody else's shell.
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
    // Where the group reports live: next to the socket ([`report_path`]).
    let report_dir: Arc<Path> = Arc::from(socket.parent().unwrap_or(Path::new("/")));
    // A hard-killed session leaves its socket file behind; binding over it is
    // safe only because the path carries the session's fingerprint and pid.
    // Absent is the normal case, so the error is genuinely nothing to report.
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
        // Receive-and-mark runs here, on the accept thread, *before* any spawn
        // is started — so no fork can observe a descriptor between `recvmsg`
        // and its `FD_CLOEXEC`. macOS has neither `MSG_CMSG_CLOEXEC` nor
        // `accept4(SOCK_CLOEXEC)`, so serialising is what makes the two
        // platforms behave the same rather than the Darwin one racing.
        let fds = match recv_fds(&conn) {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "exec-runner agent: descriptor handshake failed");
                continue;
            }
        };
        rt.spawn(handle_conn(
            conn,
            fds,
            Arc::clone(&in_flight),
            Arc::clone(&report_dir),
        ));
    }
    Ok(())
}

/// Exit when heph goes away.
///
/// stdin is a pipe whose write end heph holds for the session's lifetime, so
/// EOF here means the parent is gone. This is the only teardown that cannot be
/// skipped: the OS closes descriptors at process exit whether or not the parent
/// ran any destructor, so it covers a panic, a `process::exit`, and a
/// `SIGKILL` — none of which a teardown hook would ever see.
///
/// Without it a session agent outlives every heph that started one. Each
/// survivor holds a socket, its own process group, and whatever descriptors it
/// was handed, and they accumulate one per build.
///
/// The way out is [`teardown`].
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
/// `write(2)`, so the fd travels through an atomic.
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
/// `SIGTERM` to the agent's group is heph's tidy shutdown of a session (and
/// what [`teardown`] sends that group itself). Its default action ends the
/// agent without a word to the targets in flight, which are in sessions of
/// their own and so never get the signal: the same leak as an agent exiting on
/// a closed stdin without killing them.
///
/// The handler only writes a byte to a pipe; a thread reads it and does the
/// work, which takes a lock and so cannot happen in the handler. If the pipe
/// cannot be made, the default action stays, which is what it was before.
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

/// The agent's one way out, whichever way it is told to go.
///
/// Every target still in flight is killed first: each runs in a session of its
/// own, so nothing aimed at the agent's group reaches it. Then the agent's own
/// group — the launch wrapper with it — so nothing it started is reparented
/// and left running.
fn teardown(socket: &Path, in_flight: &InFlight) {
    // Once only: the `killpg` below delivers a SIGTERM to this process too,
    // which with [`on_sigterm`] installed comes back here on another thread,
    // and two threads must not race to `exit`.
    static TORN_DOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if TORN_DOWN.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    _ = std::fs::remove_file(socket);
    in_flight.kill_all();
    // SAFETY: reads this process's own process-group id.
    let pgrp = unsafe { libc::getpgrp() };
    // SAFETY: our own process group, which `setsid` in the parent made us
    // the leader of.
    unsafe { libc::killpg(pgrp, libc::SIGTERM) };
    std::process::exit(0);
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

async fn handle_conn(
    conn: UnixStream,
    fds: [OwnedFd; 3],
    in_flight: Arc<InFlight>,
    report_dir: Arc<Path>,
) {
    let mut conn = conn;
    let reply = match run_one(&mut conn, fds, &in_flight, &report_dir).await {
        Ok(r) => r,
        Err(e) => ExecReply {
            outcome: ExecOutcome::Failed(format!("{e:#}")),
            group_confirmed_empty: false,
        },
    };
    if let Err(e) = write_frame(&mut conn, &reply.encode()) {
        tracing::warn!(error = %e, "exec-runner agent: could not report the outcome");
    }
}

/// `env_clear` + the runner's environment + the target's.
///
/// The runner's half is this process's own `environ` — whatever the launch
/// command (`devenv shell --`, `docker run …`) put the agent inside. The launch
/// itself starts from `env_clear` plus the session config's hashed `launch_env`
/// ([`crate::session`]), so heph's own environment is no part of it. The
/// target's half is `request`, which is the client's `environ` and therefore
/// exactly the environment heph built for the target.
///
/// Three keys are the agent's own business rather than either side's:
/// [`SOCK_ENV`], which is how the client found this agent; `PATH`, which is a
/// list both sides legitimately contribute to — the target's entries (its
/// tools, then anything it declared) lead, the environment's follow; and
/// [`PATH_SUFFIX_ENV`], what heph supplies, which goes behind both.
/// [`REPORT_ENV`] reaches no target either; the client already took it out
/// (the path travels in [`ExecRequest::report`]).
fn agent_environment(request: Vec<(OsString, OsString)>) -> Vec<(OsString, OsString)> {
    let control = |k: &OsString| k == SOCK_ENV || k == PATH_SUFFIX_ENV || k == REPORT_ENV;
    let find = |key: &str| {
        request
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    };
    let target_path = find("PATH");
    let suffix = find(PATH_SUFFIX_ENV);

    let mut env: Vec<(OsString, OsString)> = std::env::vars_os()
        .filter(|(k, _)| !control(k) && k != "PATH")
        .collect();
    let runner_path = std::env::var_os("PATH");

    for (k, v) in request {
        if k == "PATH" || control(&k) {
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
    env
}

async fn run_one(
    conn: &mut UnixStream,
    fds: [OwnedFd; 3],
    in_flight: &Arc<InFlight>,
    report_dir: &Path,
) -> anyhow::Result<ExecReply> {
    let body = read_frame(conn).map_err(|e| anyhow::anyhow!("read exec request: {e}"))?;
    let req = ExecRequest::decode(&body[..]).map_err(|e| anyhow::anyhow!("decode request: {e}"))?;
    let report = report_path(req.report.as_deref(), report_dir);

    let [stdin, stdout, stderr] = fds;
    // Built rather than hand-rolled: `Spec`'s `pre_exec` already does the
    // `setsid` + `TIOCSCTTY` this needs, on both backends, async-signal-safely,
    // and `Handle` already owns the SIGCHLD bookkeeping. The agent links
    // `hproc`, so reimplementing fork/dup2 here would be a second copy of
    // something that is already correct.
    let spec = proc_exec::Spec {
        program: req.program.clone(),
        args: req.args,
        // `env_clear`, then the runner's environment, then the target's.
        //
        // The runner's environment is this agent's own `environ`: the launch put
        // the agent inside it, so there is nothing to declare and nothing to
        // keep in sync — the environment *is* the process it lives in. It is in
        // the consumer's cache key already, because a consumer names the runner
        // target and that target's hashout is one of its hashed inputs.
        //
        // The target's own values go on top, so a target that declares a
        // variable, a dep or a tool gets what it declared even when the
        // environment it runs in has an opinion of its own.
        env: agent_environment(req.env),
        cwd: req.cwd,
        stdin: proc_exec::StdioSpec::Fd(stdin),
        stdout: proc_exec::StdioSpec::Fd(stdout),
        stderr: proc_exec::StdioSpec::Fd(stderr),
        // Its own session, so cancelling one target cannot reach another's
        // process group — and so this agent's `killpg` reaches the whole tree.
        setsid: true,
        ctty: req.ctty,
    };

    let handle =
        proc_exec::spawn(spec).map_err(|e| anyhow::anyhow!("spawn {:?}: {e}", req.program))?;
    let pgid = handle.pid();
    // Listed until this function returns — after the last `killpg` below — so
    // the agent's teardown reaches the group for as long as anything here
    // might still have to.
    let _tracked = in_flight.track(pgid);

    let cancel = Arc::new(hcore::hasync::StdCancellationToken::new());
    let waiter = handle.spawn_wait(cancel.clone());

    // Two things arrive on this socket after the handshake, and they mean
    // opposite things.
    //
    // **A byte is a signal to forward.** The target lives in this agent's
    // session, so the kernel can never deliver it a terminal signal: the
    // controlling terminal belongs to the *client's* session, and a process
    // group cannot span sessions. Ctrl+C therefore reaches the client and
    // nothing else. The client relays the signal number here, and this is the
    // only place that can put it on the target's process group — without it,
    // Ctrl+C in `--shell` killed the client, which tore down the whole session
    // instead of interrupting the command running inside it.
    //
    // **EOF is the client being gone**, guaranteed by the kernel even when the
    // client is `SIGKILL`ed, and it is this agent's job to escalate from there.
    //
    // A relayed signal is a cancel too, and is remembered as one: whatever it
    // leaves of the target's group once the target exits is killed, as
    // `proc_exec` does for a cancelled local target. The cost is at a
    // `--shell` prompt: a background job that ignores SIGINT dies when the
    // shell is Ctrl+C'd out.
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
                    // Client gone — fall through to the cancel path below.
                    Ok(0) | Err(_) => return,
                    // `killpg`, not `kill`: the target is a process-group
                    // leader, and a shell's own children are what a Ctrl+C is
                    // usually aimed at. Recorded before it is sent, so a
                    // target the signal ends is never seen exiting without it.
                    Ok(_) => {
                        relayed.store(true, std::sync::atomic::Ordering::Release);
                        killpg(pgid, i32::from(byte[0]));
                    }
                }
            }
        }
    });

    // `&mut waiter` in the select so the arm that loses can still await it —
    // the cancel path has to reap the target it just signalled, or the client
    // is told the target is gone while it is still running.
    let mut waiter = waiter;
    tokio::select! {
        status = &mut waiter => {
            // The target is reaped, which is what makes its id safe to signal
            // (see `hproc::process_supervisor::kill_group`): kill what a
            // relayed signal left of its group — a descendant that ignored the
            // SIGINT, as a shell's `&` job does.
            if relayed.load(std::sync::atomic::Ordering::Acquire) {
                killpg(pgid, libc::SIGKILL);
            }
            let outcome = match status {
                Ok(Ok(st)) => outcome_of(st),
                Ok(Err(e)) => ExecOutcome::Failed(format!("wait for target: {e}")),
                Err(e) => ExecOutcome::Failed(format!("target wait task: {e}")),
            };
            // A failed exit may be retried, and only once nothing it started
            // is still running (engine-retry I6 case b). The group is this
            // agent's, out of the driver's reach, so the agent kills what is
            // left of it, reaps what it adopted and reports the group gone.
            // On every failed exit: the agent does not know which the driver
            // will mark. Reported before the reply, which may find the client
            // gone.
            let group_confirmed_empty = match outcome {
                ExecOutcome::Exited(0) | ExecOutcome::Failed(_) => false,
                ExecOutcome::Exited(_) | ExecOutcome::Signaled(_) => {
                    confirm_group_empty(pgid, report).await
                }
            };
            Ok(ExecReply {
                outcome,
                group_confirmed_empty,
            })
        }
        _ = eof => {
            // `proc_exec`'s own cancel, so a cancelled agent target dies the
            // way a cancelled local one does: SIGINT the group, SIGKILL it if
            // the target outlives the grace, and once the target is reaped
            // kill what is left of the group either way — and confirm it gone,
            // as on a failed exit. A run that timed out is a failure the
            // engine retries, and its client was killed before this agent
            // could answer it: the report file is the only word the driver
            // gets (engine-retry I6).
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
            let outcome = match status {
                Ok(Ok(st)) => outcome_of(st),
                _ => ExecOutcome::Signaled(libc::SIGKILL),
            };
            let group_confirmed_empty = confirm_group_empty(pgid, report).await;
            Ok(ExecReply {
                outcome,
                group_confirmed_empty,
            })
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
            report: None,
        }
    }

    #[test]
    fn request_round_trips() {
        let r = req();
        let decoded = ExecRequest::decode(&r.encode()[..]).expect("decode");
        assert_eq!(decoded, r);
        let r = ExecRequest {
            report: Some(PathBuf::from("/run/heph-501/report-x1")),
            ..req()
        };
        assert_eq!(ExecRequest::decode(&r.encode()[..]).expect("decode"), r);
    }

    /// The report path is a trailing field, so a request with one is a request
    /// without one plus bytes after it. An agent that predates the field reads
    /// exactly the fields before it and stops (its decoder never checked for
    /// trailing bytes): it sees the same request, and the path reaches no
    /// target. A request from a client that predates it reads as no report.
    #[test]
    fn the_report_field_is_invisible_to_an_older_agent() {
        let without = req();
        let with = ExecRequest {
            report: Some(PathBuf::from("/run/heph-501/report-x1")),
            ..req()
        };
        let old = without.encode();
        let new = with.encode();
        assert!(new.len() > old.len());
        assert!(
            new.starts_with(&old),
            "the older agent's fields come first, unchanged"
        );
        assert_eq!(ExecRequest::decode(&old[..]).expect("decode").report, None);

        let err = ExecRequest::decode(&new[..new.len() - 1]).expect_err("a cut report field");
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
    }

    /// argv and env are `OsString` all the way through the wire format for one
    /// reason: a non-UTF-8 argument or value is legal on every supported
    /// target, and a text encoding would corrupt it invisibly.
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
            report: None,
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

    /// An older agent's reply is the outcome alone: it reads as not
    /// confirmed. And a newer agent's reply still decodes for an older client,
    /// which reads the outcome from the front of the body.
    #[test]
    fn an_old_agents_reply_is_not_confirmed() {
        for outcome in [
            ExecOutcome::Exited(3),
            ExecOutcome::Signaled(9),
            ExecOutcome::Failed("nope".to_string()),
        ] {
            let old = ExecReply::decode(&outcome.encode()).expect("decode");
            assert_eq!(old.outcome, outcome);
            assert!(!old.group_confirmed_empty, "{outcome:?}");

            let new = ExecReply {
                outcome: outcome.clone(),
                group_confirmed_empty: true,
            };
            let body = new.encode();
            assert_eq!(ExecReply::decode(&body).expect("decode"), new);
            assert_eq!(ExecOutcome::decode(&body[..]).expect("old client"), outcome);
        }
    }

    /// The report file: armed only for an agent client, named under
    /// `REPORT_ENV`, "not confirmed" until the agent writes the verdict, and
    /// removed when the spawn's report is dropped — after which a late
    /// verdict does not bring it back.
    #[test]
    fn the_report_reads_what_the_agent_wrote() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut plain = vec![(OsString::from(REPORT_ENV), OsString::from("mine"))];
        assert!(AgentReport::arm(&mut plain).is_none());
        assert_eq!(plain.len(), 1, "a non-agent spawn's env is untouched");

        let mut env = vec![(
            OsString::from(SOCK_ENV),
            dir.path().join("a.sock").into_os_string(),
        )];
        let report = AgentReport::arm(&mut env).expect("agent").expect("armed");
        let armed = env
            .iter()
            .find(|(k, _)| k == REPORT_ENV)
            .map(|(_, v)| PathBuf::from(v))
            .expect("named in the client's environment");
        let named = report_path(Some(&armed), dir.path()).expect("the agent accepts it");
        assert_eq!(named, report.path());
        assert!(!report.group_confirmed_empty(), "nothing written yet");

        write_report(Some(&named), false);
        assert!(!report.group_confirmed_empty());
        write_report(Some(&named), true);
        assert!(report.group_confirmed_empty());
        assert!(report.wait_group_confirmed_empty(std::time::Duration::ZERO));

        drop(report);
        assert!(!named.exists(), "removed with the report");
        write_report(Some(&named), true);
        assert!(!named.exists(), "a late verdict does not recreate it");
    }

    /// An agent client whose report file cannot be created is still known to
    /// be one: `Some(Err)`, its environment untouched.
    #[test]
    fn an_unarmable_report_is_an_error_not_a_plain_spawn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut env = vec![(
            OsString::from(SOCK_ENV),
            dir.path().join("missing").join("a.sock").into_os_string(),
        )];
        assert!(matches!(AgentReport::arm(&mut env), Some(Err(_))));
        assert_eq!(env.len(), 1);
    }

    /// The agent writes only a `report-` file directly in its own socket
    /// directory, whatever a request names.
    #[test]
    fn the_agent_writes_only_its_own_report_files() {
        let dir = Path::new("/run/heph-501");
        let named = |p: &'static str| Some(Path::new(p));
        assert_eq!(
            report_path(named("/run/heph-501/report-x1"), dir),
            Some(PathBuf::from("/run/heph-501/report-x1"))
        );
        for p in [
            "/run/heph-501/a.sock",
            "/run/heph-501/sub/report-x1",
            "/run/heph-5011/report-x1",
            "/run/heph-501/../heph-501/report-x1",
            "report-x1",
            "",
        ] {
            assert_eq!(report_path(named(p), dir), None, "{p:?}");
        }
        assert_eq!(report_path(None, dir), None);
    }

    /// The report variable is the client's alone: should one reach the agent,
    /// it never passes it on to a target.
    #[test]
    fn the_agent_strips_the_report_variable() {
        let env = agent_environment(vec![(
            OsString::from(REPORT_ENV),
            OsString::from("/tmp/heph-0/report-x"),
        )]);
        assert!(!env.iter().any(|(k, _)| k == REPORT_ENV));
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

    /// The client strips the socket path, so the target's environment is
    /// exactly what its cache key describes. It strips the report path too,
    /// and sends it in the request's own field: in the environment, an agent
    /// that predates the report would hand it on to the target.
    #[test]
    fn the_client_strips_the_socket_and_report_variables() {
        // SAFETY: single-threaded test.
        unsafe { std::env::set_var(SOCK_ENV, "/tmp/whatever.sock") };
        // SAFETY: as above.
        unsafe { std::env::set_var(REPORT_ENV, "/tmp/whatever-report") };
        let r = client_request(vec![OsString::from("/bin/true")]).expect("request");
        assert!(!r.env.iter().any(|(k, _)| k == SOCK_ENV));
        assert!(!r.env.iter().any(|(k, _)| k == REPORT_ENV));
        assert_eq!(r.report, Some(PathBuf::from("/tmp/whatever-report")));
        // SAFETY: as above.
        unsafe { std::env::remove_var(SOCK_ENV) };
        // SAFETY: as above.
        unsafe { std::env::remove_var(REPORT_ENV) };
    }

    fn path_of(env: &[(OsString, OsString)]) -> Option<OsString> {
        env.iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
    }

    /// The order a devenv or nix runner must produce: the target's own entries,
    /// then the environment's, then heph's builtins. The builtins used to arrive
    /// on the target's `PATH`, ahead of the agent's — so heph's `sed` shadowed
    /// the one the environment pinned on purpose, inside a cache key claiming
    /// that environment.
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
