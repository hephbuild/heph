//! Blocking jobs that stop when their run is cancelled or abandoned.
//!
//! A managed run stages its inputs and collects its outputs in
//! `hcore::blocking::run` jobs. Such a job runs to completion even when the
//! future awaiting it is dropped. The engine drops a run that outlives its
//! timeout's grace, and drops executes on `--fail-fast` and Ctrl-C.
//!
//! The sandbox path is per addr, so the next run of the same target reuses it.
//! Without a stop, a detached job could still unpack old inputs into that
//! sandbox, or pack its outputs. [`run_blocking`] gives each job a stop that it
//! polls between entries, and per chunk inside one. Either signal sets it:
//!
//! - The run's cancellation token. The engine cancels it at the timeout, and
//!   the job returns within one chunk. The driver's run then returns well
//!   inside the engine's grace.
//! - The drop of the job's caller. Whatever dropped the run, the job stops
//!   writing.

use hcore::hasync::Cancellable;
use hplugin::error::CancelledError;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// Sets its flag when the future that owns it is dropped. It does so on
/// completion too, but then the job has returned and nobody reads the flag.
struct AbandonOnDrop(Arc<AtomicBool>);

impl Drop for AbandonOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// The error a job returns when it observes its stop: [`CancelledError`], so
/// the engine reads it as a cancellation.
pub fn cancelled() -> anyhow::Error {
    CancelledError.into()
}

/// Run `f` as an `hcore::blocking::run` job that can stop early.
///
/// `f` receives a `stop` to poll between units of work. A poll is an atomic
/// load or two, without allocation. It reads true once `ctoken` is cancelled or
/// this future is dropped. It is `Sync`, so a job that fans out (rayon) can
/// poll it from every worker. On reading true, `f` should return [`cancelled`].
///
/// An error that `f` returns *after* the stop is set is wrapped in
/// [`CancelledError`], so callers always classify it as a cancellation. It can
/// be an hcore loop's own "stopped" error, or an I/O error that the
/// cancellation caused.
///
/// A token already cancelled returns at once, without queueing a job.
pub async fn run_blocking<R, F>(ctoken: &(dyn Cancellable + Send + Sync), f: F) -> anyhow::Result<R>
where
    R: Send + 'static,
    F: FnOnce(&(dyn Fn() -> bool + Sync)) -> anyhow::Result<R> + Send + 'static,
{
    if ctoken.is_cancelled() {
        return Err(cancelled());
    }
    run_with(Some(ctoken.clone_arc()), f).await
}

/// [`run_blocking`] for a job that must outlive its run's cancellation: its
/// `stop` reads true only once this future is dropped.
///
/// It is for the work a run does *because* it was cancelled at its `timeout`:
/// keeping its `failure_out`. The token is already cancelled, and the engine's
/// grace exists for this work. The future is dropped when the grace ends or the
/// request goes away. The job then stops between units, as any other does.
pub async fn run_blocking_until_dropped<R, F>(f: F) -> anyhow::Result<R>
where
    R: Send + 'static,
    F: FnOnce(&(dyn Fn() -> bool + Sync)) -> anyhow::Result<R> + Send + 'static,
{
    run_with(None, f).await
}

async fn run_with<R, F>(
    token: Option<Arc<dyn Cancellable + Send + Sync>>,
    f: F,
) -> anyhow::Result<R>
where
    R: Send + 'static,
    F: FnOnce(&(dyn Fn() -> bool + Sync)) -> anyhow::Result<R> + Send + 'static,
{
    let abandoned = Arc::new(AtomicBool::new(false));
    let _abandon = AbandonOnDrop(Arc::clone(&abandoned));
    hcore::blocking::run(move || {
        let stop = || {
            abandoned.load(Ordering::Acquire) || token.as_ref().is_some_and(|t| t.is_cancelled())
        };
        f(&stop).map_err(|e| {
            if stop() && !hplugin::error::is_cancelled(&e) {
                e.context(CancelledError)
            } else {
                e
            }
        })
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;

    #[tokio::test]
    async fn an_uncancelled_job_runs_and_its_errors_are_its_own() {
        let ct = StdCancellationToken::new();
        let v = run_blocking(&ct, |stop| {
            assert!(!stop(), "nothing asked it to stop");
            Ok(7)
        })
        .await
        .expect("runs");
        assert_eq!(v, 7);

        let err = run_blocking(&ct, |_| -> anyhow::Result<()> { anyhow::bail!("boom") })
            .await
            .expect_err("fails");
        assert!(!hplugin::error::is_cancelled(&err), "{err:#}");
    }

    #[tokio::test]
    async fn a_cancelled_token_returns_without_running_the_job() {
        let ct = StdCancellationToken::new();
        ct.cancel();
        let ran = Arc::new(AtomicBool::new(false));
        let r = Arc::clone(&ran);
        let err = run_blocking(&ct, move |_| {
            r.store(true, Ordering::Release);
            Ok(())
        })
        .await
        .expect_err("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert!(!ran.load(Ordering::Acquire), "the job never started");
    }

    /// An error the job raises after its stop reads as a cancellation. It can be
    /// the hcore loops' own message, or an I/O error that the stop caused.
    #[tokio::test]
    async fn an_error_after_the_stop_is_a_cancellation() {
        let ct = StdCancellationToken::new();
        let token = ct.clone();
        let err = run_blocking(&ct, move |stop| -> anyhow::Result<()> {
            token.cancel();
            assert!(stop(), "the token is polled");
            anyhow::bail!("unpack stopped")
        })
        .await
        .expect_err("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert!(format!("{err:#}").contains("unpack stopped"), "{err:#}");
    }

    /// A job that outlives cancellation ignores the token, and stops once its
    /// caller is dropped.
    #[tokio::test]
    async fn until_dropped_ignores_the_token_and_stops_on_drop() {
        let ct = StdCancellationToken::new();
        ct.cancel();
        let v = run_blocking_until_dropped(|stop| {
            assert!(!stop(), "a cancelled token does not stop it");
            Ok(7)
        })
        .await
        .expect("runs");
        assert_eq!(v, 7);

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (saw_tx, saw_rx) = std::sync::mpsc::channel();
        let fut = run_blocking_until_dropped(move |stop| -> anyhow::Result<()> {
            started_tx.send(()).expect("send");
            while !stop() {
                std::thread::yield_now();
            }
            saw_tx.send(()).expect("send");
            Err(cancelled())
        });
        let handle = tokio::spawn(fut);
        tokio::task::spawn_blocking(move || started_rx.recv().expect("started"))
            .await
            .expect("join");
        handle.abort();
        tokio::task::spawn_blocking(move || {
            saw_rx
                .recv_timeout(std::time::Duration::from_secs(30))
                .expect("the dropped job saw its stop")
        })
        .await
        .expect("join");
    }
}
