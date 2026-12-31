use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// The contract for any cancellation mechanism.
pub trait Cancellable: Send + Sync {
    /// Non-blocking check for cancellation.
    fn is_cancelled(&self) -> bool;

    /// Whether the token was cancelled because the run it was handed to
    /// exceeded its `timeout`, and not because its request was cancelled.
    /// Implies [`is_cancelled`](Self::is_cancelled). The first cancel decides:
    /// a timed-out token that is cancelled again stays timed out, and a
    /// cancelled one never becomes timed out.
    ///
    /// There is no default. A wrapper that forwards the cancel but not this
    /// would report a timeout as a cancelled request.
    fn timed_out(&self) -> bool;

    /// Returns a future that resolves when cancellation is triggered.
    /// Returns a pinned Box to remain object-safe and runtime-agnostic.
    fn cancelled(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    /// Returns an owned, `'static` handle to the same signal. It can move into
    /// a detached task (e.g. `tokio::spawn`), and a borrowed `&dyn Cancellable`
    /// cannot.
    fn clone_arc(&self) -> Arc<dyn Cancellable + Send + Sync>;
}
