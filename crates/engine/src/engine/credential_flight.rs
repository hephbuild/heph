//! The last phase of a credential fetch: one flight per resolution key in the
//! process.
//!
//! A fetch has three phases (`credential.rs`). Phase A checks the cell. Phase
//! B resolves the source on the request's own edges. Phase C runs the source.
//! Phase C is a *flight*: the first waiter on a resolution key creates it, and
//! every waiter that arrives while it runs joins it. So one source run serves
//! the process.
//!
//! No waiter holds a lock across an engine edge. A command flight is its own
//! task and holds no request state. A producer flight is also its own task,
//! but it runs on its owner's state and ends `Cancelled` when its owner
//! leaves. A waiter only awaits the handle of a flight's task.
//!
//! **Leaving.** A waiter that is dropped before its flight settled *cancels*
//! its wait. When the last attached waiter of a command flight cancels, and no
//! waiter ever detached from it, the flight is killed. Any other waiter's
//! cancel ends only its own wait. The leave, the kill and the removal of the
//! map entry happen in one critical section, so a joiner never finds a
//! cancelled flight.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures::future::{BoxFuture, Shared};
use hcore::hasync::StdCancellationToken;

use crate::engine::credential::{Acquired, CredentialCell};

/// What every waiter of a flight gets.
pub(crate) type FlightOutcome = Result<Acquired, Arc<anyhow::Error>>;
/// The shared end of a flight.
pub(crate) type FlightFuture = Shared<BoxFuture<'static, FlightOutcome>>;

/// What a flight runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlightKind {
    /// A source component's `acquire` (an inline command, say): its own task,
    /// on its own token, with no request state.
    Command,
    /// A producer target's run, on its owner's state.
    Producer,
}

/// Where a flight is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Phase {
    /// Created, not yet at the cross-process lock.
    Starting = 0,
    /// Waiting for another process's hold of the cross-process lock.
    AwaitingOtherProcess = 1,
    /// Running the source.
    Running = 2,
}

/// A flight's phase, shared by the flight, the map and its waiters. A waiter
/// with a bound on another process's lock watches it change.
#[derive(Debug)]
pub(crate) struct PhaseCell(tokio::sync::watch::Sender<Phase>);

impl Default for PhaseCell {
    fn default() -> Self {
        Self(tokio::sync::watch::Sender::new(Phase::Starting))
    }
}

impl PhaseCell {
    pub(crate) fn set(&self, phase: Phase) {
        self.0.send_replace(phase);
    }

    pub(crate) fn get(&self) -> Phase {
        *self.0.borrow()
    }

    /// A receiver that sees every later [`set`](Self::set).
    pub(crate) fn watch(&self) -> tokio::sync::watch::Receiver<Phase> {
        self.0.subscribe()
    }
}

/// What a flight is created with.
pub(crate) struct Seed {
    pub(crate) id: u64,
    pub(crate) token: StdCancellationToken,
    pub(crate) phase: Arc<PhaseCell>,
}

struct Flight {
    id: u64,
    kind: FlightKind,
    /// The request whose waiter created it, where the creator said
    /// ([`FlightMap::join_or_create_as`]).
    request: Option<String>,
    phase: Arc<PhaseCell>,
    /// Waiters attached and not yet left.
    waiters: usize,
    /// A waiter left on its own time bound. The flight then runs to its
    /// source's bound and publishes, whoever cancels later.
    detached: bool,
    token: StdCancellationToken,
    done: FlightFuture,
}

/// One cell's flights, keyed by resolution key, and a wake-up for every
/// flight created in it ([`FlightMap::created`]).
#[derive(Default)]
pub(crate) struct FlightMap(
    parking_lot::Mutex<HashMap<String, Flight>>,
    tokio::sync::Notify,
);

/// How a waiter came to a flight ([`FlightMap::join_or_create_as`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Role {
    /// It created it.
    Owner,
    /// It joined one its own request created.
    Joined,
    /// It joined one another request created, on whose state a producer
    /// flight runs.
    JoinedAnotherRequest,
}

/// How a waiter leaves its flight.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leave {
    /// The flight settled and the waiter took its outcome.
    Settled,
    /// The waiter's own request was cancelled, or its wait dropped.
    Cancelled,
    /// The waiter left on its own time bound.
    Detached,
}

impl FlightMap {
    /// Join the flight on `key`, or create one with `create`, in one critical
    /// section with every leave.
    ///
    /// `owner` is true for the waiter that created the flight.
    pub(crate) fn join_or_create(
        &self,
        key: &str,
        kind: FlightKind,
        create: impl FnOnce(Seed) -> FlightFuture,
    ) -> (u64, bool, FlightFuture) {
        let (id, role, done) = self.join_or_create_for(None, key, kind, create);
        (id, role == Role::Owner, done)
    }

    /// [`join_or_create`](Self::join_or_create) from the request `request`:
    /// the flight remembers who created it, so a joiner learns whether that
    /// was its own request.
    pub(crate) fn join_or_create_as(
        &self,
        request: &str,
        key: &str,
        kind: FlightKind,
        create: impl FnOnce(Seed) -> FlightFuture,
    ) -> (u64, Role, FlightFuture) {
        self.join_or_create_for(Some(request), key, kind, create)
    }

    fn join_or_create_for(
        &self,
        request: Option<&str>,
        key: &str,
        kind: FlightKind,
        create: impl FnOnce(Seed) -> FlightFuture,
    ) -> (u64, Role, FlightFuture) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let mut map = self.0.lock();
        if let Some(f) = map.get_mut(key) {
            f.waiters += 1;
            let role = if f.request.as_deref() == request {
                Role::Joined
            } else {
                Role::JoinedAnotherRequest
            };
            return (f.id, role, f.done.clone());
        }
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let token = StdCancellationToken::new();
        let phase = Arc::new(PhaseCell::default());
        let done = create(Seed {
            id,
            token: token.clone(),
            phase: Arc::clone(&phase),
        });
        map.insert(
            key.to_owned(),
            Flight {
                id,
                kind,
                request: request.map(str::to_owned),
                phase,
                waiters: 1,
                detached: false,
                token,
                done: done.clone(),
            },
        );
        drop(map);
        self.1.notify_waiters();
        (id, Role::Owner, done)
    }

    /// Resolves after the next flight is created in this cell, on any key. A
    /// waiter that queues for a permit to create a flight wakes on it, to join
    /// that flight instead. Call [`Notified::enable`] on it before checking
    /// [`join`](Self::join), so a creation between the check and the wait is
    /// not missed. It wakes every such waiter, and each checks its own key
    /// again.
    ///
    /// [`Notified::enable`]: tokio::sync::futures::Notified::enable
    pub(crate) fn created(&self) -> tokio::sync::futures::Notified<'_> {
        self.1.notified()
    }

    /// Join the flight of `kind` on `key`, if one is running. Creates nothing,
    /// and does not join a flight of another kind.
    pub(crate) fn join(&self, key: &str, kind: FlightKind) -> Option<(u64, FlightFuture)> {
        let mut map = self.0.lock();
        let f = map.get_mut(key).filter(|f| f.kind == kind)?;
        f.waiters += 1;
        Some((f.id, f.done.clone()))
    }

    /// Remove the flight `id` on `key`, if it is still the one there. A flight
    /// does this on every exit.
    pub(crate) fn remove(&self, key: &str, id: u64) {
        let mut map = self.0.lock();
        if map.get(key).is_some_and(|f| f.id == id) {
            map.remove(key);
        }
    }

    fn leave(&self, key: &str, id: u64, owner: bool, how: Leave) {
        let mut map = self.0.lock();
        let Some(f) = map.get_mut(key).filter(|f| f.id == id) else {
            return;
        };
        f.waiters = f.waiters.saturating_sub(1);
        if how == Leave::Detached {
            f.detached = true;
        }
        let kill = how == Leave::Cancelled
            && match f.kind {
                FlightKind::Command => f.waiters == 0 && !f.detached,
                // The producer flight runs on its owner's state, so it cannot
                // outlive the owner's wait.
                FlightKind::Producer => owner,
            };
        if kill {
            f.token.cancel();
            map.remove(key);
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.0.lock().len()
    }

    pub(crate) fn waiters(&self) -> usize {
        self.0.lock().values().map(|f| f.waiters).sum()
    }

    /// The phase of the flight `id` on `key`, while it is the one there.
    fn phase_of(&self, key: &str, id: u64) -> Option<Arc<PhaseCell>> {
        self.0
            .lock()
            .get(key)
            .filter(|f| f.id == id)
            .map(|f| Arc::clone(&f.phase))
    }

    pub(crate) fn phase(&self) -> Option<Phase> {
        self.0
            .lock()
            .values()
            .map(|f| f.phase.get())
            .max_by_key(|p| *p as u8)
    }
}

/// A waiter's attachment to a flight. Dropped before [`settle`](Self::settle)
/// or [`detach`](Self::detach), it leaves as a cancel.
pub(crate) struct Attached {
    cell: Arc<CredentialCell>,
    key: String,
    id: u64,
    owner: bool,
    left: bool,
}

impl Attached {
    pub(crate) fn new(cell: Arc<CredentialCell>, key: String, id: u64, owner: bool) -> Self {
        Self {
            cell,
            key,
            id,
            owner,
            left: false,
        }
    }

    /// The flight settled and this waiter took its outcome.
    pub(crate) fn settle(mut self) {
        self.left = true;
        self.cell
            .flights
            .leave(&self.key, self.id, self.owner, Leave::Settled);
    }

    /// The phase of the flight this waiter is attached to, while it is in
    /// the map.
    pub(crate) fn phase(&self) -> Option<Arc<PhaseCell>> {
        self.cell.flights.phase_of(&self.key, self.id)
    }

    /// Leave on this waiter's own time bound: the flight continues and
    /// publishes. The remote cache client and a target's refresh leave this
    /// way when `Engine::lapse_lock_wait` passes. The map decides it in the
    /// same critical section as every cancel, so a later cancel never kills a
    /// flight that a waiter detached from.
    pub(crate) fn detach(mut self) {
        self.left = true;
        self.cell
            .flights
            .leave(&self.key, self.id, self.owner, Leave::Detached);
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if !self.left {
            self.cell
                .flights
                .leave(&self.key, self.id, self.owner, Leave::Cancelled);
        }
    }
}

/// Removes a flight's map entry on every exit of the flight, a panic included.
pub(crate) struct RemoveOnExit {
    pub(crate) cell: Arc<CredentialCell>,
    pub(crate) key: String,
    pub(crate) id: u64,
}

impl Drop for RemoveOnExit {
    fn drop(&mut self) {
        self.cell.flights.remove(&self.key, self.id);
    }
}

/// A flight's own cancellation. A waiter that sees it, and whose own request
/// was not cancelled, starts its fetch again from the check of the cell. A
/// flight is cancelled when its last waiter leaves (a command flight), when
/// its owner leaves (a producer flight), when the engine is dropped, or when
/// the runtime drops its task before it ran.
#[derive(Debug, thiserror::Error)]
#[error("the credential's flight was cancelled before it finished")]
pub struct FlightCancelled;

/// The flight panicked. Every waiter gets this error.
#[derive(Debug, thiserror::Error)]
#[error("a credential fetch panicked: {message}")]
pub struct FlightPanicked {
    pub message: String,
}

/// A nested credential lapsed after the source was resolved and before the
/// flight ran it. This error is never remembered: the waiter starts its fetch
/// again.
#[derive(Debug, thiserror::Error)]
#[error("credential {credential}, which this source needs, lapsed before the source ran")]
pub struct InputsLapsed {
    pub credential: hmodel::htaddr::Addr,
}

/// When the flight ran, a nested credential came from another source than the
/// one the request's walk resolved. Another request published another source's
/// material to its cell in between. The request cannot recover: its walk is
/// memoized, so a second try resolves the same key and meets the same
/// material. The next `heph` invocation walks again.
#[derive(Debug, thiserror::Error)]
#[error(
    "credential {credential} came from another source while {consumer} was being fetched; \
     run again"
)]
pub struct NestedSourceChanged {
    /// The nested credential.
    pub credential: hmodel::htaddr::Addr,
    /// The credential whose source needs it.
    pub consumer: hmodel::htaddr::Addr,
    /// The key the walk resolved it under.
    pub expected: String,
    /// The key the material it got carries.
    pub got: String,
}

/// A source run that heph stopped at its bound.
#[derive(Debug, thiserror::Error)]
#[error("credential {credential} source {label} did not finish within {after:?}")]
pub struct SourceTimedOut {
    pub credential: hmodel::htaddr::Addr,
    /// The source's label, e.g. `exec(cloud)`.
    pub label: String,
    pub after: std::time::Duration,
}

/// What a nested refresh answered when it gave no material. A command flight's
/// own command asks for such a refresh through its helper socket.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NestedAnswer {
    /// It could not run in place ([`RefreshCannot`], a runner the walk did
    /// not resolve, or a nested refresh of its own that answered so).
    ///
    /// [`RefreshCannot`]: crate::engine::credential::RefreshCannot
    Cannot,
    /// It left at its bound ([`CredentialLockBusy`]): another process held
    /// the credential's lock.
    ///
    /// [`CredentialLockBusy`]: crate::engine::credential::CredentialLockBusy
    Busy,
    /// It had not answered when the source ended.
    Pending,
}

impl std::fmt::Display for NestedAnswer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Cannot => "it cannot be refreshed in place",
            Self::Busy => "another process held its lock",
            Self::Pending => "its refresh had not answered",
        })
    }
}

/// A source failed while a credential that it needs had no material for it. Its
/// command had asked for that credential again. This error is never remembered:
/// the next fetch walks again.
#[derive(Debug, thiserror::Error)]
#[error("credential {credential}, which this source needs, lapsed while it ran and {answer}")]
pub struct NestedNotMaterial {
    pub credential: hmodel::htaddr::Addr,
    pub answer: NestedAnswer,
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
}

#[cfg(test)]
tokio::task_local! {
    /// Tests only: the running command flight's [`NestedAnswers`], set
    /// around its source's `acquire`. A fake source has no helper socket, so
    /// it records a nested ask here, as the socket does for a real command.
    pub(crate) static FLIGHT_ANSWERS: Arc<NestedAnswers>;
}

/// The nested refreshes a command flight's own command asked for, as its
/// helper socket answered them.
#[derive(Debug, Default)]
pub(crate) struct NestedAnswers {
    next: AtomicU64,
    /// `(id, credential, answer)` of each refresh that gave no material yet.
    open: parking_lot::Mutex<Vec<(u64, hmodel::htaddr::Addr, NestedAnswer)>>,
}

impl NestedAnswers {
    /// A refresh of `credential` starts. It counts as pending until
    /// [`NestedAsk::answer`]: a refresh whose wait is dropped (the socket
    /// closing with the flight) stays pending.
    pub(crate) fn begin(self: &Arc<Self>, credential: hmodel::htaddr::Addr) -> NestedAsk {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        self.open
            .lock()
            .push((id, credential, NestedAnswer::Pending));
        NestedAsk {
            answers: Arc::clone(self),
            id,
        }
    }

    /// The refresh that the source's failure is blamed on: first one that
    /// cannot run in place, else any other without material.
    pub(crate) fn unmet(&self) -> Option<(hmodel::htaddr::Addr, NestedAnswer)> {
        let open = self.open.lock();
        open.iter()
            .find(|(_, _, a)| *a == NestedAnswer::Cannot)
            .or_else(|| open.first())
            .map(|(_, c, a)| (c.clone(), *a))
    }
}

/// One nested refresh in [`NestedAnswers`].
pub(crate) struct NestedAsk {
    answers: Arc<NestedAnswers>,
    id: u64,
}

impl NestedAsk {
    /// Record the refresh's outcome. A refresh that cannot run in place stays,
    /// as `Cannot`, and one that left at its bound stays, as `Busy`: neither
    /// means that the asking command's source fails. Material, or any other
    /// failure, clears the refresh.
    pub(crate) fn answer<T>(self, outcome: &anyhow::Result<T>) {
        let not_material = outcome.as_ref().err().and_then(|e| {
            if hcore::hmemoizer::find::<crate::engine::credential::RefreshCannot>(e).is_some()
                || hcore::hmemoizer::find::<crate::engine::credential::RunnerNotResolved>(e)
                    .is_some()
                || hcore::hmemoizer::find::<NestedNotMaterial>(e).is_some()
            {
                Some(NestedAnswer::Cannot)
            } else if hcore::hmemoizer::find::<crate::engine::credential::CredentialLockBusy>(e)
                .is_some()
            {
                Some(NestedAnswer::Busy)
            } else {
                None
            }
        });
        let mut open = self.answers.open.lock();
        if let Some(answer) = not_material {
            if let Some(entry) = open.iter_mut().find(|(id, _, _)| *id == self.id) {
                entry.2 = answer;
            }
        } else {
            open.retain(|(id, _, _)| *id != self.id);
        }
    }
}

#[cfg(debug_assertions)]
tokio::task_local! {
    /// `Some(P)` while a producer flight for `P` is polled. Scoped inside the
    /// flight's own task, around its run. `execute(P)` runs with it set to
    /// `None`. [`debug_assert_no_producer_flight`] reads it.
    static IN_PRODUCER_FLIGHT: Option<hmodel::htaddr::Addr>;
}

/// Run a producer flight for `producer` with
/// [`debug_assert_no_producer_flight`] active.
pub(crate) async fn in_producer_flight<F: std::future::Future>(
    producer: &hmodel::htaddr::Addr,
    fut: F,
) -> F::Output {
    #[cfg(debug_assertions)]
    {
        IN_PRODUCER_FLIGHT.scope(Some(producer.clone()), fut).await
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = producer;
        fut.await
    }
}

/// Run a producer flight's own `execute(P)` with
/// [`debug_assert_no_producer_flight`] inactive. What `P`'s execute reaches
/// (its own credentials, joined in DAG order) belongs to `P`, not to the
/// flight.
pub(crate) async fn outside_producer_flight<F: std::future::Future>(fut: F) -> F::Output {
    #[cfg(debug_assertions)]
    {
        IN_PRODUCER_FLIGHT.scope(None, fut).await
    }
    #[cfg(not(debug_assertions))]
    {
        fut.await
    }
}

/// Checked in debug builds only: no producer flight reaches an engine edge
/// (`edge` is its name, `addr` its target) other than through `execute(P)`. A
/// flight that did would wait on another target's result while every joiner
/// waits on the flight.
#[inline]
#[cfg_attr(
    debug_assertions,
    expect(clippy::panic, reason = "a debug assertion, compiled out of release")
)]
pub(crate) fn debug_assert_no_producer_flight(edge: &str, addr: &hmodel::htaddr::Addr) {
    #[cfg(debug_assertions)]
    if let Ok(Some(producer)) = IN_PRODUCER_FLIGHT.try_with(Clone::clone) {
        panic!(
            "the producer flight for {producer} reached the engine edge {edge}({addr}); \
             a producer flight resolves nothing after phase B"
        );
    }
    #[cfg(not(debug_assertions))]
    let _ = (edge, addr);
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    fn pending_flight(
        cell: &Arc<CredentialCell>,
        kind: FlightKind,
    ) -> (Attached, StdCancellationToken) {
        let mut token = None;
        let (id, owner, _done) = cell.flights.join_or_create("k", kind, |seed| {
            token = Some(seed.token.clone());
            futures::future::pending::<FlightOutcome>().boxed().shared()
        });
        let token = token.expect("created");
        (
            Attached::new(Arc::clone(cell), "k".into(), id, owner),
            token,
        )
    }

    fn join(cell: &Arc<CredentialCell>, kind: FlightKind) -> Attached {
        let (id, owner, _done) = cell
            .flights
            .join_or_create("k", kind, |_| unreachable!("the flight is in the air"));
        Attached::new(Arc::clone(cell), "k".into(), id, owner)
    }

    /// The cancel of the last attached waiter kills a command flight and
    /// removes its entry in the same critical section. An earlier cancel ends
    /// only that wait.
    #[test]
    fn only_the_last_cancelled_waiter_kills_a_command_flight() {
        let cell = Arc::new(CredentialCell::default());
        let (creator, token) = pending_flight(&cell, FlightKind::Command);
        let joiner = join(&cell, FlightKind::Command);
        drop(creator);
        assert!(
            !token.is_cancelled(),
            "the creator's cancel leaves it running"
        );
        assert_eq!(cell.flights.len(), 1);
        drop(joiner);
        assert!(token.is_cancelled(), "the sole waiter's cancel kills it");
        assert_eq!(cell.flights.len(), 0, "and no joiner can find it");
    }

    #[test]
    fn a_detached_flight_is_not_killed_by_a_later_cancel() {
        let cell = Arc::new(CredentialCell::default());
        let (first, token) = pending_flight(&cell, FlightKind::Command);
        let second = join(&cell, FlightKind::Command);
        first.detach();
        drop(second);
        assert!(!token.is_cancelled());
        assert_eq!(cell.flights.len(), 1, "it runs on to publish");
    }

    /// A producer flight ends with its owner, whoever else waits.
    #[test]
    fn a_producer_flight_ends_with_its_owner() {
        let cell = Arc::new(CredentialCell::default());
        let (owner, token) = pending_flight(&cell, FlightKind::Producer);
        let joiner = join(&cell, FlightKind::Producer);
        drop(joiner);
        assert!(
            !token.is_cancelled(),
            "a joiner's cancel ends only its wait"
        );
        drop(owner);
        assert!(token.is_cancelled());
        assert_eq!(cell.flights.len(), 0);
    }

    /// `FlightMap::join` creates nothing and joins only a flight of its own
    /// kind; a joined waiter counts like any other.
    #[test]
    fn join_joins_only_a_flight_of_its_kind() {
        let cell = Arc::new(CredentialCell::default());
        assert!(cell.flights.join("k", FlightKind::Command).is_none());
        assert_eq!(cell.flights.len(), 0, "a join creates nothing");

        let (producer, _token) = pending_flight(&cell, FlightKind::Producer);
        assert!(
            cell.flights.join("k", FlightKind::Command).is_none(),
            "a producer flight is not joined for a command"
        );
        assert_eq!(cell.flights.waiters(), 1, "and no waiter was added");
        drop(producer);

        let (creator, token) = pending_flight(&cell, FlightKind::Command);
        let (id, _done) = cell
            .flights
            .join("k", FlightKind::Command)
            .expect("the command flight is joined");
        assert_eq!(cell.flights.waiters(), 2);
        let joiner = Attached::new(Arc::clone(&cell), "k".into(), id, false);
        drop(creator);
        assert!(!token.is_cancelled(), "the joiner still waits");
        drop(joiner);
        assert!(token.is_cancelled(), "the joiner was the last waiter");
    }

    /// A waiter learns whether the flight it joined is its own request's: one
    /// that another request created runs on that request, out of sight of the
    /// joiner's graph.
    #[test]
    fn a_joiner_learns_whether_its_own_request_created_the_flight() {
        let flights = FlightMap::default();
        let ask = |request: &str| {
            let (id, role, _done) =
                flights.join_or_create_as(request, "k", FlightKind::Producer, |_| {
                    futures::future::pending::<FlightOutcome>().boxed().shared()
                });
            (id, role)
        };
        let (id, role) = ask("a");
        assert_eq!(role, Role::Owner);
        assert_eq!(ask("a"), (id, Role::Joined));
        assert_eq!(ask("b"), (id, Role::JoinedAnotherRequest));
        assert_eq!(ask("a"), (id, Role::Joined), "whoever joined in between");
        assert_eq!(flights.waiters(), 4, "each of them waits on the one flight");

        flights.remove("k", id);
        let (next, role) = ask("b");
        assert_ne!(next, id);
        assert_eq!(role, Role::Owner, "a new flight has a new owner");
        assert_eq!(ask("a"), (next, Role::JoinedAnotherRequest));
    }

    fn cannot() -> anyhow::Result<()> {
        Err(crate::engine::credential::RefreshCannot {
            credential: hmodel::htaddr::parse_addr("//auth:n").expect("addr"),
            why: crate::engine::credential::CannotRefresh::NotHeld,
        }
        .into())
    }

    /// An ask is pending until it is answered, and a dropped one stays
    /// pending. Material, or a failure of the source, clears it. A
    /// `RefreshCannot`, also under added context, is `Cannot`, which `unmet`
    /// prefers to an earlier pending ask.
    #[test]
    fn a_nested_ask_is_pending_until_answered_and_cannot_wins() {
        let addr = |s: &str| hmodel::htaddr::parse_addr(s).expect("addr");
        let answers = Arc::new(NestedAnswers::default());
        assert_eq!(answers.unmet(), None);

        answers.begin(addr("//auth:ok")).answer(&anyhow::Ok(()));
        answers
            .begin(addr("//auth:failed"))
            .answer(&Err::<(), _>(anyhow::anyhow!("the command failed")));
        assert_eq!(answers.unmet(), None, "answered asks are cleared");

        drop(answers.begin(addr("//auth:dropped")));
        assert_eq!(
            answers.unmet(),
            Some((addr("//auth:dropped"), NestedAnswer::Pending))
        );

        answers
            .begin(addr("//auth:n"))
            .answer(&anyhow::Context::context(cannot(), "refresh //auth:n"));
        assert_eq!(
            answers.unmet(),
            Some((addr("//auth:n"), NestedAnswer::Cannot)),
            "Cannot is preferred to an earlier pending ask"
        );

        // A refresh that left at its bound stays, as Busy.
        let answers = Arc::new(NestedAnswers::default());
        answers.begin(addr("//auth:b")).answer(&Err::<(), _>(
            anyhow::Error::new(crate::engine::credential::CredentialLockBusy {
                addr: addr("//auth:b"),
                waited: std::time::Duration::from_millis(500),
            })
            .context("refresh //auth:b"),
        ));
        assert_eq!(
            answers.unmet(),
            Some((addr("//auth:b"), NestedAnswer::Busy))
        );
    }
}
