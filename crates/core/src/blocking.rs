//! Bounded [`tokio::task::spawn_blocking`] for synchronous work that must not
//! run on a tokio runtime worker (tar/copy into the cache, gzip, borsh, sqlite
//! spool reads, Starlark evaluation, package walks).
//!
//! A job that runs inline on a worker blocks that worker, and the runtime does
//! not know: it neither moves the worker's queue nor starts another worker.
//! Enough such jobs stop the reactor and the timers. The build then looks hung,
//! although nothing is deadlocked: https://github.com/hephbuild/heph/pull/180
//!
//! [`run`] moves the job to tokio's blocking pool and awaits its
//! `JoinHandle`. A semaphore bounds how many jobs run at once.
//!
//! ## Contract
//!
//! - **[`run`] requires a tokio runtime context**, because it calls
//!   `spawn_blocking`, which panics without one. Calls between heph and a
//!   plugin library run as tasks on a runtime, on both sides. A synchronous
//!   caller that drives the future itself must first enter a runtime handle, as
//!   the buildfile LSP does.
//! - **Bounded.** At most [`concurrency_limit`] jobs run at once. Tokio's own
//!   limit on blocking threads (`8 * cores + 64`) is too high for this work:
//!   that many gzip or Starlark jobs would overload the CPU. [`run`] acquires
//!   the permit before it spawns, so a waiter dropped in the queue has spawned
//!   nothing. The permit then moves into the job, so a job whose caller was
//!   dropped still counts against the bound until it finishes.
//! - **Panics reach the caller.** A panic in a job resumes on the caller's
//!   task.
//! - **Dropping the future detaches the job.** A running `spawn_blocking` job
//!   cannot be aborted. It runs to its end and its answer is discarded.
//!   Callers rely on this: a permit moved into a job is released even when
//!   nobody awaits the answer.
//! - **A dropped wait keeps nothing alive.** The waker is stored only in the
//!   `JoinHandle`'s task, and only while the caller waits. When the memoizer
//!   aborts an abandoned caller, everything that caller held is released.
//!
//! Jobs must be `'static`. A cancelled caller's future can be dropped while its
//! job still runs, so the job cannot borrow from the caller's frame. Clone or
//! `Arc` what it needs.

use std::cell::Cell;
use std::sync::LazyLock;
use tokio::sync::Semaphore;

/// Concurrency limit for [`run`] jobs.
///
/// The work is a mix of filesystem I/O (tar/copy into the cache, `stat`,
/// rmdir) and CPU (gzip, borsh, Starlark evaluation). It needs more slots than
/// cores, so that jobs waiting for I/O do not keep CPU-bound jobs out. Too many
/// slots would let thousands of concurrent targets overload the disk. A caller
/// that needs a tighter bound adds its own: the remote cache's `CODEC_SLOTS`
/// limits concurrent gzip to the core count.
///
/// Public for callers that block inside a job until *another* job finishes.
/// They assert that their own bound is strictly below this one. For example,
/// `pluginbuildfile`'s `LoadRegistry` waits on a condvar, and cannot deadlock
/// only while every claim holder can get a slot of its own. `PKG_EVAL_SLOTS`
/// guarantees that.
pub fn concurrency_limit() -> usize {
    /// Computed once. [`SLOTS`] takes its size from it, and
    /// `pluginbuildfile`'s `PKG_EVAL_SLOTS` asserts against it, each at its own
    /// first use. `available_parallelism` can change while heph runs (a cgroup
    /// resize), and a value computed per call would then disagree with the size
    /// of the semaphore.
    static LIMIT: LazyLock<usize> = LazyLock::new(|| {
        let cores = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(8);
        (cores * 2).max(4)
    });
    *LIMIT
}

/// The bound. The host binary and each plugin cdylib statically link their own
/// copy of this crate, so each has its own runtime and its own limit.
static SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(concurrency_limit()));

thread_local! {
    /// True while this thread is executing a [`run`] job.
    static IN_JOB: Cell<bool> = const { Cell::new(false) };
}

/// True while the calling thread is running a [`run`] job.
///
/// Tests use it to prove that work went through [`run`]. The thread name cannot
/// show that, because a runtime gives all its threads the same name. A bare
/// `spawn_blocking` or a `tokio::fs` operation on the same pool reads `false`.
pub fn in_blocking_job() -> bool {
    IN_JOB.with(Cell::get)
}

/// Marks the job's thread for [`in_blocking_job`]. Its drop resets the flag, so
/// a panicking job cannot leave it set on a pool thread that tokio reuses.
struct JobMarker;

impl JobMarker {
    fn set() -> Self {
        IN_JOB.with(|c| c.set(true));
        Self
    }
}

impl Drop for JobMarker {
    fn drop(&mut self) {
        IN_JOB.with(|c| c.set(false));
    }
}

thread_local! {
    /// How many scoped tracing defaults are set on this thread, through
    /// [`with_default`] or [`set_default`].
    static SCOPED: Cell<usize> = const { Cell::new(0) };
}

/// Whether this thread has a scoped tracing default, set through
/// [`with_default`] or [`set_default`]: a [`run`] job then logs to it.
///
/// tracing tells a scoped default from the global one only in its `Debug`
/// text, and no code may depend on that text. So this module counts the scoped
/// defaults where they are set. It does not count one set with tracing's own
/// functions, and a job whose caller has only that one logs to the global
/// dispatcher. `tests/root/scoped_dispatch_gate.rs` refuses such calls.
pub fn has_scoped_default() -> bool {
    SCOPED.with(Cell::get) > 0
}

/// [`tracing::dispatcher::set_default`], counted for [`has_scoped_default`].
/// The scoped default stays set, and counted, until the guard drops. The guard
/// is `!Send`, because the default belongs to this thread.
#[must_use = "the scoped default is unset when the guard drops"]
pub fn set_default(dispatch: &tracing::Dispatch) -> ScopedDefault {
    let guard = tracing::dispatcher::set_default(dispatch);
    SCOPED.with(|c| c.set(c.get() + 1));
    ScopedDefault {
        _guard: guard,
        _thread: std::marker::PhantomData,
    }
}

/// [`tracing::dispatcher::with_default`], counted for [`has_scoped_default`]
/// while `f` runs. A panic in `f` also ends the count.
pub fn with_default<T>(dispatch: &tracing::Dispatch, f: impl FnOnce() -> T) -> T {
    let _scoped = set_default(dispatch);
    f()
}

/// A scoped tracing default set by [`set_default`]. Its drop unsets the default
/// and removes it from the count.
#[derive(Debug)]
pub struct ScopedDefault {
    _guard: tracing::dispatcher::DefaultGuard,
    /// `!Send`: the count is this thread's.
    _thread: std::marker::PhantomData<*const ()>,
}

impl Drop for ScopedDefault {
    fn drop(&mut self) {
        SCOPED.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// Run `f` on tokio's blocking pool, bounded by [`concurrency_limit`], and
/// await its result.
///
/// Requires a tokio runtime context. The module docs have the full contract,
/// with what a panic in `f` and a drop of this future do.
pub async fn run<F, R>(f: F) -> R
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    // Queue before the spawn: a waiter dropped here (cancellation) leaves the
    // semaphore's queue and has spawned nothing. The closure, with everything
    // it owns (such as a caller's permit), is dropped on the cancelling thread.
    let permit = SLOTS
        .acquire()
        .await
        .expect("heph blocking slots semaphore is never closed");
    // The job takes its caller's scoped tracing default (a test's capture)
    // with it, so that it logs where its caller does: a pool thread has no
    // scoped default of its own. In production a caller has none. Its job
    // runs unwrapped, because the pool thread already sees the global
    // dispatcher. A scoped default is not free: it increments a process-wide
    // counter for each job, and while it is set, every other thread's tracing
    // calls are slower.
    let dispatch = has_scoped_default().then(|| tracing::dispatcher::get_default(Clone::clone));
    let handle = tokio::task::spawn_blocking(move || {
        // The job owns the permit, so it holds a slot until it *finishes*,
        // even when the caller's future is dropped first. If the caller's
        // future held the permit, every detached job would run outside the
        // bound.
        let _permit = permit;
        let _marker = JobMarker::set();
        // Counted on the pool thread too, so a `run` inside the job passes it
        // on again.
        match &dispatch {
            Some(dispatch) => with_default(dispatch, f),
            None => f(),
        }
    });
    match handle.await {
        Ok(value) => value,
        // Resume the job's panic on the caller's task, not as a `JoinError`.
        Err(e) => match e.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            // Not a panic, and `run` never aborts the handle. So the runtime
            // refused the job because it is already shut down. The LSP can
            // cause this: one of its threads can hold an entered handle after
            // the server runtime has shut down. A job that is only *queued*
            // when a shutdown starts is not this case, because tokio runs its
            // blocking queue to the end first.
            //
            // It is raised as a panic, as for a job that panics, so that `run`
            // returns `R` like a direct call of `f`.
            Err(e) => std::panic::resume_unwind(Box::new(format!("heph blocking job lost: {e}"))),
        },
    }
}

/// Wakes the thread a [`block_on`] parked.
///
/// Each call has its own flag, but a thread has only one unpark token. An inner
/// [`block_on`] on the same thread may take the token meant for an outer call.
/// The outer call then still sees its flag.
struct Unpark {
    thread: std::thread::Thread,
    woken: std::sync::atomic::AtomicBool,
}

impl Unpark {
    /// One for this thread, not woken yet.
    fn here() -> std::sync::Arc<Self> {
        std::sync::Arc::new(Self {
            thread: std::thread::current(),
            woken: std::sync::atomic::AtomicBool::new(false),
        })
    }

    /// Whether it was woken since this was last asked.
    fn take_wake(&self) -> bool {
        self.woken.swap(false, std::sync::atomic::Ordering::Acquire)
    }
}

impl std::task::Wake for Unpark {
    fn wake(self: std::sync::Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.woken.store(true, std::sync::atomic::Ordering::Release);
        self.thread.unpark();
    }
}

/// Drive `fut` to its end on this thread, parking it between polls.
///
/// For synchronous code that must wait on a future: under a lock it cannot
/// release, or behind a synchronous plugin entry point. It holds the thread for
/// as long as the future takes, so call it from a blocking thread. Unlike a
/// runtime's own `block_on`, it does not panic inside a runtime. It also works
/// nested and without a runtime. The future sees the runtime that this thread
/// has entered, if any, and that runtime's workers drive its timers and I/O.
pub fn block_on<F: Future>(fut: F) -> F::Output {
    let mut fut = std::pin::pin!(fut);
    let unpark = Unpark::here();
    let waker = std::task::Waker::from(std::sync::Arc::clone(&unpark));
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        while !unpark.take_wake() {
            std::thread::park();
        }
    }
}

/// [`block_on`], but only until `deadline`. When `fut` is still pending then,
/// this drops it and returns `None`.
///
/// It needs no runtime for the deadline. It polls `fut` at least once and
/// interrupts no poll, so it returns an answer even when the poll that gives it
/// ends after the deadline.
pub fn block_on_until<F: Future>(fut: F, deadline: std::time::Instant) -> Option<F::Output> {
    let mut fut = std::pin::pin!(fut);
    let unpark = Unpark::here();
    let waker = std::task::Waker::from(std::sync::Arc::clone(&unpark));
    let mut cx = std::task::Context::from_waker(&waker);
    loop {
        if let std::task::Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return Some(out);
        }
        // Check the deadline before the wake: a future that wakes itself at
        // every poll would otherwise run past it for ever.
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return None;
            }
            if unpark.take_wake() {
                break;
            }
            std::thread::park_timeout(left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::thread;
    use std::time::Duration;

    /// [`SLOTS`] is process-wide, and `cargo test` runs these tests at the same
    /// time in one process. Two tests that depend on the number of free permits
    /// must not overlap, so each holds this lock. It is an async mutex, so a
    /// test can hold it across an `await`.
    static EXCLUSIVE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Take every run slot, without ever waiting in the semaphore's queue.
    ///
    /// The semaphore serves waiters in order, so a queued acquire of all slots
    /// blocks every later acquire. It would deadlock with any job that holds a
    /// permit and needs another. Callers hold `EXCLUSIVE`.
    async fn drain_all_slots() -> tokio::sync::SemaphorePermit<'static> {
        let want = u32::try_from(concurrency_limit()).expect("limit fits u32");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(all) = SLOTS.try_acquire_many(want) {
                return all;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "every run slot must come free"
            );
            tokio::task::yield_now().await;
        }
    }

    /// Jobs wait on this gate, so a test controls when its jobs finish.
    struct Gate {
        open: Mutex<bool>,
        cond: Condvar,
    }

    impl Gate {
        fn closed() -> Arc<Self> {
            Arc::new(Self {
                open: Mutex::new(false),
                cond: Condvar::new(),
            })
        }

        fn wait(&self) {
            let mut open = self.open.lock().expect("gate lock");
            while !*open {
                open = self.cond.wait(open).expect("gate wait");
            }
        }

        fn open(&self) {
            *self.open.lock().expect("gate lock") = true;
            self.cond.notify_all();
        }
    }

    /// There is no runtime here.
    #[test]
    fn block_on_parks_until_another_thread_wakes_it() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            tx.send(7).expect("still waiting");
        });
        assert_eq!(block_on(rx).expect("sent"), 7);
        sender.join().expect("sender");
    }

    /// It returns an answer that comes in time, without a runtime. It also
    /// returns an answer of the first poll, even after the deadline. It drops a
    /// future that never answers, even one that wakes itself at every poll.
    #[test]
    fn block_on_until_gives_up_at_its_deadline() {
        let soon = || std::time::Instant::now() + Duration::from_millis(20);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sender = thread::spawn(move || tx.send(7).expect("still waiting"));
        let far = std::time::Instant::now() + Duration::from_secs(60);
        assert_eq!(block_on_until(rx, far), Some(Ok(7)));
        sender.join().expect("sender");
        assert_eq!(
            block_on_until(async { 8 }, std::time::Instant::now()),
            Some(8)
        );

        let held = Arc::new(());
        let never = |held: Arc<()>| async move {
            let _held = held;
            std::future::pending::<()>().await;
        };
        assert_eq!(block_on_until(never(Arc::clone(&held)), soon()), None);
        assert_eq!(Arc::strong_count(&held), 1, "the future is dropped");
        let spins = std::future::poll_fn(|cx| {
            cx.waker().wake_by_ref();
            std::task::Poll::<()>::Pending
        });
        assert_eq!(block_on_until(spins, soon()), None);
    }

    /// The outer future is woken while the inner call is parked on the same
    /// thread. The inner call may take the unpark token, and the outer call
    /// must still wake.
    #[test]
    fn a_nested_block_on_does_not_take_the_outer_ones_wake() {
        let (outer_tx, mut outer_rx) = tokio::sync::oneshot::channel::<u32>();
        let (inner_tx, inner_rx) = tokio::sync::oneshot::channel::<u32>();
        let sender = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            outer_tx.send(1).expect("the outer waits");
            thread::sleep(Duration::from_millis(20));
            inner_tx.send(2).expect("the inner waits");
        });
        let mut inner_rx = Some(inner_rx);
        let got = block_on(std::future::poll_fn(move |cx| {
            let polled = std::pin::Pin::new(&mut outer_rx).poll(cx);
            if let Some(inner) = inner_rx.take() {
                assert!(polled.is_pending(), "the outer registered before the wake");
                assert_eq!(block_on(inner).expect("inner"), 2);
            }
            polled
        }));
        assert_eq!(got.expect("outer"), 1);
        sender.join().expect("sender");
    }

    /// Tokio's own `block_on` would panic here. The runtime's workers drive the
    /// future's timer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn block_on_works_inside_a_runtime() {
        let waited = block_on(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            3
        });
        assert_eq!(waited, 3);
    }

    #[tokio::test]
    async fn runs_off_the_calling_thread_and_returns_the_value() {
        let here = thread::current().id();
        let (value, ran_on, marked) =
            run(move || (41 + 1, thread::current().id(), in_blocking_job())).await;
        assert_eq!(value, 42);
        assert_ne!(ran_on, here, "job must not run on the caller's thread");
        assert!(marked, "a job must observe in_blocking_job()");
    }

    /// A job that blocks its thread must not stop the runtime. A task awaits the
    /// job, and the job blocks until the ticker has ticked. If `run` ran the job
    /// inline, it would hold the runtime's only worker. The ticker could then
    /// never be polled, and the job would give up at its deadline.
    ///
    /// The job waits for the tick instead of sleeping for a fixed time. On a
    /// loaded CI runner, a worker can wait for a CPU longer than any short
    /// sleep, and the test would then fail although nothing is wrong.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn blocking_work_does_not_stall_the_runtime() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = tokio::spawn({
            let ticks = Arc::clone(&ticks);
            async move {
                tokio::time::sleep(Duration::from_millis(5)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        });

        let job = tokio::spawn(run({
            let ticks = Arc::clone(&ticks);
            move || {
                let deadline = std::time::Instant::now() + Duration::from_secs(30);
                while ticks.load(Ordering::SeqCst) == 0 && std::time::Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(1));
                }
                ticks.load(Ordering::SeqCst) > 0
            }
        }));
        assert!(
            job.await.expect("job"),
            "the runtime must keep polling while a blocking job runs",
        );
        ticker.await.expect("ticker");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panic_surfaces_on_the_caller_and_later_jobs_still_run() {
        let panicked = tokio::spawn(run(|| panic!("boom"))).await;
        assert!(panicked.is_err(), "panic must propagate to the caller");
        assert_eq!(run(|| 7).await, 7, "later jobs must still be served");
    }

    /// A bare `spawn_blocking` on the same tokio pool must read `false`.
    /// Otherwise every test that uses the marker would also pass for work that
    /// does not go through [`run`] and its bound.
    #[tokio::test]
    async fn the_marker_identifies_run_jobs_not_the_shared_pool() {
        assert!(!in_blocking_job(), "an async caller is not a job");
        assert!(run(in_blocking_job).await, "inside a job it is set");
        let bare = tokio::task::spawn_blocking(in_blocking_job)
            .await
            .expect("bare spawn_blocking");
        assert!(!bare, "a bare spawn_blocking job is not a run job");
    }

    /// While every job waits on a gate, at most [`concurrency_limit`] of them
    /// run at once. Without the semaphore, every submitted job starts and
    /// `peak` exceeds the limit.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrency_is_bounded_at_the_limit() {
        let _exclusive = EXCLUSIVE.lock().await;
        let limit = concurrency_limit();
        let n = limit + 4;
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let gate = Gate::closed();

        let jobs: Vec<_> = (0..n)
            .map(|_| {
                let running = Arc::clone(&running);
                let peak = Arc::clone(&peak);
                let gate = Arc::clone(&gate);
                tokio::spawn(run(move || {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    gate.wait();
                    running.fetch_sub(1, Ordering::SeqCst);
                }))
            })
            .collect();

        // Wait, up to a deadline, until every slot is taken. The other jobs
        // queue on the semaphore.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while running.load(Ordering::SeqCst) < limit {
            assert!(
                std::time::Instant::now() < deadline,
                "the limit's worth of jobs must start"
            );
            tokio::task::yield_now().await;
        }

        gate.open();
        for job in jobs {
            job.await.expect("job");
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            limit,
            "no more than the limit may ever run at once, and the limit must be reachable",
        );
    }

    /// A job whose caller is dropped still runs to its end and then returns its
    /// slot. Callers rely on this: a permit moved into a job must be released
    /// even when nobody awaits the answer.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_caller_detaches_the_job_which_still_completes() {
        let _exclusive = EXCLUSIVE.lock().await;
        let gate = Gate::closed();
        let done = Arc::new(AtomicUsize::new(0));

        let mut fut = Box::pin(run({
            let gate = Arc::clone(&gate);
            let done = Arc::clone(&done);
            move || {
                gate.wait();
                done.fetch_add(1, Ordering::SeqCst);
            }
        }));
        // One poll acquires the (uncontended) permit and spawns the job.
        assert!(
            futures::poll!(&mut fut).is_pending(),
            "a gated job cannot answer before its first poll returns"
        );
        drop(fut);

        gate.open();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while done.load(Ordering::SeqCst) == 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "a detached job must still run to completion"
            );
            tokio::task::yield_now().await;
        }
        // The job drops its permit as it returns, so the slot comes back a
        // little later. Under EXCLUSIVE, only tests with quick jobs hold other
        // slots. So when all slots can be acquired, the detached job has
        // returned its own.
        let want = u32::try_from(concurrency_limit()).expect("limit fits u32");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(all) = SLOTS.try_acquire_many(want) {
                drop(all);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a detached job must release its slot when it finishes"
            );
            tokio::task::yield_now().await;
        }
    }

    /// The innermost computation of a memoized chain holds a semaphore permit
    /// and waits in [`run`]. Then the chain's only awaiter is dropped, as
    /// fail-fast does. The memoizer must abort the chain and so return the
    /// permit, although the detached job still runs. Otherwise abandoned
    /// requests would use up the permits and the build would hang.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_memoized_wait_releases_its_permit() {
        use crate::hmemoizer::Memoizer;

        let _exclusive = EXCLUSIVE.lock().await;

        let mem_result: Arc<Memoizer<String, u32>> = Arc::new(Memoizer::with_tag_task(
            "bk-result",
            tokio::runtime::Handle::current(),
        ));
        let mem_execute: Arc<Memoizer<String, u32>> = Arc::new(Memoizer::with_tag_task(
            "bk-execute_cache",
            tokio::runtime::Handle::current(),
        ));
        let permits = Arc::new(tokio::sync::Semaphore::new(1));

        // The job waits on the gate, so `run` is still pending when the awaiter
        // is dropped.
        let gate = Gate::closed();

        let mut outer = Box::pin(mem_result.process("//pkg:tgt".to_string(), {
            let mem_execute = Arc::clone(&mem_execute);
            let permits = Arc::clone(&permits);
            let gate = Arc::clone(&gate);
            move || async move {
                mem_execute
                    .process("//pkg:tgt".to_string(), move || async move {
                        let _permit = permits
                            .acquire_owned()
                            .await
                            .expect("semaphore is never closed");
                        run(move || {
                            gate.wait();
                            7
                        })
                        .await
                    })
                    .await
            }
        }));
        assert!(
            futures::poll!(&mut outer).is_pending(),
            "the chain must park inside blocking::run"
        );
        // The chain runs in spawned tasks: wait, up to a deadline, until the
        // innermost one has taken the permit.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while permits.available_permits() != 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "the wait never captured the permit"
            );
            tokio::task::yield_now().await;
        }

        // Drop the only awaiter while the job still runs, as fail-fast does.
        drop(outer);

        // The runtime processes the aborts later: wait for them, up to a
        // deadline.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while permits.available_permits() != 1 {
            assert!(
                std::time::Instant::now() < deadline,
                "abandoning the chain must release the permit held across the blocking wait"
            );
            tokio::task::yield_now().await;
        }

        // Let the detached job finish. Nobody awaits its answer.
        gate.open();
    }

    /// When the runtime refuses a job, the caller must get a panic, not a hang.
    /// This is the only `JoinError` without a panic that [`run`] can see.
    ///
    /// The test submits to a runtime that is already shut down. A job that is
    /// only queued when the shutdown starts would not do, because tokio still
    /// runs it.
    ///
    /// The LSP can cause this in production: one of its threads can await
    /// through an entered handle after the server runtime has shut down.
    #[test]
    fn a_job_the_runtime_will_never_run_surfaces_as_a_panic() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let handle = rt.handle().clone();
        rt.shutdown_background();

        let ran = Arc::new(AtomicUsize::new(0));
        let ran_in_job = Arc::clone(&ran);
        let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _entered = handle.enter();
            futures::executor::block_on(run(move || {
                ran_in_job.fetch_add(1, Ordering::SeqCst);
                42
            }))
        }));

        let payload = out.expect_err("a job that cannot run must not yield a value");
        let msg = payload
            .downcast_ref::<String>()
            .map_or("<not a string payload>", String::as_str);
        assert!(
            msg.contains("heph blocking job lost"),
            "a lost job must say so; got {msg:?}"
        );
        assert_eq!(
            ran.load(Ordering::SeqCst),
            0,
            "the job must not have run at all"
        );
    }

    /// A job may itself call [`run`] and drive it to completion.
    ///
    /// Production needs this: a Starlark handler calls `block_on` on a plugin
    /// function from inside a package-evaluation job, and that function may
    /// reach [`run`] again. It works only because tokio passes the runtime
    /// context into a blocking closure. `PKG_EVAL_SLOTS < concurrency_limit`
    /// also depends on it: a claim holder inside a job must be able to take a
    /// slot of its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_job_can_run_a_nested_job() {
        // Only this test holds a slot while it acquires a second. Beside a test
        // that fills every slot with waiting jobs, both would deadlock until
        // their deadline.
        let _exclusive = EXCLUSIVE.lock().await;
        // Two permits cannot deadlock, because the limit is at least 4.
        let out = run(|| futures::executor::block_on(run(|| 7))).await;
        assert_eq!(out, 7);
    }

    /// The closure owns the permit, so a panic releases it while it unwinds. If
    /// each panic leaked one permit, the process would hang after `limit`
    /// panics.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_panicking_job_releases_its_slot() {
        let _exclusive = EXCLUSIVE.lock().await;
        let panicked = tokio::spawn(run(|| panic!("boom"))).await;
        assert!(panicked.is_err(), "the job must have panicked");

        let want = u32::try_from(concurrency_limit()).expect("limit fits u32");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(all) = SLOTS.try_acquire_many(want) {
                drop(all);
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "a panicking job must hand its slot back"
            );
            tokio::task::yield_now().await;
        }
    }

    /// A panicking job must not leave [`IN_JOB`] set on a thread that tokio
    /// reuses. Otherwise every test that checks `in_blocking_job` could pass for
    /// work that never went through [`run`]. The blocking pool has one thread
    /// here, so the bare probe always runs on the thread of the panicking job.
    #[test]
    fn a_panicking_job_clears_the_marker_for_the_next_user_of_its_thread() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        rt.block_on(async {
            let panicked = tokio::spawn(run(|| panic!("boom"))).await;
            assert!(panicked.is_err(), "the job must have panicked");
            let reused = tokio::task::spawn_blocking(in_blocking_job)
                .await
                .expect("probe");
            assert!(
                !reused,
                "a panicked job left the marker set on a reused blocking thread"
            );
        });
    }

    /// Dropping the closure releases everything the caller moved into it, such
    /// as a `PKG_EVAL_SLOTS` permit in production.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_caller_dropped_while_queued_spawns_nothing_and_drops_the_closure() {
        let _exclusive = EXCLUSIVE.lock().await;
        let all = drain_all_slots().await;

        let ran = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        /// Stands in for a permit moved into the job.
        struct DropFlag(Arc<AtomicUsize>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }

        let mut fut = Box::pin(run({
            let ran = Arc::clone(&ran);
            let carried = DropFlag(Arc::clone(&dropped));
            move || {
                let _carried = carried;
                ran.fetch_add(1, Ordering::SeqCst);
            }
        }));
        // Every slot is held, so this waits on the semaphore and spawns
        // nothing.
        assert!(futures::poll!(&mut fut).is_pending(), "must queue");
        drop(fut);
        drop(all);

        // No wait is necessary: the closure is dropped together with the future.
        assert_eq!(ran.load(Ordering::SeqCst), 0, "a queued job must not run");
        assert_eq!(
            dropped.load(Ordering::SeqCst),
            1,
            "dropping a queued caller must drop the job closure, releasing what it carried"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn queues_beyond_the_concurrency_limit() {
        let _exclusive = EXCLUSIVE.lock().await;
        let n = concurrency_limit() * 4;
        let jobs = (0..n).map(|i| run(move || i * 2));
        let out = futures::future::join_all(jobs).await;
        assert_eq!(out, (0..n).map(|i| i * 2).collect::<Vec<_>>());
    }

    /// Counts the events this module sends it (not the runtime's own).
    struct Counting(Arc<AtomicUsize>);

    impl tracing::Subscriber for Counting {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            if event.metadata().target() == module_path!() {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// The caller's dispatcher is thread-local, so the pool thread would
    /// otherwise not see it and the job's events would be lost.
    #[tokio::test]
    async fn a_job_logs_to_its_callers_dispatcher() {
        let seen = Arc::new(AtomicUsize::new(0));
        let dispatch = tracing::Dispatch::new(Counting(Arc::clone(&seen)));
        let _guard = set_default(&dispatch);
        run(|| tracing::info!("from the job")).await;
        assert_eq!(seen.load(Ordering::Relaxed), 1);
    }

    /// A scoped default counts only on its own thread, and only while a guard or
    /// a `with_default` holds it. This also holds for nested ones and after a
    /// panic. A job's thread has a counted default exactly when its caller's
    /// thread has one, so the job of a production caller runs unwrapped.
    #[tokio::test]
    async fn a_job_carries_only_a_counted_scoped_default() {
        let dispatch = || tracing::Dispatch::new(Counting(Arc::new(AtomicUsize::new(0))));
        assert!(!has_scoped_default());
        assert!(!run(has_scoped_default).await, "no default to carry");
        {
            let _outer = set_default(&dispatch());
            assert!(has_scoped_default());
            with_default(&dispatch(), || assert!(has_scoped_default()));
            assert!(has_scoped_default(), "the outer one is still set");
            assert!(run(has_scoped_default).await, "carried into the job");
            assert!(
                !thread::spawn(has_scoped_default).join().expect("thread"),
                "another thread's count is its own"
            );
        }
        assert!(!has_scoped_default());
        let panicked = std::panic::catch_unwind(|| with_default(&dispatch(), || panic!("boom")));
        assert!(panicked.is_err());
        assert!(!has_scoped_default(), "a panic leaves no count behind");
        // This does not count a default that tracing's own function sets.
        // `tests/root/scoped_dispatch_gate.rs` refuses it outside this file.
        let _uncounted = tracing::dispatcher::set_default(&dispatch());
        assert!(!run(has_scoped_default).await);
    }
}
