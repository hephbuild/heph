//! Who waits on whom among in-flight cells, so that none waits forever.
//!
//! Every in-flight cell holds the list of cells its body is waiting on. Two
//! computations that each wait on the other never finish, and most of the time
//! that cannot happen: the engine refuses a dependency cycle before waiting on
//! it. The exception is what is computed only to be looked at: no dependency
//! is recorded for it, so its waits can close a cycle nothing else sees. Such
//! a cycle is broken in one of two ways:
//!
//! - It goes through a [`look`], a wait its caller can do without. That look
//!   is given up, and nothing else fails.
//! - It is made of cells only: whoever looks is outside, and waits for one of
//!   them. The wait that closes the cycle is then refused ([`WaitCycle`]), and
//!   its caller has to do without, or compute the value for itself.
//!
//! So every cycle is broken, and by one party. A new cell waits on nothing
//! yet, so a cycle always has a wait on a cell that was already in flight, and
//! each of those is recorded before it looks for a cycle: the last one recorded
//! sees the whole of it. The searches run one at a time, and a wait that is
//! refused is taken back before the next one starts, which then finds no such
//! cycle. No clock is involved. What is left when all of them have settled
//! holds no cycle, so some cell in it waits for no other, and can go on.
//!
//! What the looking computation makes of a look given up is its own affair,
//! and can depend on timing: with two looks in one cycle, or cycles that share
//! a look, which looks are given up depends on which waits were there when a
//! cycle was found. So can which wait of a cycle is refused.
//!
//! Cycles are only looked for while somebody computes something to look at it:
//! a look is live, or a [`Speculating`].
//!
//! What is recorded is a wait the waiter cannot go on without. A caller that
//! waits for a cell *or* something else must not record it (run it outside the
//! [`WaitCtx`], e.g. on a plain spawned task), or a look could be given up for
//! a deadlock that would have resolved itself.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use slab::Slab;

use super::task_cell::{current_waiter, scope_waiter};

/// The nodes one node waits on, one entry per wait. A slab, so a wait is
/// removed by its slot: a cell can wait on every target of a large selection.
#[derive(Default)]
pub(crate) struct Waits(Mutex<WaitList>);

#[derive(Default)]
struct WaitList {
    waits: Slab<Wait>,
    /// How many waits there ever were.
    made: u64,
}

#[derive(Clone)]
struct Wait {
    on: Arc<dyn WaitNode>,
    /// Which wait of its node this is: one taken back and made again is
    /// another.
    serial: u64,
}

impl Waits {
    fn lock(&self) -> MutexGuard<'_, WaitList> {
        // The critical sections insert, remove or clone; poisoning means
        // nothing.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lock().waits.is_empty()
    }
}

/// An in-flight cell, or a [`look`].
pub(crate) trait WaitNode: Send + Sync {
    fn waits(&self) -> &Waits;
    /// How to give this node's wait up; `None` for a cell, whose value others
    /// need.
    fn as_look(&self) -> Option<&dyn GiveUp> {
        None
    }
    /// Whether nobody waits for this node any more, or is about to stop: a
    /// cell with a value, whose body is still being taken down. What such a
    /// body waits for holds nobody up.
    fn is_over(&self) -> bool {
        false
    }
}

/// A wait that can be given up.
pub(crate) trait GiveUp {
    /// Decides which look of a cycle is given up: the smallest. Not the one
    /// that closed the cycle, which is whichever came last. It settles one
    /// cycle, not which cycles come to exist.
    fn rank(&self) -> String;
    fn give_up(&self);
    fn given_up(&self) -> bool;
}

fn same(a: &Arc<dyn WaitNode>, b: &Arc<dyn WaitNode>) -> bool {
    std::ptr::addr_eq(Arc::as_ptr(a), Arc::as_ptr(b))
}

/// `waiter` waits on `on` for as long as this lives.
pub(crate) struct WaitGuard {
    waiter: Arc<dyn WaitNode>,
    on: Arc<dyn WaitNode>,
    /// Where `waiter`'s [`Waits`] hold this wait.
    slot: usize,
}

impl WaitGuard {
    /// Record that the current computation waits on `on`; `None` outside one,
    /// where nothing can be waiting on the caller.
    pub(crate) fn enter(on: impl FnOnce() -> Arc<dyn WaitNode>) -> Option<Self> {
        let waiter = current_waiter()?;
        let on = on();
        let slot = {
            let mut list = waiter.waits().lock();
            list.made += 1;
            let serial = list.made;
            let on = Arc::clone(&on);
            list.waits.insert(Wait { on, serial })
        };
        Some(Self { waiter, on, slot })
    }

    /// [`enter`](Self::enter) for a wait on a cell already in flight, which
    /// can close a cycle: the looks it closes one with are given up. One that
    /// closes a cycle with no look in it is refused, and taken back.
    pub(crate) fn join(on: impl FnOnce() -> Arc<dyn WaitNode>) -> Result<Option<Self>, WaitCycle> {
        match Self::enter(on) {
            Some(wait) => wait.settle().map(Some),
            None => Ok(None),
        }
    }

    fn settle(self) -> Result<Self, WaitCycle> {
        // Pairs with the increments of `LIVE`: of the joined waits that make up
        // a cycle, the last to pass its fence sees all the others and what is
        // live, so no cycle is missed by every one of them.
        std::sync::atomic::fence(Ordering::SeqCst);
        if LIVE.load(Ordering::SeqCst) == 0 {
            return Ok(self);
        }
        // A node that waits on nothing needs no search, nor the process-wide
        // lock below. No cycle is missed by it: a wait on a new cell or look
        // is recorded before that node can wait on anything, so the edge that
        // completes a cycle is always a joined wait. The last joined wait of
        // the cycle to pass its fence sees every other edge, `on`'s own
        // outgoing one included, and does not return here.
        if self.on.waits().is_empty() {
            return Ok(self);
        }
        // One search at a time, so none decides on a look another is giving
        // up, or on a wait another takes back.
        static SEARCH: Mutex<()> = Mutex::new(());
        let one = SEARCH.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(cycle) = self.find_cycle(Through::Looks) {
            // First, for it breaks every cycle this wait closes: no look is
            // then given up for nothing.
            if self.find_cycle(Through::CellsOnly).is_some() {
                // Before the next search starts.
                drop(self);
                drop(one);
                return Err(WaitCycle);
            }
            // One without a look is over by now: look again.
            if let Some(look) = cycle
                .iter()
                .filter_map(|(n, _)| n.as_look())
                .min_by_key(|l| l.rank())
            {
                look.give_up();
            }
        }
        Ok(self)
    }

    /// The nodes of a cycle `waiter → on → … → waiter`, if there is one, each
    /// with its wait on the next.
    ///
    /// The nodes are read one after the other, so what was found may never have
    /// held at once. A wait still there on a second read was there when the
    /// first read ended, so all of them were at once: a deadlock, which nothing
    /// else undoes. Otherwise a wait ended meanwhile, and the search starts
    /// over.
    fn find_cycle(&self, through: Through) -> Option<Cycle> {
        loop {
            let cycle = self.search(through)?;
            if holds(&cycle) {
                return Some(cycle);
            }
        }
    }

    fn search(&self, through: Through) -> Option<Cycle> {
        let passes = |n: &Arc<dyn WaitNode>| match n.as_look() {
            // One given up is on its way out.
            Some(look) => through == Through::Looks && !look.given_up(),
            None => !n.is_over(),
        };
        if !passes(&self.waiter) {
            return None;
        }
        let own = self.waiter.waits().lock().waits.get(self.slot).cloned()?;
        let mut seen = rustc_hash::FxHashSet::default();
        seen.insert(Arc::as_ptr(&self.waiter).cast::<()>().addr());
        // Depth first, iteratively: a chain of waits is as deep as the graph.
        // Each level is a node, the wait of its that led on, and those still
        // to follow.
        let mut path = vec![(Arc::clone(&self.waiter), 0, vec![own])];
        while let Some((_, taken, todo)) = path.last_mut() {
            let Some(Wait { on: next, serial }) = todo.pop() else {
                path.pop();
                continue;
            };
            *taken = serial;
            if same(&next, &self.waiter) {
                return Some(path.into_iter().map(|(n, wait, _)| (n, wait)).collect());
            }
            if !seen.insert(Arc::as_ptr(&next).cast::<()>().addr()) || !passes(&next) {
                continue;
            }
            let list = next.waits().lock();
            let todo = list.waits.iter().map(|(_, w)| w.clone()).collect();
            drop(list);
            path.push((next, 0, todo));
        }
        None
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut list = self.waiter.waits().lock();
        // The slot is this guard's own until here, so it is always taken.
        drop(list.waits.try_remove(self.slot));
        if list.waits.is_empty() {
            // A finished cell stays in its map for the whole request.
            list.waits = Slab::new();
        }
    }
}

/// Which nodes a cycle may go through.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Through {
    Looks,
    CellsOnly,
}

/// Each node, and the [serial](Wait::serial) of its wait on the next one.
type Cycle = Vec<(Arc<dyn WaitNode>, u64)>;

/// Whether each wait of `cycle` is still the one it was.
fn holds(cycle: &Cycle) -> bool {
    cycle.iter().all(|(from, serial)| {
        let still = |(_, w): (usize, &Wait)| w.serial == *serial;
        !from.is_over()
            && !from.as_look().is_some_and(GiveUp::given_up)
            && from.waits().lock().waits.iter().any(still)
    })
}

/// How many looks and [`Speculating`]s are live in the process.
static LIVE: AtomicUsize = AtomicUsize::new(0);

/// One of [`LIVE`].
#[derive(Debug)]
struct Live;

impl Live {
    fn new() -> Self {
        LIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Held for as long as anything is computed whose waits may close a cycle that
/// nobody but this graph sees: while one lives, cycles are looked for.
///
/// Counting the live [`look`]s is not enough: one made outside a computation
/// is not recorded, what a look has started outlives it if somebody else waits
/// for it too, and a cell can hide a wait with no look anywhere
/// ([`WaitCtx::speculating_elsewhere`]).
#[derive(Debug)]
pub struct Speculating {
    _live: Live,
}

impl Speculating {
    #[expect(clippy::new_without_default, reason = "made for its effect")]
    pub fn new() -> Self {
        Self { _live: Live::new() }
    }
}

struct Look<R> {
    waits: Waits,
    rank: R,
    given_up: AtomicBool,
    notify: tokio::sync::Notify,
}

impl<R: Fn() -> String + Send + Sync> WaitNode for Look<R> {
    fn waits(&self) -> &Waits {
        &self.waits
    }
    fn as_look(&self) -> Option<&dyn GiveUp> {
        Some(self)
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
    fn given_up(&self) -> bool {
        self.given_up.load(Ordering::Acquire)
    }
}

/// A [`look`] given up, or a wait refused: what was to be waited for waits on
/// the computation that would wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitCycle;

impl std::fmt::Display for WaitCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("what is waited for waits on the computation waiting for it")
    }
}

impl std::error::Error for WaitCycle {}

/// Await `fut`, whose value the current computation can do without: if a cell
/// it waits on waits, through any number of cells, on the current computation,
/// `fut` is dropped and this returns [`WaitCycle`].
///
/// When a cycle goes through several looks, the one with the smallest `rank`
/// is given up. `rank` is only called then.
pub fn look<F: Future, R: Fn() -> String + Send + Sync + 'static>(
    rank: R,
    fut: F,
) -> impl Future<Output = Result<F::Output, WaitCycle>> + use<F, R> {
    // Boxed before it is wrapped. A resolution's future is large, each wrapper
    // would hold a copy of it, and these nest on one stack: a cold cell's
    // first poll runs on its caller's.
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
    let look = Arc::new(Look {
        waits: Waits::default(),
        rank,
        given_up: AtomicBool::new(false),
        notify: tokio::sync::Notify::new(),
    });
    let _wait = WaitGuard::enter(|| Arc::clone(&look) as _);
    let _live = Live::new();
    tokio::select! {
        biased;
        out = scope_waiter(Arc::clone(&look) as _, fut) => Ok(out),
        () = look.notify.notified() => Err(WaitCycle),
    }
}

/// The computation the current task works for, to carry to code that runs for
/// it on another task: a wait there is a wait of that computation.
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

    /// To be held by what is done for the captured computation, but in a cell
    /// that one made for itself, where [`scope_if_none`](Self::scope_if_none)
    /// runs it. Others wait for that cell without telling anybody, so their
    /// waits can close a cycle that only this graph sees.
    pub fn speculating_elsewhere(&self) -> Option<Speculating> {
        let here = match (&self.0, current_waiter()) {
            (Some(captured), Some(current)) => same(captured, &current),
            (_, None) => true,
            (None, Some(_)) => false,
        };
        (!here).then(Speculating::new)
    }

    /// Run `fut` for the computation the polling task already works for, and
    /// for the captured one on a task that works for none. For a callback
    /// that may come from anywhere: made from inside a cell of the caller's
    /// own, its wait is that cell's, which more than the captured computation
    /// may be waiting on.
    pub fn scope_if_none<F: Future>(self, fut: F) -> impl Future<Output = F::Output> + use<F> {
        // Boxed first, as in `look`.
        let fut = Box::pin(fut);
        async move {
            // Read on the first poll, by the task that waits.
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

    /// A computation that is no cell, to read the waits of.
    #[derive(Default)]
    struct Node(Waits);

    impl WaitNode for Node {
        fn waits(&self) -> &Waits {
            &self.0
        }
    }

    /// A cell that waits on a whole selection takes each wait back by its
    /// slot. The last one first is the worst order for a scan.
    #[tokio::test]
    async fn many_waits_of_one_cell_are_removed_in_linear_time() {
        const WAITS: usize = 100_000;
        let node = Arc::new(Node::default());
        let started = std::time::Instant::now();
        let mut guards = scope_waiter(Arc::clone(&node) as _, async {
            (0..WAITS)
                .filter_map(|_| WaitGuard::enter(|| Arc::new(Node::default()) as _))
                .collect::<Vec<_>>()
        })
        .await;
        assert_eq!(node.waits().lock().waits.len(), WAITS);
        while guards.pop().is_some() {}
        let left = node.waits().lock().waits.capacity();
        assert_eq!(left, 0, "the memory is freed");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    /// A slot taken back is reused, and the waits around it stay.
    #[tokio::test]
    async fn a_removed_wait_leaves_the_others() {
        let node = Arc::new(Node::default());
        let on: Vec<Arc<dyn WaitNode>> = (0..4).map(|_| Arc::new(Node::default()) as _).collect();
        let waits_on = || -> Vec<bool> {
            let list = node.waits().lock();
            on.iter()
                .map(|n| list.waits.iter().any(|(_, w)| same(&w.on, n)))
                .collect()
        };
        scope_waiter(Arc::clone(&node) as _, async {
            let enter = |i: usize| WaitGuard::enter(|| Arc::clone(on.get(i).expect("a node")));
            let (_first, second, _third) = (enter(0), enter(1), enter(2));
            drop(second);
            assert_eq!(waits_on(), [true, false, true, false]);
            let _fourth = enter(3);
            assert_eq!(waits_on(), [true, false, true, true]);
        })
        .await;
        assert_eq!(waits_on(), [false; 4]);
    }

    /// A caller that stops waiting, by itself or in a look, waits no more, and
    /// a dropped look is no longer live.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_dropped_wait_leaves_no_edge() {
        let m = memo();
        let (never, open) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(1)));
        let x = needer(&m, "x", "leaf", &never);
        in_flight(&m, &["x"]).await;
        let join = || m.once("x", || async { anyhow::Ok("fresh".to_owned()) });

        let node = Arc::new(Node::default());
        let mut joiner = Box::pin(scope_waiter(Arc::clone(&node) as _, join()));
        assert!(futures::poll!(joiner.as_mut()).is_pending());
        assert_eq!(node.waits().lock().waits.len(), 1);
        drop(joiner);
        assert_eq!(node.waits().lock().waits.len(), 0);

        let looking = look(|| "x".to_owned(), join());
        let mut looking = Box::pin(scope_waiter(Arc::clone(&node) as _, looking));
        assert!(futures::poll!(looking.as_mut()).is_pending());
        let the_look = {
            let list = node.waits().lock();
            let (_, wait) = list.waits.iter().next().expect("waits on the look");
            Arc::clone(&wait.on)
        };
        let of_look = || the_look.waits().lock().waits.len();
        assert_eq!(of_look(), 1, "the look waits on x");
        assert!(LIVE.load(Ordering::SeqCst) > 0);
        drop(looking);
        assert_eq!(node.waits().lock().waits.len(), 0);
        assert_eq!(of_look(), 0);
        // The count is the process's: other tests look too.
        bounded(async {
            while LIVE.load(Ordering::SeqCst) != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await;

        never.add_permits(1);
        assert_eq!(bounded(x).await.expect("x"), "x(fresh)");
        // The cell itself is unharmed: a need of it is met.
        let y = needer(&m, "y", "x", &open);
        assert_eq!(bounded(y).await.expect("y"), "y(x(fresh))");
    }

    /// Whichever wait comes last, the look is given up and the need is met.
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

    /// A caller that joins a cell waits for its value, and makes none.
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
        // Who started it is gone: the one who joined still has it computed.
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

    /// What is joined waits on who joins it, whichever wait is there first.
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

    /// Both waits added at once: the search of one of them finds the other.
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
        // Before `y` asks for it: else `y` may be the one that computes `q`.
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

    /// Cells that need each other, all started before any goes on. Each of
    /// `needs` is a cell and what it needs, all at once. They are let go in
    /// `order`, one after the other or together. Returns how many of their
    /// waits were refused.
    async fn refused(
        needs: &[(&'static str, &[&'static str])],
        order: &[usize],
        together: bool,
    ) -> usize {
        let _live = Speculating::new();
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

    /// With no look in it, one wait of the cycle is refused, and only one:
    /// its caller goes on, and so do the others.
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

    /// Two cycles that share the wait of `a` on `b`: it is refused alone if it
    /// comes last, and else one wait of each cycle.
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

    /// No wait is refused that is in no cycle, whatever is waiting around it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_wait_outside_a_cycle_is_never_refused() {
        let needs: &[(_, &[_])] = &[("a", &["b", "c", "d"]), ("b", &["d"]), ("c", &["b", "d"])];
        let needs = [needs, &[("d", &[])]].concat();
        for _ in 0..300 {
            assert_eq!(refused(&needs, &[0, 1, 2, 3], true).await, 0);
        }
    }

    /// A wait taken back and made again while a cycle is read is not the wait
    /// that was read: the nodes may never all have waited at once.
    #[tokio::test]
    async fn a_wait_made_again_is_another() {
        let nodes: [Arc<dyn WaitNode>; 2] = [
            Arc::new(Node::default()) as _,
            Arc::new(Node::default()) as _,
        ];
        let [a, b] = &nodes;
        let wait = async |from: &Arc<dyn WaitNode>, on: &Arc<dyn WaitNode>| {
            let enter = async { WaitGuard::enter(|| Arc::clone(on)) };
            scope_waiter(Arc::clone(from), enter).await.expect("a wait")
        };
        let (a_on_b, b_on_a) = (wait(a, b).await, wait(b, a).await);
        let cycle = a_on_b.search(Through::CellsOnly).expect("a cycle");
        assert!(holds(&cycle));
        drop(b_on_a);
        assert!(!holds(&cycle));
        let _again = wait(b, a).await;
        assert!(!holds(&cycle));
        assert!(holds(&a_on_b.search(Through::Looks).expect("a cycle")));
    }

    /// A cell settled from elsewhere holds nobody up, whatever its body still
    /// waits for until it is taken down: a wait on it is not refused for that.
    #[tokio::test]
    async fn a_cell_that_is_over_is_in_no_cycle() {
        #[derive(Default)]
        struct Over(Waits);
        impl WaitNode for Over {
            fn waits(&self) -> &Waits {
                &self.0
            }
            fn is_over(&self) -> bool {
                true
            }
        }
        let _live = Speculating::new();
        let cell: Arc<dyn WaitNode> = Arc::new(Node::default());
        let over: Arc<dyn WaitNode> = Arc::new(Over::default());
        let enter = async { WaitGuard::enter(|| Arc::clone(&cell)) };
        let _on_cell = scope_waiter(Arc::clone(&over), enter).await;
        let join = async { WaitGuard::join(|| Arc::clone(&over)) };
        assert!(scope_waiter(cell.clone(), join).await.is_ok());
    }

    /// What works for a computation, but in a cell of its own, has cycles
    /// searched for; what works for it where it can be seen has not.
    #[tokio::test]
    async fn only_a_cell_of_ones_own_makes_a_search() {
        let of: Arc<dyn WaitNode> = Arc::new(Node::default());
        let ctx = scope_waiter(Arc::clone(&of), async { WaitCtx::current() }).await;
        let asked = |on: Arc<dyn WaitNode>| {
            let ctx = ctx.clone();
            scope_waiter(on, async move { ctx.speculating_elsewhere().is_some() })
        };
        assert!(!asked(of).await);
        assert!(asked(Arc::new(Node::default()) as _).await);
        assert!(
            ctx.speculating_elsewhere().is_none(),
            "on a task of its own"
        );
    }

    /// Two looks at each other: the smaller rank gives up, whichever is last.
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

    /// The need runs on a task its cell spawned, and through a captured
    /// context on one that inherits nothing.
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
