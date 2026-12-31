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

/// Run `docker <args>` to completion and collect its output, as
/// [`Command::output`] does (stdin null, stdout and stderr captured), without
/// blocking the calling thread.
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
    docker_output_within(docker, args, ctoken, None).await
}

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
            drop(tx.send(wait(&waited, stdout, stderr)));
        })
        .context("start the thread that waits for `docker`")?;
    // Held to the end of the call: its drop wakes and ends the deadline thread.
    let (_stop_clock, deadline_passed) = deadline_arm(deadline)?;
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
fn wait(
    child: &Mutex<Child>,
    stdout: Option<std::process::ChildStdout>,
    stderr: Option<std::process::ChildStderr>,
) -> std::io::Result<Output> {
    let err_reader = stderr.map(|mut s| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            s.read_to_end(&mut buf).map(|_n| buf)
        })
    });
    let mut out = Vec::new();
    if let Some(mut s) = stdout {
        s.read_to_end(&mut out)?;
    }
    let mut pause = Duration::from_millis(1);
    let status = loop {
        let exited = child
            .lock()
            .map_err(|_poisoned| std::io::Error::other("docker child lock poisoned"))?
            .try_wait()?;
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
