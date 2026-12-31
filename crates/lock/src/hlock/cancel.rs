//! Shared helper to make a blocking acquire respect a [`Cancellable`] token.

use anyhow::{Context, Result};
use hcore::hasync::Cancellable;
use hplugin::error::CancelledError;
use std::future::Future;

/// Race an acquire `fut` against `ctoken`. Returns the future's result, or a
/// [`CancelledError`] (wrapped with `what` context) if the token fires first.
///
/// Cancellation always wins (`biased`) when both are ready, because the engine
/// expects cancellation to stop work immediately. A first check avoids
/// registering a waker when the token is already cancelled.
pub(crate) async fn acquire_cancellable<F, T>(
    ctoken: &(dyn Cancellable + Send + Sync),
    what: &'static str,
    fut: F,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    if ctoken.is_cancelled() {
        return Err(anyhow::Error::new(CancelledError)).context(what);
    }
    tokio::select! {
        biased;
        () = ctoken.cancelled() => Err(anyhow::Error::new(CancelledError)).context(what),
        res = fut => res.context(what),
    }
}
