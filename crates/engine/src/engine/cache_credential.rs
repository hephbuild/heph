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
//! against the cache's scheme (I14) and enables the cache. Any failure,
//! mismatch included, disables only this cache for the run and the build goes
//! on (I12). A cancelled fetch leaves the cache as it found it (D30).
//!
//! What maps a credential's material onto a cache client, the one place that
//! knows the field names of each material kind, is the backends' half:
//! [`super::remote_cache_credential`].

use crate::engine::Engine;
use crate::engine::credential::{Acquired, Chain, Material, Rerun};
use crate::engine::credential_store::store_stamp;
use crate::engine::driver::targetdef::InputOrigin;
use crate::engine::error::CycleError;
use crate::engine::remote_cache_credential::{ClientMaterial, client_material};
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use hbuiltins::plugincredential::{DRIVER_NAME, parse_declaration};
use hcore::events::BuildEventKind;
pub use hcore::events::CacheDisablePhase;
use hcore::hasync::StdCancellationToken;
use hmodel::htaddr::Addr;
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
    /// The credential's closure walk is running on this request (D36).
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

/// Whether `e` is, anywhere in its chain, an operation a credentialed cache
/// skipped. An `io::Error` built around another error (object_store's
/// `BufWriter` reports a failed upload that way) hides it from `source()`, so
/// it is unwrapped by hand, as `is_auth_failure` does.
pub(crate) fn is_credential_skip(e: &anyhow::Error) -> bool {
    fn link(e: &(dyn std::error::Error + 'static)) -> bool {
        e.is::<CacheCredentialSkip>()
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
/// client's whole refresh wait is bounded by it: well under the cache's 60s
/// metadata timeout, so a slow source or a sign-in waiting on a browser in
/// another terminal costs one skipped operation, not a timed-out one (D-W5).
/// Every other refresh (a target's, a helper socket's, a nested one) waits at
/// most `W`, and at most its source's `timeout`, while its flight waits on
/// another process's hold of the credential lock (D33). Either way the waiter
/// detaches: the flight runs on and publishes (D-W12).
pub(crate) const LAPSE_LOCK_WAIT: Duration = Duration::from_secs(20);

/// Material the client signs with, and when it lapses.
struct Held {
    client: Arc<ClientMaterial>,
    expires_at: Option<u64>,
    acquired_at: SystemTime,
}

impl Held {
    fn of(client: ClientMaterial, acquired: &Acquired) -> Self {
        Self {
            client: Arc::new(client),
            expires_at: acquired.material.expires_at,
            acquired_at: acquired.acquired_at,
        }
    }

    fn usable_at(&self, now: SystemTime) -> bool {
        // The store's rule, margin included: no copy of it here.
        Material {
            expires_at: self.expires_at,
            ..Material::default()
        }
        .usable_at(now, self.acquired_at)
    }
}

/// What re-runs the source the first fetch chose, with no engine call (D11,
/// D29). Weak: the engine owns the cache set that owns the cell.
struct Refresher {
    engine: Weak<Engine>,
    /// The resolution the first fetch produced the material with, which a
    /// refresh re-runs and walks nothing.
    kept: Arc<crate::engine::credential::Resolution>,
}

/// A failed fetch or refresh, remembered (D37).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Remembered {
    /// The root request it failed in, when known: a refresh under a lock
    /// belongs to none.
    request: Option<String>,
    /// The material store as it stood after the failure.
    store: Option<SystemTime>,
}

/// One credentialed cache's credential: its state and its current material.
/// Shared by the engine, which fetches, and the cache's client, which only
/// reads and refreshes in place (it never starts a first fetch, D11).
pub(crate) struct CacheCredentialCell {
    pub(super) cache: String,
    pub(super) credential: Addr,
    backend_kind: &'static str,
    /// `heph auth login <credential>`, for the warnings.
    remedy: String,
    state: parking_lot::Mutex<CellState>,
    /// Mirrors `state == Enabled`, for the per-request check.
    enabled: AtomicBool,
    material: parking_lot::RwLock<Option<Arc<Held>>>,
    /// Set by the first fetch that enabled the cache.
    refresher: parking_lot::Mutex<Option<Arc<Refresher>>>,
    /// Serializes refreshes: a second operation that finds the material
    /// lapsed waits on the first one's process run, then takes its material.
    refresh_lock: tokio::sync::Mutex<()>,
    /// Set while the cell is disabled by a failed fetch or refresh.
    failure: parking_lot::Mutex<Option<Remembered>>,
    /// How many times a lapse handed the cache back (`unfetch`): part of
    /// the request's fetch memo key, so the request fetches again.
    unfetched: AtomicU64,
    /// One per [`CacheSkipReason`], in [`CacheSkipReason::ALL`]'s order.
    skips: [AtomicU64; CacheSkipReason::ALL.len()],
}

/// The cell's state, and how many first fetches are running (one per
/// request at most, D34).
///
/// Lock order: `state`, then `material`, `refresher`, `failure`.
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
    pub(crate) fn new(cache: &str, credential: &Addr, backend_kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            cache: cache.to_owned(),
            credential: credential.clone(),
            backend_kind,
            remedy: format!("heph auth login {}", credential.format()),
            state: parking_lot::Mutex::new(CellState {
                state: CacheCredentialState::NotBootstrapped,
                fetchers: 0,
                reported: false,
            }),
            enabled: AtomicBool::new(false),
            material: parking_lot::RwLock::new(None),
            refresher: parking_lot::Mutex::new(None),
            refresh_lock: tokio::sync::Mutex::new(()),
            failure: parking_lot::Mutex::new(None),
            unfetched: AtomicU64::new(0),
            skips: Default::default(),
        })
    }

    /// The cell for `def`, when it names a credential.
    pub(crate) fn for_def(def: &crate::engine::RemoteCacheDef) -> Option<Arc<Self>> {
        def.credential
            .as_ref()
            .map(|addr| Self::new(&def.name, addr, def.backend_kind()))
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

    /// Whether the remembered failure lets `request` fetch again: only
    /// another root request, and only once the material store changed (D37).
    /// No memory (a kind mismatch) never does.
    fn retryable(&self, request: &str, home: &std::path::Path) -> bool {
        self.failure
            .lock()
            .as_ref()
            .is_some_and(|f| f.request.as_deref() != Some(request) && f.store != store_stamp(home))
    }

    /// An enabled cell holding a bearer that never lapses.
    #[cfg(test)]
    pub(crate) fn enabled_for_tests(cache: &str, credential: &Addr) -> Arc<Self> {
        let cell = Self::new(cache, credential, "http");
        cell.enabled.store(true, Ordering::Release);
        cell.state.lock().state = CacheCredentialState::Enabled;
        *cell.material.write() = Some(Arc::new(Held {
            client: Arc::new(ClientMaterial::Bearer("T".into())),
            expires_at: None,
            acquired_at: SystemTime::now(),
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
    fn usable(&self, now: SystemTime) -> Option<Arc<ClientMaterial>> {
        self.material
            .read()
            .as_ref()
            .filter(|held| held.usable_at(now))
            .map(|held| Arc::clone(&held.client))
    }

    /// The material for one operation of the cache's client.
    ///
    /// Usable material is returned as it is. Lapsed material is refreshed in
    /// place: the source the first fetch chose re-runs in the sandbox this
    /// engine kept for it, resolving nothing through the engine and taking no
    /// result lock (D11, D29). The operation skips the cache instead, never
    /// failing on it, when there is nothing to re-run in (`lapsed_under_lock`,
    /// and the next pre-lock point makes a first fetch), when another process
    /// the refresh has no material within `W` (`credential_busy`; it detaches
    /// and the flight publishes for a later operation),
    /// or when the refresh failed: that disables the cache, remembered until
    /// the material store changes (D37).
    pub(super) async fn material_for_op(&self) -> object_store::Result<Arc<ClientMaterial>> {
        if let Some(client) = self.usable(SystemTime::now()) {
            return Ok(client);
        }
        if !self.enabled() {
            return Err(self.skip(self.not_enabled()));
        }
        let Some(refresher) = self.refresher.lock().clone() else {
            self.unfetch();
            return Err(self.skip(CacheSkipReason::LapsedUnderLock));
        };
        // One refresh at a time: a second operation waits on the first one's
        // process run, bounded by the source's timeout, then takes its result.
        let _serial = self.refresh_lock.lock().await;
        if let Some(client) = self.usable(SystemTime::now()) {
            return Ok(client);
        }
        if !self.enabled() {
            return Err(self.skip(self.not_enabled()));
        }
        let Some(engine) = refresher.engine.upgrade() else {
            self.unfetch();
            return Err(self.skip(CacheSkipReason::LapsedUnderLock));
        };
        let rerun = engine
            .rerun_without_engine(&self.credential, &refresher.kept, engine.lapse_lock_wait())
            .await;
        match rerun {
            Ok(Rerun::Acquired(acquired)) => {
                match client_material(self.backend_kind, &acquired.material) {
                    Ok(client) => {
                        let held = Held::of(client, &acquired);
                        let client = Arc::clone(&held.client);
                        *self.material.write() = Some(Arc::new(held));
                        Ok(client)
                    }
                    Err(mismatch) => {
                        self.disable_enabled(
                            CacheDisablePhase::Kind,
                            format!("does not fit the cache: {mismatch}"),
                            None,
                        );
                        Err(self.skip(CacheSkipReason::Disabled))
                    }
                }
            }
            Ok(Rerun::Cannot) => {
                self.unfetch();
                Err(self.skip(CacheSkipReason::LapsedUnderLock))
            }
            Ok(Rerun::Busy) => Err(self.skip(CacheSkipReason::CredentialBusy)),
            // Its own request is never cancelled; a cancellation from below
            // is not a failure to remember (D30).
            // Remembered only when the flight marked it as the source's own
            // failure in a refresh (I-W6). Anything else (a first fetch it
            // joined that failed, a nested credential that had no material,
            // a flight that panicked) does not say the source fails: this
            // one operation skips, and the next one refreshes again.
            Err(e)
                if hplugin::error::is_cancelled(&e)
                    || !crate::engine::credential::remembered_failure(&e, &self.credential) =>
            {
                tracing::debug!(
                    credential = %self.credential,
                    error = %hcore::hmemoizer::chain_message(&e),
                    "cache credential refresh failed with nothing to remember; skipping one \
                     operation"
                );
                Err(self.skip(CacheSkipReason::CredentialBusy))
            }
            Err(e) => {
                let (line, _) =
                    crate::engine::remote_cache::one_line(&hcore::hmemoizer::chain_message(&e));
                self.disable_enabled(
                    CacheDisablePhase::Refresh,
                    format!("could not be refreshed ({line})"),
                    Some(Remembered {
                        request: None,
                        store: store_stamp(&engine.home),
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
        *self.refresher.lock() = None;
        self.unfetched.fetch_add(1, Ordering::Relaxed);
        st.state = CacheCredentialState::NotBootstrapped;
    }

    /// Disable an enabled cache whose refresh failed. A cell that is no
    /// longer enabled (another operation unfetched or disabled it first) is
    /// left as it is.
    fn disable_enabled(
        &self,
        phase: CacheDisablePhase,
        reason: String,
        failure: Option<Remembered>,
    ) {
        let mut st = self.state.lock();
        if st.state == CacheCredentialState::Enabled {
            self.disable_locked(&mut st, phase, reason, failure);
        }
    }

    /// Disable the cache for the rest of the run, with the one warning naming
    /// the sign-in command when signing in can help. `failure` is what lets a
    /// later root request fetch again once the material store changed (D37);
    /// `None` never does. The typed event goes out through
    /// [`Self::take_disable_report`].
    fn disable_locked(
        &self,
        st: &mut CellState,
        phase: CacheDisablePhase,
        reason: String,
        failure: Option<Remembered>,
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
        *self.refresher.lock() = None;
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
    fn enable(self, held: Held, refresher: Option<Arc<Refresher>>) {
        let cell = &self.cell;
        let mut st = cell.state.lock();
        if st.state != CacheCredentialState::Fetching {
            return;
        }
        *cell.material.write() = Some(Arc::new(held));
        *cell.refresher.lock() = refresher;
        st.state = CacheCredentialState::Enabled;
        cell.enabled.store(true, Ordering::Release);
    }

    /// Disable the cell unless another request settled it first.
    fn disable(self, phase: CacheDisablePhase, reason: String, failure: Option<Remembered>) {
        let mut st = self.cell.state.lock();
        if st.state == CacheCredentialState::Fetching {
            self.cell.disable_locked(&mut st, phase, reason, failure);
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

/// Builds a provider asked for through its executor (`abi.rs`'s
/// `ProviderExecutor::result`), in flight across the engine: the one way a
/// closure walk, which reads specs and defs, can come to wait on a target's
/// run, and so on a frame waiting on the walk (D36). See
/// [`Engine::wait_for_walk`].
#[derive(Debug)]
pub(crate) struct ProviderBuilds {
    in_flight: std::sync::atomic::AtomicUsize,
    /// Bumped as each build starts: a waiter subscribed before reading
    /// `in_flight` sees every build that starts after it read zero.
    started: tokio::sync::watch::Sender<u64>,
}

impl Default for ProviderBuilds {
    fn default() -> Self {
        Self {
            in_flight: std::sync::atomic::AtomicUsize::new(0),
            started: tokio::sync::watch::Sender::new(0),
        }
    }
}

impl ProviderBuilds {
    /// Count a build in flight until the guard drops.
    pub(crate) fn enter(&self) -> ProviderBuild<'_> {
        // In flight first, then announced: a waiter that subscribed before
        // the announcement and read zero sees the announcement.
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        self.started.send_modify(|n| *n = n.wrapping_add(1));
        ProviderBuild(self)
    }
}

/// One provider build in flight; see [`ProviderBuilds::enter`].
pub(crate) struct ProviderBuild<'a>(&'a ProviderBuilds);

impl Drop for ProviderBuild<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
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

/// Wait for a closure walk to end (`ended`) from a target's frame, while
/// that cannot deadlock: `true` once it ended, `false` to skip the cache
/// instead (`closure_pending`) because a provider build is in flight or
/// starts, or the request is cancelled. See [`Engine::wait_for_walk`] for
/// why. No clock: a walk that takes long is waited for as long as it takes.
async fn wait_for_walk_unless_building(
    builds: &ProviderBuilds,
    ctoken: &StdCancellationToken,
    mut ended: tokio::sync::watch::Receiver<()>,
) -> bool {
    use hcore::hasync::Cancellable as _;
    // Subscribed before reading the count: a build that starts after the
    // read is announced after the subscription, and wakes the select.
    let mut started = builds.started.subscribe();
    if builds.in_flight.load(Ordering::SeqCst) > 0 {
        return false;
    }
    tokio::select! {
        biased;
        () = ctoken.cancelled() => false,
        // Nothing is ever sent: `Err` is the slot dropped, the walk ended
        // (recorded, failed or abandoned).
        _ = ended.changed() => true,
        _ = started.changed() => false,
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
    /// `remote` is whether the target looks in the remote cache at all; one
    /// that does not (remote off, `max_age_local`) never fetches.
    ///
    /// The request's first such frame starts the credential's closure walk
    /// (D36), in a task of its own: the walk never runs in a target's frame,
    /// which it might come to wait on. A target in the closure set skips the
    /// cache, since the fetch may wait on it; one outside it waits for the
    /// request's one fetch, holding no lock. Another request's fetch is never
    /// waited on (D34): a request fetches on its own edges.
    ///
    /// While the walk runs, a target waits for it only when that cannot
    /// deadlock, and otherwise skips the cache (`closure_pending`): see
    /// [`Self::wait_for_walk`]. A target built under the walk never waits.
    /// A skip there is for the lookup only: the target's upload asks again
    /// ([`Self::bootstrap_cache_credentials_for_upload`]).
    ///
    /// Never fails the target (I12): a failed fetch disables the cache with a
    /// warning naming the sign-in command, and is remembered: no later lookup
    /// in this root request fetches again, nor one in a later request until
    /// the material store changed (D37).
    pub(crate) async fn bootstrap_cache_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        remote: bool,
    ) {
        if remote {
            self.bootstrap_at(rs, target, Point::PreLock).await;
        }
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
    pub(crate) async fn bootstrap_cache_credentials_for_upload(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
    ) {
        self.bootstrap_at(rs, target, Point::Upload).await;
    }

    async fn bootstrap_at(self: &Arc<Self>, rs: &Arc<RequestState>, target: &Addr, point: Point) {
        let count = point == Point::PreLock;
        let mut done: Vec<&Addr> = Vec::new();
        for cell in self.remote_caches.credential_cells() {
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
                    cell.count_skip(CacheSkipReason::Disabled);
                }
                continue;
            }
            done.push(credential);
            let marked = rs.under_closure_walk(credential);
            let mut verdict = closures.verdict(target, credential, marked, true);
            if let Verdict::Pending { start, ended } = verdict {
                if start {
                    self.spawn_closure_walk(rs, credential);
                }
                tracing::debug!(target_addr = %target, credential = %credential, ?point, "waiting for the cache credential's closure walk");
                let ended = match point {
                    Point::PreLock => self.wait_for_walk(rs, ended).await,
                    Point::Upload => wait_for_walk_detached(rs.ctoken(), ended).await,
                };
                verdict = if ended {
                    // Asked once more, never to wait again: a walk still
                    // unknown (abandoned) skips.
                    closures.verdict(target, credential, marked, false)
                } else {
                    if point == Point::PreLock {
                        closures.release(credential, target);
                    }
                    Verdict::Skip(CacheSkipReason::ClosurePending)
                };
            }
            match verdict {
                Verdict::Skip(reason) => {
                    if count {
                        self.count_skips(credential, reason);
                    }
                }
                // `may_wait: false` never answers this.
                Verdict::Pending { .. } => {
                    if count {
                        self.count_skips(credential, CacheSkipReason::ClosurePending);
                    }
                }
                Verdict::Fetch => {
                    // The edge target → credential, the one a waiter on the
                    // request's fetch would otherwise not have: a target the
                    // walk missed that the fetch reaches is a cycle here, and
                    // skips rather than waits on itself.
                    if rs.track_dep(credential).is_err() {
                        if count {
                            self.count_skips(credential, CacheSkipReason::Closure);
                        }
                        continue;
                    }
                    // One fetch per request, until a lapse hands the cache
                    // back (D33): then the request fetches again.
                    let unfetched: u64 = self
                        .remote_caches
                        .credential_cells()
                        .filter(|c| c.credential == *credential)
                        .map(|c| c.unfetched.load(Ordering::Relaxed))
                        .sum();
                    let fetched = rs
                        .data
                        .mem_cache_fetch
                        .once(
                            format!("{credential}#{unfetched}"),
                            enclose::enclose!((self => engine, rs, credential.clone() => credential) move || async move {
                                engine.first_fetch(&rs, &credential).await;
                                Ok(())
                            }),
                        )
                        .await;
                    // The fetch settles the cell itself and never fails; an
                    // error here is the memo's own (an abandoned fetch), and
                    // the lookup goes on without the cache.
                    if let Err(e) = fetched {
                        tracing::debug!(credential = %credential, error = %e, "cache credential fetch abandoned");
                    }
                    // A fetch that turned the cache off: this target's lookup
                    // skips it too, as every later one does above.
                    for cell in self.remote_caches.credential_cells() {
                        if count && cell.credential == *credential && cell.is_disabled() {
                            cell.count_skip(CacheSkipReason::Disabled);
                        }
                    }
                }
            }
        }
    }

    fn count_skips(&self, credential: &Addr, reason: CacheSkipReason) {
        for cell in self.remote_caches.credential_cells() {
            if cell.credential == *credential && !cell.enabled() {
                cell.count_skip(reason);
            }
        }
    }

    /// The first fetch of `credential` on this request, settling every cache
    /// that names it. A failure is remembered against this request and the
    /// store as it stands (D37).
    async fn first_fetch(self: &Arc<Self>, rs: &Arc<RequestState>, credential: &Addr) {
        let request = rs.request_id();
        let claims: Vec<(Arc<CacheCredentialCell>, FetchClaim)> = self
            .remote_caches
            .credential_cells()
            .filter(|c| c.credential == *credential)
            .filter_map(|c| {
                c.claim(request, &self.home)
                    .map(|claim| (Arc::clone(c), claim))
            })
            .collect();
        if claims.is_empty() {
            return;
        }
        // Under the fetch's scope (D30): the tools it builds report as the
        // fetch's work, on the requester's stream and cancel token.
        let fetched = self
            .acquire_credential(&rs.for_cache_fetch(credential), credential, &Chain::root())
            .await;
        // What a lapse re-runs, installed with the material (D29).
        let refresher = match &fetched {
            Ok(acquired) => self.refresher(acquired).map(Arc::new),
            Err(_) => None,
        };
        for (cell, claim) in claims {
            match &fetched {
                Ok(acquired) => match client_material(cell.backend_kind, &acquired.material) {
                    Ok(client) => claim.enable(Held::of(client, acquired), refresher.clone()),
                    Err(mismatch) => claim.disable(
                        CacheDisablePhase::Kind,
                        format!("does not fit the cache: {mismatch}"),
                        None,
                    ),
                },
                // Cancelled: the claim's drop puts the cell back, and nothing
                // is remembered as a failure (D30).
                Err(e)
                    if hplugin::error::is_cancelled(e)
                        || hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) => {}
                // The fetch reached a target that waits on it: a requester is
                // in the credential's closure after all, reached through the
                // dependencies of a target a provider's executor built, which
                // the walk does not see. Not the credential's failure: the
                // claim's drop puts the cell back, nothing is remembered, and
                // the lookup (or upload) skips as a member of the set would.
                Err(e) if hcore::hmemoizer::find::<CycleError>(e).is_some() => {
                    cell.count_skip(CacheSkipReason::Closure);
                    tracing::debug!(credential = %credential, error = %e, "cache credential fetch reached its requester");
                }
                Err(e) => {
                    let (line, _) =
                        crate::engine::remote_cache::one_line(&hcore::hmemoizer::chain_message(e));
                    claim.disable(
                        CacheDisablePhase::Acquire,
                        format!("could not be acquired ({line})"),
                        Some(Remembered {
                            request: Some(request.clone()),
                            store: store_stamp(&self.home),
                        }),
                    );
                }
            }
        }
        self.report_cache_disables(rs);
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

    /// Wait for a closure walk to end (`ended`), when that cannot deadlock:
    /// `true` once it ended, `false` to skip the cache instead
    /// (`closure_pending`).
    ///
    /// There is no clock: the frame waits for as long as the walk takes. A
    /// slow walk (a large package to evaluate, a provider's `get` doing
    /// network work) costs that time, and every waiter then reads the remote
    /// cache instead of rebuilding what it could have downloaded.
    ///
    /// Why this cannot deadlock. A deadlock needs a chain of waits from the
    /// walk back to this frame.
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
    /// build through its executor (`ProviderExecutor::result`, counted in
    /// [`ProviderBuilds`]): a provider's `get` or `list` building a target
    /// first, the go provider's `_golist` for one.
    ///
    /// So every chain from the walk to this frame (walk → provider `get` →
    /// executor build → … → this frame → walk, the cycle the spec feared)
    /// passes through a provider build in flight on this engine. This frame
    /// waits only while none is: it reads zero before it waits, and leaves
    /// the moment one starts, whatever request or walk it serves. A target
    /// built under the walk itself never gets here (it is marked, and skips).
    /// So the walk never waits on a waiting frame.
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
        ended: tokio::sync::watch::Receiver<()>,
    ) -> bool {
        wait_for_walk_unless_building(&self.provider_builds, rs.ctoken(), ended).await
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
                let (line, _) =
                    crate::engine::remote_cache::one_line(&hcore::hmemoizer::chain_message(&e));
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
        Some(Refresher {
            engine: Arc::downgrade(self),
            kept: acquired.kept.clone()?,
        })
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
    use object_store::client::{HttpError, HttpErrorKind};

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

    /// A lookup waiting on the walk, from its frame (`frame: true`) or its
    /// upload task, spawned so the test can move the clock under it.
    fn waiting(
        builds: &Arc<ProviderBuilds>,
        ctoken: &StdCancellationToken,
        ended: tokio::sync::watch::Receiver<()>,
        frame: bool,
    ) -> tokio::task::JoinHandle<bool> {
        let (builds, ctoken) = (Arc::clone(builds), ctoken.clone());
        tokio::spawn(async move {
            if frame {
                wait_for_walk_unless_building(&builds, &ctoken, ended).await
            } else {
                wait_for_walk_detached(&ctoken, ended).await
            }
        })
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
        let builds = Arc::new(ProviderBuilds::default());
        let ctoken = StdCancellationToken::new();
        let (cred, tool, app) = (addr("//auth:cache"), addr("//tools:cli"), addr("//app:a"));
        let ended = second_lookup(&closures, &cred, &app);
        let frame = waiting(&builds, &ctoken, ended.clone(), true);
        let upload = waiting(&builds, &ctoken, ended, false);
        settle().await;
        tokio::time::advance(Duration::from_secs(3600)).await;
        settle().await;
        assert!(!frame.is_finished(), "the frame still waits after an hour");
        assert!(
            !upload.is_finished(),
            "the upload still waits after an hour"
        );
        closures.finish(&cred, HashSet::from([tool]), false);
        assert!(frame.await.expect("join"), "the walk's end ends the wait");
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
        let builds = Arc::new(ProviderBuilds::default());
        let ctoken = StdCancellationToken::new();
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));

        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);
        let frame = waiting(&builds, &ctoken, ended.clone(), true);
        let upload = waiting(&builds, &ctoken, ended, false);
        settle().await;
        closures.finish(&cred, HashSet::new(), true);
        assert!(frame.await.expect("join"));
        assert!(upload.await.expect("join"));
        assert!(skipped(
            &closures.verdict(&app, &cred, false, false),
            CacheSkipReason::ClosureFailed
        ));

        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);
        let frame = waiting(&builds, &ctoken, ended.clone(), true);
        let upload = waiting(&builds, &ctoken, ended, false);
        settle().await;
        closures.abandon(&cred);
        assert!(frame.await.expect("join"));
        assert!(upload.await.expect("join"));
        assert!(skipped(
            &closures.verdict(&app, &cred, false, false),
            CacheSkipReason::ClosurePending
        ));
    }

    /// The wait's two other ends: the request's cancellation (frame and
    /// upload), and, for a frame only, a provider build in flight when it
    /// would start or starting while it waits (the deadlock guard).
    #[tokio::test(start_paused = true)]
    async fn the_walks_wait_ends_on_cancellation_or_a_provider_build() {
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));
        let closures = CacheClosures::default();
        let ended = second_lookup(&closures, &cred, &app);
        let builds = Arc::new(ProviderBuilds::default());

        let ctoken = StdCancellationToken::new();
        let frame = waiting(&builds, &ctoken, ended.clone(), true);
        let upload = waiting(&builds, &ctoken, ended.clone(), false);
        settle().await;
        ctoken.cancel();
        assert!(!frame.await.expect("join"), "cancelled: skip");
        assert!(!upload.await.expect("join"), "cancelled: skip");

        let ctoken = StdCancellationToken::new();
        {
            let _build = builds.enter();
            let frame = waiting(&builds, &ctoken, ended.clone(), true);
            assert!(!frame.await.expect("join"), "a build in flight: no wait");
        }
        let frame = waiting(&builds, &ctoken, ended.clone(), true);
        let upload = waiting(&builds, &ctoken, ended, false);
        settle().await;
        let build = builds.enter();
        assert!(
            !frame.await.expect("join"),
            "a build started: the frame leaves"
        );
        drop(build);
        settle().await;
        assert!(
            !upload.is_finished(),
            "an upload task is no frame: it waits through the build"
        );
        closures.finish(&cred, HashSet::new(), false);
        assert!(upload.await.expect("join"));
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
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let home = hcore::fsutil::tempdir().expect("home");
        let claim = cell.claim("r1", home.path()).expect("first claim");
        // Another request fetches on its own edges rather than wait (D34).
        let other = cell
            .claim("r2", home.path())
            .expect("a second request's claim");
        drop(claim);
        assert_eq!(cell.state(), CacheCredentialState::Fetching);
        drop(other);
        assert_eq!(cell.state(), CacheCredentialState::NotBootstrapped);

        let first = cell.claim("r1", home.path()).expect("claim");
        let second = cell.claim("r2", home.path()).expect("claim");
        first.enable(
            Held {
                client: Arc::new(ClientMaterial::Bearer("t".into())),
                expires_at: None,
                acquired_at: SystemTime::now(),
            },
            None,
        );
        second.disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(Remembered {
                request: Some("r2".into()),
                store: store_stamp(home.path()),
            }),
        );
        assert!(cell.enabled(), "the first to settle wins");
        assert!(
            cell.claim("r3", home.path()).is_none(),
            "an enabled cache is not fetched again"
        );

        let cell = CacheCredentialCell::new("main", &addr, "http");

        cell.claim("r1", home.path()).expect("claim again").disable(
            CacheDisablePhase::Kind,
            "does not fit (x)".into(),
            None,
        );
        assert!(
            cell.claim("r2", home.path()).is_none(),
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
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let home = hcore::fsutil::tempdir().expect("home");
        assert!(cell.take_disable_report().is_none(), "not disabled");
        cell.claim("r1", home.path()).expect("claim").disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(Remembered {
                request: Some("r1".into()),
                store: None,
            }),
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
        *cell.failure.lock() = Some(Remembered {
            request: Some("r1".into()),
            store: Some(SystemTime::UNIX_EPOCH),
        });
        let store = crate::engine::credential_store::store_root(home.path());
        std::fs::create_dir_all(&store).expect("store dir");
        cell.claim("r2", home.path()).expect("retry").disable(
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
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let home = hcore::fsutil::tempdir().expect("home");
        let failed_in = |request: &str| Remembered {
            request: Some(request.to_owned()),
            store: store_stamp(home.path()),
        };
        cell.claim("r1", home.path()).expect("claim").disable(
            CacheDisablePhase::Acquire,
            "could not be acquired (x)".into(),
            Some(failed_in("r1")),
        );
        assert!(cell.claim("r1", home.path()).is_none(), "same request");
        assert!(
            cell.claim("r2", home.path()).is_none(),
            "another request, the store unchanged"
        );

        // `heph auth login` writes the store.
        let store = crate::engine::credential_store::store_root(home.path());
        std::fs::create_dir_all(&store).expect("store dir");
        assert!(
            cell.claim("r1", home.path()).is_none(),
            "the request it failed in never fetches again"
        );
        let claim = cell.claim("r2", home.path()).expect("the store changed");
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

    /// D33: lapsed material with nothing to re-run it in skips the operation
    /// as `lapsed_under_lock`, and hands the cache back to the next pre-lock
    /// point; the skip is typed through the client's error.
    #[tokio::test]
    async fn a_lapse_with_no_refresher_skips_and_unfetches() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let home = hcore::fsutil::tempdir().expect("home");
        let lapsed = Acquired {
            material: Material {
                expires_at: Some(1),
                ..material(&[("token", "T")])
            },
            source: "exec(sh)".into(),
            source_index: 0,
            acquired_at: SystemTime::UNIX_EPOCH,
            key: "k".into(),
            from_disk: true,
            kept: None,
        };
        let client = client_material("http", &lapsed.material).expect("bearer");
        cell.claim("r1", home.path())
            .expect("claim")
            .enable(Held::of(client, &lapsed), None);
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
        let cell = CacheCredentialCell::new("main", &addr, "http");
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
}
