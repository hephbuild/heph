//! The threads that a library's cache backends run on.

use anyhow::Context as _;
use std::sync::{Mutex, OnceLock, PoisonError};
use tokio::runtime::{Builder, Runtime};

/// Worker threads of the [`backend_runtime`]. A backend's work is network IO
/// on object_store/reqwest. With one worker per core, which the rest of a
/// plugin gets, most of them would be idle.
///
/// Measured on an object-store remote hit of 400 blobs (darwin/arm64,
/// interleaved runs): 4 workers take the same wall time as one per core and
/// save ~2.5% CPU. 2 workers save ~4% CPU but add ~1.3% wall time.
pub(crate) const BACKEND_WORKERS: usize = 4;

/// Blocking threads of the [`backend_runtime`]. They run the `tokio::fs` calls
/// around a transfer (create, buffered write, open) and the resolver's
/// `getaddrinfo`. Each call is short and the host limits the transfers in
/// flight, so in a small pool a call waits only briefly. A pool of 64 measured
/// the same.
const BACKEND_BLOCKING_THREADS: usize = 8;

static RT: OnceLock<Runtime> = OnceLock::new();

/// The [`backend_runtime`], if a cache was opened before.
pub(crate) fn backend_runtime_if_built() -> Option<&'static Runtime> {
    RT.get()
}

/// The runtime of every cache backend that this cdylib opens. The first `open`
/// builds it, and all instances share it.
///
/// It is separate from the plugin's other runtime, which has a worker per core
/// and a large blocking pool. A plugin that has only backends (a cloud object
/// store) never starts that one, and in a plugin with both, the drivers keep it
/// at its full size. Each cdylib links its own tokio, so two backend plugins
/// cannot share a runtime.
///
/// If the runtime cannot be built (no thread can be spawned), the call fails,
/// and a later call tries again.
pub(crate) fn backend_runtime() -> anyhow::Result<&'static Runtime> {
    // `OnceLock` has no fallible init: two first calls must not build two.
    static BUILDING: Mutex<()> = Mutex::new(());
    if let Some(rt) = RT.get() {
        return Ok(rt);
    }
    let _building = BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(rt) = RT.get() {
        return Ok(rt);
    }
    let rt = Builder::new_multi_thread()
        .worker_threads(BACKEND_WORKERS)
        .max_blocking_threads(BACKEND_BLOCKING_THREADS)
        .thread_name("heph-plugin-backend")
        .enable_all()
        .build()
        .context("build the cache backends' runtime")?;
    Ok(RT.get_or_init(|| rt))
}
