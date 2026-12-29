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
pub use crate::engine::credential::CannotRefresh;
use crate::engine::credential::{
    AcquireFailed, Acquired, AuthRequiredError, Chain, CommandExit, CommandFailedError,
    CredentialCell, CredentialLockBusy, FilesWritten, Material, RefreshCannot, RefreshWaiter,
    RenderFailed, Rerun, Resolution, RunFiles, RunRedaction, StoreHit, expires_later,
    redact_adopted, remembered_failure,
};
use crate::engine::credential_flight::SourceTimedOut;
use crate::engine::credential_refresh::Clock;
use crate::engine::credential_store::CredentialStore;
use crate::engine::request_state::RequestState;
use crate::engine::run_log::RunLog;
#[cfg(test)]
use futures::future::BoxFuture;
use hbuiltins::plugincredential::{CredentialDef, SourceDecl};
use hmodel::htaddr::Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::SystemTime;

/// At most this many command flights created by top-level refreshes hold a
/// permit at once in the process, across credentials (R-I13, D-W10): a
/// target's refresh (its timer, its helper socket), the remote cache
/// client's, and a first fetch that found its key's material lapsed
/// (D-W20). A join adds no run and takes none, nor does a refresh served
/// inside a flight that holds one (a credential command's nested
/// credentials), nor a first fetch with nothing lapsed. A flight gives its
/// permit back before it waits on another process's credential lock
/// (D-W11) and runs its command after that wait without taking one again,
/// so more than this many commands can run at once then: the cap bounds the
/// permits held, not the commands of flights that waited on another
/// process.
pub const REFRESH_CLI_MAX: usize = 4;

/// The permits of [`REFRESH_CLI_MAX`]. Never closed.
static REFRESH_CLI: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(REFRESH_CLI_MAX)));

/// The process's permits of [`REFRESH_CLI_MAX`], one for each command
/// flight a top-level refresh is about to create
/// ([`PermitClass::TopLevel`]). A permit is taken before the flight exists,
/// while the waiter holds nothing (no flight, no lock, no other permit),
/// and moved into the flight it creates; a flight that appeared meanwhile
/// is joined and the permit given back unused. The flight holds it until
/// its command exits, through any detach, or gives it back when it finds
/// another process holding the credential lock (`AwaitingOtherProcess`,
/// D-W11). So nothing waits on a permit while holding one, and every
/// holder's wait is bounded without one. Never closed.
///
/// [`PermitClass::TopLevel`]: crate::engine::credential::PermitClass::TopLevel
pub(crate) fn refresh_cli() -> Arc<tokio::sync::Semaphore> {
    Arc::clone(&REFRESH_CLI)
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
    /// The resolution the first fetch produced the material with, which a
    /// refresh re-runs and walks nothing. `None`: material built outside a
    /// fetch, which no refresh re-runs.
    pub(crate) kept: Option<Arc<Resolution>>,
    /// The first fetch's material was memory-only
    /// ([`Acquired::memory_only`]): a refresh reads no fresher store entry.
    pub(crate) memory_only: bool,
    /// The source has a sign-in: a `login`, or one it drives itself. Read
    /// when the first holder is made, from what the source answered when its
    /// declaration was checked, so a refresh that failed asks no plugin and
    /// needs no engine to say so.
    signs_in: bool,
    /// Replaces the engine's re-run, after the path check, in a command
    /// flight of the holder's cell ([`fake_flight`]).
    ///
    /// [`fake_flight`]: crate::engine::credential::fake_flight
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
    /// Credentials of its own: refreshed from their kept resolutions too.
    Nested,
}

impl Refresher {
    /// A refresh re-runs `kept` into the holder's own cell, the one its
    /// chain's keys name: no chain is kept here, the kept resolution's key
    /// carries its keys already. `memory_only` is the first fetch's
    /// [`Acquired::memory_only`].
    pub(crate) fn new(
        engine: &Arc<Engine>,
        def: CredentialDef,
        source_index: usize,
        kept: Option<Arc<Resolution>>,
        memory_only: bool,
    ) -> Self {
        Self {
            engine: Arc::downgrade(engine),
            signs_in: def
                .sources
                .get(source_index)
                .is_some_and(|source| engine.known_sign_in(source)),
            def,
            source_index,
            kept,
            memory_only,
            #[cfg(test)]
            fake: None,
            #[cfg(test)]
            permits: None,
        }
    }

    /// Whether a holder under `flight_key` refreshes through this one: its
    /// kept resolution is under that key. One that kept none (material built
    /// outside a fetch) re-runs nothing, so it is shared by no holder: the
    /// next one replaces it, and a holder that has a resolution refreshes
    /// through its own rather than failing `NotHeld` through this one.
    fn refreshes_under(&self, flight_key: &str) -> bool {
        self.kept.as_ref().is_some_and(|k| k.key() == flight_key)
    }

    /// A refresher whose source run is `fake`, with no engine. The permits
    /// it runs under are the process's, unless a test sets `permits`: a
    /// paused-clock test needs its own, since a wait on a permit another
    /// test's runtime holds lets its clock auto-advance.
    #[cfg(test)]
    pub(crate) fn fake(def: CredentialDef, source_index: usize, fake: FakeRun) -> Self {
        Self {
            engine: Weak::new(),
            memory_only: !def.persist,
            signs_in: def
                .sources
                .get(source_index)
                .is_some_and(|source| !source.login().is_empty()),
            def,
            source_index,
            kept: None,
            fake: Some(fake),
            permits: None,
        }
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

    /// Re-run the source into `cell` (the holder's), through the command
    /// flight on the kept resolution's key, which every holder of the
    /// credential and a first fetch share (R-I13). `waiter` decides its
    /// bound and whether a flight it creates takes a permit of
    /// [`REFRESH_CLI_MAX`] ([`RefreshWaiter`]). `want` is what answers it
    /// without a source run: only material fresher than the held, which a
    /// refresh ahead finds still usable in `cell` (R-D5).
    async fn run(
        &self,
        addr: &Addr,
        cell: &Arc<CredentialCell>,
        // The fake's flight key; a real refresh joins the kept resolution's.
        #[cfg_attr(not(test), expect(unused_variables, reason = "the fake's flight key"))]
        key: &str,
        // The store the fake's flight remembers a failure against; a real
        // flight reads its engine's.
        #[cfg_attr(
            not(test),
            expect(unused_variables, reason = "the fake flight's store")
        )]
        store: &Arc<CredentialStore>,
        waiter: RefreshWaiter,
        want: StoreHit,
    ) -> Fetched {
        if let Err(cannot) = self.path() {
            return Fetched::Cannot(cannot);
        }
        #[cfg(test)]
        if let Some(fake) = &self.fake {
            let rerun = crate::engine::credential::fake_flight(
                cell,
                key,
                addr,
                store,
                self.permits.clone(),
                want,
                Arc::clone(fake),
            )
            .await;
            return Fetched::of(addr, rerun);
        }
        let Some(engine) = self.engine.upgrade() else {
            // The engine is going away: nothing to remember.
            return Fetched::Failed {
                reason: FailReason::Cancelled,
                message: format!("credential {addr}: the engine is shutting down"),
                error: None,
            };
        };
        // Both paths re-run from the kept resolution (refresh mode, D-W18):
        // a nested source's credentials are refreshed from theirs. Every
        // wait in it is bounded on its own (the flight's by `waiter`, the
        // source by its timeout), so the whole is not bounded again.
        let Some(kept) = &self.kept else {
            return Fetched::Cannot(CannotRefresh::NotHeld);
        };
        let rerun = engine
            .rerun_without_engine(addr, cell, kept, waiter, want)
            .await;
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
    /// A failure with no kind of its own: the declaration failing to
    /// resolve, the material failing its kind check (E2), the store
    /// refusing the write. The message says which.
    Other,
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
        /// The error as it was raised, typed: what [`LiveCredential::current`]
        /// returns, so a nested ask's answer classifies it
        /// ([`NestedAsk::answer`]) rather than reading `message`. `None`
        /// for a failure with no error of its own (a remembered one, a
        /// shutdown, the refresh's bound).
        ///
        /// [`NestedAsk::answer`]: crate::engine::credential_flight::NestedAsk::answer
        error: Option<Arc<anyhow::Error>>,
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
            Ok(Rerun::Cannot(why)) => Self::Cannot(why),
            Ok(Rerun::Busy) => Self::Busy,
            Err(e) if hcore::hmemoizer::find::<CredentialLockBusy>(&e).is_some() => Self::Busy,
            Err(e) => Self::Failed {
                reason: fail_reason(addr, &e),
                message: format!("{e:#}"),
                error: Some(Arc::new(e)),
            },
        }
    }

    /// Whether the cell remembers this end against the entry's stamp (D37,
    /// R-I7): only a failure the command flight marked as `addr`'s own
    /// source failing in a flight a refresh started (I-W6,
    /// [`remembered_failure`]). Not a stop, a `Busy`, a first fetch's
    /// failure, a nested answer that was not material, nor a failure of the
    /// run's own files: none of them is the source's answer.
    fn remembered(&self, addr: &Addr) -> bool {
        matches!(self, Self::Failed { error: Some(e), .. } if remembered_failure(e, addr))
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
    // heph stopped the source at its bound (D-W13).
    if hcore::hmemoizer::find::<SourceTimedOut>(e).is_some() {
        return FailReason::TimedOut;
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
    // The source failed, but not as a command: an http source, a missing
    // variable, a producer.
    if hcore::hmemoizer::find::<AcquireFailed>(e).is_some() {
        return FailReason::SourceExit { code: None };
    }
    FailReason::Other
}

/// The refresh state a [`CredentialCell`] shares across runs: the refresher
/// and the failure memory. The refresh in flight is the cell's command
/// flight ([`CredentialCell::flights`]), one per resolution key, which
/// every holder, the remote cache client and a first fetch join (R-I13).
#[derive(Default)]
pub(crate) struct CellLive {
    state: parking_lot::Mutex<CellLiveState>,
}

#[derive(Default)]
struct CellLiveState {
    /// The first fetch's choice, kept by the first live holder.
    refresher: Option<Arc<Refresher>>,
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

/// What [`join_refresh`] came to.
enum Joined {
    /// A failure is remembered (R-I7): no source runs.
    Remembered(String),
    /// The refresh's end, the cell's flight's, joined or created.
    Fetched(Fetched),
}

impl CellLive {
    /// The cell's refresher for a holder of material from source
    /// `source_index` under `flight_key` ([`Acquired::flight_key`]),
    /// installed from `make` by the first holder: a run, or a remote cache's
    /// first fetch. The installed one is shared only by a holder of its
    /// source and its key, since a refresh re-runs its kept resolution and
    /// joins the flight on its key. A holder of another source keeps its own.
    /// A holder of the same source under another key (a later first fetch
    /// resolved it again: a re-minted token, an edited declaration) replaces
    /// it, so the refresher is the one of the latest first fetch until the
    /// next (D-W18); earlier holders keep refreshing through theirs.
    ///
    /// [`Acquired::flight_key`]: crate::engine::credential::Acquired
    pub(crate) fn refresher(
        &self,
        make: impl FnOnce() -> Refresher,
        source_index: usize,
        flight_key: &str,
    ) -> Arc<Refresher> {
        let mut st = self.state.lock();
        match &st.refresher {
            Some(r) if r.source_index == source_index && r.refreshes_under(flight_key) => {
                Arc::clone(r)
            }
            Some(r) if r.source_index != source_index => Arc::new(make()),
            Some(_) | None => Arc::clone(st.refresher.insert(Arc::new(make()))),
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

    /// The message of the failure remembered for `key`
    /// ([`remembered_in`]), which a refresh takes as its answer rather than
    /// join or create a flight.
    ///
    /// [`remembered_in`]: Self::remembered_in
    fn join(&self, key: &str, seen: Seen, stamp: Option<SystemTime>) -> Option<String> {
        let mut st = self.state.lock();
        Self::remembered_in(&mut st, key, seen, stamp).map(|f| f.message.clone())
    }

    /// A refresh of `addr` under `key` ended with `fetched`, the entry's
    /// stamp now `stamp` (read for a remembered failure only): remember a
    /// failure the flight marked (I-W6), forget one on success. The flight
    /// recorded its failure already, before it left the map
    /// ([`remember`](Self::remember)); every waiter records it again, each
    /// replacing the last.
    fn finish(&self, addr: &Addr, key: &str, fetched: &Fetched, stamp: Option<SystemTime>) {
        match fetched {
            Fetched::Acquired(_) => self.state.lock().failures.retain(|f| f.key != key),
            Fetched::Failed { message, error, .. } if fetched.remembered(addr) => {
                self.remember(key, message.clone(), error.clone(), stamp);
            }
            Fetched::Failed { .. } | Fetched::Busy | Fetched::Cannot(_) => {}
        }
    }

    /// Remember a refresh's failure under `key` against `stamp`, the stamp
    /// of `key`'s entry read after the failure (R-I7), replacing the one
    /// remembered before. What a command flight a refresh started calls on
    /// a failure it marked (I-W6), before its map entry goes: a refresh
    /// arriving after the flight finds either the flight or this, never
    /// neither.
    pub(crate) fn remember(
        &self,
        key: &str,
        message: String,
        error: Option<Arc<anyhow::Error>>,
        stamp: Option<SystemTime>,
    ) {
        let mut st = self.state.lock();
        st.recorded += 1;
        let failure = Failure {
            key: key.to_string(),
            remembered: Remembered {
                request: None,
                store: stamp,
            },
            message,
            error,
            at: st.recorded,
        };
        match st.failures.iter_mut().find(|f| f.key == key) {
            Some(f) => *f = failure,
            None => st.failures.push(failure),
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
    /// The hold is a credential command's, served through the helper socket
    /// its command flight handed it: that flight holds a permit already, so
    /// this hold's refreshes take none (D-W10, A1).
    nested: bool,
    /// The hold is a sign-in's own command's, under its state's lock: it
    /// never refreshes ([`CannotRefresh::DuringSignIn`]), so nothing under
    /// that lock waits on a flight or a permit.
    sign_in: bool,
}

impl LiveRun {
    /// No run: material is held and scrubbed from plugin logs only.
    pub fn detached() -> Self {
        Self::default()
    }

    /// A credential command's hold, inside its command flight: detached,
    /// and its refreshes take no permit ([`RefreshWaiter::Target`]).
    pub(crate) fn nested() -> Self {
        Self {
            nested: true,
            ..Self::default()
        }
    }

    /// A sign-in's own command's hold (`heph auth login`): detached, and
    /// served only the material it was handed.
    pub(crate) fn sign_in() -> Self {
        Self {
            sign_in: true,
            ..Self::default()
        }
    }

    /// Who this hold's refreshes wait as.
    fn waiter(&self) -> RefreshWaiter {
        RefreshWaiter::Target {
            nested: self.nested,
        }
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
            nested: false,
            sign_in: false,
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
            || {
                Refresher::new(
                    engine,
                    def.clone(),
                    source_index,
                    acquired.kept.clone(),
                    acquired.memory_only,
                )
            },
            source_index,
            &acquired.flight_key,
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
        self.refresher.signs_in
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
            None => hplugin_runtime::logs::rotate_log_redaction(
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
                error: Some(Arc::new(e)),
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
    /// The refresh in flight joined is the one on this holder's refresher's
    /// key, which is the holder's own: a holder under another key in the
    /// cell refreshes through a refresher of its own
    /// ([`CellLive::refresher`]) and runs its own.
    ///
    /// Dropping this future stops waiting; the source's run stops only when
    /// nothing else waits on it (R-I1).
    pub async fn refresh(&self) -> Outcome {
        // Before anything that could wait: a sign-in's command runs under
        // its state's lock, which no flight join and no permit wait may sit
        // under.
        if self.run.sign_in {
            return Outcome::CannotRefresh(CannotRefresh::DuringSignIn);
        }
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
        let fetched = match join_refresh(
            &self.cell,
            &self.refresher,
            &self.store,
            &self.clock,
            &self.key,
            &self.addr,
            baseline,
            self.run.waiter(),
        )
        .await
        {
            Joined::Remembered(message) => {
                return Outcome::Failed {
                    reason: FailReason::StoreStampUnchanged,
                    message,
                    error: None,
                };
            }
            Joined::Fetched(fetched) => fetched,
        };
        match fetched {
            Fetched::Acquired(a) => self.adopted(a).await,
            Fetched::Failed {
                reason,
                message,
                error,
            } => Outcome::Failed {
                reason,
                message,
                error,
            },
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
                error: Some(Arc::new(e)),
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
                ..
            } => anyhow::anyhow!(
                "{message} (a refresh failed here before, and is not re-run until the credential \
                 store changes: run `heph auth login {addr}`)"
            ),
            // Typed, through the shared adapter the memoizer's lookups walk:
            // a nested ask's answer tells a nested failure (`NestedNotMaterial`,
            // `RefreshCannot`, ...) from the source's own by type.
            Outcome::Failed { error: Some(e), .. } => hcore::hmemoizer::unwrap_arc_err(e),
            Outcome::Failed { message, .. } => anyhow::anyhow!(message),
            // The bound the refresh's flight wait used: the engine's `W`.
            Outcome::Busy => CredentialLockBusy {
                addr: addr.clone(),
                waited: self
                    .refresher
                    .engine
                    .upgrade()
                    .map_or(LAPSE_LOCK_WAIT, |e| e.lapse_lock_wait()),
            }
            .into(),
            // Typed, as the refusal a run's helper reports.
            Outcome::CannotRefresh(why) => RefreshCannot {
                credential: addr.clone(),
                why,
            }
            .into(),
            Outcome::Refreshed { .. } | Outcome::StillCurrent => anyhow::anyhow!(
                "credential {addr} expired while a target used it, and its source gave no \
                 material usable now"
            ),
        })
    }
}

/// The failure `cell` remembers for `key`, else a refresh ([`fetch`]) whose
/// source run is the cell's command flight, joined or created: every holder
/// of the credential, a run's task, a helper or a remote cache, takes this
/// one path, so they share one source run and one failure memory (R-I7,
/// R-I13). The flight owns nothing of the holder that started it, so a
/// holder that stops waiting does not stop another's wait (R-I12).
///
/// A flight that fails records its failure here before it leaves the map,
/// and a refresh's flight checks the memory before it runs the source: a
/// refresh that misses the flight still never runs the source again while
/// the failure is remembered.
#[expect(
    clippy::too_many_arguments,
    reason = "who refreshes (cell, refresher, store, clock), what (key, addr, \
              baseline) and how it waits (waiter)"
)]
async fn join_refresh(
    cell: &Arc<CredentialCell>,
    refresher: &Refresher,
    store: &Arc<CredentialStore>,
    clock: &Clock,
    key: &str,
    addr: &Addr,
    baseline: Option<u64>,
    waiter: RefreshWaiter,
) -> Joined {
    let seen = cell.live.seen();
    let stamp = entry_stamp(store, key).await;
    if let Some(message) = cell.live.join(key, seen, stamp) {
        return Joined::Remembered(message);
    }
    let fetched = fetch(cell, refresher, store, clock, key, addr, baseline, waiter).await;
    // The stamp a failure is remembered against; read only for one.
    let stamp = if fetched.remembered(addr) {
        entry_stamp(store, key).await
    } else {
        None
    };
    cell.live.finish(addr, key, &fetched, stamp);
    Joined::Fetched(fetched)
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
    let fetched = match join_refresh(
        cell,
        refresher,
        store,
        clock,
        key,
        addr,
        baseline,
        RefreshWaiter::CacheClient,
    )
    .await
    {
        Joined::Remembered(message) => {
            return SharedRefresh::Failed {
                message,
                remembered: true,
            };
        }
        Joined::Fetched(fetched) => fetched,
    };
    let remembered = fetched.remembered(addr);
    match fetched {
        Fetched::Acquired(a) => SharedRefresh::Acquired(a),
        Fetched::Failed { message, .. } => SharedRefresh::Failed {
            message,
            remembered,
        },
        Fetched::Busy => SharedRefresh::Busy,
        Fetched::Cannot(c) => SharedRefresh::CannotRefresh(c),
    }
}

/// The cell's material again, then a fresher store entry
/// ([`StoreHit::FresherThan`]), then the source through the cell's command
/// flight (R-I13, R-D5). What it brings is published in the cell,
/// monotonically (R-D6).
#[expect(
    clippy::too_many_arguments,
    reason = "as join_refresh, whose arguments these are"
)]
async fn fetch(
    cell: &Arc<CredentialCell>,
    refresher: &Refresher,
    store: &Arc<CredentialStore>,
    clock: &Clock,
    key: &str,
    addr: &Addr,
    baseline: Option<u64>,
    waiter: RefreshWaiter,
) -> Fetched {
    let published = || {
        cell.current()
            .filter(|a| a.key == key && expires_later(a.material.expires_at, baseline))
    };
    if let Some(a) = published() {
        return Fetched::Acquired(a);
    }
    // A file read: on the blocking pool, not a runtime worker. Memory-only
    // material is never served from the store, whatever an older entry holds.
    let fresher = if refresher.memory_only {
        None
    } else {
        let (store, key, now) = (Arc::clone(store), key.to_string(), clock.wall());
        hcore::blocking::run(move || StoreHit::FresherThan(baseline).get(&store, &key, now)).await
    };
    if let Some(hit) = fresher {
        let a = Acquired {
            memory_only: false,
            material: hit.material,
            source: hit.source,
            source_index: refresher.source_index,
            acquired_at: hit.acquired_at,
            key: key.to_string(),
            // The store keeps only material derived from no host
            // environment, whose flight key is its key.
            flight_key: key.to_string(),
            from_disk: true,
            env_derived: false,
            // The entry is what the kept resolution writes: a later refresh
            // re-runs that.
            kept: refresher.kept.clone(),
            derived_from: hit.derived_from.into(),
        };
        cell.publish(a.clone());
        return Fetched::Acquired(a);
    }
    let fetched = refresher
        .run(
            addr,
            cell,
            key,
            store,
            waiter,
            StoreHit::FresherThan(baseline),
        )
        .await;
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
