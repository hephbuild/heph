//! One `docker` client call from async code: off the runtime's workers, and
//! stopped by a cancellation.
//!
//! A `docker` call can hang for as long as its daemon does, for example with a
//! stuck Docker Desktop VM, or a `DOCKER_HOST=ssh://` to a host that is gone. A
//! blocking `Command::output()` in an async fn then holds a worker thread for
//! that long and ignores Ctrl-C. Here a thread of its own waits for the child.
//! The caller's future only waits for that thread's answer or the cancellation,
//! whichever comes first.
//!
//! # Why a thread and not `tokio::process`
//!
//! `tokio::process`, `tokio::time` and `spawn_blocking` panic on a thread where
//! no tokio runtime is current. A std thread, a `oneshot` (it uses only wakers)
//! and the token's own future work under any executor.
//!
//! # Cancellation
//!
//! The child is killed when the token is cancelled, and when the future is
//! dropped. The kill is `SIGKILL` through [`Child::kill`]. `Child` remembers
//! that the waiter has reaped it, and then sends no signal, so a reused pid is
//! never hit. The waiter thread reaps the killed child, so no zombie is left.
//!
//! # Deadline
//!
//! [`docker_output`] has none: a `docker run` may pull its image, which can
//! take minutes. A caller whose call must be quick (a `docker info`) passes one
//! to [`docker_output_within`]. A thread of its own measures it, so it needs no
//! runtime timer. The waiter thread cannot measure it: a client that hangs
//! keeps its stdout open, and the waiter blocks on that read. When the deadline
//! passes, the client is killed as on a cancel, and the call fails with
//! [`DeadlineExceeded`].

use anyhow::Context as _;
use futures::future::Either;
use hcore::hasync::Cancellable;
use std::ffi::OsStr;
use std::io::Read as _;
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The longest the waiter sleeps between checks for the child's exit, once its
/// stdout has closed. It starts at a millisecond: a client that closed stdout
/// is almost always exiting.
const MAX_POLL: Duration = Duration::from_millis(50);

/// How many bytes of a client's stderr are kept.
const MAX_STDERR: usize = 64 * 1024;

/// Run `docker <args>` to completion and collect its output, as
/// [`Command::output`] does (stdin null, stdout and the end of stderr captured),
/// without blocking the calling thread.
///
/// `Err` carrying [`hplugin::error::CancelledError`] when `ctoken` was
/// cancelled first; the child is killed. Dropping the future kills it too.
/// A non-zero exit is an `Ok`: the caller reads `status` and `stderr`.
pub(crate) async fn docker_output<I, S>(
    docker: &str,
    args: I,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    docker_output_limited(docker, args, ctoken, Limits::default()).await
}

/// What a `docker` call may use. A call that reaches a limit fails, and its client
/// is killed.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Limits {
    /// How long the call may take ([`DeadlineExceeded`]).
    pub(crate) deadline: Option<Duration>,
    /// How many bytes the client may write to its stdout, which are held in
    /// memory ([`StdoutTooLong`]).
    pub(crate) stdout: Option<u64>,
}

/// A `docker` client that wrote more to its stdout than [`Limits::stdout`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StdoutTooLong(pub(crate) u64);

impl std::fmt::Display for StdoutTooLong {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "wrote more than {} bytes", self.0)
    }
}

impl std::error::Error for StdoutTooLong {}

/// A `docker` call that had not answered when its deadline passed; the client
/// was killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeadlineExceeded(pub(crate) Duration);

impl std::fmt::Display for DeadlineExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "did not answer within {}", human(self.0))
    }
}

impl std::error::Error for DeadlineExceeded {}

/// `10s`, or `200ms` for a deadline that is not whole seconds.
pub(crate) fn human(d: Duration) -> String {
    if d.subsec_nanos() == 0 {
        format!("{}s", d.as_secs())
    } else {
        format!("{}ms", d.as_millis())
    }
}

/// [`docker_output`], and with a `deadline` the call also fails with
/// [`DeadlineExceeded`] once that long has passed without an answer, killing
/// the client (see the module docs).
pub(crate) async fn docker_output_within<I, S>(
    docker: &str,
    args: I,
    ctoken: &(dyn Cancellable + Send + Sync),
    deadline: Option<Duration>,
) -> anyhow::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let limits = Limits {
        deadline,
        ..Limits::default()
    };
    docker_output_limited(docker, args, ctoken, limits).await
}

/// [`docker_output`] under `limits`.
pub(crate) async fn docker_output_limited<I, S>(
    docker: &str,
    args: I,
    ctoken: &(dyn Cancellable + Send + Sync),
    limits: Limits,
) -> anyhow::Result<Output>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    if ctoken.is_cancelled() {
        return Err(anyhow::Error::new(hplugin::error::CancelledError));
    }
    let mut cmd = Command::new(docker);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hproc::descriptors::pass_only_stdio(&mut cmd);
    let mut child = cmd.spawn().with_context(|| format!("start `{docker}`"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(child));
    let waited = Arc::clone(&child);
    let child = KillOnDrop(Some(child));

    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("oci-docker-call".into())
        .spawn(move || {
            // After a cancel the receiver is gone and nobody wants the answer,
            // but `wait` has still reaped the child.
            drop(tx.send(wait(&waited, stdout, stderr, limits.stdout)));
        })
        .context("start the thread that waits for `docker`")?;
    // Held to the end of the call: its drop wakes and ends the deadline thread.
    let (_stop_clock, deadline_passed) = deadline_arm(limits.deadline)?;
    let deadline_passed = std::pin::pin!(deadline_passed);
    let stopped = futures::future::select(ctoken.cancelled(), deadline_passed);

    match futures::future::select(rx, stopped).await {
        Either::Left((answer, _)) => {
            child.disarm();
            answer
                .context("the thread waiting for `docker` exited without an answer")?
                .with_context(|| format!("wait for `{docker}`"))
        }
        // `child` drops here and kills the client.
        Either::Right((Either::Left(((), _)), _)) => {
            Err(anyhow::Error::new(hplugin::error::CancelledError))
        }
        Either::Right((Either::Right((after, _)), _)) => {
            Err(anyhow::Error::new(DeadlineExceeded(after)).context(format!("`{docker}`")))
        }
    }
}

/// Returns a future that resolves to `deadline` once it has passed, and a
/// sender. A thread of its own measures the time, so no runtime timer is needed.
/// Dropping the sender ends that thread at once. Without a deadline there is no
/// thread, and the future never resolves.
fn deadline_arm(
    deadline: Option<Duration>,
) -> anyhow::Result<(
    Option<std::sync::mpsc::Sender<()>>,
    impl std::future::Future<Output = Duration>,
)> {
    let Some(deadline) = deadline else {
        return Ok((None, Either::Left(futures::future::pending())));
    };
    let (stop, stopped) = std::sync::mpsc::channel::<()>();
    let (fire, fired) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("oci-docker-deadline".into())
        .spawn(move || {
            // `Disconnected` means that the call ended first: nothing to fire.
            if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(deadline)
            {
                // An error means that the call is over and nobody listens.
                let _ignored = fire.send(());
            }
        })
        .context("start the thread that times `docker`")?;
    let passed = async move {
        match fired.await {
            Ok(()) => deadline,
            // The thread ended without firing, because the call is over or the
            // thread died. In both cases the deadline never passes.
            Err(_closed) => futures::future::pending().await,
        }
    };
    Ok((Some(stop), Either::Right(passed)))
}

/// Drain the child's output and reap it.
///
/// stdout is read here and stderr on a thread of its own, so a client that
/// fills one pipe while the other is unread cannot deadlock. The exit is
/// polled with `try_wait`, so the lock is only held for a non-blocking call:
/// [`KillOnDrop`] takes the same lock from async code.
///
/// A child that writes more than `max_stdout` bytes is killed, and this fails
/// with [`StdoutTooLong`]. Of its stderr, only the last [`MAX_STDERR`] bytes are
/// kept: a long one is progress with the error at its end.
fn wait(
    child: &Mutex<Child>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
    max_stdout: Option<u64>,
) -> anyhow::Result<Output> {
    let locked = || {
        child
            .lock()
            .map_err(|_poisoned| std::io::Error::other("docker child lock poisoned"))
    };
    let err_reader = stderr.map(|mut s| {
        std::thread::spawn(move || {
            let mut end = Vec::new();
            // Read to the end, because a client whose stderr is full waits.
            while (&mut s).take(MAX_STDERR as u64).read_to_end(&mut end)? > 0 {
                let excess = end.len().saturating_sub(MAX_STDERR);
                drop(end.drain(..excess));
            }
            std::io::Result::Ok(end)
        })
    });
    let mut out = Vec::new();
    let mut too_long = None;
    if let Some(mut s) = stdout {
        match max_stdout {
            None => drop(s.read_to_end(&mut out)?),
            Some(max) => {
                s.take(max.saturating_add(1)).read_to_end(&mut out)?;
                if out.len() as u64 > max {
                    too_long = Some(StdoutTooLong(max));
                    locked()?.kill()?;
                }
            }
        }
    }
    let mut pause = Duration::from_millis(1);
    let status = loop {
        let exited = locked()?.try_wait()?;
        if let Some(status) = exited {
            break status;
        }
        std::thread::sleep(pause);
        pause = (pause * 2).min(MAX_POLL);
    };
    let err = match err_reader {
        Some(reader) => reader
            .join()
            .map_err(|_panic| std::io::Error::other("the stderr reader panicked"))??,
        None => Vec::new(),
    };
    if let Some(e) = too_long {
        return Err(e.into());
    }
    Ok(Output {
        status,
        stdout: out,
        stderr: err,
    })
}

/// Kills the child when dropped, unless [`disarm`](Self::disarm) was called. A
/// cancel, a dropped future and an early return all kill the child here.
struct KillOnDrop(Option<Arc<Mutex<Child>>>);

impl KillOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let Some(child) = self.0.take() else {
            return;
        };
        // The waiter holds the lock only across a `try_wait`, so this does not
        // block. If the child has already exited, `kill` does nothing.
        if let Ok(mut c) = child.lock() {
            drop(c.kill());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A pull writes its progress to stderr, and an error comes after it. Without the
    /// limit, heph would hold all of it in memory.
    #[tokio::test]
    async fn only_the_end_of_a_long_stderr_is_kept() {
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let long = "i=0; while [ $i -lt 20000 ]; do echo 'Pulling fs layer' >&2; i=$((i+1)); \
                    done; echo no space >&2; exit 3";
        let call = docker_output("/bin/sh", ["-c", long], &ctoken);
        let out = call.await.expect("an answer");
        assert_eq!(out.status.code(), Some(3));
        assert!(out.stderr.ends_with(b"\nno space\n"));
        assert_eq!(out.stderr.len(), 64 * 1024);

        let short = ["-c", "echo no space >&2"];
        let out = docker_output("/bin/sh", short, &ctoken).await;
        assert_eq!(out.expect("an answer").stderr, b"no space\n");
    }

    /// A file in an image can be of any size. Without the limit, heph would hold
    /// all of it in memory. This client never ends by itself.
    #[tokio::test]
    async fn a_client_that_writes_too_much_is_stopped() {
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let limits = Limits {
            stdout: Some(1_000),
            ..Limits::default()
        };
        let endless = ["-c", "while :; do echo more; done"];
        let call = docker_output_limited("/bin/sh", endless, &ctoken, limits);
        let call = tokio::time::timeout(Duration::from_secs(20), call).await;
        let e = call.expect("still running").expect_err("too much");
        assert!(format!("{e:#}").contains("more than 1000 bytes"), "{e:#}");
    }
}
