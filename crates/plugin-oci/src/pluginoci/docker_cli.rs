//! One `docker` client call from async code: off the runtime's workers, and
//! stopped by a cancellation.
//!
//! A `docker` call can hang for as long as its daemon does — a stuck Docker
//! Desktop VM, a `DOCKER_HOST=ssh://` to a host that went away — and a blocking
//! `Command::output()` in an async fn then holds a worker thread for that long
//! and ignores Ctrl-C. Here the child is waited for on a thread of its own, and
//! the caller's future only waits for that thread's answer or the cancellation,
//! whichever comes first.
//!
//! # Why a thread and not `tokio::process`
//!
//! This code runs inside the oci plugin cdylib, whose futures the host polls
//! from its own workers with no plugin reactor current: `tokio::process`,
//! `tokio::time` and `spawn_blocking` panic there. A std thread, a `oneshot`
//! (wakers only) and the token's own future work under any executor, the
//! in-process test harness's included.
//!
//! # Cancellation
//!
//! A cancel arrives one of two ways, and both kill the child: the token
//! (in-process, and a host that forwards its own), or the future being dropped
//! (a cdylib's token is its own and is never cancelled; the host stops it by
//! dropping the future). The kill is `SIGKILL` through [`Child::kill`], which
//! never signals a pid the waiter has already reaped — `Child` remembers it —
//! so a reused pid is never hit. The waiter thread reaps the killed child, so
//! nothing is left behind as a zombie either.
//!
//! There is deliberately no timeout: a `docker run` may pull its image, which
//! legitimately takes minutes. A deadline belongs to a caller whose call is
//! meant to be quick, and goes in the waiter loop, where the time is measured
//! on a thread that can sleep.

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
    if ctoken.is_cancelled() {
        return Err(anyhow::Error::new(hplugin::error::CancelledError));
    }
    let mut child = Command::new(docker)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start `{docker}`"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let child = Arc::new(Mutex::new(child));
    let waited = Arc::clone(&child);
    let child = KillOnDrop(Some(child));

    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("oci-docker-call".into())
        .spawn(move || {
            // The receiver is gone when the call was cancelled: nobody wants
            // the answer, but the child was still reaped above.
            drop(tx.send(wait(&waited, stdout, stderr)));
        })
        .context("start the thread that waits for `docker`")?;

    match futures::future::select(rx, ctoken.cancelled()).await {
        Either::Left((answer, _)) => {
            child.disarm();
            answer
                .context("the thread waiting for `docker` exited without an answer")?
                .with_context(|| format!("wait for `{docker}`"))
        }
        // `child` drops here and kills the client.
        Either::Right(((), _)) => Err(anyhow::Error::new(hplugin::error::CancelledError)),
    }
}

/// Drain the child's output and reap it.
///
/// stdout is read here and stderr on a thread of its own, so a client that
/// fills one pipe while the other is unread cannot deadlock. The exit is
/// polled with `try_wait` rather than waited for, so the lock is only ever
/// held for a non-blocking call: the killer takes it from async code.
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

/// Kills the child unless [`disarm`](Self::disarm)ed: the one place a cancel,
/// a dropped future and an early return all end up.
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
        // block. Already exited is fine: `kill` then does nothing.
        if let Ok(mut c) = child.lock() {
            drop(c.kill());
        }
    }
}
