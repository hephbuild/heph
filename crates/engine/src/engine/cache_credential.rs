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
//! Everything that maps a credential's material onto a cache client lives in
//! [`client_material`] and the providers below it: the one place that knows the
//! field names of each material kind.

use crate::engine::Engine;
use crate::engine::credential::{Acquired, Chain, Material, Rerun};
use crate::engine::driver::targetdef::InputOrigin;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use async_trait::async_trait;
use hbuiltins::plugincredential::{CredentialDef, DRIVER_NAME, SourceKind, parse_declaration};
use hcore::events::BuildEventKind;
pub use hcore::events::CacheDisablePhase;
use hmodel::htaddr::Addr;
use object_store::CredentialProvider;
use object_store::aws::AwsCredential;
use object_store::azure::AzureCredential;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use object_store::gcp::GcpCredential;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// Material in the shape one cache client takes. Never `Debug`-printed with its
/// values: see the manual impl.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ClientMaterial {
    /// `s3://`: an AWS key pair and optional session token.
    Aws {
        key_id: String,
        secret: String,
        token: Option<String>,
    },
    /// `gs://`, `az://`, `http(s)://`: `Authorization: Bearer <token>`.
    Bearer(String),
    /// `http(s)://`: `Authorization: Basic …`.
    Basic { username: String, password: String },
}

impl std::fmt::Debug for ClientMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ClientMaterial::Aws { .. } => "Aws(..)",
            ClientMaterial::Bearer(_) => "Bearer(..)",
            ClientMaterial::Basic { .. } => "Basic(..)",
        })
    }
}

/// The material a cache scheme takes did not come out of the credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KindMismatch {
    /// What the scheme accepts, e.g. `aws` or `bearer or basic`.
    pub accepts: &'static str,
    /// The field names the credential yielded, sorted; never their values.
    pub yielded: Vec<String>,
    /// The first required field that is missing, when a kind was half there.
    pub missing: Option<&'static str>,
}

impl std::fmt::Display for KindMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.accepts.is_empty() {
            return f.write_str("this kind of cache takes no credential");
        }
        write!(f, "the cache takes {} material", self.accepts)?;
        match &self.missing {
            Some(missing) => write!(f, "; the credential has no `{missing}`")?,
            None => write!(
                f,
                "; the credential yielded {}",
                if self.yielded.is_empty() {
                    "no fields".to_owned()
                } else {
                    format!("fields [{}]", self.yielded.join(", "))
                }
            )?,
        }
        Ok(())
    }
}

impl std::error::Error for KindMismatch {}

/// The first of `names` that `material` has a field for.
fn field<'m>(material: &'m Material, names: &[&str]) -> Option<&'m String> {
    names.iter().find_map(|n| material.fields.get(*n))
}

/// Map `material` onto the client for `backend_kind` (see
/// [`RemoteCacheDef::backend_kind`](crate::engine::RemoteCacheDef::backend_kind)).
///
/// The kind check of I14, typed structurally from the field names until
/// sources declare their kind: `aws` is `access_key_id` and
/// `secret_access_key` (PascalCase too) with an optional `session_token`;
/// `bearer` is `token`; `basic` is `username` and `password`.
pub(crate) fn client_material(
    backend_kind: &str,
    material: &Material,
) -> Result<ClientMaterial, KindMismatch> {
    let mismatch = |accepts: &'static str, missing: Option<&'static str>| KindMismatch {
        accepts,
        yielded: material.fields.keys().cloned().collect(),
        missing,
    };
    let bearer = || {
        field(material, &["token"])
            .cloned()
            .map(ClientMaterial::Bearer)
    };
    match backend_kind {
        "s3" => {
            let key_id = field(material, &["access_key_id", "AccessKeyId"]);
            let secret = field(material, &["secret_access_key", "SecretAccessKey"]);
            match (key_id, secret) {
                (Some(key_id), Some(secret)) => Ok(ClientMaterial::Aws {
                    key_id: key_id.clone(),
                    secret: secret.clone(),
                    token: field(material, &["session_token", "SessionToken"]).cloned(),
                }),
                (Some(_), None) => Err(mismatch("aws", Some("secret_access_key"))),
                (None, Some(_)) => Err(mismatch("aws", Some("access_key_id"))),
                (None, None) => Err(mismatch("aws", None)),
            }
        }
        "gcs" | "azure" => bearer().ok_or_else(|| mismatch("bearer", None)),
        "http" => bearer()
            .or_else(|| {
                let username = field(material, &["username"])?;
                let password = field(material, &["password"])?;
                Some(ClientMaterial::Basic {
                    username: username.clone(),
                    password: password.clone(),
                })
            })
            .ok_or_else(|| mismatch("bearer or basic", None)),
        _ => Err(mismatch("", None)),
    }
}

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

/// The bound on a refresh's wait for the cross-process credential lock under
/// a target's lock: well under the cache's 60s metadata timeout, so a sign-in
/// waiting on a browser in another terminal costs one skipped operation, not
/// a timed-out one (D33). A source's shorter `timeout` bounds it further.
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
    /// The declaration as the first fetch read it.
    def: CredentialDef,
    source_index: usize,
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

/// The material store's stamp: its directory's modification time, which
/// every write and removal of an entry moves (entries are replaced, never
/// rewritten in place). `None` when it does not exist.
fn store_stamp(home: &std::path::Path) -> Option<SystemTime> {
    std::fs::metadata(crate::engine::credential_store::store_root(home))
        .and_then(|m| m.modified())
        .ok()
}

/// One credentialed cache's credential: its state and its current material.
/// Shared by the engine, which fetches, and the cache's client, which only
/// reads and refreshes in place (it never starts a first fetch, D11).
pub(crate) struct CacheCredentialCell {
    cache: String,
    credential: Addr,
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
    /// holds the credential lock past [`LAPSE_LOCK_WAIT`] (`credential_busy`),
    /// or when the refresh failed: that disables the cache, remembered until
    /// the material store changes (D37).
    async fn material_for_op(&self) -> object_store::Result<Arc<ClientMaterial>> {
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
            .rerun_without_engine(
                &self.credential,
                &refresher.def,
                refresher.source_index,
                LAPSE_LOCK_WAIT,
            )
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
            Ok(Rerun::NoSandbox) => {
                self.unfetch();
                Err(self.skip(CacheSkipReason::LapsedUnderLock))
            }
            Ok(Rerun::Busy) => Err(self.skip(CacheSkipReason::CredentialBusy)),
            // Its own request is never cancelled; a cancellation from below
            // is not a failure to remember (D30).
            Err(e) if hplugin::error::is_cancelled(&e) => {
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
    /// The walk runs. Nobody waits on it; `joined` collects the targets a
    /// provider's executor built under it, which join the set when it ends.
    Walking {
        joined: Vec<Addr>,
    },
    Known(Arc<Closure>),
}

/// A walk's terminal outcome on one request.
struct Closure {
    /// Every target the credential's fetch can reach, and those built under
    /// the walk.
    members: parking_lot::Mutex<HashSet<Addr>>,
    /// The walk found a cycle or could not finish: the cache is off for the
    /// request.
    failed: bool,
}

/// What a target's pre-lock point does about one cache credential.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Make (or wait for, within the request) the first fetch.
    Fetch,
    /// Walk the closure first: this frame is the request's first.
    Walk,
    Skip(CacheSkipReason),
}

impl CacheClosures {
    /// `marked`: the target is resolved under this credential's walk, i.e.
    /// built by a provider's executor during it.
    fn verdict(&self, target: &Addr, credential: &Addr, marked: bool) -> Verdict {
        let mut map = self.0.lock();
        match map.get_mut(credential) {
            // A frame left over from a walk that was cancelled: the next
            // unmarked lookup walks again.
            None if marked => Verdict::Skip(CacheSkipReason::ClosurePending),
            None => {
                map.insert(
                    credential.clone(),
                    ClosureSlot::Walking { joined: Vec::new() },
                );
                Verdict::Walk
            }
            Some(ClosureSlot::Walking { joined }) => {
                if marked {
                    joined.push(target.clone());
                }
                Verdict::Skip(CacheSkipReason::ClosurePending)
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

    /// Record the walk's outcome, with the targets that joined while it ran.
    fn finish(&self, credential: &Addr, mut members: HashSet<Addr>, failed: bool) {
        let mut map = self.0.lock();
        if let Some(ClosureSlot::Walking { joined }) = map.remove(credential) {
            members.extend(joined);
        }
        map.insert(
            credential.clone(),
            ClosureSlot::Known(Arc::new(Closure {
                members: parking_lot::Mutex::new(members),
                failed,
            })),
        );
    }

    /// Forget a walk that did not finish (cancelled): the set is unknown and
    /// the next lookup walks again (D30).
    fn abandon(&self, credential: &Addr) {
        let mut map = self.0.lock();
        if matches!(map.get(credential), Some(ClosureSlot::Walking { .. })) {
            map.remove(credential);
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

/// Puts a walk back to unknown unless it finished.
struct WalkGuard<'a> {
    closures: &'a CacheClosures,
    credential: &'a Addr,
    done: bool,
}

impl Drop for WalkGuard<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.closures.abandon(self.credential);
        }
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
    /// The request's first such frame walks the credential's closure (D36).
    /// A target in the closure set skips the cache, since the fetch may wait
    /// on it; one outside it waits for the request's one fetch, holding no
    /// lock. Nobody waits on the walk: while it runs, a lookup skips the
    /// cache. Another request's fetch is never waited on either (D34): a
    /// request fetches on its own edges.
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
        if !remote {
            return;
        }
        let mut done: Vec<&Addr> = Vec::new();
        for cell in self.remote_caches.credential_cells() {
            let credential = &cell.credential;
            if done.contains(&credential) || !cell.needs_fetch(rs.request_id(), &self.home) {
                continue;
            }
            done.push(credential);
            let closures = &rs.data.cache_closures;
            let marked = rs.under_closure_walk(credential);
            let mut verdict = closures.verdict(target, credential, marked);
            if matches!(verdict, Verdict::Walk) {
                if !self.walk_and_record(rs, credential).await {
                    // Cancelled: the set is unknown again (D30).
                    continue;
                }
                verdict = closures.verdict(target, credential, marked);
            }
            match verdict {
                Verdict::Skip(reason) => self.count_skips(credential, reason),
                // Only after a walk that recorded nothing, which returned
                // above.
                Verdict::Walk => closures.abandon(credential),
                Verdict::Fetch => {
                    // The edge target → credential, the one a waiter on the
                    // request's fetch would otherwise not have: a target the
                    // walk missed that the fetch reaches is a cycle here, and
                    // skips rather than waits on itself.
                    if rs.track_dep(credential).is_err() {
                        self.count_skips(credential, CacheSkipReason::Closure);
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
            Ok(acquired) => self.refresher(rs, credential, acquired).await.map(Arc::new),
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

    /// Walk `credential`'s closure on this request and record the outcome. A
    /// cycle or a failure turns the cache off for the request, reported once;
    /// a cancelled walk records nothing and returns `false`.
    async fn walk_and_record(self: &Arc<Self>, rs: &Arc<RequestState>, credential: &Addr) -> bool {
        let closures = &rs.data.cache_closures;
        let mut guard = WalkGuard {
            closures,
            credential,
            done: false,
        };
        let walked = self.walk_closure(rs, credential).await;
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
        guard.done = true;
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
    /// provider's executor builds meanwhile joins the set.
    async fn walk_closure(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
    ) -> anyhow::Result<Result<HashSet<Addr>, ClosureCycle>> {
        let wrs = rs.for_closure_walk(credential);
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
            let edges = self.closure_edges(&wrs, &node).await.with_context(|| {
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
            match &source.kind {
                SourceKind::Exec { tools, runner, .. } => {
                    for tool in tools {
                        edges.push(edge(
                            crate::engine::credential::parse_tool(tool, node)?.r#ref,
                        ));
                    }
                    if let Some(runner) = runner {
                        edges.push(edge(self.parse_credential_addr(runner, node)?));
                    }
                }
                SourceKind::Target { addr } => {
                    edges.push(edge(self.parse_credential_addr(addr, node)?));
                }
                _ => {}
            }
            for nested in &source.credentials {
                edges.push(edge(self.parse_credential_addr(nested, node)?));
            }
        }
        Ok(edges)
    }

    /// What re-runs `acquired`'s source when its material lapses, read from
    /// the declaration here, at the pre-lock point, so a refresh under a lock
    /// reads nothing through the engine. `None` (the declaration no longer
    /// parses) leaves a lapse to skip the operation.
    async fn refresher(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
        acquired: &Acquired,
    ) -> Option<Refresher> {
        let spec = Arc::clone(self)
            .get_spec(rs.clone(), credential)
            .await
            .ok()?;
        let def = parse_declaration(&spec).ok()?;
        def.sources.get(acquired.source_index)?;
        Some(Refresher {
            engine: Arc::downgrade(self),
            def,
            source_index: acquired.source_index,
        })
    }
}

impl RequestState {
    /// `credential`'s closure set on this request, once walked (D36). For
    /// tests and diagnostics.
    pub fn cache_closure(&self, credential: &Addr) -> Option<Vec<Addr>> {
        self.data.cache_closures.members(credential)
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

fn no_material(cell: &CacheCredentialCell, wanted: &str) -> object_store::Error {
    object_store::Error::Generic {
        store: "remote-cache",
        source: format!(
            "credential {} has no {wanted} material for cache {:?}",
            cell.credential, cell.cache
        )
        .into(),
    }
}

/// `s3://`: the credential's `aws` material.
#[derive(Debug)]
pub(crate) struct CellAwsProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellAwsProvider {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Aws {
                key_id,
                secret,
                token,
            } => Ok(Arc::new(AwsCredential {
                key_id: key_id.clone(),
                secret_key: secret.clone(),
                token: token.clone(),
            })),
            _ => Err(no_material(&self.0, "aws")),
        }
    }
}

/// `gs://`: the credential's bearer token.
#[derive(Debug)]
pub(crate) struct CellGcpProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellGcpProvider {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Bearer(token) => Ok(Arc::new(GcpCredential {
                bearer: token.clone(),
            })),
            _ => Err(no_material(&self.0, "bearer")),
        }
    }
}

/// `az://`: the credential's bearer token.
#[derive(Debug)]
pub(crate) struct CellAzureProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellAzureProvider {
    type Credential = AzureCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AzureCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Bearer(token) => {
                Ok(Arc::new(AzureCredential::BearerToken(token.clone())))
            }
            _ => Err(no_material(&self.0, "bearer")),
        }
    }
}

/// `http(s)://`: object_store's HTTP store signs nothing, so the connector
/// wraps the client it would have built and sets `Authorization` on each
/// request from the credential's current material.
#[derive(Debug)]
pub(crate) struct CellHttpConnector<C> {
    pub(crate) inner: C,
    pub(crate) cell: Arc<CacheCredentialCell>,
}

impl<C: HttpConnector> HttpConnector for CellHttpConnector<C> {
    fn connect(&self, options: &object_store::ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(AuthorizingService {
            inner: self.inner.connect(options)?,
            cell: Arc::clone(&self.cell),
        }))
    }
}

#[derive(Debug)]
struct AuthorizingService {
    inner: HttpClient,
    cell: Arc<CacheCredentialCell>,
}

#[async_trait]
impl HttpService for AuthorizingService {
    async fn call(&self, mut req: HttpRequest) -> Result<HttpResponse, HttpError> {
        // Not retried by the client (`Unknown`): a skip is not a transport
        // failure.
        let material = self
            .cell
            .material_for_op()
            .await
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))?;
        let value = match &*material {
            ClientMaterial::Bearer(token) => format!("Bearer {token}"),
            ClientMaterial::Basic { username, password } => {
                use base64::Engine as _;
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{username}:{password}"))
                )
            }
            _ => {
                return Err(HttpError::new(
                    HttpErrorKind::Unknown,
                    no_material(&self.cell, "bearer or basic"),
                ));
            }
        };
        // The parse error quotes nothing, but is dropped all the same: the
        // value is material.
        let mut value = reqwest::header::HeaderValue::from_str(&value).map_err(
            |_invalid: reqwest::header::InvalidHeaderValue| {
                HttpError::new(
                    HttpErrorKind::Request,
                    no_material(&self.cell, "header-safe"),
                )
            },
        )?;
        value.set_sensitive(true);
        req.headers_mut()
            .insert(reqwest::header::AUTHORIZATION, value);
        self.inner.execute(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material(fields: &[(&str, &str)]) -> Material {
        Material {
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Material::default()
        }
    }

    /// I14, one row per scheme: what each cache kind accepts and refuses.
    #[test]
    fn a_cache_kind_must_fit_its_scheme() {
        let aws = material(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
        let aws_pascal = material(&[
            ("AccessKeyId", "AK"),
            ("SecretAccessKey", "SK"),
            ("SessionToken", "ST"),
        ]);
        let bearer = material(&[("token", "T")]);
        let basic = material(&[("username", "u"), ("password", "p")]);
        let half_aws = material(&[("access_key_id", "AK")]);

        // s3: aws only.
        assert_eq!(
            client_material("s3", &aws),
            Ok(ClientMaterial::Aws {
                key_id: "AK".into(),
                secret: "SK".into(),
                token: None
            })
        );
        assert_eq!(
            client_material("s3", &aws_pascal),
            Ok(ClientMaterial::Aws {
                key_id: "AK".into(),
                secret: "SK".into(),
                token: Some("ST".into())
            })
        );
        let refused = client_material("s3", &bearer).expect_err("bearer-only to s3");
        assert_eq!(refused.accepts, "aws");
        assert_eq!(refused.yielded, vec!["token".to_owned()]);
        let half = client_material("s3", &half_aws).expect_err("half aws");
        assert_eq!(half.missing, Some("secret_access_key"));
        assert!(half.to_string().contains("secret_access_key"), "{half}");

        // gs, az: bearer only.
        for kind in ["gcs", "azure"] {
            assert_eq!(
                client_material(kind, &bearer),
                Ok(ClientMaterial::Bearer("T".into()))
            );
            assert_eq!(
                client_material(kind, &aws)
                    .expect_err("aws to bearer cache")
                    .accepts,
                "bearer"
            );
            assert!(
                client_material(kind, &basic).is_err(),
                "{kind} takes no basic"
            );
        }

        // http(s): bearer, or basic; bearer wins when both are there.
        assert_eq!(
            client_material("http", &bearer),
            Ok(ClientMaterial::Bearer("T".into()))
        );
        assert_eq!(
            client_material("http", &basic),
            Ok(ClientMaterial::Basic {
                username: "u".into(),
                password: "p".into()
            })
        );
        let both = material(&[("token", "T"), ("username", "u"), ("password", "p")]);
        assert_eq!(
            client_material("http", &both),
            Ok(ClientMaterial::Bearer("T".into()))
        );
        assert!(client_material("http", &aws).is_err());
        assert!(client_material("http", &material(&[("username", "u")])).is_err());

        // file, memory: no client, no credential.
        for kind in ["file", "memory", "other"] {
            let e = client_material(kind, &bearer).expect_err("no credential here");
            assert!(e.to_string().contains("takes no credential"), "{e}");
        }
    }

    /// A mismatch names fields, never values.
    #[test]
    fn a_kind_mismatch_never_quotes_material() {
        let secret = "s3cr3t-value";
        let e = client_material("s3", &material(&[("token", secret)])).expect_err("mismatch");
        assert!(!e.to_string().contains(secret), "{e}");
        assert!(!format!("{e:?}").contains(secret), "{e:?}");
        let m = client_material("gcs", &material(&[("token", secret)])).expect("bearer");
        assert!(!format!("{m:?}").contains(secret), "{m:?}");
    }

    fn addr(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    /// D36: nobody waits on the walk; a target built under it joins the set;
    /// a target outside the set fetches, one inside skips.
    #[test]
    fn the_closure_set_answers_each_lookup() {
        let closures = CacheClosures::default();
        let (cred, tool, built, app) = (
            addr("//auth:cache"),
            addr("//tools:cli"),
            addr("//tools:built"),
            addr("//app:a"),
        );
        assert_eq!(closures.verdict(&app, &cred, false), Verdict::Walk);
        assert_eq!(
            closures.verdict(&app, &cred, false),
            Verdict::Skip(CacheSkipReason::ClosurePending),
            "a lookup during the walk skips rather than waits"
        );
        assert_eq!(
            closures.verdict(&built, &cred, true),
            Verdict::Skip(CacheSkipReason::ClosurePending)
        );
        assert_eq!(closures.members(&cred), None, "unknown while walking");
        closures.finish(&cred, HashSet::from([tool.clone()]), false);
        assert_eq!(
            closures.members(&cred),
            Some(vec![built.clone(), tool.clone()])
        );
        assert_eq!(
            closures.verdict(&tool, &cred, false),
            Verdict::Skip(CacheSkipReason::Closure)
        );
        assert_eq!(
            closures.verdict(&built, &cred, false),
            Verdict::Skip(CacheSkipReason::Closure)
        );
        assert_eq!(closures.verdict(&app, &cred, false), Verdict::Fetch);

        let other = addr("//auth:other");
        assert_eq!(closures.verdict(&app, &other, false), Verdict::Walk);
        closures.finish(&other, HashSet::new(), true);
        assert_eq!(
            closures.verdict(&app, &other, false),
            Verdict::Skip(CacheSkipReason::ClosureFailed),
            "a cycle turns the cache off for the request"
        );
    }

    /// D30, D36: a cancelled walk records no set and no outcome, and the next
    /// lookup walks again.
    #[test]
    fn a_cancelled_closure_walk_leaves_the_set_unknown_and_the_next_lookup_walks_again() {
        let closures = CacheClosures::default();
        let (cred, app) = (addr("//auth:cache"), addr("//app:a"));
        assert_eq!(closures.verdict(&app, &cred, false), Verdict::Walk);
        drop(WalkGuard {
            closures: &closures,
            credential: &cred,
            done: false,
        });
        assert_eq!(closures.members(&cred), None);
        assert_eq!(closures.verdict(&app, &cred, false), Verdict::Walk);
        assert_eq!(
            closures.verdict(&app, &addr("//auth:cache2"), true),
            Verdict::Skip(CacheSkipReason::ClosurePending),
            "a frame left over from an abandoned walk does not start one"
        );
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
