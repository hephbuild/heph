//! A remote cache that names a credential (`caches.<name>.credential`).
//!
//! The cache starts out unusable: it is never probed, read or written until its
//! credential's material is in hand. The first fetch happens lazily, at the
//! pre-lock point of a target that missed locally and would look in the
//! remote cache (D10, D18): between dropping the target's read lock and taking
//! its write lock, so the frame holds no per-addr lock while the credential's
//! tools build. A fully local run never gets there and acquires nothing.
//!
//! The fetch resolves tools, runs the source, then checks the material's kind
//! against the cache's scheme (I14) and enables the cache. A failure of the
//! credential itself, mismatch included, disables only this cache for the run
//! and the build goes on (I12). A target the fetch builds and that fails is a
//! failed target: whatever needed the cache fails with it, and no cache is
//! turned off. A cancelled fetch leaves the cache as it found it (D30).
//!
//! The kinds a cache's material must be are its backend's declaration
//! (`BackendDecl::accepts`); the check against them is
//! [`super::remote_cache_credential`]'s.

use crate::engine::Engine;
use crate::engine::credential::{Acquired, Chain, CredentialCell, Material};
use crate::engine::credential_refresh::Clock;
use crate::engine::credential_store::{CredentialStore, store_stamp};
use crate::engine::driver::targetdef::InputOrigin;
use crate::engine::error::{Culprit, CycleError, UpstreamFailed};
use crate::engine::failure_record::Scrub;
use crate::engine::live_credential::{Held, Refresher, Remembered, SharedRefresh, refresh_shared};
use crate::engine::remote_cache_credential::{
    Accepts, KindMismatch, UnregisteredCacheKind, fit_kind,
};
use crate::engine::request_state::{Needed, RequestState};
use anyhow::Context as _;
use hbuiltins::plugincredential::{DRIVER_NAME, parse_declaration};
use hcore::diagnostic::{Hint, HintKind};
pub use hcore::events::CacheDisablePhase;
use hcore::events::{BuildEventKind, CacheSkipCause, CredentialWaitOutcome};
use hcore::hasync::StdCancellationToken;
use hmodel::htaddr::Addr;
use hplugin::credential::source::MaterialKindDecl;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// Where a credentialed cache stands for this engine.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CacheCredentialState {
    /// Nothing has needed the cache yet.
    NotBootstrapped,
    /// A first fetch is running.
    Fetching,
    /// The cache has material and is used like any other.
    Enabled,
    /// The cache is skipped for the rest of the run.
    Disabled {
        /// `acquire` (the credential could not be acquired), `kind` (its
        /// material does not fit the cache's scheme) or `refresh` (re-running
        /// its source on a lapse failed).
        phase: CacheDisablePhase,
        /// One line, never material.
        reason: String,
        /// The command that signs in again, as argv; empty when signing in
        /// would not help (`kind`).
        remedy: Vec<String>,
    },
}

/// Why a credentialed cache sat out a lookup or an operation. A skip is not a
/// failure of the cache: it never reaches the error breaker (D33).
///
/// The first three are decided at a target's pre-lock point, before any
/// client call; the last three by the client, on one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheSkipReason {
    /// The target is in the credential's closure set (D36).
    Closure,
    /// The credential's closure walk is running on this request (D36), or the
    /// lookup's wait for it, or for the fetch, ended with no answer.
    ClosurePending,
    /// The closure walk found a cycle, or could not finish: the cache is off
    /// for the request.
    ClosureFailed,
    /// The material lapsed and this engine keeps no sandbox to re-run its
    /// source in: the operation skips, and the next pre-lock point makes a
    /// first fetch.
    LapsedUnderLock,
    /// The refresh waited on another process's credential lock (a sign-in in
    /// progress) past its bound.
    CredentialBusy,
    /// The credential is disabled: its fetch or refresh failed, or its
    /// material does not fit the cache.
    Disabled,
}

impl CacheSkipReason {
    pub const ALL: [Self; 6] = [
        Self::Closure,
        Self::ClosurePending,
        Self::ClosureFailed,
        Self::LapsedUnderLock,
        Self::CredentialBusy,
        Self::Disabled,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Closure => "closure",
            Self::ClosurePending => "closure_pending",
            Self::ClosureFailed => "closure_failed",
            Self::LapsedUnderLock => "lapsed_under_lock",
            Self::CredentialBusy => "credential_busy",
            Self::Disabled => "disabled",
        }
    }
}

/// How many lookups and operations skipped one credentialed cache, by
/// reason, over the engine's life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CacheCredentialSkips {
    pub closure: u64,
    pub closure_pending: u64,
    pub closure_failed: u64,
    pub lapsed_under_lock: u64,
    pub credential_busy: u64,
    pub disabled: u64,
}

impl CacheCredentialSkips {
    pub fn get(&self, reason: CacheSkipReason) -> u64 {
        match reason {
            CacheSkipReason::Closure => self.closure,
            CacheSkipReason::ClosurePending => self.closure_pending,
            CacheSkipReason::ClosureFailed => self.closure_failed,
            CacheSkipReason::LapsedUnderLock => self.lapsed_under_lock,
            CacheSkipReason::CredentialBusy => self.credential_busy,
            CacheSkipReason::Disabled => self.disabled,
        }
    }
}

/// The error a cache client gets for an operation its credential made it
/// skip. Found in an error chain by [`is_credential_skip`], which keeps it
/// out of the breaker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheCredentialSkip {
    pub cache: String,
    pub credential: Addr,
    pub reason: CacheSkipReason,
}

impl std::fmt::Display for CacheCredentialSkip {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache {:?} skipped this operation: credential {} ",
            self.cache, self.credential
        )?;
        f.write_str(match self.reason {
            CacheSkipReason::Closure => "is needed to build this target",
            CacheSkipReason::ClosurePending => "was still working out what it needs",
            CacheSkipReason::ClosureFailed => "cannot be fetched in this request",
            CacheSkipReason::LapsedUnderLock => {
                "lapsed, and this process keeps no sandbox to re-run its source in"
            }
            CacheSkipReason::CredentialBusy => {
                "lapsed while another process held its lock (a sign-in in progress?)"
            }
            CacheSkipReason::Disabled => "is disabled for this cache",
        })
    }
}

impl std::error::Error for CacheCredentialSkip {}

/// What a command wants of the remote caches: which ones
/// [`Engine::fetch_cache_credentials`] turns on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheNeed {
    /// The caches with `read: true`.
    Read,
    /// The caches with `write: true`.
    Write,
}

/// A credentialed cache a command wanted and could not turn on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheOff {
    pub cache: String,
    pub credential: Addr,
    /// One line, never material: what happened to the credential.
    pub reason: String,
    /// The command that signs in, as argv; empty when that would not help.
    pub remedy: Vec<String>,
}

impl std::fmt::Display for CacheOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache {:?} is off: credential {} {}",
            self.cache, self.credential, self.reason
        )?;
        if !self.remedy.is_empty() {
            write!(f, "; to sign in, run `{}`", self.remedy.join(" "))?;
        }
        Ok(())
    }
}

impl CacheOff {
    /// Every one of `off`, on one line.
    pub fn list(off: &[Self]) -> String {
        off.iter()
            .map(Self::to_string)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Whether `e` is, anywhere in its chain, an operation a credentialed cache
/// skipped. An `io::Error` built around another error (object_store's
/// `BufWriter` reports a failed upload that way) hides it from `source()`, so
/// it is unwrapped by hand, as `is_auth_failure` does. A plugin backend's
/// failure carries the skip as its kind ([`FailureKind::Skip`]): the skip's
/// own type does not cross the seam.
///
/// [`FailureKind::Skip`]: hplugin::cache_backend::FailureKind::Skip
pub(crate) fn is_credential_skip(e: &anyhow::Error) -> bool {
    use hplugin::cache_backend::{BackendFailure, FailureKind};
    fn link(e: &(dyn std::error::Error + 'static)) -> bool {
        e.is::<CacheCredentialSkip>()
            || e.downcast_ref::<BackendFailure>()
                .is_some_and(|f| f.kind() == FailureKind::Skip)
            || e.downcast_ref::<std::io::Error>()
                .and_then(std::io::Error::get_ref)
                .is_some_and(|inner| {
                    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(inner);
                    while let Some(c) = cur {
                        if link(c) {
                            return true;
                        }
                        cur = c.source();
                    }
                    false
                })
    }
    e.chain().any(link)
}

/// `W`'s default (the engine's `lapse_lock_wait`, D-W19). The remote cache
/// client's whole refresh wait is bounded by it, the wait for a
/// [`REFRESH_CLI_MAX`] permit before it creates a flight included: well
/// under the cache's 60s metadata timeout, so a slow source, a full permit
/// pool or a sign-in waiting on a browser in another terminal costs one
/// skipped operation, not a timed-out one (D-W5).
///
/// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
/// Every other refresh (a target's, a helper socket's, a nested one) waits at
/// most `W`, and at most its source's `timeout`, while its flight waits on
/// another process's hold of the credential lock (D33). Either way the waiter
/// detaches: the flight runs on and publishes (D-W12).
pub(crate) const LAPSE_LOCK_WAIT: Duration = Duration::from_secs(20);

/// One credentialed cache's credential: its state and its current material.
/// Shared by the engine, which fetches, and the cache's client, which only
/// reads and refreshes in place (it never starts a first fetch, D11).
pub(crate) struct CacheCredentialCell {
    pub(super) cache: String,
    pub(super) credential: Addr,
    /// The material kinds the cache's backend accepts, in its order of
    /// preference (its declaration's `accepts`), resolved against the
    /// registered kinds.
    accepts: Accepts,
    /// `heph auth login <credential>`, for the warnings.
    remedy: String,
    state: parking_lot::Mutex<CellState>,
    /// Mirrors `state == Enabled`, for the per-request check.
    enabled: AtomicBool,
    material: parking_lot::RwLock<Option<Arc<Held>>>,
    /// Set by the first fetch that enabled the cache.
    refresh: parking_lot::Mutex<Option<Arc<CacheRefresh>>>,
    /// Set while the cell is disabled by a failed fetch or refresh.
    failure: parking_lot::Mutex<Option<Rearm>>,
    /// How many times a lapse handed the cache back (`unfetch`): part of
    /// the request's fetch memo key, so the request fetches again.
    unfetched: AtomicU64,
    /// One per [`CacheSkipReason`], in [`CacheSkipReason::ALL`]'s order.
    skips: [AtomicU64; CacheSkipReason::ALL.len()],
}

/// What a lapse refreshes through: the credential's own cell, the one every
/// run and helper holding the credential refreshes through too, so they share
/// one refresh in flight and one failure memory (R-I7, R-I13).
pub(crate) struct CacheRefresh {
    cell: Arc<CredentialCell>,
    /// The cell's refresher: the source the first fetch chose (D29).
    refresher: Arc<Refresher>,
    store: Arc<CredentialStore>,
    clock: Clock,
}

impl CacheRefresh {
    /// Refresh through `cell`, installing `refresher` as its refresher unless
    /// a holder installed one for the same source under the same
    /// `flight_key` ([`CellLive::refresher`]).
    ///
    /// [`CellLive::refresher`]: crate::engine::live_credential::CellLive::refresher
    pub(crate) fn new(
        cell: Arc<CredentialCell>,
        refresher: Refresher,
        flight_key: &str,
        store: CredentialStore,
        clock: Clock,
    ) -> Self {
        let source_index = refresher.source_index;
        let refresher = cell
            .live
            .refresher(move || refresher, source_index, flight_key);
        Self {
            cell,
            refresher,
            store: Arc::new(store),
            clock,
        }
    }
}

/// What lets a cell a failure disabled fetch again (D37). A kind mismatch
/// has none: nothing does.
#[derive(Clone)]
enum Rearm {
    /// The first fetch failed in a root request: another request fetches
    /// again once the material store changed. There is no entry of its own
    /// to watch: no source gave material.
    Acquire(Remembered),
    /// A refresh of the material under `key` failed. The credential's cell
    /// remembers that failure, not this one; a first fetch is made again
    /// once the cell forgot it: that key's own entry moved, or another
    /// holder's refresh under it succeeded (R-I7).
    Refresh {
        cell: Arc<CredentialCell>,
        store: Arc<CredentialStore>,
        key: String,
    },
}

/// The cell's state, and how many first fetches are running (one per
/// request at most, D34).
///
/// Lock order: `state`, then `material`, `refresh`, `failure`; then the
/// credential cell's own locks, never the other way.
struct CellState {
    state: CacheCredentialState,
    fetchers: usize,
    /// The current `Disabled` state went out as a
    /// [`BuildEventKind::RemoteCacheDisabled`] (D28): each turn-off is
    /// reported once, on whichever request takes it first.
    reported: bool,
}

impl std::fmt::Debug for CacheCredentialCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheCredentialCell")
            .field("cache", &self.cache)
            .field("credential", &self.credential)
            .field("state", &self.state.lock().state)
            .finish_non_exhaustive()
    }
}

impl CacheCredentialCell {
    pub(crate) fn new(cache: &str, credential: &Addr, accepts: Accepts) -> Arc<Self> {
        Arc::new(Self {
            cache: cache.to_owned(),
            credential: credential.clone(),
            accepts,
            remedy: format!("heph auth login {}", credential.format()),
            state: parking_lot::Mutex::new(CellState {
                state: CacheCredentialState::NotBootstrapped,
                fetchers: 0,
                reported: false,
            }),
            enabled: AtomicBool::new(false),
            material: parking_lot::RwLock::new(None),
            refresh: parking_lot::Mutex::new(None),
            failure: parking_lot::Mutex::new(None),
            unfetched: AtomicU64::new(0),
            skips: Default::default(),
        })
    }

    /// The cell for `def`, when it names a credential; `accepts` is what its
    /// backend declares, by kind name, and `kinds` every registered kind.
    /// Refused when an accepted kind is registered by no plugin: dropped, the
    /// cache would turn away every credential with a mismatch that names no
    /// cause.
    pub(crate) fn for_def<S: AsRef<str>>(
        def: &crate::engine::RemoteCacheDef,
        accepts: &[S],
        kinds: &[MaterialKindDecl],
    ) -> Result<Option<Arc<Self>>, UnregisteredCacheKind> {
        let Some(addr) = def.credential.as_ref() else {
            return Ok(None);
        };
        let accepts = Accepts::resolve(accepts, kinds);
        if let Some(kind) = accepts.unregistered() {
            return Err(UnregisteredCacheKind {
                cache: def.name.clone(),
                kind: kind.to_owned(),
            });
        }
        Ok(Some(Self::new(&def.name, addr, accepts)))
    }

    /// What the cache's backend accepts.
    pub(crate) fn accepts(&self) -> &Accepts {
        &self.accepts
    }

    /// `acquired`'s material, held, when it is a kind the cache's backend
    /// accepts (I14).
    fn admit(&self, acquired: &Acquired) -> Result<Held, KindMismatch> {
        fit_kind(&self.accepts, &acquired.material)?;
        Ok(Held::of(acquired))
    }

    /// The sign-in command, for an auth failure after the cache was enabled.
    pub(crate) fn remedy(&self) -> &str {
        &self.remedy
    }

    pub(crate) fn enabled(&self) -> bool {
        // Acquire pairs with the Release in `enable`: a reader that sees the
        // flag sees the material stored before it.
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn state(&self) -> CacheCredentialState {
        self.state.lock().state.clone()
    }

    /// The lookups and operations that skipped this cache, by reason.
    pub(crate) fn skips(&self) -> CacheCredentialSkips {
        let count = |reason: CacheSkipReason| self.skip_count(reason);
        CacheCredentialSkips {
            closure: count(CacheSkipReason::Closure),
            closure_pending: count(CacheSkipReason::ClosurePending),
            closure_failed: count(CacheSkipReason::ClosureFailed),
            lapsed_under_lock: count(CacheSkipReason::LapsedUnderLock),
            credential_busy: count(CacheSkipReason::CredentialBusy),
            disabled: count(CacheSkipReason::Disabled),
        }
    }

    /// How many lookups or operations skipped this cache for `reason`.
    pub(crate) fn skip_count(&self, reason: CacheSkipReason) -> u64 {
        self.skip_counter(reason).load(Ordering::Relaxed)
    }

    /// Count one skip.
    fn count_skip(&self, reason: CacheSkipReason) {
        self.skip_counter(reason).fetch_add(1, Ordering::Relaxed);
    }

    fn skip_counter(&self, reason: CacheSkipReason) -> &AtomicU64 {
        let [closure, pending, failed, lapsed, busy, disabled] = &self.skips;
        match reason {
            CacheSkipReason::Closure => closure,
            CacheSkipReason::ClosurePending => pending,
            CacheSkipReason::ClosureFailed => failed,
            CacheSkipReason::LapsedUnderLock => lapsed,
            CacheSkipReason::CredentialBusy => busy,
            CacheSkipReason::Disabled => disabled,
        }
    }

    /// Whether the cell is turned off: a failed fetch or a kind mismatch.
    fn is_disabled(&self) -> bool {
        matches!(
            self.state.lock().state,
            CacheCredentialState::Disabled { .. }
        )
    }

    /// Whether a lookup of root request `request` has a first fetch to make:
    /// the cell is not enabled, and not disabled by a failure this request
    /// cannot retry (D37). Read again under the state lock by `claim`.
    fn needs_fetch(&self, request: &str, home: &std::path::Path) -> bool {
        match self.state.lock().state {
            CacheCredentialState::NotBootstrapped | CacheCredentialState::Fetching => true,
            CacheCredentialState::Enabled => false,
            CacheCredentialState::Disabled { .. } => self.retryable(request, home),
        }
    }

    /// Whether the remembered failure lets `request` fetch again (D37): a
    /// failed first fetch, only in another root request and only once the
    /// material store changed; a failed refresh, once the credential's cell
    /// no longer remembers it (R-I7). No memory (a kind mismatch) never does.
    fn retryable(&self, request: &str, home: &std::path::Path) -> bool {
        // Cloned out: the checks stat a file and take the credential cell's
        // lock, neither under this one.
        let failure = self.failure.lock().clone();
        match failure {
            None => false,
            Some(Rearm::Acquire(f)) => {
                f.request.as_deref() != Some(request) && f.store != store_stamp(home)
            }
            Some(Rearm::Refresh { cell, store, key }) => !cell.live.remembers(&key, &store),
        }
    }

    /// An enabled cell holding a bearer that never lapses.
    #[cfg(test)]
    pub(crate) fn enabled_for_tests(cache: &str, credential: &Addr) -> Arc<Self> {
        let cell = Self::new(cache, credential, Accepts::http_for_tests());
        cell.enabled.store(true, Ordering::Release);
        cell.state.lock().state = CacheCredentialState::Enabled;
        *cell.material.write() = Some(Arc::new(Held {
            fitted: Arc::new(Material {
                fields: [("token".to_owned(), "T".to_owned())].into(),
                ..Material::default()
            }),
            expires_at: None,
            acquired_at: SystemTime::now(),
            key: "k".into(),
        }));
        cell
    }

    /// An enabled cell whose bearer has lapsed, with nothing to refresh it:
    /// each operation skips (`LapsedUnderLock`).
    #[cfg(test)]
    pub(crate) fn lapsed_for_tests(cache: &str, credential: &Addr) -> Arc<Self> {
        let cell = Self::enabled_for_tests(cache, credential);
        *cell.material.write() = Some(Arc::new(Held {
            fitted: Arc::new(Material::default()),
            expires_at: Some(1),
            acquired_at: SystemTime::UNIX_EPOCH,
            key: "k".into(),
        }));
        cell
    }

    /// The error of one skipped operation, as the client returns it.
    #[cfg(test)]
    pub(crate) fn skip_for_tests(&self, reason: CacheSkipReason) -> object_store::Error {
        self.skip(reason)
    }

    /// Count one skipped operation, and the error its client returns.
    fn skip(&self, reason: CacheSkipReason) -> object_store::Error {
        self.count_skip(reason);
        object_store::Error::Generic {
            store: "remote-cache",
            source: Box::new(CacheCredentialSkip {
                cache: self.cache.clone(),
                credential: self.credential.clone(),
                reason,
            }),
        }
    }

    /// Why an operation finds the cell not enabled.
    fn not_enabled(&self) -> CacheSkipReason {
        match self.state.lock().state {
            CacheCredentialState::Disabled { .. } => CacheSkipReason::Disabled,
            _ => CacheSkipReason::LapsedUnderLock,
        }
    }

    /// The current material, if it is still usable at `now`.
    fn usable(&self, now: SystemTime) -> Option<Arc<Material>> {
        self.material
            .read()
            .as_ref()
            .filter(|held| held.usable_at(now))
            .map(|held| Arc::clone(&held.fitted))
    }

    /// The material for one operation of the cache's client.
    ///
    /// Usable material is returned as it is. Lapsed material is refreshed in
    /// place, through the credential's own cell: the refresh every run and
    /// helper holding the credential shares (R-I13). An operation that finds
    /// one in flight waits for it and takes its material; a failure the cell
    /// remembers is this operation's answer with no source run (R-I7). The
    /// source the first fetch chose re-runs in the sandbox this engine kept
    /// for it, resolving nothing through the engine and taking no result
    /// lock (D11, D29). The operation skips the cache instead, never failing
    /// on it, when there is nothing to re-run in (`lapsed_under_lock`, and
    /// the next pre-lock point makes a first fetch), when the refresh has no
    /// material within `W` (`credential_busy`; it detaches and the flight
    /// publishes for a later operation), or when the refresh failed: that
    /// disables the cache until the cell forgets the failure (D37).
    pub(super) async fn material_for_op(&self) -> object_store::Result<Arc<Material>> {
        if let Some(client) = self.usable(SystemTime::now()) {
            return Ok(client);
        }
        if !self.enabled() {
            return Err(self.skip(self.not_enabled()));
        }
        let refresh = self.refresh.lock().clone();
        let held = self.material.read().clone();
        // A source that would resolve through the engine to re-run (a
        // target, a runner, credentials of its own) is never re-run here:
        // the operation may run while a frame holds its lock.
        let (Some(refresh), Some(held)) =
            (refresh.filter(|r| r.refresher.runs_without_engine()), held)
        else {
            self.unfetch();
            return Err(self.skip(CacheSkipReason::LapsedUnderLock));
        };
        let refreshed = refresh_shared(
            &refresh.cell,
            &refresh.refresher,
            &refresh.store,
            &refresh.clock,
            &held.key,
            &self.credential,
            held.expires_at,
        )
        .await;
        match refreshed {
            SharedRefresh::Acquired(acquired) => match self.admit(&acquired) {
                Ok(held) => {
                    let fitted = Arc::clone(&held.fitted);
                    // Only into a cell still enabled: one another operation
                    // disabled or handed back stays so.
                    let st = self.state.lock();
                    if st.state != CacheCredentialState::Enabled {
                        drop(st);
                        return Err(self.skip(self.not_enabled()));
                    }
                    *self.material.write() = Some(Arc::new(held));
                    Ok(fitted)
                }
                Err(mismatch) => {
                    self.disable_enabled(
                        CacheDisablePhase::Kind,
                        format!("does not fit the cache: {mismatch}"),
                        None,
                    );
                    Err(self.skip(CacheSkipReason::Disabled))
                }
            },
            SharedRefresh::CannotRefresh(why) => {
                tracing::debug!(
                    cache = %self.cache,
                    credential = %self.credential,
                    %why,
                    "cache credential lapsed and cannot be refreshed in place"
                );
                self.unfetch();
                Err(self.skip(CacheSkipReason::LapsedUnderLock))
            }
            SharedRefresh::Busy => Err(self.skip(CacheSkipReason::CredentialBusy)),
            // Not the source's answer (a stop, D30): the cache stays enabled
            // and the next operation tries again.
            SharedRefresh::Failed {
                remembered: false, ..
            } => Err(self.skip(CacheSkipReason::CredentialBusy)),
            SharedRefresh::Failed {
                message,
                remembered: true,
            } => {
                // The cache client has no request: what the process knows.
                let mut known = Scrub::default();
                known.extend_live(hplugin_runtime::logs::live_needles().as_deref());
                let line = reason_line(&message, &known);
                self.disable_enabled(
                    CacheDisablePhase::Refresh,
                    format!("could not be refreshed ({line})"),
                    Some(Rearm::Refresh {
                        cell: Arc::clone(&refresh.cell),
                        store: Arc::clone(&refresh.store),
                        key: held.key.clone(),
                    }),
                );
                Err(self.skip(CacheSkipReason::Disabled))
            }
        }
    }

    /// Back to `NotBootstrapped` from `Enabled`: the material lapsed and only
    /// a first fetch, at a pre-lock point, can replace it.
    fn unfetch(&self) {
        let mut st = self.state.lock();
        if st.state != CacheCredentialState::Enabled {
            return;
        }
        self.enabled.store(false, Ordering::Release);
        *self.material.write() = None;
        *self.refresh.lock() = None;
        self.unfetched.fetch_add(1, Ordering::Relaxed);
        st.state = CacheCredentialState::NotBootstrapped;
    }

    /// Disable an enabled cache whose refresh failed, or whose refreshed
    /// material does not fit it. A cell that is no
    /// longer enabled (another operation unfetched or disabled it first) is
    /// left as it is.
    fn disable_enabled(&self, phase: CacheDisablePhase, reason: String, failure: Option<Rearm>) {
        let mut st = self.state.lock();
        if st.state == CacheCredentialState::Enabled {
            self.disable_locked(&mut st, phase, reason, failure);
        }
    }

    /// Disable the cache for the rest of the run, with the one warning naming
    /// the sign-in command when signing in can help. `failure` is what lets a
    /// later root request fetch again (D37, see [`Self::retryable`]); `None`
    /// never does. The typed event goes out through
    /// [`Self::take_disable_report`].
    fn disable_locked(
        &self,
        st: &mut CellState,
        phase: CacheDisablePhase,
        reason: String,
        failure: Option<Rearm>,
    ) {
        let sign_in = if phase.sign_in_helps() {
            format!(" To sign in again, run `{}`", self.remedy)
        } else {
            String::new()
        };
        tracing::warn!(
            cache = %self.cache,
            credential = %self.credential,
            phase = phase.as_str(),
            "remote cache {:?}: credential {} {}; builds continue without it for the rest \
             of this run.{sign_in}",
            self.cache,
            self.credential,
            reason,
        );
        self.enabled.store(false, Ordering::Release);
        *self.material.write() = None;
        *self.refresh.lock() = None;
        *self.failure.lock() = failure;
        st.reported = false;
        st.state = CacheCredentialState::Disabled {
            phase,
            reason,
            remedy: if phase.sign_in_helps() {
                self.remedy_argv()
            } else {
                Vec::new()
            },
        };
    }

    /// `heph auth login <credential>`, as argv.
    pub(crate) fn remedy_argv(&self) -> Vec<String> {
        ["heph", "auth", "login"]
            .into_iter()
            .map(str::to_owned)
            .chain([self.credential.format()])
            .collect()
    }

    /// The [`BuildEventKind::RemoteCacheDisabled`] for the cell's current
    /// turn-off, the first time it is asked for; `None` when the cell is not
    /// disabled or that turn-off was reported already (D28).
    pub(crate) fn take_disable_report(&self) -> Option<BuildEventKind> {
        let mut st = self.state.lock();
        let CacheCredentialState::Disabled {
            phase,
            reason,
            remedy,
        } = &st.state
        else {
            return None;
        };
        let event = BuildEventKind::RemoteCacheDisabled {
            cache: self.cache.clone(),
            credential: self.credential.format(),
            phase: *phase,
            reason: reason.clone(),
            remedy: remedy.clone(),
        };
        (!std::mem::replace(&mut st.reported, true)).then_some(event)
    }

    /// The [`BuildEventKind::RemoteCacheSkips`] for this cache over the
    /// engine's life; `None` when it never skipped.
    pub(crate) fn skips_report(&self) -> Option<BuildEventKind> {
        let skips: std::collections::BTreeMap<String, u64> = CacheSkipReason::ALL
            .into_iter()
            .map(|reason| (reason.as_str().to_owned(), self.skip_count(reason)))
            .filter(|(_, n)| *n > 0)
            .collect();
        (!skips.is_empty()).then(|| BuildEventKind::RemoteCacheSkips {
            cache: self.cache.clone(),
            credential: self.credential.format(),
            skips,
        })
    }

    /// Join the first fetch for root request `request`: `None` once the cell
    /// is enabled, or disabled by a failure `request` may not retry (see
    /// [`Self::retryable`]). Several requests may each hold a claim, since a
    /// request never waits on another's fetch (D34); the first to settle
    /// wins, and the cell is `NotBootstrapped` again once every claim dropped
    /// unsettled.
    fn claim(self: &Arc<Self>, request: &str, home: &std::path::Path) -> Option<FetchClaim> {
        let mut st = self.state.lock();
        match st.state {
            CacheCredentialState::NotBootstrapped | CacheCredentialState::Fetching => {}
            CacheCredentialState::Enabled => return None,
            CacheCredentialState::Disabled { .. } => {
                if !self.retryable(request, home) {
                    return None;
                }
                *self.failure.lock() = None;
            }
        }
        st.state = CacheCredentialState::Fetching;
        st.fetchers += 1;
        Some(FetchClaim {
            cell: Arc::clone(self),
        })
    }
}

/// One request's share in a first fetch. Dropped unsettled (the fetch was
/// cancelled, or its future dropped) by the last holder, it puts the cell
/// back to `NotBootstrapped`, so the next lookup fetches afresh and nothing
/// is remembered as a failure (D30).
struct FetchClaim {
    cell: Arc<CacheCredentialCell>,
}

impl FetchClaim {
    /// Enable the cell unless another request settled it first. The
    /// material goes in before the flag: a reader that sees the cell enabled
    /// finds it.
    fn enable(self, held: Held, refresh: Option<Arc<CacheRefresh>>) {
        let cell = &self.cell;
        let mut st = cell.state.lock();
        if st.state != CacheCredentialState::Fetching {
            return;
        }
        *cell.material.write() = Some(Arc::new(held));
        *cell.refresh.lock() = refresh;
        st.state = CacheCredentialState::Enabled;
        cell.enabled.store(true, Ordering::Release);
    }

    /// Disable the cell unless another request settled it first.
    fn disable(self, phase: CacheDisablePhase, reason: String, failure: Option<Rearm>) {
        let mut st = self.cell.state.lock();
        if st.state == CacheCredentialState::Fetching {
            self.cell.disable_locked(&mut st, phase, reason, failure);
        }
    }

    /// Settle the cell on a first fetch's material: enabled when it is a
    /// kind the backend accepts, disabled for the run otherwise.
    fn settle(self, acquired: &Acquired, refresh: Option<Arc<CacheRefresh>>) {
        match self.cell.admit(acquired) {
            Ok(held) => self.enable(held, refresh),
            Err(mismatch) => self.disable(
                CacheDisablePhase::Kind,
                format!("does not fit the cache: {mismatch}"),
                None,
            ),
        }
    }
}

impl Drop for FetchClaim {
    fn drop(&mut self) {
        let mut st = self.cell.state.lock();
        st.fetchers = st.fetchers.saturating_sub(1);
        if st.fetchers == 0 && st.state == CacheCredentialState::Fetching {
            st.state = CacheCredentialState::NotBootstrapped;
        }
    }
}

/// Each cache credential's closure set on one root request (D36), keyed by
/// the credential: two caches sharing a credential share its walk.
#[derive(Default)]
pub(crate) struct CacheClosures(parking_lot::Mutex<HashMap<Addr, ClosureSlot>>);

enum ClosureSlot {
    /// The walk runs, in a task of its own. `joined` collects the targets a
    /// provider's executor built under it, which join the set when it ends.
    /// `ended` is dropped with the slot, when the walk records its outcome or
    /// is abandoned: that wakes every [`Verdict::Pending`] waiter.
    /// `released`: see [`Closure::released`].
    Walking {
        joined: Vec<Addr>,
        released: HashSet<Addr>,
        ended: tokio::sync::watch::Sender<()>,
    },
    Known(Arc<Closure>),
}

/// A walk's terminal outcome on one request.
struct Closure {
    /// Every target the credential's fetch can reach, and those built under
    /// the walk.
    members: parking_lot::Mutex<HashSet<Addr>>,
    /// The targets whose lookup skipped while the walk ran because waiting
    /// on it could deadlock (`closure_pending`), until their upload asks
    /// again ([`Engine::bootstrap_cache_credentials_for_upload`]).
    released: parking_lot::Mutex<HashSet<Addr>>,
    /// The walk found a cycle or could not finish: the cache is off for the
    /// request.
    failed: bool,
}

/// What a target's pre-lock point does about one cache credential.
#[derive(Debug)]
enum Verdict {
    /// Make (or wait for, within the request) the first fetch.
    Fetch,
    /// The walk runs: wait for `ended` (see [`Engine::wait_for_walk`]), then
    /// ask again. `start`: this lookup claimed the walk, the request's first,
    /// and spawns it.
    Pending {
        start: bool,
        ended: tokio::sync::watch::Receiver<()>,
    },
    Skip(CacheSkipReason),
}

impl CacheClosures {
    /// `marked`: the target is resolved under this credential's walk, i.e.
    /// built by a provider's executor during it. `may_wait`: false once the
    /// lookup has waited, so it never starts a walk or waits a second time;
    /// a walk still unknown then skips it.
    fn verdict(&self, target: &Addr, credential: &Addr, marked: bool, may_wait: bool) -> Verdict {
        let mut map = self.0.lock();
        match map.get_mut(credential) {
            // A frame left over from a walk that was cancelled: the next
            // unmarked lookup walks again.
            None if marked || !may_wait => Verdict::Skip(CacheSkipReason::ClosurePending),
            None => {
                // The only place a walk is claimed, under the map's lock: one
                // walk per request and credential at a time.
                let (ended, rx) = tokio::sync::watch::channel(());
                map.insert(
                    credential.clone(),
                    ClosureSlot::Walking {
                        joined: Vec::new(),
                        released: HashSet::new(),
                        ended,
                    },
                );
                Verdict::Pending {
                    start: true,
                    ended: rx,
                }
            }
            Some(ClosureSlot::Walking { joined, ended, .. }) => {
                // Built under the walk: the walk may be waiting on this very
                // frame, so it never waits (D36).
                if marked {
                    joined.push(target.clone());
                    return Verdict::Skip(CacheSkipReason::ClosurePending);
                }
                if !may_wait {
                    return Verdict::Skip(CacheSkipReason::ClosurePending);
                }
                // Subscribed under the lock that removes the slot: a walk that
                // ends after this wakes the receiver.
                Verdict::Pending {
                    start: false,
                    ended: ended.subscribe(),
                }
            }
            Some(ClosureSlot::Known(closure)) => {
                if closure.failed {
                    return Verdict::Skip(CacheSkipReason::ClosureFailed);
                }
                let mut members = closure.members.lock();
                if marked {
                    members.insert(target.clone());
                }
                if members.contains(target) {
                    Verdict::Skip(CacheSkipReason::Closure)
                } else {
                    Verdict::Fetch
                }
            }
        }
    }

    /// Record the walk's outcome, with the targets that joined while it ran,
    /// and wake its waiters.
    fn finish(&self, credential: &Addr, mut members: HashSet<Addr>, failed: bool) {
        let mut map = self.0.lock();
        let released = match map.remove(credential) {
            Some(ClosureSlot::Walking {
                joined, released, ..
            }) => {
                members.extend(joined);
                released
            }
            _ => HashSet::new(),
        };
        map.insert(
            credential.clone(),
            ClosureSlot::Known(Arc::new(Closure {
                members: parking_lot::Mutex::new(members),
                released: parking_lot::Mutex::new(released),
                failed,
            })),
        );
    }

    /// `target`'s lookup skipped while the walk ran, released from its wait
    /// (`closure_pending`): its upload asks again. Nothing to record once the
    /// walk was abandoned, which only a cancelled request does.
    fn release(&self, credential: &Addr, target: &Addr) {
        match self.0.lock().get_mut(credential) {
            Some(ClosureSlot::Walking { released, .. }) => {
                released.insert(target.clone());
            }
            // The walk ended between the release and here.
            Some(ClosureSlot::Known(closure)) => {
                closure.released.lock().insert(target.clone());
            }
            None => {}
        }
    }

    /// Whether `target` was released ([`Self::release`]), forgetting it: its
    /// upload asks once.
    fn take_released(&self, credential: &Addr, target: &Addr) -> bool {
        match self.0.lock().get_mut(credential) {
            Some(ClosureSlot::Walking { released, .. }) => released.remove(target),
            Some(ClosureSlot::Known(closure)) => closure.released.lock().remove(target),
            None => false,
        }
    }

    /// Forget a walk that did not finish (cancelled): the set is unknown and
    /// the next lookup walks again (D30). Its waiters wake and skip.
    fn abandon(&self, credential: &Addr) {
        let mut map = self.0.lock();
        if matches!(map.get(credential), Some(ClosureSlot::Walking { .. })) {
            map.remove(credential);
        }
    }

    /// The lookups holding the running walk's `ended`, i.e. waiting on it.
    fn waiters(&self, credential: &Addr) -> usize {
        match self.0.lock().get(credential) {
            Some(ClosureSlot::Walking { ended, .. }) => ended.receiver_count(),
            _ => 0,
        }
    }

    /// The closure set of `credential` on this request, sorted, once its walk
    /// finished; `None` while unknown. For tests.
    pub(crate) fn members(&self, credential: &Addr) -> Option<Vec<Addr>> {
        match self.0.lock().get(credential)? {
            ClosureSlot::Known(c) => {
                let mut v: Vec<Addr> = c.members.lock().iter().cloned().collect();
                v.sort_by_cached_key(Addr::format);
                Some(v)
            }
            ClosureSlot::Walking { .. } => None,
        }
    }
}

/// Puts a walk back to unknown unless it finished, waking its waiters. Made
/// before the walk's task is spawned and moved into it, so a task dropped
/// before its first poll (a runtime shutting down), cancelled or panicking
/// still lets its waiters go.
struct WalkGuard {
    data: Weak<crate::engine::request_state::RequestStateData>,
    credential: Addr,
    done: bool,
}

impl Drop for WalkGuard {
    fn drop(&mut self) {
        if !self.done
            && let Some(data) = self.data.upgrade()
        {
            data.cache_closures.abandon(&self.credential);
        }
    }
}

/// Why a lookup did not wait for a closure walk to the end
/// (`closure_pending`), for the skip's log line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NoWait {
    /// The target was built by a provider during the walk itself.
    UnderWalk,
    /// A provider asked for a target that needs this one.
    NeededByProvider,
    /// A target some provider needs is blocked by a lock, or by a credential
    /// fetch another request owns.
    NeededTargetBlocked,
    /// The walk was abandoned, its set unknown, or the fetch was.
    Abandoned,
    /// The request was cancelled.
    Cancelled,
}

impl NoWait {
    fn as_str(self) -> &'static str {
        match self {
            Self::UnderWalk => "built while the credential's closure was worked out",
            Self::NeededByProvider => "a provider is waiting for it",
            Self::NeededTargetBlocked => {
                "a target a provider is waiting for is blocked by a lock or another request's \
                 credential fetch"
            }
            Self::Abandoned => {
                "working out the credential's closure, or fetching it, was abandoned"
            }
            Self::Cancelled => "the run was cancelled",
        }
    }

    /// For the skip's event; `None` for a cancellation, which emits none.
    fn event(self) -> Option<CacheSkipCause> {
        match self {
            Self::UnderWalk => Some(CacheSkipCause::UnderWalk),
            Self::NeededByProvider => Some(CacheSkipCause::NeededByProvider),
            Self::NeededTargetBlocked => Some(CacheSkipCause::NeededTargetBlocked),
            Self::Abandoned => Some(CacheSkipCause::Abandoned),
            Self::Cancelled => None,
        }
    }
}

/// One lookup's wait for one credential (its closure walk, then its fetch)
/// as a `RemoteCacheCredentialWaitStart`/`End` pair. The start is emitted by
/// the first future that really waits, the end when this drops: a drop
/// before [`Self::end`] is the lookup dropped mid-wait, `cancelled`.
struct CredentialWait<'a> {
    rs: &'a RequestState,
    target: &'a Addr,
    credential: &'a Addr,
    /// Whether this wait is a lookup's: an upload's shows as its upload.
    announce: bool,
    /// The start was emitted, so the end is owed.
    open: bool,
    outcome: CredentialWaitOutcome,
}

impl<'a> CredentialWait<'a> {
    fn new(rs: &'a RequestState, target: &'a Addr, credential: &'a Addr, point: Point) -> Self {
        Self {
            rs,
            target,
            credential,
            announce: point == Point::PreLock && rs.has_listeners(),
            open: false,
            outcome: CredentialWaitOutcome::Cancelled,
        }
    }

    /// Await `fut`, announcing the wait unless `fut` is ready at once. That
    /// is asked of the future itself, by polling it once: no clock decides.
    async fn on<T>(&mut self, fut: impl Future<Output = T>) -> T {
        let mut fut = std::pin::pin!(fut);
        // Unconstrained: a task that used up its turn would otherwise see a
        // finished walk or fetch as a wait.
        let first = std::pin::pin!(tokio::task::unconstrained(fut.as_mut()));
        if let std::task::Poll::Ready(out) = futures::poll!(first) {
            return out;
        }
        if self.announce && !self.open {
            self.open = true;
            self.rs
                .emit(BuildEventKind::RemoteCacheCredentialWaitStart {
                    addr: self.target.format(),
                    credential: self.credential.format(),
                });
        }
        fut.await
    }

    fn end(mut self, outcome: CredentialWaitOutcome) {
        self.outcome = outcome;
    }
}

impl Drop for CredentialWait<'_> {
    fn drop(&mut self) {
        if self.open {
            self.rs.emit(BuildEventKind::RemoteCacheCredentialWaitEnd {
                addr: self.target.format(),
                credential: self.credential.format(),
                outcome: self.outcome,
            });
        }
    }
}

/// How a frame's wait for a closure walk ended.
#[derive(Debug, PartialEq, Eq)]
enum Waited {
    /// The walk ended: ask again.
    Ended,
    /// Skip the cache instead. `needed_by`: for
    /// [`NoWait::NeededByProvider`], the target the provider asked for.
    Released {
        cause: NoWait,
        needed_by: Option<Addr>,
    },
}

impl Waited {
    fn released(cause: NoWait) -> Self {
        Self::Released {
            cause,
            needed_by: None,
        }
    }

    fn needed_by(root: Addr) -> Self {
        Self::Released {
            cause: NoWait::NeededByProvider,
            needed_by: Some(root),
        }
    }
}

/// The targets a provider is waiting for that are blocked, right now, on
/// something no request's graph shows: a lock another request or process
/// holds, or a credential fetch another request owns. Engine-wide: while
/// there is one, no lookup waits on a closure walk ([`Engine::wait_for_walk`]).
#[derive(Debug)]
pub(crate) struct BlockedTargets(tokio::sync::watch::Sender<usize>);

impl Default for BlockedTargets {
    fn default() -> Self {
        Self(tokio::sync::watch::Sender::new(0))
    }
}

impl BlockedTargets {
    /// Count one blocked target until the guard drops.
    fn enter(&self) -> BlockedTarget<'_> {
        self.0.send_modify(|n| *n += 1);
        BlockedTarget(self)
    }

    /// Completes once a target is blocked, at once if one already is.
    async fn any(&self) {
        // Subscribed first, then read: a target blocked in between is seen.
        let mut count = self.0.subscribe();
        // `Err` is the sender gone, which `self` holds.
        if count.wait_for(|n| *n > 0).await.is_err() {
            std::future::pending::<()>().await;
        }
    }

    /// How many targets are blocked now.
    #[cfg(any(test, feature = "test-support"))]
    fn count(&self) -> usize {
        *self.0.borrow()
    }
}

/// One blocked target; see [`BlockedTargets::enter`].
struct BlockedTarget<'a>(&'a BlockedTargets);

impl Drop for BlockedTarget<'_> {
    fn drop(&mut self) {
        self.0.0.send_modify(|n| *n = n.saturating_sub(1));
    }
}

/// Where a target asks for its credentialed caches' first fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
    /// Its pre-lock point (D18), in its own frame: waits on a closure walk
    /// only under [`Engine::wait_for_walk`]'s rule, and counts its skips.
    PreLock,
    /// Its detached upload task, after the run: waits on the walk outright
    /// (see [`Engine::bootstrap_cache_credentials_for_upload`]).
    Upload,
}

/// Wait for a closure walk to end, from a task that is no frame (a target's
/// upload): `true` once it ended, `false` on cancellation. No clock: the
/// task holds nothing the walk can need (see
/// [`Engine::bootstrap_cache_credentials_for_upload`]).
async fn wait_for_walk_detached(
    ctoken: &StdCancellationToken,
    mut ended: tokio::sync::watch::Receiver<()>,
) -> bool {
    use hcore::hasync::Cancellable as _;
    tokio::select! {
        biased;
        () = ctoken.cancelled() => false,
        // Nothing is ever sent: `Err` is the slot dropped, the walk ended
        // (recorded, failed or abandoned).
        _ = ended.changed() => true,
    }
}

/// Wait for a closure walk to end (`ended`) from a target's frame, unless
/// the target is or comes to be `needed` by a provider, or `blocked`
/// completes. See [`Engine::wait_for_walk`] for why. No clock: a walk that
/// takes long is waited for as long as it takes.
async fn wait_for_walk_unless_needed(
    ctoken: &StdCancellationToken,
    mut ended: tokio::sync::watch::Receiver<()>,
    needed: Needed,
    blocked: impl Future<Output = ()>,
) -> Waited {
    use hcore::hasync::Cancellable as _;
    let mark = match needed {
        Needed::By(root) => return Waited::needed_by(root),
        Needed::NotYet(mark) => mark,
    };
    tokio::select! {
        biased;
        () = ctoken.cancelled() => Waited::released(NoWait::Cancelled),
        // Nothing is ever sent: `Err` is the slot dropped, the walk ended
        // (recorded, failed or abandoned).
        _ = ended.changed() => Waited::Ended,
        // The sender lives in the request's graph, so it is dropped unsent
        // only with the request.
        Ok(root) = mark => Waited::needed_by(root),
        () = blocked => Waited::released(NoWait::NeededTargetBlocked),
    }
}

/// How a first fetch ended when it settled no cache: it left each as it
/// found it (D30).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PutBack {
    /// A target it builds failed, `root` or what `root` needs: a failed
    /// target like any other, not a failed sign-in.
    TargetFailed { root: Culprit },
    /// It reached a target that waits on it: a [`CycleError`].
    Cycle,
    /// It was cancelled, or its work dropped. The request may live on: what
    /// was cancelled can be something the fetch shared.
    Abandoned,
}

impl std::fmt::Display for PutBack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetFailed { root } => {
                write!(f, "a target the cache credential needs failed: {root}")
            }
            Self::Cycle => f.write_str("the cache credential's fetch reached its requester"),
            Self::Abandoned => f.write_str("the cache credential's fetch was abandoned"),
        }
    }
}

impl std::error::Error for PutBack {}

/// Say that `target` skips `cells`, caches of one credential, at its pre-lock
/// point, and why, which the end-of-run summary only counts: one log line,
/// always at `debug` (it is a line per target), and one `RemoteCacheSkipped`
/// per cache. A skip the request's cancellation caused sends no event, nor
/// does one that holds for the whole run (`disabled`, `closure_failed`):
/// `RemoteCacheDisabled` says it once, and an event per target would be a
/// large part of a big run's log.
fn report_skip(
    rs: &RequestState,
    target: &Addr,
    cells: &[&Arc<CacheCredentialCell>],
    reason: CacheSkipReason,
    cause: Option<NoWait>,
    needed_by: Option<&Addr>,
) {
    let Some(credential) = cells.first().map(|c| &c.credential) else {
        return;
    };
    tracing::debug!(
        target_addr = %target,
        credential = %credential,
        reason = reason.as_str(),
        cause = cause.map(NoWait::as_str),
        needed_by = needed_by.map(tracing::field::display),
        "remote cache skipped for this target"
    );
    let run_wide = !matches!(
        reason,
        CacheSkipReason::Closure | CacheSkipReason::ClosurePending
    );
    if run_wide || cause == Some(NoWait::Cancelled) || !rs.has_listeners() {
        return;
    }
    for cell in cells {
        rs.emit(BuildEventKind::RemoteCacheSkipped {
            addr: target.format(),
            cache: cell.cache.clone(),
            credential: credential.format(),
            reason: reason.as_str().to_owned(),
            cause: cause.and_then(NoWait::event),
            needed_by: needed_by.map(Addr::format),
        });
    }
}

/// The walk found the credential among its own closure: a consumer of the
/// credential that its fetch reaches. Holds the rendered path.
struct ClosureCycle(String);

/// One edge of a closure walk: the target it reaches, and whether the
/// reaching side names it in a `${read://}` (T-Y: that hop is named as a
/// read).
struct ClosureEdge {
    to: Addr,
    read: bool,
}

/// `a → b → c`, a hop taken through a `${read://}` marked as one: each entry
/// is a target and whether it was reached by a read.
fn render_closure_path(path: &[(Addr, bool)]) -> String {
    path.iter()
        .map(|(addr, read)| {
            if *read {
                format!("{addr} (a ${{read://}})")
            } else {
                addr.format()
            }
        })
        .collect::<Vec<_>>()
        .join(" → ")
}

impl Engine {
    /// The pre-lock point of a target that missed locally (D18): make the
    /// first fetch of every credentialed cache that has not had one, so its
    /// lookup under the write lock can use it.
    ///
    /// `remote` is whether the target needs the remote cache at all: it looks
    /// in it, or it is about to run with a cold `remote = True` scratch
    /// ([`Self::wants_remote_scratch`]). One that does neither never fetches.
    ///
    /// The request's first such frame starts the credential's closure walk
    /// (D36), in a task of its own: the walk never runs in a target's frame,
    /// which it might come to wait on. A target in the closure set skips the
    /// cache, since the fetch may wait on it; one outside it waits for the
    /// request's one fetch, holding no lock. Another request's fetch is never
    /// waited on (D34): a request fetches on its own edges.
    ///
    /// While the walk runs, a target waits for it, unless a provider needs
    /// that target: the walk may be waiting on that provider, so it skips the
    /// cache (`closure_pending`) instead, as does a target built under the
    /// walk. See [`Self::wait_for_walk`]. Each skip is logged and sent as an
    /// event with the target and why ([`report_skip`]), and a lookup's wait,
    /// for the walk and the fetch, is one pair of events
    /// ([`CredentialWait`]).
    /// A skip there is for the lookup only: the target's upload asks again
    /// ([`Self::bootstrap_cache_credentials_for_upload`]).
    ///
    /// A credential that cannot be acquired never fails the target (I12): the
    /// failed fetch disables the cache with a warning naming the sign-in
    /// command, and is remembered: no later lookup in this root request
    /// fetches again, nor one in a later request until the material store
    /// changed (D37). A target the fetch builds and that fails is a failed
    /// target: the error is `target`'s, as a failed dependency's would be.
    pub(crate) async fn bootstrap_cache_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        remote: bool,
    ) -> anyhow::Result<()> {
        if remote {
            self.bootstrap_at(rs, target, Point::PreLock).await?;
        }
        Ok(())
    }

    /// Before a target's upload, in its detached upload task: for a target
    /// whose pre-lock lookup was released from a closure walk's wait and
    /// skipped (`closure_pending`), the first fetch of that credential's
    /// caches, so it still uploads once the walk is done (D36). Any other
    /// target's upload uses the cache as its lookup left it.
    ///
    /// The task waits for a running walk whatever any provider is building:
    /// it is no frame, so nothing the walk can reach waits on it. It is called
    /// before the task takes an upload slot or a read on the revision, so it
    /// holds no lock and no slot; the walk waits on no upload task, and the
    /// request's drain of background work comes only after its builds. The
    /// fetch it may make waits only on targets in the credential's closure;
    /// a member skips, as at its pre-lock point. This target's run is over,
    /// so even a fetch that reaches it (through the dependencies of a target
    /// a provider's executor built, which the walk does not see) finds its
    /// result done; the request's dependency graph refuses that edge as a
    /// cycle, and the fetch skips rather than fails ([`Self::first_fetch`]).
    /// The wait has no clock of its own: it ends with the walk or the
    /// request's cancellation, and the upload as a whole with its own
    /// deadline.
    ///
    /// Counts no skip of its own: the lookup counted its own, and an upload
    /// that still finds the cache off counts one per operation it skips.
    ///
    /// Fails nothing: the target has run and its result stays in the local
    /// cache. A target the fetch builds and that fails is one error in the
    /// log ([`Self::report_unuploaded`]), and the upload skips the cache.
    pub(crate) async fn bootstrap_cache_credentials_for_upload(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
    ) {
        if let Err(e) = self.bootstrap_at(rs, target, Point::Upload).await {
            tracing::debug!(target_addr = %target, error = %e, "cache credential not fetched for the upload");
        }
    }

    /// `root`, a target `credential` needs, failed when only an upload needed
    /// the credential: say so once per request, and put its record where
    /// `heph inspect failure` reads it.
    fn report_unuploaded(&self, rs: &RequestState, credential: &Addr, root: &Culprit) {
        // The command takes a target: for a source file, one it broke.
        let Some((shows, claim)) = rs.say_fetch_failure(root) else {
            return;
        };
        if let Some(claim) = claim {
            crate::engine::result::write_claim_for(rs, claim);
        }
        tracing::error!(
            cache = %self.caches_naming(&credential.format()).join(", "),
            credential = %credential,
            failed = %root,
            "nothing is uploaded to this remote cache: a target its credential needs failed; \
             `heph inspect failure {shows}` shows why"
        );
    }

    /// The names of the caches that name `credential`.
    fn caches_naming(&self, credential: &str) -> Vec<&str> {
        self.remote_caches
            .credential_cells()
            .filter(|c| c.credential.format() == credential)
            .map(|c| c.cache.as_str())
            .collect()
    }

    /// What the report of a target that failed under `credential`'s fetch
    /// adds: what needed it, and how to build without that.
    pub(crate) fn cache_fetch_hints(&self, credential: &str) -> [Hint; 2] {
        let caches = self.caches_naming(credential);
        let named: Vec<String> = caches.iter().map(|c| format!("`{c}`")).collect();
        let off: Vec<String> = caches
            .iter()
            .map(|c| format!("{c}: {{read: false, write: false}}"))
            .collect();
        let (cache, that) = match caches.as_slice() {
            [_] => ("cache", "that cache"),
            _ => ("caches", "those caches"),
        };
        [
            Hint::new(
                HintKind::Other,
                format!(
                    "built for {credential}, the credential of the remote {cache} {}",
                    named.join(", ")
                ),
            ),
            // The YAML is whole, to paste as it is.
            Hint::new(
                HintKind::Other,
                format!(
                    "to build without {that}, put `caches: {{{}}}` in nocache.hephconfig \
                     and run with HEPH_PROFILES=nocache",
                    off.join(", ")
                ),
            ),
        ]
    }

    /// Fails only at [`Point::PreLock`], for a failed target the fetch needs.
    async fn bootstrap_at(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        point: Point,
    ) -> anyhow::Result<()> {
        let count = point == Point::PreLock;
        let mut done: Vec<&Addr> = Vec::new();
        for cell in self.remote_caches.used_credential_cells() {
            let credential = &cell.credential;
            if done.contains(&credential) {
                continue;
            }
            let closures = &rs.data.cache_closures;
            // An upload asks only when its lookup was released from the walk:
            // any other skip (a lapse under the lock, a turned-off cache) is
            // the upload's too, as before.
            if point == Point::Upload && !closures.take_released(credential, target) {
                continue;
            }
            if !cell.needs_fetch(rs.request_id(), &self.home) {
                // Turned off: this target's lookup skips the cache, counted
                // for the end-of-run summary (D28).
                if count && cell.is_disabled() {
                    let reason = CacheSkipReason::Disabled;
                    cell.count_skip(reason);
                    report_skip(rs, target, &[cell], reason, None, None);
                }
                continue;
            }
            done.push(credential);
            let mut wait = CredentialWait::new(rs, target, credential, point);
            let marked = rs.under_closure_walk(credential);
            let mut verdict = closures.verdict(target, credential, marked, true);
            // Why a `closure_pending` skip did not wait, for its log line.
            let mut cause = NoWait::UnderWalk;
            let mut needed_by = None;
            if let Verdict::Pending { start, ended } = verdict {
                if start {
                    self.spawn_closure_walk(rs, credential);
                }
                tracing::debug!(target_addr = %target, credential = %credential, ?point, "waiting for the cache credential's closure walk");
                let waited = match point {
                    Point::PreLock => wait.on(self.wait_for_walk(rs, target, ended)).await,
                    Point::Upload if wait_for_walk_detached(rs.ctoken(), ended).await => {
                        Waited::Ended
                    }
                    Point::Upload => Waited::released(NoWait::Cancelled),
                };
                verdict = match waited {
                    Waited::Ended => {
                        cause = NoWait::Abandoned;
                        // Asked once more, never to wait again: a walk still
                        // unknown (abandoned) skips.
                        closures.verdict(target, credential, marked, false)
                    }
                    Waited::Released {
                        cause: released,
                        needed_by: root,
                    } => {
                        cause = released;
                        needed_by = root;
                        if point == Point::PreLock {
                            closures.release(credential, target);
                        }
                        Verdict::Skip(CacheSkipReason::ClosurePending)
                    }
                };
            }
            match verdict {
                Verdict::Skip(reason) => {
                    let pending = reason == CacheSkipReason::ClosurePending;
                    // The walk or its wait was cut short by the request's
                    // cancellation, whichever of the two noticed first.
                    if hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) {
                        cause = NoWait::Cancelled;
                    }
                    let skipped = if count {
                        self.count_skips(rs, credential, reason)
                    } else {
                        Vec::new()
                    };
                    wait.end(match pending {
                        // Any other reason is the finished walk's answer.
                        false => CredentialWaitOutcome::Answered,
                        true if cause == NoWait::Cancelled => CredentialWaitOutcome::Cancelled,
                        // Another request settled every cache meanwhile.
                        true if skipped.is_empty() => CredentialWaitOutcome::Answered,
                        true => CredentialWaitOutcome::Released,
                    });
                    if !skipped.is_empty() {
                        if pending && marked {
                            // Under the walk: some provider asked for it, or
                            // for a target that needs it.
                            needed_by = match rs.listen_needed(target) {
                                Needed::By(root) => Some(root),
                                Needed::NotYet(_) => None,
                            };
                        }
                        report_skip(
                            rs,
                            target,
                            &skipped,
                            reason,
                            pending.then_some(cause),
                            needed_by.as_ref(),
                        );
                    }
                }
                // `may_wait: false` never answers this.
                Verdict::Pending { .. } => {
                    if count {
                        self.count_skips(rs, credential, CacheSkipReason::ClosurePending);
                    }
                }
                Verdict::Fetch => {
                    // The edge target → credential, the one a waiter on the
                    // request's fetch would otherwise not have: a target the
                    // walk missed that the fetch reaches is a cycle here, and
                    // skips rather than waits on itself.
                    if rs.track_dep(credential).is_err() {
                        wait.end(CredentialWaitOutcome::Answered);
                        if count {
                            let reason = CacheSkipReason::Closure;
                            let skipped = self.count_skips(rs, credential, reason);
                            report_skip(rs, target, &skipped, reason, None, None);
                        }
                        continue;
                    }
                    let put_back = wait.on(self.fetch_once(rs, credential)).await;
                    if let Some(PutBack::TargetFailed { root }) = put_back {
                        wait.end(CredentialWaitOutcome::Answered);
                        if point == Point::PreLock {
                            return Err(UpstreamFailed { root }.into());
                        }
                        self.report_unuploaded(rs, credential, &root);
                        continue;
                    }
                    let cancelled = hcore::hasync::Cancellable::is_cancelled(rs.ctoken());
                    let (reason, cause) = match put_back {
                        // Skipped as a member of the closure set would be.
                        Some(PutBack::Cycle) => (CacheSkipReason::Closure, None),
                        _ => (CacheSkipReason::ClosurePending, Some(NoWait::Abandoned)),
                    };
                    let (mut off, mut left) = (Vec::new(), Vec::new());
                    for cell in self.remote_caches.credential_cells() {
                        if cell.credential != *credential {
                            continue;
                        }
                        if cell.is_disabled() {
                            // The fetch turned the cache off: this target's
                            // lookup skips it too, as every later one does
                            // above.
                            if count {
                                cell.count_skip(CacheSkipReason::Disabled);
                                off.push(cell);
                            }
                        } else if put_back.is_some() && !cancelled && !cell.enabled() {
                            // An upload counts a cycle only: nothing else
                            // says that its fetch reached its own target.
                            if count || put_back == Some(PutBack::Cycle) {
                                cell.count_skip(reason);
                            }
                            if count {
                                left.push(cell);
                            }
                        }
                    }
                    wait.end(if cancelled {
                        CredentialWaitOutcome::Cancelled
                    } else if put_back == Some(PutBack::Abandoned) && !left.is_empty() {
                        CredentialWaitOutcome::Released
                    } else {
                        CredentialWaitOutcome::Answered
                    });
                    report_skip(rs, target, &off, CacheSkipReason::Disabled, None, None);
                    report_skip(rs, target, &left, reason, cause, None);
                }
            }
        }
        Ok(())
    }

    /// Join the request's one first fetch of `credential`, until a lapse hands
    /// a cache back (D33): then the request fetches again.
    ///
    /// A fetch settles its caches itself (`None`); `Some` is one that settled
    /// none, and everyone who shared it goes on without them. The memo's own
    /// error (the fetch's task is gone) is one more way to abandon it.
    async fn fetch_once(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
    ) -> Option<PutBack> {
        let unfetched: u64 = self
            .remote_caches
            .credential_cells()
            .filter(|c| c.credential == *credential)
            .map(|c| c.unfetched.load(Ordering::Relaxed))
            .sum();
        rs.data
            .mem_cache_fetch
            .once(
                format!("{credential}#{unfetched}"),
                enclose::enclose!((self => engine, rs, credential.clone() => credential) move || async move {
                    engine
                        .first_fetch(&rs, &credential)
                        .await
                        .map_err(anyhow::Error::new)
                }),
            )
            .await
            .err()
            .map(|e| {
                tracing::debug!(credential = %credential, error = %e, "cache credential fetch settled nothing");
                hcore::hmemoizer::find::<PutBack>(&e)
                    .cloned()
                    .unwrap_or(PutBack::Abandoned)
            })
    }

    /// Turn on every credentialed cache configured for `need`, for a command
    /// that uses the caches itself instead of running a target (`heph tool
    /// scratch push`): no target's pre-lock point fetches for it. Returns the
    /// caches that stay off, and why; the caller decides whether that is an
    /// error. A target a credential needs and that fails is one: that
    /// target's failure, recorded for the report.
    ///
    /// `rs` is the command's root request. No closure walk is needed first
    /// (D36): no target asks here, so there is none the fetch could come back
    /// to and wait on. Never call it from a target's frame, which needs
    /// [`Self::bootstrap_cache_credentials`]'s rules. A target the fetch
    /// builds follows them, and skips the cache as a member of the closure.
    ///
    /// Within a request a failed fetch is remembered, not made again (D37),
    /// so calling this once per item of a list is cheap, and picks up a cache
    /// a lapse handed back in between.
    pub async fn fetch_cache_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        need: CacheNeed,
    ) -> anyhow::Result<Vec<CacheOff>> {
        let mut fetched: HashMap<&Addr, Option<PutBack>> = HashMap::new();
        let mut off = Vec::new();
        for cell in self.remote_caches.credential_cells_for(need) {
            if cell.needs_fetch(rs.request_id(), &self.home)
                && !fetched.contains_key(&cell.credential)
            {
                let put_back = self.fetch_once(rs, &cell.credential).await;
                if hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) {
                    return Err(hplugin::error::CancelledError.into());
                }
                if let Some(PutBack::TargetFailed { root }) = put_back {
                    let e = UpstreamFailed { root }.into();
                    return Err(crate::engine::result::surface_top(true, rs, e));
                }
                fetched.insert(&cell.credential, put_back);
            }
            if cell.enabled() {
                continue;
            }
            let (reason, remedy) = match cell.state() {
                CacheCredentialState::Disabled { reason, remedy, .. } => (reason, remedy),
                _ => {
                    let reason = match fetched.get(&cell.credential) {
                        Some(Some(PutBack::Cycle)) => "is needed to fetch itself",
                        _ => "was not fetched; run the command again",
                    };
                    (reason.to_owned(), Vec::new())
                }
            };
            off.push(CacheOff {
                cache: cell.cache.clone(),
                credential: cell.credential.clone(),
                reason,
                remedy,
            });
        }
        Ok(off)
    }

    /// Count a skip on every cache of `credential` that is not enabled: a
    /// cache enabled meanwhile is used, not skipped. Returns the ones that
    /// skip for `reason`: without those turned off already, which would sit
    /// this lookup out whatever it is.
    fn count_skips(
        &self,
        rs: &RequestState,
        credential: &Addr,
        reason: CacheSkipReason,
    ) -> Vec<&Arc<CacheCredentialCell>> {
        let mut skipped = Vec::new();
        for cell in self.remote_caches.credential_cells() {
            if cell.credential == *credential && !cell.enabled() {
                cell.count_skip(reason);
                if cell.needs_fetch(rs.request_id(), &self.home) {
                    skipped.push(cell);
                }
            }
        }
        skipped
    }

    /// Whether any remote cache names a credential: without one no closure
    /// walk ever runs, and nothing records what providers need.
    pub(crate) fn has_credentialed_cache(&self) -> bool {
        self.remote_caches.credential_cells().next().is_some()
    }

    /// The first fetch of `credential` on this request, settling every cache
    /// that names it. A failure is remembered against this request and the
    /// store as it stands (D37). `Err` when it settled none, and why.
    async fn first_fetch(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
    ) -> Result<(), PutBack> {
        let request = rs.request_id();
        let claims: Vec<FetchClaim> = self
            .remote_caches
            .credential_cells()
            .filter(|c| c.credential == *credential)
            .filter_map(|c| c.claim(request, &self.home))
            .collect();
        if claims.is_empty() {
            return Ok(());
        }
        // Under the fetch's scope (D30): the tools it builds report as the
        // fetch's work, on the requester's stream and cancel token.
        let fetch = rs.for_cache_fetch(credential);
        let fetched = self
            .acquire_credential(&fetch, credential, &Chain::root())
            .await;
        // What a lapse re-runs, installed with the material (D29), in the
        // credential's own cell: the one a run or helper holding the
        // credential refreshes through, the root chain's.
        let refresh = match &fetched {
            Ok(acquired) => self.refresher(acquired).map(|r| {
                Arc::new(CacheRefresh::new(
                    self.credential_cache
                        .cell(&credential.format(), Chain::root().keys()),
                    r,
                    &acquired.flight_key,
                    CredentialStore::new(&self.home),
                    Clock::new(Arc::clone(&self.wall_clock)),
                ))
            }),
            Err(_) => None,
        };
        // Nothing to settle: returning drops the claims, which puts the cells
        // back, and nothing is remembered as a failure.
        if let Err(e) = &fetched {
            // Cancelled (D30).
            if hplugin::error::is_cancelled(e)
                || hcore::hasync::Cancellable::is_cancelled(rs.ctoken())
            {
                return Err(PutBack::Abandoned);
            }
            // The fetch reached a target that waits on it: a requester is in
            // the credential's closure after all, reached through the
            // dependencies of a target a provider's executor built, which the
            // walk does not see. Not the credential's failure: the lookup (or
            // upload) skips as a member of the set would.
            if hcore::hmemoizer::find::<CycleError>(e).is_some() {
                tracing::debug!(credential = %credential, error = %e, "cache credential fetch reached its requester");
                return Err(PutBack::Cycle);
            }
            // A target the fetch builds failed: the user's broken target, not
            // a sign-in to make again, so no cache is turned off for it.
            if let Some(root) = crate::engine::result::failed_target(&fetch, credential, e) {
                return Err(PutBack::TargetFailed { root });
            }
        }
        for claim in claims {
            match &fetched {
                Ok(acquired) => claim.settle(acquired, refresh.clone()),
                Err(e) => {
                    let why = hcore::hmemoizer::chain_message(e);
                    let line = reason_line(&why, &rs.data.known_scrub());
                    claim.disable(
                        CacheDisablePhase::Acquire,
                        format!("could not be acquired ({line})"),
                        Some(Rearm::Acquire(Remembered {
                            request: Some(request.clone()),
                            store: store_stamp(&self.home),
                        })),
                    );
                }
            }
        }
        self.report_cache_disables(rs);
        Ok(())
    }

    /// Emit each credentialed cache's turn-off not reported yet on `rs`'s
    /// event stream (D28): a fetch's right after it settles, a refresh's
    /// (made inside the cache client, with no request) at the end of the
    /// next batch.
    pub(crate) fn report_cache_disables(&self, rs: &RequestState) {
        for cell in self.remote_caches.credential_cells() {
            if let Some(event) = cell.take_disable_report() {
                rs.emit(event);
            }
        }
    }

    /// The end of a batch: the turn-offs not reported yet, then each
    /// credentialed cache's skips by reason, for the end-of-run summary
    /// (D28, D36).
    pub(crate) fn report_cache_credentials(&self, rs: &RequestState) {
        self.report_cache_disables(rs);
        for cell in self.remote_caches.credential_cells() {
            if let Some(event) = cell.skips_report() {
                rs.emit(event);
            }
        }
    }

    /// Start `credential`'s closure walk on this request, in a task no frame
    /// awaits (D36): a frame that ran it inline could be what the walk waits
    /// on, through a provider's executor. Called only by the lookup that
    /// claimed the walk ([`Verdict::Pending`] `start`), so one task per
    /// request and credential at a time.
    ///
    /// The task ends with the request: it is cancelled with the request's
    /// token, and holds the engine and the request only one step at a time
    /// (weakly between steps), so a request whose every frame is gone stops it
    /// at its next step.
    fn spawn_closure_walk(self: &Arc<Self>, rs: &Arc<RequestState>, credential: &Addr) {
        let wrs = rs.for_closure_walk(credential);
        let guard = WalkGuard {
            data: wrs.data().clone(),
            credential: credential.clone(),
            done: false,
        };
        let engine = Arc::downgrade(self);
        let ctoken = rs.ctoken().clone();
        let credential = credential.clone();
        // Detached on purpose: waiters wait on the slot's `ended`, never on
        // this handle.
        drop(self.runtime.spawn(async move {
            use hcore::hasync::Cancellable as _;
            // The whole guard into the task, not just the field it sets.
            let mut guard = guard;
            let walked = tokio::select! {
                biased;
                // The guard drops: abandoned, waiters wake (D30).
                () = ctoken.cancelled() => return,
                walked = Self::walk_closure(&engine, &wrs, &credential) => walked,
            };
            let (Some(engine), Some(rs)) = (engine.upgrade(), wrs.upgrade()) else {
                return;
            };
            guard.done = engine.record_walk(&rs, &credential, walked);
        }));
    }

    /// Wait for a closure walk to end (`ended`), unless a provider needs
    /// `target`: then skip the cache instead (`closure_pending`), at once or
    /// as soon as it comes to be needed.
    ///
    /// There is no clock: the frame waits for as long as the walk takes. A
    /// slow walk (a large package to evaluate, a provider's `get` doing
    /// network work) costs that time, and every waiter then reads the remote
    /// cache instead of rebuilding what it could have downloaded.
    ///
    /// Why this cannot deadlock within one request. A deadlock needs a chain
    /// of waits from the walk back to this frame.
    ///
    /// What the waiting frame holds. It is a target at its pre-lock point
    /// (D18): no write lock, no resource slot, no upload permit. It holds its
    /// own in-flight result and riding reads on its dependencies. Only
    /// another target's result waits on the first; only a writer of one of
    /// those dependencies waits on the second, and a writer is a target's
    /// run. So whatever waits on this frame is a target being built.
    ///
    /// What the walk can wait on. It runs in a task of its own and calls
    /// only `get_spec` and `get_def` (a provider's `get`, a driver's `parse`,
    /// and the spec reads of scratch and credential references). It takes no
    /// lock and no slot. A driver's `parse` is handed no executor
    /// (`ParseRequest`), nor is its `run`. Every memoized step runs in a task
    /// of its own, so no frame's await order can hold one back. The one way
    /// from a spec or a def to any target's run is a provider asking for a
    /// build through its executor (`ProviderExecutor::result`): a provider's
    /// `get` or `list` building a target first.
    ///
    /// So every chain from the walk to this frame is walk → provider `get` →
    /// executor build of some R → … → this frame → walk. The executor records
    /// R as a root in the request's dependency graph before it builds it, and
    /// each target on the way from R records its edge to the next before it
    /// waits on it (`track_dep`; a build from a speculative state, which
    /// records no edge, records the next one as a root of its own). So by the
    /// time the chain closes on this frame, `target` is reachable from a root
    /// in that graph, whatever order the roots and edges came in. The frame
    /// asks for exactly that, and subscribes to it, in one step under the
    /// graph's lock ([`RequestState::listen_needed`]): it does not wait if
    /// `target` is reachable already, and leaves the moment it becomes so.
    /// A provider build that never reaches `target` does not end the wait:
    /// no chain through it can end here. A target built under the walk itself
    /// never gets here (it is marked, and skips).
    ///
    /// Across requests that share this engine or its home, a chain can also
    /// leave one request's graph and go on in another's. It can do so in two
    /// ways. A target waits on a result lock to write a revision: the reads it
    /// waits for can be held by a target above a frame waiting here, one that
    /// is already executing, with reads on its own dependencies, while the
    /// frame builds one of its runtime dependencies. Or a target waits on a
    /// credential fetch another request owns (a producer flight, or the
    /// credential's lock), which runs a target whose dependencies may wait
    /// here. Two requests, each with a walk whose provider needs a target
    /// blocked by the other's waiting frame, would wait on each other.
    ///
    /// A deferred value (`${read://…}`) is shared between requests too, and
    /// carries no chain. Each request resolves the producer on its own graph
    /// first; the engine's shared cell then only reads that result's bytes
    /// ([`Self::deferred_values`]), so joining it waits on no target.
    ///
    /// Such a target says so ([`Self::announce_if_blocked`]): when it has to
    /// wait and a provider needs it, or comes to need it, it counts as
    /// blocked, for as long as it waits. While any target of this engine is
    /// blocked, no frame of this engine waits here: those that wait leave,
    /// and none starts (`blocked` below). A cycle between requests needs a
    /// needed target blocked in each of them, so in each process on the
    /// cycle that process's frames let go, and the cycle opens. The rule is
    /// wider than it must be, as nothing says which frame holds the lock:
    /// frames with no part in it skip the cache too. A lock that is free, a
    /// blocked target no provider needs, and a fetch of the same request
    /// (whose edges the graph has) release nothing.
    ///
    /// What does not count as a build, and need not. A plugin whose provider
    /// `get` waits on a lock its own driver holds through a run makes the
    /// walk as slow as that run. That run waits on no frame (a driver is
    /// handed no executor), so it ends, and the walk with it. The wait also
    /// ends when the request is cancelled, and wakes when the walk ends in
    /// any way: recorded, failed (a cycle, an unresolvable tool), cancelled,
    /// or its task dropped or panicking ([`WalkGuard`]).
    async fn wait_for_walk(
        &self,
        rs: &RequestState,
        target: &Addr,
        ended: tokio::sync::watch::Receiver<()>,
    ) -> Waited {
        let blocked = self.blocked_targets.any();
        wait_for_walk_unless_needed(rs.ctoken(), ended, rs.listen_needed(target), blocked).await
    }

    /// Await `fut`, a wait of `addr` on something no request's graph shows (a
    /// result lock, a credential fetch another request owns). While it waits
    /// and a provider needs `addr`, no lookup of this engine waits on a
    /// closure walk: one of them may be what holds `fut` up (see
    /// [`Self::wait_for_walk`]).
    ///
    /// A `fut` that is ready at once announces nothing. That is asked of the
    /// future itself, by polling it once, so no clock decides what counts as
    /// blocked. With no credentialed cache, nothing waits on a walk and this
    /// is `fut` alone.
    pub(crate) async fn announce_if_blocked<T>(
        &self,
        rs: &RequestState,
        addr: &Addr,
        fut: impl Future<Output = T>,
    ) -> T {
        if !self.has_credentialed_cache() {
            return fut.await;
        }
        let mut fut = std::pin::pin!(fut);
        // Unconstrained: a task that used up its turn would otherwise see a
        // free in-memory lock as a wait.
        let first = std::pin::pin!(tokio::task::unconstrained(fut.as_mut()));
        if let std::task::Poll::Ready(out) = futures::poll!(first) {
            return out;
        }
        // A hash-only request is a nested one, with a graph of its own: what
        // waits on it is recorded in its parent's, out of sight here.
        if !rs.hash_only()
            && let Needed::NotYet(mark) = rs.listen_needed(addr)
        {
            tokio::select! {
                biased;
                out = &mut fut => return out,
                Ok(_root) = mark => {}
            }
        }
        let _blocked = self.blocked_targets.enter();
        fut.await
    }

    /// How many targets a provider needs are blocked out of its request's
    /// sight right now, on this engine.
    #[cfg(any(test, feature = "test-support"))]
    pub fn blocked_targets_for_test(&self) -> usize {
        self.blocked_targets.count()
    }

    /// Record a walk's outcome on this request. A cycle or a failure turns
    /// the cache off for the request, reported once; a cancelled walk records
    /// nothing and returns `false`.
    fn record_walk(
        &self,
        rs: &Arc<RequestState>,
        credential: &Addr,
        walked: anyhow::Result<Result<HashSet<Addr>, ClosureCycle>>,
    ) -> bool {
        let closures = &rs.data.cache_closures;
        let caches: Vec<&str> = self
            .remote_caches
            .credential_cells()
            .filter(|c| c.credential == *credential)
            .map(|c| c.cache.as_str())
            .collect();
        match walked {
            Ok(Ok(members)) => closures.finish(credential, members, false),
            Ok(Err(ClosureCycle(path))) => {
                tracing::warn!(
                    credential = %credential,
                    caches = ?caches,
                    "remote cache {caches:?}: credential {credential} is needed to fetch \
                     itself ({path}); builds continue without the cache for this run"
                );
                closures.finish(credential, HashSet::new(), true);
                emit_closure_disabled(
                    rs,
                    &caches,
                    credential,
                    format!("is needed to fetch itself ({path})"),
                );
            }
            Err(e)
                if hplugin::error::is_cancelled(&e)
                    || hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) =>
            {
                return false;
            }
            Err(e) => {
                let why = hcore::hmemoizer::chain_message(&e);
                let line = reason_line(&why, &rs.data.known_scrub());
                tracing::warn!(
                    credential = %credential,
                    caches = ?caches,
                    "remote cache {caches:?}: credential {credential}'s tools could not be \
                     resolved ({line}); builds continue without the cache for this run"
                );
                closures.finish(credential, HashSet::new(), true);
                emit_closure_disabled(
                    rs,
                    &caches,
                    credential,
                    format!("needs tools that could not be resolved ({line})"),
                );
            }
        }
        true
    }

    /// The targets `credential`'s fetch can reach (D36): over every source,
    /// winning or not, each source's tools, runner, target and nested
    /// credentials, and every input of those targets, transitively. Finding
    /// `credential` itself in there is a cycle: some target or source on the
    /// way consumes it.
    ///
    /// Reads specs and defs only, under a state with no parent (no edge from
    /// the target that started it) marked with the walk, so a target a
    /// provider's executor builds meanwhile joins the set. Holds the engine
    /// and the request for one step at a time; either gone ends the walk as
    /// cancelled.
    async fn walk_closure(
        engine: &Weak<Self>,
        wrs: &crate::engine::request_state::WeakRequestState,
        credential: &Addr,
    ) -> anyhow::Result<Result<HashSet<Addr>, ClosureCycle>> {
        // Each member's predecessor on the first path found, and whether it
        // was reached by a read, for the report.
        let mut via: HashMap<Addr, (Addr, bool)> = HashMap::new();
        let mut members: HashSet<Addr> = HashSet::new();
        let mut queue: VecDeque<Addr> = VecDeque::from([credential.clone()]);
        let path_to = |via: &HashMap<Addr, (Addr, bool)>, at: &Addr| {
            let mut path = Vec::new();
            let mut at = at.clone();
            loop {
                match via.get(&at) {
                    Some((prev, read)) => {
                        path.push((at, *read));
                        at = prev.clone();
                    }
                    None => {
                        path.push((at, false));
                        break;
                    }
                }
            }
            path.reverse();
            path
        };
        while let Some(node) = queue.pop_front() {
            let (Some(engine), Some(rs)) = (engine.upgrade(), wrs.upgrade()) else {
                return Err(anyhow::Error::new(hplugin::error::CancelledError));
            };
            let edges = engine.closure_edges(&rs, &node).await.with_context(|| {
                let path = render_closure_path(&path_to(&via, &node));
                format!("credential {credential} reaches {node} ({path})")
            })?;
            for ClosureEdge { to, read } in edges {
                if to == *credential {
                    let mut path = path_to(&via, &node);
                    path.push((to, read));
                    return Ok(Err(ClosureCycle(render_closure_path(&path))));
                }
                if members.insert(to.clone()) {
                    via.insert(to.clone(), (node.clone(), read));
                    queue.push_back(to);
                }
            }
        }
        Ok(Ok(members))
    }

    /// One node's edges in a closure walk, in declaration order.
    async fn closure_edges(
        self: &Arc<Self>,
        wrs: &Arc<RequestState>,
        node: &Addr,
    ) -> anyhow::Result<Vec<ClosureEdge>> {
        let spec = Arc::clone(self).get_spec(wrs.clone(), node).await?;
        if spec.driver != DRIVER_NAME {
            let def = Arc::clone(self).get_def(wrs.clone(), node).await?;
            return Ok(def
                .target_def
                .inputs
                .iter()
                .map(|i| ClosureEdge {
                    to: i.r#ref.r#ref.clone(),
                    read: matches!(i.origin, InputOrigin::Read | InputOrigin::RuntimeRead),
                })
                .collect());
        }
        let def = parse_declaration(&spec).with_context(|| format!("credential {node}"))?;
        let mut edges = Vec::new();
        let edge = |to| ClosureEdge { to, read: false };
        for source in &def.sources {
            for tool in source.tools() {
                edges.push(edge(
                    crate::engine::credential::parse_tool(tool, node)?.r#ref,
                ));
            }
            if let Some(runner) = source.runner() {
                edges.push(edge(self.parse_credential_addr(runner, node)?));
            }
            if let Some(target) = source.target() {
                edges.push(edge(self.parse_credential_addr(target, node)?));
            }
            for nested in &source.credentials {
                edges.push(edge(self.parse_credential_addr(nested, node)?));
            }
        }
        Ok(edges)
    }

    /// What re-runs `acquired`'s source when its material lapses: the
    /// resolution that produced it, kept from the first fetch, so a refresh
    /// under a lock reads nothing through the engine. `None` (material
    /// built outside a fetch) leaves a lapse to skip the operation.
    fn refresher(self: &Arc<Self>, acquired: &Acquired) -> Option<Refresher> {
        let kept = acquired.kept.clone()?;
        // A cache credential is acquired under the root chain (above): its
        // refreshes re-run into the root chain's cell.
        Some(Refresher::new(
            self,
            kept.def().clone(),
            kept.index(),
            Some(kept),
            acquired.memory_only,
        ))
    }
}

impl RequestState {
    /// `credential`'s closure set on this request, once walked (D36). For
    /// tests and diagnostics.
    pub fn cache_closure(&self, credential: &Addr) -> Option<Vec<Addr>> {
        self.data.cache_closures.members(credential)
    }

    /// How many lookups wait on `credential`'s closure walk on this request
    /// right now; 0 once it ended. For tests and diagnostics.
    pub fn cache_closure_waiters(&self, credential: &Addr) -> usize {
        self.data.cache_closures.waiters(credential)
    }
}

/// `why` a cache is off, on one line and cut, for the warning and the event
/// that hooks get. Scrubbed first: the cut can halve a secret, and joining the
/// lines changes one that has a line break. No target's failure record does it
/// for a cache's credential, since no target is handed that.
fn reason_line(why: &str, known: &Scrub) -> String {
    crate::engine::remote_cache::one_line(&known.apply(why)).0
}

/// The error a client sees when it is asked for material it does not have.
/// Unreachable while the cache is consulted only once enabled.
/// The closure walk turned `caches` off for this request (D28, D36): one
/// typed event per cache. Signing in cannot fix a closure, so no remedy.
fn emit_closure_disabled(rs: &RequestState, caches: &[&str], credential: &Addr, reason: String) {
    for cache in caches {
        rs.emit(BuildEventKind::RemoteCacheDisabled {
            cache: (*cache).to_owned(),
            credential: credential.format(),
            phase: CacheDisablePhase::Closure,
            reason: reason.clone(),
            remedy: Vec::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::RemoteCacheDef;
    use crate::engine::credential::Material;
    use crate::engine::result_lock::LockBackend;
    use object_store::client::{HttpError, HttpErrorKind};

    /// The cut is at 300 characters, in the middle of the second secret. The first has a line break,
    /// which joining the lines would change.
    #[test]
    fn a_reason_is_scrubbed_before_it_is_cut() {
        let secrets = ["a-cache-secret-of\ntwo-lines", "a-cache-secret-at-the-cut"];
        let known = Scrub::new(secrets.map(str::to_owned));
        let [first, second] = secrets;
        let why = format!("{first} {}{second}", "x".repeat(300 - first.len() - 10));
        let line = reason_line(&why, &known);
        assert!(line.starts_with("[redacted] xx"), "{line}");
        assert!(line.ends_with("xx[redacted]"), "{line}");
    }

    fn material(fields: &[(&str, &str)]) -> Material {
        Material {
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Material::default()
        }
    }

    fn addr(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    fn skipped(v: &Verdict, reason: CacheSkipReason) -> bool {
        matches!(v, Verdict::Skip(r) if *r == reason)
    }

    /// A cell over core's `http(s)://` backend.
    fn http_cell(credential: &Addr) -> Arc<CacheCredentialCell> {
        CacheCredentialCell::new("main", credential, Accepts::http_for_tests())
    }

    /// D36: the first lookup claims the walk; a later one during it waits,
    /// unless it was built under the walk (it skips, and joins the set) or
    /// has waited already; a target outside the set fetches, one inside
    /// skips.
    #[tokio::test]
    async fn the_closure_set_answers_each_lookup() {
        let closures = CacheClosures::default();
        let (cred, tool, built, app) = (
            addr("//auth:cache"),
            addr("//tools:cli"),
            addr("//tools:built"),
            addr("//app:a"),
        );
        assert!(matches!(
            closures.verdict(&app, &cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        let Verdict::Pending {
            start: false,
            ended: mut waiter,
        } = closures.verdict(&app, &cred, false, true)
        else {
            panic!("a lookup during the walk waits and does not start another");
        };
        assert!(
            skipped(
                &closures.verdict(&app, &cred, false, false),
                CacheSkipReason::ClosurePending
            ),
            "a lookup that waited once never waits again"
        );
        assert!(
            skipped(
                &closures.verdict(&built, &cred, true, true),
                CacheSkipReason::ClosurePending
            ),
            "a target built under the walk never waits on it"
        );
        assert_eq!(closures.members(&cred), None, "unknown while walking");
        closures.finish(&cred, HashSet::from([tool.clone()]), false);
        assert!(
            waiter.changed().await.is_err(),
            "the walk's end wakes its waiters"
        );
        assert_eq!(
            closures.members(&cred),
            Some(vec![built.clone(), tool.clone()])
        );
        assert!(skipped(
            &closures.verdict(&tool, &cred, false, true),
            CacheSkipReason::Closure
        ));
        assert!(skipped(
            &closures.verdict(&built, &cred, false, true),
            CacheSkipReason::Closure
        ));
        assert!(matches!(
            closures.verdict(&app, &cred, false, true),
            Verdict::Fetch
        ));

        let other = addr("//auth:other");
        assert!(matches!(
            closures.verdict(&app, &other, false, true),
            Verdict::Pending { start: true, .. }
        ));
        closures.finish(&other, HashSet::new(), true);
        assert!(
            skipped(
                &closures.verdict(&app, &other, false, true),
                CacheSkipReason::ClosureFailed
            ),
            "a cycle turns the cache off for the request"
        );
    }

    /// D30, D36: a cancelled walk records no set and no outcome, wakes its
    /// waiters, and the next lookup walks again.
    #[tokio::test]
    async fn a_cancelled_closure_walk_leaves_the_set_unknown_and_the_next_lookup_walks_again() {
        let closures = CacheClosures::default();
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));
        assert!(matches!(
            closures.verdict(&app, &cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        let Verdict::Pending {
            ended: mut waiter, ..
        } = closures.verdict(&app, &cred, false, true)
        else {
            panic!("a lookup during the walk waits");
        };
        closures.abandon(&cred);
        assert!(waiter.changed().await.is_err(), "the waiter wakes");
        assert_eq!(closures.members(&cred), None);
        assert!(matches!(
            closures.verdict(&app, &cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        assert!(
            skipped(
                &closures.verdict(&app, &addr("//auth:cache2"), true, true),
                CacheSkipReason::ClosurePending
            ),
            "a frame left over from an abandoned walk does not start one"
        );
    }

    type Mark = tokio::sync::oneshot::Sender<Addr>;

    /// A lookup waiting on the walk from its frame, spawned so the test can
    /// move the clock under it, and what tells it a provider needs its
    /// target: keep it, as the request's graph does.
    fn frame(
        ctoken: &StdCancellationToken,
        ended: tokio::sync::watch::Receiver<()>,
        blocked: impl Future<Output = ()> + Send + 'static,
    ) -> (Mark, tokio::task::JoinHandle<Waited>) {
        let ctoken = ctoken.clone();
        let (mark, needed) = tokio::sync::oneshot::channel();
        let wait = tokio::spawn(async move {
            wait_for_walk_unless_needed(&ctoken, ended, Needed::NotYet(needed), blocked).await
        });
        (mark, wait)
    }

    /// A lookup waiting on the walk from its upload task.
    fn upload(
        ctoken: &StdCancellationToken,
        ended: tokio::sync::watch::Receiver<()>,
    ) -> tokio::task::JoinHandle<bool> {
        let ctoken = ctoken.clone();
        tokio::spawn(async move { wait_for_walk_detached(&ctoken, ended).await })
    }

    /// The second lookup on a walk the first one claimed: its `ended`.
    fn second_lookup(
        closures: &CacheClosures,
        cred: &Addr,
        app: &Addr,
    ) -> tokio::sync::watch::Receiver<()> {
        assert!(matches!(
            closures.verdict(app, cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        let Verdict::Pending {
            start: false,
            ended,
        } = closures.verdict(app, cred, false, true)
        else {
            panic!("a lookup during the walk waits");
        };
        ended
    }

    /// Lets every task the test spawned run as far as it can, without moving
    /// the clock.
    async fn settle() {
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }

    /// The user's rule for the walk's wait: no clock. A lookup outside the
    /// set, from its frame or its upload, waits for a walk that takes an
    /// hour (well past the 20s this wait used to give up after), then asks
    /// again and fetches.
    #[tokio::test(start_paused = true)]
    async fn a_lookup_waits_for_the_walk_however_long_it_takes() {
        let closures = CacheClosures::default();
        let ctoken = StdCancellationToken::new();
        let (cred, tool, app) = (addr("//auth:cache"), addr("//tools:cli"), addr("//app:a"));
        let ended = second_lookup(&closures, &cred, &app);
        let (_mark, frame) = frame(&ctoken, ended.clone(), std::future::pending());
        let upload = upload(&ctoken, ended);
        settle().await;
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert!(!frame.is_finished(), "the frame still waits after an hour");
        assert!(
            !upload.is_finished(),
            "the upload still waits after an hour"
        );
        closures.finish(&cred, HashSet::from([tool]), false);
        assert_eq!(
            frame.await.expect("join"),
            Waited::Ended,
            "the walk's end ends the wait"
        );
        assert!(upload.await.expect("join"), "the walk's end ends the wait");
        assert!(
            matches!(closures.verdict(&app, &cred, false, false), Verdict::Fetch),
            "asked again, a target outside the set fetches"
        );
    }

    /// A walk that fails (a cycle, a tool that cannot be resolved) or never
    /// finishes (cancelled, its task dropped) wakes every waiter, and asked
    /// again none of them waits a second time.
    #[tokio::test(start_paused = true)]
    async fn a_walk_that_fails_or_is_abandoned_releases_its_waiters() {
        let ctoken = StdCancellationToken::new();
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));

        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);
        let (_mark, waiting) = frame(&ctoken, ended.clone(), std::future::pending());
        let uploading = upload(&ctoken, ended);
        settle().await;
        closures.finish(&cred, HashSet::new(), true);
        assert_eq!(waiting.await.expect("join"), Waited::Ended);
        assert!(uploading.await.expect("join"));
        assert!(skipped(
            &closures.verdict(&app, &cred, false, false),
            CacheSkipReason::ClosureFailed
        ));

        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);
        let (_mark, waiting) = frame(&ctoken, ended.clone(), std::future::pending());
        let uploading = upload(&ctoken, ended);
        settle().await;
        closures.abandon(&cred);
        assert_eq!(waiting.await.expect("join"), Waited::Ended);
        assert!(uploading.await.expect("join"));
        assert!(skipped(
            &closures.verdict(&app, &cred, false, false),
            CacheSkipReason::ClosurePending
        ));
    }

    /// The wait's two other ends: the request's cancellation (frame and
    /// upload), and, for a frame only, a provider that needs its target,
    /// already when it would start or from some point of the wait on, or a
    /// needed target blocked by a lock (the deadlock guards).
    #[tokio::test(start_paused = true)]
    async fn the_walks_wait_ends_on_cancellation_or_once_the_target_is_needed() {
        let (cred, app, root) = (addr("//auth:cache"), addr("//app:a"), addr("//gen:b"));
        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);

        let ctoken = StdCancellationToken::new();
        let (_mark, waiting) = frame(&ctoken, ended.clone(), std::future::pending());
        let uploading = upload(&ctoken, ended.clone());
        settle().await;
        ctoken.cancel();
        assert_eq!(
            waiting.await.expect("join"),
            Waited::released(NoWait::Cancelled)
        );
        assert!(!uploading.await.expect("join"), "cancelled: skip");

        let ctoken = StdCancellationToken::new();
        assert_eq!(
            wait_for_walk_unless_needed(
                &ctoken,
                ended.clone(),
                Needed::By(root.clone()),
                std::future::pending(),
            )
            .await,
            Waited::needed_by(root.clone()),
            "needed already: no wait"
        );

        let (mark, waiting) = frame(&ctoken, ended.clone(), std::future::pending());
        let uploading = upload(&ctoken, ended.clone());
        settle().await;
        assert!(!waiting.is_finished(), "not needed: it waits");
        mark.send(root.clone()).expect("the frame listens");
        assert_eq!(
            waiting.await.expect("join"),
            Waited::needed_by(root),
            "needed from here on: the frame leaves"
        );

        let (block, blocked) = tokio::sync::oneshot::channel::<()>();
        let (_mark, waiting) = frame(&ctoken, ended, async move {
            blocked.await.expect("sent");
        });
        settle().await;
        assert!(!waiting.is_finished(), "nothing is blocked: it waits");
        block.send(()).expect("the frame listens");
        assert_eq!(
            waiting.await.expect("join"),
            Waited::released(NoWait::NeededTargetBlocked)
        );

        settle().await;
        assert!(
            !uploading.is_finished(),
            "an upload task is no frame: it waits through it all"
        );
        closures.finish(&cred, HashSet::new(), false);
        assert!(uploading.await.expect("join"));
    }

    /// An engine with one credentialed cache, its locks on `backend`.
    fn credentialed_engine(root: &std::path::Path, backend: LockBackend) -> Arc<Engine> {
        let engine = Engine::new(crate::engine::Config {
            lock_backend: backend,
            remote_caches: vec![RemoteCacheDef {
                name: "main".into(),
                uri: "https://cache.example.com/x".into(),
                read: true,
                write: true,
                concurrency: hconfig::DEFAULT_CACHE_CONCURRENCY,
                endpoint: None,
                region: None,
                credential: Some(addr("//auth:cache")),
            }],
            ..crate::engine::Config::for_tests(root)
        })
        .expect("engine");
        assert!(engine.has_credentialed_cache());
        Arc::new(engine)
    }

    /// The skips and wait ends among `rx`'s events so far, one line each.
    fn told(rx: &mut tokio::sync::mpsc::UnboundedReceiver<hcore::events::BuildEvent>) -> String {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            match ev.kind {
                BuildEventKind::RemoteCacheCredentialWaitEnd { outcome, .. } => {
                    out.push(format!("end {outcome:?}"));
                }
                BuildEventKind::RemoteCacheSkipped { reason, cause, .. } => {
                    out.push(format!("skip {reason} {cause:?}"));
                }
                _ => {}
            }
        }
        out.join(", ")
    }

    /// A walk abandoned while the request lives: the wait it ends is
    /// `released`, and its skip says why.
    #[tokio::test]
    async fn an_abandoned_walk_is_a_released_wait_and_a_skip() {
        let root = hcore::fsutil::tempdir().expect("root");
        let engine = credentialed_engine(root.path(), LockBackend::Mem);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(false, Some(tx));
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));
        let closures = &rs.data.cache_closures;
        // Another lookup claimed the walk: the test ends it.
        assert!(matches!(
            closures.verdict(&addr("//app:b"), &cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        let mut lookup = std::pin::pin!(engine.bootstrap_cache_credentials(&rs, &app, true));
        assert!(futures::poll!(lookup.as_mut()).is_pending());
        closures.abandon(&cred);
        lookup.await.expect("a skip fails nothing");
        assert_eq!(
            told(&mut rx),
            "end Released, skip closure_pending Some(Abandoned)"
        );
    }

    /// A first fetch that settled no cache: the lookup's skip says why, as
    /// the fetch did, and each is counted under its reason.
    #[tokio::test]
    async fn a_fetch_that_settles_nothing_is_a_skip_with_its_cause() {
        for (put_back, want, counted) in [
            (
                PutBack::Abandoned,
                "end Released, skip closure_pending Some(Abandoned)",
                CacheSkipReason::ClosurePending,
            ),
            (
                PutBack::Cycle,
                "end Answered, skip closure None",
                CacheSkipReason::Closure,
            ),
        ] {
            let root = hcore::fsutil::tempdir().expect("root");
            let engine = credentialed_engine(root.path(), LockBackend::Mem);
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(false, Some(tx));
            let (cred, app) = (addr("//auth:cache"), addr("//app:a"));
            rs.data.cache_closures.finish(&cred, HashSet::new(), false);
            // The request's fetch, already in flight for another lookup.
            let (settle, settled) = tokio::sync::oneshot::channel::<()>();
            let mut fetch = std::pin::pin!(rs.data.mem_cache_fetch.once(
                format!("{cred}#0"),
                move || async move {
                    settled.await.expect("sent");
                    Err(anyhow::Error::new(put_back))
                },
            ));
            assert!(futures::poll!(fetch.as_mut()).is_pending());
            let mut lookup = std::pin::pin!(engine.bootstrap_cache_credentials(&rs, &app, true));
            assert!(futures::poll!(lookup.as_mut()).is_pending());
            settle.send(()).expect("the fetch waits");
            lookup.await.expect("a skip fails nothing");
            assert_eq!(told(&mut rx), want);
            let cell = engine.remote_caches.credential_cells().next();
            assert_eq!(cell.expect("a cell").skip_count(counted), 1, "{want}");
        }
    }

    /// Spend this task's whole turn: from here to its next yield, tokio's own
    /// primitives answer "not ready", a free lock's included.
    async fn spend_the_turn() {
        while futures::poll!(std::pin::pin!(tokio::task::consume_budget())).is_ready() {}
    }

    /// Take a free lock as a target a provider needs, at the end of the
    /// task's turn, and check that nothing was announced, however briefly.
    async fn take_free<G>(
        engine: &Engine,
        rs: &RequestState,
        what: &str,
        lock: impl Future<Output = anyhow::Result<G>>,
    ) {
        let announced = engine.blocked_targets.0.subscribe();
        spend_the_turn().await;
        let guard = engine
            .announce_if_blocked(rs, &addr("//gen:dep"), lock)
            .await
            .expect(what);
        assert!(
            !announced.has_changed().expect("the engine lives"),
            "{what}: a free lock was announced as a wait"
        );
        drop(guard);
    }

    /// A target a provider needs that takes a lock nobody holds is not
    /// blocked: the counter never moves, on either lock backend, and the
    /// lookups that wait on the walk go on waiting.
    #[tokio::test]
    async fn a_needed_target_taking_a_free_lock_announces_nothing() {
        for backend in [LockBackend::Fs, LockBackend::Mem] {
            let root = hcore::fsutil::tempdir().expect("root");
            let engine = credentialed_engine(root.path(), backend);
            let rs = engine.new_state();
            let (dep, app) = (addr("//gen:dep"), addr("//app:a"));
            rs.needs_built(&dep);
            let (walk, ended) = tokio::sync::watch::channel(());
            let mut lookup = std::pin::pin!(engine.wait_for_walk(&rs, &app, ended));
            assert!(futures::poll!(lookup.as_mut()).is_pending());

            let (locks, ct) = (engine.result_lock(), rs.ctoken());
            take_free(&engine, &rs, "read", locks.read(&dep, "h", ct)).await;
            take_free(&engine, &rs, "target", locks.lock_target(&dep, ct)).await;
            // A `KeyedFileLock`, which `CredentialLock` wraps.
            take_free(
                &engine,
                &rs,
                "credential",
                engine.credential_lock.write("k"),
            )
            .await;

            // A fresh turn, so that "not ready" means it waits.
            tokio::task::yield_now().await;
            assert!(
                futures::poll!(lookup.as_mut()).is_pending(),
                "{backend:?}: the lookup still waits on the walk"
            );
            drop(walk);
            assert_eq!(lookup.await, Waited::Ended, "{backend:?}");
        }
    }

    /// A needed target's wait on `lock`, which `held` keeps taken: a lookup
    /// that waits on the walk leaves, one that arrives meanwhile does not
    /// wait, and once the target has its lock, or gave up, lookups wait again.
    async fn check_blocked<H, G>(
        engine: &Engine,
        rs: &RequestState,
        what: &str,
        held: H,
        lock: impl Fn() -> futures::future::BoxFuture<'static, anyhow::Result<G>>,
    ) {
        let (dep, app) = (addr("//gen:dep"), addr("//app:a"));
        let (walk, ended) = tokio::sync::watch::channel(());
        let lookup = || engine.wait_for_walk(rs, &app, ended.clone());
        let released = Waited::released(NoWait::NeededTargetBlocked);

        let mut waiting = std::pin::pin!(lookup());
        assert!(futures::poll!(waiting.as_mut()).is_pending(), "{what}");
        {
            let mut blocked = std::pin::pin!(engine.announce_if_blocked(rs, &dep, lock()));
            assert!(futures::poll!(blocked.as_mut()).is_pending(), "{what}");
            assert_eq!(engine.blocked_targets_for_test(), 1, "{what}");
            assert_eq!(waiting.await, released, "{what}: the waiting lookup leaves");
            assert_eq!(
                futures::poll!(std::pin::pin!(lookup())),
                std::task::Poll::Ready(released),
                "{what}: a lookup that arrives now does not wait at all"
            );
        }
        assert_eq!(
            engine.blocked_targets_for_test(),
            0,
            "{what}: a wait given up is over"
        );

        let mut blocked = std::pin::pin!(engine.announce_if_blocked(rs, &dep, lock()));
        assert!(futures::poll!(blocked.as_mut()).is_pending(), "{what}");
        assert_eq!(engine.blocked_targets_for_test(), 1, "{what}");
        drop(held);
        drop(blocked.await.expect(what));
        assert_eq!(engine.blocked_targets_for_test(), 0, "{what}");
        let mut again = std::pin::pin!(lookup());
        assert!(
            futures::poll!(again.as_mut()).is_pending(),
            "{what}: with nothing blocked, a lookup waits again"
        );
        drop(walk);
        assert_eq!(again.await, Waited::Ended, "{what}");
    }

    /// While a target a provider needs is blocked by a lock, no lookup of the
    /// engine waits on a walk, those of other requests included; before and
    /// after, they do.
    #[tokio::test]
    async fn lookups_do_not_wait_while_a_needed_target_is_blocked_and_do_again_after() {
        use futures::FutureExt as _;
        for backend in [LockBackend::Fs, LockBackend::Mem] {
            let root = hcore::fsutil::tempdir().expect("root");
            let engine = credentialed_engine(root.path(), backend);
            let rs = engine.new_state();
            let dep = addr("//gen:dep");
            rs.needs_built(&dep);

            let held = engine.result_lock().lock_target(&dep, rs.ctoken()).await;
            let build = || {
                let (engine, rs, dep) = (Arc::clone(&engine), rs.clone(), dep.clone());
                async move { engine.result_lock().lock_target(&dep, rs.ctoken()).await }.boxed()
            };
            check_blocked(&engine, &rs, "result", held.expect("build"), build).await;

            let held = engine.credential_lock.write("k").await;
            let write = || {
                let engine = Arc::clone(&engine);
                async move { engine.credential_lock.write("k").await }.boxed()
            };
            check_blocked(&engine, &rs, "credential", held.expect("write"), write).await;
        }
    }

    /// A blocked target no provider needs releases nothing, until a provider
    /// comes to need it, during its wait.
    #[tokio::test]
    async fn a_blocked_target_is_announced_once_a_provider_needs_it() {
        let root = hcore::fsutil::tempdir().expect("root");
        let engine = credentialed_engine(root.path(), LockBackend::Mem);
        let (rs, other) = (engine.new_state(), engine.new_state());
        let (dep, app) = (addr("//gen:dep"), addr("//app:a"));
        let locks = engine.result_lock();
        let held = locks.lock_target(&dep, rs.ctoken()).await.expect("held");
        let (_walk, ended) = tokio::sync::watch::channel(());
        let mut lookup = std::pin::pin!(engine.wait_for_walk(&other, &app, ended));
        let mut blocked = std::pin::pin!(engine.announce_if_blocked(
            &rs,
            &dep,
            locks.lock_target(&dep, rs.ctoken())
        ));
        assert!(futures::poll!(blocked.as_mut()).is_pending());
        assert_eq!(engine.blocked_targets_for_test(), 0, "nobody needs it");
        assert!(futures::poll!(lookup.as_mut()).is_pending());

        rs.needs_built(&dep);
        assert!(futures::poll!(blocked.as_mut()).is_pending());
        assert_eq!(engine.blocked_targets_for_test(), 1);
        assert_eq!(
            lookup.await,
            Waited::released(NoWait::NeededTargetBlocked),
            "another request's lookup leaves"
        );
        drop(held);
        drop(blocked.await.expect("the target's lock"));
        assert_eq!(engine.blocked_targets_for_test(), 0);
    }

    /// D36: a lookup released from the walk's wait is remembered across the
    /// walk's end, for its upload to ask once; nothing else is.
    #[test]
    fn a_released_lookup_is_asked_again_once_by_its_upload() {
        let closures = CacheClosures::default();
        let (cred, a, b, c) = (
            addr("//auth:cache"),
            addr("//app:a"),
            addr("//app:b"),
            addr("//app:c"),
        );
        closures.release(&cred, &a);
        assert!(!closures.take_released(&cred, &a), "no walk: nothing kept");
        assert!(matches!(
            closures.verdict(&a, &cred, false, true),
            Verdict::Pending { start: true, .. }
        ));
        closures.release(&cred, &a);
        closures.finish(&cred, HashSet::new(), false);
        closures.release(&cred, &b);
        assert!(closures.take_released(&cred, &a), "kept across the end");
        assert!(!closures.take_released(&cred, &a), "asked once");
        assert!(closures.take_released(&cred, &b), "released as it ended");
        assert!(!closures.take_released(&cred, &c));
    }

    #[test]
    fn a_dropped_claim_leaves_the_cell_unbootstrapped_and_a_settled_one_sticks() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = http_cell(&addr);
        let home = hcore::fsutil::tempdir().expect("home");
        let claim = cell.claim("r1", home.path()).expect("first claim");
        // Another request fetches on its own edges rather than wait (D34).
        let other = cell
            .claim("req2", home.path())
            .expect("a second request's claim");
        drop(claim);
        assert_eq!(cell.state(), CacheCredentialState::Fetching);
        drop(other);
        assert_eq!(cell.state(), CacheCredentialState::NotBootstrapped);

        let first = cell.claim("r1", home.path()).expect("claim");
        let second = cell.claim("req2", home.path()).expect("claim");
        first.enable(
            Held {
                fitted: Arc::new(material(&[("token", "t")])),
                expires_at: None,
                acquired_at: SystemTime::now(),
                key: "k".into(),
            },
            None,
        );
        second.disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(Rearm::Acquire(Remembered {
                request: Some("req2".into()),
                store: store_stamp(home.path()),
            })),
        );
        assert!(cell.enabled(), "the first to settle wins");
        assert!(
            cell.claim("r3", home.path()).is_none(),
            "an enabled cache is not fetched again"
        );

        let cell = http_cell(&addr);

        cell.claim("r1", home.path()).expect("claim again").disable(
            CacheDisablePhase::Kind,
            "does not fit (x)".into(),
            None,
        );
        assert!(
            cell.claim("req2", home.path()).is_none(),
            "a disabled cache with nothing remembered is not fetched again"
        );
        assert!(!cell.enabled());
        match cell.state() {
            CacheCredentialState::Disabled { phase, remedy, .. } => {
                assert_eq!(phase, CacheDisablePhase::Kind);
                assert!(
                    remedy.is_empty(),
                    "signing in cannot fix a kind: {remedy:?}"
                );
            }
            other => panic!("not disabled: {other:?}"),
        }
    }

    /// D28: each turn-off is one typed event, whoever asks first; a new
    /// turn-off after a retry is reported again.
    #[test]
    fn a_turn_off_is_reported_once() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = http_cell(&addr);
        let home = hcore::fsutil::tempdir().expect("home");
        assert!(cell.take_disable_report().is_none(), "not disabled");
        cell.claim("r1", home.path()).expect("claim").disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(Rearm::Acquire(Remembered {
                request: Some("r1".into()),
                store: None,
            })),
        );
        match cell.take_disable_report() {
            Some(BuildEventKind::RemoteCacheDisabled {
                cache,
                credential,
                phase,
                remedy,
                ..
            }) => {
                assert_eq!(cache, "main");
                assert_eq!(credential, "//auth:cache");
                assert_eq!(phase, CacheDisablePhase::Acquire);
                assert_eq!(remedy, ["heph", "auth", "login", "//auth:cache"]);
            }
            other => panic!("no report: {other:?}"),
        }
        assert!(cell.take_disable_report().is_none(), "reported once");

        // Another request retries (the store changed) and fails again.
        *cell.failure.lock() = Some(Rearm::Acquire(Remembered {
            request: Some("r1".into()),
            store: Some(SystemTime::UNIX_EPOCH),
        }));
        let store = crate::engine::credential_store::store_root(home.path());
        std::fs::create_dir_all(&store).expect("store dir");
        cell.claim("req2", home.path()).expect("retry").disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (y)".into(),
            None,
        );
        assert!(cell.take_disable_report().is_some(), "a new turn-off");
        assert!(cell.take_disable_report().is_none());
    }

    /// D37: a failed fetch is not fetched again in its own root request, nor
    /// in another one until the material store changed; then exactly one
    /// claim fetches.
    #[test]
    fn a_remembered_failure_is_fetched_again_only_after_the_store_changed() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = http_cell(&addr);
        let home = hcore::fsutil::tempdir().expect("home");
        let failed_in = |request: &str| {
            Rearm::Acquire(Remembered {
                request: Some(request.to_owned()),
                store: store_stamp(home.path()),
            })
        };
        cell.claim("r1", home.path()).expect("claim").disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(failed_in("r1")),
        );
        assert!(cell.claim("r1", home.path()).is_none(), "same request");
        assert!(
            cell.claim("req2", home.path()).is_none(),
            "another request, the store unchanged"
        );

        // `heph auth login` writes the store.
        let store = crate::engine::credential_store::store_root(home.path());
        std::fs::create_dir_all(&store).expect("store dir");
        assert!(
            cell.claim("r1", home.path()).is_none(),
            "the request it failed in never fetches again"
        );
        let claim = cell.claim("req2", home.path()).expect("the store changed");
        assert_eq!(cell.state(), CacheCredentialState::Fetching);
        // A third request joins the running fetch on its own edges (D34).
        let joined = cell.claim("r3", home.path()).expect("joins");
        drop(claim);
        assert_eq!(cell.state(), CacheCredentialState::Fetching);
        drop(joined);
        assert_eq!(
            cell.state(),
            CacheCredentialState::NotBootstrapped,
            "a cancelled retry is not remembered (D30)"
        );
    }

    mod shared_refresh {
        use super::*;
        use crate::engine::credential::Rerun;
        use crate::engine::live_credential::{
            FailReason, FakeRun, LiveCredential, LiveRun, Outcome,
        };
        use futures::FutureExt as _;
        use hbuiltins::plugincredential::{CredentialDef, SourceDecl, SourceKind};
        use std::sync::atomic::AtomicUsize;

        fn now_secs() -> u64 {
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs())
        }

        fn env_def() -> CredentialDef {
            CredentialDef {
                persist: true,
                sources: vec![SourceDecl {
                    kind: SourceKind::Env {
                        fields: Default::default(),
                        names: vec!["X".to_string()],
                        yields: None,
                    },
                    when: None,
                    credentials: vec![],
                    present: None,
                    hint: None,
                }],
                present: None,
                ttl: None,
            }
        }

        /// `{token}` under `key`, expiring at `expires_at`.
        fn acquired(token: &str, key: &str, expires_at: u64) -> Acquired {
            Acquired {
                memory_only: false,
                derived_from: Vec::new().into(),
                material: Material {
                    expires_at: Some(expires_at),
                    ..material(&[("token", token)])
                },
                source: "env(X)".into(),
                source_index: 0,
                acquired_at: SystemTime::now(),
                key: key.into(),
                flight_key: key.into(),
                from_disk: false,
                env_derived: false,
                kept: None,
            }
        }

        /// A cache enabled on lapsed material under `key`, refreshing
        /// through `cell` with `run`.
        fn lapsed_cache(
            cell: &Arc<CredentialCell>,
            home: &std::path::Path,
            key: &str,
            run: FakeRun,
        ) -> Arc<CacheCredentialCell> {
            let cache = http_cell(&addr("//auth:c"));
            let lapsed = acquired("old", key, 1);
            let refresh = CacheRefresh::new(
                Arc::clone(cell),
                Refresher::fake(env_def(), 0, run),
                key,
                CredentialStore::new(home),
                Clock::fake(SystemTime::now()).0,
            );
            cache
                .claim("r1", home)
                .expect("claim")
                .settle(&lapsed, Some(Arc::new(refresh)));
            cache
        }

        /// A run's (or helper's) hold on the same credential, lapsed, on
        /// `cell`, with a refresher of its own running `run`.
        fn lapsed_holder(
            cell: &Arc<CredentialCell>,
            home: &std::path::Path,
            key: &str,
            run: FakeRun,
        ) -> Arc<LiveCredential> {
            LiveCredential::with_parts(
                &addr("//auth:c"),
                acquired("old", key, 1),
                Arc::clone(cell),
                Arc::new(Refresher::fake(env_def(), 0, run)),
                CredentialStore::new(home),
                Clock::fake(SystemTime::now()).0,
                LiveRun::detached(),
            )
        }

        /// R-I13: a cache operation and a helper finding one credential
        /// lapsed share one refresh: the source runs once and both take its
        /// material.
        #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
        async fn a_cache_and_a_helper_share_one_refresh() {
            let home = hcore::fsutil::tempdir().expect("home");
            let key = "shared-key";
            let calls = Arc::new(AtomicUsize::new(0));
            let gate = Arc::new(tokio::sync::Semaphore::new(0));
            let run: FakeRun = {
                let (calls, gate) = (Arc::clone(&calls), Arc::clone(&gate));
                Arc::new(move || {
                    let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                    let gate = Arc::clone(&gate);
                    let a = acquired(&format!("new-{n}"), "shared-key", now_secs() + 7200);
                    async move {
                        drop(gate.acquire().await);
                        Ok(Rerun::Acquired(a))
                    }
                    .boxed()
                })
            };
            let cell = Arc::new(CredentialCell::default());
            let cache = lapsed_cache(&cell, home.path(), key, Arc::clone(&run));
            let holder = lapsed_holder(&cell, home.path(), key, run);

            let op = tokio::spawn({
                let cache = Arc::clone(&cache);
                async move { cache.material_for_op().await }
            });
            let helper = tokio::spawn(async move { holder.current().await });
            // Both wait on the gated run before it may finish.
            tokio::time::sleep(Duration::from_millis(100)).await;
            gate.add_permits(2);
            let (op, helper) =
                tokio::time::timeout(Duration::from_secs(30), async { (op.await, helper.await) })
                    .await
                    .expect("no deadlock");
            let client = op.expect("join").expect("the cache refreshed");
            assert!(
                client.fields.get("token").map(String::as_str) == Some("new-1"),
                "the cache took the shared run's material"
            );
            let material = helper.expect("join").expect("the helper refreshed");
            assert_eq!(
                material.fields.get("token").map(String::as_str),
                Some("new-1")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "one source run");
            assert!(cache.enabled());
        }

        /// R-I7, D37: a refresh failure is one memory per credential. The
        /// cache's failure is a helper's answer with no source run, and it
        /// re-arms the cache when that credential's own entry is written,
        /// never on an unrelated credential's write.
        #[tokio::test]
        async fn a_failure_is_shared_and_rearms_on_its_own_entry_only() {
            let home = hcore::fsutil::tempdir().expect("home");
            let key = "failing-key";
            let calls = Arc::new(AtomicUsize::new(0));
            let run: FakeRun = {
                let calls = Arc::clone(&calls);
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    // `//auth:c`'s own source failing in a refresh's
                    // flight, as the flight marks it (I-W6).
                    async {
                        Err(anyhow::anyhow!("the vendor CLI says no").context(
                            crate::engine::credential::AcquireFailed {
                                addr: addr("//auth:c"),
                                source: "env(X)".to_string(),
                                sign_in: false,
                                remember: true,
                            },
                        ))
                    }
                    .boxed()
                })
            };
            let cell = Arc::new(CredentialCell::default());
            let cache = lapsed_cache(&cell, home.path(), key, Arc::clone(&run));

            let err = cache.material_for_op().await.expect_err("failed");
            assert!(is_credential_skip(&anyhow::Error::new(err)));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            match cache.state() {
                CacheCredentialState::Disabled { phase, reason, .. } => {
                    assert_eq!(phase, CacheDisablePhase::Refresh);
                    assert!(reason.contains("says no"), "{reason}");
                }
                other => panic!("not disabled: {other:?}"),
            }

            // A helper holding the credential takes the same failure.
            let holder = lapsed_holder(&cell, home.path(), key, run);
            let outcome = holder.refresh().await;
            assert!(
                matches!(
                    outcome,
                    Outcome::Failed {
                        reason: FailReason::StoreStampUnchanged,
                        ..
                    }
                ),
                "{outcome:?}"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "no second source run");

            let store = CredentialStore::new(home.path());
            let entry = Material {
                expires_at: Some(now_secs() + 3600),
                ..material(&[("token", "y")])
            };
            store
                .put(
                    "another-key",
                    "//auth:other",
                    "env(Y)",
                    &[],
                    &entry,
                    SystemTime::now(),
                )
                .expect("put");
            assert!(
                cache.claim("req2", home.path()).is_none(),
                "another credential's write does not re-arm it"
            );
            store
                .put(key, "//auth:c", "env(X)", &[], &entry, SystemTime::now())
                .expect("put");
            assert!(
                cache.claim("req2", home.path()).is_some(),
                "its own entry's write re-arms it"
            );
        }
    }

    /// D33: lapsed material with nothing to re-run it in skips the operation
    /// as `lapsed_under_lock`, and hands the cache back to the next pre-lock
    /// point; the skip is typed through the client's error.
    #[tokio::test]
    async fn a_lapse_with_no_refresher_skips_and_unfetches() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = http_cell(&addr);
        let home = hcore::fsutil::tempdir().expect("home");
        let lapsed = Acquired {
            memory_only: false,
            material: Material {
                expires_at: Some(1),
                ..material(&[("token", "T")])
            },
            source: "exec(sh)".into(),
            source_index: 0,
            acquired_at: SystemTime::UNIX_EPOCH,
            key: "k".into(),
            flight_key: "k".into(),
            from_disk: true,
            env_derived: false,
            kept: None,
            derived_from: Vec::new().into(),
        };
        cell.claim("r1", home.path())
            .expect("claim")
            .settle(&lapsed, None);
        assert!(cell.enabled());

        let err = cell.material_for_op().await.expect_err("lapsed");
        assert!(is_credential_skip(&anyhow::Error::new(err)));
        assert_eq!(cell.skip_count(CacheSkipReason::LapsedUnderLock), 1);
        assert_eq!(cell.state(), CacheCredentialState::NotBootstrapped);
        assert!(!cell.enabled());
        assert!(
            cell.claim("r1", home.path()).is_some(),
            "the next pre-lock point fetches"
        );
    }

    /// A skip is found through every wrapper a client puts around it.
    #[test]
    fn a_skip_is_found_through_the_clients_wrappers() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = http_cell(&addr);
        let generic = || cell.skip(CacheSkipReason::CredentialBusy);
        assert!(is_credential_skip(
            &anyhow::Error::new(generic()).context("read manifest")
        ));
        let http = HttpError::new(HttpErrorKind::Unknown, generic());
        assert!(is_credential_skip(&anyhow::Error::new(http)));
        let io = std::io::Error::other(generic());
        assert!(is_credential_skip(
            &anyhow::Error::new(io).context("blob upload")
        ));
        assert!(!is_credential_skip(&anyhow::anyhow!("connection refused")));
        assert_eq!(cell.skip_count(CacheSkipReason::CredentialBusy), 3);
    }

    /// I14, host side: a cache's cell takes what its scheme's backend
    /// declares it accepts (a plugin's `accepts`, core's own for http), and
    /// material of another kind disables the cache at bootstrap, phase
    /// `Kind`. One row per scheme, each with a misfit and a fit.
    #[test]
    fn a_cache_kind_must_fit_its_scheme() {
        use crate::engine::cache_backend_registry::tests::DeclOnly;
        use crate::engine::cache_backend_registry::{CacheBackendRegistry, MissingBackend};
        use crate::engine::{RemoteCacheDef, RemoteCacheSet};

        // The kinds the host would hold: auth's, and a key pair a vendor
        // plugin declares.
        let kinds = [
            MaterialKindDecl::new("bearer", &["token"], &[]),
            MaterialKindDecl::new("basic", &["username", "password"], &[]),
            MaterialKindDecl::new("keypair", &["key_id", "secret_key"], &["session_token"]),
        ];
        let mut cache_backends = CacheBackendRegistry::default();
        for (plugin, schemes, accepts) in [
            ("objstore", &["obj", "obja"][..], vec!["keypair".to_owned()]),
            ("blobs", &["blob"][..], vec!["bearer".to_owned()]),
            (
                "shares",
                &["share", "shares"][..],
                vec!["bearer".to_owned()],
            ),
        ] {
            let prepared = cache_backends
                .prepare(
                    plugin,
                    vec![Arc::new(DeclOnly {
                        name: "store",
                        schemes: schemes.iter().map(|s| (*s).to_owned()).collect(),
                        accepts,
                    })],
                    |local| Ok(format!("{plugin}.{local}")),
                )
                .expect("prepare");
            cache_backends.insert(prepared);
        }

        let keypair = material(&[("key_id", "A"), ("secret_key", "S")]);
        let bearer = material(&[("token", "T")]);
        let basic = material(&[("username", "u"), ("password", "p")]);
        let rows: &[(&str, &Material, bool)] = &[
            ("obj://bucket/x", &bearer, false),
            ("obj://bucket/x", &keypair, true),
            ("obja://bucket/x", &basic, false),
            ("obja://bucket/x", &keypair, true),
            ("blob://bucket/x", &keypair, false),
            ("blob://bucket/x", &bearer, true),
            ("share://container/x", &basic, false),
            ("share://container/x", &bearer, true),
            ("shares://fs@acct.store.example/x", &keypair, false),
            ("shares://fs@acct.store.example/x", &bearer, true),
            ("https://cache.example.com/x", &keypair, false),
            ("https://cache.example.com/x", &bearer, true),
            ("https://cache.example.com/x", &basic, true),
        ];
        let credential = addr("//auth:cache");
        for (uri, material, fits) in rows {
            let home = hcore::fsutil::tempdir().expect("home");
            let set = RemoteCacheSet::build(
                &[RemoteCacheDef {
                    name: "main".into(),
                    uri: (*uri).to_owned(),
                    read: true,
                    write: true,
                    concurrency: hconfig::DEFAULT_CACHE_CONCURRENCY,
                    endpoint: None,
                    region: None,
                    credential: Some(credential.clone()),
                }],
                home.path().to_path_buf(),
                false,
                &cache_backends,
                &kinds,
                MissingBackend::Fail,
            )
            .unwrap_or_else(|e| panic!("build {uri}: {e:#}"));
            let cell = set.credential_cells().next().expect("a credential cell");
            let acquired = Acquired {
                memory_only: false,
                material: (*material).clone(),
                source: "exec(sh)".into(),
                source_index: 0,
                acquired_at: SystemTime::now(),
                key: "k".into(),
                flight_key: "k".into(),
                from_disk: false,
                kept: None,
                env_derived: false,
                derived_from: Vec::new().into(),
            };
            cell.claim("r1", home.path())
                .expect("claim")
                .settle(&acquired, None);
            match (cell.state(), fits) {
                (CacheCredentialState::Enabled, true) => {}
                (CacheCredentialState::Disabled { phase, .. }, false) => {
                    assert_eq!(phase, CacheDisablePhase::Kind, "{uri} with {material:?}");
                }
                (state, _) => panic!("{uri} with {material:?}: {state:?}"),
            }
        }
    }
}
