//! Credentials a running target holds, and how their material is refreshed
//! while it runs.
//!
//! Two levels:
//!
//! - The **cell** ([`CredentialCell`], process-wide, per credential and chain
//!   key) owns what every holder of the credential shares: the material
//!   published last, the refresh in flight ([`CellLive`], one per lapse), the
//!   [`Refresher`] the first fetch chose, and the failure memory. A failure
//!   stays remembered until the stamp of the credential's own store entry
//!   changes.
//! - A [`LiveCredential`] (per run and credential) owns what the run holds:
//!   its `held` material and the run's redaction and file handles.
//!
//! [`LiveCredential::adopt`] is the only way new material reaches a run. The
//! material can come from the run's own refresh, from another run that
//! published it in the cell, or from a fresher store entry. In each case it is
//! registered for redaction first, then held, then written into the run's
//! files.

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
/// permit at once in the process, across credentials. A top-level refresh is
/// a target's (its timer, its helper socket), the remote cache client's, or a
/// first fetch that found its key's material lapsed.
///
/// These take no permit:
/// - a join, which adds no run;
/// - a refresh served inside a flight that holds a permit (a credential
///   command's nested credentials);
/// - a first fetch with nothing lapsed.
///
/// The cap bounds the permits, not the commands. A flight gives its permit
/// back before it waits on another process's credential lock, and runs its
/// command after that wait without a permit. More than this many commands can
/// run at once then.
pub const REFRESH_CLI_MAX: usize = 4;

/// The permits of [`REFRESH_CLI_MAX`]. Never closed.
static REFRESH_CLI: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(REFRESH_CLI_MAX)));

/// The process's permits of [`REFRESH_CLI_MAX`], one for each command
/// flight a top-level refresh is about to create
/// ([`PermitClass::TopLevel`]). Never closed.
///
/// A permit is taken before the flight exists, while the waiter holds nothing
/// (no flight, no lock, no other permit), and moved into the flight it
/// creates. If a flight appeared meanwhile, the waiter joins it and gives the
/// permit back unused. The flight holds the permit until its command exits,
/// even when it is detached. It gives the permit back early when another
/// process holds the credential lock (`AwaitingOtherProcess`). So nothing
/// waits on a permit while holding one, and every holder's wait is bounded
/// without one.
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
    /// The resolution key it was acquired under. When the material lapses,
    /// every holder of the credential shares the store entry, the refresh in
    /// flight and the failure memory of this key.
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
        // Asks the store's own rule, margin included, so the two agree.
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

/// What re-runs the source the first fetch chose. It never walks the chain
/// again. `engine` is weak because the engine owns the cells that own this.
pub(crate) struct Refresher {
    pub(crate) engine: Weak<Engine>,
    /// The declaration as the first fetch read it.
    pub(crate) def: CredentialDef,
    pub(crate) source_index: usize,
    /// The resolution the first fetch produced the material with. A refresh
    /// re-runs it without a walk. `None` for material built outside a fetch,
    /// which no refresh re-runs.
    pub(crate) kept: Option<Arc<Resolution>>,
    /// The first fetch's material was memory-only
    /// ([`Acquired::memory_only`]), so a refresh reads no fresher store entry.
    pub(crate) memory_only: bool,
    /// The source has a sign-in: a `login`, or one it drives itself. It is
    /// read when the first holder is made, from what the source answered when
    /// its declaration was checked. A failed refresh can then report the
    /// sign-in without a plugin or an engine.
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

/// How a refresh re-runs the chosen source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefreshPath {
    /// No target, no runner, no credentials of its own. The kept def is
    /// enough, with no engine call.
    Simple,
    /// Has credentials of its own, which are refreshed from their kept
    /// resolutions too.
    Nested,
}

impl Refresher {
    /// A refresh re-runs `kept` into the holder's own cell, the one its
    /// chain's keys name. No chain is kept here, because the key of the kept
    /// resolution already carries the chain's keys. `memory_only` is the first
    /// fetch's [`Acquired::memory_only`].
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
    /// kept resolution is under that key. A refresher that kept none (material
    /// built outside a fetch) re-runs nothing, so no holder shares it and the
    /// next one replaces it. Otherwise a holder that has a resolution would
    /// fail with `NotHeld` through this one.
    fn refreshes_under(&self, flight_key: &str) -> bool {
        self.kept.as_ref().is_some_and(|k| k.key() == flight_key)
    }

    /// A refresher whose source run is `fake`, with no engine. It runs under
    /// the process's permits, unless a test sets `permits`. A test with a
    /// paused clock needs its own: while it waits on a permit that another
    /// test's runtime holds, its clock auto-advances.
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
    /// target, no runner, no credentials of its own. A remote-cache operation
    /// joins only such a refresh, because the operation may run while a frame
    /// holds its lock.
    pub(crate) fn runs_without_engine(&self) -> bool {
        self.path() == Ok(RefreshPath::Simple)
    }

    /// How the chosen source refreshes, or why it cannot.
    fn path(&self) -> Result<RefreshPath, CannotRefresh> {
        let Some(source) = self.source() else {
            return Err(CannotRefresh::NoSource);
        };
        // Re-running either one resolves a target while the run holds its
        // result lock, which a refresh must never do.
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
    /// flight on the kept resolution's key. Every holder of the credential and
    /// a first fetch share that flight. `waiter` decides its bound and whether
    /// a flight it creates takes a permit of [`REFRESH_CLI_MAX`]
    /// ([`RefreshWaiter`]). `want` says what material answers it without a
    /// source run: only material fresher than the held. A refresh ahead of the
    /// expiry finds the held material still usable in `cell`, and must not
    /// take that as its answer.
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
        // Both paths re-run from the kept resolution, and a nested source's
        // credentials are refreshed from theirs. Every wait in it has its own
        // bound (`waiter` bounds the flight's, the timeout bounds the
        // source's), so there is no bound around the whole.
        let Some(kept) = &self.kept else {
            return Fetched::Cannot(CannotRefresh::NotHeld);
        };
        let rerun = engine
            .rerun_without_engine(addr, cell, kept, waiter, want)
            .await;
        Fetched::of(addr, rerun)
    }
}

/// A failed fetch or refresh that is remembered, so the source does not run
/// again until something changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remembered {
    /// The root request it failed in, when known. A refresh under a lock
    /// belongs to none.
    pub(crate) request: Option<String>,
    /// The stamp of the material store after the failure. A cache's failed
    /// first fetch has no entry of its own, so this is the stamp of the store
    /// root. For any refresh it is the stamp of the refresh's own entry.
    pub(crate) store: Option<SystemTime>,
}

/// Why a refresh failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailReason {
    /// The source's command did not succeed: its exit code, `None` when a
    /// signal ended it or the source is not a command.
    SourceExit { code: Option<i32> },
    /// The source needs a sign-in.
    LoginRequired { command: String },
    /// The source ran past its own bound.
    TimedOut,
    /// A failure is remembered and the entry has not changed since, so no
    /// source ran.
    StoreStampUnchanged,
    /// The refresh was stopped. Never remembered.
    Cancelled,
    /// The new material was held, but a presenter could not render the
    /// run's files from it. The old files stay.
    RenderFailed,
    /// The new material was held and rendered, but writing the run's files
    /// failed (a full disk, a permission). The old files stay, and the
    /// held material's files are written again after the floor.
    WriteFailed,
    /// A failure with no kind of its own: the declaration does not resolve,
    /// the material fails its kind check, or the store refuses the write. The
    /// message says which.
    Other,
}

/// Where adopted material came from. Material that another run published in
/// the cell carries where that run got it.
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
    /// The source gave material that expires no later than what the run holds.
    StillCurrent,
    Failed {
        reason: FailReason,
        /// The error's text, for the helper and the log. It never holds
        /// material, because a source's errors carry its stderr only.
        message: String,
        /// The typed error as it was raised. [`LiveCredential::current`]
        /// returns it, so a nested ask's answer ([`NestedAsk::answer`])
        /// classifies the error and does not read `message`. `None` for a
        /// failure with no error of its own (a remembered one, a shutdown, the
        /// refresh's bound).
        ///
        /// [`NestedAsk::answer`]: crate::engine::credential_flight::NestedAsk::answer
        error: Option<Arc<anyhow::Error>>,
    },
    /// Another process held the credential lock past its bound.
    /// Never remembered.
    Busy,
    CannotRefresh(CannotRefresh),
}

/// What the cell's refresh came to. Every waiter shares it.
#[derive(Clone)]
enum Fetched {
    Acquired(Acquired),
    Failed {
        reason: FailReason,
        message: String,
        /// The typed error as it was raised. A consumer's first fetch answers
        /// with it while it is remembered. `None` for a failure the refresh
        /// itself raised (its bound, a shutdown).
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

    /// Whether the cell remembers this end against the entry's stamp. It
    /// remembers only a failure that the command flight marked as `addr`'s own
    /// source failing in a flight that a refresh started
    /// ([`remembered_failure`]). A stop, a `Busy`, a first fetch's failure, a
    /// nested answer that was not material and a failure of the run's own
    /// files are not the source's answer.
    fn remembered(&self, addr: &Addr) -> bool {
        matches!(self, Self::Failed { error: Some(e), .. } if remembered_failure(e, addr))
    }
}

/// Whether `e` is `addr`'s own source failing: its outermost
/// [`AcquireFailed`] names `addr`. False for a failure of a credential the
/// source needed, of the declaration, or of the material's kind.
fn source_failed(addr: &Addr, e: &anyhow::Error) -> bool {
    hcore::hmemoizer::find::<AcquireFailed>(e).is_some_and(|a| a.addr == *addr)
}

/// The typed reason of a source's failure, from the error's own types.
fn fail_reason(addr: &Addr, e: &anyhow::Error) -> FailReason {
    if hplugin::error::is_cancelled(e) {
        return FailReason::Cancelled;
    }
    // heph stopped the source at its bound.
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
/// flight ([`CredentialCell::flights`]). There is one per resolution key, and
/// every holder, the remote cache client and a first fetch join it.
#[derive(Default)]
pub(crate) struct CellLive {
    state: parking_lot::Mutex<CellLiveState>,
}

#[derive(Default)]
struct CellLiveState {
    /// The first fetch's choice, kept by the first live holder.
    refresher: Option<Arc<Refresher>>,
    /// The last refresh's failure per key, kept until the stamp of that key's
    /// entry moves.
    failures: Vec<Failure>,
    /// How many failures were ever recorded. A [`Seen`] holds this count.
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
/// A failure recorded since then ended a refresh that was running when the
/// reader arrived. That failure is the reader's answer whatever its stamp
/// says. The stamp may be older than the refresh, which can drop a lapsed entry
/// as it reads it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Seen(u64);

/// What [`join_refresh`] came to.
enum Joined {
    /// A failure is remembered, so no source runs.
    Remembered(String),
    /// How the refresh ended, in a flight of the cell it joined or created.
    Fetched(Fetched),
}

impl CellLive {
    /// The cell's refresher for a holder of material from source
    /// `source_index` under `flight_key` ([`Acquired::flight_key`]),
    /// installed from `make` by the first holder: a run, or a remote cache's
    /// first fetch.
    ///
    /// Only a holder of the same source and the same key shares the installed
    /// one, because a refresh re-runs its kept resolution and joins the flight
    /// on its key. A holder of another source keeps its own. A holder of the
    /// same source under another key replaces it: a later first fetch resolved
    /// the source again (a re-minted token, an edited declaration). So the
    /// cell's refresher is the one of the latest first fetch, and earlier
    /// holders keep refreshing through theirs.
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

    /// Notes the memory as it is, before the caller reads the stamp it gives
    /// to `join`.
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

    /// Whether a failure is remembered for `key`: one recorded since this call
    /// noted the memory, or one whose entry in `store` has not moved since.
    /// Stats that entry only when a failure for `key` is remembered at all.
    ///
    /// A remote cache that a failed refresh disabled uses this to work again.
    /// It does when that key's own entry moves or another holder's refresh
    /// succeeds, never when an unrelated credential is written.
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

    /// The memory as it is ([`seen`](Self::seen)), when it holds a failure of
    /// `addr`'s own source for `key`. A consumer's first fetch checks this
    /// before it reads the entry's stamp, so a cell that remembers no failure
    /// costs no stat.
    pub(crate) fn seen_source_failure(&self, addr: &Addr, key: &str) -> Option<Seen> {
        let st = self.state.lock();
        st.failures
            .iter()
            .any(|f| f.key == key && f.error.as_deref().is_some_and(|e| source_failed(addr, e)))
            .then_some(Seen(st.recorded))
    }

    /// The failure of `addr`'s own source remembered for `key`
    /// ([`remembered_in`](Self::remembered_in)). A consumer's first fetch
    /// takes it as its answer until the entry's stamp moves.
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

    /// The message of the failure remembered for `key` ([`remembered_in`]). A
    /// refresh takes it as its answer and does not join or create a flight.
    ///
    /// [`remembered_in`]: Self::remembered_in
    fn join(&self, key: &str, seen: Seen, stamp: Option<SystemTime>) -> Option<String> {
        let mut st = self.state.lock();
        Self::remembered_in(&mut st, key, seen, stamp).map(|f| f.message.clone())
    }

    /// Records how a refresh of `addr` under `key` ended: remembers a failure
    /// that the flight marked, and forgets one on success. `stamp` is the
    /// entry's stamp after the refresh, read for a remembered failure only.
    /// The flight already recorded its failure before it left the map
    /// ([`remember`](Self::remember)). Every waiter records it again, and each
    /// record replaces the one before.
    fn finish(&self, addr: &Addr, key: &str, fetched: &Fetched, stamp: Option<SystemTime>) {
        match fetched {
            Fetched::Acquired(_) => self.state.lock().failures.retain(|f| f.key != key),
            Fetched::Failed { message, error, .. } if fetched.remembered(addr) => {
                self.remember(key, message.clone(), error.clone(), stamp);
            }
            Fetched::Failed { .. } | Fetched::Busy | Fetched::Cannot(_) => {}
        }
    }

    /// Remember a refresh's failure under `key`, in place of the one remembered
    /// before. `stamp` is the stamp of `key`'s entry, read after the failure.
    ///
    /// A command flight that a refresh started calls this on a failure it
    /// marked, before its map entry is removed. A refresh that arrives later
    /// then always finds either the flight or this failure.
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

/// The handles of a run that a [`LiveCredential`] scrubs and writes through.
/// The request and the log are weak, because the run owns them and a refresh
/// that outlives the run must not keep them alive.
#[derive(Debug, Default)]
pub struct LiveRun {
    rs: Weak<RequestState>,
    consumer: Option<Addr>,
    log: Option<Weak<RunLog>>,
    /// The run's rewritable files and this credential's index in them.
    /// Set once, after the run's credentials are presented
    /// ([`LiveCredential::attach_files`]).
    files: std::sync::OnceLock<(Arc<RunFiles>, usize)>,
    /// The hold belongs to a credential command, served through the helper
    /// socket its command flight gave it. That flight already holds a permit,
    /// so this hold's refreshes take none.
    nested: bool,
    /// The hold belongs to the command of a sign-in, which runs under the lock
    /// of the sign-in's state. It never refreshes
    /// ([`CannotRefresh::DuringSignIn`]), so nothing under that lock waits on
    /// a flight or a permit.
    sign_in: bool,
}

impl LiveRun {
    /// For no run. Material is held, and scrubbed from plugin logs only.
    pub fn detached() -> Self {
        Self::default()
    }

    /// The hold of a credential command, inside its command flight. It is
    /// detached, and its refreshes take no permit ([`RefreshWaiter::Target`]).
    pub(crate) fn nested() -> Self {
        Self {
            nested: true,
            ..Self::default()
        }
    }

    /// The hold of a sign-in's command (`heph auth login`). It is detached, and
    /// serves only the material it was given.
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

    /// The handles of a run on `rs`:
    /// - `consumer`: the target that runs. `None` for the presentation of a
    ///   credential command, whose output is material and which has no failure
    ///   of its own to scrub.
    /// - `log`: the run's live log. `None` for a run without log capture.
    /// - `files`: the run's files, when this credential's files can be
    ///   rewritten.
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
    /// The material expires no later than what is held, so nothing changed.
    NotFresher,
    /// Held. `written` is what rewriting the files did, `None` when the run
    /// keeps no files or is closed.
    Held {
        written: Option<anyhow::Result<FilesWritten>>,
    },
}

/// One run's hold on one credential: its material, and the run's redaction and
/// file handles that new material passes through.
pub struct LiveCredential {
    addr: Addr,
    /// The resolution key of the first acquire. It names the store entry a
    /// refresh reads and writes, and it is the key of the redaction sets.
    key: String,
    cell: Arc<CredentialCell>,
    refresher: Arc<Refresher>,
    store: Arc<CredentialStore>,
    clock: Clock,
    run: LiveRun,
    held: parking_lot::Mutex<Acquired>,
    /// What [`redact_answer`](Self::redact_answer) scrubs out of the plugin
    /// logs. [`close`](Self::close) keeps it, because a driver that still works
    /// after that can log an answer.
    answers: parking_lot::Mutex<hplugin_runtime::logs::HeldRedactions>,
    /// Allows one adopt at a time. So `held` never goes back to older material,
    /// and the redaction and the write of one material finish before the next
    /// begins.
    adopting: tokio::sync::Mutex<()>,
    closed: AtomicBool,
    /// `held`'s files failed to write ([`FailReason::WriteFailed`]). The next
    /// refresh writes them again before it fetches anything. Set only under
    /// `adopting`. A read outside it is a hint, checked again under it.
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
    /// `acquired`, as the run of `run` holds it. It comes from the source that
    /// `def` declares at `acquired.source_index`, acquired under `chain`.
    ///
    /// Its cell is the one `chain`'s keys name. A credential that a target
    /// named uses the consumer-level cell (no parent keys). A credential that a
    /// credential command named uses a nested one. A refresh re-runs under the
    /// same keys.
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
            answers: parking_lot::Mutex::default(),
            adopting: tokio::sync::Mutex::new(()),
            closed: AtomicBool::new(false),
            unwritten: AtomicBool::new(false),
        })
    }

    pub fn addr(&self) -> &Addr {
        &self.addr
    }

    /// The clock this hold reads the current time from.
    pub fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Whether the source a refresh re-runs has a sign-in (a `login`, or one it
    /// drives itself). If it has, a failure of its command can mean that the
    /// sign-in lapsed, and `heph auth login` may repair it.
    pub fn source_signs_in(&self) -> bool {
        self.refresher.signs_in
    }

    /// The stamp of the store entry a refresh reads and writes. When it moves,
    /// a remembered failure is forgotten and the source may run again.
    pub fn entry_stamp(&self) -> Option<SystemTime> {
        self.store.entry_stamp(&self.key)
    }

    /// The material the run holds now.
    pub fn held(&self) -> Acquired {
        self.held.lock().clone()
    }

    /// Mark the run closed. After this, an adopt only holds the material and
    /// scrubs plugin logs. Teardown also closes the run's files, which has the
    /// same effect.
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

    /// Make `new` the run's material. It reaches these places in this order, so
    /// that nothing can print it before it is scrubbed:
    ///
    /// 1. the redaction of every plugin log;
    /// 2. the redaction of the consumer's failure;
    /// 3. the redaction of the run's live log;
    /// 4. `held`;
    /// 5. the run's files.
    ///
    /// Steps 2, 3 and 5 are skipped once the run is closed. Material that
    /// expires no later than `held` changes nothing.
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
            // Without a request there are no redaction sets of a run, only
            // those of the plugin logs.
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

    /// Scrubs the header values of an answer out of every plugin log, the
    /// consumer's recorded failure and the run's live log. Call it before the
    /// answer is sent. A value can be derived from the material, such as a
    /// signature, and scrubbing the material does not cover it. The part after
    /// a scheme (`Bearer x`) is also scrubbed by itself. So is each value that
    /// [`long_part_values`] finds in it.
    ///
    /// The logs are scrubbed of every answer of this run until it ends, and the
    /// recorded failure for the whole request. So a line costs more to scrub
    /// with each different answer that a live run has.
    pub(crate) fn redact_answer<'a>(&self, header_values: impl IntoIterator<Item = &'a str>) {
        let secrets: Vec<&str> = header_values
            .into_iter()
            .flat_map(|v| {
                let after_scheme = v.split_once(' ').map(|(_, rest)| rest.trim());
                std::iter::once(v)
                    .chain(after_scheme)
                    .chain(long_part_values(after_scheme.unwrap_or(v)))
            })
            .collect();
        self.answers.lock().add(secrets.iter().copied());
        if let (Some(rs), Some(consumer)) = (self.run.rs.upgrade(), &self.run.consumer) {
            rs.pin_scrub(consumer, &secrets);
        }
        if let Some(log) = self.run.log.as_ref().and_then(Weak::upgrade) {
            log.pin_needles(&secrets);
        }
    }

    /// Remember whether `held`'s files are still to be written, which is so
    /// only after a write failure. A render failure is not retried with the
    /// same material, only with the next.
    fn note_written(&self, written: Option<&anyhow::Result<FilesWritten>>) {
        let unwritten =
            matches!(written, Some(Err(e)) if files_failed(e) == FailReason::WriteFailed);
        self.unwritten.store(unwritten, Ordering::Release);
    }

    /// Write `held`'s files again after a write failure. The material is
    /// already held and scrubbed. `None` when there is nothing to write: the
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

    /// Refresh the run's material, and adopt what the refresh brings. The first
    /// of these that applies answers it:
    ///
    /// 1. The cell's material, when it is fresher.
    /// 2. The held material's files, when they failed to write and the material
    ///    is still usable. They are written again and nothing else is done, so
    ///    a write failure is retried after the floor and does not wait until
    ///    the held material needs a refresh.
    /// 3. A failure remembered against the entry's current stamp, or recorded
    ///    since this call began.
    /// 4. The cell's material again, then a fresher store entry.
    /// 5. The source, in the cell's refresh in flight or in a new one under a
    ///    permit of [`REFRESH_CLI_MAX`]. One lock covers the choice to join or
    ///    to start.
    ///
    /// The refresh it joins is the one on the key of this holder's refresher,
    /// which is the holder's own key. A holder under another key in the cell
    /// has its own refresher ([`CellLive::refresher`]) and its own flight.
    ///
    /// Dropping this future stops waiting. The source's run stops only when
    /// nothing else waits on it.
    pub async fn refresh(&self) -> Outcome {
        // This check comes before anything that can wait. A sign-in's command
        // runs under the lock of its state, and nothing may join a flight or
        // wait for a permit under that lock.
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

    /// The material a helper serves now: the cell's when it is fresher, else
    /// the held material while it is usable, else what a refresh brings. Each
    /// is adopted before it is served, because material that was not adopted is
    /// not scrubbed from the run's logs.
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
            // Stays typed, through the adapter that the memoizer's lookups
            // walk. A nested ask's answer uses the type to tell a nested
            // failure (`NestedNotMaterial`, `RefreshCannot`, ...) from the
            // source's own.
            Outcome::Failed { error: Some(e), .. } => hcore::hmemoizer::unwrap_arc_err(e),
            Outcome::Failed { message, .. } => anyhow::anyhow!(message),
            // The bound that the refresh's wait on its flight used.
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
/// source run is the cell's command flight, joined or created. Every holder of
/// the credential (a run's task, a helper, a remote cache) takes this one path,
/// so they share one source run and one failure memory. The flight owns nothing
/// of the holder that started it, so a holder that stops waiting does not stop
/// another's wait.
///
/// A flight that fails records its failure in the cell before it leaves the
/// map, and a refresh's flight checks the memory before it runs the source. So
/// a refresh that misses the flight does not run the source again while the
/// failure is remembered.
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
    // The stamp to remember a failure against. Only a failure needs the stat.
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
    /// source ran. `remembered` says that the cell keeps it until the key's
    /// entry moves. A failure that is not the source's answer (a stop, a
    /// bound) is not remembered, and the next lapse tries again.
    Failed {
        message: String,
        remembered: bool,
    },
    /// Another process held the credential lock past its bound.
    Busy,
    CannotRefresh(CannotRefresh),
}

/// Refresh `addr`'s material under `key`, which expires at `baseline`, through
/// the cell's single flight (see [`join_refresh`]). Dropping the future stops
/// waiting. The source's run stops only when nothing else waits on it.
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
/// flight. What it brings is published in the cell, which never goes back to
/// material that expires earlier.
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
    // The store read blocks on a file, so it runs on the blocking pool.
    // Memory-only material is never served from the store, whatever an older
    // entry holds.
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
            // The kept resolution is what writes this entry, so a later
            // refresh re-runs it.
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

/// The shortest value of a header's `key=value` part that is scrubbed by
/// itself. A value derived from a secret is at least this long. Shorter values
/// are mostly ordinary words, such as a realm, a region or a date. Scrubbing one
/// would remove that word from every log line that has it.
const LONG_PART_VALUE: usize = 24;

/// The long values in the comma-separated `key=value` parts of `credentials`. A
/// signature is sent in such a part (`a=…, sig=…`), and a log may show it
/// without its key and quotes. Scrubbing the whole header does not cover that.
///
/// A value is never split further. So the scope of a key ID is scrubbed as a
/// whole, and the words in it stay readable. A list of header names
/// ([`is_header_list`]) is left out.
fn long_part_values(credentials: &str) -> impl Iterator<Item = &str> {
    credentials
        .split(',')
        .filter_map(|part| part.split_once('='))
        .map(|(_, value)| value.trim().trim_matches('"'))
        .filter(|value| value.len() >= LONG_PART_VALUE && !is_header_list(value))
}

/// Whether `value` is a `;`-separated list of header names. A signature names the
/// headers it covers this way. The list is the same for every request, so it is
/// no secret. A part of [`LONG_PART_VALUE`] bytes or more may be a secret, so it
/// does not count as a name.
fn is_header_list(value: &str) -> bool {
    let name = |s: &str| {
        s.len() < LONG_PART_VALUE
            && s.starts_with(|c: char| c.is_ascii_lowercase())
            && s.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    value.contains(';') && value.split(';').all(name)
}

/// The stamp of `key`'s store entry (a stat), read on the blocking pool.
async fn entry_stamp(store: &Arc<CredentialStore>, key: &str) -> Option<SystemTime> {
    let (store, key) = (Arc::clone(store), key.to_string());
    hcore::blocking::run(move || store.entry_stamp(&key)).await
}

#[cfg(test)]
#[path = "live_credential_tests.rs"]
mod tests;
