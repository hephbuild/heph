//! A target's `timeout`, enforced by the engine around the driver's `run`.
//!
//! The driver only moves the declaration onto the def
//! ([`TargetDef::timeout`](hplugin::driver::targetdef::TargetDef::timeout)).
//! Everything else is here, so a driver, a loaded plugin's included, cannot
//! escape its timeout by ignoring it, or by ignoring cancellation:
//!
//! 1. The run gets a cancellation token of its own. Its [`RunStop`] (the
//!    request's token, and the abandonment of the execute it runs in) is
//!    forwarded into that token. A run without a timeout is handed the
//!    [`RunStop`] directly.
//! 2. When the timeout elapses, that token is cancelled, as timed out
//!    ([`Cancellable::timed_out`](hcore::hasync::Cancellable::timed_out)). The
//!    driver's own cancellation path runs (exec kills the process group). The
//!    flag tells the managed layer that this is not a request cancel.
//! 3. The run then has [`GRACE`] to return. Whether it does or not, the
//!    target fails with [`TimedOutError`]. A run still going after the grace
//!    is abandoned: its future is dropped. That stops heph waiting, but the
//!    process may still be running. So an abandoned run's sandbox is not
//!    removed under it ([`is_abandoned`]). The sandbox stays on disk for the
//!    target's next run to reclaim, and its `sandbox` slot is free at once.
//!    Credential material is the exception: it is removed anyway.
//! 4. [`enforce`] ends with a result, with a timeout, or by being dropped
//!    unfinished (fail-fast aborts the target's memo cell). In each case, a
//!    run that has not returned has its token cancelled. A driver can hand
//!    the token to a task of its own (exec's process wait), and that task must
//!    not keep a live token that nothing can cancel.
//!
//! A timed-out run is a **failure**, not a cancellation. It is not
//! [`is_cancelled`](hplugin::error::is_cancelled), so its log is kept for the
//! failure diagnostic, and nothing is cached. What the driver returned after
//! being cancelled is usually its own cancellation error. It is discarded as
//! the *reason*, because it does not say why the target failed. The failure
//! artifacts it carried (exec's log) are kept on the [`TimedOutError`], so the
//! failure box shows what the run printed.
//!
//! The clock covers the target's own process. A driver that
//! [arms the run clock](hplugin::driver::Driver::arms_run_clock) (`exec`,
//! `bash`) starts it right after spawning the process and stops it when the
//! process exits. So staging the inputs, preparing the runner and collecting
//! the outputs are not timed. Neither is what comes before `run`: the queue
//! for admission, dependency resolution, and the engine's sandbox lease and
//! credentials. A driver that does not arm it is timed from the call to its
//! `run` to its return. A loaded plugin's driver can arm it too. `--shell`
//! never gets a timeout, because a person is at the prompt.
//!
//! Nothing here reaches a hash. A limit does not change what a run that
//! finishes within it produces, so changing it never rebuilds anything. That
//! holds only while no driver exposes the timeout to the run itself (argv,
//! env, a file). A run that can read its limit can produce something that
//! depends on it.

use hcore::hasync::{Cancellable, StdCancellationToken};
use hmodel::htaddr::Addr;
use hplugin::driver::{RunClockState, Timeout};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// How long a run past its timeout has, once cancelled, to return before the
/// engine stops waiting for it.
///
/// It is long enough for a driver that honours cancellation to kill a process
/// tree and collect it. It is short enough that a driver that does not cannot
/// block a build for long.
pub const GRACE: Duration = Duration::from_secs(10);

/// A run outlasted its target's `timeout`.
#[derive(Debug)]
pub struct TimedOutError {
    pub addr: Addr,
    pub timeout: Timeout,
    /// `Some(grace)` when the run did not return within `grace` of being
    /// cancelled, and was dropped instead.
    pub abandoned_after: Option<Duration>,
}

impl fmt::Display for TimedOutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            // The failure box and the failure record use this same wording.
            "{} timed out after {} (its timeout)",
            self.addr.format(),
            self.timeout
        )?;
        if let Some(grace) = self.abandoned_after {
            write!(
                f,
                "; the run did not stop within {} of being cancelled and was abandoned, so its \
                 process may still be running",
                hcore::units::format_duration(grace)
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for TimedOutError {}

/// True if `e` (anywhere in its source chain) is a [`TimedOutError`].
pub fn is_timed_out(e: &anyhow::Error) -> bool {
    timed_out(e).is_some()
}

/// `e` is a timeout whose run did not return within the grace and was
/// abandoned: its process may still be running, and writing to its sandbox.
pub fn is_abandoned(e: &anyhow::Error) -> bool {
    timed_out(e).is_some_and(|t| t.abandoned_after.is_some())
}

/// The [`TimedOutError`] anywhere in `e`'s source chain.
pub fn timed_out(e: &anyhow::Error) -> Option<&TimedOutError> {
    hcore::hmemoizer::downcast_chain_ref::<TimedOutError>(e)
}

/// Cancels the run's token when dropped, unless the run returned first.
///
/// A caller can drop [`enforce`] during the run: fail-fast aborts the memo
/// cell, or a `try_join_all` sibling fails. Without this, a driver's detached
/// task would then hold a token that nobody will ever cancel.
struct CancelOnDrop<'a> {
    token: &'a StdCancellationToken,
    armed: bool,
}

impl Drop for CancelOnDrop<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.token.cancel();
        }
    }
}

/// Resolves when the run has been on its clock for `timeout`. Never resolves
/// when the run has not started its clock or has stopped it.
///
/// With no `clock` (a driver that does not arm one) the whole run is timed, so
/// this is `timeout` from now. With one, it waits for the driver to start it,
/// then gives the process `timeout`, unless the driver stops it first. Only a
/// stop ends the clock: a run that drops it while it runs is still timed.
async fn deadline(clock: Option<watch::Receiver<RunClockState>>, timeout: Duration) {
    let Some(mut clock) = clock else {
        return tokio::time::sleep(timeout).await;
    };
    loop {
        // Copied out, so the channel's read guard is not held across an await.
        let state = *clock.borrow_and_update();
        match state {
            RunClockState::Running => break,
            RunClockState::Stopped => return std::future::pending().await,
            RunClockState::Idle => {}
        }
        if clock.changed().await.is_err() {
            // The clock was dropped before it started. The process never ran,
            // so it cannot outlast its timeout, and the run is about to return.
            return std::future::pending().await;
        }
    }
    let stopped = async {
        loop {
            let state = *clock.borrow_and_update();
            if state == RunClockState::Stopped {
                break;
            }
            if clock.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    };
    // The stop is polled first, because a process that exits in the same poll
    // as the deadline finished within its limit.
    tokio::select! {
        biased;
        () = stopped => std::future::pending().await,
        () = tokio::time::sleep(timeout) => {}
    }
}

/// Aborts a watchdog task however its owner ends. [`enforce`] uses it, and so
/// does the timeout of a credential command.
pub(crate) struct AbortOnDrop(pub(crate) tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// The token a run is handed. It is cancelled when the request's token is, or
/// when nobody wants the result of the execute it runs in.
///
/// Fail-fast stops a running sibling by dropping its last caller, which
/// evicts its memo cell and aborts the cell's task. The abort takes effect at
/// the task's next yield. A run that holds its thread does not yield while its
/// process lives: on macOS, exec waits for output in a `block_in_place`. With
/// the abort alone, the process would run to its own end, and a failure it
/// reached after the stop would be kept as the target's.
///
/// So the run's token is a pair: the request's token and the cell's
/// [`abandoned_token`](hcore::hmemoizer::abandoned_token), which the memoizer
/// cancels before it aborts the task. A task that holds a clone (exec's
/// process wait) sees either one directly. So the driver's cancellation path
/// runs (exec kills the process group) even if the run never yields, and
/// however soon its future is dropped after the abort. No task forwards the
/// stop, because the same drop could abort that task.
///
/// Outside a memoized body nothing can abandon the run, and the token is the
/// request's token alone.
///
/// A caller that is not a memo cell can also leave its run. It passes its own
/// token as `caller` ([`ExecuteFlags::stop`]). A credential producer flight
/// does this: its run on its owner's state stops when the owner leaves. That
/// token works exactly as the abandonment does, for the same reason.
///
/// [`ExecuteFlags::stop`]: crate::engine::execute::ExecuteFlags::stop
#[derive(Clone)]
pub(crate) struct RunStop {
    request: StdCancellationToken,
    abandoned: Option<StdCancellationToken>,
    caller: Option<StdCancellationToken>,
}

impl RunStop {
    /// Call it on the execute's own task, where its memo cell is visible.
    ///
    /// It is async because taking the cell's token first moves the rest of
    /// the execute off its caller's stack ([`abandoned_token`]). A run may
    /// hold its thread (exec's wait for output on macOS). Inline on the
    /// caller's stack, it would hold the caller too. The caller would then
    /// never see a sibling fail and never abandon this execute, so the stop
    /// would never come. No await before the run is sure to move it, because
    /// each can resolve on its first poll (`lease.prepare()`'s job can finish
    /// before its handle is polled).
    ///
    /// [`abandoned_token`]: hcore::hmemoizer::abandoned_token
    pub(crate) async fn new(
        request: &StdCancellationToken,
        caller: Option<&StdCancellationToken>,
    ) -> Self {
        Self {
            request: request.clone(),
            abandoned: hcore::hmemoizer::abandoned_token().await,
            caller: caller.cloned(),
        }
    }
}

impl Cancellable for RunStop {
    fn is_cancelled(&self) -> bool {
        self.request.is_cancelled()
            || self.abandoned.as_ref().is_some_and(|a| a.is_cancelled())
            || self.caller.as_ref().is_some_and(|c| c.is_cancelled())
    }

    /// A stop is never a timeout, because `enforce` times a run out on a token
    /// of its own. The request's token is never cancelled as timed out either,
    /// but this reads it instead of assuming so.
    fn timed_out(&self) -> bool {
        self.request.timed_out()
    }

    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        match (&self.abandoned, &self.caller) {
            (None, None) => self.request.cancelled(),
            (Some(other), None) | (None, Some(other)) => Box::pin(async move {
                futures::future::select(self.request.cancelled(), other.cancelled()).await;
            }),
            (Some(abandoned), Some(caller)) => Box::pin(async move {
                let either =
                    futures::future::select(self.request.cancelled(), abandoned.cancelled());
                futures::future::select(either, caller.cancelled()).await;
            }),
        }
    }

    fn clone_arc(&self) -> Arc<dyn Cancellable + Send + Sync> {
        Arc::new(self.clone())
    }
}

/// Whether the run in progress on this task was told to stop. That is so when
/// the request was cancelled, the execute it runs in was abandoned, or its
/// caller left (see [`RunStop`]).
pub(crate) fn stop_requested(
    request: &StdCancellationToken,
    caller: Option<&StdCancellationToken>,
) -> bool {
    request.is_cancelled()
        || hcore::hmemoizer::is_abandoned()
        || caller.is_some_and(StdCancellationToken::is_cancelled)
}

/// Await `run`, which was started with `run_token`, holding it to `timeout`.
///
/// A cancellation of `parent` (the run's [`RunStop`]) is forwarded into
/// `run_token`. The run's own result, normally a cancellation, is then
/// returned as is, because a run that was told to stop did not time out.
///
/// Past the timeout, `run_token` is cancelled and the run gets `grace` to
/// return before it is dropped. Either way the result is [`TimedOutError`],
/// with the failure artifacts of what the run returned. If this future is
/// dropped before it finishes, `run_token` is cancelled.
///
/// `clock` is the engine's end of the run's
/// [`RunClock`](hplugin::driver::RunClock) when the driver arms one. The
/// timeout then runs only while the driver says its process runs. `None`
/// times the whole of `run`.
pub(crate) async fn enforce<T, P>(
    run: impl Future<Output = anyhow::Result<T>>,
    run_token: &StdCancellationToken,
    parent: &P,
    addr: &Addr,
    timeout: Timeout,
    grace: Duration,
    clock: Option<watch::Receiver<RunClockState>>,
) -> anyhow::Result<T>
where
    P: Cancellable + Clone + Send + Sync + 'static,
{
    let mut guard = CancelOnDrop {
        token: run_token,
        armed: true,
    };
    // A task of its own also watches the deadline and `parent`. A run may hold
    // its thread instead of returning `Pending`: on macOS, exec's output tee
    // waits in `block_in_place` while the target's pipes are open. The
    // `select!` below is then not polled until the run releases the thread.
    // Without the watchdog, such a run is stopped only once it closes its
    // output, and one that returns in that same poll is reported as its own
    // result. Cancelling the token makes the run release the thread, because
    // exec's process wait, on a task of its own, kills the process group.
    //
    // The watchdog is aborted when `enforce` ends, so it never touches the
    // token of a run that finished. It waits on the same deadline as the
    // `select!`, on its own receiver of the run's clock. So a clock that never
    // starts, or that stops, never times the run out from here either.
    let _watchdog = AbortOnDrop(tokio::spawn(enclose::enclose!(
        (run_token => token, parent, clock => watched) async move {
            tokio::select! {
                biased;
                () = parent.cancelled() => token.cancel(),
                () = deadline(watched, timeout.duration()) => token.cancel_timed_out(),
            }
        }
    )));
    tokio::pin!(run);
    // The order matters. `parent` comes first, so a request already cancelled
    // never gives the driver a poll with a live token. The run comes before
    // the deadline, so a run that finishes in the poll where the deadline is
    // due is reported as finished, unless the watchdog already stopped it.
    let stopped = tokio::select! {
        biased;
        () = parent.cancelled() => {
            run_token.cancel();
            let out = run.await;
            guard.armed = false;
            return out;
        }
        out = &mut run => {
            guard.armed = false;
            // If the token says timed out, the watchdog cancelled the run at
            // its timeout while it held its thread, and it returned because it
            // was stopped. A request cancel that the watchdog forwarded is not
            // a timeout, and the run's result is returned as is.
            if !run_token.timed_out() {
                return out;
            }
            Some(out)
        }
        () = deadline(clock, timeout.duration()) => None,
    };

    // The token must say that this is a timeout. The managed layer keeps the
    // `failure_out` of a timed-out run and nothing of a cancelled one's. A
    // loaded plugin's call is cancelled with the timeout as its reason.
    run_token.cancel_timed_out();
    let returned = match stopped {
        Some(out) => Ok(out),
        None => tokio::time::timeout(grace, &mut run).await,
    };
    let (abandoned_after, artifacts) = match returned {
        // Even an `Ok` is a timeout. The run returned only because it was
        // stopped, so its output is not that of a finished run.
        Ok(Ok(_discarded)) => (None, Vec::new()),
        Ok(Err(discarded)) => (
            None,
            hplugin::error::failure_artifacts(&discarded)
                .map(|a| a.0.clone())
                .unwrap_or_default(),
        ),
        Err(_elapsed) => {
            tracing::warn!(
                addr = %addr.format(),
                %timeout,
                grace_ms = u64::try_from(grace.as_millis()).unwrap_or(u64::MAX),
                "timed-out run did not stop after cancellation; abandoning it"
            );
            (Some(grace), Vec::new())
        }
    };
    let err = anyhow::Error::new(TimedOutError {
        addr: addr.clone(),
        timeout,
        abandoned_after,
    });
    Err(hplugin::error::with_failure_artifacts(err, artifacts))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn secs(n: u64) -> Timeout {
        Timeout::new(Duration::from_secs(n)).expect("timeout")
    }

    fn addr() -> Addr {
        hmodel::htaddr::parse_addr("//p:t").expect("addr")
    }

    /// A run that honours its token: returns a cancellation error once it is
    /// cancelled, or `Ok(())` after `work`.
    async fn polite(token: &StdCancellationToken, work: Duration) -> anyhow::Result<()> {
        tokio::select! {
            () = token.cancelled() => Err(hplugin::error::CancelledError.into()),
            () = tokio::time::sleep(work) => Ok(()),
        }
    }

    fn log_artifact(text: &str) -> hplugin::driver::outputartifact::OutputArtifact {
        use hplugin::driver::outputartifact::{Content, ContentRaw, OutputArtifact, Type};
        OutputArtifact {
            group: String::new(),
            name: "log.txt".to_string(),
            r#type: Type::Log,
            content: Content::Raw(ContentRaw {
                data: text.as_bytes().to_vec(),
                path: "log.txt".to_string(),
                x: false,
            }),
            hashout: String::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_within_its_timeout_returns_its_own_result() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let out = enforce(
            polite(&token, Duration::from_secs(5)),
            &token,
            &parent,
            &addr(),
            secs(10),
            GRACE,
            None,
        )
        .await;
        assert!(out.is_ok(), "{out:?}");
        assert!(
            !token.is_cancelled(),
            "a finished run's token is left alone"
        );

        // A failure inside the limit is the run's failure, not a timeout.
        let token = StdCancellationToken::new();
        let err = enforce(
            async { Err::<(), _>(anyhow::anyhow!("boom")) },
            &token,
            &parent,
            &addr(),
            secs(10),
            GRACE,
            None,
        )
        .await
        .expect_err("fails");
        assert!(!is_timed_out(&err), "{err:#}");
        assert_eq!(format!("{err}"), "boom");
    }

    #[tokio::test(start_paused = true)]
    async fn past_its_timeout_a_run_is_cancelled_and_fails_as_timed_out() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let started = tokio::time::Instant::now();
        let err = enforce(
            polite(&token, Duration::from_secs(3600)),
            &token,
            &parent,
            &addr(),
            secs(90),
            GRACE,
            None,
        )
        .await
        .expect_err("times out");
        assert!(token.is_cancelled(), "the driver was told to stop");
        assert!(token.timed_out(), "and told why: its timeout");
        assert!(!parent.is_cancelled(), "only this run, not the request");
        assert_eq!(started.elapsed(), Duration::from_secs(90), "no grace used");
        assert!(is_timed_out(&err), "{err:#}");
        // Its own cancellation error is discarded: a timeout is a failure.
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(
            format!("{err}"),
            "//p:t timed out after 1m30s (its timeout)"
        );
    }

    /// The timeout carries the log that the run attached to its cancellation
    /// error, so the failure slot keeps what it printed. That does not make
    /// the timeout a cancellation.
    #[tokio::test(start_paused = true)]
    async fn the_discarded_results_failure_artifacts_ride_on_the_timeout() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let run = async {
            token.cancelled().await;
            Err::<(), _>(hplugin::error::with_failure_artifacts(
                hplugin::error::CancelledError.into(),
                vec![log_artifact("started\n")],
            ))
        };
        let err = enforce(run, &token, &parent, &addr(), secs(1), GRACE, None)
            .await
            .expect_err("times out");
        assert!(is_timed_out(&err), "{err:#}");
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
        let log = hplugin::error::failure_log(&err).expect("the run's log is kept");
        assert_eq!(log.name, "log.txt");
    }

    /// A run that returns `Ok` once it is cancelled still timed out, because
    /// it was stopped and did not finish.
    #[tokio::test(start_paused = true)]
    async fn a_run_that_returns_ok_once_cancelled_is_still_timed_out() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let run = async {
            token.cancelled().await;
            anyhow::Ok(())
        };
        let err = enforce(run, &token, &parent, &addr(), secs(5), GRACE, None)
            .await
            .expect_err("times out");
        let te = timed_out(&err).expect("timed out");
        assert_eq!(te.abandoned_after, None);
    }

    /// A request cancelled while the run is in its grace changes nothing. The
    /// timeout came first, so the target reports the timeout.
    #[tokio::test(start_paused = true)]
    async fn a_request_cancelled_during_the_grace_stays_timed_out() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let cancel = parent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(12)).await;
            cancel.cancel();
        });
        // Ignores its token, so it is still in the grace when the request is
        // cancelled 2s into it.
        let run = async {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            anyhow::Ok(())
        };
        let err = enforce(run, &token, &parent, &addr(), secs(10), GRACE, None)
            .await
            .expect_err("times out");
        assert!(parent.is_cancelled());
        assert!(is_timed_out(&err), "{err:#}");
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_run_that_ignores_cancellation_is_abandoned_after_the_grace() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let dropped = Arc::new(AtomicBool::new(false));
        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let guard = SetOnDrop(Arc::clone(&dropped));
        let stubborn = async move {
            let _guard = guard;
            std::future::pending::<anyhow::Result<()>>().await
        };
        let started = tokio::time::Instant::now();
        let err = enforce(
            stubborn,
            &token,
            &parent,
            &addr(),
            secs(60),
            Duration::from_secs(10),
            None,
        )
        .await
        .expect_err("times out");
        assert_eq!(started.elapsed(), Duration::from_secs(70));
        assert!(dropped.load(Ordering::SeqCst), "the run was dropped");
        let te = timed_out(&err).expect("timed out");
        assert_eq!(te.abandoned_after, Some(Duration::from_secs(10)));
        assert_eq!(
            format!("{err}"),
            "//p:t timed out after 1m (its timeout); the run did not stop within 10s of being \
             cancelled and was abandoned, so its process may still be running"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancelled_request_is_a_cancellation_not_a_timeout() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let cancel = parent.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(5)).await;
            cancel.cancel();
        });
        let err = enforce(
            polite(&token, Duration::from_secs(3600)),
            &token,
            &parent,
            &addr(),
            secs(60),
            GRACE,
            None,
        )
        .await
        .expect_err("cancelled");
        assert!(token.is_cancelled(), "forwarded to the run");
        assert!(!token.timed_out(), "a request cancel is not a timeout");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert!(!is_timed_out(&err), "{err:#}");
    }

    /// When a request is cancelled before the run is first polled, the
    /// driver's first poll already sees its token cancelled. So the driver
    /// does not start work that nobody wants.
    #[tokio::test(start_paused = true)]
    async fn an_already_cancelled_request_never_polls_the_run_with_a_live_token() {
        let parent = StdCancellationToken::new();
        parent.cancel();
        let token = StdCancellationToken::new();
        let live_on_first_poll = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&live_on_first_poll);
        let run = async {
            seen.store(!token.is_cancelled(), Ordering::SeqCst);
            anyhow::Ok(())
        };
        let out = enforce(run, &token, &parent, &addr(), secs(60), GRACE, None).await;
        assert!(out.is_ok(), "{out:?}");
        assert!(
            !live_on_first_poll.load(Ordering::SeqCst),
            "the run was polled with a live token"
        );
    }

    /// Dropping `enforce` before the run returns cancels the run's token.
    /// Fail-fast does this when it aborts the memo cell. Without the cancel, a
    /// driver task that holds a clone (exec's process wait) keeps running.
    #[tokio::test(start_paused = true)]
    async fn dropping_enforce_mid_run_cancels_the_runs_token() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let held = token.clone();
        let addr = addr();
        let fut = enforce(
            std::future::pending::<anyhow::Result<()>>(),
            &token,
            &parent,
            &addr,
            secs(60),
            GRACE,
            None,
        );
        // Started, then abandoned well before the deadline.
        let polled = tokio::time::timeout(Duration::from_secs(1), fut).await;
        assert!(polled.is_err(), "still running at 1s");
        assert!(held.is_cancelled(), "dropping enforce cancels the run");
        assert!(!parent.is_cancelled(), "only this run, not the request");
    }

    /// A run that holds its thread until its token is cancelled, as exec's
    /// output tee does on macOS. The tee waits in `block_in_place` on a
    /// condvar that re-checks a flag, and is never `Pending` while the
    /// target's pipes are open. `at_most` bounds the wait, so a regression
    /// fails the test instead of hanging it.
    fn parked(token: &StdCancellationToken, at_most: Duration) -> anyhow::Result<()> {
        let until = std::time::Instant::now() + at_most;
        tokio::task::block_in_place(|| {
            while !token.is_cancelled() && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        if token.is_cancelled() {
            Err(hplugin::error::CancelledError.into())
        } else {
            Ok(())
        }
    }

    /// A run that never yields still has its token cancelled at its timeout,
    /// and fails as timed out. If the clock waited for the run to give
    /// `enforce` a poll, a macOS exec run would stop only once its output
    /// pipes closed. A run that passed its timeout and then returned in a
    /// single poll would be reported as its own result.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_that_holds_its_thread_is_stopped_at_its_timeout() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let started = std::time::Instant::now();
        let err = enforce(
            async { parked(&token, Duration::from_secs(30)) },
            &token,
            &parent,
            &addr(),
            Timeout::from_millis(200).expect("timeout"),
            GRACE,
            None,
        )
        .await
        .expect_err("times out");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stopped at its timeout, not when the run let go: {:?}",
            started.elapsed()
        );
        assert!(token.timed_out(), "told why: its timeout");
        assert!(is_timed_out(&err), "{err:#}");
        assert!(!is_abandoned(&err), "it returned once told: {err:#}");
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
    }

    /// The request's cancellation reaches a timed run that never yields, as it
    /// reaches an untimed one, which is handed the [`RunStop`] directly.
    /// It does not wait until the run releases its thread.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_cancel_reaches_a_run_that_holds_its_thread() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let canceller = parent.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let err = enforce(
            async { parked(&token, Duration::from_secs(30)) },
            &token,
            &parent,
            &addr(),
            secs(3600),
            GRACE,
            None,
        )
        .await
        .expect_err("cancelled");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(token.is_cancelled() && !token.timed_out());
        assert!(!is_timed_out(&err), "a cancel, not a timeout: {err:#}");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    }

    /// The watchdog uses the run's clock. A run that holds its thread after
    /// starting its clock is stopped at its timeout, counted from that start.
    /// One that holds it after stopping its clock is never timed out.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_watchdog_runs_on_the_run_clock() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let (clock, reader) = hplugin::driver::RunClock::new();
        let started = std::time::Instant::now();
        let err = enforce(
            async {
                clock.start();
                parked(&token, Duration::from_secs(30))
            },
            &token,
            &parent,
            &addr(),
            Timeout::from_millis(200).expect("timeout"),
            GRACE,
            Some(reader),
        )
        .await
        .expect_err("times out");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "stopped at its timeout, not when the run let go: {:?}",
            started.elapsed()
        );
        assert!(is_timed_out(&err), "{err:#}");

        let token = StdCancellationToken::new();
        let (clock, reader) = hplugin::driver::RunClock::new();
        let out = enforce(
            async {
                clock.start();
                clock.stop();
                parked(&token, Duration::from_millis(600))
            },
            &token,
            &parent,
            &addr(),
            Timeout::from_millis(200).expect("timeout"),
            GRACE,
            Some(reader),
        )
        .await;
        assert!(out.is_ok(), "a stopped clock never times out: {out:?}");
        assert!(!token.is_cancelled());
    }

    /// The longest timeout the wire can carry does not overflow the deadline
    /// arithmetic. A quick run returns normally.
    #[tokio::test(start_paused = true)]
    async fn the_longest_timeout_does_not_overflow() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let longest = Timeout::from_millis(u64::MAX).expect("max");
        let out = enforce(
            polite(&token, Duration::from_millis(5)),
            &token,
            &parent,
            &addr(),
            longest,
            GRACE,
            None,
        )
        .await;
        assert!(out.is_ok(), "{out:?}");
    }

    /// A clocked run: `before` of staging, the process (which honours its
    /// token) for `work`, then `after` of collecting outputs.
    async fn clocked(
        clock: hplugin::driver::RunClock,
        token: &StdCancellationToken,
        before: Duration,
        work: Duration,
        after: Duration,
    ) -> anyhow::Result<()> {
        tokio::time::sleep(before).await;
        clock.start();
        let out = polite(token, work).await;
        clock.stop();
        out?;
        tokio::time::sleep(after).await;
        Ok(())
    }

    /// The clock covers the process alone. A run with a quick process finishes
    /// even if its staging and its output collection each take far longer than
    /// its timeout.
    #[tokio::test(start_paused = true)]
    async fn staging_and_collection_are_not_timed() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let (clock, reader) = hplugin::driver::RunClock::new();
        let started = tokio::time::Instant::now();
        let out = enforce(
            clocked(
                clock,
                &token,
                Duration::from_secs(100),
                Duration::from_secs(5),
                Duration::from_secs(100),
            ),
            &token,
            &parent,
            &addr(),
            secs(10),
            GRACE,
            Some(reader),
        )
        .await;
        assert!(out.is_ok(), "{out:?}");
        assert_eq!(started.elapsed(), Duration::from_secs(205));
        assert!(
            !token.is_cancelled(),
            "a finished run's token is left alone"
        );
    }

    /// The process is held to its timeout from its spawn, not from `run`. A
    /// run with 100s of staging, then a process that would take an hour, stops
    /// at 110s. It times out exactly as a run without a clock does.
    #[tokio::test(start_paused = true)]
    async fn a_process_past_its_timeout_is_timed_out_from_its_spawn() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let (clock, reader) = hplugin::driver::RunClock::new();
        let started = tokio::time::Instant::now();
        let err = enforce(
            clocked(
                clock,
                &token,
                Duration::from_secs(100),
                Duration::from_secs(3600),
                Duration::ZERO,
            ),
            &token,
            &parent,
            &addr(),
            secs(10),
            GRACE,
            Some(reader),
        )
        .await
        .expect_err("times out");
        assert_eq!(started.elapsed(), Duration::from_secs(110));
        assert!(token.timed_out(), "told why: its timeout");
        assert!(is_timed_out(&err), "{err:#}");
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(timed_out(&err).expect("timed out").abandoned_after, None);
    }

    /// A run is still timed when its driver starts the clock and then drops it
    /// without stopping it. Only a stop ends the clock.
    #[tokio::test(start_paused = true)]
    async fn a_clock_dropped_while_running_keeps_running() {
        let parent = StdCancellationToken::new();
        let token = StdCancellationToken::new();
        let (clock, reader) = hplugin::driver::RunClock::new();
        let run = async {
            clock.start();
            drop(clock);
            polite(&token, Duration::from_secs(3600)).await
        };
        let started = tokio::time::Instant::now();
        let err = enforce(run, &token, &parent, &addr(), secs(10), GRACE, Some(reader))
            .await
            .expect_err("times out");
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(is_timed_out(&err), "{err:#}");
    }

    type StopMemo = hcore::hmemoizer::Memoizer<String, Result<(), Arc<anyhow::Error>>>;

    /// Outside a memoized body a run's stop is its request's token alone.
    #[tokio::test]
    async fn outside_a_memoized_body_the_stop_is_the_requests_token() {
        let request = StdCancellationToken::new();
        let stop = RunStop::new(&request, None).await;
        assert!(stop.abandoned.is_none());
        let held = stop.clone_arc();
        assert!(!stop.is_cancelled() && !stop_requested(&request, None));
        request.cancel();
        assert!(stop.is_cancelled() && held.is_cancelled() && stop_requested(&request, None));
        assert!(!stop.timed_out());
    }

    /// A caller's own stop reaches a clone the driver handed away, as an
    /// abandonment does, and leaves the request's token untouched. An example
    /// is the token of a credential producer flight, cancelled when its owner
    /// leaves. So a run that holds its thread is stopped without its future
    /// being polled again.
    #[tokio::test]
    async fn a_callers_stop_reaches_a_clone_its_driver_handed_away() {
        let request = StdCancellationToken::new();
        let caller = StdCancellationToken::new();
        let stop = RunStop::new(&request, Some(&caller)).await;
        let held = stop.clone_arc();
        assert!(!held.is_cancelled() && !stop_requested(&request, Some(&caller)));
        caller.cancel();
        tokio::time::timeout(Duration::from_secs(5), held.cancelled())
            .await
            .expect("the handed-away token never heard the caller leave");
        assert!(held.is_cancelled() && stop_requested(&request, Some(&caller)));
        assert!(!held.timed_out());
        assert!(!request.is_cancelled(), "only this run stops");
    }

    /// Fail-fast drops the last caller of an execute whose driver handed its
    /// token to a task of its own (exec's process wait). However soon the body
    /// is dropped after the abort, that task's clone sees the stop, and the
    /// request's token is untouched.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_execute_stops_a_clone_its_driver_handed_away() {
        let memo: StopMemo = hcore::hmemoizer::Memoizer::with_tag_task(
            "run-stop",
            tokio::runtime::Handle::current(),
        );
        let request = StdCancellationToken::new();
        let (tx, rx) = tokio::sync::oneshot::channel::<Arc<dyn Cancellable + Send + Sync>>();
        let caller = tokio::spawn(enclose::enclose!((request) async move {
            memo.once("k".to_string(), move || async move {
                tokio::task::yield_now().await;
                let stop = RunStop::new(&request, None).await;
                let _sent = tx.send(stop.clone_arc());
                futures::future::pending::<()>().await;
                Ok(())
            })
            .await
        }));
        let held = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("in time")
            .expect("the body hands its token away");
        assert!(!held.is_cancelled());
        caller.abort();
        tokio::time::timeout(Duration::from_secs(5), held.cancelled())
            .await
            .expect("the handed-away token never heard the abandonment");
        assert!(!held.timed_out());
        assert!(!request.is_cancelled(), "only this execute stops");
    }

    /// On the abandoned execute's own task, the failure that follows its stop
    /// counts as a stop. `stop_requested` reads the abandonment while the body
    /// still holds its thread, before any abort can take effect.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_execute_reads_as_stop_requested_on_its_own_task() {
        let memo: StopMemo = hcore::hmemoizer::Memoizer::with_tag_task(
            "run-stop-own",
            tokio::runtime::Handle::current(),
        );
        let request = StdCancellationToken::new();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel::<bool>();
        let caller = tokio::spawn(enclose::enclose!((request) async move {
            memo.once("k".to_string(), move || async move {
                tokio::task::yield_now().await;
                let stop = RunStop::new(&request, None).await;
                let _sent = started_tx.send(());
                let start = std::time::Instant::now();
                while !stop.is_cancelled() && start.elapsed() < Duration::from_secs(10) {
                    std::thread::yield_now();
                }
                let _sent = seen_tx.send(stop_requested(&request, None));
                futures::future::pending::<()>().await;
                Ok(())
            })
            .await
        }));
        tokio::time::timeout(Duration::from_secs(5), started_rx)
            .await
            .expect("in time")
            .expect("the body starts");
        caller.abort();
        let seen =
            tokio::task::spawn_blocking(move || seen_rx.recv_timeout(Duration::from_secs(5)))
                .await
                .expect("join")
                .expect("the body reports");
        assert!(seen, "an abandoned execute's failure reads as a failure");
        assert!(!request.is_cancelled());
    }

    /// A timed run that holds its thread and is abandoned before its timeout
    /// is cancelled, not timed out. `enforce` forwards the stop as it forwards
    /// a request cancel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_timed_run_is_a_cancel_not_a_timeout() {
        let abandoned = StdCancellationToken::new();
        let stop = RunStop {
            request: StdCancellationToken::new(),
            abandoned: Some(abandoned.clone()),
            caller: None,
        };
        let token = StdCancellationToken::new();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            abandoned.cancel();
        });
        let err = enforce(
            async { parked(&token, Duration::from_secs(30)) },
            &token,
            &stop,
            &addr(),
            secs(3600),
            GRACE,
            None,
        )
        .await
        .expect_err("stopped");
        assert!(token.is_cancelled() && !token.timed_out());
        assert!(!is_timed_out(&err), "a stop, not a timeout: {err:#}");
    }
}
