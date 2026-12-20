//! The engine's lazy asset fetches: each stored asset a run reaches after
//! load (a `@heph/plugin` file target's, and an in-process `ctx.asset`
//! read's), fetched into the plugin store at most once per engine.
//!
//! - **Keyed by store key**, not by plugin or name: the same variant named by
//!   two plugins is one fetch and one hold.
//! - **Shared:** a caller arriving while a fetch runs waits on that fetch.
//! - **Off the async workers:** the store's sync path runs inside
//!   [`hcore::blocking::run`], under the store's download gate (8 at once,
//!   start-up and lazy together).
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

use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared};
use hplugin_store::{HeldAsset, Source, Store, StoreKey, Variant};

type FetchResult = Result<Arc<HeldAsset>, SharedError>;

/// Every lazy fetch of one engine, by store key.
#[derive(Default)]
pub(crate) struct AssetFetches {
    slots: Mutex<HashMap<StoreKey, Slot>>,
    /// How many fetches were started (each a `store.ensure`), for `Debug`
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

    /// Holds `variant`'s store entry, fetching it from `source` unless this
    /// engine already holds it or another caller is fetching it. Drop the
    /// future to stop waiting.
    ///
    /// The returned hold is the entry `variant` keys (I21 a): nothing is
    /// looked up again by name. Only the store's verified build writes an
    /// entry (I21 d); a checksum mismatch fails here, with no fallback to
    /// another source (I21 b).
    pub(crate) fn ensure(
        self: &Arc<Self>,
        store: &Store,
        variant: Variant,
        source: Arc<dyn Source>,
    ) -> BoxFuture<'static, anyhow::Result<Arc<HeldAsset>>> {
        let this = Arc::clone(self);
        let store = store.clone();
        async move {
            let key = variant.key();
            let (fetch, waiter) = match this.join(&store, variant, &source) {
                Joined::Held(held) => return Ok(held),
                Joined::Wait(fetch, waiter) => (fetch, waiter),
            };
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
    fn join(self: &Arc<Self>, store: &Store, variant: Variant, source: &Arc<dyn Source>) -> Joined {
        let key = variant.key();
        let mut slots = self.lock();
        let waiter = |waiters: &Arc<AtomicUsize>| Waiter {
            fetches: Arc::clone(self),
            key,
            waiters: Arc::clone(waiters),
        };
        match slots.get(&key) {
            Some(Slot::Held(held)) => return Joined::Held(Arc::clone(held)),
            Some(Slot::Fetching { fetch, waiters }) => {
                waiters.fetch_add(1, Ordering::SeqCst);
                return Joined::Wait(fetch.clone(), waiter(waiters));
            }
            None => {}
        }
        self.started.fetch_add(1, Ordering::SeqCst);
        let waiters = Arc::new(AtomicUsize::new(1));
        let fetch = {
            let (store, source, waiters) =
                (store.clone(), Arc::clone(source), Arc::clone(&waiters));
            async move {
                let job = move || {
                    let abandoned = || waiters.load(Ordering::SeqCst) == 0;
                    store.ensure(&variant, source.as_ref(), &abandoned)
                };
                hcore::blocking::run(job)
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
            },
        );
        Joined::Wait(fetch, waiter(&waiters))
    }
}

enum Joined {
    Held(Arc<HeldAsset>),
    Wait(Shared<BoxFuture<'static, FetchResult>>, Waiter),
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
