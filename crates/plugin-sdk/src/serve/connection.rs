//! The connections that this library has to heph. What a plugin reports outside a reply, such as a
//! log line or a new process, goes over one of them.

use plugin_abi::protocol::ops::heph;
use plugin_abi::session::Cx;
use std::future::Future;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

/// The connection of one plugin that heph created from this library, or of a guest of that plugin.
pub(super) struct Connection {
    pub(super) heph: heph::Handle,
    /// The name that heph gives the plugin. `create` sets it.
    pub(super) name: OnceLock<Arc<str>>,
}

/// The connections that heph has not closed, the newest last. Guests are not in it.
static OPEN: RwLock<Vec<Arc<Connection>>> = RwLock::new(Vec::new());

tokio::task_local! {
    /// The connection whose call this task works for.
    static CALLED_BY: Arc<Connection>;
}

/// Keeps a connection in [`OPEN`] until this is dropped. heph drops the plugin's root, and this with
/// it, when it closes the connection.
pub(super) struct Opened(pub(super) Arc<Connection>);

impl Opened {
    pub(super) fn new(cx: &Cx) -> Self {
        let opened = Self::guest(cx);
        let mut open = OPEN.write().unwrap_or_else(PoisonError::into_inner);
        open.push(opened.0.clone());
        drop(open);
        opened
    }

    /// The connection of a guest. It is not in [`OPEN`]: code that works for no known connection
    /// counts as the host's.
    pub(super) fn guest(cx: &Cx) -> Self {
        let heph = heph::Handle::new(cx.peer());
        let name = OnceLock::new();
        Self(Arc::new(Connection { heph, name }))
    }
}

impl Drop for Opened {
    fn drop(&mut self) {
        let mut open = OPEN.write().unwrap_or_else(PoisonError::into_inner);
        open.retain(|other| !Arc::ptr_eq(other, &self.0));
    }
}

/// The connection that the calling code works for. This is not known in a task that the plugin
/// started itself. Such a task gets the newest open connection, which is the only one unless heph
/// created two plugins from this library.
pub(super) fn current() -> Option<Arc<Connection>> {
    called_by().or_else(|| {
        let open = OPEN.read().unwrap_or_else(PoisonError::into_inner);
        open.last().cloned()
    })
}

/// The connection whose call the calling code works for, if that is known.
pub(super) fn called_by() -> Option<Arc<Connection>> {
    CALLED_BY.try_with(Arc::clone).ok()
}

/// The connections that heph has not closed, the newest last.
pub(super) fn open() -> Vec<Arc<Connection>> {
    OPEN.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// Runs `body` as work for `connection`.
pub(super) fn working_for<F: Future>(
    connection: Arc<Connection>,
    body: F,
) -> impl Future<Output = F::Output> {
    CALLED_BY.scope(connection, body)
}

/// Like [`working_for`], for a plain function.
pub(super) fn run_for<T>(connection: Arc<Connection>, f: impl FnOnce() -> T) -> T {
    CALLED_BY.sync_scope(connection, f)
}
