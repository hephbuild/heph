//! The `Hook` contract: a plugin component that consumes build events, beside
//! `Provider` and `Driver`. A hook observes the engine's [`BuildEvent`] stream.
//! It does not produce targets or run them. It is for auxiliary reporting (a CI
//! summary, an external dashboard, …).
//!
//! The trait is **symmetric**, like `Provider`: the author implements it in the
//! plugin, and `plugin-runtime` implements it in the host to forward events to a
//! loaded plugin. The engine holds the registered hooks and sends every emitted
//! event to each one through [`Hook::on_event`].
//!
//! The trait is small on purpose: one event at a time (`on_event`), a signal
//! that the stream ended (`on_close`), and an async [`Hook::drain`]. The host
//! awaits `drain` at teardown, so that the final write of a loaded plugin's
//! hook completes before the process exits.

use futures::future::BoxFuture;
use hcore::events::BuildEvent;

/// A build-event consumer. Implementations must be cheap and non-blocking in
/// [`on_event`](Hook::on_event): the engine's `emit()` calls it on the hot path.
/// Record or forward the event and return. Do slow work (file writes, network)
/// on another thread or on a timer the implementation owns.
pub trait Hook: Send + Sync {
    /// The hook's stable name (for diagnostics / dedup).
    fn name(&self) -> String;

    /// Process one build event. Called for every event the engine emits, in
    /// emit order, possibly concurrently from multiple tasks, so an
    /// implementation must be safe to call from several threads at once. It
    /// cannot return an error: ignore or log one internally.
    fn on_event(&self, ev: &BuildEvent);

    /// The event stream for this request has ended (the request's state is being
    /// dropped). A hook flushes any final state here. Called at most once per
    /// opened stream.
    fn on_close(&self);

    /// Await any delivery or flush this hook has not finished. For example, the
    /// hook of a loaded plugin waits until the plugin acknowledges that it
    /// consumed the full stream and wrote its final summary. The host awaits
    /// this once, at the end of every command, after its requests'
    /// [`on_close`](Hook::on_close). So the process does not exit before a hook's
    /// final write. The wait is bounded: a drain that never finishes delays the
    /// exit but does not prevent it. Default: nothing to await.
    fn drain(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
}
