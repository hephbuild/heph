//! Who waits on whom among in-flight cells, so a wait that can be given up is
//! given up when it is part of a deadlock.
//!
//! Every in-flight cell holds the list of cells its body is waiting on. Two
//! computations that each wait on the other never finish, and most of the time
//! that cannot happen: the engine refuses a dependency cycle before waiting on
//! it. The exception is a [`look`]: a caller that computes something only to
//! look at it, and records no dependency for it. Its wait can close a cycle
//! nothing else sees, and it is the one wait that can be dropped without
//! failing the computation that waits. A cycle made only of cells has no such
//! wait: it is left as it is, and hangs.
//!
//! What the looking computation makes of a look given up is its own affair,
//! and can depend on timing: with two looks in one cycle, or cycles that share
//! a look, which looks are given up depends on which waits were there when a
//! cycle was found.
//!
//! A cycle is looked for when a wait on a cell already in flight is added, and
//! only while a look is live: a new cell waits on nothing yet, so waiting on
//! one closes no cycle. No clock is involved: the wait that completes the
//! cycle finds it.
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
pub(crate) struct Waits(Mutex<Slab<Arc<dyn WaitNode>>>);

impl Waits {
    fn lock(&self) -> MutexGuard<'_, Slab<Arc<dyn WaitNode>>> {
        // The critical sections insert, remove or clone; poisoning means
        // nothing.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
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
        let slot = waiter.waits().lock().insert(Arc::clone(&on));
        Some(Self { waiter, on, slot })
    }

    /// Give up the looks this wait closes a cycle with.
    pub(crate) fn break_cycles(&self) {
        // Pairs with the increment in `look`: of the joined waits that make up
        // a cycle, the last to pass its fence sees all the others and the live
        // look, so no cycle is missed by every one of them.
        std::sync::atomic::fence(Ordering::SeqCst);
        if LOOKS.load(Ordering::SeqCst) == 0 {
            return;
        }
        // A node that waits on nothing needs no search, nor the process-wide
        // lock below. No cycle is missed by it: a wait on a new cell or look
        // is recorded before that node can wait on anything, so the edge that
        // completes a cycle is always a joined wait. The last joined wait of
        // the cycle to pass its fence sees every other edge, `on`'s own
        // outgoing one included, and does not return here.
        if self.on.waits().lock().is_empty() {
            return;
        }
        // One search at a time, so none decides on a look another is giving up.
        static SEARCH: Mutex<()> = Mutex::new(());
        let _one = SEARCH.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(cycle) = find_cycle(&self.waiter, &self.on) {
            let Some(look) = cycle
                .iter()
                .filter_map(|n| n.as_look())
                .min_by_key(|l| l.rank())
            else {
                return;
            };
            look.give_up();
        }
    }
}

impl Drop for WaitGuard {
    fn drop(&mut self) {
        let mut waits = self.waiter.waits().lock();
        // The slot is this guard's own until here, so it is always taken.
        drop(waits.try_remove(self.slot));
        if waits.is_empty() {
            // A finished cell stays in its map for the whole request.
            *waits = Slab::new();
        }
    }
}

/// The nodes of a cycle `waiter → on → … → waiter`, if there is one.
///
/// The nodes are read one after the other, so what was found may never have
/// held at once. A wait still there on a second read was there when the first
/// read ended, so all of them were at once: a deadlock, which nothing else
/// undoes. Otherwise a wait ended meanwhile, and the search starts over.
fn find_cycle(
    waiter: &Arc<dyn WaitNode>,
    on: &Arc<dyn WaitNode>,
) -> Option<Vec<Arc<dyn WaitNode>>> {
    loop {
        let cycle = search(waiter, on)?;
        if holds(&cycle) {
            return Some(cycle);
        }
    }
}

fn search(waiter: &Arc<dyn WaitNode>, on: &Arc<dyn WaitNode>) -> Option<Vec<Arc<dyn WaitNode>>> {
    // `waiter` itself given up: its wait is on its way out.
    if waiter.as_look().is_some_and(GiveUp::given_up) {
        return None;
    }
    let mut seen = rustc_hash::FxHashSet::default();
    // Depth first, iteratively: a chain of waits is as deep as the graph.
    // Each level is a node and the nodes it waits on still to visit.
    let mut path = vec![(Arc::clone(waiter), vec![Arc::clone(on)])];
    seen.insert(Arc::as_ptr(waiter).cast::<()>().addr());
    while let Some((_, todo)) = path.last_mut() {
        let Some(next) = todo.pop() else {
            path.pop();
            continue;
        };
        if same(&next, waiter) {
            return Some(path.into_iter().map(|(n, _)| n).collect());
        }
        if !seen.insert(Arc::as_ptr(&next).cast::<()>().addr())
            || next.as_look().is_some_and(GiveUp::given_up)
        {
            continue;
        }
        let waits = next
            .waits()
            .lock()
            .iter()
            .map(|(_, n)| Arc::clone(n))
            .collect();
        path.push((next, waits));
    }
    None
}

/// Whether each node of `cycle` waits on the next one.
fn holds(cycle: &[Arc<dyn WaitNode>]) -> bool {
    cycle
        .iter()
        .zip(cycle.iter().cycle().skip(1))
        .all(|(from, to)| {
            !from.as_look().is_some_and(GiveUp::given_up)
                && from.waits().lock().iter().any(|(_, n)| same(n, to))
        })
}

/// How many looks are live in the process.
static LOOKS: AtomicUsize = AtomicUsize::new(0);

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

/// A [`look`] given up: what it looked at waits on the computation looking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WaitCycle;

impl std::fmt::Display for WaitCycle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("what is being looked at waits on the computation looking at it")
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
    struct Live;
    impl Drop for Live {
        fn drop(&mut self) {
            LOOKS.fetch_sub(1, Ordering::SeqCst);
        }
    }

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
    LOOKS.fetch_add(1, Ordering::SeqCst);
    let _live = Live;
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
        assert_eq!(node.waits().lock().len(), WAITS);
        while guards.pop().is_some() {}
        assert!(node.waits().lock().is_empty());
        assert_eq!(node.waits().lock().capacity(), 0, "the memory is freed");
        let took = started.elapsed();
        assert!(took < Duration::from_secs(5), "took {took:?}");
    }

    /// A slot taken back is reused, and the waits around it stay.
    #[tokio::test]
    async fn a_removed_wait_leaves_the_others() {
        let node = Arc::new(Node::default());
        let on: Vec<Arc<dyn WaitNode>> = (0..4).map(|_| Arc::new(Node::default()) as _).collect();
        let waits_on = || -> Vec<bool> {
            let waits = node.waits().lock();
            on.iter()
                .map(|n| waits.iter().any(|(_, w)| same(w, n)))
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
        assert_eq!(node.waits().lock().len(), 1);
        drop(joiner);
        assert_eq!(node.waits().lock().len(), 0);

        let looking = look(|| "x".to_owned(), join());
        let mut looking = Box::pin(scope_waiter(Arc::clone(&node) as _, looking));
        assert!(futures::poll!(looking.as_mut()).is_pending());
        let the_look = {
            let waits = node.waits().lock();
            let (_, on) = waits.iter().next().expect("waits on the look");
            Arc::clone(on)
        };
        assert_eq!(the_look.waits().lock().len(), 1, "the look waits on x");
        assert!(LOOKS.load(Ordering::SeqCst) > 0);
        drop(looking);
        assert_eq!(node.waits().lock().len(), 0);
        assert_eq!(the_look.waits().lock().len(), 0);
        // The count is the process's: other tests look too.
        bounded(async {
            while LOOKS.load(Ordering::SeqCst) != 0 {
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
            let (first, last) = if look_first {
                (&look_gate, &need_gate)
            } else {
                (&need_gate, &look_gate)
            };
            first.add_permits(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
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
            let (first, last) = if look_first {
                (&look_gate, &need_gate)
            } else {
                (&need_gate, &look_gate)
            };
            first.add_permits(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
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
        tokio::time::sleep(Duration::from_millis(20)).await;
        slow.add_permits(1);
        assert_eq!(bounded(q).await.expect("q"), "saw x(fresh)");
        assert_eq!(bounded(x).await.expect("x"), "x(fresh)");
        assert_eq!(bounded(y).await.expect("y"), "y(saw x(fresh))");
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
            let (first, last) = if a_first { (&ga, &gb) } else { (&gb, &ga) };
            first.add_permits(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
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
