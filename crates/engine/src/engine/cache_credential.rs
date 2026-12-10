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
use crate::engine::credential::{Chain, Material};
use crate::engine::driver::targetdef::InputOrigin;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use async_trait::async_trait;
use hbuiltins::plugincredential::{DRIVER_NAME, SourceKind, parse_declaration};
use hmodel::htaddr::Addr;
use object_store::CredentialProvider;
use object_store::aws::AwsCredential;
use object_store::azure::AzureCredential;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use object_store::gcp::GcpCredential;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
        /// `acquire` (the credential could not be acquired) or `kind` (its
        /// material does not fit the cache's scheme).
        phase: &'static str,
        /// One line, never material.
        reason: String,
        /// The command that signs in again, as argv.
        remedy: Vec<String>,
    },
}

/// One credentialed cache's credential: its state and its current material.
/// Shared by the engine, which fetches, and the cache's client, which only
/// reads (it never starts a fetch, D11).
pub(crate) struct CacheCredentialCell {
    cache: String,
    credential: Addr,
    backend_kind: &'static str,
    /// `heph auth login <credential>`, for the warnings.
    remedy: String,
    state: parking_lot::Mutex<CellState>,
    /// Mirrors `state == Enabled`, for the per-request check.
    enabled: AtomicBool,
    material: parking_lot::RwLock<Option<Arc<ClientMaterial>>>,
    skips: SkipCounters,
}

/// The cell's state, and how many first fetches are running (one per
/// request at most, D34).
struct CellState {
    state: CacheCredentialState,
    fetchers: usize,
}

/// Why a target's pre-lock point skipped a credentialed cache that could not
/// serve yet. A skip is never an error: it never reaches the breaker (D33).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    /// The target is in the credential's closure set (D36).
    Closure,
    /// The credential's closure walk is running on this request (D36).
    ClosurePending,
    /// The closure walk found a cycle, or could not finish: the cache is off
    /// for the request.
    ClosureFailed,
}

#[derive(Default)]
struct SkipCounters {
    closure: AtomicU64,
    closure_pending: AtomicU64,
    closure_failed: AtomicU64,
}

/// How many lookups skipped a credentialed cache, by reason, over the
/// engine's life.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
pub struct CacheCredentialSkips {
    pub closure: u64,
    pub closure_pending: u64,
    pub closure_failed: u64,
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
            }),
            enabled: AtomicBool::new(false),
            material: parking_lot::RwLock::new(None),
            skips: SkipCounters::default(),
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

    /// The lookups that skipped this cache, by reason.
    pub(crate) fn skips(&self) -> CacheCredentialSkips {
        CacheCredentialSkips {
            closure: self.skips.closure.load(Ordering::Relaxed),
            closure_pending: self.skips.closure_pending.load(Ordering::Relaxed),
            closure_failed: self.skips.closure_failed.load(Ordering::Relaxed),
        }
    }

    fn count_skip(&self, reason: SkipReason) {
        let counter = match reason {
            SkipReason::Closure => &self.skips.closure,
            SkipReason::ClosurePending => &self.skips.closure_pending,
            SkipReason::ClosureFailed => &self.skips.closure_failed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether the cell is enabled or disabled for good: nothing left to
    /// fetch.
    fn settled(&self) -> bool {
        matches!(
            self.state.lock().state,
            CacheCredentialState::Enabled | CacheCredentialState::Disabled { .. }
        )
    }

    fn current(&self) -> Option<Arc<ClientMaterial>> {
        self.material.read().clone()
    }

    /// Join the first fetch: `None` once the cell is settled. Several
    /// requests may each hold a claim, since a request never waits on
    /// another's fetch (D34); the first to settle wins, and the cell is
    /// `NotBootstrapped` again once every claim dropped unsettled.
    fn claim(self: &Arc<Self>) -> Option<FetchClaim> {
        let mut st = self.state.lock();
        match st.state {
            CacheCredentialState::Enabled | CacheCredentialState::Disabled { .. } => return None,
            CacheCredentialState::NotBootstrapped | CacheCredentialState::Fetching => {}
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
/// back to `NotBootstrapped`, so the next lookup fetches afresh (D30).
struct FetchClaim {
    cell: Arc<CacheCredentialCell>,
}

impl FetchClaim {
    /// Settle the cell with `state` unless another request settled it first.
    fn settle(&self, state: CacheCredentialState) -> bool {
        let mut st = self.cell.state.lock();
        if st.state != CacheCredentialState::Fetching {
            return false;
        }
        st.state = state;
        true
    }

    fn enable(self, material: ClientMaterial) {
        // The material goes in before the state: a reader that sees the
        // cell enabled finds it.
        if self.cell.settled() {
            return;
        }
        *self.cell.material.write() = Some(Arc::new(material));
        if self.settle(CacheCredentialState::Enabled) {
            self.cell.enabled.store(true, Ordering::Release);
        }
    }

    fn disable(self, phase: &'static str, reason: String) {
        let remedy = self
            .cell
            .remedy
            .split(' ')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let settled = self.settle(CacheCredentialState::Disabled {
            phase,
            reason: reason.clone(),
            remedy,
        });
        if !settled {
            return;
        }
        tracing::warn!(
            cache = %self.cell.cache,
            credential = %self.cell.credential,
            phase,
            "remote cache {:?}: credential {} {}; builds continue without it for the rest \
             of this run. To sign in again, run `{}`",
            self.cell.cache,
            self.cell.credential,
            reason,
            self.cell.remedy,
        );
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
    Skip(SkipReason),
}

impl CacheClosures {
    /// `marked`: the target is resolved under this credential's walk, i.e.
    /// built by a provider's executor during it.
    fn verdict(&self, target: &Addr, credential: &Addr, marked: bool) -> Verdict {
        let mut map = self.0.lock();
        match map.get_mut(credential) {
            // A frame left over from a walk that was cancelled: the next
            // unmarked lookup walks again.
            None if marked => Verdict::Skip(SkipReason::ClosurePending),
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
                Verdict::Skip(SkipReason::ClosurePending)
            }
            Some(ClosureSlot::Known(closure)) => {
                if closure.failed {
                    return Verdict::Skip(SkipReason::ClosureFailed);
                }
                let mut members = closure.members.lock();
                if marked {
                    members.insert(target.clone());
                }
                if members.contains(target) {
                    Verdict::Skip(SkipReason::Closure)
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
    /// warning naming the sign-in command.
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
            if cell.settled() || done.contains(&credential) {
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
                        self.count_skips(credential, SkipReason::Closure);
                        continue;
                    }
                    let fetched = rs
                        .data
                        .mem_cache_fetch
                        .once(
                            credential.format(),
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

    fn count_skips(&self, credential: &Addr, reason: SkipReason) {
        for cell in self.remote_caches.credential_cells() {
            if cell.credential == *credential && !cell.enabled() {
                cell.count_skip(reason);
            }
        }
    }

    /// The first fetch of `credential` on this request, settling every cache
    /// that names it.
    async fn first_fetch(self: &Arc<Self>, rs: &Arc<RequestState>, credential: &Addr) {
        let claims: Vec<(Arc<CacheCredentialCell>, FetchClaim)> = self
            .remote_caches
            .credential_cells()
            .filter(|c| c.credential == *credential)
            .filter_map(|c| c.claim().map(|claim| (Arc::clone(c), claim)))
            .collect();
        if claims.is_empty() {
            return;
        }
        let fetched = self
            .acquire_credential(rs, credential, &Chain::root())
            .await;
        for (cell, claim) in claims {
            match &fetched {
                Ok(acquired) => match client_material(cell.backend_kind, &acquired.material) {
                    Ok(material) => claim.enable(material),
                    Err(mismatch) => {
                        claim.disable("kind", format!("does not fit the cache: {mismatch}"))
                    }
                },
                // Cancelled: the claim's drop puts the cell back, and nothing
                // is remembered as a failure (D30).
                Err(e)
                    if hplugin::error::is_cancelled(e)
                        || hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) => {}
                Err(e) => {
                    let (line, _) =
                        crate::engine::remote_cache::one_line(&hcore::hmemoizer::chain_message(e));
                    claim.disable("acquire", format!("could not be acquired ({line})"));
                }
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Aws {
                key_id,
                secret,
                token,
            }) => Ok(Arc::new(AwsCredential {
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => Ok(Arc::new(GcpCredential {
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => {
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
        let value = match self.cell.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => format!("Bearer {token}"),
            Some(ClientMaterial::Basic { username, password }) => {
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
            Verdict::Skip(SkipReason::ClosurePending),
            "a lookup during the walk skips rather than waits"
        );
        assert_eq!(
            closures.verdict(&built, &cred, true),
            Verdict::Skip(SkipReason::ClosurePending)
        );
        assert_eq!(closures.members(&cred), None, "unknown while walking");
        closures.finish(&cred, HashSet::from([tool.clone()]), false);
        assert_eq!(
            closures.members(&cred),
            Some(vec![built.clone(), tool.clone()])
        );
        assert_eq!(
            closures.verdict(&tool, &cred, false),
            Verdict::Skip(SkipReason::Closure)
        );
        assert_eq!(
            closures.verdict(&built, &cred, false),
            Verdict::Skip(SkipReason::Closure)
        );
        assert_eq!(closures.verdict(&app, &cred, false), Verdict::Fetch);

        let other = addr("//auth:other");
        assert_eq!(closures.verdict(&app, &other, false), Verdict::Walk);
        closures.finish(&other, HashSet::new(), true);
        assert_eq!(
            closures.verdict(&app, &other, false),
            Verdict::Skip(SkipReason::ClosureFailed),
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
            Verdict::Skip(SkipReason::ClosurePending),
            "a frame left over from an abandoned walk does not start one"
        );
    }

    #[test]
    fn a_dropped_claim_leaves_the_cell_unbootstrapped_and_a_settled_one_sticks() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let claim = cell.claim().expect("first claim");
        // Another request fetches on its own edges rather than wait (D34).
        let other = cell.claim().expect("a second request's claim");
        drop(claim);
        assert_eq!(cell.state(), CacheCredentialState::Fetching);
        drop(other);
        assert_eq!(cell.state(), CacheCredentialState::NotBootstrapped);

        let first = cell.claim().expect("claim");
        let second = cell.claim().expect("claim");
        first.enable(ClientMaterial::Bearer("t".into()));
        second.disable("acquire", "could not be acquired (x)".into());
        assert!(cell.enabled(), "the first to settle wins");
        assert!(
            cell.claim().is_none(),
            "an enabled cache is not fetched again"
        );

        let cell = CacheCredentialCell::new("main", &addr, "http");

        cell.claim()
            .expect("claim again")
            .disable("acquire", "could not be acquired (x)".into());
        assert!(
            cell.claim().is_none(),
            "a disabled cache is not fetched again"
        );
        assert!(!cell.enabled());
        match cell.state() {
            CacheCredentialState::Disabled { remedy, .. } => {
                assert_eq!(remedy, ["heph", "auth", "login", "//auth:cache"]);
            }
            other => panic!("not disabled: {other:?}"),
        }
    }
}
