//! Records which in-flight cell waits on which, so that none waits forever.
//!
//! Every in-flight cell holds the list of cells its body is waiting on. Two
//! computations that each wait on the other never finish. Usually that cannot
//! happen, because the engine refuses a dependency cycle before it waits on it.
//! There are two exceptions: a value computed only to be looked at, for which no
//! dependency is recorded, and a provider's own cells, which the engine does not
//! see. Their waits can close a cycle that nothing else sees. Such a cycle is
//! broken in one of two ways:
//!
//! - The cycle goes through a [`look`], a wait whose caller can do without the
//!   value. That look is given up, and nothing else fails.
//! - The cycle is made of cells only: any look is outside it, and waits for one
//!   of its cells. The wait that closes the cycle is then refused
//!   ([`WaitCycle`]). Its caller must do without the value, or compute it itself.
//!
//! The looking computation decides what to do when its look is given up. The
//! result can depend on timing. With two looks in one cycle, or cycles that
//! share a look, the looks given up depend on which waits existed when a cycle
//! was found. Which wait of a cycle is refused can depend on timing too.
//!
//! Record a wait only if the waiter cannot continue without it. A caller that
//! waits for a cell *or* something else must not record the wait. It runs that
//! wait outside the [`WaitCtx`], e.g. on a plain spawned task. Otherwise a look
//! could be given up for a deadlock that would have resolved itself.
//!
//! ## No cycle is missed
//!
//! Every node has a rank, and each wait goes up, from a lower rank to a higher
//! one. So the waits hold no cycle, and some cell among them waits for no other
//! and can continue. No clock is involved. These steps keep the rule:
//!
//! - A wait on a *new* node ([`WaitGuard::enter`]) puts that node above its
//!   waiter. The new node waits on nothing yet, so no other wait changes.
//! - Any other wait ([`WaitGuard::join`]) is recorded under one lock, [`JOINS`].
//!   If the wait goes up, nothing else is needed, and it shares the lock with
//!   other waits that go up. If not, it may close a cycle, and it holds the lock
//!   alone. Every other wait goes up, so a way back to the waiter leads only
//!   through ranks below the waiter's. The search stops at any other rank. A
//!   cycle that is found is broken as above. When none is left, the node waited
//!   on is lifted above its waiter. Each node that this overtakes is lifted in
//!   turn. This ends, because no cycle is left.
//! - A rank is read and written under the lock of its node's list of waits. So
//!   there are two cases for a new node when its waiter is lifted. Either it is
//!   put above the waiter's new rank, or it is already in the list and is lifted
//!   too.
//! - A wait that ends breaks no rule. Neither does a node that is
//!   [out](WaitNode::is_out): it blocks nobody, now or later, so its waits are
//!   neither followed nor kept in order.
//!
//! A search is rare, because most waits go up. What a computation starts is
//! above it, and a computation that nobody waits for starts [below](below_all)
//! all others. The expensive case is one computation that starts many others,
//! which then wait for each other, the lowest first: each wait lifts everything
//! under it once more. For each computation that nobody waits for, a node is
//! lifted at most once for each step of the longest path from there to the node.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use slab::Slab;

use super::task_cell::{current_waiter, scope_waiter};

/// The nodes that one node waits on, one entry per wait. It is a slab, so that
/// a wait is removed by its slot and not by a scan: a cell can wait on every
/// target of a large selection.
#[derive(Default)]
pub(crate) struct Waits(Mutex<WaitList>);

#[derive(Default)]
struct WaitList {
    on: Slab<Arc<dyn WaitNode>>,
    /// Lower than the rank of each node in `on` (module docs).
    rank: i64,
}

impl Waits {
    fn lock(&self) -> MutexGuard<'_, WaitList> {
        // The critical sections only insert, remove or clone, so a poisoned
        // list is still intact.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.lock().on.is_empty()
    }
}

/// An in-flight cell, or a [`look`].
pub(crate) trait WaitNode: Send + Sync {
    fn waits(&self) -> &Waits;
    /// How to give up this node's wait. `None` for a cell, because others need
    /// its value.
    fn as_look(&self) -> Option<&dyn GiveUp> {
        None
    }
    /// Whether everyone has stopped waiting for this node for good, or is about
    /// to. That is a cell with a value whose body is still being dropped, or a
    /// look that was given up. The waits of such a node block nobody.
    fn is_out(&self) -> bool;
}

/// A wait that can be given up.
pub(crate) trait GiveUp {
    /// Decides which look of a cycle is given up: the one with the smallest
    /// rank. It is not the one that closed the cycle, because that depends on
    /// which wait came last. The rank settles one cycle. It does not decide
    /// which cycles come to exist.
    fn rank(&self) -> String;
    fn give_up(&self);
}

fn address(node: &Arc<dyn WaitNode>) -> usize {
    Arc::as_ptr(node).cast::<()>().addr()
}

fn same(a: &Arc<dyn WaitNode>, b: &Arc<dyn WaitNode>) -> bool {
    address(a) == address(b)
}

/// Held while a wait on a node that others know of is recorded.
///
/// A wait that does not go up yet holds it alone. So no wait decides based on a
/// look that another is giving up, or on a wait that another takes back, and no
/// wait is recorded meanwhile. A wait that already goes up, by far the most
/// common, shares the lock. The rank of a node that others know of changes only
/// while the lock is held alone, so a shared wait stays in order whatever is
/// recorded beside it.
static JOINS: RwLock<()> = RwLock::new(());

/// A rank for a computation that nobody waits for, with room above it for all
/// that it starts. Anything else it later waits for existed before it, and so
/// has a higher rank.
fn below_all() -> i64 {
    const ROOM: i64 = 1 << 32;
    static LAST: AtomicI64 = AtomicI64::new(0);
    LAST.fetch_sub(ROOM, Ordering::Relaxed)
}

/// `waiter` waits on `on` for as long as this lives.
pub(crate) struct WaitGuard {
    waiter: Arc<dyn WaitNode>,
    on: Arc<dyn WaitNode>,
    /// The slot of this wait in the [`Waits`] of `waiter`.
    slot: usize,
}

impl WaitGuard {
    /// Record that the current computation waits on `new`. Nobody else may know
    /// `new` yet, and it must wait on nothing. Returns `None` outside a
    /// computation, where nothing can be waiting on the caller.
    pub(crate) fn enter(new: &Arc<impl WaitNode + 'static>) -> Option<Self> {
        let Some(waiter) = current_waiter() else {
            new.waits().lock().rank = below_all();
            return None;
        };
        Some(Self::enter_for(waiter, Arc::clone(new) as _))
    }

    fn enter_for(waiter: Arc<dyn WaitNode>, on: Arc<dyn WaitNode>) -> Self {
        let slot = {
            let mut list = waiter.waits().lock();
            // The only place that holds two of these locks. Nobody else can hold
            // the lock of the new node, so this cannot deadlock.
            on.waits().lock().rank = list.rank + 1;
            list.on.insert(Arc::clone(&on))
        };
        Self { waiter, on, slot }
    }

    /// Record that the current computation waits on `on`, a cell already in
    /// flight. This wait can close cycles. In each cycle with looks in it, a
    /// look is given up. If a cycle has no look in it, the wait is refused.
    pub(crate) fn join(on: &Arc<impl WaitNode + 'static>) -> Result<Option<Self>, WaitCycle> {
        match current_waiter() {
            Some(waiter) => Self::join_for(waiter, Arc::clone(on) as _).map(Some),
            None => Ok(None),
        }
    }

    fn join_for(waiter: Arc<dyn WaitNode>, on: Arc<dyn WaitNode>) -> Result<Self, WaitCycle> {
        {
            let _shared = JOINS.read().unwrap_or_else(|e| e.into_inner());
            // Do not lock both lists at once. Another wait may go the other way,
            // and lock them in the other order.
            let above = on.waits().lock().rank;
            let mut list = waiter.waits().lock();
            if above > list.rank {
                let slot = list.on.insert(Arc::clone(&on));
                drop(list);
                return Ok(Self { waiter, on, slot });
            }
        }
        let one = JOINS.write().unwrap_or_else(|e| e.into_inner());
        let (slot, rank) = {
            let mut list = waiter.waits().lock();
            (list.on.insert(Arc::clone(&on)), list.rank)
        };
        let wait = Self { waiter, on, slot };
        if let Err(refused) = wait.settle(rank) {
            // Remove the wait before `JOINS` is released. Otherwise the next
            // wait recorded would find the same cycle.
            drop(wait);
            drop(one);
            return Err(refused);
        }
        Ok(wait)
    }

    /// Break every cycle that this wait closes, then put the wait in order. The
    /// caller holds [`JOINS`] alone, so the waiter's `rank` cannot change.
    fn settle(&self, rank: i64) -> Result<(), WaitCycle> {
        if self.on.waits().lock().rank > rank {
            return Ok(());
        }
        while let Some(cycle) = self.find_cycle(rank, Through::Looks) {
            // Check this first. A refusal breaks every cycle that this wait
            // closes, so no look need be given up.
            if self.find_cycle(rank, Through::CellsOnly).is_some() {
                return Err(WaitCycle);
            }
            // If the cycle has no look, it ended since it was found, or the
            // check above would have refused it. Search again.
            if let Some(look) = cycle
                .iter()
                .filter_map(|n| n.as_look())
                .min_by_key(|l| l.rank())
            {
                look.give_up();
            }
        }
        if !self.waiter.is_out() {
            lift_above(rank, &self.on);
        }
        Ok(())
    }

    /// The nodes of a cycle `waiter → on → … → waiter`, if there is one.
    ///
    /// The nodes are read one after the other, and a wait can end meanwhile. So
    /// the waits of the cycle found may never have existed all at once. But none
    /// of these waits can be made meanwhile, because that takes [`JOINS`]. So a
    /// wait that is still there on a second read was there all the time. If all
    /// are still there, this is a deadlock, which nothing else resolves.
    /// Otherwise the search starts again.
    fn find_cycle(&self, rank: i64, through: Through) -> Option<Vec<Arc<dyn WaitNode>>> {
        loop {
            let cycle = self.search(rank, through)?;
            if holds(&cycle) {
                return Some(cycle);
            }
        }
    }

    fn search(&self, rank: i64, through: Through) -> Option<Vec<Arc<dyn WaitNode>>> {
        let passes = |n: &Arc<dyn WaitNode>| {
            !n.is_out() && (through == Through::Looks || n.as_look().is_none())
        };
        if !passes(&self.waiter) {
            return None;
        }
        let mut seen = rustc_hash::FxHashSet::default();
        // Depth first, and iterative, because a chain of waits can be as deep as
        // the graph. Each level is a node, and the nodes it waits on that are
        // still to be followed.
        let mut path = vec![(Arc::clone(&self.waiter), vec![Arc::clone(&self.on)])];
        while let Some((_, todo)) = path.last_mut() {
            let Some(next) = todo.pop() else {
                path.pop();
                continue;
            };
            if same(&next, &self.waiter) {
                return Some(path.into_iter().map(|(n, _)| n).collect());
            }
            if !seen.insert(address(&next)) || !passes(&next) {
                continue;
            }
            let list = next.waits().lock();
            // From here the waits only go up, so they cannot lead to the waiter.
            if list.rank >= rank {
                continue;
            }
            let todo = list.on.iter().map(|(_, n)| Arc::clone(n)).collect();
            drop(list);
            path.push((next, todo));
        }
        None
    }
}

/// Nodes to lift. The key is the current rank and the address of a node, and
/// the value holds the rank it needs.
type ToLift = BTreeMap<(i64, usize), (Arc<dyn WaitNode>, i64)>;

/// Gives `node` a rank above `rank`, and lifts each node that this overtakes
/// above the node that waits on it. The caller holds [`JOINS`] alone, and no
/// cycle may be left, or this would not end.
fn lift_above(rank: i64, node: &Arc<dyn WaitNode>) {
    fn needs_above(rank: i64, node: &Arc<dyn WaitNode>, to_lift: &mut ToLift) {
        let has = node.waits().lock().rank;
        if has <= rank && !node.is_out() {
            let new = || (Arc::clone(node), rank + 1);
            let (_, needs) = to_lift.entry((has, address(node))).or_insert_with(new);
            *needs = (rank + 1).max(*needs);
        }
    }
    let mut to_lift = ToLift::new();
    needs_above(rank, node, &mut to_lift);
    // Lift the lowest first. All nodes that wait on a node are below it. So when
    // its turn comes, the rank it needs is known, and each node is lifted once.
    while let Some((_, (node, rank))) = to_lift.pop_first() {
        let on: Vec<_> = {
            let mut list = node.waits().lock();
            list.rank = rank;
            list.on.iter().map(|(_, n)| Arc::clone(n)).collect()
        };
        for next in &on {
            needs_above(rank, next, &mut to_lift);
        }
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut list = self.waiter.waits().lock();
        // The slot belongs to this guard until here, so it is always occupied.
        drop(list.on.try_remove(self.slot));
        if list.on.is_empty() {
            // Free the slab: a finished cell stays in its map for the whole
            // request.
            list.on = Slab::new();
        }
    }
}

/// Which nodes a cycle may go through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Through {
    Looks,
    CellsOnly,
}

/// Whether each node of `cycle` still waits on the next, and the last on the
/// first.
fn holds(cycle: &[Arc<dyn WaitNode>]) -> bool {
    let next = cycle.iter().cycle().skip(1);
    std::iter::zip(cycle, next)
        .all(|(from, to)| !from.is_out() && from.waits().lock().on.iter().any(|(_, n)| same(n, to)))
}

struct Look<R> {
    waits: Waits,
    rank: R,
    given_up: AtomicBool,
    notify: tokio::sync::Notify,
}

impl<R> Look<R> {
    fn new(rank: R) -> Self {
        Self {
            waits: Waits::default(),
            rank,
            given_up: AtomicBool::new(false),
            notify: tokio::sync::Notify::new(),
        }
    }
}

impl<R: Fn() -> String + Send + Sync> WaitNode for Look<R> {
    fn waits(&self) -> &Waits {
        &self.waits
    }
    fn as_look(&self) -> Option<&dyn GiveUp> {
        Some(self)
    }
    fn is_out(&self) -> bool {
        self.given_up.load(Ordering::Acquire)
    }
}

impl<R: Fn() -> String> GiveUp for Look<R> {
    fn rank(&self) -> String {
        (self.rank)()
    }
    fn give_up(&self) {
        self.given_up.store(true, Ordering::Release);
        self.notify.notify_one();
    }
}

/// A [`look`] was given up, or a wait was refused: the computation to wait for
/// itself waits on the caller's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitCycle;

impl std::fmt::Display for WaitCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("what is waited for waits on the computation waiting for it")
    }
}

impl std::error::Error for WaitCycle {}

/// Await `fut`, whose value the current computation can do without. If a cell
/// that `fut` waits on waits, through any number of cells, on the current
/// computation, `fut` is dropped and this returns [`WaitCycle`].
///
/// When a cycle goes through several looks, the one with the smallest `rank`
/// is given up. `rank` is called only when a cycle is found.
pub fn look<F: Future, R: Fn() -> String + Send + Sync + 'static>(
    rank: R,
    fut: F,
) -> impl Future<Output = Result<F::Output, WaitCycle>> + use<F, R> {
    // Box the future before wrapping it. The future of a resolution is large,
    // and each wrapper would hold a copy of it. The copies would add up on one
    // stack, because the first poll of a cold cell runs on its caller's stack.
    look_boxed(rank, Box::pin(fut))
}

async fn look_boxed<F: Future>(
    rank: impl Fn() -> String + Send + Sync + 'static,
    fut: std::pin::Pin<Box<F>>,
) -> Result<F::Output, WaitCycle> {
    if current_waiter().is_none() {
        // Not inside a computation: nothing can wait on this one.
        return Ok(fut.await);
    }
    let look = Arc::new(Look::new(rank));
    let _wait = WaitGuard::enter(&look);
    tokio::select! {
        biased;
        out = scope_waiter(Arc::clone(&look) as _, fut) => Ok(out),
        () = look.notify.notified() => Err(WaitCycle),
    }
}

/// The computation that the current task works for. Carry it to code that runs
/// for that computation on another task, so that a wait there is recorded as a
/// wait of the computation.
#[derive(Clone)]
pub struct WaitCtx(Option<Arc<dyn WaitNode>>);

impl std::fmt::Debug for WaitCtx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("WaitCtx").field(&self.0.is_some()).finish()
    }
}

impl WaitCtx {
    pub fn current() -> Self {
        Self(current_waiter())
    }

    /// Run `fut` for the computation the polling task already works for. On a
    /// task that works for none, run it for the captured one.
    ///
    /// Use this for a callback that may come from anywhere. A callback made from
    /// inside a cell of the caller's own waits for that cell, and others than
    /// the captured computation may be waiting on that cell.
    pub fn scope_if_none<F: Future>(self, fut: F) -> impl Future<Output = F::Output> + use<F> {
        // Boxed first, as in `look`.
        let fut = Box::pin(fut);
        async move {
            // Read this on the first poll, so that the task that waits reads it.
            match current_waiter() {
                Some(_) => fut.await,
                None => self.scope(fut).await,
            }
        }
    }

    /// Run `fut` for the captured computation. Outside one, `fut` runs as is.
    pub fn scope<F: Future>(self, fut: F) -> impl Future<Output = F::Output> + use<F> {
        // Boxed first, as in `look`.
        let fut = Box::pin(fut);
        async move {
            match self.0 {
                Some(waiter) => scope_waiter(waiter, fut).await,
                None => fut.await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Memoizer, spawn_with_cycle_ctx};
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::time::Duration;
    use tokio::sync::Semaphore;

    type Memo = Arc<Memoizer<&'static str, Result<String, Arc<anyhow::Error>>>>;

    fn memo() -> Memo {
        Arc::new(Memoizer::with_tag_task(
            "wait_graph_test",
            tokio::runtime::Handle::current(),
        ))
    }

    async fn bounded<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(20), fut)
            .await
            .expect("deadlocked")
    }

    /// `key` looks at `at`, once `gate` opens.
    fn looker(m: &Memo, key: &'static str, at: &'static str, gate: &Arc<Semaphore>) -> Task {
        let (m, gate) = (Arc::clone(m), Arc::clone(gate));
        tokio::spawn(async move {
            let inner = Arc::clone(&m);
            m.once(key, move || async move {
                drop(gate.acquire().await?);
                let seen = look(
                    move || at.to_owned(),
                    inner.once(at, || async { anyhow::Ok("fresh".to_owned()) }),
                )
                .await;
                Ok(match seen {
                    Ok(v) => format!("saw {}", v.map_err(|e| anyhow::anyhow!("{e:#}"))?),
                    Err(WaitCycle) => "gave up".to_owned(),
                })
            })
            .await
            .expect("computes")
        })
    }

    type Task = tokio::task::JoinHandle<String>;

    /// `key` needs `on`, once `gate` opens.
    fn needer(m: &Memo, key: &'static str, on: &'static str, gate: &Arc<Semaphore>) -> Task {
        let (m, gate) = (Arc::clone(m), Arc::clone(gate));
        tokio::spawn(async move {
            let inner = Arc::clone(&m);
            m.once(key, move || async move {
                drop(gate.acquire().await?);
                let v = inner
                    .once(on, || async { anyhow::Ok("fresh".to_owned()) })
                    .await
                    .map_err(|e| anyhow::anyhow!("{e:#}"))?;
                Ok(format!("{key}({v})"))
            })
            .await
            .expect("computes")
        })
    }

    async fn in_flight(m: &Memo, keys: &[&'static str]) {
        bounded(async {
            while !keys.iter().all(|k| m.inner.in_flight(k)) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    /// Until the cell of `key` waits for another.
    async fn waits(m: &Memo, key: &'static str) {
        bounded(async {
            while !m.inner.waits(&key) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;
    }

    /// A computation that is not a cell, whose waits a test can read.
    #[derive(Default)]
    struct Node {
        waits: Waits,
        out: AtomicBool,
    }

    impl WaitNode for Node {
        fn waits(&self) -> &Waits {
            &self.waits
        }
        fn is_out(&self) -> bool {
            self.out.load(Ordering::SeqCst)
        }
    }

    impl Node {
        /// One that nobody waits for.
        fn first() -> Arc<Self> {
            let node = Arc::new(Self::default());
            assert!(WaitGuard::enter(&node).is_none());
            node
        }
    }

    fn enter(from: &Arc<Node>, on: &Arc<Node>) -> WaitGuard {
        WaitGuard::enter_for(Arc::clone(from) as _, Arc::clone(on) as _)
    }

    fn join(from: &Arc<Node>, on: &Arc<Node>) -> Result<WaitGuard, WaitCycle> {
        WaitGuard::join_for(Arc::clone(from) as _, Arc::clone(on) as _)
    }

    /// A cell that waits on a whole selection removes each wait by its slot, not
    /// by a scan. Removing the last wait first is the worst order for a scan.
    #[test]
    fn many_waits_of_one_cell_are_removed_in_linear_time() {
        const WAITS: usize = 100_000;
        let node = Node::first();
        let started = std::time::Instant::now();
        let mut guards: Vec<_> = (0..WAITS)
            .map(|_| enter(&node, &Arc::new(Node::default())))
            .collect();
        assert_eq!(node.waits.lock().on.len(), WAITS);
        while guards.pop().is_some() {}
        let left = node.waits.lock().on.capacity();
        assert_eq!(left, 0, "the memory is freed");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    /// A freed slot is reused, and the waits around it stay.
    #[test]
    fn a_removed_wait_leaves_the_others() {
        let node = Node::first();
        let on = [(); 4].map(|()| Arc::new(Node::default()));
        let waits_on = || {
            let list = node.waits.lock();
            on.each_ref().map(|n| {
                let n = Arc::clone(n) as Arc<dyn WaitNode>;
                list.on.iter().any(|(_, w)| same(w, &n))
            })
        };
        let [a, b, c, d] = &on;
        let (first, second, third) = (enter(&node, a), enter(&node, b), enter(&node, c));
        drop(second);
        assert_eq!(waits_on(), [true, false, true, false]);
        let fourth = enter(&node, d);
        assert_eq!(waits_on(), [true, false, true, true]);
        drop((first, third, fourth));
        assert_eq!(waits_on(), [false; 4]);
    }

    /// When a caller stops waiting, itself or in a look, its wait is removed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_wait_leaves_no_edge() {
        let m = memo();
        let (never, open) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(1)));
        let x = needer(&m, "x", "leaf", &never);
        in_flight(&m, &["x"]).await;
        let join = || m.once("x", || async { anyhow::Ok("fresh".to_owned()) });

        let node = Node::first();
        let mut joiner = Box::pin(scope_waiter(Arc::clone(&node) as _, join()));
        assert!(futures::poll!(joiner.as_mut()).is_pending());
        assert_eq!(node.waits.lock().on.len(), 1);
        drop(joiner);
        assert_eq!(node.waits.lock().on.len(), 0);

        let looking = look(|| "x".to_owned(), join());
        let mut looking = Box::pin(scope_waiter(Arc::clone(&node) as _, looking));
        assert!(futures::poll!(looking.as_mut()).is_pending());
        let the_look = {
            let list = node.waits.lock();
            let (_, on) = list.on.iter().next().expect("waits on the look");
            Arc::clone(on)
        };
        let of_look = || the_look.waits().lock().on.len();
        assert_eq!(of_look(), 1, "the look waits on x");
        drop(looking);
        assert_eq!(node.waits.lock().on.len(), 0);
        assert_eq!(of_look(), 0);

        never.add_permits(1);
        assert_eq!(bounded(x).await.expect("x"), "x(fresh)");
        // The cell itself still works: one that needs it gets its value.
        let y = needer(&m, "y", "x", &open);
        assert_eq!(bounded(y).await.expect("y"), "y(x(fresh))");
    }

    /// Whichever wait comes last, the look is given up, and the cell that needs
    /// the other gets its value.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_look_in_a_cycle_is_given_up_whichever_wait_closes_it() {
        for look_first in [true, false] {
            let m = memo();
            let (look_gate, need_gate) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
            let q = looker(&m, "q", "x", &look_gate);
            let x = needer(&m, "x", "q", &need_gate);
            in_flight(&m, &["q", "x"]).await;
            let ((first, waiting), last) = if look_first {
                ((&look_gate, "q"), &need_gate)
            } else {
                ((&need_gate, "x"), &look_gate)
            };
            first.add_permits(1);
            waits(&m, waiting).await;
            last.add_permits(1);
            assert_eq!(bounded(q).await.expect("q"), "gave up");
            assert_eq!(bounded(x).await.expect("x"), "x(gave up)");
        }
    }

    /// A caller that joins a cell waits for its value, and never makes a cell.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_joined_cell_is_waited_for_and_never_made() {
        let m = memo();
        assert!(m.join(&"x").await.is_none());
        assert!(m.peek("x").is_none(), "no cell is left behind");

        let gate = Arc::new(Semaphore::new(0));
        let x = needer(&m, "x", "leaf", &gate);
        in_flight(&m, &["x"]).await;
        assert_eq!(m.in_flight_keys(|_| true), ["x"]);
        assert!(m.in_flight_keys(|k| *k != "x").is_empty());
        let mut joiner = Box::pin(m.join(&"x"));
        assert!(futures::poll!(joiner.as_mut()).is_pending());
        // The caller that started the cell is gone. The cell is still computed
        // for the one that joined.
        x.abort();
        assert!(x.await.expect_err("aborted").is_cancelled());
        assert!(futures::poll!(joiner.as_mut()).is_pending());
        gate.add_permits(1);
        let joined = bounded(joiner).await.expect("a cell").expect("computes");
        assert_eq!(joined, "x(fresh)");
        let again = m.join(&"x").await.expect("done").expect("computes");
        assert_eq!(again, "x(fresh)");
        assert!(m.in_flight_keys(|_| true).is_empty());
    }

    /// The joined cell waits on the cell that joins it, whichever wait comes
    /// first.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_look_that_joins_a_cell_in_a_cycle_is_given_up() {
        for look_first in [true, false] {
            let m = memo();
            let (look_gate, need_gate) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
            let q: Task = tokio::spawn({
                let (m, gate) = (Arc::clone(&m), Arc::clone(&look_gate));
                async move {
                    let inner = Arc::clone(&m);
                    m.once("q", move || async move {
                        drop(gate.acquire().await?);
                        let joined = look(String::new, async { inner.join(&"x").await }).await;
                        Ok(if joined.is_err() { "gave up" } else { "saw x" }.to_owned())
                    })
                    .await
                    .expect("computes")
                }
            });
            let x = needer(&m, "x", "q", &need_gate);
            in_flight(&m, &["q", "x"]).await;
            let ((first, waiting), last) = if look_first {
                ((&look_gate, "q"), &need_gate)
            } else {
                ((&need_gate, "x"), &look_gate)
            };
            first.add_permits(1);
            waits(&m, waiting).await;
            last.add_permits(1);
            assert_eq!(bounded(q).await.expect("q"), "gave up");
            assert_eq!(bounded(x).await.expect("x"), "x(gave up)");
        }
    }

    /// Both waits are added at once. The search of one of them finds the other.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn racing_waits_never_miss_the_cycle() {
        for _ in 0..500 {
            let m = memo();
            let gate = Arc::new(Semaphore::new(0));
            let q = looker(&m, "q", "x", &gate);
            let x = needer(&m, "x", "q", &gate);
            in_flight(&m, &["q", "x"]).await;
            gate.add_permits(2);
            assert_eq!(bounded(q).await.expect("q"), "gave up");
            assert_eq!(bounded(x).await.expect("x"), "x(gave up)");
        }
    }

    /// A look at a slow cell that does not wait on the looker is not a cycle.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_look_outside_a_cycle_is_waited_for() {
        let m = memo();
        let (open, slow) = (Arc::new(Semaphore::new(1)), Arc::new(Semaphore::new(0)));
        let x = needer(&m, "x", "leaf", &slow);
        in_flight(&m, &["x"]).await;
        let q = looker(&m, "q", "x", &open);
        // Wait for `q` before `y` asks for it. Otherwise `y` may be the one that
        // computes `q`.
        in_flight(&m, &["q"]).await;
        let y = needer(&m, "y", "q", &open);
        in_flight(&m, &["y"]).await;
        waits(&m, "q").await;
        waits(&m, "y").await;
        slow.add_permits(1);
        assert_eq!(bounded(q).await.expect("q"), "saw x(fresh)");
        assert_eq!(bounded(x).await.expect("x"), "x(fresh)");
        assert_eq!(bounded(y).await.expect("y"), "y(saw x(fresh))");
    }

    /// Runs cells that need each other. All are started before any continues.
    /// Each entry of `needs` is a cell and the cells it needs, all at once. The
    /// cells are released in `order`, one after the other or together. Returns
    /// how many of their waits were refused.
    async fn refused(
        needs: &[(&'static str, &[&'static str])],
        order: &[usize],
        together: bool,
    ) -> usize {
        let m = memo();
        let refused = Arc::new(AtomicUsize::new(0));
        let mut cells = Vec::new();
        for (key, on) in needs {
            let gate = Arc::new(Semaphore::new(0));
            let (memo, held, refused) = (Arc::clone(&m), Arc::clone(&gate), Arc::clone(&refused));
            let (key, on) = (*key, on.to_vec());
            let asked = Arc::new(Semaphore::new(0));
            let asks = Arc::clone(&asked);
            let task = tokio::spawn(async move {
                let inner = Arc::clone(&memo);
                let body = move || async move {
                    drop(held.acquire().await?);
                    let needed = on
                        .iter()
                        .map(|on| inner.try_once(on, || async { anyhow::Ok("fresh".to_owned()) }));
                    let mut needed = futures::future::join_all(needed);
                    // Every wait is made, or refused, by the first poll.
                    let first = futures::poll!(&mut needed);
                    asks.add_permits(1);
                    let all = match first {
                        std::task::Poll::Ready(all) => all,
                        std::task::Poll::Pending => needed.await,
                    };
                    for got in all {
                        match got {
                            Ok(got) => assert_eq!(got.expect("computes"), "done"),
                            Err(WaitCycle) => drop(refused.fetch_add(1, Ordering::SeqCst)),
                        }
                    }
                    Ok("done".to_owned())
                };
                memo.once(key, body).await.expect("computes")
            });
            in_flight(&m, &[key]).await;
            cells.push((task, gate, asked));
        }
        for i in order {
            let (_, gate, asked) = cells.get(*i).expect("a cell");
            gate.add_permits(1);
            if !together {
                bounded(asked.acquire()).await.expect("open").forget();
            }
        }
        for (task, ..) in cells {
            assert_eq!(bounded(task).await.expect("ends"), "done");
        }
        refused.load(Ordering::SeqCst)
    }

    /// In a cycle with no look, exactly one wait is refused. Its caller
    /// continues, and so do the others.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn one_wait_of_a_cycle_of_cells_is_refused() {
        let two: &[(_, &[_])] = &[("a", &["b"]), ("b", &["a"])];
        for order in [[0, 1], [1, 0]] {
            assert_eq!(refused(two, &order, false).await, 1);
        }
        let itself: &[(_, &[_])] = &[("a", &["a"])];
        assert_eq!(refused(itself, &[0], false).await, 1);
        let three: &[(_, &[_])] = &[("a", &["b"]), ("b", &["c"]), ("c", &["a"])];
        for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
            assert_eq!(refused(three, &order, false).await, 1);
        }
        for _ in 0..300 {
            assert_eq!(refused(two, &[0, 1], true).await, 1);
            assert_eq!(refused(three, &[0, 1, 2], true).await, 1);
        }
    }

    /// Two cycles share the wait of `a` on `b`. If that wait comes last, it alone
    /// is refused. Otherwise one wait of each cycle is refused.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cycles_that_share_a_wait_are_all_broken() {
        let needs: &[(_, &[_])] = &[("a", &["b"]), ("b", &["a", "c"]), ("c", &["a"])];
        assert_eq!(refused(needs, &[1, 2, 0], false).await, 1);
        assert_eq!(refused(needs, &[0, 1, 2], false).await, 2);
        for _ in 0..300 {
            let refused = refused(needs, &[0, 1, 2], true).await;
            assert!((1..=2).contains(&refused), "{refused}");
        }
    }

    /// Every cell needs every other. All of them end.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cells_that_all_need_each_other_end() {
        const KEYS: [&str; 8] = ["a", "b", "c", "d", "e", "f", "g", "h"];
        let needs: Vec<(_, &[_])> = KEYS.iter().map(|k| (*k, &KEYS[..])).collect();
        for _ in 0..50 {
            // Of the 64 waits, those left form no cycle: at most 28.
            let refused = refused(&needs, &[0, 1, 2, 3, 4, 5, 6, 7], true).await;
            assert!((8..=64).contains(&refused), "{refused}");
        }
    }

    /// A wait that is in no cycle is never refused, whatever waits around it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wait_outside_a_cycle_is_never_refused() {
        let needs: &[(_, &[_])] = &[("a", &["b", "c", "d"]), ("b", &["d"]), ("c", &["b", "d"])];
        let needs = [needs, &[("d", &[])]].concat();
        for _ in 0..300 {
            assert_eq!(refused(&needs, &[0, 1, 2, 3], true).await, 0);
        }
    }

    /// One wait closes two cycles at once: one of cells only, and one with a look
    /// in it. The wait is refused, which breaks both, so the look continues.
    /// Without the cycle of cells, the look is given up.
    #[test]
    fn a_look_is_not_given_up_for_a_wait_that_is_refused() {
        let (a, b) = (Node::first(), Node::first());
        let the_look = Arc::new(Look::new(String::new));
        let b_on_a = join(&b, &a).expect("no cycle");
        let _b_on_look = WaitGuard::enter_for(Arc::clone(&b) as _, Arc::clone(&the_look) as _);
        let _look_on_a =
            WaitGuard::join_for(Arc::clone(&the_look) as _, Arc::clone(&a) as _).expect("no cycle");
        assert!(join(&a, &b).is_err());
        assert!(!the_look.is_out());
        assert!(a.waits.is_empty(), "taken back");
        drop(b_on_a);
        assert!(join(&a, &b).is_ok());
        assert!(the_look.is_out());
    }

    /// If one wait of a cycle has ended since it was read, it is not a cycle.
    #[test]
    fn a_cycle_half_gone_is_no_cycle() {
        let nodes = [(); 3].map(|()| Node::first());
        let [a, b, c] = &nodes;
        let (_ab, bc) = (join(a, b), join(b, c).expect("no cycle"));
        let cycle = nodes.each_ref().map(|n| Arc::clone(n) as Arc<dyn WaitNode>);
        assert!(!holds(&cycle), "c does not wait on a");
        // The state before the cycle is found. `join` would refuse this wait.
        let c_on_a = enter(c, a);
        assert!(holds(&cycle));
        drop(bc);
        assert!(!holds(&cycle));
        drop(c_on_a);
    }

    /// A cell that got its value from elsewhere blocks nobody, whatever its body
    /// still waits for until it is dropped. So a wait on it is not refused.
    #[test]
    fn a_cell_that_is_over_is_in_no_cycle() {
        let (cell, over) = (Node::first(), Node::first());
        let _on_cell = join(&over, &cell).expect("no cycle");
        assert!(join(&cell, &over).is_err());
        over.out.store(true, Ordering::SeqCst);
        assert!(join(&cell, &over).is_ok());
    }

    struct Rand(u64);

    impl Rand {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            usize::try_from(self.0 % u64::try_from(n).expect("fits")).expect("fits")
        }
    }

    /// Whether `from` waits on `to`, through any of `waits`.
    fn leads(
        waits: &[(Arc<Node>, Arc<Node>, WaitGuard)],
        from: &Arc<Node>,
        to: &Arc<Node>,
    ) -> bool {
        let (mut todo, mut seen) = (vec![from], Vec::<&Arc<Node>>::new());
        while let Some(at) = todo.pop() {
            if at.is_out() || seen.iter().any(|s| Arc::ptr_eq(s, at)) {
                continue;
            }
            if Arc::ptr_eq(at, to) {
                return true;
            }
            seen.push(at);
            let next = waits.iter().filter(|(from, ..)| Arc::ptr_eq(from, at));
            todo.extend(next.map(|(_, on, _)| on));
        }
        false
    }

    /// Whether each wait goes up, except those from or to a node that is out.
    fn in_order(waits: &[(Arc<Node>, Arc<Node>, WaitGuard)]) -> bool {
        waits.iter().all(|(from, on, _)| {
            let rank = |n: &Arc<Node>| n.waits.lock().rank;
            from.is_out() || on.is_out() || rank(from) < rank(on)
        })
    }

    /// A wait is refused if and only if it closes a cycle. All the others go up,
    /// in whatever order waits start and end.
    #[test]
    fn what_is_refused_is_what_closes_a_cycle() {
        let (mut refused, mut taken) = (0, 0);
        for seed in 1..400 {
            let mut rand = Rand(seed * 0x9E37_79B9);
            let mut nodes: Vec<_> = (0..4 + rand.below(10)).map(|_| Node::first()).collect();
            let mut waits = Vec::new();
            for step in 0..120 {
                let from = Arc::clone(nodes.get(rand.below(nodes.len())).expect("a node"));
                let on = Arc::clone(nodes.get(rand.below(nodes.len())).expect("a node"));
                match rand.below(20) {
                    0..=3 if !waits.is_empty() => drop(waits.swap_remove(rand.below(waits.len()))),
                    4 => {
                        let new = Arc::new(Node::default());
                        let wait = enter(&from, &new);
                        nodes.push(Arc::clone(&new));
                        waits.push((from, new, wait));
                    }
                    5 if rand.below(4) == 0 => from.out.store(true, Ordering::SeqCst),
                    _ => {
                        let closes = !from.is_out() && leads(&waits, &on, &from);
                        let got = join(&from, &on);
                        assert_eq!(got.is_err(), closes, "seed {seed}, step {step}");
                        match got {
                            Ok(wait) => waits.push((from, on, wait)),
                            Err(WaitCycle) => refused += 1,
                        }
                        taken += 1;
                    }
                }
                assert!(in_order(&waits), "seed {seed}, step {step}");
            }
        }
        assert!(refused > taken / 20, "{refused} of {taken}");
        assert!(refused < taken * 19 / 20, "{refused} of {taken}");
    }

    /// Waits made from many threads at once leave no cycle.
    #[test]
    fn waits_made_at_once_are_in_order() {
        for seed in 1..60 {
            let nodes = [(); 12].map(|()| Node::first());
            let nodes = &nodes;
            let left: Vec<_> = std::thread::scope(|scope| {
                let threads: Vec<_> = (1..=6)
                    .map(|thread| {
                        scope.spawn(move || {
                            let mut rand = Rand(seed * 1_000 + thread);
                            let mut nodes = nodes.to_vec();
                            let mut waits = Vec::new();
                            for _ in 0..400 {
                                let from = nodes.get(rand.below(nodes.len())).expect("a node");
                                let from = Arc::clone(from);
                                match rand.below(10) {
                                    0..=3 if !waits.is_empty() => {
                                        drop(waits.swap_remove(rand.below(waits.len())));
                                    }
                                    4 => {
                                        let new = Arc::new(Node::default());
                                        let wait = enter(&from, &new);
                                        nodes.push(Arc::clone(&new));
                                        waits.push((from, new, wait));
                                    }
                                    _ => {
                                        let on = nodes.get(rand.below(nodes.len()));
                                        let on = Arc::clone(on.expect("a node"));
                                        if let Ok(wait) = join(&from, &on) {
                                            waits.push((from, on, wait));
                                        }
                                    }
                                }
                            }
                            waits
                        })
                    })
                    .collect();
                let ended = threads.into_iter().map(|t| t.join().expect("ends"));
                ended.flatten().collect()
            });
            assert!(left.len() > 6, "{} waits left", left.len());
            assert!(in_order(&left), "seed {seed}");
        }
    }

    /// A long chain of cells that only wait for each other, with its waits made
    /// in any order. If each wait searched everything below it, this would take
    /// minutes.
    #[test]
    fn the_waits_of_a_long_chain_are_cheap() {
        const LONG: usize = 100_000;
        let started = std::time::Instant::now();
        for made in ["top first", "bottom first"] {
            for joined in ["as made", "in any order"] {
                let mut chain: Vec<_> = (0..LONG).map(|_| Node::first()).collect();
                if made == "bottom first" {
                    chain.reverse();
                }
                let mut pairs: Vec<_> = std::iter::zip(&chain, chain.iter().skip(1)).collect();
                if made == "bottom first" {
                    pairs.reverse();
                }
                if joined == "in any order" {
                    let mut rand = Rand(7);
                    for i in (1..pairs.len()).rev() {
                        pairs.swap(i, rand.below(i + 1));
                    }
                }
                let waits: Vec<_> = pairs
                    .iter()
                    .map(|(from, on)| join(from, on).expect("no cycle"))
                    .collect();
                drop(waits);
            }
        }
        let took = started.elapsed();
        assert!(took < Duration::from_secs(30), "took {took:?}");
    }

    /// One node waits for a whole graph, entered from the bottom. Each node of
    /// the graph then waits for some below it. So every wait goes against the
    /// order the nodes were made in, and lifts everything under it once more
    /// (module docs). The graph is as large as that of a deep build.
    #[test]
    fn the_waits_of_one_waiter_on_a_deep_graph_are_bounded() {
        const DEEP: usize = 100;
        const WIDE: usize = 100;
        let started = std::time::Instant::now();
        let mut rand = Rand(7);
        let root = Node::first();
        let mut waits = Vec::new();
        let mut below: Vec<Arc<Node>> = Vec::new();
        for _ in 0..DEEP {
            let mut layer = Vec::new();
            for _ in 0..WIDE {
                let node = Arc::new(Node::default());
                waits.push(WaitGuard::enter_for(
                    Arc::clone(&root) as _,
                    Arc::clone(&node) as _,
                ));
                for _ in 0..10.min(below.len()) {
                    let on = below.get(rand.below(below.len())).expect("a node");
                    waits.push(join(&node, on).expect("no cycle"));
                }
                layer.push(node);
            }
            below = layer;
        }
        let took = started.elapsed();
        println!("{} waits in {took:?}", waits.len());
        assert!(took < Duration::from_secs(30), "took {took:?}");
    }

    /// Two cells look at each other. The look with the smaller rank is given up,
    /// whichever comes last.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn of_two_looks_the_smaller_rank_is_given_up() {
        for a_first in [true, false] {
            let m = memo();
            let (ga, gb) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
            let a = looker(&m, "a", "b", &ga);
            let b = looker(&m, "b", "a", &gb);
            in_flight(&m, &["a", "b"]).await;
            let ((first, waiting), last) = if a_first {
                ((&ga, "a"), &gb)
            } else {
                ((&gb, "b"), &ga)
            };
            first.add_permits(1);
            waits(&m, waiting).await;
            last.add_permits(1);
            // `b`'s look is ranked "a".
            assert_eq!(bounded(b).await.expect("b"), "gave up");
            assert_eq!(bounded(a).await.expect("a"), "saw gave up");
        }
    }

    /// A wait on another task counts as a wait of the cell it works for: on a
    /// task that the cell spawned, and through a captured context on a task that
    /// inherits nothing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wait_on_another_task_counts_as_its_computations() {
        for inherited in [true, false] {
            let m = memo();
            let (look_gate, need_gate) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
            let q = looker(&m, "q", "x", &look_gate);
            let x = tokio::spawn({
                let (m, gate) = (Arc::clone(&m), Arc::clone(&need_gate));
                async move {
                    let inner = Arc::clone(&m);
                    m.once("x", move || async move {
                        let need = async move {
                            drop(gate.acquire().await?);
                            inner
                                .once("q", || async { anyhow::Ok("fresh".to_owned()) })
                                .await
                                .map_err(|e| anyhow::anyhow!("{e:#}"))
                        };
                        if inherited {
                            spawn_with_cycle_ctx(need).await?
                        } else {
                            tokio::spawn(WaitCtx::current().scope(need)).await?
                        }
                    })
                    .await
                    .expect("computes")
                }
            });
            in_flight(&m, &["q", "x"]).await;
            look_gate.add_permits(1);
            need_gate.add_permits(1);
            assert_eq!(bounded(q).await.expect("q"), "gave up");
            assert_eq!(bounded(x).await.expect("x"), "gave up");
        }
    }
}
