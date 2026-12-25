//! Two `--force` runs of one selection, on one home, at the same time.
//!
//! A forced target takes the write lock on its own revision, so it waits for
//! every reader of it. A run that kept a read lock on what it had finished
//! while it still had targets to force could therefore wait on another run
//! doing the same, forever.
//!
//! Each run here is an engine of its own, sharing the lock files and the local
//! cache with the other and nothing in memory, as two processes do. A time
//! limit only turns a hang into a failure.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use anyhow::Context as _;
use hcore::events::{BuildEvent, BuildEventKind};
use hcore::htvalue::Value;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::{BatchResult, EResult, Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::pluginexec;
use heph::pluginstatictarget::{Provider, Target};
use htestkit::{Workspace, WorkspaceBuilder};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;

const HANG: Duration = Duration::from_secs(60);

/// The bash driver, whose `parse` of one target waits for a gate. A target's
/// def is resolved before any lock on it is taken, so a gated target holds
/// nothing the other run could need.
struct GatedParse {
    bash: pluginexec::Driver,
    gated: Option<&'static str>,
    gate: Arc<Semaphore>,
}

#[async_trait::async_trait]
impl ManagedDriver for GatedParse {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "gated".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        if self
            .gated
            .is_some_and(|gated| req.target_spec.addr.format() == gated)
        {
            let _open = self.gate.acquire().await.context("the gate was closed")?;
        }
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

fn target(addr: &str, run: &str, deps: &[&str], runtime_deps: &[&str]) -> Target {
    let list = |l: &[&str]| Value::List(l.iter().map(|d| Value::String((*d).into())).collect());
    Target {
        addr: addr.to_string(),
        driver: "gated".to_string(),
        run: Some(run.to_string()),
        // Named after the target: a run may stage several of them.
        out: HashMap::from([(
            String::new(),
            vec![format!("{}.txt", addr.trim_start_matches("//p:"))],
        )]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_string()).collect(),
        )]),
        raw_config: HashMap::from([("runtime_deps".to_string(), list(runtime_deps))]),
        ..Default::default()
    }
}

/// `x` and `y`, and the group `g` of both.
fn x_y_and_group(run: &str) -> Vec<Target> {
    vec![
        target("//p:x", run, &[], &[]),
        target("//p:y", run, &[], &[]),
        Target {
            addr: "//p:g".to_string(),
            driver: "group".to_string(),
            raw_config: HashMap::from([(
                "deps".to_string(),
                Value::List(vec![
                    Value::String("//p:x".to_string()),
                    Value::String("//p:y".to_string()),
                ]),
            )]),
            ..Default::default()
        },
    ]
}

/// A builder over `targets` in which `gated` is not resolved until the
/// returned gate opens.
fn builder(
    targets: Vec<Target>,
    gated: Option<&'static str>,
) -> anyhow::Result<(WorkspaceBuilder, Arc<Semaphore>)> {
    let gate = Arc::new(Semaphore::new(0));
    let provider = Provider::new(targets)?;
    let b = WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(GatedParse {
            bash: pluginexec::Driver::new_bash(),
            gated,
            gate: Arc::clone(&gate),
        }));
    Ok((b, gate))
}

/// Two engines on one home; the first cannot resolve `y`, the second `x`.
fn two_runs(run: &str) -> anyhow::Result<(Workspace, Arc<Engine>, [Arc<Semaphore>; 2])> {
    let (one, gate_y) = builder(x_y_and_group(run), Some("//p:y"))?;
    let ws = one.build()?;
    let (two, gate_x) = builder(x_y_and_group(run), Some("//p:x"))?;
    let other = two.build_beside(&ws)?;
    Ok((ws, other, [gate_y, gate_x]))
}

fn forced() -> ResultOptions {
    ResultOptions {
        force: true,
        ..ResultOptions::default()
    }
}

/// The selection naming `addrs`: named, so the walk resolves none of them and
/// a gated one holds up only itself.
fn named(addrs: &[&str]) -> anyhow::Result<Matcher> {
    Ok(Matcher::Or(
        addrs
            .iter()
            .map(|a| Ok(Matcher::Addr(parse_addr(a)?)))
            .collect::<anyhow::Result<_>>()?,
    ))
}

type Running<T> = (
    tokio::task::JoinHandle<anyhow::Result<T>>,
    UnboundedReceiver<BuildEvent>,
);

/// `heph run <m>` with `opts`, started.
fn start(
    engine: &Arc<Engine>,
    m: Matcher,
    outputs: OutputMatcher,
    opts: ResultOptions,
    fail_fast: bool,
) -> Running<BatchResult> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Arc::clone(engine);
    let run = tokio::spawn(async move {
        let rs = engine.new_state_with_events(fail_fast, Some(tx));
        Arc::clone(&engine).result(rs, &m, outputs, &opts).await
    });
    (run, rx)
}

/// `heph run --force <addr>` on one address, started.
fn start_addr(
    engine: &Arc<Engine>,
    addr: &'static str,
    outputs: OutputMatcher,
) -> Running<Arc<EResult>> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let engine = Arc::clone(engine);
    let run = tokio::spawn(async move {
        let rs = engine.new_state_with_events(false, Some(tx));
        Arc::clone(&engine)
            .result_addr(rs, &parse_addr(addr)?, outputs, &forced())
            .await
    });
    (run, rx)
}

async fn wait_for(
    events: &mut UnboundedReceiver<BuildEvent>,
    what: &str,
    is: impl Fn(&BuildEventKind) -> bool,
) -> anyhow::Result<()> {
    tokio::time::timeout(HANG, async {
        while let Some(ev) = events.recv().await {
            if is(&ev.kind) {
                return Ok(());
            }
        }
        anyhow::bail!("the run ended before {what}")
    })
    .await
    .with_context(|| format!("waiting for {what}"))?
}

async fn wait_for_end(
    events: &mut UnboundedReceiver<BuildEvent>,
    target: &str,
) -> anyhow::Result<()> {
    let target = parse_addr(target)?;
    wait_for(
        events,
        &format!("the end of {}", target.format()),
        |k| matches!(k, BuildEventKind::ResultEnd { addr, .. } if *addr == target),
    )
    .await
}

async fn finish<T>(run: tokio::task::JoinHandle<anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::time::timeout(HANG, run)
        .await
        .context("the two forced runs lock each other out")??
}

/// Run 1 finished `x` and still has `y` to force; run 2 the other way round.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_forced_selections_reading_outputs_both_finish() -> anyhow::Result<()> {
    let no_scratch = ResultOptions {
        no_scratch: true,
        ..ResultOptions::default()
    };
    let direct: &[&str] = &["//p:x", "//p:y"];
    for (addrs, opts, want) in [
        (direct, forced(), vec!["v\n", "v\n"]),
        (direct, no_scratch, vec!["v\n", "v\n"]),
        (&["//p:g"], forced(), vec!["v\nv\n"]),
    ] {
        let (ws, other, gates) = two_runs("echo v > $OUT")?;
        let m = named(addrs)?;
        let all = OutputMatcher::All;
        let (one, mut one_events) = start(&ws.engine, m.clone(), all.clone(), opts.clone(), false);
        let (two, mut two_events) = start(&other, m, all, opts, false);
        wait_for_end(&mut one_events, "//p:x").await?;
        wait_for_end(&mut two_events, "//p:y").await?;
        for gate in &gates {
            gate.add_permits(1);
        }

        for run in [one, two] {
            let batch = finish(run).await?;
            assert!(batch.errors.is_empty(), "{:?}", batch.errors);
            let read: Vec<String> = batch
                .ok
                .iter()
                .map(|r| common::artifact_string(r))
                .collect();
            assert_eq!(read, want);
        }
    }
    Ok(())
}

/// The same through a group, which merges its members' results: naming one
/// address is enough, and so is asking for no output.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_forced_groups_both_finish() -> anyhow::Result<()> {
    for (outputs, want) in [(OutputMatcher::All, "v\nv\n"), (OutputMatcher::None, "")] {
        let (ws, other, gates) = two_runs("echo v > $OUT")?;
        let (one, mut one_events) = start_addr(&ws.engine, "//p:g", outputs.clone());
        let (two, mut two_events) = start_addr(&other, "//p:g", outputs);
        wait_for_end(&mut one_events, "//p:x").await?;
        wait_for_end(&mut two_events, "//p:y").await?;
        for gate in &gates {
            gate.add_permits(1);
        }

        for run in [one, two] {
            let r = finish(run).await?;
            assert_eq!(common::artifact_string(&r), want);
        }
    }
    Ok(())
}

const RANDOM: &str = "echo $RANDOM$RANDOM$RANDOM$RANDOM > $OUT";

fn is_revision_changed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<heph::engine::error::RevisionChangedError>()
            || c.downcast_ref::<heph::engine::error::TargetFailure>()
                .is_some_and(|tf| tf.revision_changed.is_some())
    })
}

/// What not holding the lock costs a forced run: another run may replace a
/// finished target's outputs before this one reads them. That target fails,
/// typed, and the run hands out none of the bytes it did not build.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_output_replaced_before_it_is_read_fails_its_target() -> anyhow::Result<()> {
    for fail_fast in [false, true] {
        let (gated, gate) = builder(x_y_and_group(RANDOM), Some("//p:y"))?;
        let ws = gated.build()?;
        let other = builder(x_y_and_group(RANDOM), None)?.0.build_beside(&ws)?;

        let m = named(&["//p:x", "//p:y"])?;
        let (one, mut events) = start(&ws.engine, m, OutputMatcher::All, forced(), fail_fast);
        wait_for_end(&mut events, "//p:x").await?;
        let (two, _events) = start_addr(&other, "//p:x", OutputMatcher::All);
        drop(finish(two).await?);
        gate.add_permits(1);

        match finish(one).await {
            Ok(batch) => {
                assert!(!fail_fast, "a fail-fast run returns the failure");
                let failed: Vec<String> = batch.errors.iter().map(|(a, _)| a.format()).collect();
                assert_eq!(failed, ["//p:x"], "{:?}", batch.errors);
                assert_eq!(batch.ok.len(), 1, "y was not touched");
                let (_, e) = batch.errors.first().context("one failure")?;
                assert!(is_revision_changed(e), "{e:#}");
            }
            Err(e) => assert!(fail_fast && is_revision_changed(&e), "{e:#}"),
        }
    }
    Ok(())
}

/// The check reads the disk. A run that found `x` cached keeps the manifest it
/// read in memory, and that copy says nothing about what another run wrote
/// since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cached_output_replaced_while_unused_is_not_served_from_memory() -> anyhow::Result<()> {
    let ws = builder(x_y_and_group(RANDOM), None)?.0.build()?;
    let other = builder(x_y_and_group(RANDOM), None)?.0.build_beside(&ws)?;
    drop(finish(start_addr(&other, "//p:x", OutputMatcher::All).0).await?);

    let (x, opts) = (parse_addr("//p:x")?, ResultOptions::default());
    let rs = ws.engine.new_state();
    let read = || Arc::clone(&ws.engine).result_addr(rs.clone(), &x, OutputMatcher::All, &opts);
    drop(read().await?);
    drop(finish(start_addr(&other, "//p:x", OutputMatcher::All).0).await?);

    match read().await {
        Ok(r) => anyhow::bail!("served {:?}", common::artifact_string(&r)),
        Err(e) => assert!(is_revision_changed(&e), "{e:#}"),
    }
    Ok(())
}

/// A run that forces nothing keeps its lock on what it finished. Without it,
/// another build of `x` from edited sources would trim the revision this run
/// is about to read: a target keeps one by default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_run_keeps_a_finished_target_another_build_would_trim() -> anyhow::Result<()> {
    let (gated, gate) = builder(x_y_and_group("echo old > $OUT"), Some("//p:y"))?;
    let ws = gated.build()?;
    let edited = builder(x_y_and_group("echo new > $OUT"), None)?
        .0
        .build_beside(&ws)?;

    let m = named(&["//p:x", "//p:y"])?;
    let plain = ResultOptions::default();
    let (one, mut events) = start(&ws.engine, m, OutputMatcher::All, plain, false);
    wait_for_end(&mut events, "//p:x").await?;
    // Its trim runs in the background: drained, so it is over.
    assert_eq!(common::run_drain(&edited, "//p:x").await, "new\n");
    gate.add_permits(1);

    let batch = finish(one).await?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    for r in &batch.ok {
        assert_eq!(common::artifact_string(r), "old\n");
    }
    Ok(())
}

/// The same wait one level down, where no selected output is read: `a` stages
/// `p` and first reaches `q`, which its run forces, through an unhashed
/// runtime dep; `b` stages `q` and reaches `p` that way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_forced_runs_crossing_through_runtime_deps_both_finish() -> anyhow::Result<()> {
    both_finish_crossing(|| {
        vec![
            target("//p:a", "echo a > $OUT", &["//p:p"], &["//p:q"]),
            target("//p:b", "echo b > $OUT", &["//p:q"], &["//p:p"]),
        ]
    })
    .await
}

/// The same through a value read at run, which is unhashed and not staged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_forced_runs_crossing_through_runtime_reads_both_finish() -> anyhow::Result<()> {
    both_finish_crossing(|| {
        vec![
            target(
                "//p:a",
                "echo ${runtime_read://p:q} > $OUT",
                &["//p:p"],
                &[],
            ),
            target(
                "//p:b",
                "echo ${runtime_read://p:p} > $OUT",
                &["//p:q"],
                &[],
            ),
        ]
    })
    .await
}

/// One run forces `a` and `q`, the other `b` and `p`, over `a_and_b`.
///
/// Each forced dep is held by a reader until both runs report waiting for it.
/// That report comes seconds into the wait, by when `a` and `b` have staged
/// what they could. On a machine too slow for that the cycle may not form, and
/// the test passes without proving anything; it never fails for it.
async fn both_finish_crossing(a_and_b: impl Fn() -> Vec<Target>) -> anyhow::Result<()> {
    let targets = || {
        let mut all = vec![
            target("//p:p", "echo p > $OUT", &[], &[]),
            target("//p:q", "echo q > $OUT", &[], &[]),
        ];
        all.extend(a_and_b());
        all
    };
    let ws = builder(targets(), None)?.0.build()?;
    let other = builder(targets(), None)?.0.build_beside(&ws)?;
    let reader = builder(targets(), None)?.0.build_beside(&ws)?;
    let read = |addr: &'static str| {
        let reader = Arc::clone(&reader);
        async move {
            let opts = ResultOptions::default();
            let rs = reader.new_state();
            Arc::clone(&reader)
                .result_addr(rs, &parse_addr(addr)?, OutputMatcher::All, &opts)
                .await
        }
    };
    let held = [read("//p:p").await?, read("//p:q").await?];

    let run = |engine, addrs: &[&str]| -> anyhow::Result<_> {
        let m = named(addrs)?;
        Ok(start(engine, m, OutputMatcher::None, forced(), false))
    };
    let (one, mut one_events) = run(&ws.engine, &["//p:a", "//p:q"])?;
    let (two, mut two_events) = run(&other, &["//p:b", "//p:p"])?;
    for (events, dep) in [(&mut one_events, "//p:q"), (&mut two_events, "//p:p")] {
        wait_for(
            events,
            &format!("the wait for {dep}"),
            |k| matches!(k, BuildEventKind::ResultLockWaitStart { addr, .. } if addr == dep),
        )
        .await?;
    }
    drop(held);

    for run in [one, two] {
        let batch = finish(run).await?;
        assert!(batch.errors.is_empty(), "{:?}", batch.errors);
        assert_eq!(batch.ok.len(), 2);
    }
    Ok(())
}
