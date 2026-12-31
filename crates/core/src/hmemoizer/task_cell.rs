//! A memoizer cell backed by a task: the computation is a spawned tokio task,
//! not a future that its awaiters poll.
//!
//! The runtime always polls the computation, and cancellation is an explicit
//! `JoinHandle::abort`. If the awaiters polled it, abandoning it would leave a
//! future that nobody polls. Such a future breaks `futures::Shared` and fair
//! semaphores.
//!
//! State machine: a cell starts as `Running` and only ever moves to `Done`.
//! There is no `Idle` state, and a cell is not reused. Cancellation *evicts* the
//! cell from the map, and a later caller builds a fresh one. A task publishes
//! only into its own cell. So a publish that races an eviction writes to a cell
//! that nobody can reach, which is harmless. A value from elsewhere can also end
//! a cell ([`TaskInner::settle`]). Its task then has nothing left to publish,
//! and is aborted.
//!
//! ## The arbiter lock
//!
//! "interest == 0 ∧ !done ⇒ abandoned" does not follow from the `interest`
//! atomic alone, because the task that completes the cell holds no interest.
//! So publish and the cancel decision serialize on the *cache* lock. Publish
//! sets `done` and drops the task handle while it holds the cache lock.
//! Cancellation reads `interest` and `is_done` again under that same lock before
//! it evicts. The argument needs no fence.
//!
//! The arbiter is **sharded by key hash** (see [`Maps::cells`]). This is enough,
//! because every operation on the map is confined to one key. In this module,
//! "the cache lock" means "the lock of the shard that owns this key". Publish
//! and the cancel decision for one key take the same lock, which is all that the
//! argument above needs.
//!
//! ## No two bodies for one key, ever
//!
//! `abort()` is only a request. The task dies when the runtime next processes
//! it, and its destructors run on a runtime worker, not on the canceller's
//! stack. A successor spawned before that must not overlap the predecessor. So
//! the canceller puts the aborted `JoinHandle` in a per-key grave, and the
//! successor's task awaits it before it runs its own body. Three orderings
//! guarantee this:
//!
//! * The eviction, taking the handle, and the insert into the grave are **one
//!   critical section of the cache lock**. So a caller that finds the map vacant
//!   also finds the grave. If the insert came after the unlock, that caller
//!   could spawn without seeing a grave.
//! * A successor aborted *while it still awaits the grave* never started its
//!   body, so generation N+2 must not wait on that successor's handle. Its drop
//!   **puts back** the handle of the predecessor, which may still be alive. The
//!   canceller does its own insert before the abort, so the two inserts cannot
//!   race.
//! * The successor **drains the grave in a loop**. A handle that it awaits
//!   resolves only after the drop of that task ran. So the next check sees any
//!   handle that this drop put back. Without the loop, generation N+2 could take
//!   the dead N+1 handle before the drop of N+1 puts back N, which is still
//!   alive, and then overlap N.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

use futures::FutureExt as _;
use rustc_hash::FxHashMap;

use super::wait_graph::{WaitCycle, WaitGuard, WaitNode, Waits};
use crate::hasync::StdCancellationToken;

/// One memoized computation. It is `Running` while the spawned task lives, and
/// `Done` once it has a value. `task` is then empty, so a completed cell does
/// not keep the memory of a dead task.
pub(crate) struct TaskCell<V> {
    /// The terminal state. `Ok` is the published value. `Err` is poison: the
    /// task was dropped without publishing, because a body panicked outside the
    /// guard of `once()` or its runtime shut down. Waiters then panic instead of
    /// parking forever. It is one `OnceLock` and not two, because a cell has
    /// exactly one terminal state, and one slot saves memory when there are
    /// hundreds of thousands of cells.
    outcome: OnceLock<Result<V, &'static str>>,
    /// Wakes the waiters on publish or poison. `notify_waiters` stores nothing
    /// for a waiter that registers later, so a waiter must register first and
    /// then check `outcome` again (see `wait_done`).
    notify: tokio::sync::Notify,
    /// How many callers want the value. It is only a hint outside the cache
    /// lock: the abandonment *decision* reads it again under that lock (module
    /// docs).
    interest: AtomicUsize,
    /// The running task. Taken on publish (`Done` holds no handle) and on
    /// cancellation (moved to the grave).
    task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// When the computation was spawned. The SIGQUIT dump shows its age.
    created: Instant,
    /// How many aborted predecessors this key has had. The dump shows it, so
    /// that a key which is aborted and started again repeatedly is visible.
    restarts: u32,
    /// Set while [`TaskInner::process`] polls this cell's body *inline*, before
    /// any task exists for it (see the inline-first path there).
    ///
    /// During that poll the caller's own stack drives the cell, and not a
    /// spawned task. [`Self::task_live`] reads this flag so that it does not
    /// report the cell as stranded. The body reads it through
    /// [`super::abandoned_token`], which leaves that stack before it returns a
    /// token that a thread-holding wait would wait on.
    inline: AtomicBool,
    /// Cancelled when the cell is abandoned, just before its task is aborted
    /// ([`super::abandoned_token`]). It is created on first use, either when the
    /// body asks for it or by the abandonment. So a cell that uses neither
    /// allocates nothing.
    ///
    /// `abort()` alone does not stop a body that never yields. A body parked in
    /// `block_in_place` (the output of exec on macOS) is never `Pending`. The
    /// abort then takes effect only after it returns, and nothing tells the work
    /// it waits on to stop. Another task can listen to the token.
    abandoned: OnceLock<StdCancellationToken>,
    /// The cells this one's body is waiting on (see [`super::wait_graph`]).
    waits: Waits,
}

/// The parts of its own cell that a running body can reach, without the type of
/// the value.
trait AbandonSignal: Send + Sync {
    fn abandoned_token(&self) -> StdCancellationToken;
    /// This does not create the token. An abandonment always creates it, so a
    /// cell with no token was not abandoned.
    fn is_abandoned(&self) -> bool;
    /// Whether the body may still be in its inline first poll, on its
    /// caller's stack. During that poll it is exact on the body's own thread.
    /// On the spawned task it can still return `true` for a moment, because the
    /// flag is cleared just after the spawn. It never returns `false` too early.
    fn polled_inline(&self) -> bool;
}

impl<V: Send + Sync> AbandonSignal for TaskCell<V> {
    fn abandoned_token(&self) -> StdCancellationToken {
        self.abandoned
            .get_or_init(StdCancellationToken::new)
            .clone()
    }

    fn is_abandoned(&self) -> bool {
        self.abandoned
            .get()
            .is_some_and(StdCancellationToken::is_cancelled)
    }

    fn polled_inline(&self) -> bool {
        self.inline.load(Ordering::Acquire)
    }
}

impl<V: Send + Sync> WaitNode for TaskCell<V> {
    fn waits(&self) -> &Waits {
        &self.waits
    }
    fn is_out(&self) -> bool {
        self.outcome.get().is_some()
    }
}

/// What the current task computes.
struct Current {
    /// The cell whose body the task is running. `None` on a task to which the
    /// body only gave work, because an abandonment does not abort that task.
    cell: Option<Arc<dyn AbandonSignal>>,
    /// The node that a wait on this task is recorded for: that cell, or a look
    /// in it.
    waiter: Arc<dyn WaitNode>,
}

tokio::task_local! {
    /// Set around the body in [`BodyTask::run`]. So it is there in the inline
    /// poll and on the spawned task, and the body of a nested cell sees its own.
    static CURRENT: Current;
}

fn current_cell<T>(f: impl FnOnce(&dyn AbandonSignal) -> T) -> Option<T> {
    CURRENT
        .try_with(|c| c.cell.as_deref().map(f))
        .ok()
        .flatten()
}

/// The abandonment token of the cell whose body is running on this task.
pub(crate) fn current_abandoned_token() -> Option<StdCancellationToken> {
    current_cell(|c| c.abandoned_token())
}

/// Whether the cell whose body is running on this task was abandoned.
pub(crate) fn current_is_abandoned() -> bool {
    current_cell(|c| c.is_abandoned()).unwrap_or(false)
}

/// Whether the cell whose body is running on this task may still be in its
/// inline first poll (see [`AbandonSignal::polled_inline`]).
pub(crate) fn current_polled_inline() -> bool {
    current_cell(|c| c.polled_inline()).unwrap_or(false)
}

/// The node that a wait on this task is recorded for.
pub(crate) fn current_waiter() -> Option<Arc<dyn WaitNode>> {
    CURRENT.try_with(|c| Arc::clone(&c.waiter)).ok()
}

/// Run `fut` with its waits recorded as `waiter`'s. The cell whose body runs
/// on this task, if any, stays the same.
pub(crate) async fn scope_waiter<F: Future>(waiter: Arc<dyn WaitNode>, fut: F) -> F::Output {
    let cell = CURRENT.try_with(|c| c.cell.clone()).ok().flatten();
    CURRENT.scope(Current { cell, waiter }, fut).await
}

impl<V> TaskCell<V> {
    fn new(restarts: u32, inline: bool) -> Self {
        Self {
            outcome: OnceLock::new(),
            notify: tokio::sync::Notify::new(),
            interest: AtomicUsize::new(0),
            task: Mutex::new(None),
            created: Instant::now(),
            restarts,
            inline: AtomicBool::new(inline),
            abandoned: OnceLock::new(),
            waits: Waits::default(),
        }
    }

    pub(crate) fn peek(&self) -> Option<&V> {
        self.outcome.get().and_then(|o| o.as_ref().ok())
    }

    /// Whether the cell has a published *value*. A poisoned cell is not "done",
    /// so that its unwinding joiner can evict it and the next caller computes
    /// the value again.
    pub(crate) fn is_done(&self) -> bool {
        matches!(self.outcome.get(), Some(Ok(_)))
    }

    fn poison_msg(&self) -> Option<&'static str> {
        match self.outcome.get() {
            Some(Err(msg)) => Some(msg),
            _ => None,
        }
    }

    pub(crate) fn acquire_interest(&self) {
        // The caller holds the cache lock, so Relaxed is enough. The lock orders
        // this against every decision that reads it.
        self.interest.fetch_add(1, Ordering::Relaxed);
    }

    /// Returns the remaining count. Exactly one guard sees each drop to zero,
    /// because the read-modify-write is atomic. Any ordering would give that.
    /// AcqRel only makes the guard's check without the lock a good hint. The
    /// *decision* is always made under the cache lock, so correctness does not
    /// depend on the ordering of this atomic.
    pub(crate) fn release_interest(&self) -> usize {
        let prev = self.interest.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "interest release without a matching acquire");
        prev - 1
    }

    pub(crate) fn interest(&self) -> usize {
        self.interest.load(Ordering::Acquire)
    }

    fn task_slot(&self) -> MutexGuard<'_, Option<tokio::task::JoinHandle<()>>> {
        // Ignore poisoning. The critical sections only move a handle, so the
        // slot is intact, and refusing it would leave the cell stuck.
        self.task.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the spawned task is still live: spawned, not finished and not
    /// cancelled. `false` on an incomplete cell means that it is stranded: the
    /// task died without publishing.
    pub(crate) fn task_live(&self) -> bool {
        // During the inline poll there is no task, but the caller's stack polls
        // the body. Reporting the cell as stranded would put a false "no driver"
        // line in every SIGQUIT dump taken during such a poll.
        if self.inline.load(Ordering::Acquire) {
            return true;
        }
        match self.task.try_lock() {
            Ok(slot) => slot.as_ref().is_some_and(|h| !h.is_finished()),
            // As in `task_slot` and `TaskSource::collect`: a poisoned slot is
            // intact, so read it.
            Err(std::sync::TryLockError::Poisoned(e)) => {
                e.into_inner().as_ref().is_some_and(|h| !h.is_finished())
            }
            // A spawn, publish or cancel holds the slot for a moment, so the
            // cell is not stranded.
            Err(std::sync::TryLockError::WouldBlock) => true,
        }
    }

    pub(crate) fn age(&self) -> std::time::Duration {
        self.created.elapsed()
    }

    pub(crate) fn restarts(&self) -> u32 {
        self.restarts
    }
}

/// If less than this much stack remains when a body is polled inline, grow the
/// stack. It has the value of the red zone of `engine::grow_stack`, which is
/// sized for the ~100 KiB frames that a memoized descent puts on the stack.
const INLINE_RED_ZONE: usize = 512 * 1024;

/// Size of each freshly allocated stack segment for the inline poll.
const INLINE_STACK_PER_GROW: usize = 8 * 1024 * 1024;

/// Whether `process` polls a cold body inline before spawning a task for it.
///
/// On by default. `HEPH_MEMOIZER_INLINE=0` always spawns, so that one binary can
/// compare the two on one corpus. The numbers in the inline-first comment of
/// `try_process` were measured that way.
fn inline_first() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var("HEPH_MEMOIZER_INLINE").as_deref() != Ok("0"))
}

/// Spawn `fut` as this cell's driving task and store the handle.
///
/// The caller must hold the cache lock, which `publish` takes too. Without it, a
/// fast body could publish between the spawn and the store, and leave a `Done`
/// cell that holds a handle. If the spawn panics because the runtime is shut
/// down, the cell is poisoned. The panic does not unwind out of this frame into
/// a cdylib seam.
fn spawn_body<V, F>(handle: &tokio::runtime::Handle, cell: &Arc<TaskCell<V>>, fut: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    let spawned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::spawn_on_with_cycle_ctx(handle, fut)
    }));
    match spawned {
        Ok(task) => {
            *cell.task_slot() = Some(task);
        }
        Err(_) => {
            let _already_poisoned = cell
                .outcome
                .set(Err("memoized task could not spawn (runtime shut down)"));
        }
    }
}

/// An aborted predecessor for a key: its handle and its total restart count.
/// The successor awaits the handle before it runs its own body.
struct Grave {
    handle: tokio::task::JoinHandle<()>,
    restarts: u32,
}

/// How many independent shards the key space is split across. See
/// [`Shard::cells`].
///
/// It must exceed the runtime's worker count by enough that two workers rarely
/// collide. It is sized for a machine larger than any that heph runs on, and not
/// tuned. On a 12-core host, 16 and 64 measured the same (3.44s/3.02 GB against
/// 3.39s/3.04 GB). So the larger value costs nothing there and leaves room for a
/// host with more cores.
const SHARDS: usize = 64;
/// `SHARDS.trailing_zeros()`: how many top bits of the hash pick a shard.
const SHARD_BITS: u32 = 6;

/// The memoizer's shared state, behind ONE `Arc`. So every spawned body clones
/// one pointer, and the inventory holds one `Weak`.
pub(crate) struct Maps<K, V> {
    /// Sharded by key hash. The cell and the grave of a key live in the one shard
    /// that [`Maps::shard`] picks for it.
    shards: [Shard<K, V>; SHARDS],
}

/// One shard of [`Maps`]: the cells and graves of the keys hashing to it.
struct Shard<K, V> {
    /// Live cells. Its lock is also the arbiter between publish and the cancel
    /// decision (module docs).
    ///
    /// It is sharded because *every* memoized call takes this lock, hits
    /// included. One map would serialize the whole process on one lock. Measured
    /// on a warm 85k-target `validate` with one map: the runtime's workers spent
    /// 19% of their non-idle time parked in `__psynch_mutexwait` on this lock.
    /// The four largest waiters were `publish`, `collect_transitive_deps`,
    /// `get_spec_no_track` and `get_def_no_track`. Only ~5.8 of 12 cores were
    /// ever busy.
    ///
    /// Sharding does not weaken the arbiter. Every operation on this map
    /// (lookup, insert, publish, evict) is confined to one key, and publish and
    /// the cancel decision for a key use the same shard. Nothing locks two
    /// shards at once. Locks nest only as cells → task slot and cells → graves,
    /// both within one shard. So no order between shards can deadlock.
    cells: Mutex<FxHashMap<K, Arc<TaskCell<V>>>>,
    /// Aborted predecessors per key, which may still be dying. The next caller
    /// for the key takes the entry. Entries that nobody takes live as long as
    /// the memoizer, and there is at most one per key cancelled in the request.
    ///
    /// Every cold call takes this lock, not only a cancellation: the vacant arm
    /// of `process` looks for a grave while it holds `cells`, and every spawned
    /// body checks again before it runs. So it is sharded with the cells, or
    /// every miss in the process would serialize on one lock. The grave of a key
    /// lives in the same shard as its cell. So the argument "vacant map ⇒ grave
    /// visible" (module docs) holds under the `cells` lock of one shard.
    graves: Mutex<FxHashMap<K, Grave>>,
}

impl<K, V> Maps<K, V> {
    fn new() -> Self {
        Self {
            shards: std::array::from_fn(|_| Shard {
                cells: Mutex::new(FxHashMap::default()),
                graves: Mutex::new(FxHashMap::default()),
            }),
        }
    }

    /// The shard that owns `key`: its cell and its grave.
    ///
    /// It is generic over a borrowed form of `K`, as `HashMap::get` is, so that
    /// the hit path needs no owned key. The contract of `Borrow` (equal values
    /// hash equally) makes this sound. A `&str` and the `String` it borrows from
    /// must reach the same shard, or a lookup would lock one shard and miss a
    /// cell in another.
    ///
    /// It uses the **top** `SHARD_BITS` of the hash, not the low bits. The inner
    /// `FxHashMap` picks its buckets by the low bits. A split on those would
    /// confine the keys of a shard to a small part of its bucket array.
    #[expect(
        clippy::indexing_slicing,
        reason = "a u64 shifted right by 64 - SHARD_BITS cannot exceed \
                  2^SHARD_BITS - 1 = SHARDS - 1, so the index is in range by \
                  construction"
    )]
    fn shard<Q>(&self, key: &Q) -> &Shard<K, V>
    where
        Q: std::hash::Hash + ?Sized,
    {
        use std::hash::BuildHasher as _;
        let h = rustc_hash::FxBuildHasher.hash_one(key);
        &self.shards[(h >> (u64::BITS - SHARD_BITS)) as usize]
    }
}

impl<K, V> Shard<K, V> {
    fn cells(&self) -> MutexGuard<'_, FxHashMap<K, Arc<TaskCell<V>>>> {
        self.cells.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn graves(&self) -> MutexGuard<'_, FxHashMap<K, Grave>> {
        self.graves.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// The implementation behind `Memoizer`. The module docs describe the life of a
/// computation.
pub(crate) struct TaskInner<K, V> {
    maps: Arc<Maps<K, V>>,
    tag: &'static str,
    /// The runtime that every cold cell spawns on, captured at construction.
    /// `Handle::current()` at spawn time would silently use the runtime of
    /// whichever caller came first. Plugin code must not assume anything about
    /// its environment like that.
    handle: tokio::runtime::Handle,
}

impl<K, V> TaskInner<K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
    V: Clone + Send + Sync + 'static,
{
    pub(crate) fn new(tag: &'static str, handle: tokio::runtime::Handle) -> Self {
        let maps = Arc::new(Maps::new());
        super::register_source(Box::new(TaskSource {
            tag,
            maps: Arc::downgrade(&maps),
        }));
        Self { maps, tag, handle }
    }

    pub(crate) fn tag(&self) -> &'static str {
        self.tag
    }

    /// Remove `key` if and only if its cell is completed and its value satisfies
    /// `pred`. An in-flight cell is never touched.
    pub(crate) fn evict_if<Q>(&self, key: &Q, pred: impl FnOnce(&V) -> bool)
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        let mut cache = self.cache_lock(key);
        if cache
            .get(key)
            .is_some_and(|cell| cell.peek().is_some_and(pred))
        {
            cache.remove(key);
        }
    }

    /// Make `v` the value of `key`, if `key` has no value yet or if `over` allows
    /// its value to be replaced. Returns the value that `key` then has. This does
    /// not wait for a computation that is still running. Its waiters get this
    /// value, and it is aborted as if nobody wanted it.
    ///
    /// Why that is safe:
    ///
    /// - There is one value. It is decided under the arbiter lock, as in
    ///   `publish`. The first value stays, and everyone who comes later gets it,
    ///   including a second caller of this function and the computation itself.
    ///   So a value that was handed out is replaced only if `over` allows it.
    /// - Nothing that is needed is lost. The body works only for its value, which
    ///   exists already. The body is dropped like an abandoned one, which can
    ///   happen to a body at any time. Its waits, permits and scopes end with its
    ///   future. A cell that the body waits on is abandoned in turn only if
    ///   nobody else waits for it. The caller of this function can itself be
    ///   abandoned that way, if everyone who wanted it did so for `key`.
    /// - Every waiter wakes. The notification wakes those that waited before, and
    ///   those that come later find the value.
    /// - No second body runs beside it. If the value is evicted while the body is
    ///   still being dropped, the next body waits for that at its grave. There is
    ///   one exception: a body in its first poll, on its caller's stack, is
    ///   dropped only when that poll ends. So use this only for a `key` whose
    ///   computation does no harm beside another.
    pub(crate) fn settle(&self, key: &K, v: V, over: impl FnOnce(&V) -> bool) -> V {
        let shard = self.maps.shard(key);
        let mut cache = shard.cells();
        let running = match cache.get(key) {
            Some(cell) => match cell.outcome.get() {
                Some(Ok(there)) if !over(there) => return there.clone(),
                Some(_) => None,
                None => Some(Arc::clone(cell)),
            },
            None => None,
        };
        let Some(cell) = running else {
            let cell = TaskCell::new(0, false);
            let _new = cell.outcome.set(Ok(v.clone()));
            cache.insert(key.clone(), Arc::new(cell));
            return v;
        };
        let _first_publish = cell.outcome.set(Ok(v.clone()));
        // From here on, this does the same as `cancel_abandoned`. The slot is
        // `None` while the body is still polled inline. `process` drops that
        // body after the poll.
        let task = cell.task_slot().take();
        let abort = task.map(|handle| {
            let abort = handle.abort_handle();
            let restarts = cell.restarts;
            let grave = Grave { handle, restarts };
            shard.graves().insert(key.clone(), grave);
            abort
        });
        drop(cache);
        cell.notify.notify_waiters();
        cell.abandoned
            .get_or_init(StdCancellationToken::new)
            .cancel();
        if let Some(abort) = abort {
            abort.abort();
        }
        v
    }

    /// Lock the arbiter shard owning `key` (see [`Shard::cells`]).
    ///
    /// Takes a borrowed key, as `HashMap::get` does, so that the hit path needs
    /// no owned key to find its shard.
    fn cache_lock<Q>(&self, key: &Q) -> MutexGuard<'_, FxHashMap<K, Arc<TaskCell<V>>>>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.maps.shard(key).cells()
    }

    /// Takes a borrowed key, as `HashMap::get` does, so that a hit needs no owned
    /// key.
    pub(crate) fn peek<Q>(&self, key: &Q) -> Option<V>
    where
        K: std::borrow::Borrow<Q>,
        Q: std::hash::Hash + Eq + ?Sized,
    {
        self.cache_lock(key)
            .get(key)
            .and_then(|c| c.peek().cloned())
    }

    /// Whether `key` has a cell still being computed.
    #[cfg(test)]
    pub(crate) fn in_flight(&self, key: &K) -> bool {
        self.cache_lock(key)
            .get(key)
            .is_some_and(|c| c.outcome.get().is_none())
    }

    /// Whether `key` has a cell that waits, itself or in a look.
    #[cfg(test)]
    pub(crate) fn waits(&self, key: &K) -> bool {
        self.cache_lock(key)
            .get(key)
            .is_some_and(|c| !c.waits.is_empty())
    }

    /// The keys still being computed that satisfy `pred`. This walks every cell,
    /// and locks one shard at a time.
    pub(crate) fn in_flight_keys(&self, pred: impl Fn(&K) -> bool) -> Vec<K> {
        let mut keys = Vec::new();
        for shard in &self.maps.shards {
            let cells = shard.cells();
            let wanted = cells
                .iter()
                .filter(|(k, c)| c.outcome.get().is_none() && pred(k));
            keys.extend(wanted.map(|(k, _)| k.clone()));
        }
        keys
    }

    /// [`process`](Self::process) for a caller that never computes. Returns
    /// `None` if there is no cell to wait for, and makes no cell. It also returns
    /// `None` if the wait is refused.
    pub(crate) async fn join(&self, key: &K) -> Option<V> {
        let cell = {
            let cache = self.cache_lock(key);
            let cell = cache.get(key)?;
            if let Some(v) = cell.peek() {
                return Some(v.clone());
            }
            // Under the lock, as in `process`.
            cell.acquire_interest();
            Arc::clone(cell)
        };
        // Declared before the wait, so that it drops after it, as in `process`.
        let mut abandon = TaskAbandonGuard {
            inner: self,
            key,
            cell: Arc::clone(&cell),
            armed: true,
        };
        let _wait = WaitGuard::join(&cell).ok()?;
        let out =
            super::await_with_stall_check(wait_done(&cell, self.tag, key), key, self.tag).await;
        abandon.armed = false;
        Some(out)
    }

    /// [`try_process`](Self::try_process) for a caller that cannot handle a
    /// refused wait. It then panics as for a poisoned cell, and [`catch_poison`]
    /// turns that panic into an error.
    #[expect(
        clippy::panic,
        reason = "as in `wait_done`: loud, where the wait would last forever"
    )]
    pub(crate) async fn process<F, Fut>(&self, key: K, f: F) -> V
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        match self.try_process(key, f).await {
            Ok(v) => v,
            Err(refused) => std::panic::panic_any(PoisonPanic {
                tag: self.tag,
                msg: refused.to_string(),
            }),
        }
    }

    /// The value of `key`, computed by `f` if nobody has. Returns [`WaitCycle`]
    /// if the computation of `key` is running and waits on this caller. The wait
    /// is then refused. It leaves nothing behind, and the cell of `key` is not
    /// affected.
    pub(crate) async fn try_process<F, Fut>(&self, key: K, f: F) -> Result<V, WaitCycle>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = V> + Send + 'static,
    {
        let mut joined = false;
        // Held until this caller stops waiting.
        let mut _wait: Option<WaitGuard> = None;
        let cell = 'cell: {
            // Hash once for both locks that this may take: the lock of the cells
            // and, on a miss, the lock of the graves.
            let shard = self.maps.shard(&key);
            let mut cache = shard.cells();
            // The hit path *borrows* the key. `entry` needs an owned key, so it
            // would clone on every call, and most calls are hits. For the key
            // types that allocate (`String`, `PkgBuf`, the `(Addr, String)`
            // tuples), that is a malloc and a copy per memoized call.
            //
            // The cold path hashes a second time for the `insert` below, which
            // costs far less than the task spawn after it.
            if let Some(existing) = cache.get(&key) {
                if let Some(v) = existing.peek() {
                    return Ok(v.clone());
                }
                // Under the lock, so there are two cases for a cancellation that
                // races us. Either it sees this interest and does nothing, or it
                // already evicted the entry and we never find it.
                existing.acquire_interest();
                joined = true;
                break 'cell Arc::clone(existing);
            }
            // An async block is lazy: `f()` only builds the state machine, so
            // calling it under the lock is cheap. Call it BEFORE the grave is
            // taken out of the map. Otherwise a closure that panics here would
            // unwind with the removed grave and lose the predecessor's handle.
            // The next caller would then spawn beside a predecessor that is
            // still dying, with nothing to wait for.
            let fut = f();
            let grave = shard.graves().remove(&key);
            let restarts = grave.as_ref().map_or(0, |g| g.restarts + 1);
            let cell = Arc::new(TaskCell::new(restarts, inline_first()));
            cell.acquire_interest();
            // Record the wait before the first poll of the body, which may happen
            // just below. A new cell waits on nothing yet, so this closes no
            // cycle.
            _wait = WaitGuard::enter(&cell);
            let body = BodyTask {
                cell: Arc::clone(&cell),
                maps: Arc::clone(&self.maps),
                key: key.clone(),
                grave,
            };
            cache.insert(key.clone(), Arc::clone(&cell));

            if !inline_first() {
                // Spawn while still holding the cache lock. Publish also takes
                // that lock, so the task cannot publish before its handle is
                // stored. So a `Done` cell never holds a handle.
                //
                // The spawn itself is guarded. On a shut-down runtime, tokio
                // either panics in the spawn or drops the task without ever
                // polling it. Both poison the cell (the drop does it through
                // `BodyTask::drop`), so a joiner fails with a clear error. It
                // does not park forever, and nothing unwinds out of this frame
                // into a cdylib seam.
                spawn_body(&self.handle, &cell, body.run(fut));
                break 'cell cell;
            }

            // Inline-first: poll the body once on this stack, and spawn a task
            // only if it suspends.
            //
            // Most memoized computations here resolve without ever yielding,
            // such as an in-memory lookup or a read of loaded state. A tokio
            // task for one is pure overhead: an `OwnedTasks` push and a global
            // `added` atomic on spawn, then an unlink under a shard mutex and a
            // global `count` atomic on completion, plus the `Notify` wake. On a
            // 192k-target resolution, `OwnedTasks::remove` alone took 3.82s of
            // CPU on one core and 25.88s on ten, for identical work. That is
            // contention on tokio's registry, and heph can reduce it only by
            // giving tokio fewer tasks.
            //
            // The cache lock MUST be released first, because a body that
            // completes inline calls `publish`, which takes the same lock.
            // Releasing it is safe: this caller already holds an interest, and
            // `cancel_abandoned` evicts a cell only when its interest is zero.
            // So nothing can evict the cell during the poll.
            drop(cache);
            let mut body_fut = Box::pin(body.run(fut));
            // `stacker::maybe_grow` is needed because an inline poll recurses on
            // the caller's stack. A memoized descent (`get_spec` -> `get_def` ->
            // `get_spec` -> ...) that is deep enough would overflow a 2 MiB
            // worker stack. A spawned body does not have this problem, because it
            // starts on its *own* stack.
            // `deep_warm_chain_completes_on_a_2mib_stack` tests it.
            //
            // `engine::grow_stack` uses the same wrapper and constants for
            // transparent groups. It costs a few instructions on the hot path,
            // and allocates a segment only when little stack is left.
            let polled = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let waker = futures::task::noop_waker();
                let mut cx = std::task::Context::from_waker(&waker);
                stacker::maybe_grow(INLINE_RED_ZONE, INLINE_STACK_PER_GROW, || {
                    body_fut.as_mut().poll(&mut cx)
                })
            }));
            match polled {
                // Completed on this stack. `run` already published under the
                // cache lock, so there is nothing to spawn and no handle to
                // store.
                Ok(std::task::Poll::Ready(())) => {}
                Ok(std::task::Poll::Pending) => {
                    // The body suspended, so it needs a task. Take the cache lock
                    // again, because the handle must be stored before the body
                    // can publish.
                    //
                    // The first poll with a no-op waker is sound. A future must
                    // use the waker of its most recent poll, and tokio polls a
                    // task at once after the spawn. That poll registers the real
                    // waker in place of the no-op one, and sees anything that
                    // became ready in between.
                    let arbiter = self.cache_lock(&key);
                    if cell.outcome.get().is_some() {
                        // The cell was settled during the poll. Drop the body
                        // outside the lock, because what it holds may take the
                        // lock when dropped.
                        drop(arbiter);
                        drop(body_fut);
                    } else {
                        spawn_body(&self.handle, &cell, body_fut);
                    }
                }
                // The body panicked on this stack and not inside a task. The
                // unwind ran `BodyTask::drop`, which poisons the cell, so the
                // wait below reports it, as for a spawned body that panics. The
                // panic must not unwind further and cross a cdylib seam.
                Err(_) => {}
            }
            cell.inline.store(false, Ordering::Release);
            cell
        };

        // Cancels the computation if this caller is its last awaiter. Declared
        // before the await, so that it drops after the wait is gone.
        let mut abandon = TaskAbandonGuard {
            inner: self,
            key: &key,
            cell: Arc::clone(&cell),
            armed: true,
        };
        if joined {
            _wait = WaitGuard::join(&cell)?;
        }
        let out =
            super::await_with_stall_check(wait_done(&cell, self.tag, &key), &key, self.tag).await;
        abandon.armed = false;
        Ok(out)
    }

    /// Evict the cell and abort its task, unless somebody wants the cell after
    /// all. The decision is made under the cache lock, which is the arbiter
    /// (module docs).
    ///
    /// The eviction, taking the handle, and the insert into the grave all happen
    /// in that one critical section. So a successor that finds the map vacant
    /// also finds the grave. If the lock were released between the eviction and
    /// the insert, a successor could spawn without a grave while its predecessor
    /// is still alive.
    ///
    /// Only the `abort()` itself runs outside the lock. The cache lock must never
    /// be held while destructors run, and here that holds in any case: `abort()`
    /// is only a request, and the destructors run on a runtime worker, never on
    /// this stack.
    fn cancel_abandoned(&self, key: &K, cell: &Arc<TaskCell<V>>) {
        let abort = {
            let shard = self.maps.shard(key);
            let mut cache = shard.cells();
            if cell.interest() != 0 || cell.is_done() {
                return;
            }
            // Evict before the abort, so that a later caller builds a fresh cell
            // and does not join one that can never complete. The `ptr_eq` check
            // stops a stale cancellation from evicting a fresh cell under the
            // same key.
            if cache.get(key).is_some_and(|c| Arc::ptr_eq(c, cell)) {
                cache.remove(key);
            }

            // The interest of one cell can drop to zero twice. The second
            // cancellation finds the slot empty and does nothing. Locks nest as
            // cache → task slot and cache → graves here, in publish and in the
            // vacant arm of `process`. Nothing takes them in the other order.
            let Some(task) = cell.task_slot().take() else {
                return;
            };
            // Insert into the grave before the abort. Once aborted, the task can
            // be dropped at any moment, and `BodyTask::drop` may put a
            // predecessor back under this key. That insert must come after ours
            // and replace it, and the two must not race.
            let abort = task.abort_handle();
            shard.graves().insert(
                key.clone(),
                Grave {
                    handle: task,
                    restarts: cell.restarts,
                },
            );
            abort
        };
        tracing::debug!(
            tag = self.tag,
            key = ?key,
            restarts = cell.restarts,
            "memoized computation abandoned; aborting its task"
        );
        // Cancel the token before the abort. A body that never yields does not
        // see the abort, and learns only from the token that nobody wants it.
        // The token is created here if the body has not asked for it yet, so
        // that a later request finds it cancelled.
        cell.abandoned
            .get_or_init(StdCancellationToken::new)
            .cancel();
        abort.abort();
    }
}

/// The spawned computation. It awaits the predecessor's grave, because no two
/// bodies for one key may overlap (module docs). Then it runs the body and
/// publishes.
///
/// Waiters always get an outcome. This future can be dropped without publishing,
/// when the body panics outside the guard of `once()` or the runtime shuts down.
/// The drop then poisons the cell, so the waiters fail instead of parking
/// forever.
struct BodyTask<K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    cell: Arc<TaskCell<V>>,
    maps: Arc<Maps<K, V>>,
    key: K,
    grave: Option<Grave>,
}

impl<K, V> BodyTask<K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + Clone,
    V: Clone + Send + Sync + 'static,
{
    async fn run<Fut: Future<Output = V>>(mut self, fut: Fut) {
        // Wait for every predecessor before touching the body, not only for the
        // grave found at spawn time. Check the map again after each death. A
        // successor that was aborted while it awaited a grave puts back *its*
        // predecessor in `Drop`. The await of its JoinHandle resolves only after
        // that drop, so this check sees any older handle that is still dying.
        // Without the loop, generation N+2 could take the N+1 handle, which is
        // dead and never ran its body, before the drop of N+1 puts back N. N is
        // still alive, so N+2 would overlap it.
        //
        // The handle being awaited stays in `self.grave`. So if this task is
        // aborted, its drop puts that handle back for the next generation.
        let shard = self.maps.shard(&self.key);
        loop {
            match self.grave.as_mut() {
                Some(g) => {
                    // `&mut JoinHandle` is a future (JoinHandle is Unpin). So an
                    // abort during this await leaves the handle in place, and
                    // `Drop` puts it back. A JoinError with `is_cancelled` is
                    // expected here, because the predecessor was aborted.
                    let _cancelled = (&mut g.handle).await;
                    self.grave = None;
                }
                None => {
                    let next = shard.graves().remove(&self.key);
                    match next {
                        Some(g) => self.grave = Some(g),
                        None => break,
                    }
                }
            }
        }
        let current = Current {
            cell: Some(Arc::clone(&self.cell) as _),
            waiter: Arc::clone(&self.cell) as _,
        };
        let v = CURRENT.scope(current, fut).await;
        self.publish(v);
    }

    fn publish(self, v: V) {
        // Under the cache lock, the arbiter between publish and the cancel
        // decision (module docs). This also drops the task's own handle, so a
        // `Done` cell does not keep the memory of a dead task. Dropping its own
        // JoinHandle only detaches the task, which is finishing anyway.
        // If the cell was already settled, this value is dropped after the lock
        // is released.
        let _first_publish = {
            let _arbiter = self.maps.shard(&self.key).cells();
            let first = self.cell.outcome.set(Ok(v));
            *self.cell.task_slot() = None;
            first
        };
        self.cell.notify.notify_waiters();
        // The drop of `self` does nothing: the outcome is set, so it does not
        // poison the cell, and no grave is left to put back.
    }
}

impl<K, V> Drop for BodyTask<K, V>
where
    K: std::hash::Hash + Eq + Clone,
{
    fn drop(&mut self) {
        // This task was aborted while it still awaited a predecessor's grave. It
        // never ran its body, so the next generation must not wait on this
        // task's handle. Put the predecessor's handle back.
        //
        // The canceller inserts into the grave before the abort. So this insert
        // replaces *this* task's handle with that of the predecessor, which may
        // still be dying and still hold body state. A successor may have taken
        // this task's handle *before* this insert. It checks the map again after
        // that handle resolves (the loop in `run`). This insert happens before
        // the handle resolves, so the successor sees it.
        if let Some(mut g) = self.grave.take() {
            // Use the restart count of the whole chain, not that of the handle
            // put back. This generation died too, and the next one must count it.
            g.restarts = self.cell.restarts;
            self.maps
                .shard(&self.key)
                .graves()
                .insert(self.key.clone(), g);
        }
        if self.cell.outcome.get().is_some() {
            return;
        }
        // Dropped without publishing. For an aborted cell this is normal: it is
        // evicted and nobody wants it, so the notify wakes nobody. For a live
        // cell, the body panicked (only possible outside the guard of `once()`)
        // or the runtime shut down. Poison the cell, so that waiters fail
        // instead of parking forever.
        let _already_poisoned = self.cell.outcome.set(Err(
            "memoized task dropped without publishing (body panicked or its runtime shut down)",
        ));
        self.cell.notify.notify_waiters();
    }
}

/// Await the outcome of a cell. The `Notified` must be registered (`enable`)
/// *before* the `done`/`poison` check. `notify_waiters` stores nothing for a
/// waiter that registers later. So in the other order, a publish between the
/// check and the registration would be lost, and the waiter would park forever.
#[expect(
    clippy::panic,
    reason = "a poisoned cell has no value and never will; the panic is typed \
              (PoisonPanic) so once() converts it to a memoized Err, and a raw \
              process() joiner fails loudly instead of parking forever"
)]
async fn wait_done<K: std::fmt::Debug, V: Clone>(
    cell: &TaskCell<V>,
    tag: &'static str,
    key: &K,
) -> V {
    loop {
        let notified = cell.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if let Some(v) = cell.peek() {
            return v.clone();
        }
        if let Some(msg) = cell.poison_msg() {
            // Panic, because a poisoned cell has no value and never will.
            // `once()` catches this and returns an `Err`. For a direct
            // `process()` caller, the joiner panics. The payload is typed, so
            // that `catch_poison` converts exactly this panic and resumes every
            // other one, such as the debug stall panic. The message has the key,
            // so that the user sees which cell died.
            std::panic::panic_any(PoisonPanic {
                tag,
                msg: format!("{msg} (key={key:?})"),
            });
        }
        notified.await;
    }
}

/// The panic payload for a poisoned cell. It is typed, so that [`catch_poison`]
/// can tell it from panics that must propagate.
struct PoisonPanic {
    tag: &'static str,
    msg: String,
}

/// The wrapper that `once()` uses. A poisoned cell makes its joiners panic (see
/// [`wait_done`]), and this turns that panic into an `Err`. So a shut-down
/// runtime or an unguarded panic only fails a target. It does not unwind into a
/// cdylib seam, where an unwind aborts the process.
pub(crate) async fn catch_poison<T, Fut>(fut: Fut) -> Result<T, Arc<anyhow::Error>>
where
    Fut: Future<Output = Result<T, Arc<anyhow::Error>>>,
{
    match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
        Ok(r) => r,
        Err(panic) => match panic.downcast::<PoisonPanic>() {
            Ok(poison) => Err(Arc::new(anyhow::anyhow!(
                "[memoizer:{}] {}",
                poison.tag,
                poison.msg
            ))),
            // Any other panic (the debug-only stall panic, a bug) propagates.
            Err(other) => std::panic::resume_unwind(other),
        },
    }
}

/// Cancels the computation when its last awaiter leaves.
/// [`TaskInner::cancel_abandoned`] makes the decision.
struct TaskAbandonGuard<'a, K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
    V: Clone + Send + Sync + 'static,
{
    inner: &'a TaskInner<K, V>,
    key: &'a K,
    cell: Arc<TaskCell<V>>,
    armed: bool,
}

impl<K, V> Drop for TaskAbandonGuard<'_, K, V>
where
    K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
    V: Clone + Send + Sync + 'static,
{
    fn drop(&mut self) {
        let remaining = self.cell.release_interest();
        if !self.armed || remaining != 0 || self.cell.is_done() {
            return;
        }
        self.inner.cancel_abandoned(self.key, &self.cell);
    }
}

/// The inventory source for the maps of this module. In a `StuckCell`,
/// `has_driver` means that the task is live. So `is_stranded` (waiters, but no
/// driver) means that the task died without publishing while joiners wait.
/// `JoinHandle::is_finished` tells which it is.
struct TaskSource<K, V> {
    tag: &'static str,
    maps: std::sync::Weak<Maps<K, V>>,
}

impl<K, V> super::CellSource for TaskSource<K, V>
where
    K: std::fmt::Debug + Send + Sync + 'static,
    V: Send + Sync + 'static,
{
    fn collect(&self, out: &mut Vec<super::StuckCell>) -> bool {
        let Some(maps) = self.maps.upgrade() else {
            return false;
        };
        // Lock one shard at a time. Nothing else in the process holds two of the
        // arbiter's locks at once, so the dump must not either: that would
        // create an order between them.
        for shard in &maps.shards {
            // `try_lock`, because a diagnostic dump must never block on the
            // process it dumps. A contended shard is skipped, and the dump goes
            // on with the other 63. A shard in use is the *least* likely to be
            // stuck.
            let map = match shard.cells.try_lock() {
                Ok(m) => m,
                Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => continue,
            };
            for (key, cell) in map.iter() {
                if cell.is_done() {
                    continue;
                }
                out.push(super::StuckCell {
                    tag: self.tag,
                    key: format!("{key:?}"),
                    waiters: Some(cell.interest()),
                    has_driver: cell.task_live(),
                    restarts: cell.restarts(),
                    age: Some(cell.age()),
                });
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    fn inner<K, V>(tag: &'static str) -> TaskInner<K, V>
    where
        K: std::hash::Hash + Eq + Send + Sync + 'static + std::fmt::Debug + Clone,
        V: Clone + Send + Sync + 'static,
    {
        TaskInner::new(tag, tokio::runtime::Handle::current())
    }

    const TIMEOUT: Duration = Duration::from_secs(5);

    async fn within<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(TIMEOUT, fut)
            .await
            .expect("test future must complete within the timeout")
    }

    /// Spin on this thread, without yielding, until `cond` holds or 10s pass. The
    /// limit lets the runtime shut down when a test fails.
    fn spin_until(mut cond: impl FnMut() -> bool) {
        let start = Instant::now();
        while !cond() && start.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
    }

    type Joiner = std::pin::Pin<Box<dyn Future<Output = u32> + Send>>;

    /// Start `body` as the only joiner of key `k`. Returns the joiner once the
    /// body has its own task and has set `entered`. The body must yield first.
    async fn sole_joiner<B>(
        m: &Arc<TaskInner<String, u32>>,
        entered: &AtomicBool,
        body: B,
    ) -> Joiner
    where
        B: Future<Output = u32> + Send + 'static,
    {
        let m = Arc::clone(m);
        let mut joiner: Joiner =
            Box::pin(async move { m.process("k".to_string(), move || body).await });
        assert!(futures::poll!(&mut joiner).is_pending());
        within(async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        joiner
    }

    /// A body that holds its thread never sees its abort. The wait of exec for
    /// its output in `block_in_place` is such a body. But it sees the token,
    /// which is cancelled when its last joiner leaves. A successor under the same
    /// key gets a fresh, live token.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn abandoning_a_cell_cancels_the_token_of_a_body_holding_its_thread() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("abandon-token"));
        let entered = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let joiner = sole_joiner(&m, &entered, {
            let entered = Arc::clone(&entered);
            async move {
                tokio::task::yield_now().await;
                let token = current_abandoned_token().expect("inside a body");
                entered.store(true, Ordering::SeqCst);
                spin_until(|| token.is_cancelled());
                let _sent = tx.send(token.is_cancelled());
                futures::future::pending::<()>().await;
                0
            }
        })
        .await;
        drop(joiner);
        let heard = tokio::task::spawn_blocking(move || rx.recv_timeout(TIMEOUT))
            .await
            .expect("join")
            .expect("the body reports");
        assert!(heard, "the body never heard its cell abandoned");

        let fresh = within(m.process("k".to_string(), || async {
            tokio::task::yield_now().await;
            u32::from(
                current_abandoned_token()
                    .expect("inside a body")
                    .is_cancelled(),
            )
        }))
        .await;
        assert_eq!(fresh, 0, "a successor inherits a cancelled token");
    }

    /// Taking the token moves a body onto its own task, so that a caller can
    /// abandon it.
    ///
    /// If no await of a body suspends, the body reaches its thread-holding wait
    /// in the inline first poll, on its caller's stack. The caller can be a join
    /// whose sibling fails, such as the engine's dep join under fail-fast.
    /// Without the move, the join is stuck inside the wait. It never sees the
    /// failure and never abandons the cell, so the token is never cancelled and
    /// the wait waits on itself.
    ///
    /// This tests the default. Under `HEPH_MEMOIZER_INLINE=0` (always spawn) its
    /// `inline_before` assert fails on purpose, as in
    /// `a_body_that_never_suspends_is_driven_inline`. A silent skip would stop
    /// the test of the inline poll.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_body_holding_its_thread_off_its_callers_stack_hears_a_sibling_fail() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("leave-stack"));
        let entered = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<(bool, bool)>();
        let body = {
            let entered = Arc::clone(&entered);
            async move {
                let inline_before = current_polled_inline();
                let token = super::super::abandoned_token()
                    .await
                    .expect("inside a body");
                entered.store(true, Ordering::SeqCst);
                tokio::task::block_in_place(|| spin_until(|| token.is_cancelled()));
                let _sent = tx.send((inline_before, token.is_cancelled()));
                futures::future::pending::<()>().await;
                0
            }
        };
        let sibling = async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            Err::<u32, ()>(())
        };
        let wanted = async { Ok::<u32, ()>(m.process("k".to_string(), move || body).await) };
        // Joined on this thread, as the dep join runs on its caller's stack.
        let joined = futures::future::try_join(sibling, wanted).await;
        assert!(joined.is_err(), "the sibling's failure ends the join");
        let (inline_before, heard) = tokio::task::spawn_blocking(move || rx.recv_timeout(TIMEOUT))
            .await
            .expect("join")
            .expect("the body reports");
        assert!(
            inline_before,
            "the body was first polled on its caller's stack"
        );
        assert!(heard, "the wait never heard its cell abandoned");
    }

    /// A body can be dropped while it leaves its caller's stack: it has yielded,
    /// and its task is spawned but has not run yet. It is abandoned like any
    /// other. The code after the yield never runs, its token is cancelled, its
    /// cell is evicted, and the next caller of the key starts a new body.
    #[tokio::test]
    async fn a_body_dropped_while_leaving_its_callers_stack_is_abandoned() {
        let m: TaskInner<String, u32> = inner("leave-dropped");
        let after = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<StdCancellationToken>();
        let body = {
            let after = Arc::clone(&after);
            async move {
                drop(tx.send(current_abandoned_token().expect("inside a body")));
                let _token = super::super::abandoned_token().await;
                after.store(true, Ordering::SeqCst);
                1
            }
        };
        let mut joiner = Box::pin(m.process("k".to_string(), move || body));
        assert!(
            futures::poll!(&mut joiner).is_pending(),
            "taking the token yields on the caller's stack"
        );
        drop(joiner);
        // Let the runtime work. If the aborted task had survived, it would run.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        let token = rx.try_recv().expect("the body sent its token");
        assert!(token.is_cancelled(), "the abandonment cancels the token");
        assert!(
            !after.load(Ordering::SeqCst),
            "the code after the leave never runs"
        );
        assert!(m.cache_lock("k").get("k").is_none(), "the cell is evicted");
        let fresh = within(m.process("k".to_string(), || async { 2 })).await;
        assert_eq!(fresh, 2, "the next caller starts a new body");
    }

    /// Nested cells: the body of A awaits B, and B takes its token and then holds
    /// its thread. A is polled inline from a join whose sibling fails. B leaves
    /// its caller's stack, which is that of A's inline poll and of the join. So A
    /// suspends, the join sees the failure, and A is abandoned. The drop of A
    /// drops the last interest in B, so the token of B is cancelled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_nested_body_holding_its_thread_hears_a_sibling_fail() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("leave-nested"));
        let entered = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<bool>();
        let b_body = {
            let entered = Arc::clone(&entered);
            async move {
                let token = super::super::abandoned_token()
                    .await
                    .expect("inside a body");
                entered.store(true, Ordering::SeqCst);
                tokio::task::block_in_place(|| spin_until(|| token.is_cancelled()));
                let _sent = tx.send(token.is_cancelled());
                futures::future::pending::<()>().await;
                0
            }
        };
        let a_body = {
            let m = Arc::clone(&m);
            async move { m.process("b".to_string(), move || b_body).await }
        };
        let sibling = async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
            Err::<u32, ()>(())
        };
        let wanted = async { Ok::<u32, ()>(m.process("a".to_string(), move || a_body).await) };
        // Joined on this thread, as the dep join runs on its caller's stack.
        let joined = futures::future::try_join(sibling, wanted).await;
        assert!(joined.is_err(), "the sibling's failure ends the join");
        let heard = tokio::task::spawn_blocking(move || rx.recv_timeout(TIMEOUT))
            .await
            .expect("join")
            .expect("B reports");
        assert!(heard, "B never heard its cell abandoned");
    }

    /// Outside any memoized body there is no caller's stack to leave and no
    /// token. So the call is ready on its first poll and returns `None`.
    #[tokio::test]
    async fn outside_a_body_taking_the_token_is_ready_at_once() {
        let mut fut = Box::pin(super::super::abandoned_token());
        assert!(
            matches!(futures::poll!(&mut fut), std::task::Poll::Ready(None)),
            "outside a body the token is no token, at once"
        );
    }

    /// A body that asks for the token only after it was abandoned gets a
    /// cancelled token. The abandonment creates it if nobody asked before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn asking_after_the_abandonment_finds_the_token_cancelled() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("abandon-late"));
        let entered = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel::<(bool, bool)>();
        let joiner = sole_joiner(&m, &entered, {
            let (entered, dropped) = (Arc::clone(&entered), Arc::clone(&dropped));
            async move {
                tokio::task::yield_now().await;
                entered.store(true, Ordering::SeqCst);
                spin_until(|| dropped.load(Ordering::SeqCst));
                let peeked = current_is_abandoned();
                let token = current_abandoned_token().expect("inside a body");
                let _sent = tx.send((peeked, token.is_cancelled()));
                futures::future::pending::<()>().await;
                0
            }
        })
        .await;
        drop(joiner);
        dropped.store(true, Ordering::SeqCst);
        let (peeked, cancelled) = tokio::task::spawn_blocking(move || rx.recv_timeout(TIMEOUT))
            .await
            .expect("join")
            .expect("the body reports");
        assert!(peeked, "is_abandoned missed the abandonment");
        assert!(cancelled, "a token asked for after the abandonment is live");
    }

    /// The token is cancelled only for a cell that nobody wants. It is not
    /// cancelled when a joiner leaves while another still waits, or when the cell
    /// publishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_remaining_joiner_or_a_publish_never_cancels_the_token() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("abandon-shared"));
        let (token_tx, token_rx) = tokio::sync::oneshot::channel::<StdCancellationToken>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let first = tokio::spawn({
            let m = Arc::clone(&m);
            async move {
                m.process("k".to_string(), move || async move {
                    tokio::task::yield_now().await;
                    drop(token_tx.send(current_abandoned_token().expect("inside a body")));
                    drop(release_rx.await);
                    7
                })
                .await
            }
        });
        let token = within(token_rx).await.expect("the body sends its token");
        // The body waits on the release, so this joins its cell.
        let second = tokio::spawn({
            let m = Arc::clone(&m);
            async move { m.process("k".to_string(), || async { 0 }).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        first.abort();
        drop(first.await);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !token.is_cancelled(),
            "a joiner still waits; nothing is abandoned"
        );
        let _sent = release_tx.send(());
        assert_eq!(within(second).await.expect("join"), 7);
        assert!(!token.is_cancelled(), "a published cell is not abandoned");
    }

    /// Each body sees the token of its own cell, also when it is nested. After a
    /// nested call returns, the outer body sees its own token again. Outside a
    /// body, and in a task that the body spawns, there is no token.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_body_sees_its_own_cells_token_and_nothing_leaks_outside() {
        assert!(current_abandoned_token().is_none(), "outside any body");
        let outer: Arc<TaskInner<String, u32>> = Arc::new(inner("abandon-outer"));
        let nested: Arc<TaskInner<String, u32>> = Arc::new(inner("abandon-nested"));
        let v = within(outer.process("o".to_string(), move || async move {
            tokio::task::yield_now().await;
            let mine = current_abandoned_token().expect("outer body");
            let (tx, rx) = tokio::sync::oneshot::channel();
            nested
                .process("n".to_string(), move || async move {
                    tokio::task::yield_now().await;
                    drop(tx.send(current_abandoned_token().expect("nested body")));
                    0
                })
                .await;
            let theirs = rx.await.expect("nested token");
            let again = current_abandoned_token().expect("outer body, after");
            let spawned = tokio::spawn(async { current_abandoned_token().is_none() })
                .await
                .expect("join");
            u32::from(!mine.ptr_eq(&theirs) && mine.ptr_eq(&again) && spawned)
        }))
        .await;
        assert_eq!(v, 1);
    }

    /// A borrowed key must reach the same shard as the owned key it borrows
    /// from, and every key must reach a shard that exists.
    ///
    /// [`TaskInner::peek`] and the hit path in `process` look a cell up through
    /// `Borrow` (`&str` against a `String` map). If the two forms hashed to
    /// different shards, the lookup would lock one shard, find nothing, and
    /// report a miss for a cell that exists. That silently loses a memoized
    /// value, and no functional test would point to sharding.
    ///
    /// The test compares the shard pointers directly. It does not go through
    /// `process`, because with 64 shards a mismatched pair still agrees 1 time in
    /// 64, and such a test could pass by chance.
    #[test]
    fn a_borrowed_key_and_its_owned_form_share_a_shard() {
        let maps: Maps<String, ()> = Maps::new();
        let mut seen = std::collections::HashSet::new();
        for i in 0..512 {
            let owned = format!("//pkg/{i}:target@v=host");
            let borrowed: &str = owned.as_str();
            assert!(
                std::ptr::eq(maps.shard(&owned), maps.shard(borrowed)),
                "`{owned}` hashes to a different shard as a &str than as a String; \
                 every borrowed lookup for it would miss"
            );
            seen.insert(std::ptr::from_ref(maps.shard(&owned)));
        }
        // This does not test the distribution, only that the index varies. A
        // wrong shift or mask would put every key on one shard, and so
        // serialize everything on one lock without any other sign.
        assert!(
            seen.len() > SHARDS / 2,
            "512 distinct keys reached only {} of {SHARDS} shards; the shard index \
             is not spreading and the arbiter is effectively unsharded",
            seen.len()
        );
    }

    /// An RAII guard for the no-overlap tests. `enter` panics if another body for
    /// the same key is still alive, or still runs its destructors. The panic
    /// poisons the cell, and so fails the test.
    struct Occupancy(Arc<AtomicUsize>);
    impl Occupancy {
        fn enter(counter: &Arc<AtomicUsize>) -> Self {
            let prev = counter.fetch_add(1, Ordering::SeqCst);
            assert_eq!(prev, 0, "two bodies for one key are executing concurrently");
            Self(Arc::clone(counter))
        }
    }
    impl Drop for Occupancy {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// A body that holds the occupancy guard and spins on `release` WITHOUT an
    /// await point. An aborted task dies only when it yields, so an abort has no
    /// effect until `release` is set. This makes "the predecessor is still alive
    /// after its abort" a deterministic state, and not a race of nanoseconds.
    async fn spinning_body(
        occupancy: Arc<AtomicUsize>,
        entered: Arc<std::sync::atomic::AtomicBool>,
        release: Arc<std::sync::atomic::AtomicBool>,
    ) -> u32 {
        // Suspend before anything else, so that `process` spawns a task for this
        // body and does not finish it inline (see `inline_first`). Every test
        // that uses this body aborts a *live predecessor*. Nothing can cancel a
        // body that never suspends, because it runs to completion on the
        // caller's stack.
        tokio::task::yield_now().await;
        let _occ = Occupancy::enter(&occupancy);
        entered.store(true, Ordering::SeqCst);
        // The spin has a time limit, for a test that panics before it sets
        // `release`. A poll that never returns blocks the shutdown of the
        // runtime, so the failed test would hang.
        let start = Instant::now();
        while !release.load(Ordering::SeqCst) && start.elapsed() < Duration::from_secs(10) {
            std::thread::yield_now();
        }
        // The first yield point after `release`. A pending abort takes effect
        // here, and the guard drops with the future.
        futures::future::pending::<()>().await;
        0u32
    }

    /// Two bodies for one key never overlap. A spin with no await point keeps the
    /// predecessor alive *after* its abort. The successor is spawned during that
    /// time, and its body may run only once the spin is released. Without the
    /// grave await in `BodyTask::run`, this fails on every run: the successor
    /// enters while the predecessor's guard is live, which poisons its cell.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn no_two_bodies_for_one_key_ever_overlap() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("overlap-test"));
        let occupancy = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));

        let first = {
            let m = Arc::clone(&m);
            let body = spinning_body(
                Arc::clone(&occupancy),
                Arc::clone(&entered),
                Arc::clone(&release),
            );
            let mut fut = Box::pin(async move { m.process("k".to_string(), move || body).await });
            assert!(futures::poll!(&mut fut).is_pending());
            fut
        };
        // Wait until the predecessor holds the guard.
        within(async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await;

        // This drops the last interest, so the predecessor is aborted. It CANNOT
        // die yet, because it spins with no await point.
        drop(first);

        // Spawn the successor while the predecessor is still alive. Its body
        // asserts that it is alone. Without the grave await, it would run at once
        // and fail that assertion.
        let successor = {
            let (m, occupancy) = (Arc::clone(&m), Arc::clone(&occupancy));
            tokio::spawn(async move {
                m.process("k".to_string(), move || async move {
                    let _occ = Occupancy::enter(&occupancy);
                    7u32
                })
                .await
            })
        };
        // Give a broken implementation enough time to run the successor's body
        // while the predecessor still holds the guard.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            occupancy.load(Ordering::SeqCst),
            1,
            "the successor's body must not have started while the predecessor lives"
        );

        // Let the predecessor reach an await point and die. Only then may the
        // successor continue.
        release.store(true, Ordering::SeqCst);
        let v = within(successor).await.expect("successor joiner");
        assert_eq!(v, 7);
    }

    /// Bodies do not overlap across three generations. The spin keeps gen 1
    /// alive. Gen 2 is aborted while it still awaits gen 1's grave, and never
    /// runs its body. Its drop puts gen 1's handle back. Gen 3 must wait for gen
    /// 1, not for the handle of gen 2, which is already dead. It must also report
    /// the restart count of the whole chain.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_regraved_predecessor_still_serializes_generation_three() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("regrave-test"));
        let occupancy = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));

        // Gen 1: spins while it holds the guard.
        let gen1 = {
            let m = Arc::clone(&m);
            let body = spinning_body(
                Arc::clone(&occupancy),
                Arc::clone(&entered),
                Arc::clone(&release),
            );
            let mut fut = Box::pin(async move { m.process("k".to_string(), move || body).await });
            assert!(futures::poll!(&mut fut).is_pending());
            fut
        };
        within(async {
            while !entered.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await;
        drop(gen1); // aborted; cannot die while spinning

        // Gen 2: its task parks awaiting gen 1's grave (gen 1 is alive).
        let gen2 = {
            let m = Arc::clone(&m);
            let mut fut =
                Box::pin(async move { m.process("k".to_string(), || async { 1u32 }).await });
            assert!(futures::poll!(&mut fut).is_pending());
            fut
        };
        // Let gen 2's spawned task reach the grave await.
        tokio::time::sleep(Duration::from_millis(50)).await;
        // Abort gen 2 during that await. Its Drop must put gen 1's handle back.
        drop(gen2);

        // Gen 3: must wait for gen 1 (still spinning), and must carry
        // restarts == 2 (two dead generations before it).
        let gen3 = {
            let (m, occupancy) = (Arc::clone(&m), Arc::clone(&occupancy));
            tokio::spawn(async move {
                m.process("k".to_string(), move || async move {
                    let _occ = Occupancy::enter(&occupancy);
                    3u32
                })
                .await
            })
        };
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            occupancy.load(Ordering::SeqCst),
            1,
            "gen 3 must not run while gen 1 still lives — it serialized on the wrong grave"
        );
        let cell = m
            .cache_lock("k")
            .get("k")
            .cloned()
            .expect("gen 3 cell in map");
        assert_eq!(cell.restarts(), 2, "two generations died before gen 3");

        release.store(true, Ordering::SeqCst);
        let v = within(gen3).await.expect("gen 3 joiner");
        assert_eq!(v, 3);
    }

    /// A body that never suspends is finished on the caller's stack, without a
    /// task ever existing for it.
    ///
    /// Otherwise each such computation costs a tokio task, and on a large graph
    /// the contention on tokio's task registry becomes the largest cost. The
    /// inline-first comment in `try_process` has the numbers.
    ///
    /// The test asserts on the *first poll*. An inline body has published its
    /// value when `process` first returns. A spawned body could publish only
    /// later, from its task.
    ///
    /// This tests the default. It fails on purpose under
    /// `HEPH_MEMOIZER_INLINE=0` (always spawn). A silent skip would let the
    /// optimization break without notice.
    #[tokio::test]
    async fn a_body_that_never_suspends_is_driven_inline() {
        let m: TaskInner<String, u32> = inner("inline-first-test");
        let mut fut = Box::pin(m.process("k".to_string(), || async { 7 }));
        let first = futures::poll!(&mut fut);
        assert_eq!(
            first,
            std::task::Poll::Ready(7),
            "a non-suspending body must complete on the first poll, not be handed to a task"
        );
        // The cell is in the normal terminal state.
        let cell = m.cache_lock("k").get("k").cloned().expect("cell retained");
        assert_eq!(cell.peek(), Some(&7));
        assert!(
            cell.task_slot().is_none(),
            "a cell finished inline must hold no task handle"
        );
    }

    /// A body that *does* suspend gets a task. Without one, nothing would poll a
    /// suspended computation, and it would stall.
    #[tokio::test]
    async fn a_body_that_suspends_still_gets_a_task() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("inline-spawn-test"));
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut fut = Box::pin(m.process("k".to_string(), {
            let gate = Arc::clone(&gate);
            move || async move {
                gate.notified().await;
                9
            }
        }));
        assert!(
            futures::poll!(&mut fut).is_pending(),
            "a suspending body cannot have completed inline"
        );
        {
            let cell = m.cache_lock("k").get("k").cloned().expect("cell present");
            assert!(
                cell.task_live(),
                "a suspended body must be driven by a spawned task"
            );
        }
        gate.notify_one();
        assert_eq!(within(&mut fut).await, 9);
    }

    /// A stale cancellation must never evict a completed cell. The value stays,
    /// and nothing is computed again. The cache lock decides between publish and
    /// cancel, and this test calls the losing cancellation directly.
    #[tokio::test]
    async fn a_stale_cancellation_never_evicts_a_completed_cell() {
        let m: TaskInner<String, u32> = inner("stale-vs-done-test");
        let runs = Arc::new(AtomicU32::new(0));

        let v = within(m.process("k".to_string(), {
            let runs = Arc::clone(&runs);
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                5
            }
        }))
        .await;
        assert_eq!(v, 5);

        let cell = m
            .cache_lock("k")
            .get("k")
            .cloned()
            .expect("a completed cell is retained as the memoized answer");
        m.cancel_abandoned(&"k".to_string(), &cell);

        let v = within(m.process("k".to_string(), {
            let runs = Arc::clone(&runs);
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                7
            }
        }))
        .await;
        assert_eq!(v, 5, "the memoized value must survive a stale cancellation");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no recompute");
    }

    /// A stale cancellation of an old cell never evicts the fresh cell that a
    /// later caller created under the same key. The `ptr_eq` check prevents it.
    #[tokio::test]
    async fn a_stale_cancellation_never_evicts_a_recreated_cell() {
        let m: TaskInner<String, u32> = inner("stale-vs-fresh-test");

        let mut first = Box::pin(m.process("k".to_string(), || async {
            futures::future::pending::<u32>().await
        }));
        assert!(futures::poll!(&mut first).is_pending());
        let old_cell = m
            .cache_lock("k")
            .get("k")
            .cloned()
            .expect("in-flight cell is in the map");
        drop(first); // last-interest abort + evict

        // A second cancellation of the evicted cell does nothing.
        m.cancel_abandoned(&"k".to_string(), &old_cell);

        let gate = Arc::new(tokio::sync::Notify::new());
        let mut second = Box::pin(m.process("k".to_string(), {
            let gate = Arc::clone(&gate);
            move || async move {
                gate.notified().await;
                3
            }
        }));
        assert!(futures::poll!(&mut second).is_pending());

        // The stale cancellation must not touch the fresh cell.
        m.cancel_abandoned(&"k".to_string(), &old_cell);

        // `notify_one`, not `notify_waiters`: the body runs in a spawned task
        // that may not have registered yet. `notify_one` leaves a permit for it.
        // `notify_waiters` would be lost, and the body would park.
        gate.notify_one();
        let v = within(&mut second).await;
        assert_eq!(v, 3);
    }

    /// A `Done` cell holds no `JoinHandle`. Otherwise a completed computation
    /// would keep the memory of its dead task until the request ends.
    #[tokio::test]
    async fn a_done_cell_holds_no_join_handle() {
        let m: TaskInner<String, u32> = inner("done-handle-test");
        let v = within(m.process("k".to_string(), || async { 9 })).await;
        assert_eq!(v, 9);
        let cell = m.cache_lock("k").get("k").cloned().expect("completed cell");
        assert!(
            cell.task_slot().is_none(),
            "a Done cell must not retain its JoinHandle"
        );
    }

    /// Smoke test: two concurrent joiners per key both complete, 2000 keys.
    ///
    /// This does NOT prove that `wait_done` registers before it checks. The wrong
    /// order still passes here: its window is a few nanoseconds inside one poll,
    /// and a black-box test cannot force a publish into it. Only the argument in
    /// the comment of `wait_done` covers that order. This test covers the whole
    /// join and publish path under load.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn joiner_racing_completion_never_parks_forever() {
        let m: Arc<TaskInner<u32, u32>> = Arc::new(inner("race-test"));
        for i in 0..2000u32 {
            let a = {
                let m = Arc::clone(&m);
                tokio::spawn(async move { m.process(i, move || async move { i }).await })
            };
            let b = {
                let m = Arc::clone(&m);
                tokio::spawn(async move { m.process(i, move || async move { i }).await })
            };
            let (a, b) = within(async { tokio::join!(a, b) }).await;
            assert_eq!(a.expect("joiner a"), i);
            assert_eq!(b.expect("joiner b"), i);
        }
    }

    /// A joiner on runtime A can await a cell whose task runs on runtime B, and
    /// gets the value that B publishes. A can also abort a task on B, and a
    /// successor then completes.
    #[tokio::test]
    async fn cross_runtime_join_publish_and_abort() {
        let rt_b = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime B");
        let m: Arc<TaskInner<String, u32>> =
            Arc::new(TaskInner::new("cross-rt-test", rt_b.handle().clone()));

        // Publish crosses from B to this (A) runtime's joiner.
        let v = within(m.process("k1".to_string(), || async { 11 })).await;
        assert_eq!(v, 11);

        // Abort from A of a task running on B, then a successor completes.
        let mut hung = Box::pin(m.process("k2".to_string(), || async {
            futures::future::pending::<u32>().await
        }));
        assert!(futures::poll!(&mut hung).is_pending());
        drop(hung);
        let v = within(m.process("k2".to_string(), || async { 12 })).await;
        assert_eq!(v, 12);

        // A runtime cannot be dropped from async context.
        tokio::task::spawn_blocking(move || drop(rt_b))
            .await
            .expect("drop runtime B");
    }

    /// A cold join on a shut-down runtime poisons the cell and panics. It does not
    /// park forever. `once()` turns that panic into an `Err`, which another test
    /// below covers.
    #[tokio::test]
    async fn spawn_on_a_shut_down_runtime_is_loud_not_a_hang() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("build runtime");
        let m: Arc<TaskInner<String, u32>> =
            Arc::new(TaskInner::new("dead-rt-test", rt.handle().clone()));
        // A runtime cannot be dropped from async context.
        tokio::task::spawn_blocking(move || drop(rt))
            .await
            .expect("shut down the runtime");

        // The body suspends, so `process` must spawn a task to finish it, and
        // that fails here. A body that completes inline needs no runtime and
        // would succeed (see `inline_first`).
        let joined = within(
            std::panic::AssertUnwindSafe(m.process("k".to_string(), || async {
                tokio::task::yield_now().await;
                1
            }))
            .catch_unwind(),
        )
        .await;
        let panic = joined.expect_err("a dead runtime must not produce a value");
        assert!(
            panic.downcast_ref::<PoisonPanic>().is_some(),
            "the failure must be the typed poison panic"
        );
    }

    /// `catch_poison` converts exactly the poison panic into an `Err` and
    /// resumes everything else.
    #[tokio::test]
    async fn catch_poison_converts_poison_and_resumes_other_panics() {
        let converted = catch_poison::<u32, _>(async {
            std::panic::panic_any(PoisonPanic {
                tag: "t",
                msg: "boom".to_string(),
            })
        })
        .await;
        let err = converted.expect_err("poison must convert to Err");
        assert!(err.to_string().contains("boom"));

        let resumed =
            std::panic::AssertUnwindSafe(catch_poison::<u32, _>(async { panic!("not poison") }))
                .catch_unwind()
                .await;
        assert!(resumed.is_err(), "a non-poison panic must be resumed");
    }

    /// A body that panics in `process`, without the guard of `once`, poisons the
    /// cell. The joiner then panics instead of parking forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_body_poisons_the_cell_instead_of_stranding_joiners() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(inner("panic-test"));
        let joined = within(
            std::panic::AssertUnwindSafe(m.process("k".to_string(), || async {
                panic!("body panic");
            }))
            .catch_unwind(),
        )
        .await;
        let panic = joined.expect_err("a panicking body must not produce a value");
        assert!(panic.downcast_ref::<PoisonPanic>().is_some());
    }

    /// Each abort followed by a new caller increments the counter of the next
    /// cell. The inventory reports the counter and an age, so that a key which is
    /// aborted again and again is visible in the dump.
    #[tokio::test]
    async fn restarts_are_counted_and_reported() {
        let m: TaskInner<String, u32> = inner("restart-count-test");

        for expected in 0..3u32 {
            let mut hung = Box::pin(m.process("k".to_string(), || async {
                futures::future::pending::<u32>().await
            }));
            assert!(futures::poll!(&mut hung).is_pending());
            let cell = m.cache_lock("k").get("k").cloned().expect("in-flight cell");
            assert_eq!(cell.restarts(), expected);
            drop(hung);
        }

        // The next generation appears in the inventory with its restart count.
        let mut hung = Box::pin(m.process("k".to_string(), || async {
            futures::future::pending::<u32>().await
        }));
        assert!(futures::poll!(&mut hung).is_pending());
        let stuck = super::super::inventory();
        let mine = stuck
            .iter()
            .find(|c| c.tag == "restart-count-test")
            .expect("in-flight task cell must appear in the inventory");
        assert_eq!(mine.restarts, 3);
        assert!(mine.age.is_some(), "task cells report their age");
        assert_eq!(mine.waiters, Some(1));
        assert!(mine.has_driver, "a live task is the driver");
        drop(hung);
    }
}

#[cfg(test)]
mod repro {
    use super::*;
    use std::time::Duration;

    /// `cancel_abandoned` must evict the cell and insert the grave in one critical
    /// section of the cache lock. If it released the lock in between, a successor
    /// could look for the grave before it is there. It would then spawn without
    /// one while the predecessor is not even aborted, and the bodies would
    /// overlap.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn repro_evict_to_grave_window_overlaps_bodies() {
        let m: Arc<TaskInner<String, u32>> = Arc::new(TaskInner::new(
            "repro-window",
            tokio::runtime::Handle::current(),
        ));
        let occupancy = Arc::new(AtomicUsize::new(0));

        for round in 0..40u32 {
            let key = format!("k{round}");
            // Gen1: enters occupancy, parks forever.
            let entered = Arc::new(tokio::sync::Notify::new());
            let first = {
                let occ = Arc::clone(&occupancy);
                let entered = Arc::clone(&entered);
                let m = Arc::clone(&m);
                let key = key.clone();
                let mut fut = Box::pin(async move {
                    m.process(key, move || async move {
                        occ.fetch_add(1, Ordering::SeqCst);
                        entered.notify_one();
                        // Park forever. Only the drop after an abort releases
                        // the occupancy.
                        struct Un(Arc<AtomicUsize>);
                        impl Drop for Un {
                            fn drop(&mut self) {
                                self.0.fetch_sub(1, Ordering::SeqCst);
                            }
                        }
                        let _un = Un(occ);
                        futures::future::pending::<()>().await;
                        0u32
                    })
                    .await
                });
                assert!(futures::poll!(&mut fut).is_pending());
                fut
            };
            entered.notified().await; // body1 is inside its occupancy section

            // Hold the graves lock of this key's shard, so that the canceller
            // blocks between its eviction and its insert.
            let graves_guard = m.maps.shard(&key).graves.lock().unwrap();

            // The canceller runs on its own OS thread. It evicts under the cache
            // lock, then blocks on graves.lock() *before* the abort.
            let canceller = std::thread::spawn(move || drop(first));
            std::thread::sleep(Duration::from_millis(30)); // let it reach the block

            // Release the lock, then run the successor at once on this thread. If
            // the canceller had released the cache lock, the successor could take
            // the graves mutex before the OS wakes the canceller. A std Mutex
            // allows that on both Linux and macOS.
            let overlap_seen = Arc::new(AtomicUsize::new(0));
            drop(graves_guard);
            let v = {
                let occ = Arc::clone(&occupancy);
                let seen = Arc::clone(&overlap_seen);
                tokio::time::timeout(
                    Duration::from_secs(5),
                    m.process(key.clone(), move || async move {
                        seen.store(occ.load(Ordering::SeqCst), Ordering::SeqCst);
                        7u32
                    }),
                )
                .await
                .expect("successor completes")
            };
            assert_eq!(v, 7);
            canceller.join().expect("canceller thread");
            if overlap_seen.load(Ordering::SeqCst) != 0 {
                panic!(
                    "round {round}: successor body ran while predecessor body \
                     was still live (occupancy {})",
                    overlap_seen.load(Ordering::SeqCst)
                );
            }
            // Remove a grave that is left, so that the rounds stay independent.
            m.maps.shard(&key).graves.lock().unwrap().remove(&key);
        }
    }
}

#[cfg(test)]
mod hit_path_tests {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use std::time::Duration;

    const TIMEOUT: Duration = Duration::from_secs(5);

    async fn within<T>(fut: impl Future<Output = T>) -> T {
        tokio::time::timeout(TIMEOUT, fut)
            .await
            .expect("test future must complete within the timeout")
    }

    /// A key that counts its clones. Equality and hashing use only `name`, so the
    /// counter does not affect the map.
    #[derive(Debug)]
    struct CountedKey {
        name: &'static str,
        clones: Arc<AtomicU32>,
    }

    impl CountedKey {
        fn new(name: &'static str, clones: &Arc<AtomicU32>) -> Self {
            Self {
                name,
                clones: Arc::clone(clones),
            }
        }
    }

    impl Clone for CountedKey {
        fn clone(&self) -> Self {
            self.clones.fetch_add(1, Ordering::SeqCst);
            Self {
                name: self.name,
                clones: Arc::clone(&self.clones),
            }
        }
    }

    impl PartialEq for CountedKey {
        fn eq(&self, other: &Self) -> bool {
            self.name == other.name
        }
    }
    impl Eq for CountedKey {}

    impl std::hash::Hash for CountedKey {
        fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
            self.name.hash(state);
        }
    }

    /// A memoizer hit uses a borrowed key and does not clone it.
    ///
    /// `entry` needs an owned key, so it would clone on every call, and most
    /// calls are hits. For the key types of the engine that allocate (`String`,
    /// `PkgBuf`, the `(Addr, String)` tuples), that is a malloc and a copy per
    /// memoized call.
    ///
    /// The test does not count the clones of the cold path. That path needs owned
    /// keys, one for the map and one for the body task.
    #[tokio::test]
    async fn a_memoizer_hit_never_clones_the_key() {
        let m: TaskInner<CountedKey, u32> =
            TaskInner::new("hit-clone-test", tokio::runtime::Handle::current());
        let clones = Arc::new(AtomicU32::new(0));
        let runs = Arc::new(AtomicU32::new(0));

        // Cold: publishes the cell.
        let v = within(m.process(CountedKey::new("k", &clones), {
            let runs = Arc::clone(&runs);
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                7
            }
        }))
        .await;
        assert_eq!(v, 7);

        clones.store(0, Ordering::SeqCst);

        // Hit: the value is already published, so the lookup may only borrow the
        // key.
        let v = within(m.process(CountedKey::new("k", &clones), {
            let runs = Arc::clone(&runs);
            move || async move {
                runs.fetch_add(1, Ordering::SeqCst);
                9
            }
        }))
        .await;
        assert_eq!(v, 7, "the memoized value is returned, not recomputed");
        assert_eq!(runs.load(Ordering::SeqCst), 1, "no recompute");
        assert_eq!(
            clones.load(Ordering::SeqCst),
            0,
            "the hit path cloned the key"
        );
    }
}
