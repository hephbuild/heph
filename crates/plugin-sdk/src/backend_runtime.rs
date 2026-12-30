//! The threads that a library's cache backends run on, the same over every interface.

use anyhow::Context as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use tokio::runtime::{Builder, Runtime};

/// Worker threads of the [`backend_runtime`]. A backend's work is network IO
/// on object_store/reqwest, which a worker per core (what the rest of a plugin
/// gets) only padded with idle threads. Measured on an object-store remote hit of
/// 400 blobs (darwin/arm64, interleaved): 4 workers keep the wall time of
/// the per-core runtime and save ~2.5% CPU; 2 workers save ~4% CPU but add
/// ~1.3% wall.
pub(crate) const BACKEND_WORKERS: usize = 4;

/// Blocking threads of the [`backend_runtime`]: the `tokio::fs` calls that
/// bracket a transfer (create, buffered write, open) and the resolver's
/// `getaddrinfo`. Each is short and the host bounds the transfers in flight,
/// so a small pool queues them briefly instead of growing a thread per call.
/// Raising it to 64 measured no different.
const BACKEND_BLOCKING_THREADS: usize = 8;

/// How many backend runtimes this cdylib has built: at most one, however
/// many caches it opens. Read by a test.
static BACKEND_RUNTIMES_BUILT: AtomicU64 = AtomicU64::new(0);

static RT: OnceLock<Runtime> = OnceLock::new();

/// The [`backend_runtime`], if a cache was opened before.
pub(crate) fn backend_runtime_if_built() -> Option<&'static Runtime> {
    RT.get()
}

/// The runtime every cache backend this cdylib opens runs on, built at the
/// first `open` and shared by every instance after it. Separate from the
/// plugin's other one so a backend-only plugin (a cloud object store) never pays
/// for that one's per-core workers and wide blocking pool, and a plugin with
/// both keeps its drivers' sizing. Each cdylib links its own tokio, so the
/// three backend plugins cannot share one runtime between them.
///
/// A runtime that cannot be built (no thread to spawn) is the call's error,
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
    BACKEND_RUNTIMES_BUILT.fetch_add(1, Ordering::Relaxed);
    Ok(RT.get_or_init(|| rt))
}

#[cfg(test)]
pub(crate) fn backend_runtimes_built() -> u64 {
    BACKEND_RUNTIMES_BUILT.load(Ordering::Relaxed)
}
