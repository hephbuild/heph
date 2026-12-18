//! Credentials a running target holds, and how their material is refreshed
//! while it runs (R-D2, R-I16).
//!
//! Two levels:
//!
//! - The **cell** ([`CredentialCell`], process-wide, per credential and chain
//!   key) owns what every holder of the credential shares: the material
//!   published last, the refresh in flight ([`CellLive`], one per lapse,
//!   R-I13), the failure memory (D37, held against the entry's own stamp,
//!   R-I7) and the [`Refresher`] the first fetch chose.
//! - A [`LiveCredential`] (per run and credential) owns what the run holds:
//!   its `held` material and the run's redaction and file handles.
//!
//! [`LiveCredential::adopt`] is the only way new material reaches a run.
//! Whatever brought it — the run's own refresh, another run's published in
//! the cell, a fresher store entry — it is scrubbed first, then held, then
//! written into the run's files.

use crate::engine::Engine;
use crate::engine::cache_credential::LAPSE_LOCK_WAIT;
use crate::engine::credential::{
    AcquireFailed, Acquired, AuthRequiredError, Chain, CommandExit, CommandFailedError,
    CredentialCell, CredentialLockBusy, DeclarationChanged, FilesWritten, Material, RenderFailed,
    Rerun, RunFiles, RunRedaction, StoreHit, expires_later, redact_adopted,
};
use crate::engine::credential_refresh::Clock;
use crate::engine::credential_store::CredentialStore;
use crate::engine::request_state::RequestState;
use crate::engine::run_log::RunLog;
use futures::FutureExt as _;
use futures::future::{BoxFuture, Shared, WeakShared};
use hbuiltins::plugincredential::{CredentialDef, SourceDecl};
use hmodel::htaddr::Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime};

/// At most this many refresh source runs at once in the process, across
/// credentials (R-I13).
pub const REFRESH_CLI_MAX: usize = 4;

/// The bound on a whole refresh through a source with credentials of its own
/// (R-I5): each lock wait and the source are bounded too, but the nested
/// acquire around them is not.
pub const R_MAX: Duration = Duration::from_secs(120);

/// The permits of [`REFRESH_CLI_MAX`]. Never closed.
static REFRESH_CLI: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(REFRESH_CLI_MAX);

/// A permit of [`REFRESH_CLI_MAX`] for one refresh's source command
/// (R-I13). Taken under the credential lock, once the store was checked
/// again, so nothing but a running command holds one: not a cell or store
/// hit, not a wait on the lock (up to `LAPSE_LOCK_WAIT`), not a nested
/// refresh resolving its declaration and its own credentials. `None` never
/// happens: the semaphore is never closed.
pub(crate) async fn refresh_cli_permit() -> Option<tokio::sync::SemaphorePermit<'static>> {
    REFRESH_CLI.acquire().await.ok()
}

/// Material the cache client signs with, checked against the kinds the
/// cache's backend accepts, and when it lapses.
pub(crate) struct Held {
    /// The whole material, admitted because `fit_kind` found a kind the
    /// backend accepts in it. The kind is not kept: core's HTTP client runs
    /// `fit_kind` again over the same list (`CellHttpConnector`), and a
    /// plugin backend picks from the material by its own `accepts`, the list
    /// `fit_kind` checked here.
    pub(crate) fitted: Arc<Material>,
    pub(crate) expires_at: Option<u64>,
    pub(crate) acquired_at: SystemTime,
    /// The resolution key it was acquired under: the store entry, refresh
    /// in flight and failure memory a lapse shares with every other holder
    /// of the credential (R-I7, R-I13).
    pub(crate) key: String,
}

impl Held {
    pub(crate) fn of(acquired: &Acquired) -> Self {
        Self {
            fitted: Arc::new(acquired.material.clone()),
            expires_at: acquired.material.expires_at,
            acquired_at: acquired.acquired_at,
            key: acquired.key.clone(),
        }
    }

    pub(crate) fn usable_at(&self, now: SystemTime) -> bool {
        // The store's rule, margin included: no copy of it here.
        Material {
            expires_at: self.expires_at,
            ..Material::default()
        }
        .usable_at(now, self.acquired_at)
    }
}

/// A test's stand-in for the engine's re-run of the source.
#[cfg(test)]
pub(crate) type FakeRun = Arc<dyn Fn() -> BoxFuture<'static, anyhow::Result<Rerun>> + Send + Sync>;

/// What re-runs the source the first fetch chose (D11, D29, R-I5). Weak: the
/// engine owns the cells that own it.
pub(crate) struct Refresher {
    pub(crate) engine: Weak<Engine>,
    /// The declaration as the first fetch read it.
    pub(crate) def: CredentialDef,
    pub(crate) source_index: usize,
    /// The keys of the chain the first fetch acquired under (no visited
    /// path, no consumer): a refresh re-runs under them, so it reads and
    /// writes the store entry and cell the first fetch did. Empty for a
    /// credential a target or a cache named.
    pub(crate) chain: Chain,
    /// The first fetch's material was memory-only
    /// ([`Acquired::memory_only`]): a refresh reads no fresher store entry.
    pub(crate) memory_only: bool,
    /// Replaces the engine's re-run, after the path and the permit.
    #[cfg(test)]
    pub(crate) fake: Option<FakeRun>,
    /// Replaces the process's permits.
    #[cfg(test)]
    pub(crate) permits: Option<Arc<tokio::sync::Semaphore>>,
}

/// How a refresh re-runs the chosen source (R-I5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshPath {
    /// No target, no runner, no credentials of its own: the kept def, no
    /// engine call.
    Simple,
    /// Credentials of its own: resolve and acquire them, bounded by
    /// [`R_MAX`].
    Nested,
}

impl Refresher {
    /// `held` is what the first fetch acquired, under `chain`; only the
    /// chain's keys are kept.
    pub(crate) fn new(
        engine: &Arc<Engine>,
        def: CredentialDef,
        held: &Acquired,
        chain: &Chain,
    ) -> Self {
        Self {
            engine: Arc::downgrade(engine),
            def,
            source_index: held.source_index,
            chain: chain.keys_only(),
            memory_only: held.memory_only,
            #[cfg(test)]
            fake: None,
            #[cfg(test)]
            permits: None,
        }
    }

    /// A refresher whose source run is `fake`, with no engine.
    #[cfg(test)]
    pub(crate) fn fake(def: CredentialDef, source_index: usize, fake: FakeRun) -> Self {
        Self {
            engine: Weak::new(),
            memory_only: !def.persist,
            def,
            source_index,
            chain: Chain::root(),
            fake: Some(fake),
            permits: None,
        }
    }

    /// The permits a fake source run waits on: the process's, unless a test
    /// gave this refresher its own. A paused-clock test needs its own: a
    /// wait on a permit another test's runtime holds lets its clock
    /// auto-advance.
    #[cfg(test)]
    fn permits(&self) -> &tokio::sync::Semaphore {
        if let Some(own) = &self.permits {
            return own;
        }
        &REFRESH_CLI
    }

    fn source(&self) -> Option<&SourceDecl> {
        self.def.sources.get(self.source_index)
    }

    /// Whether a refresh re-runs the source with no engine call at all: no
    /// target, no runner, no credentials of its own. The only refresh a
    /// remote-cache operation joins, since it may run while a frame holds
    /// its lock (D11, D29).
    pub(crate) fn runs_without_engine(&self) -> bool {
        self.path() == Ok(RefreshPath::Simple)
    }

    /// How the chosen source refreshes, or why it cannot.
    fn path(&self) -> Result<RefreshPath, CannotRefresh> {
        let Some(source) = self.source() else {
            return Err(CannotRefresh::NoSource);
        };
        // Re-running either resolves a target under the run's result lock
        // (D33), which a refresh never does.
        if source.target().is_some() || source.runner().is_some() {
            return Err(CannotRefresh::TargetSource);
        }
        Ok(if source.credentials.is_empty() {
            RefreshPath::Simple
        } else {
            RefreshPath::Nested
        })
    }

    /// Re-run the source for material expiring at `held`: a store entry
    /// stands in for the run only when it expires later (R-D5), and the
    /// source's command runs under a permit of [`REFRESH_CLI_MAX`]
    /// ([`refresh_cli_permit`]).
    async fn run(&self, addr: &Addr, held: Option<u64>) -> Fetched {
        let path = match self.path() {
            Ok(path) => path,
            Err(cannot) => return Fetched::Cannot(cannot),
        };
        let rerun = self.rerun(addr, path, held);
        match path {
            RefreshPath::Simple => rerun.await,
            // Each lock wait inside is bounded (the nested credentials' too)
            // and so is the source; the bound is on the rest: resolving the
            // declaration, the nested credentials' own sources.
            RefreshPath::Nested => match tokio::time::timeout(R_MAX, rerun).await {
                Ok(fetched) => fetched,
                Err(_) => Fetched::Failed {
                    reason: FailReason::RefreshTimedOut,
                    message: format!(
                        "credential {addr}: the refresh did not finish within {}",
                        hcore::units::format_duration(R_MAX)
                    ),
                    error: None,
                },
            },
        }
    }

    /// [`run`](Self::run)'s re-run of the source along `path`, unbounded.
    async fn rerun(&self, addr: &Addr, path: RefreshPath, held: Option<u64>) -> Fetched {
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            // The fake stands in for the command: it runs under the permit
            // the command would.
            let Ok(_permit) = self.permits().acquire().await else {
                return Fetched::Busy;
            };
            return Fetched::of(addr, fake().await);
        }
        let Some(engine) = self.engine.upgrade() else {
            // The engine is going away: nothing to remember.
            return Fetched::Failed {
                reason: FailReason::Cancelled,
                message: format!("credential {addr}: the engine is shutting down"),
                error: None,
            };
        };
        let rerun = match path {
            RefreshPath::Simple => {
                engine
                    .rerun_without_engine(
                        addr,
                        &self.def,
                        self.source_index,
                        &self.chain,
                        LAPSE_LOCK_WAIT,
                        StoreHit::FresherThan(held),
                    )
                    .await
            }
            RefreshPath::Nested => {
                engine
                    .rerun_nested(
                        addr,
                        &self.def,
                        self.source_index,
                        &self.chain,
                        LAPSE_LOCK_WAIT,
                        held,
                    )
                    .await
            }
        };
        Fetched::of(addr, rerun)
    }
}

/// A failed fetch or refresh, remembered (D37).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remembered {
    /// The root request it failed in, when known: a refresh under a lock
    /// belongs to none.
    pub(crate) request: Option<String>,
    /// The material store as it stood after the failure: for a cache's
    /// failed first fetch, which has no entry of its own, the store root's
    /// stamp; for a refresh, whoever made it, its entry's own (R-I7).
    pub(crate) store: Option<SystemTime>,
}

/// Why a refresh failed (R-D12's reasons a failure carries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailReason {
    /// The source's command did not succeed: its exit code, `None` when a
    /// signal ended it or the source is not a command.
    SourceExit { code: Option<i32> },
    /// The source needs a sign-in.
    LoginRequired { command: String },
    /// The source ran past its own bound.
    TimedOut,
    /// The whole nested refresh ran past [`R_MAX`] (R-I5). Never
    /// remembered: what it waited on may have been another holder, not the
    /// source, so it is retried after the floor. Reported as `timed_out`.
    RefreshTimedOut,
    /// A failure is remembered and the entry has not changed since (R-I7):
    /// no source ran.
    StoreStampUnchanged,
    /// The refresh was stopped. Never remembered (D30).
    Cancelled,
    /// The new material was held, but a presenter could not render the
    /// run's files from it: the old files stay (R-D3).
    RenderFailed,
    /// The new material was held and rendered, but writing the run's files
    /// failed (a full disk, a permission): the old files stay, and the
    /// held material's files are written again after the floor.
    WriteFailed,
    /// The declaration no longer declares the source as the run read it.
    DeclarationChanged,
    /// A failure with no kind of its own: the declaration failing to
    /// resolve, the material failing its kind check (E2), the store
    /// refusing the write. The message says which.
    Other,
}

impl FailReason {
    /// Whether the cell remembers this failure against the entry's stamp
    /// (D37, R-I7). Not a stop (D30), not a bound on a whole nested
    /// refresh, which may have waited on another holder, and not a failure
    /// of the run's own files: none of them is the source's answer.
    fn remembered(&self) -> bool {
        !matches!(
            self,
            Self::Cancelled | Self::RefreshTimedOut | Self::RenderFailed | Self::WriteFailed
        )
    }
}

/// Why a credential's material cannot be refreshed mid-run at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CannotRefresh {
    /// A target or runner-target source: re-running it would resolve a
    /// target under the run's result lock (R-I5).
    TargetSource,
    /// A source with tools whose sandbox this engine did not keep: a
    /// refresh never builds one (D29).
    NoSandbox,
    /// The declaration has no source at the chosen position.
    NoSource,
}

impl std::fmt::Display for CannotRefresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TargetSource => {
                "its source resolves a target, which a refresh under the run's lock never does"
            }
            Self::NoSandbox => {
                "this engine kept no fetch sandbox for its source's tools, and a refresh never \
                 builds one"
            }
            Self::NoSource => "the source the host chose is no longer declared",
        })
    }
}

/// Where adopted material came from (R-D12 `from`). Material another run
/// published in the cell carries where that run got it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// A run of the source.
    Source,
    /// The material store: another process refreshed first.
    Store,
}

impl Origin {
    fn of(a: &Acquired) -> Self {
        if a.from_disk {
            Self::Store
        } else {
            Self::Source
        }
    }
}

/// Why rewriting a run's files failed, from the error's own types: a
/// presenter's ([`RenderFailed`]), else the write's.
fn files_failed(e: &anyhow::Error) -> FailReason {
    if hcore::hmemoizer::find::<RenderFailed>(e).is_some() {
        FailReason::RenderFailed
    } else {
        FailReason::WriteFailed
    }
}

/// What one refresh came to, for the run that asked.
#[derive(Debug)]
pub enum Outcome {
    /// New material was adopted.
    Refreshed {
        from: Origin,
        old_expires_at: Option<u64>,
        new_expires_at: Option<u64>,
        /// What rewriting the run's files did; `None` when the run keeps no
        /// files or was closed.
        written: Option<FilesWritten>,
    },
    /// The source gave material expiring no later than what the run holds
    /// (R-D4).
    StillCurrent,
    Failed {
        reason: FailReason,
        /// For the helper and the log: the error as it was raised. Never
        /// material: a source's errors carry its stderr only.
        message: String,
    },
    /// Another process held the credential lock past its bound (R-I6).
    /// Never remembered.
    Busy,
    CannotRefresh(CannotRefresh),
}

/// What the cell's refresh came to: shared by every waiter.
#[derive(Clone)]
enum Fetched {
    Acquired(Acquired),
    Failed {
        reason: FailReason,
        message: String,
        /// The error as it was raised, typed: what a consumer's first fetch
        /// answers with while it is remembered (D37). `None` for a failure
        /// the refresh itself raised (its bound, a shutdown).
        error: Option<Arc<anyhow::Error>>,
    },
    Busy,
    Cannot(CannotRefresh),
}

impl Fetched {
    fn of(addr: &Addr, rerun: anyhow::Result<Rerun>) -> Self {
        match rerun {
            Ok(Rerun::Acquired(a)) => Self::Acquired(a),
            Ok(Rerun::NoSandbox) => Self::Cannot(CannotRefresh::NoSandbox),
            Ok(Rerun::Busy) => Self::Busy,
            Err(e) if hcore::hmemoizer::find::<CredentialLockBusy>(&e).is_some() => Self::Busy,
            Err(e) => Self::Failed {
                reason: fail_reason(addr, &e),
                message: format!("{e:#}"),
                error: Some(Arc::new(e)),
            },
        }
    }
}

/// Whether `e` is `addr`'s own source failing: its outermost
/// [`AcquireFailed`] names `addr`. Not a credential the source needed, not
/// the declaration or the material's kind.
fn source_failed(addr: &Addr, e: &anyhow::Error) -> bool {
    hcore::hmemoizer::find::<AcquireFailed>(e).is_some_and(|a| a.addr == *addr)
}

/// The typed reason of a source's failure, from the error's own types.
fn fail_reason(addr: &Addr, e: &anyhow::Error) -> FailReason {
    if hplugin::error::is_cancelled(e) {
        return FailReason::Cancelled;
    }
    if let Some(c) = hcore::hmemoizer::find::<CommandFailedError>(e) {
        return match c.exit {
            CommandExit::Code(code) => FailReason::SourceExit { code: Some(code) },
            CommandExit::Signal(_) => FailReason::SourceExit { code: None },
            CommandExit::TimedOut(_) => FailReason::TimedOut,
        };
    }
    if hcore::hmemoizer::find::<AuthRequiredError>(e).is_some() {
        return FailReason::LoginRequired {
            command: format!("heph auth login {addr}"),
        };
    }
    if hcore::hmemoizer::find::<DeclarationChanged>(e).is_some() {
        return FailReason::DeclarationChanged;
    }
    // The source failed, but not as a command: an http source, a missing
    // variable, a producer.
    if hcore::hmemoizer::find::<AcquireFailed>(e).is_some() {
        return FailReason::SourceExit { code: None };
    }
    FailReason::Other
}

type RefreshFuture = BoxFuture<'static, Fetched>;

/// The refresh state a [`CredentialCell`] shares across runs.
#[derive(Default)]
pub(crate) struct CellLive {
    state: parking_lot::Mutex<CellLiveState>,
}

#[derive(Default)]
struct CellLiveState {
    /// The first fetch's choice, kept by the first live holder.
    refresher: Option<Arc<Refresher>>,
    /// The refresh in flight, per holders' resolution key: holders under
    /// another key (another source of the chain) share the cell, not its
    /// refresh, whose material is not theirs (R-I5). Weak: it lives only
    /// while a run or helper waits on it, and dropping the last waiter
    /// drops the source's run, which kills its process (R-I1, D25). Almost
    /// always one entry.
    inflight: Vec<(String, WeakShared<RefreshFuture>)>,
    /// The last refresh's failure per key, until that key's entry's stamp
    /// moves (R-I7).
    failures: Vec<Failure>,
    /// How many failures were ever recorded: what a [`Seen`] counts.
    recorded: u64,
}

struct Failure {
    key: String,
    remembered: Remembered,
    message: String,
    /// The error as it was raised ([`Fetched::Failed`]'s).
    error: Option<Arc<anyhow::Error>>,
    /// The value of `recorded` that counts this failure.
    at: u64,
}

/// The failure memory as a reader found it before reading an entry's stamp.
/// A failure recorded since ended a refresh the reader arrived during, so
/// it is the reader's answer whatever its stamp says: that stamp may predate
/// the refresh, which can drop a lapsed entry as it reads it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seen(u64);

/// What [`CellLive::join`] found for a refresh.
enum Joined {
    /// A failure is remembered (R-I7): no source runs.
    Remembered(String),
    /// The refresh in flight, the caller's own or one it joined.
    Flight(Shared<RefreshFuture>),
}

impl CellLive {
    /// The cell's refresher, installed from `make` by the first holder: a
    /// run, or a remote cache's first fetch. A holder whose source differs
    /// from it (another key's material in the cell) keeps its own.
    pub(crate) fn refresher(
        &self,
        make: impl FnOnce() -> Refresher,
        source_index: usize,
    ) -> Arc<Refresher> {
        let mut st = self.state.lock();
        match &st.refresher {
            Some(r) if r.source_index == source_index => Arc::clone(r),
            Some(_) => Arc::new(make()),
            None => Arc::clone(st.refresher.insert(Arc::new(make()))),
        }
    }

    /// Note the memory as it stands, before reading the stamp `join` is
    /// given.
    pub(crate) fn seen(&self) -> Seen {
        Seen(self.state.lock().recorded)
    }

    /// The failure remembered for `key`: one recorded since `seen`, or one
    /// remembered against `stamp`, the stamp of `key`'s entry read after
    /// `seen`. A moved stamp forgets it.
    fn remembered_in<'a>(
        st: &'a mut CellLiveState,
        key: &str,
        seen: Seen,
        stamp: Option<SystemTime>,
    ) -> Option<&'a Failure> {
        let i = st.failures.iter().position(|f| f.key == key)?;
        let f = st.failures.get(i)?;
        if f.at <= seen.0 && f.remembered.store != stamp {
            st.failures.swap_remove(i);
            return None;
        }
        st.failures.get(i)
    }

    /// Whether a failure is remembered for `key` (R-I7): one recorded since
    /// the memory was noted here, or one whose entry in `store` has not moved
    /// since. Stats that entry only when a failure for `key` is remembered at
    /// all. What re-arms a remote cache a failed refresh disabled: that
    /// key's own entry moving, or another holder's refresh succeeding, never
    /// an unrelated credential's write.
    pub(crate) fn remembers(&self, key: &str, store: &CredentialStore) -> bool {
        let seen = {
            let st = self.state.lock();
            if !st.failures.iter().any(|f| f.key == key) {
                return false;
            }
            Seen(st.recorded)
        };
        // Read after `seen`, outside the lock (see `Seen`).
        let stamp = store.entry_stamp(key);
        Self::remembered_in(&mut self.state.lock(), key, seen, stamp).is_some()
    }

    /// The failure remembered for `key` against `stamp`, as a reader that
    /// noted the memory just now finds it.
    #[cfg(test)]
    pub(crate) fn remembered(&self, key: &str, stamp: Option<SystemTime>) -> Option<String> {
        let mut st = self.state.lock();
        let seen = Seen(st.recorded);
        Self::remembered_in(&mut st, key, seen, stamp).map(|f| f.message.clone())
    }

    /// The memory as it stands ([`seen`](Self::seen)), when it holds a
    /// failure of `addr`'s own source for `key`: what a consumer's first
    /// fetch checks before reading the entry's stamp, so a cell that
    /// remembers none costs no stat.
    pub(crate) fn seen_source_failure(&self, addr: &Addr, key: &str) -> Option<Seen> {
        let st = self.state.lock();
        st.failures
            .iter()
            .any(|f| f.key == key && f.error.as_deref().is_some_and(|e| source_failed(addr, e)))
            .then_some(Seen(st.recorded))
    }

    /// The failure of `addr`'s own source remembered for `key`
    /// ([`remembered_in`](Self::remembered_in)): a consumer's first fetch
    /// takes it as its answer, until the entry's stamp moves (D37).
    pub(crate) fn source_failure(
        &self,
        addr: &Addr,
        key: &str,
        seen: Seen,
        stamp: Option<SystemTime>,
    ) -> Option<Arc<anyhow::Error>> {
        let mut st = self.state.lock();
        Self::remembered_in(&mut st, key, seen, stamp)?
            .error
            .as_ref()
            .filter(|e| source_failed(addr, e))
            .map(Arc::clone)
    }

    /// The failure remembered for `key` ([`remembered_in`]), else the
    /// refresh in flight for holders under `key`, else `start`'s, now in
    /// flight. One look under one lock: a refresh that fails between a
    /// separate check and the join would be started again.
    ///
    /// [`remembered_in`]: Self::remembered_in
    fn join(
        &self,
        key: &str,
        seen: Seen,
        stamp: Option<SystemTime>,
        start: impl FnOnce() -> RefreshFuture,
    ) -> Joined {
        let mut st = self.state.lock();
        if let Some(f) = Self::remembered_in(&mut st, key, seen, stamp) {
            return Joined::Remembered(f.message.clone());
        }
        st.inflight.retain(|(_, w)| w.upgrade().is_some());
        if let Some(shared) = st
            .inflight
            .iter()
            .find(|(k, _)| k == key)
            .and_then(|(_, w)| w.upgrade())
        {
            return Joined::Flight(shared);
        }
        let shared = start().shared();
        if let Some(weak) = shared.downgrade() {
            st.inflight.push((key.to_string(), weak));
        }
        Joined::Flight(shared)
    }

    /// The refresh in flight for holders under `key`, or under any key when
    /// `key` is `None` (the cell holds no material, so whatever a refresh
    /// brings is published): what a chain walk joins rather than run a
    /// source beside it (one fetch per credential in the process). Resolves
    /// when the refresh ends, whatever it came to; the walk reads the cell
    /// after.
    pub(crate) fn flight(
        &self,
        key: Option<&str>,
    ) -> Option<impl std::future::Future<Output = ()> + Send + 'static> {
        let st = self.state.lock();
        st.inflight
            .iter()
            .filter(|(k, _)| key.is_none_or(|key| k == key))
            .find_map(|(_, w)| w.upgrade())
            .map(|shared| shared.map(drop))
    }

    /// The refresh in flight for `key` ended with `fetched`, the entry's
    /// stamp now `stamp` (read for a remembered failure only): remember a
    /// failure, forget one on success.
    fn finish(&self, key: &str, fetched: &Fetched, stamp: Option<SystemTime>) {
        let mut st = self.state.lock();
        st.inflight.retain(|(k, _)| k != key);
        match fetched {
            Fetched::Acquired(_) => st.failures.retain(|f| f.key != key),
            Fetched::Failed {
                reason,
                message,
                error,
            } if reason.remembered() => {
                st.recorded += 1;
                let failure = Failure {
                    key: key.to_string(),
                    remembered: Remembered {
                        request: None,
                        store: stamp,
                    },
                    message: message.clone(),
                    error: error.clone(),
                    at: st.recorded,
                };
                match st.failures.iter_mut().find(|f| f.key == key) {
                    Some(f) => *f = failure,
                    None => st.failures.push(failure),
                }
            }
            Fetched::Failed { .. } | Fetched::Busy | Fetched::Cannot(_) => {}
        }
    }
}

/// A run's handles a [`LiveCredential`] scrubs and writes through. Weak: the
/// run owns them, and a refresh outliving it must not keep them.
#[derive(Debug, Default)]
pub struct LiveRun {
    rs: Weak<RequestState>,
    consumer: Option<Addr>,
    log: Option<Weak<RunLog>>,
    /// The run's rewritable files and this credential's index in them.
    /// Set once: a run's files are kept after its credentials are
    /// presented ([`LiveCredential::attach_files`]).
    files: std::sync::OnceLock<(Arc<RunFiles>, usize)>,
}

impl LiveRun {
    /// No run: material is held and scrubbed from plugin logs only.
    pub fn detached() -> Self {
        Self::default()
    }

    /// The run on `rs` of `consumer` (`None` for a credential command's
    /// presentation, whose output is material and has no failure of its
    /// own to scrub), with its live log (`None` for a run without log
    /// capture, R-E6) and its files, when this credential qualified (R-I2).
    pub(crate) fn new(
        rs: &Arc<RequestState>,
        consumer: Option<&Addr>,
        log: Option<&Arc<RunLog>>,
        files: Option<(Arc<RunFiles>, usize)>,
    ) -> Self {
        Self {
            rs: Arc::downgrade(rs),
            consumer: consumer.cloned(),
            log: log.map(Arc::downgrade),
            files: files.map_or_else(std::sync::OnceLock::new, std::sync::OnceLock::from),
        }
    }
}

/// What [`LiveCredential::adopt`] did.
#[derive(Debug)]
pub enum Adopted {
    /// The material expires no later than what is held: nothing changed.
    NotFresher,
    /// Held. `written` is what rewriting the files did, `None` when the run
    /// keeps no files or is closed.
    Held {
        written: Option<anyhow::Result<FilesWritten>>,
    },
}

/// One run's hold on one credential (R-D2): its material, and the run's
/// redaction and file handles that new material passes through.
pub struct LiveCredential {
    addr: Addr,
    /// The resolution key of the first acquire (I4): the store entry a
    /// refresh reads and writes, and the redaction sets' key.
    key: String,
    cell: Arc<CredentialCell>,
    refresher: Arc<Refresher>,
    store: Arc<CredentialStore>,
    clock: Clock,
    run: LiveRun,
    held: parking_lot::Mutex<Acquired>,
    /// One adopt at a time: `held` never moves back, and the redaction
    /// steps and the write of one material finish before the next begins.
    adopting: tokio::sync::Mutex<()>,
    closed: AtomicBool,
    /// `held`'s files failed to write ([`FailReason::WriteFailed`]): the
    /// next refresh writes them again before it fetches anything. Only read
    /// and set under `adopting`.
    unwritten: AtomicBool,
}

impl std::fmt::Debug for LiveCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveCredential")
            .field("addr", &self.addr)
            .field("key", &self.key)
            .field("closed", &self.is_closed())
            .finish_non_exhaustive()
    }
}

impl LiveCredential {
    /// `acquired`, as the run of `run` holds it, from the source `def`
    /// declares at `acquired.source_index`, acquired under `chain`. Its cell
    /// is the one `chain`'s keys name: the consumer-level one (no parent
    /// keys) for a credential a target named, a nested one for a credential
    /// a credential command named; a refresh re-runs under the same keys.
    pub fn new(
        engine: &Arc<Engine>,
        addr: &Addr,
        def: &CredentialDef,
        acquired: Acquired,
        chain: &Chain,
        clock: Clock,
        run: LiveRun,
    ) -> Arc<Self> {
        let cell = engine.credential_cache.cell(&addr.format(), chain.keys());
        let source_index = acquired.source_index;
        let refresher = cell.live.refresher(
            || Refresher::new(engine, def.clone(), &acquired, chain),
            source_index,
        );
        Self::with_parts(
            addr,
            acquired,
            cell,
            refresher,
            CredentialStore::new(&engine.home),
            clock,
            run,
        )
    }

    pub(crate) fn with_parts(
        addr: &Addr,
        acquired: Acquired,
        cell: Arc<CredentialCell>,
        refresher: Arc<Refresher>,
        store: CredentialStore,
        clock: Clock,
        run: LiveRun,
    ) -> Arc<Self> {
        Arc::new(Self {
            addr: addr.clone(),
            key: acquired.key.clone(),
            cell,
            refresher,
            store: Arc::new(store),
            clock,
            run,
            held: parking_lot::Mutex::new(acquired),
            adopting: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
            unwritten: AtomicBool::new(false),
        })
    }

    pub fn addr(&self) -> &Addr {
        &self.addr
    }

    /// The clock this hold reads "now" on.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// The source a refresh re-runs has a sign-in (a `login`, or one it
    /// drives itself): a failure of its command is what a lapsed sign-in
    /// looks like, and `heph auth login` may repair it.
    pub fn source_signs_in(&self) -> bool {
        let Some(source) = self.refresher.source() else {
            return false;
        };
        !source.login().is_empty()
            || self
                .refresher
                .engine
                .upgrade()
                .is_some_and(|engine| engine.has_sign_in(source))
    }

    /// The stamp of the store entry a refresh reads and writes: what re-arms
    /// a remembered failure when it moves (R-I7).
    pub fn entry_stamp(&self) -> Option<SystemTime> {
        self.store.entry_stamp(&self.key)
    }

    /// The material the run holds now.
    pub fn held(&self) -> Acquired {
        self.held.lock().clone()
    }

    /// Mark the run closed: from now on an adopt only holds and scrubs
    /// plugin logs (R-I16). Teardown closes the run's files too, which
    /// counts the same.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
            || self.run.files.get().is_some_and(|(f, _)| f.is_closed())
    }

    /// The run's files and this credential's index in them, kept once the
    /// run's credentials are all presented. Only the first call counts.
    pub fn attach_files(&self, files: Arc<RunFiles>, index: usize) {
        drop(self.run.files.set((files, index)));
    }

    /// The cell's material, when it is this credential's and expires later
    /// than what the run holds.
    fn fresher_in_cell(&self) -> Option<Acquired> {
        let held = self.held.lock();
        self.cell.current().filter(|a| {
            a.key == held.key && expires_later(a.material.expires_at, held.material.expires_at)
        })
    }

    /// Make `new` the run's material (R-I16): (1) every plugin log, (2) the
    /// consumer's failure scrub, (3) the run's live log, (4) `held`, (5) the
    /// run's files, in that order. Steps 2, 3 and 5 are skipped once the run
    /// is closed. Material expiring no later than `held` changes nothing.
    pub async fn adopt(&self, new: Acquired) -> Adopted {
        let _one = self.adopting.lock().await;
        let old = {
            let held = self.held.lock();
            if !expires_later(new.material.expires_at, held.material.expires_at) {
                return Adopted::NotFresher;
            }
            held.material.clone()
        };
        let closed = self.is_closed();
        match self.run.rs.upgrade() {
            Some(rs) => {
                let log = self.run.log.as_ref().and_then(Weak::upgrade);
                let run = (!closed).then_some(RunRedaction {
                    consumer: self.run.consumer.as_ref(),
                    log: log.as_deref(),
                });
                redact_adopted(&rs, &self.key, &old, &new.material, run);
            }
            // No request: no run sets to reach, only the plugin logs.
            None => hplugin_stabby::host::rotate_log_redaction(
                &self.key,
                old.secrets(),
                new.material.secrets(),
            ),
        }
        let material = new.material.clone();
        *self.held.lock() = new;
        if closed {
            return Adopted::Held { written: None };
        }
        let written = match self.run.files.get() {
            Some((files, index)) => Some(files.rerender(*index, material).await),
            None => None,
        };
        self.note_written(written.as_ref());
        Adopted::Held { written }
    }

    /// Remember whether `held`'s files are still to be written: only after
    /// a write failure. A render failure is retried with the next material,
    /// at its point (R-D3).
    fn note_written(&self, written: Option<&anyhow::Result<FilesWritten>>) {
        let unwritten =
            matches!(written, Some(Err(e)) if files_failed(e) == FailReason::WriteFailed);
        self.unwritten.store(unwritten, Ordering::Release);
    }

    /// Write `held`'s files again, after a write failure: the material was
    /// held and scrubbed already. `None` when there is nothing to write: the
    /// files were written since, or the run is closed.
    async fn rewrite_held(&self) -> Option<Outcome> {
        let _one = self.adopting.lock().await;
        if !self.unwritten.load(Ordering::Acquire) || self.is_closed() {
            return None;
        }
        let (files, index) = self.run.files.get()?;
        let held = self.held();
        let expires_at = held.material.expires_at;
        let from = Origin::of(&held);
        let written = files.rerender(*index, held.material).await;
        self.note_written(Some(&written));
        Some(match written {
            Ok(written) => Outcome::Refreshed {
                from,
                old_expires_at: expires_at,
                new_expires_at: expires_at,
                written: Some(written),
            },
            Err(e) => Outcome::Failed {
                reason: files_failed(&e),
                message: format!("{e:#}"),
            },
        })
    }

    /// Refresh the run's material (R-I13): adopt the cell's when it is
    /// fresher; else, unless a failure is remembered against the entry as
    /// it stands (R-I7) or was recorded since this call began, join the
    /// cell's refresh in flight or start one, both decided under one lock —
    /// the cell's material again, a fresher store entry (R-D5), then the
    /// source under a permit of [`REFRESH_CLI_MAX`] — and adopt what it
    /// brings.
    ///
    /// Files of the held material that failed to write are written again
    /// first, while it is usable, and nothing else is done: a write failure
    /// is retried after the floor, not at the new material's point.
    ///
    /// The refresh in flight joined is the one of holders under this
    /// holder's key: a holder under another key in the cell runs its own.
    ///
    /// Dropping this future stops waiting; the source's run stops only when
    /// nothing else waits on it (R-I1).
    pub async fn refresh(&self) -> Outcome {
        if let Some(a) = self.fresher_in_cell() {
            return self.adopted(a).await;
        }
        if self.unwritten.load(Ordering::Acquire)
            && self.held_usable().is_some()
            && let Some(outcome) = self.rewrite_held().await
        {
            return outcome;
        }
        let baseline = self.held.lock().material.expires_at;
        let shared = match join_refresh(
            &self.cell,
            &self.refresher,
            &self.store,
            &self.clock,
            &self.key,
            &self.addr,
            baseline,
        )
        .await
        {
            Joined::Remembered(message) => {
                return Outcome::Failed {
                    reason: FailReason::StoreStampUnchanged,
                    message,
                };
            }
            Joined::Flight(shared) => shared,
        };
        match shared.await {
            Fetched::Acquired(a) => self.adopted(a).await,
            Fetched::Failed {
                reason, message, ..
            } => Outcome::Failed { reason, message },
            Fetched::Busy => Outcome::Busy,
            Fetched::Cannot(c) => Outcome::CannotRefresh(c),
        }
    }

    async fn adopted(&self, a: Acquired) -> Outcome {
        let from = Origin::of(&a);
        let new_expires_at = a.material.expires_at;
        let old_expires_at = self.held.lock().material.expires_at;
        match self.adopt(a).await {
            Adopted::NotFresher => Outcome::StillCurrent,
            Adopted::Held {
                written: Some(Err(e)),
            } => Outcome::Failed {
                reason: files_failed(&e),
                message: format!("{e:#}"),
            },
            Adopted::Held { written } => Outcome::Refreshed {
                from,
                old_expires_at,
                new_expires_at,
                written: written.and_then(Result::ok),
            },
        }
    }

    /// The held material, while it is usable on this hold's clock.
    fn held_usable(&self) -> Option<Material> {
        let held = self.held.lock();
        held.material
            .usable_at(self.clock.wall(), held.acquired_at)
            .then(|| held.material.clone())
    }

    /// The material to serve now (the helper's question): the cell's when
    /// it is fresher, adopted first; the held material while usable; else a
    /// refresh's. A helper never serves material that was not adopted
    /// (R-I16).
    pub async fn current(&self) -> anyhow::Result<Material> {
        if let Some(a) = self.fresher_in_cell() {
            self.adopt(a).await;
        }
        if let Some(m) = self.held_usable() {
            return Ok(m);
        }
        let outcome = self.refresh().await;
        if let Some(m) = self.held_usable() {
            return Ok(m);
        }
        let addr = &self.addr;
        Err(match outcome {
            Outcome::Failed {
                reason: FailReason::StoreStampUnchanged,
                message,
            } => anyhow::anyhow!(
                "{message} (a refresh failed here before, and is not re-run until the credential \
                 store changes: run `heph auth login {addr}`)"
            ),
            Outcome::Failed { message, .. } => anyhow::anyhow!(message),
            Outcome::Busy => CredentialLockBusy {
                addr: addr.clone(),
                waited: LAPSE_LOCK_WAIT,
            }
            .into(),
            // Typed, as the refusal a run's helper reports.
            Outcome::CannotRefresh(CannotRefresh::NoSandbox) => {
                crate::engine::credential::RefreshWithoutSandbox {
                    addr: addr.clone(),
                    source_label: self
                        .refresher
                        .def
                        .sources
                        .get(self.refresher.source_index)
                        .map(SourceDecl::label)
                        .unwrap_or_default(),
                }
                .into()
            }
            Outcome::CannotRefresh(why) => {
                anyhow::anyhow!("credential {addr} expired while a target used it, and {why}")
            }
            Outcome::Refreshed { .. } | Outcome::StillCurrent => anyhow::anyhow!(
                "credential {addr} expired while a target used it, and its source gave no \
                 material usable now"
            ),
        })
    }
}

/// The failure `cell` remembers for `key`, else the refresh in flight for
/// holders under `key`, else a new one through `refresher`: every holder of
/// the credential, a run's task, a helper or a remote cache, takes this one
/// path, so they share one source run and one failure memory (R-I7, R-I13).
async fn join_refresh(
    cell: &Arc<CredentialCell>,
    refresher: &Arc<Refresher>,
    store: &Arc<CredentialStore>,
    clock: &Clock,
    key: &str,
    addr: &Addr,
    baseline: Option<u64>,
) -> Joined {
    let seen = cell.live.seen();
    let stamp = entry_stamp(store, key).await;
    cell.live.join(key, seen, stamp, || {
        start_refresh(
            Arc::clone(cell),
            Arc::clone(refresher),
            Arc::clone(store),
            clock.clone(),
            key.to_string(),
            addr.clone(),
            baseline,
        )
    })
}

/// The cell's refresh: owns nothing of the holder that started it, so a
/// holder that stops waiting does not stop another's wait (R-I12).
fn start_refresh(
    cell: Arc<CredentialCell>,
    refresher: Arc<Refresher>,
    store: Arc<CredentialStore>,
    clock: Clock,
    key: String,
    addr: Addr,
    baseline: Option<u64>,
) -> RefreshFuture {
    async move {
        let fetched = fetch(&cell, &refresher, &store, &clock, &key, &addr, baseline).await;
        // The stamp a failure is remembered against; read only for one.
        let stamp = match &fetched {
            Fetched::Failed { reason, .. } if reason.remembered() => {
                entry_stamp(&store, &key).await
            }
            _ => None,
        };
        cell.live.finish(&key, &fetched, stamp);
        fetched
    }
    .boxed()
}

/// What the shared refresh came to, for a holder outside a run: a remote
/// cache whose material lapsed.
#[derive(Debug)]
pub(crate) enum SharedRefresh {
    /// New material, published in the cell.
    Acquired(Acquired),
    /// The refresh failed, or a failure is remembered for the key and no
    /// source ran. `remembered`: the cell holds it until the key's entry
    /// moves (R-I7); a failure that is not the source's answer (a stop, a
    /// bound) is not, and the next lapse tries again.
    Failed {
        message: String,
        remembered: bool,
    },
    /// Another process held the credential lock past its bound (R-I6).
    Busy,
    CannotRefresh(CannotRefresh),
}

/// Refresh `addr`'s material under `key`, expiring at `baseline`, through
/// the cell's single flight (see [`join_refresh`]). Dropping the future
/// stops waiting; the source's run stops only when nothing else waits on it
/// (R-I1).
pub(crate) async fn refresh_shared(
    cell: &Arc<CredentialCell>,
    refresher: &Arc<Refresher>,
    store: &Arc<CredentialStore>,
    clock: &Clock,
    key: &str,
    addr: &Addr,
    baseline: Option<u64>,
) -> SharedRefresh {
    let shared = match join_refresh(cell, refresher, store, clock, key, addr, baseline).await {
        Joined::Remembered(message) => {
            return SharedRefresh::Failed {
                message,
                remembered: true,
            };
        }
        Joined::Flight(shared) => shared,
    };
    match shared.await {
        Fetched::Acquired(a) => SharedRefresh::Acquired(a),
        Fetched::Failed {
            reason, message, ..
        } => SharedRefresh::Failed {
            message,
            remembered: reason.remembered(),
        },
        Fetched::Busy => SharedRefresh::Busy,
        Fetched::Cannot(c) => SharedRefresh::CannotRefresh(c),
    }
}

/// Under the cell's single flight: the cell's material again, then a
/// fresher store entry, then the source (R-I13, R-D5). What it brings is
/// published in the cell, monotonically (R-D6).
async fn fetch(
    cell: &CredentialCell,
    refresher: &Refresher,
    store: &Arc<CredentialStore>,
    clock: &Clock,
    key: &str,
    addr: &Addr,
    baseline: Option<u64>,
) -> Fetched {
    let published = || {
        cell.current()
            .filter(|a| a.key == key && expires_later(a.material.expires_at, baseline))
    };
    if let Some(a) = published() {
        return Fetched::Acquired(a);
    }
    // A chain walk holds the cell's fetch lock while it runs a source; a
    // refresh that arrives then waits for it and takes what it published
    // rather than run the source beside it. Bounded like the wait for the
    // cross-process lock under a target's lock (D33): past it the refresh
    // is busy, which is never remembered. Released before the source runs:
    // holders under another key share the cell, not its refresh, and must
    // not queue behind this one.
    let Some(fetch) = cell.lock_fetch_within(LAPSE_LOCK_WAIT).await else {
        return Fetched::Busy;
    };
    if let Some(a) = published() {
        return Fetched::Acquired(a);
    }
    drop(fetch);
    // A file read: on the blocking pool, not a runtime worker. Memory-only
    // material is never served from the store, whatever an older entry holds.
    let fresher = if refresher.memory_only {
        None
    } else {
        let (store, key, now) = (Arc::clone(store), key.to_string(), clock.wall());
        hcore::blocking::run(move || store.get_fresher(&key, now)).await
    };
    if let Some(hit) = fresher.filter(|h| expires_later(h.material.expires_at, baseline)) {
        let a = Acquired {
            env_derived: false,
            memory_only: false,
            material: hit.material,
            source: hit.source,
            source_index: refresher.source_index,
            acquired_at: hit.acquired_at,
            key: key.to_string(),
            from_disk: true,
            derived_from: hit.derived_from.into(),
        };
        cell.publish(a.clone());
        return Fetched::Acquired(a);
    }
    let fetched = refresher.run(addr, baseline).await;
    if let Fetched::Acquired(a) = &fetched {
        cell.publish(a.clone());
    }
    fetched
}

/// The stamp of `key`'s store entry (a stat), read on the blocking pool.
async fn entry_stamp(store: &Arc<CredentialStore>, key: &str) -> Option<SystemTime> {
    let (store, key) = (Arc::clone(store), key.to_string());
    hcore::blocking::run(move || store.entry_stamp(&key)).await
}

#[cfg(test)]
#[path = "live_credential_tests.rs"]
mod tests;
