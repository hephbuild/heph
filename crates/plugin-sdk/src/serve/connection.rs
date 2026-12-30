//! The connections that this library has to heph: whatever a plugin says without being asked, a log
//! line or a new process, goes over one of them.

use plugin_abi::protocol::ops::heph;
use plugin_abi::session::Cx;
use std::future::Future;
use std::sync::{Arc, OnceLock, PoisonError, RwLock};

/// One plugin that heph made of this library, or a guest of one.
pub(super) struct Connection {
    pub(super) heph: heph::Handle,
    /// What heph calls the plugin, from `create` on.
    pub(super) name: OnceLock<Arc<str>>,
}

/// Those that heph has not closed, the newest last.
static OPEN: RwLock<Vec<Arc<Connection>>> = RwLock::new(Vec::new());

tokio::task_local! {
    /// The one whose call this task works for.
    static CALLED_BY: Arc<Connection>;
}

/// Keeps a connection among the open ones until heph closes it, which drops the plugin's root.
pub(super) struct Opened(pub(super) Arc<Connection>);

impl Opened {
    pub(super) fn new(cx: &Cx) -> Self {
        let opened = Self::guest(cx);
        let mut open = OPEN.write().unwrap_or_else(PoisonError::into_inner);
        open.push(opened.0.clone());
        drop(open);
        opened
    }

    /// Of a guest. It is not among the open ones: what works for nobody in this library works for its
    /// host.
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

/// The connection that the code running here works for. A task that the plugin started itself does not
/// say, and gets the newest, which is the only one unless two plugins were made of one library.
pub(super) fn current() -> Option<Arc<Connection>> {
    called_by().or_else(|| {
        let open = OPEN.read().unwrap_or_else(PoisonError::into_inner);
        open.last().cloned()
    })
}

/// The connection whose call the code running here works for, if it says.
pub(super) fn called_by() -> Option<Arc<Connection>> {
    CALLED_BY.try_with(Arc::clone).ok()
}

/// Those that heph has not closed, the newest last.
pub(super) fn open() -> Vec<Arc<Connection>> {
    OPEN.read().unwrap_or_else(PoisonError::into_inner).clone()
}

/// `body`, as work for `connection`.
pub(super) fn working_for<F: Future>(
    connection: Arc<Connection>,
    body: F,
) -> impl Future<Output = F::Output> {
    CALLED_BY.scope(connection, body)
}

/// The same for what is no future.
pub(super) fn run_for<T>(connection: Arc<Connection>, f: impl FnOnce() -> T) -> T {
    CALLED_BY.sync_scope(connection, f)
}
