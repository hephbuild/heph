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
//! A `RetryState` is not visible outside the engine yet, except on a
//! cancelled run's error: a pass keeps it on `Executed`, and a failure's
//! error is its `TargetFailure`, which keeps no chain. So outcomes are read
//! off what they do: the driver's run count, the timing, the record's
//! `timed_out`, and the `retry = True` hint only `no_policy` gets. The
//! outcome names and per-attempt records are for the next stage's
//! `ResultEnd.retry` / `FailureRecord.retry`.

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
        let dir = hcore::fsutil::tempdir()?;
        let pkg = dir.path().join("p");
        std::fs::create_dir_all(&pkg)?;
        std::fs::write(pkg.join("BUILD"), build)?;
        let faults = Arc::new(faults);
        let engine = engine(dir.path(), &faults, setup)?;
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
        let rs = self.engine.new_state();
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
        Run {
            res: res.map(|r| crate::common::artifact_string(&r).trim().to_string()),
            failures: rs.take_failures(),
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
    setup: impl FnOnce(&mut Engine),
) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config::for_tests(root.to_path_buf()))?;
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
}

impl Run {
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
    /// reaches the caller only through the record, which is the next stage's.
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
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 3, "two retries, then the pass");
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

    let ws = Ws::new(
        &ok_target(FAST),
        DriverFaults::new().plan([transport(), Fault::Plain, transport()]),
    )?;
    let run = ws.run("//p:t").await;
    assert_eq!(ws.faults.runs(), 2, "the unmarked failure ends it");
    assert!(!run.says_retry_true());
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
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "the driver's default retried it");

    for off in ["False", r#"{"enabled": False}"#] {
        let ws = Ws::new(&ok_target(off), default())?;
        let run = ws.run("//p:t").await;
        assert_eq!(ws.faults.runs(), 1, "retry = {off}: {:#}", run.err());
        // `disabled`, not `no_policy`: retrying was turned off, so the
        // failure does not suggest turning it on.
        assert!(!run.says_retry_true(), "retry = {off}");
    }
    Ok(())
}

/// Every attempt failing retryably: `max_retries` 2 is three attempts, a
/// backoff between each (jittered to at least half of its 1s), then
/// `exhausted`.
///
/// The per-attempt records (`attempts`, why each was retryable, each
/// backoff) ride the failure's chain, which its `TargetFailure` does not
/// keep; they reach the caller with the next stage's `FailureRecord.retry`,
/// and this test should read them there then.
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
    assert_eq!(ws.run("//p:t").await.output(), "ok");
    assert_eq!(ws.faults.runs(), 2, "the timed-out attempt was run again");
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

    let ws = Ws::with(
        &build,
        DriverFaults::new().plan([Fault::Hang, Fault::Deaf, Fault::Pass]),
        grace,
    )?;
    let run = ws.run("//p:t").await;
    abandoned(&run);
    assert_eq!(ws.faults.runs(), 2, "retried once, then abandoned");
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
    let text = crate::common::failure_text(run.failure());
    assert!(
        text.contains("a still-running failure, injected by the fault driver"),
        "{text}"
    );
    Ok(())
}
