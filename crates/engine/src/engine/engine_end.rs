//! How an engine ends. First its exec runners shut down, all at once and within
//! one limit. Then the engine drops what its plugins hold, which ends the
//! processes they started.
//!
//! A runner's [`shutdown`](hexecrunner::registry::ExecRunner::shutdown) may be
//! a plugin's code, so it may never return. Each one, except those of heph's
//! own runners, runs on a plain thread of its own. `spawn_blocking` would not
//! do: dropping a tokio runtime waits for its blocking threads, so a shutdown
//! that never returns would hang heph's exit. A thread that is out of time is
//! left behind. The code it runs stays mapped, because a plugin's library is
//! never unloaded.
//!
//! [`Engine::close`] waits on the runtime, and `Drop` blocks. Whichever comes
//! first starts the shutdowns, and they start once.
//!
//! A caller that keeps the engine's [`EngineEnding`] does the waiting, and
//! `Drop` then only starts the shutdowns. The CLI keeps it, because its engines
//! are dropped while the TUI is still up.

use crate::engine::{Engine, EngineFuse};
use hcore::hasync::StdCancellationToken;
use hexecrunner::registry::RunnerRegistry;
use std::any::Any;
use std::sync::{Arc, Condvar, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// How long an engine's end waits for its runners' shutdowns, all together.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(10);

/// The end of one engine; see the module docs.
pub(crate) struct EngineEnd {
    limit: Duration,
    /// Set once the shutdowns have started.
    shutdowns: OnceLock<Arc<Shutdowns>>,
    /// Dropped after the shutdowns; `None` once that is done.
    kept: Mutex<Option<Kept>>,
}

type Hold = Arc<dyn Any + Send + Sync>;

/// What outlives an engine's runners.
#[derive(Default)]
struct Kept {
    /// Every plugin's [`holds`](crate::engine::PluginParts::holds), in no order.
    holds: Vec<Hold>,
    /// The sandbox mount, once the engine it belongs to is gone.
    fuse: Option<Arc<EngineFuse>>,
}

impl Kept {
    /// Whether dropping it may take a while: a process has to end, or a FUSE
    /// mount has to be removed, which may take 5 seconds.
    fn is_slow_to_drop(&self) -> bool {
        !self.holds.is_empty() || self.fuse.as_ref().is_some_and(|f| f.mount.is_some())
    }
}

impl EngineEnd {
    /// Keeps `holds` until the engine has ended.
    pub(crate) fn hold(&self, holds: Vec<Hold>) {
        // An engine that has ended keeps nothing: `holds` is dropped here.
        if let Some(kept) = self.kept().as_mut() {
            kept.holds.extend(holds);
        }
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Option<Kept>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    async fn close(self: &Arc<Self>, runners: &RunnerRegistry, flights: &StdCancellationToken) {
        self.start(runners, flights).wait().await;
        if !self.kept().as_ref().is_some_and(Kept::is_slow_to_drop) {
            return self.finish();
        }
        // Not on a runtime worker: the rest of heph still needs the workers.
        let end = Arc::clone(self);
        if let Err(error) = tokio::task::spawn_blocking(move || end.finish()).await {
            tracing::warn!(%error, "letting go of what the plugins hold failed");
        }
    }

    fn close_blocking(&self, runners: &RunnerRegistry, flights: &StdCancellationToken) {
        self.start(runners, flights).wait_blocking();
        self.finish();
    }

    fn start(&self, runners: &RunnerRegistry, flights: &StdCancellationToken) -> &Arc<Shutdowns> {
        self.shutdowns.get_or_init(|| {
            // Before the runners' sessions end: the command of a detached
            // credential flight may be running in one.
            flights.cancel();
            let shutdowns = Arc::new(Shutdowns {
                deadline: Instant::now() + self.limit,
                running: Mutex::new(
                    runners
                        .runners()
                        .filter(|r| !r.shutdown_is_prompt())
                        .map(|r| r.name().to_owned())
                        .collect(),
                ),
                returned: Condvar::new(),
                returned_async: tokio::sync::Notify::new(),
            });
            for runner in runners.runners() {
                // Starting a thread costs more than all the shutdowns of an
                // idle engine.
                if runner.shutdown_is_prompt() {
                    runner.shutdown();
                    continue;
                }
                let runner = Arc::clone(runner);
                let returned = Returned {
                    shutdowns: Arc::clone(&shutdowns),
                    runner: runner.name().to_owned(),
                };
                let spawned = std::thread::Builder::new()
                    .name("heph-runner-shutdown".to_owned())
                    .spawn(move || {
                        // Dropped last, so that this thread has already
                        // dropped the runner when it reports the return.
                        let _returned = returned;
                        let runner = runner;
                        runner.shutdown();
                    });
                // The shutdown does not run on this thread instead, because it
                // may never return.
                if let Err(error) = spawned {
                    tracing::warn!(%error, "an exec runner was not shut down: starting its thread failed");
                }
            }
            shutdowns
        })
    }

    /// What follows the shutdowns, once they returned or their time is up.
    fn finish(&self) {
        // Locked until this returns, so a second close returns only when all is
        // done.
        let mut slot = self.kept();
        let Some(kept) = slot.take() else {
            return;
        };
        if let Some(shutdowns) = self.shutdowns.get() {
            let running = shutdowns.running();
            if !running.is_empty() {
                tracing::warn!(
                    runners = %running.join(", "),
                    limit = ?self.limit,
                    "exec runners did not shut down in time and were left behind; what they \
                     started may still be running"
                );
            }
        }
        // After the shutdowns, because a shutdown may need a process that its
        // plugin started. Also when a shutdown never returned: a process that
        // it still starts is ended when it is reported.
        drop(kept);
    }
}

impl Default for EngineEnd {
    fn default() -> Self {
        Self {
            limit: SHUTDOWN_LIMIT,
            shutdowns: OnceLock::new(),
            kept: Mutex::new(Some(Kept::default())),
        }
    }
}

/// The shutdowns that were started, and the time they have.
struct Shutdowns {
    deadline: Instant,
    /// The runners whose shutdown has not returned.
    running: Mutex<Vec<String>>,
    /// This and `returned_async` are notified when the last shutdown returns.
    /// [`Self::wait_blocking`] waits on this one, [`Self::wait`] on the other.
    returned: Condvar,
    returned_async: tokio::sync::Notify,
}

impl Shutdowns {
    fn running(&self) -> std::sync::MutexGuard<'_, Vec<String>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn has_returned(&self, runner: &str) {
        let mut running = self.running();
        running.retain(|r| r != runner);
        if running.is_empty() {
            self.returned.notify_all();
            self.returned_async.notify_waiters();
        }
    }

    fn wait_blocking(&self) {
        let left = self.deadline.saturating_duration_since(Instant::now());
        // `EngineEnd::finish` reads from `running` whether it timed out.
        let _waited = self
            .returned
            .wait_timeout_while(self.running(), left, |running| !running.is_empty());
    }

    async fn wait(&self) {
        let mut returned = std::pin::pin!(self.returned_async.notified());
        // Listen before reading `running`, so that a return between the two is
        // not missed.
        returned.as_mut().enable();
        if self.running().is_empty() {
            return;
        }
        // `EngineEnd::finish` reads from `running` whether the deadline passed.
        let _elapsed = tokio::time::timeout_at(self.deadline.into(), returned).await;
    }
}

/// Reports one shutdown as returned when dropped, so a shutdown that panics is
/// reported too.
struct Returned {
    shutdowns: Arc<Shutdowns>,
    runner: String,
}

impl Drop for Returned {
    fn drop(&mut self) {
        self.shutdowns.has_returned(&self.runner);
    }
}

impl Engine {
    /// End this engine: shut its exec runners down, then drop what its plugins
    /// hold. Waits at most 10 seconds for all the runners together. A runner
    /// that is not done by then is left behind, and a warning names it.
    ///
    /// The processes of a native plugin are killed with the last engine that
    /// loaded its library. A hook of the plugin that was not closed counts as
    /// such an engine until it has handled its events. An engine keeps its hooks
    /// until it is dropped, so closing an engine whose request never ended
    /// leaves those processes to the engine's drop.
    ///
    /// The engine must run nothing afterwards: this does not shut down an
    /// environment that a runner starts later. Dropping the engine does the same
    /// as this and blocks the thread it is dropped on, unless its
    /// [`ending`](Self::ending) is kept. The engine ends once, whichever comes
    /// first, and a second call waits for the first.
    pub async fn close(&self) {
        self.end
            .close(&self.exec_runners, &self.credential_flights)
            .await;
    }

    /// This engine's end, which a caller can wait for without the engine. While
    /// it is kept, dropping the engine starts the runners' shutdowns and waits
    /// for nothing. The caller that keeps it must call [`EngineEnding::close`],
    /// or what a runner started may outlive heph.
    ///
    /// Take it after every plugin is registered: no exec runner can be added
    /// while it is kept.
    pub fn ending(&self) -> EngineEnding {
        EngineEnding {
            end: Arc::clone(&self.end),
            runners: Arc::clone(&self.exec_runners),
            flights: self.credential_flights.clone(),
        }
    }

    /// What `Drop` does: the whole end, or its start when an [`EngineEnding`]
    /// is kept for the rest.
    pub(crate) fn end_on_drop(&self) {
        // The count, not a flag: when an ending is dropped without being
        // closed, the engine has to wait again.
        if Arc::strong_count(&self.end) == 1 {
            self.end
                .close_blocking(&self.exec_runners, &self.credential_flights);
            return;
        }
        // The engine's fields are dropped next, and a runner's shutdown may
        // still need the mount.
        if let Some(kept) = self.end.kept().as_mut() {
            kept.fuse = Some(Arc::clone(&self.fuse));
        }
        self.end.start(&self.exec_runners, &self.credential_flights);
    }
}

/// An engine's end, for a caller that waits for it in the engine's place; see
/// [`Engine::ending`].
#[derive(Clone)]
pub struct EngineEnding {
    end: Arc<EngineEnd>,
    runners: Arc<RunnerRegistry>,
    flights: StdCancellationToken,
}

impl std::fmt::Debug for EngineEnding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EngineEnding")
            .field("shutting_down", &self.shutting_down())
            .finish_non_exhaustive()
    }
}

impl EngineEnding {
    /// Does what [`Engine::close`] does, also after the engine was dropped. The
    /// runners' time limit runs from the start of their shutdowns, so the time
    /// since the engine was dropped counts.
    pub async fn close(&self) {
        self.end.close(&self.runners, &self.flights).await;
    }

    /// [`Self::close`] for a caller that cannot await.
    pub fn close_blocking(&self) {
        self.end.close_blocking(&self.runners, &self.flights);
    }

    /// The exec runners whose shutdown has started and not returned, by name.
    pub fn shutting_down(&self) -> Vec<String> {
        let shutdowns = self.end.shutdowns.get();
        shutdowns.map_or_else(Vec::new, |s| s.running().clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use hexecrunner::SpecRewrite;
    use hexecrunner::registry::{ExecRunner, RunnerCtx};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;

    /// A runner whose shutdown is `on_shutdown`.
    struct Fake<F> {
        name: &'static str,
        on_shutdown: F,
    }

    #[async_trait::async_trait]
    impl<F: Fn() + Send + Sync> ExecRunner for Fake<F> {
        fn name(&self) -> &str {
            self.name
        }
        async fn prepare(
            &self,
            _ctx: &RunnerCtx<'_>,
            rewrite: SpecRewrite,
        ) -> anyhow::Result<SpecRewrite> {
            Ok(rewrite)
        }
        fn shutdown(&self) {
            (self.on_shutdown)();
        }
    }

    /// An engine and the directory it writes into, to drop after it.
    fn engine() -> (Engine, hcore::fsutil::TempDir) {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
        (engine, dir)
    }

    fn register(
        engine: &mut Engine,
        name: &'static str,
        on_shutdown: impl Fn() + Send + Sync + 'static,
    ) {
        engine
            .register_exec_runner(Arc::new(Fake { name, on_shutdown }))
            .expect("register");
    }

    fn set_limit(engine: &mut Engine, limit: Duration) {
        Arc::get_mut(&mut engine.end)
            .expect("no ending is kept")
            .limit = limit;
    }

    /// A shutdown that returns only once the returned sender is dropped.
    fn stuck() -> (mpsc::Sender<()>, impl Fn() + Send + Sync + 'static) {
        let (release, held) = mpsc::channel::<()>();
        let held = Mutex::new(held);
        (release, move || {
            let _released = held.lock().expect("lock").recv();
        })
    }

    /// Dropping an engine returns even when a runner's shutdown never does.
    /// Every other runner is still shut down, whatever the order.
    #[tokio::test]
    async fn a_shutdown_that_never_returns_costs_the_limit_and_no_other_runner_its_own() {
        let (mut engine, _dir) = engine();
        set_limit(&mut engine, Duration::from_millis(50));
        let (release, never) = stuck();
        register(&mut engine, "stuck", never);
        let (done, shut) = mpsc::channel();
        for name in ["a", "b", "c", "d"] {
            let done = done.clone();
            register(&mut engine, name, move || done.send(name).expect("send"));
        }
        drop(engine);
        let mut seen: Vec<_> = (0..4).map(|_| shut.recv().expect("a shutdown")).collect();
        seen.sort_unstable();
        assert_eq!(seen, ["a", "b", "c", "d"]);
        drop(release);
    }

    /// An awaited close returns too, on a runtime of one thread: no part of it
    /// blocks the runtime.
    #[tokio::test]
    async fn close_returns_although_a_shutdown_never_does() {
        let (mut engine, _dir) = engine();
        set_limit(&mut engine, Duration::from_millis(50));
        let (release, never) = stuck();
        register(&mut engine, "stuck", never);
        engine.close().await;
        // The shutdown was started, and the drop does not wait for it again.
        drop(engine);
        drop(release);
    }

    /// The engine waits for a slow shutdown, both when its close is awaited and
    /// when it is dropped.
    #[tokio::test]
    async fn close_waits_for_runners() {
        for awaited in [true, false] {
            let (mut engine, _dir) = engine();
            let (release, slow) = stuck();
            let (entered_tx, entered) = mpsc::channel();
            let done = Arc::new(AtomicBool::new(false));
            register(&mut engine, "slow", {
                let done = Arc::clone(&done);
                move || {
                    entered_tx.send(()).expect("send");
                    slow();
                    done.store(true, Ordering::SeqCst);
                }
            });
            let releaser = std::thread::spawn(move || {
                entered.recv().expect("the shutdown started");
                drop(release);
            });
            if awaited {
                engine.close().await;
            } else {
                drop(engine);
            }
            assert!(done.load(Ordering::SeqCst), "awaited: {awaited}");
            releaser.join().expect("join");
        }
    }

    /// However often an engine is closed, then dropped, each runner is shut
    /// down once, and a close that comes second returns after the shutdown.
    #[tokio::test]
    async fn each_runner_is_shut_down_once() {
        let (mut engine, _dir) = engine();
        let times = Arc::new(AtomicUsize::new(0));
        register(&mut engine, "counting", {
            let times = Arc::clone(&times);
            move || {
                times.fetch_add(1, Ordering::SeqCst);
            }
        });
        let engine = Arc::new(engine);
        let second = async {
            engine.close().await;
            assert_eq!(times.load(Ordering::SeqCst), 1);
        };
        tokio::join!(engine.close(), second);
        engine.close().await;
        drop(engine);
        assert_eq!(times.load(Ordering::SeqCst), 1);
    }

    /// A shutdown that panics ends nothing but itself, and is not waited for.
    #[tokio::test]
    async fn a_shutdown_that_panics_counts_as_returned() {
        let (mut engine, _dir) = engine();
        // Far more than the test may take: only the panic ends the wait.
        set_limit(&mut engine, Duration::from_secs(3600));
        register(&mut engine, "panicking", || panic!("on purpose"));
        engine.close().await;
        drop(engine);
    }

    /// Sends a message when it is dropped.
    struct Held(mpsc::Sender<&'static str>);

    impl Drop for Held {
        fn drop(&mut self) {
            self.0.send("let go").expect("send");
        }
    }

    /// What a plugin holds is dropped once, after the shutdowns, both when the
    /// close is awaited and when the engine is dropped.
    #[tokio::test]
    async fn what_a_plugin_holds_goes_after_the_shutdowns() {
        for awaited in [true, false] {
            let (mut engine, _dir) = engine();
            let (seen, order) = mpsc::channel();
            engine.end.hold(vec![Arc::new(Held(seen.clone()))]);
            register(&mut engine, "a", move || {
                seen.send("shut down").expect("send")
            });
            if awaited {
                engine.close().await;
                assert_eq!(order.try_iter().count(), 2, "gone when close returns");
                engine.close().await;
                drop(engine);
                assert_eq!(order.try_iter().count(), 0, "and only once");
            } else {
                drop(engine);
                let order: Vec<_> = order.try_iter().collect();
                assert_eq!(order, ["shut down", "let go"]);
            }
        }
    }

    /// Without this, the processes of a plugin whose shutdown never returns
    /// would outlive the engine.
    #[tokio::test]
    async fn what_a_plugin_holds_goes_although_a_shutdown_never_returns() {
        let (mut engine, _dir) = engine();
        set_limit(&mut engine, Duration::from_millis(50));
        let (release, never) = stuck();
        register(&mut engine, "stuck", never);
        let (seen, order) = mpsc::channel();
        engine.end.hold(vec![Arc::new(Held(seen))]);
        engine.close().await;
        assert_eq!(order.try_recv(), Ok("let go"));
        drop(release);
    }

    /// While its ending is kept, an engine's drop starts the shutdowns and
    /// waits for none. The ending waits for them, and then drops what the
    /// plugins hold and the sandbox mount.
    #[tokio::test]
    async fn a_dropped_engine_leaves_the_wait_to_its_ending() {
        let (mut engine, _dir) = engine();
        // Far more than the test takes: a drop that waited would only return
        // after it, with everything already dropped.
        set_limit(&mut engine, Duration::from_secs(60));
        let (release, slow) = stuck();
        let (seen, order) = mpsc::channel();
        let mount = Arc::downgrade(&engine.fuse);
        register(&mut engine, "slow", {
            let (seen, mount) = (seen.clone(), mount.clone());
            move || {
                seen.send("started").expect("send");
                slow();
                assert!(mount.upgrade().is_some(), "the mount is still there");
                seen.send("shut down").expect("send");
            }
        });
        engine.end.hold(vec![Arc::new(Held(seen))]);
        let ending = engine.ending();
        drop(engine);
        assert_eq!(order.recv(), Ok("started"), "without a close");
        assert!(order.try_recv().is_err(), "nothing was let go");
        assert_eq!(ending.shutting_down(), ["slow"]);

        let mut close = std::pin::pin!(ending.close());
        assert!(futures::poll!(close.as_mut()).is_pending());
        drop(release);
        close.await;
        let order: Vec<_> = order.try_iter().collect();
        assert_eq!(order, ["shut down", "let go"]);
        assert!(mount.upgrade().is_none(), "the mount went");
        assert!(ending.shutting_down().is_empty());
    }

    /// The limit runs from the drop: a close that comes once it has passed
    /// waits for nothing more, and leaves the stuck runner behind.
    #[tokio::test]
    async fn an_ending_does_not_get_the_limit_a_second_time() {
        let (mut engine, _dir) = engine();
        set_limit(&mut engine, Duration::from_secs(60));
        let (release, never) = stuck();
        register(&mut engine, "stuck", never);
        let ending = engine.ending();
        drop(engine);
        let deadline = |ending: &EngineEnding| ending.end.shutdowns.get().map(|s| s.deadline);
        let set_by_the_drop = deadline(&ending);
        assert!(set_by_the_drop.is_some());
        assert!(futures::poll!(std::pin::pin!(ending.close())).is_pending());
        assert_eq!(deadline(&ending), set_by_the_drop);
        drop(release);

        let (mut engine, _dir) = self::engine();
        set_limit(&mut engine, Duration::ZERO);
        let (release, never) = stuck();
        register(&mut engine, "stuck", never);
        let ending = engine.ending();
        drop(engine);
        ending.close().await;
        assert_eq!(ending.shutting_down(), ["stuck"], "left behind");
        drop(release);
    }

    /// When an ending is dropped without being closed, the engine's drop waits.
    /// An ending that is closed while the engine lives ends the engine.
    #[tokio::test]
    async fn an_engine_ends_once_with_or_without_its_ending() {
        let (mut engine, _dir) = engine();
        let (seen, order) = mpsc::channel();
        register(&mut engine, "a", move || {
            seen.send("shut down").expect("send");
        });
        drop(engine.ending());
        drop(engine);
        assert_eq!(order.try_iter().count(), 1, "waited for by the drop");

        let (mut engine, _dir) = self::engine();
        let (seen, order) = mpsc::channel();
        register(&mut engine, "a", move || {
            seen.send("shut down").expect("send");
        });
        let ending = engine.ending();
        ending.close().await;
        assert_eq!(order.try_iter().count(), 1);
        drop(engine);
        ending.close().await;
        assert_eq!(order.try_iter().count(), 0, "and only once");
    }

    /// Measures what ending an engine costs when there is nothing to end. It
    /// asserts nothing.
    ///
    /// `cargo test -p engine --lib engine_end::tests::cost -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "prints numbers for a human"]
    async fn cost_of_an_idle_end() {
        let mut inline = Vec::new();
        let mut close = Vec::new();
        let mut dropped = Vec::new();
        let mut awaited = Vec::new();
        for _ in 0..200 {
            let (engine, _dir) = engine();
            let t = Instant::now();
            for runner in engine.exec_runners.runners() {
                runner.shutdown();
            }
            inline.push(t.elapsed());
            let t = Instant::now();
            engine
                .end
                .close_blocking(&engine.exec_runners, &engine.credential_flights);
            close.push(t.elapsed());

            // As the CLI does it: the drop's part, then the wait.
            let (engine, _dir) = self::engine();
            let ending = engine.ending();
            let t = Instant::now();
            engine.end_on_drop();
            dropped.push(t.elapsed());
            let t = Instant::now();
            ending.close().await;
            awaited.push(t.elapsed());
        }
        for (what, mut took) in [
            ("in turn, inline", inline),
            ("close", close),
            ("drop with an ending", dropped),
            ("close of an ending", awaited),
        ] {
            took.sort_unstable();
            println!("{what}: median {:?}, p95 {:?}", took[100], took[190]);
        }
    }

    /// The credential commands are told to stop before any runner is, because
    /// such a command may run in a runner's session.
    #[tokio::test]
    async fn credential_flights_are_cancelled_before_the_runners_go() {
        let (mut engine, _dir) = engine();
        let flights = engine.credential_flights.clone();
        let (tx, cancelled) = mpsc::channel();
        register(&mut engine, "looking", move || {
            tx.send(flights.is_cancelled()).expect("send");
        });
        drop(engine);
        assert_eq!(cancelled.recv(), Ok(true));
    }
}
