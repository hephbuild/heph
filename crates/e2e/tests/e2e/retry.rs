#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Engine-level retry end to end (engine-retry I2, I4–I7): a BUILD file
//! declares `retry` on a target whose driver, `engine::fault_driver`, fails
//! on demand run by run, and the engine decides from the driver's typed mark
//! whether to run it again. What each test proves is in the spec's Tests
//! table; the lock, pool, scratch, reclaim, credential and runner tests are
//! in `retry_locks.rs`.
//!
//! Outcomes are read typed, off `//p:t`'s `ResultEnd.retry` (D13), which a
//! failure's `FailureRecord.retry` must match: the outcome name, the
//! attempt counts and each attempt's kind, detail and backoff. Alongside,
//! what they do: the driver's run count, the timing, the record's
//! `timed_out`, and the `retry = True` hint only `no_policy` gets. A
//! cancelled run's state is read off its error's chain.

use hcore::failure::{AttemptData, RetryData};
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::execute_retry::{RetryOutcome, RetryState};
use heph::engine::fault_driver::{DriverFaults, Fault, FaultDriver};
use heph::engine::{
    Config, Engine, InteractiveInner, InteractiveWrapper, OutputMatcher, ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hplugin::error::{Retryable, RetryableKind, TargetFailure};
use hplugin::provider::{RetryBackoff, RetrySpec};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Three retries, back to back. A backoff takes whole seconds or zero.
const FAST: &str = r#"{"max_retries": 3, "backoff": {"initial": 0, "max": 0}}"#;

/// A backoff no test waits out: whatever ends it early is a stop.
const SLOW: &str = r#"{"max_retries": 3, "backoff": {"initial": 60, "max": 60}}"#;

/// The bound on anything that could hang.
const BOUND: Duration = Duration::from_secs(60);

/// A workspace over one package, `p`, and an engine with the buildfile
/// provider, the `bash` driver and a [`FaultDriver`] named `fault`.
struct Ws {
    engine: Arc<Engine>,
    faults: Arc<DriverFaults>,
    // Last: the engine's sandboxes and cache live under it.
    dir: hcore::fsutil::TempDir,
}

impl Ws {
    fn new(build: &str, faults: DriverFaults) -> anyhow::Result<Self> {
        Self::with(build, faults, |_| {})
    }

    /// [`new`](Self::new), with `setup` adjusting the engine before it is
    /// shared (a shorter timeout grace, another driver).
    fn with(
        build: &str,
        faults: DriverFaults,
        setup: impl FnOnce(&mut Engine),
    ) -> anyhow::Result<Self> {
        Self::configured(build, faults, |_| {}, setup)
    }

    /// [`with`](Self::with), with `config` adjusting the engine's
    /// configuration first (`--keep-failed-sandboxes`, the pools).
    fn configured(
        build: &str,
        faults: DriverFaults,
        config: impl FnOnce(&mut Config),
        setup: impl FnOnce(&mut Engine),
    ) -> anyhow::Result<Self> {
        let dir = hcore::fsutil::tempdir()?;
        let pkg = dir.path().join("p");
        std::fs::create_dir_all(&pkg)?;
        std::fs::write(pkg.join("BUILD"), build)?;
        let faults = Arc::new(faults);
        let engine = engine(dir.path(), &faults, config, setup)?;
        Ok(Self {
            engine,
            faults,
            dir,
        })
    }

    fn path(&self, rel: &str) -> std::path::PathBuf {
        self.dir.path().join(rel)
    }

    async fn run(&self, addr: &str) -> Run {
        self.run_with(addr, &ResultOptions::default()).await
    }

    async fn run_with(&self, addr: &str, opts: &ResultOptions) -> Run {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        // Fail-fast, as `new_state`.
        let rs = self.engine.new_state_with_events(true, Some(tx));
        let res = tokio::time::timeout(
            BOUND,
            Arc::clone(&self.engine).result_addr(
                Arc::clone(&rs),
                &parse_addr(addr).expect("addr"),
                OutputMatcher::All,
                opts,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{addr} did not finish within {BOUND:?}"));
        let failures = rs.take_failures();
        crate::common::drain(rs).await;
        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        Run {
            res: res.map(|r| crate::common::artifact_string(&r).trim().to_string()),
            failures,
            events,
        }
    }

    /// Run `//p:t`, cancelling its request once `when` resolves. Returns
    /// the run and how long it took to end after the cancel.
    async fn run_cancelled_at(&self, when: impl Future<Output = ()>) -> (Run, Duration) {
        let rs = self.engine.new_state();
        let addr = parse_addr("//p:t").expect("addr");
        let opts = ResultOptions::default();
        let run =
            Arc::clone(&self.engine).result_addr(Arc::clone(&rs), &addr, OutputMatcher::All, &opts);
        let cancel = async {
            when.await;
            rs.ctoken().cancel();
            Instant::now()
        };
        let (res, cancelled_at) = tokio::time::timeout(BOUND, alongside(run, cancel))
            .await
            .expect("a cancel ends the run");
        let run = Run {
            res: res.map(|_| String::new()),
            failures: rs.take_failures(),
            events: Vec::new(),
        };
        let Some(cancelled_at) = cancelled_at else {
            panic!("the run ended before the cancel: {:?}", run.res);
        };
        (run, cancelled_at.elapsed())
    }
}

/// Drive `build` and `then` together until `build` ends, and return its
/// result and `then`'s, if it got that far. `then` waits on what `build`
/// does (a run starting): a build that fails before that ends this at once,
/// with its error, rather than leaving `then` to wait forever.
async fn alongside<R, T>(
    build: impl Future<Output = R>,
    then: impl Future<Output = T>,
) -> (R, Option<T>) {
    tokio::pin!(build, then);
    let mut done = None;
    loop {
        tokio::select! {
            r = &mut build => return (r, done),
            t = &mut then, if done.is_none() => done = Some(t),
        }
    }
}

fn engine(
    root: &Path,
    faults: &Arc<DriverFaults>,
    config: impl FnOnce(&mut Config),
    setup: impl FnOnce(&mut Engine),
) -> anyhow::Result<Arc<Engine>> {
    let mut cfg = Config::for_tests(root.to_path_buf());
    config(&mut cfg);
    let mut e = Engine::new(cfg)?;
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    let faults = Arc::clone(faults);
    e.register_managed_driver(move |_| Box::new(FaultDriver::new(Arc::clone(&faults))))?;
    setup(&mut e);
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

/// One request's end: the engine's error as it returned it (not folded, so
/// its chain can be read) and the failures it recorded.
struct Run {
    res: anyhow::Result<String>,
    failures: Vec<Arc<TargetFailure>>,
    /// The request's events; empty for a cancelled run.
    events: Vec<BuildEvent>,
}

/// `addr`'s one `ResultEnd.retry` in `events`; a failure recorded for it
/// carries the same on its record.
pub(crate) fn retry_of(
    events: &[BuildEvent],
    failures: &[Arc<TargetFailure>],
    addr: &str,
) -> Option<RetryData> {
    let ends: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ResultEnd { addr: a, retry, .. } if a.format() == addr => {
                Some(retry.as_deref().cloned())
            }
            _ => None,
        })
        .collect();
    let [end] = ends.as_slice() else {
        panic!("one ResultEnd for {addr}, got {}", ends.len());
    };
    for f in failures.iter().filter(|f| f.addr.format() == addr) {
        assert_eq!(
            f.record.retry.as_ref(),
            end.as_ref(),
            "the record's retry is the ResultEnd's"
        );
    }
    end.clone()
}

/// Build `addr` on `engine`: its result, and its `ResultEnd.retry`.
pub(crate) async fn run_retry(
    engine: &Arc<Engine>,
    addr: &str,
) -> (
    anyhow::Result<Arc<heph::engine::EResult>>,
    Option<RetryData>,
) {
    let m = heph::htmatcher::Matcher::Addr(parse_addr(addr).expect("addr"));
    let (res, events) = tokio::time::timeout(BOUND, crate::common::run_drain_events(engine, &m))
        .await
        .unwrap_or_else(|_| panic!("{addr} did not finish within {BOUND:?}"));
    let retry = retry_of(&events, &[], addr);
    let res = res.and_then(|mut batch| match batch.errors.pop() {
        Some((_, e)) => Err(e),
        None => batch
            .ok
            .pop()
            .ok_or_else(|| anyhow::anyhow!("{addr}: no result")),
    });
    (res, retry)
}

/// Each attempt's kind and detail, oldest first.
pub(crate) fn kinds(data: &RetryData) -> Vec<(Option<&str>, &str)> {
    data.attempts_detail
        .iter()
        .map(|a: &AttemptData| (a.kind.as_deref(), a.detail.as_str()))
        .collect()
}

impl Run {
    /// `//p:t`'s retry data, which must be there.
    fn retried(&self) -> RetryData {
        retry_of(&self.events, &self.failures, "//p:t").expect("//p:t carries retry data")
    }

    /// `//p:t`'s retry data, if any.
    fn retry_data(&self) -> Option<RetryData> {
        retry_of(&self.events, &self.failures, "//p:t")
    }

    fn output(self) -> String {
        match self.res {
            Ok(out) => out,
            Err(e) => panic!("must pass: {e:#}"),
        }
    }

    fn err(&self) -> &anyhow::Error {
        match &self.res {
            Ok(out) => panic!("must fail, passed with {out:?}"),
            Err(e) => e,
        }
    }

    /// What retrying did, off a cancelled run's chain. A failure's error is
    /// its `TargetFailure`, which keeps no chain (D7b): its retry state
    /// reaches the caller through the record ([`Self::retried`]).
    fn retry(&self) -> Option<&RetryState> {
        hcore::hmemoizer::downcast_chain_ref::<RetryState>(self.err())
    }

    fn outcome(&self) -> Option<RetryOutcome> {
        self.retry().and_then(|r| r.outcome)
    }

    /// Whether `//p:t`'s failure carries the hint that `retry = True` turns
    /// retrying on: the one trace of the retry state a final failure has
    /// today, given only for `no_policy`.
    fn says_retry_true(&self) -> bool {
        self.failures
            .iter()
            .filter(|f| f.addr.format() == "//p:t")
            .flat_map(|f| &f.record.diagnostic.hints)
            .any(|h| h.text.contains("`retry = True`"))
    }

    /// The one failure recorded for `//p:t`.
    fn failure(&self) -> &TargetFailure {
        let mine: Vec<_> = self
            .failures
            .iter()
            .filter(|f| f.addr.format() == "//p:t")
            .collect();
        let [f] = mine.as_slice() else {
            panic!("one failure of //p:t, got {}", mine.len());
        };
        f
    }
}

/// `//p:t` on the fault driver: `run` with `retry` (`""` for none) and the
/// extra attributes in `more`.
fn target(run: &str, retry: &str, more: &str) -> String {
    let retry = if retry.is_empty() {
        String::new()
    } else {
        format!("retry = {retry},")
    };
    format!(
        r#"
target(
    name = "t",
    driver = "fault",
    run = "{run}",
    out = "out.txt",
    {retry}
    {more}
)
"#
    )
}

/// A target that writes its output and exits 0: whatever fails it is the
/// fault driver's plan.
fn ok_target(retry: &str) -> String {
    target("echo ok > $OUT", retry, "")
}

fn retryable(kind: RetryableKind) -> Fault {
    Fault::Retryable(kind)
}

fn transport() -> Fault {
    retryable(RetryableKind::Transport)
}

/// A retryable failure, twice, then a pass: the target passes, on its third
/// attempt, and the passing attempt's output is the one it returns.
#[tokio::test]
async fn passes_on_a_later_attempt() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(FAST),
        DriverFaults::new().plan([transport(), retryable(RetryableKind::HttpStatus)]),
    )?;
    let run = ws.run("//p:t").await;
    let data = run.retried();
    assert_eq!(run.output(), "ok");
    assert_eq!(ws.faults.runs(), 3, "two retries, then the pass");
    assert_eq!(data.outcome, "passed_after_retry");
    assert_eq!((data.attempts, data.max_attempts), (3, 4));
    assert_eq!(
        kinds(&data),
        [
            (Some("transport"), "injected"),
            (Some("http_status"), "injected"),
            (None, ""),
        ]
    );
    assert!(
        data.attempts_detail.iter().all(|a| a.backoff_ms == 0),
        "a zero backoff: {data:?}"
    );
    Ok(())
}

/// A `cache = False` target that passes on its second attempt is not cached
/// by the retry: a new request runs it again. The same target with the
/// cache on is served from it, so the rerun's run is the cache setting's.
#[tokio::test]
async fn uncached_passes_after_retry_and_runs_again() -> anyhow::Result<()> {
    let ws = Ws::new(
        &target("echo ok > $OUT", FAST, "cache = False,"),
        DriverFaults::new().plan([transport()]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(run.retried().outcome, "passed_after_retry");
    assert_eq!(run.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "one retry, then the pass");
    let rerun = ws.run("//p:t").await;
    assert_eq!(rerun.retry_data(), None, "the rerun passes first time");
    assert_eq!(rerun.output(), "ok");
    assert_eq!(
        ws.faults.runs(),
        3,
        "nothing cached: the new request runs it"
    );

    let ws = Ws::new(&ok_target(FAST), DriverFaults::new().plan([transport()]))?;
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "cached: the new request reads it");
    Ok(())
}

/// A failure the driver did not mark is final however many retries the
/// target allows: one run. Once a failure was retryable, a later unmarked
/// one ends it (`not_retryable`).
#[tokio::test]
async fn a_final_failure_runs_once() -> anyhow::Result<()> {
    let ws = Ws::new(&ok_target(FAST), DriverFaults::new().plan([Fault::Plain]))?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 1, "{:#}", run.err());
    assert!(!run.says_retry_true(), "not retryable: nothing to turn on");
    assert_eq!(run.retry_data(), None, "never retryable: nothing to say");

    let ws = Ws::new(
        &ok_target(FAST),
        DriverFaults::new().plan([transport(), Fault::Plain, transport()]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 2, "the unmarked failure ends it");
    assert!(!run.says_retry_true());
    let data = run.retried();
    assert_eq!(data.outcome, "not_retryable");
    assert_eq!((data.attempts, data.max_attempts), (2, 4));
    assert_eq!(kinds(&data), [(Some("transport"), "injected"), (None, "")]);
    Ok(())
}

/// Retryable, but nothing declares a policy: one run, as today, and the
/// failure says how to turn retrying on.
#[tokio::test]
async fn retryable_without_policy_says_how() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(""),
        DriverFaults::new().plan([retryable(RetryableKind::HttpStatus), Fault::Pass]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 1, "no policy, no retry");
    let data = run.retried();
    assert_eq!(data.outcome, "no_policy");
    assert_eq!((data.attempts, data.max_attempts), (1, 1));
    assert_eq!(kinds(&data), [(Some("http_status"), "injected")]);
    let hints: Vec<_> = run
        .failure()
        .record
        .diagnostic
        .hints
        .iter()
        .map(|h| h.text.as_str())
        .collect();
    assert!(
        hints
            .iter()
            .any(|h| h.contains("`retry = True`") && h.contains("http_status: injected")),
        "the failure names `retry = True`, and why it was retryable: {hints:?}"
    );
    Ok(())
}

/// The driver's advertised default applies to a target that says nothing,
/// and `retry = False` or `{"enabled": False}` turns it off (`disabled`).
#[tokio::test]
async fn driver_default_and_opt_out() -> anyhow::Result<()> {
    let default = || {
        DriverFaults::new()
            .plan([transport(), Fault::Pass])
            .retry_default(RetrySpec {
                enabled: None,
                max_retries: Some(2),
                backoff: RetryBackoff {
                    initial_ms: Some(10),
                    max_ms: Some(20),
                    multiplier: None,
                },
            })
    };

    let ws = Ws::new(&ok_target(""), default())?;
    let run = ws.run("//p:t").await;
    let data = run.retried();
    assert_eq!(run.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "the driver's default retried it");
    assert_eq!(data.outcome, "passed_after_retry");
    assert_eq!(
        (data.attempts, data.max_attempts),
        (2, 3),
        "the driver's max_retries"
    );

    for off in ["False", r#"{"enabled": False}"#] {
        let ws = Ws::new(&ok_target(off), default())?;
        let run = ws.run("//p:t").await;
        assert_eq!(ws.faults.runs(), 1, "retry = {off}: {:#}", run.err());
        // `disabled`, not `no_policy`: retrying was turned off, so the
        // failure does not suggest turning it on.
        assert!(!run.says_retry_true(), "retry = {off}");
        let data = run.retried();
        assert_eq!(data.outcome, "disabled", "retry = {off}");
        assert_eq!(data.attempts, 1, "retry = {off}");
    }
    Ok(())
}

/// Every attempt failing retryably: `max_retries` 2 is three attempts, a
/// backoff between each (jittered to at least half of its 1s), then
/// `exhausted`, every attempt recorded with why it was retryable and the
/// backoff after it.
#[tokio::test]
async fn gives_up_after_max_retries() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(r#"{"max_retries": 2, "backoff": {"initial": 1, "max": 1}}"#),
        DriverFaults::new().plan([transport(), transport(), transport(), Fault::Pass]),
    )?;
    let started = Instant::now();
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 3, "{:#}", run.err());
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "two backoffs of at least 500ms: {:?}",
        started.elapsed()
    );
    assert!(!run.says_retry_true(), "exhausted, not `no_policy`");
    let data = run.retried();
    assert_eq!(data.outcome, "exhausted");
    assert_eq!((data.attempts, data.max_attempts), (3, 3));
    assert_eq!(kinds(&data), [(Some("transport"), "injected"); 3]);
    let backoffs: Vec<u64> = data.attempts_detail.iter().map(|a| a.backoff_ms).collect();
    assert!(
        // As waited: a timer may run a little late.
        matches!(backoffs.as_slice(), [a, b, 0] if (500..2_000).contains(a) && (500..2_000).contains(b)),
        "a jittered 1s wait after each but the last: {backoffs:?}"
    );
    let text = crate::common::failure_text(run.failure());
    assert!(
        text.contains("a retryable failure, injected by the fault driver"),
        "the last attempt's own failure: {text}"
    );
    Ok(())
}

/// A failed attempt leaves a file in its sandbox; no later attempt finds it.
#[tokio::test]
async fn attempt_sees_a_clean_sandbox() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(FAST),
        DriverFaults::new()
            .plan([transport(), transport()])
            .leave_file("left-by-an-attempt"),
    )?;
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 3);
    assert_eq!(
        ws.faults.leftovers(),
        [false, false, false],
        "every attempt starts in a clean sandbox"
    );
    Ok(())
}

/// An `in_place` target that fails retryably writes nothing back and fills
/// no failure slot; held at the start of its second attempt, the tree and
/// the slot are as they were. The final failure writes back, and fills the
/// slot, once.
#[tokio::test]
async fn side_effects_only_on_final_failure() -> anyhow::Result<()> {
    let ws = Ws::new(
        &format!(
            r#"
target(
    name = "t",
    driver = "fault",
    deps = [file("src.txt")],
    out = "src.txt",
    codegen = "in_place",
    run = "up=$(tr a-z A-Z < src.txt); printf '%s' \"$up\" > $OUT; exit 1",
    retry = {FAST},
)
"#
        ),
        DriverFaults::new()
            .plan([retryable(RetryableKind::LogMatch), Fault::Plain])
            .gate([2]),
    )?;
    let src = ws.path("p/src.txt");
    std::fs::write(&src, "hello")?;

    let run = ws.run("//p:t");
    let held = async {
        ws.faults.started(2).await;
        assert_eq!(
            std::fs::read_to_string(&src).expect("read src"),
            "hello",
            "a retried attempt writes nothing back"
        );
        assert!(
            !crate::failure_slot::slot_exists(&ws.engine, "//p:t"),
            "a retried attempt fills no failure slot"
        );
        ws.faults.open(1);
    };
    let (run, held) = alongside(run, held).await;
    assert!(held.is_some(), "attempt 2 never started: {:?}", run.res);
    assert_eq!(ws.faults.runs(), 2, "{:#}", run.err());
    assert_eq!(
        std::fs::read_to_string(&src)?,
        "HELLO",
        "the final failure writes back"
    );
    assert!(
        crate::failure_slot::slot_exists(&ws.engine, "//p:t"),
        "the final failure fills the slot"
    );
    assert!(
        run.failure().fixes.is_some(),
        "the final failure reports its fixes"
    );
    Ok(())
}

/// Wait until `//p:t`'s first attempt has failed and its sandbox is
/// reclaimed: the execute is then releasing what it holds, or in its
/// backoff.
async fn first_attempt_reclaimed(ws: &Ws) {
    ws.faults.started(1).await;
    let sandbox = crate::failure_slot::sandbox_dir(&ws.engine, "p", "t");
    crate::failure_slot::removed(&sandbox).await;
    // Past the reclaim, the releases are quick; a stop that lands before the
    // backoff begins is heard at its start.
    tokio::time::sleep(Duration::from_millis(100)).await;
}

/// A cancel during the backoff ends the execute at once as cancelled, not
/// as the last attempt's failure, and runs no further attempt.
#[tokio::test]
async fn cancel_during_backoff() -> anyhow::Result<()> {
    let ws = Ws::new(&ok_target(SLOW), DriverFaults::new().plan([transport()]))?;
    let (run, ended) = ws.run_cancelled_at(first_attempt_reclaimed(&ws)).await;
    assert!(
        hplugin::error::is_cancelled(run.err()),
        "cancelled, not the last failure: {:#}",
        run.err()
    );
    assert!(ended < Duration::from_secs(10), "promptly: {ended:?}");
    assert_eq!(ws.faults.runs(), 1, "no attempt after the cancel");
    assert_eq!(run.outcome(), Some(RetryOutcome::Cancelled));
    Ok(())
}

/// `--fail-fast`: a sibling failing during the backoff stops the retrier,
/// promptly and without another attempt. The retrier is recorded as nothing
/// but stopped, and its revision is free for the next request at once.
#[tokio::test]
async fn fail_fast_during_backoff() -> anyhow::Result<()> {
    let bad = Arc::new(
        DriverFaults::new()
            .named("bad")
            .plan([Fault::Plain])
            .gate([1]),
    );
    let ws = Ws::with(
        &format!(
            r#"
target(name = "t", driver = "fault", run = "echo ok > $OUT", out = "out.txt", retry = {SLOW})
target(name = "bad", driver = "bad", run = "echo ok > $OUT", out = "out.txt")
target(name = "top", driver = "bash", deps = ["//p:t", "//p:bad"], run = "echo top > $OUT", out = "out.txt")
"#
        ),
        DriverFaults::new().plan([transport()]),
        |e| {
            let bad = Arc::clone(&bad);
            e.register_managed_driver(move |_| Box::new(FaultDriver::new(Arc::clone(&bad))))
                .expect("register bad");
        },
    )?;
    let top = ws.run("//p:top");
    let fail = async {
        first_attempt_reclaimed(&ws).await;
        bad.started(1).await;
        bad.open(1);
        Instant::now()
    };
    let (run, failed_at) = alongside(top, fail).await;
    let Some(failed_at) = failed_at else {
        panic!("the build ended before bad failed: {:?}", run.res);
    };
    let ended = failed_at.elapsed();
    assert!(run.res.is_err(), "bad failed the request");
    assert!(ended < Duration::from_secs(10), "promptly: {ended:?}");
    assert_eq!(ws.faults.runs(), 1, "no attempt after the stop");
    for f in run.failures.iter().filter(|f| f.addr.format() == "//p:t") {
        assert!(
            f.record.cancelled,
            "the retrier only stopped: {:?}",
            f.record
        );
    }
    // Nothing of the stopped execute is left holding its revision: a new
    // request runs it (the plan's next run passes) well inside the backoff.
    let started = Instant::now();
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the stopped retrier held its revision: {:?}",
        started.elapsed()
    );
    assert_eq!(ws.faults.runs(), 2);
    Ok(())
}

/// A cancel during an attempt whose error the driver also marked retryable:
/// the stop wins, and the mark is ignored.
#[tokio::test]
async fn cancel_during_attempt_with_retryable_error() -> anyhow::Result<()> {
    let ws = Ws::new(
        &target("sleep 30; echo ok > $OUT", FAST, ""),
        DriverFaults::new().plan([retryable(RetryableKind::LogMatch), Fault::Pass]),
    )?;
    let (run, ended) = ws
        .run_cancelled_at(async {
            ws.faults.started(1).await;
            // Into the `sleep`, so the run's own error is the one marked.
            tokio::time::sleep(Duration::from_millis(300)).await;
        })
        .await;
    assert!(hplugin::error::is_cancelled(run.err()), "{:#}", run.err());
    assert!(ended < Duration::from_secs(20), "promptly: {ended:?}");
    assert_eq!(ws.faults.runs(), 1, "a cancelled attempt is never retried");
    Ok(())
}

/// An attempt that runs past its timeout, and returns within its grace, is
/// retried: the engine marks it `timeout` itself.
#[tokio::test]
async fn timeout_attempt_is_retried() -> anyhow::Result<()> {
    let ws = Ws::new(
        &target("echo ok > $OUT", FAST, r#"timeout = "1s","#),
        DriverFaults::new().plan([Fault::Hang, Fault::Pass]),
    )?;
    let run = ws.run("//p:t").await;
    let data = run.retried();
    assert_eq!(run.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "the timed-out attempt was run again");
    assert_eq!(data.outcome, "passed_after_retry");
    assert_eq!(kinds(&data), [(Some("timeout"), "1s"), (None, "")]);
    Ok(())
}

/// An attempt abandoned after its timeout's grace may still be running: it
/// is never retried. First on its own, then after a timed-out attempt that
/// was retried.
#[tokio::test]
async fn timeout_abandoned_is_not_retried() -> anyhow::Result<()> {
    let build = target("echo ok > $OUT", FAST, r#"timeout = "1s","#);
    let grace = |e: &mut Engine| e.set_timeout_grace(Duration::from_millis(200));
    let abandoned = |run: &Run| {
        assert!(
            run.failure()
                .record
                .timed_out
                .as_ref()
                .is_some_and(|t| t.abandoned),
            "{:#}",
            run.err()
        );
    };

    let ws = Ws::with(&build, DriverFaults::new().plan([Fault::Deaf]), grace)?;
    let run = ws.run("//p:t").await;
    abandoned(&run);
    assert_eq!(ws.faults.runs(), 1, "an abandoned attempt is never retried");
    // It would have been retryable, so the policy is resolved and the
    // record says which attempt of how many was abandoned.
    let data = run.retried();
    assert_eq!(data.outcome, "abandoned");
    assert_eq!((data.attempts, data.max_attempts), (1, 4));
    assert_eq!(kinds(&data), [(None, "")]);

    let ws = Ws::with(
        &build,
        DriverFaults::new().plan([Fault::Hang, Fault::Deaf, Fault::Pass]),
        grace,
    )?;
    let run = ws.run("//p:t").await;
    abandoned(&run);
    assert_eq!(ws.faults.runs(), 2, "retried once, then abandoned");
    let data = run.retried();
    assert_eq!(data.outcome, "abandoned");
    assert_eq!((data.attempts, data.max_attempts), (2, 4));
    assert_eq!(
        data.attempts_detail.first().and_then(|a| a.kind.as_deref()),
        Some("timeout")
    );
    Ok(())
}

/// Each attempt gets its own clock: two attempts that each take most of the
/// timeout pass, though together they run past it.
#[tokio::test]
async fn timeout_fresh_clock_per_attempt() -> anyhow::Result<()> {
    let ws = Ws::new(
        &target("sleep 2.5; echo ok > $OUT", FAST, r#"timeout = "4s","#),
        DriverFaults::new().plan([transport(), Fault::Pass]),
    )?;
    let started = Instant::now();
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 2);
    assert!(
        started.elapsed() > Duration::from_secs(4),
        "the attempts together ran past one timeout: {:?}",
        started.elapsed()
    );
    Ok(())
}

/// A timed-out attempt retried, then a final attempt that fails for another
/// reason: the target did not time out, by its error and by its record.
#[tokio::test]
async fn timeout_flag_false_when_final_failed_otherwise() -> anyhow::Result<()> {
    let ws = Ws::new(
        &target("echo ok > $OUT", FAST, r#"timeout = "1s","#),
        DriverFaults::new().plan([Fault::Hang, Fault::Plain]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 2, "the timed-out attempt was retried");
    assert_eq!(run.failure().record.timed_out, None, "{:#}", run.err());
    let data = run.retried();
    assert_eq!(data.outcome, "not_retryable");
    assert_eq!(
        kinds(&data),
        [(Some("timeout"), "1s"), (None, "")],
        "attempt 1 timed out, the last failed otherwise"
    );
    let text = crate::common::failure_text(run.failure());
    assert!(
        text.contains("a plain failure, injected by the fault driver")
            && !text.contains("timed out"),
        "the final attempt's own failure: {text}"
    );
    Ok(())
}

/// A wrapper that calls the run, then hands back `result` for it.
fn wrapper(
    stdin: &'static [u8],
    result: impl Fn() -> anyhow::Result<()> + Send + Sync + 'static,
) -> InteractiveWrapper {
    let result = Arc::new(result);
    Arc::new(move |inner: InteractiveInner| {
        let result = Arc::clone(&result);
        Box::pin(async move {
            let mut typed: &[u8] = stdin;
            let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
            inner(Some(&mut typed), Some(&mut out), Some(&mut err), None).await?;
            result()?;
            Ok(heph::engine::TerminalUse::default())
        })
    })
}

/// A `--shell` is a person at a prompt: a retryable failure of it is never
/// run again.
#[tokio::test]
async fn shell_run_never_retries() -> anyhow::Result<()> {
    let ws = Ws::new(&ok_target(FAST), DriverFaults::new().plan([transport()]))?;
    let opts = ResultOptions {
        shell: true,
        interactive: Some(wrapper(b"exit 0\n", || Ok(()))),
        ..ResultOptions::default()
    };
    let run = ws.run_with("//p:t", &opts).await;
    assert_eq!(ws.faults.shell_runs(), 1, "{:#}", run.err());
    assert_eq!(ws.faults.runs(), 0);
    assert!(!run.says_retry_true(), "a shell is not retryable");
    Ok(())
}

/// Only the driver's own run error is read for a mark: a retryable error
/// from around the run (here, the wrapper's) fails the target once.
#[tokio::test]
async fn only_the_drivers_own_error_retries() -> anyhow::Result<()> {
    let ws = Ws::new(&ok_target(FAST), DriverFaults::new())?;
    let opts = ResultOptions {
        interactive: Some(wrapper(b"", || {
            Err(Retryable::new(RetryableKind::Transport, "the wrapper's")
                .mark(anyhow::anyhow!("the wrapper failed")))
        })),
        ..ResultOptions::default()
    };
    let run = ws.run_with("//p:t", &opts).await;
    assert!(
        format!("{:#}", run.err()).contains("the wrapper failed"),
        "{:#}",
        run.err()
    );
    assert_eq!(
        ws.faults.runs(),
        1,
        "the wrapper's mark is not the driver's"
    );
    Ok(())
}

/// A run the driver could not confirm over is final, `still_running`,
/// whatever the policy allows.
#[tokio::test]
async fn still_running_is_not_retried() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(FAST),
        DriverFaults::new().plan([Fault::StillRunning, Fault::Pass]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 1, "{:#}", run.err());
    assert!(!run.says_retry_true(), "still running, not `no_policy`");
    let data = run.retried();
    assert_eq!(data.outcome, "still_running");
    assert_eq!(data.attempts, 1);
    // Why it was not retried reaches the record, and a hint quotes it (the
    // driver's detail says what would let heph retry it).
    assert_eq!(kinds(&data), [(None, "injected")]);
    let hints: Vec<_> = run
        .failure()
        .record
        .diagnostic
        .hints
        .iter()
        .map(|h| h.text.as_str())
        .collect();
    assert!(
        hints.iter().any(|h| h.contains("would have been retried")
            && h.ends_with("may still be running: injected")),
        "{hints:?}"
    );
    let text = crate::common::failure_text(run.failure());
    assert!(
        text.contains("a still-running failure, injected by the fault driver"),
        "{text}"
    );
    Ok(())
}

/// Everything `run` says of `//p:t`'s failure: its error and every failure
/// recorded for it.
fn failure_words(run: &Run) -> String {
    let mut text = format!("{:#}", run.err());
    for f in &run.failures {
        text.push('\n');
        text.push_str(&crate::common::failure_text(f));
    }
    text
}

/// A driver's advertised retry default goes through the check a BUILD
/// file's does: an invalid one fails the target before it runs, naming the
/// driver as its source.
#[tokio::test]
async fn invalid_driver_default_fails_the_target() -> anyhow::Result<()> {
    let ws = Ws::new(
        &ok_target(""),
        DriverFaults::new().retry_default(RetrySpec::retries(RetrySpec::MAX_RETRIES + 1)),
    )?;
    let run = ws.run("//p:t").await;
    let text = failure_words(&run);
    assert!(
        text.contains("the retry default driver `fault` advertises is invalid"),
        "{text}"
    );
    assert!(text.contains("at most 100"), "{text}");
    assert_eq!(ws.faults.runs(), 0, "an invalid policy runs nothing");
    Ok(())
}

/// A credential that fetches once, lapses during the first attempt, and then
/// fails to fetch: the retry's acquisition fails, which is final
/// (`not_retryable`, one attempt recorded of the policy's four). The error
/// names the credential, and the failure slot keeps the first attempt's log,
/// which ran and wrote it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credential_fetch_fails_on_attempt_two() -> anyhow::Result<()> {
    let ws = Ws::new(
        &format!(
            r#"
target(
    name = "t",
    driver = "fault",
    run = "echo attempt-one-marker; printf '%s' \"$T\" > $OUT",
    out = "out.txt",
    credentials = ["//auth:t"],
    retry = {FAST},
)
"#
        ),
        DriverFaults::new().plan([transport()]).gate([1]),
    )?;
    let counter = ws.path("acquisitions");
    let expiry = ws.path("expiry");
    std::fs::create_dir_all(ws.path("auth"))?;
    std::fs::write(
        ws.path("auth/BUILD"),
        format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+3)); echo $e > '{e}'; printf '{{\"token\":\"v1\",\"expires\":\"%s\"}}' \"$e\"; else echo 'token endpoint down' >&2; exit 1; fi"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display(),
            e = expiry.display(),
        ),
    )?;

    let lapse = async {
        ws.faults.started(1).await;
        crate::retry_locks::wait_past_expiry(&expiry)
            .await
            .expect("the first acquisition's expiry");
        ws.faults.open(1);
    };
    let (run, lapsed) = alongside(ws.run("//p:t"), lapse).await;
    assert!(lapsed.is_some(), "attempt 1 never started: {:?}", run.res);
    assert_eq!(
        ws.faults.runs(),
        1,
        "no attempt runs without its credential"
    );
    assert_eq!(
        std::fs::read_to_string(&counter)?.lines().count(),
        2,
        "fetched for each attempt"
    );

    let data = run.retried();
    assert_eq!(data.outcome, "not_retryable");
    assert_eq!((data.attempts, data.max_attempts), (1, 4));
    assert_eq!(kinds(&data), [(Some("transport"), "injected")]);

    let text = failure_words(&run);
    assert!(
        text.contains("//auth:t"),
        "the error names the credential: {text}"
    );

    let log = crate::failure_slot::slot_log(&ws.engine, "//p:t").unwrap_or_default();
    assert!(
        log.contains("attempt-one-marker"),
        "the slot keeps the attempt that ran: {log:?}"
    );
    assert_eq!(
        data.attempts_detail[0].log_offset,
        Some(0),
        "the attempt's offset points into the slot's log"
    );
    Ok(())
}

/// `${resource:cpu}` is rendered for each attempt from that attempt's own
/// reservation, and handed to its run. (The allotment is a function of the
/// declaration and the pool's capacity, both fixed within one engine, so
/// both attempts are granted the same 2 cpus: what this proves is that the
/// retry is handed a freshly rendered value, not that it can differ.)
#[tokio::test]
async fn resource_substituted_per_attempt() -> anyhow::Result<()> {
    let ws = Ws::configured(
        &target(
            "echo $N > $OUT",
            FAST,
            r#"env = {"N": "${resource:cpu}"}, resources = {"cpu": 2},"#,
        ),
        DriverFaults::new().plan([transport(), Fault::Pass]),
        |cfg| cfg.parallelism = Some(4),
        |_| {},
    )?;
    assert_eq!(ws.run("//p:t").await.output(), "2");
    assert_eq!(ws.faults.runs(), 2);
    let rendered = ws.faults.rendered();
    assert_eq!(rendered.len(), 2, "{rendered:?}");
    for (n, values) in rendered.iter().enumerate() {
        assert_eq!(
            values.get("${resource:cpu}").map(String::as_str),
            Some("2"),
            "attempt {}: {values:?}",
            n + 1
        );
    }
    Ok(())
}

/// `--keep-failed-sandboxes` keeps the final attempt's sandbox only: a
/// retried attempt's is still reclaimed (the next attempt finds it clean),
/// and the kept one is the last attempt's.
#[tokio::test]
async fn keep_failed_sandboxes_keeps_only_the_final() -> anyhow::Result<()> {
    let ws = Ws::configured(
        &ok_target(FAST),
        DriverFaults::new()
            .plan([transport(), Fault::Plain])
            .leave_file("left-by-an-attempt"),
        |cfg| cfg.keep_failed_sandboxes = true,
        |_| {},
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 2, "{:#}", run.err());
    assert_eq!(
        ws.faults.leftovers(),
        [false, false],
        "the retried attempt's sandbox was reclaimed despite the flag"
    );
    let sandbox = crate::failure_slot::sandbox_dir(&ws.engine, "p", "t");
    assert!(
        sandbox.join("left-by-an-attempt").exists(),
        "the final attempt's sandbox is kept: {}",
        sandbox.display()
    );
    let text = crate::failure_slot::render(&run.failures);
    assert!(
        text.contains(&format!("  sandbox: {} (kept)\n", sandbox.display())),
        "the failure box says where: {text}"
    );
    assert_eq!(run.retried().outcome, "not_retryable");
    Ok(())
}
