//! The engine's lazy asset fetches: each stored asset a run reaches after
//! load (a `@heph/plugin` file target's, and an in-process `ctx.asset`
//! read's), fetched into the plugin store at most once per engine.
//!
//! - **Keyed by store key**, not by plugin or name: the same variant named by
//!   two plugins is one fetch and one hold.
//! - **Shared:** a caller arriving while a fetch runs waits on that fetch.
//! - **Off the async workers, and off the pool the build shares:** an asset
//!   the store has is held at once, in a short [`hcore::blocking::run`] job.
//!   Any other fetch waits for one of [`TURNS`] without a thread, then has a
//!   thread of its own until it ends: for the entry's lock (another heph may
//!   be fetching it), the download, the waits between its retries (7 s in
//!   all) and the unpacking. So a slow download
//!   delays only who needs it, and the fetches queued behind it. The store's
//!   download gate (8 at once, start-up and lazy together) still holds.
//! - **Cancellable:** a caller stops waiting by dropping its future. The fetch
//!   goes on while another caller waits on it, and is aborted once none does;
//!   a caller arriving after that starts it again. The last waiter's drop
//!   takes the fetch out of the registry under the registry's lock, the same
//!   lock a caller joins under, so no caller can join a fetch that is being
//!   aborted: when the next caller arrives decides nothing.
//! - **A failure is not kept:** every caller waiting on it gets it, and the
//!   next caller fetches again.
//! - **Held until the engine ends** (I5): a fetched asset's hold lives in the
//!   registry, which the engine owns, so no `gc` removes it under a run.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use hplugin_store::{
    DOWNLOAD_BACKOFF, FileSource, HeldAsset, MAX_CONCURRENT_DOWNLOADS, Source, Store, StoreKey,
    Variant,
};
use tokio::sync::Semaphore;

use super::report::{Report, Who};
use crate::engine::plugin_manifest::ResolvedSource;

/// A plugin's asset to fetch on demand, and where from.
#[derive(Clone, Debug)]
pub(crate) struct Lazy {
    pub plugin: String,
    pub asset: String,
    pub from: LazyFrom,
    /// The wait before each retry of a download.
    pub backoff: &'static [std::time::Duration],
}

#[derive(Clone, Debug)]
pub(crate) enum LazyFrom {
    /// The url to download, userinfo kept.
    Url(String),
    /// A file beside a `path:` manifest: copied, so no download.
    File(std::path::PathBuf),
}

impl Lazy {
    /// `Err` with its path for a `local` asset, which is used in place.
    pub(crate) fn new(
        plugin: &str,
        asset: &str,
        source: &ResolvedSource,
    ) -> Result<Self, std::path::PathBuf> {
        let from = match source {
            ResolvedSource::Local { path, .. } => return Err(path.clone()),
            ResolvedSource::Url(url) => LazyFrom::Url(url.as_str().to_owned()),
            ResolvedSource::File { path, .. } => LazyFrom::File(path.clone()),
        };
        Ok(Self {
            plugin: plugin.to_owned(),
            asset: asset.to_owned(),
            from,
            backoff: DOWNLOAD_BACKOFF,
        })
    }
}

/// A [`Lazy`] as the store reads it, its download told to `report`.
struct Reported {
    lazy: Lazy,
    report: Arc<Report>,
}

impl Source for Reported {
    fn describe(&self) -> String {
        match &self.lazy.from {
            LazyFrom::Url(url) => hfetch::redact_url(url).into_owned(),
            LazyFrom::File(path) => FileSource::new(path).describe(),
        }
    }

    fn fetch(
        &self,
        out: &mut (dyn std::io::Write + Send),
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        match &self.lazy.from {
            LazyFrom::Url(url) => {
                hplugin_store::download(url, self.lazy.backoff, out, cancelled, &*self.report)
            }
            LazyFrom::File(path) => FileSource::new(path).fetch(out, cancelled),
        }
    }
}

type FetchResult = Result<Arc<HeldAsset>, SharedError>;

/// Every lazy fetch of one engine, by store key.
#[derive(Default)]
pub(crate) struct AssetFetches {
    slots: Mutex<HashMap<StoreKey, Slot>>,
    /// How many fetches were started (each reaching the store), for `Debug`
    /// and the counter tests.
    started: AtomicUsize,
}

impl std::fmt::Debug for AssetFetches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AssetFetches")
            .field("started", &self.started.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

enum Slot {
    /// A fetch in flight: its shared result and how many callers wait on it.
    Fetching {
        fetch: Shared<BoxFuture<'static, FetchResult>>,
        waiters: Arc<AtomicUsize>,
        report: Arc<Report>,
    },
    /// Fetched and held until the engine ends.
    Held(Arc<HeldAsset>),
}

/// One caller's wait on a fetch: counted while it lives, so the fetch is
/// aborted once every caller has dropped theirs.
///
/// The count only moves under the registry's lock (a join adds under it, a
/// drop takes it), and the drop that takes it to zero removes the fetch's
/// slot in the same critical section: once the count is zero, no caller can
/// reach the fetch to raise it again, so the fetch's `abandoned` check never
/// sees a zero that a later caller undoes.
struct Waiter {
    fetches: Arc<AssetFetches>,
    key: StoreKey,
    waiters: Arc<AtomicUsize>,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let mut slots = self.fetches.lock();
        if self.waiters.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        // Only this fetch's slot: a held entry, or a newer fetch, stays.
        if matches!(slots.get(&self.key), Some(Slot::Fetching { waiters, .. }) if Arc::ptr_eq(waiters, &self.waiters))
        {
            slots.remove(&self.key);
        }
    }
}

impl AssetFetches {
    /// How many fetches were started.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn started(&self) -> usize {
        self.started.load(Ordering::SeqCst)
    }

    /// Holds `variant`'s store entry, fetching it as `lazy` says unless this
    /// engine already holds it or another caller is fetching it. Drop the
    /// future to stop waiting. A download's events go to `who`, for as long as
    /// this caller waits.
    ///
    /// The returned hold is the entry `variant` keys (I21 a): nothing is
    /// looked up again by name. Only the store's verified build writes an
    /// entry (I21 d); a checksum mismatch fails here, with no fallback to
    /// another source (I21 b).
    pub(crate) fn ensure(
        self: &Arc<Self>,
        store: &Store,
        variant: Variant,
        lazy: Lazy,
        who: Who,
    ) -> BoxFuture<'static, anyhow::Result<Arc<HeldAsset>>> {
        let this = Arc::clone(self);
        let store = store.clone();
        async move {
            let key = variant.key();
            let (fetch, waiter, report) = match this.join(&store, variant, &lazy) {
                Joined::Held(held) => return Ok(held),
                Joined::Wait(fetch, waiter, report) => (fetch, waiter, report),
            };
            // Before this caller first polls the fetch, so one it starts tells
            // it of the start. Dropped when this caller stops waiting.
            let _seat = report.seat(who);
            // This caller's waiter lives across the await, so the fetch is
            // not abandoned under it: its result is never an abort.
            let got = fetch.clone().await;
            {
                let mut slots = this.lock();
                match &got {
                    // Held before this waiter drops, so the drop finds no
                    // fetching slot to remove and no caller starts another.
                    Ok(held) => {
                        slots.insert(key, Slot::Held(Arc::clone(held)));
                    }
                    // Forget the failed fetch (unless a newer one has
                    // replaced it), so the next caller fetches again.
                    Err(_) => {
                        if matches!(slots.get(&key), Some(Slot::Fetching { fetch: f, .. }) if f.ptr_eq(&fetch))
                        {
                            slots.remove(&key);
                        }
                    }
                }
            }
            // Outside the lock: the drop takes it.
            drop(waiter);
            got.map_err(anyhow::Error::new)
        }
        .boxed()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<StoreKey, Slot>> {
        // A panic while holding the map leaves it whole: every update is
        // one insert or remove.
        self.slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The held entry, or the fetch to wait on with this caller counted:
    /// the one in flight, or a new one.
    fn join(self: &Arc<Self>, store: &Store, variant: Variant, lazy: &Lazy) -> Joined {
        let key = variant.key();
        let mut slots = self.lock();
        let waiter = |waiters: &Arc<AtomicUsize>| Waiter {
            fetches: Arc::clone(self),
            key,
            waiters: Arc::clone(waiters),
        };
        match slots.get(&key) {
            Some(Slot::Held(held)) => return Joined::Held(Arc::clone(held)),
            Some(Slot::Fetching {
                fetch,
                waiters,
                report,
            }) => {
                waiters.fetch_add(1, Ordering::SeqCst);
                return Joined::Wait(fetch.clone(), waiter(waiters), Arc::clone(report));
            }
            None => {}
        }
        self.started.fetch_add(1, Ordering::SeqCst);
        let waiters = Arc::new(AtomicUsize::new(1));
        let report = Arc::new(Report::new(&lazy.plugin, &lazy.asset));
        let fetch = {
            let (store, waiters) = (store.clone(), Arc::clone(&waiters));
            let source = Reported {
                lazy: lazy.clone(),
                report: Arc::clone(&report),
            };
            async move {
                let stored = {
                    let store = store.clone();
                    // Cancelled from the start: it tries the entry's lock once
                    // and never waits for it here.
                    move || store.hold(&variant, &|| true)
                };
                // An error is left to `ensure`, whose message names the asset.
                if let Ok(Some(held)) = hcore::blocking::run(stored).await {
                    return Ok(Arc::new(held));
                }
                let job = move || {
                    let abandoned = || waiters.load(Ordering::SeqCst) == 0;
                    let got = store.ensure(&variant, &source, &abandoned);
                    source.report.end(&got);
                    got
                };
                on_own_thread(job)
                    .await
                    .map(Arc::new)
                    .map_err(SharedError::new)
            }
            .boxed()
            .shared()
        };
        slots.insert(
            key,
            Slot::Fetching {
                fetch: fetch.clone(),
                waiters: Arc::clone(&waiters),
                report: Arc::clone(&report),
            },
        );
        Joined::Wait(fetch, waiter(&waiters), report)
    }
}

/// The lazy fetches that may have a thread at once, in the whole process: as
/// many as may download, so that hardly any thread waits at the download gate.
static TURNS: Semaphore = Semaphore::const_new(MAX_CONCURRENT_DOWNLOADS);

/// Waits for a turn, holding no thread, then runs `job` on a thread of its
/// own. A plain thread, not `spawn_blocking`: dropping a tokio runtime waits
/// for its blocking threads, and a download may take minutes. Once started,
/// `job` keeps its turn until it ends, whether or not anyone still waits.
async fn on_own_thread<T: Send + 'static>(
    job: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let turn = TURNS.acquire().await.context("wait to start a fetch")?;
    // A caller's scoped log rides along, as in `hcore::blocking::run`.
    let dispatch = hcore::blocking::has_scoped_default()
        .then(|| tracing::dispatcher::get_default(Clone::clone));
    let (done, result) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("heph-plugin-file".to_owned())
        .spawn(move || {
            let _turn = turn;
            let got = match &dispatch {
                Some(dispatch) => hcore::blocking::with_default(dispatch, job),
                None => job(),
            };
            // Unheard once every caller has given up.
            _ = done.send(got);
        })
        .context("start a thread for a fetch")?;
    result.await.context("the fetch panicked")?
}

enum Joined {
    Held(Arc<HeldAsset>),
    Wait(Shared<BoxFuture<'static, FetchResult>>, Waiter, Arc<Report>),
}

/// A fetch's error, shared by every caller that waited on it. Its chain is
/// the fetch's (a `ChecksumMismatch` stays findable through
/// [`anyhow::Error::chain`]).
#[derive(Clone, Debug)]
pub(crate) struct SharedError {
    err: Arc<anyhow::Error>,
}

impl SharedError {
    fn new(err: anyhow::Error) -> Self {
        Self { err: Arc::new(err) }
    }
}

impl std::fmt::Display for SharedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&*self.err, f)
    }
}

impl std::error::Error for SharedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        (**self.err).source()
    }
}

#[cfg(test)]
#[path = "fetches_tests.rs"]
mod tests;
