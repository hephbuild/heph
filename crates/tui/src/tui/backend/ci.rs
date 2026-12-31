use tokio::sync::mpsc;

use crate::tui::app::{App, AppContext, CIAppView, PrintedQuery};
use crate::tui::log_sink::LogSink;
use crate::tui::session::{SessionSlot, TappedReceiver};
use hcore::shutdown::ShutdownTrigger;

pub async fn run<A: App + 'static>(
    app: A,
    sink: LogSink,
    shutdown: ShutdownTrigger,
    slot: Option<&SessionSlot>,
) -> anyhow::Result<A::Output> {
    // The app owns its non-TUI rendering too: the backend only drives the
    // event stream and hands each event to the view.
    let mut view = app.ci_view();
    let session = slot.and_then(|s| s.open(view.session_header(), false));
    // One line with the full id, so a user can paste it. It goes to stderr,
    // because stdout may be a command's document.
    // Not for a private session (`HEPH_NO_SESSION`): nothing can attach to it.
    if let Some(s) = &session
        && s.fresh
        && !s.private
    {
        sink.write_diagnostic(&format!(
            "heph: session {id} (heph session attach {id})\n",
            id = s.id
        ));
    }
    // After `open`, so the process's own session is never named as a holder.
    let holders = super::lock_holders(&app, slot);
    view.name_lock_holders(holders.clone());
    view.set_sink(sink.clone());
    view.begin();

    // The backend owns the build-event channel. The app gets the sender through
    // `AppContext`. The receiver stays here and also records into the session.
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let mut events: Option<TappedReceiver> = Some(TappedReceiver::new(
        event_rx,
        session.map(|s| s.tap),
        holders,
    ));
    // Shared with the app's request state, so that `run` can wait for background
    // work before it returns. After that, the runtime and the process end, and
    // would stop the sandbox cleaner thread in the middle of its work.
    let bg_pending = hcore::pending::Pending::new_counter();
    // At its end, the app asks which failures the view printed live. An arm of
    // the loop below answers.
    let (printed_tx, mut printed_rx) = mpsc::unbounded_channel::<PrintedQuery>();
    let ctx = AppContext::direct(
        sink,
        Some(event_tx),
        std::sync::Arc::clone(&bg_pending),
        printed_tx,
    );
    // The app runs on its own task, as on the interactive backend. If it shared a
    // task with the loop below, each synchronous part of the app would stop event
    // folding and the view's `stderr` writes until the app yields. Examples are a
    // filesystem walk, a Starlark evaluation and a cache-warm `result_addr` descent.
    //
    // The app therefore has the 2 MiB stack of a tokio worker, not the 8 MiB stack
    // of the main thread that `bootstrap::block_on` runs on. That is enough: the
    // request memoizers spawn a task for each level of the graph, so the stack
    // depth of one poll does not grow with the graph. The engine's
    // `deep_warm_chain_completes_on_a_2mib_stack` test holds this. The one inline
    // recursion, for transparent groups, polls under `GrowStack` and has its own
    // deep test.
    //
    // `Engine::drop` (SQLite flush, sandbox rmdir) runs on the worker that polled
    // the app to completion. It blocks on plain OS threads, never on the runtime,
    // so it blocks that worker but cannot deadlock.
    let mut app_handle = tokio::spawn(app.run(ctx));

    // Whether a stop had reached the run when the app ended. It is read at that
    // moment, so a signal during the background drain below does not mark a
    // finished build as stopped.
    let (stopped_before_finish, result) = loop {
        tokio::select! {
            // The loop folds events until the app task resolves. The drain after
            // the loop folds what the app queued before it finished.
            //
            // Later events do not reach the summary. They come from background
            // work that `bg_pending` counts: a remote-cache upload keeps a clone of
            // the sender and emits from its own task (`remote_cache.rs`). This is
            // deliberate: `view.finish()` prints once, before the background drain.
            // The interactive backend differs: it folds events during that drain.
            out = &mut app_handle => break (shutdown.fired(), match out {
                Ok(inner) => inner,
                // An app panic must unwind out of `run`, not become an ordinary
                // error: the panic hook and the exit code depend on the unwind.
                Err(join_err) if join_err.is_panic() => {
                    std::panic::resume_unwind(join_err.into_panic())
                }
                Err(join_err) => {
                    Err(anyhow::Error::new(join_err).context("joining the app task"))
                }
            }),
            maybe_evt = async {
                match events.as_mut() {
                    Some(r) => r.recv(|ev| view.apply(ev)).await,
                    None => std::future::pending().await,
                }
            } => {
                // Folded and recorded inside `recv`.
                if maybe_evt.is_none() {
                    // Every sender is dropped: stop polling, but still wait for
                    // the app.
                    events = None;
                }
            }
            // Fold everything queued first: an event sent before the query
            // is already in the channel, and the answer has to cover it.
            // `None` (the app's context is gone) disables the arm.
            Some(reply) = printed_rx.recv() => {
                if let Some(r) = events.as_mut() {
                    r.drain(|ev| view.apply(ev));
                }
                // The app stopped waiting: nothing to tell.
                drop(reply.send(view.failures_printed()));
            }
        }
    };

    // The app can finish before the loop has folded all its events. Fold the rest
    // here, so that the summary is accurate.
    if let Some(r) = events.as_mut() {
        r.drain(|ev| view.apply(ev));
    }

    // A signal (INT, TERM, HUP) that reached the run before it ended stopped
    // it: the summary says so.
    if stopped_before_finish {
        view.set_stopped();
    }
    view.finish();

    // Do not return before the background work is done. A process exit would stop
    // the sandbox cleaner thread in the middle of a removal. It would also abandon
    // remote-cache uploads, which a cold run exists to make. Each upload has its
    // own deadline, so this wait ends.
    drain_background(&bg_pending, events.as_mut()).await;

    result
}

/// Wait for `pending` to reach zero. The last decrement wakes the wait. A poll
/// would add up to one interval to the exit of every run with background work.
///
/// Report the outstanding count while waiting. There is no TUI here, so after the
/// summary a silent wait looks the same as a hang.
///
/// Background work, such as a remote-cache upload, can still emit events. They
/// are not folded, because the summary is already printed. They are recorded, so
/// that a session viewer sees the uploads finish.
async fn drain_background(
    pending: &hcore::pending::Pending,
    mut events: Option<&mut TappedReceiver>,
) {
    use std::sync::atomic::Ordering;
    let started = tokio::time::Instant::now();
    let mut next_report = started + DRAIN_REPORT_EVERY;
    let mut announced = false;
    loop {
        tokio::select! {
            () = pending.wait_drained() => break,
            // A `None` (every sender gone) fails the pattern and disables this
            // branch for the rest of the wait.
            Some(()) = async {
                match events.as_mut() {
                    Some(r) => r.recv_record_only().await,
                    None => std::future::pending().await,
                }
            } => {}
            () = tokio::time::sleep_until(next_report) => {
                next_report += DRAIN_REPORT_EVERY;
                tracing::info!(
                    pending = pending.load(Ordering::Acquire),
                    elapsed_secs = started.elapsed().as_secs(),
                    "waiting for background cache uploads, history trims and sandbox cleanup to finish",
                );
                announced = true;
            }
        }
    }
    if announced {
        tracing::info!(
            elapsed_secs = started.elapsed().as_secs(),
            "background work drained",
        );
    }
}

/// How often the drain reports what it still waits for. It is long enough that a
/// normal run reports nothing, and short enough that a slow drain does not look
/// like a hang.
const DRAIN_REPORT_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::TUIAppView;
    use async_trait::async_trait;
    use futures::FutureExt;
    use hcore::events::{BuildEvent, BuildEventKind, now_unix_ms};
    use ratatui::text::Line;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// How long `Behavior::BlockUntilFolded` waits for the fold. Only a regression
    /// takes this long: when the app has its own task, the fold takes microseconds.
    const FOLD_DEADLINE: Duration = Duration::from_secs(5);

    /// How long the background work of `Behavior::LeavesBackgroundWork` takes. It is
    /// long enough that a `run` that does not wait always returns first.
    const BG_WORK_DELAY: Duration = Duration::from_millis(150);

    /// The background work here finishes without a timer. Time is paused, so the
    /// clock does not move if the decrement wakes the drain. A poll would advance
    /// it by at least one interval.
    #[tokio::test(start_paused = true)]
    async fn drain_wakes_on_the_last_decrement_not_a_poll() {
        let pending = hcore::pending::Pending::new_counter();
        pending.fetch_add(1, Ordering::AcqRel);
        let bg = Arc::clone(&pending);
        let job = tokio::spawn(async move {
            for _ in 0..3 {
                tokio::task::yield_now().await;
            }
            bg.fetch_sub(1, Ordering::AcqRel);
        });
        let started = tokio::time::Instant::now();
        drain_background(&pending, None).await;
        assert_eq!(started.elapsed(), Duration::ZERO);
        job.await.expect("job");
    }

    /// A progress report does not end the drain: it waits until the count reaches
    /// zero.
    #[tokio::test(start_paused = true)]
    async fn drain_keeps_waiting_and_reporting_while_work_is_outstanding() {
        let pending = hcore::pending::Pending::new_counter();
        pending.fetch_add(1, Ordering::AcqRel);
        let bg = Arc::clone(&pending);
        let finish_at = DRAIN_REPORT_EVERY * 2 + Duration::from_millis(1);
        let job = tokio::spawn(async move {
            tokio::time::sleep(finish_at).await;
            bg.fetch_sub(1, Ordering::AcqRel);
        });
        let started = tokio::time::Instant::now();
        drain_background(&pending, None).await;
        assert_eq!(
            started.elapsed(),
            finish_at,
            "returned exactly at the decrement"
        );
        job.await.expect("job");
    }

    fn result_start(addr: &str) -> BuildEvent {
        BuildEvent {
            fetch: None,
            at_unix_ms: now_unix_ms(),
            kind: BuildEventKind::ResultStart {
                addr: addr.to_string(),
            },
        }
    }

    /// The CI backend never builds a TUI view; this exists only to satisfy the
    /// associated type.
    struct NoTuiView;

    impl TUIAppView for NoTuiView {
        fn apply(&mut self, _ev: &BuildEvent) {}
        fn rows(&self, _term_height: u16) -> u16 {
            0
        }
        fn render(&self, _spinner: &str, _now_ms: u64, _w: u16, _h: u16) -> Vec<Line<'static>> {
            Vec::new()
        }
    }

    /// Records what the backend folded, in the order it folded it. The counters
    /// are shared with the app so it can observe folding progress while running.
    #[derive(Clone, Default)]
    struct RecordingView {
        addrs: Arc<Mutex<Vec<String>>>,
        folded: Arc<AtomicUsize>,
        begun: Arc<AtomicUsize>,
        finished: Arc<AtomicUsize>,
        stopped: Arc<AtomicUsize>,
    }

    impl CIAppView for RecordingView {
        fn set_stopped(&mut self) {
            self.stopped.fetch_add(1, Ordering::SeqCst);
        }

        fn begin(&self) {
            self.begun.fetch_add(1, Ordering::SeqCst);
        }

        fn apply(&mut self, ev: &BuildEvent) {
            if let BuildEventKind::ResultStart { addr } = &ev.kind {
                self.addrs
                    .lock()
                    .expect("recording view poisoned")
                    .push(addr.clone());
            }
            self.folded.fetch_add(1, Ordering::SeqCst);
        }

        fn finish(&self) {
            self.finished.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Counts its drops. It stands for the state that the app owns, see
    /// `app_state_is_dropped_before_run_returns`.
    struct DropProbe(Arc<AtomicUsize>);

    impl Drop for DropProbe {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    enum Behavior {
        /// Emit `n` events back to back, then finish.
        Emit(usize),
        /// Emit `n` events, then fail. The failing-build path in CI mode.
        EmitThenFail(usize),
        /// Emit one event, then hold the thread synchronously until the backend
        /// has folded it. Resolves to whether the fold was observed.
        BlockUntilFolded,
        /// Register one unit of background work, which a detached task clears after
        /// a delay. It stands for a sandbox cleanup or a cache upload that
        /// outlives the app.
        LeavesBackgroundWork,
        /// Unwind out of the app task.
        Panic,
    }

    struct TestApp {
        view: RecordingView,
        behavior: Behavior,
        /// Dropped with the app's future, i.e. when the app task completes.
        probe: Option<DropProbe>,
    }

    impl TestApp {
        fn new(view: RecordingView, behavior: Behavior) -> Self {
            Self {
                view,
                behavior,
                probe: None,
            }
        }

        fn with_probe(mut self, probe: DropProbe) -> Self {
            self.probe = Some(probe);
            self
        }
    }

    #[async_trait]
    impl App for TestApp {
        type Output = bool;
        type TuiView = NoTuiView;
        type CiView = RecordingView;

        fn tui_view(&self) -> NoTuiView {
            NoTuiView
        }

        fn ci_view(&self) -> RecordingView {
            self.view.clone()
        }

        async fn run(self, ctx: AppContext) -> anyhow::Result<bool> {
            let tx = ctx
                .event_sender()
                .expect("the CI backend must plumb an event sender through AppContext");
            match self.behavior {
                Behavior::Emit(n) => {
                    for i in 0..n {
                        tx.send(result_start(&format!("//p:t{i}")))
                            .expect("backend must still hold the receiver");
                    }
                    Ok(true)
                }
                Behavior::BlockUntilFolded => {
                    tx.send(result_start("//p:probe"))
                        .expect("backend must still hold the receiver");
                    // Synchronous on purpose: a filesystem walk, a Starlark
                    // evaluation or a cache-warm `result_addr` descent also has no
                    // await point.
                    let deadline = Instant::now() + FOLD_DEADLINE;
                    while Instant::now() < deadline {
                        if self.view.folded.load(Ordering::SeqCst) > 0 {
                            return Ok(true);
                        }
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Ok(false)
                }
                Behavior::EmitThenFail(n) => {
                    for i in 0..n {
                        tx.send(result_start(&format!("//p:t{i}")))
                            .expect("backend must still hold the receiver");
                    }
                    Err(anyhow::anyhow!("build failed"))
                }
                Behavior::LeavesBackgroundWork => {
                    let bg = ctx.bg_pending();
                    bg.fetch_add(1, Ordering::AcqRel);
                    tokio::spawn(async move {
                        tokio::time::sleep(BG_WORK_DELAY).await;
                        bg.fetch_sub(1, Ordering::AcqRel);
                    });
                    Ok(true)
                }
                Behavior::Panic => panic!("app blew up"),
            }
        }
    }

    /// The app must not share a task with the fold loop. The backend has to fold
    /// events while the app holds its thread without yielding. On one shared task,
    /// nothing is folded until the app yields, and the app here waits for the fold
    /// until its deadline.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn folds_events_while_the_app_holds_its_thread() {
        let view = RecordingView::default();
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        let observed = run(
            TestApp::new(view.clone(), Behavior::BlockUntilFolded),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect("backend must return the app's output");

        assert!(
            observed,
            "the backend must fold events while the app is still running; \
             it saw none in {FOLD_DEADLINE:?}"
        );
        assert_eq!(
            view.addrs
                .lock()
                .expect("recording view poisoned")
                .as_slice(),
            ["//p:probe"]
        );
    }

    /// The app and the fold loop run at the same time, and no event may be lost or
    /// reordered. The drain after the loop folds what the loop did not reach before
    /// the app task resolved. `begin` and `finish` each run exactly once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn events_are_folded_in_order_and_none_are_lost() {
        const N: usize = 500;
        let view = RecordingView::default();
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        run(
            TestApp::new(view.clone(), Behavior::Emit(N)),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect("backend must return the app's output");

        let expected: Vec<String> = (0..N).map(|i| format!("//p:t{i}")).collect();
        assert_eq!(
            *view.addrs.lock().expect("recording view poisoned"),
            expected,
            "every event must be folded exactly once, in emission order"
        );
        assert_eq!(view.begun.load(Ordering::SeqCst), 1, "begin runs once");
        assert_eq!(view.finished.load(Ordering::SeqCst), 1, "finish runs once");
    }

    /// The app runs on its own task, so its panic arrives as a `JoinError`. The
    /// backend must raise it again, not return an ordinary `Err`: the panic hook
    /// and the exit code of the process depend on the unwind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn app_panic_unwinds_out_of_the_backend() {
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        let outcome = std::panic::AssertUnwindSafe(run(
            TestApp::new(RecordingView::default(), Behavior::Panic),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        ))
        .catch_unwind()
        .await;

        let payload = outcome
            .err()
            .expect("an app panic must unwind out of the backend, not become an error");
        // The original payload has to survive, because the panic hook renders it.
        // A new panic with another message would pass an `is_err` check and lose it.
        let message = payload
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .expect("panic payload must still be the app's");
        assert!(
            message.contains("app blew up"),
            "the app's own panic payload must be re-raised verbatim, got {message:?}"
        );
    }

    /// When a build fails, `run` returns the error, but only after it has folded
    /// the events emitted before the failure and printed the summary.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn app_failure_still_folds_events_and_prints_the_summary() {
        let view = RecordingView::default();
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        let err = run(
            TestApp::new(view.clone(), Behavior::EmitThenFail(3)),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect_err("the app's error must reach the caller");

        assert!(err.to_string().contains("build failed"), "got {err:?}");
        assert_eq!(
            *view.addrs.lock().expect("recording view poisoned"),
            ["//p:t0", "//p:t1", "//p:t2"],
            "events emitted before the failure must still be folded"
        );
        assert_eq!(
            view.finished.load(Ordering::SeqCst),
            1,
            "the summary must be printed on a failed run, not skipped"
        );
        assert_eq!(
            view.stopped.load(Ordering::SeqCst),
            0,
            "a failure nobody stopped is not a stop"
        );
    }

    /// A signal that reached the run before it ended makes the summary say
    /// "stopped".
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_signal_before_the_end_marks_the_summary_stopped() {
        let view = RecordingView::default();
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        shutdown.trigger();
        run(
            TestApp::new(view.clone(), Behavior::Emit(1)),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect("backend must return the app's output");

        assert_eq!(view.stopped.load(Ordering::SeqCst), 1);
        assert_eq!(view.finished.load(Ordering::SeqCst), 1);
    }

    /// `run` must not return while background work is outstanding. The process
    /// exits after it, which would stop the sandbox cleaner thread in the middle of
    /// a removal and abandon cache uploads.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn run_waits_for_background_work_to_drain() {
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        let started = Instant::now();
        run(
            TestApp::new(RecordingView::default(), Behavior::LeavesBackgroundWork),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect("backend must return the app's output");

        assert!(
            started.elapsed() >= BG_WORK_DELAY,
            "run returned after {:?}, before the {BG_WORK_DELAY:?} of background work drained",
            started.elapsed()
        );
    }

    /// `bootstrap::block_on` relies on the app's state being dropped before `run`
    /// returns. In a real run that state is the last `Arc<Engine>`, whose `Drop`
    /// flushes SQLite and starts the FUSE unmount. The order comes from tokio,
    /// which drops the future of a task before it wakes the `JoinHandle`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn app_state_is_dropped_before_run_returns() {
        let drops = Arc::new(AtomicUsize::new(0));
        let (shutdown, _shutdown_rx) = ShutdownTrigger::new();
        run(
            TestApp::new(RecordingView::default(), Behavior::Emit(2))
                .with_probe(DropProbe(Arc::clone(&drops))),
            LogSink::new_direct_with(Default::default()),
            shutdown,
            None,
        )
        .await
        .expect("backend must return the app's output");

        assert_eq!(
            drops.load(Ordering::SeqCst),
            1,
            "the app's owned state must be dropped by the time run returns"
        );
    }
}
