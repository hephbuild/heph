#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Target resources end to end. A BUILD file declares `resources`, and the
//! driver puts them on the def. The engine refuses an unknown pool at link time
//! and admits each execute through the resource pool. The pool's capacities come
//! from the engine's `Config`, which holds the result of `.hephconfig`'s
//! `resources:` and the per-run overrides. `global.rs` tests the CLI spellings.
//!
//! The overlap probe runs two targets that each block on a gate file in the
//! test's `TempDir`. The test waits, with a deadline, until the pool snapshot
//! shows one held and the other queued. It checks that the queued one has no
//! `ExecuteStart` and opens the gate. It then asserts that the two
//! `ExecuteStart`/`ExecuteEnd` pairs do not interleave in stream order.
//! `two_small_targets_do_overlap` is the positive control: the same probe sees
//! the overlap when the pool has room for both.

use hcore::capacity::{Capacity, PoolSpec, Unit};
use heph::engine::event::{BuildEvent, BuildEventKind, EventReceiver};
use heph::engine::resource_pool::ResourceSnapshot;
use heph::engine::{Config, Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::{pluginbuildfile, pluginexec};
use hplugin::provider::PoolName;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MICROS: u64 = 1_000_000;
const DEADLINE: Duration = Duration::from_secs(60);

/// `(pool, capacity)` as `Config.resources` holds it, each pool in its
/// default unit: micro-CPUs for `cpu`, bytes for `memory`, a count for a
/// custom pool.
fn caps(caps: &[(&str, u64)]) -> BTreeMap<PoolName, PoolSpec> {
    caps.iter()
        .map(|&(p, c)| {
            (
                PoolName::try_from(p.to_string()).expect("pool name"),
                PoolSpec {
                    unit: Unit::default_for(p),
                    capacity: Some(Capacity::Amount(c)),
                },
            )
        })
        .collect()
}

/// An engine over `root` with the buildfile provider and the bash driver, and
/// the given pools. Called again over the same root, it is the next `heph`
/// invocation: same on-disk cache, fresh in-memory state.
fn engine(root: &Path, resources: BTreeMap<PoolName, PoolSpec>) -> anyhow::Result<Arc<Engine>> {
    engine_with_notice(root, resources, None)
}

/// [`engine`] with the admission-wait notice threshold set to `notice`
/// (`None` keeps the production one). Set before the engine is shared.
fn engine_with_notice(
    root: &Path,
    resources: BTreeMap<PoolName, PoolSpec>,
    notice: Option<Duration>,
) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config {
        resources,
        ..Config::for_tests(root.to_path_buf())
    })?;
    if let Some(notice) = notice {
        e.set_admission_notice(notice);
    }
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

fn write_build(root: &Path, pkg: &str, content: &str) {
    let dir = root.join(pkg);
    std::fs::create_dir_all(&dir).expect("create pkg dir");
    std::fs::write(dir.join("BUILD"), content).expect("write BUILD");
}

/// A bash target that waits for `gate` to exist, then writes its name and the
/// `${resource:cpu}` it was told.
fn gated(name: &str, gate: &Path, resources: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "bash",
    run = "while [ ! -e '{gate}' ]; do sleep 0.02; done; echo {name} $N > $OUT",
    out = "{name}.txt",
    env = {{"N": "${{resource:cpu}}"}},
    resources = {resources},
)
"#,
        gate = gate.display(),
    )
}

/// Builds `addrs` as one batch. The error holds the root causes of the failure
/// registry, as the CLI renders them.
async fn build(
    engine: Arc<Engine>,
    addrs: Vec<String>,
    tx: Option<heph::engine::event::EventSender>,
) -> anyhow::Result<()> {
    let rs = engine.new_state_with_events(false, tx);
    let m = Matcher::Or(
        addrs
            .iter()
            .map(|a| parse_addr(a).map(Matcher::Addr))
            .collect::<Result<_, _>>()?,
    );
    let batch = Arc::clone(&engine)
        .result(
            rs.clone(),
            &m,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    let mut msg = String::new();
    for f in rs.take_failures() {
        msg.push_str(&format!(
            "{}: {:#}\n",
            f.addr.format(),
            crate::common::failure_text(&f)
        ));
    }
    match batch {
        Err(e) => msg.push_str(&format!("{e:#}\n")),
        Ok(b) => {
            for (a, e) in &b.errors {
                msg.push_str(&format!("{}: {e:#}\n", a.format()));
            }
        }
    }
    if msg.is_empty() {
        Ok(())
    } else {
        Err(anyhow::anyhow!("{}", msg.trim_end()))
    }
}

/// [`build`] collecting every event the request emitted.
async fn build_events(
    engine: &Arc<Engine>,
    addrs: &[&str],
) -> (anyhow::Result<()>, Vec<BuildEvent>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let res = build(
        Arc::clone(engine),
        addrs.iter().map(|s| s.to_string()).collect(),
        Some(tx),
    )
    .await;
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (res, events)
}

fn starts(events: &[BuildEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ExecuteStart { addr, .. } => Some(addr.as_str()),
            _ => None,
        })
        .collect()
}

/// `("start"|"end", addr)` for every execute event, in stream order.
fn execute_trace(events: &[BuildEvent]) -> Vec<(&'static str, String)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ExecuteStart { addr, .. } => Some(("start", addr.clone())),
            BuildEventKind::ExecuteEnd { addr, .. } => Some(("end", addr.clone())),
            _ => None,
        })
        .collect()
}

fn held(snap: &ResourceSnapshot, pool: &str) -> u64 {
    snap.main
        .pools
        .iter()
        .find(|p| p.pool.as_str() == pool)
        .map_or(0, |p| p.held)
}

/// What the probe saw while the gate was closed, and the whole stream after.
struct Probe {
    /// Snapshot at the moment the probe's condition held.
    snapshot: ResourceSnapshot,
    /// `ExecuteStart`s seen while the gate was closed.
    started_while_gated: Vec<String>,
    events: Vec<BuildEvent>,
}

/// Run `addrs` (all gated on `gate`) as one batch. Wait until `ready` holds
/// over the pool snapshot and the number of `ExecuteStart`s seen so far, then
/// open the gate and let the batch finish.
async fn probe(
    engine: &Arc<Engine>,
    addrs: &[&str],
    gate: &Path,
    ready: impl Fn(&ResourceSnapshot, usize) -> bool,
) -> anyhow::Result<Probe> {
    let (tx, mut rx): (_, EventReceiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(build(
        Arc::clone(engine),
        addrs.iter().map(|s| s.to_string()).collect(),
        Some(tx),
    ));
    let mut events = Vec::new();
    let start = Instant::now();
    let snapshot = loop {
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        if let Some(snap) = engine.resource_snapshot()
            && ready(&snap, starts(&events).len())
        {
            break snap;
        }
        if task.is_finished() || start.elapsed() > DEADLINE {
            std::fs::write(gate, "")?;
            let res = task.await?;
            anyhow::bail!(
                "the probe's condition never held (snapshot {:?}, starts {:?}, run {res:?})",
                engine.resource_snapshot(),
                starts(&events),
            );
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    let started_while_gated = starts(&events).into_iter().map(str::to_string).collect();
    std::fs::write(gate, "")?;
    tokio::time::timeout(DEADLINE, task).await???;
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok(Probe {
        snapshot,
        started_while_gated,
        events,
    })
}

/// The serialising probe over `//p:a` and `//p:b`, both declaring
/// `resources`: one runs, the other waits in the main lane with no
/// `ExecuteStart`, and the two never interleave.
async fn assert_serialised(
    capacities: &[(&str, u64)],
    resources: &str,
    pool: &str,
    held_each: u64,
) -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            "{}{}",
            gated("a", &gate, resources),
            gated("b", &gate, resources)
        ),
    );
    let engine = engine(ws.path(), caps(capacities))?;
    let p = probe(&engine, &["//p:a", "//p:b"], &gate, |snap, started| {
        started == 1 && snap.main.queued == 1
    })
    .await?;

    assert_eq!(held(&p.snapshot, pool), held_each, "{:?}", p.snapshot);
    assert_eq!(
        p.started_while_gated.len(),
        1,
        "the queued target must not have started: {:?}",
        p.started_while_gated
    );
    let trace = execute_trace(&p.events);
    let first = p.started_while_gated.first().cloned().unwrap_or_default();
    let second = if first == "//p:a" { "//p:b" } else { "//p:a" };
    assert_eq!(
        trace,
        vec![
            ("start", first.clone()),
            ("end", first),
            ("start", second.to_string()),
            ("end", second.to_string()),
        ],
        "the two executes must never interleave"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_cpu_heavy_targets_never_overlap() -> anyhow::Result<()> {
    assert_serialised(&[("cpu", 4 * MICROS)], r#"{"cpu": 3}"#, "cpu", 3 * MICROS).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_memory_heavy_targets_never_overlap() -> anyhow::Result<()> {
    assert_serialised(
        &[("cpu", 8 * MICROS), ("memory", 1 << 30)],
        r#"{"memory": "768M"}"#,
        "memory",
        768 << 20,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn custom_pool_of_one_serializes() -> anyhow::Result<()> {
    assert_serialised(
        &[("cpu", 8 * MICROS), ("docker", 1)],
        r#"{"docker": 1}"#,
        "docker",
        1,
    )
    .await
}

/// The def of an old plugin carries no `resources`, so it reserves the default
/// 1 cpu. Two of them on a 1-cpu pool serialise like declared ones.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn empty_resources_count_as_cpu_one() -> anyhow::Result<()> {
    assert_serialised(&[("cpu", MICROS)], "{}", "cpu", MICROS).await
}

/// The positive control: the same probe at `cpu: 1` on a 4-cpu pool sees both
/// running at once, so the probe can see an overlap.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_small_targets_do_overlap() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    let res = r#"{"cpu": 1}"#;
    write_build(
        ws.path(),
        "p",
        &format!("{}{}", gated("a", &gate, res), gated("b", &gate, res)),
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    let p = probe(&engine, &["//p:a", "//p:b"], &gate, |snap, started| {
        started == 2 && snap.main.queued == 0
    })
    .await?;

    assert_eq!(held(&p.snapshot, "cpu"), 2 * MICROS, "{:?}", p.snapshot);
    let trace = execute_trace(&p.events);
    assert_eq!(trace.len(), 4, "{trace:?}");
    assert!(
        trace
            .get(..2)
            .is_some_and(|t| t.iter().all(|(k, _)| *k == "start")),
        "both must start before either ends: {trace:?}"
    );
    Ok(())
}

/// A custom pool declared with no value is unbounded. Two targets that each
/// reserve far more than a bounded pool would hold run at once. Each holds its
/// whole declaration, unclamped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unbounded_custom_pool_admits_concurrently() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    let res = r#"{"cpu": 1, "gpu": 1000}"#;
    write_build(
        ws.path(),
        "p",
        &format!("{}{}", gated("a", &gate, res), gated("b", &gate, res)),
    );
    let mut pools = caps(&[("cpu", 4 * MICROS)]);
    pools.insert(
        PoolName::try_from("gpu".to_string())?,
        PoolSpec {
            unit: Unit::Count,
            capacity: None,
        },
    );
    let engine = engine(ws.path(), pools)?;
    let p = probe(&engine, &["//p:a", "//p:b"], &gate, |snap, started| {
        started == 2 && snap.main.queued == 0
    })
    .await?;
    assert_eq!(held(&p.snapshot, "gpu"), 2000, "{:?}", p.snapshot);
    let trace = execute_trace(&p.events);
    assert_eq!(trace.len(), 4, "{trace:?}");
    assert!(
        trace
            .get(..2)
            .is_some_and(|t| t.iter().all(|(k, _)| *k == "start")),
        "both must start before either ends: {trace:?}"
    );
    Ok(())
}

/// `cpu: 16` on a 4-cpu pool is clamped to the whole pool: it runs, runs
/// alone (a `cpu: 1` target queues behind it), and its `${resource:cpu}` is 4.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn oversize_declaration_runs_alone() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            "{}{}",
            gated("big", &gate, r#"{"cpu": 16}"#),
            gated("small", &gate, r#"{"cpu": 1}"#)
        ),
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    let trace = first_then_second(&engine, "//p:big", 4 * MICROS, "//p:small", &gate).await?;
    assert_eq!(
        trace,
        vec![
            ("start", "//p:big".to_string()),
            ("end", "//p:big".to_string()),
            ("start", "//p:small".to_string()),
            ("end", "//p:small".to_string()),
        ],
        "the oversize target runs alone"
    );
    assert_eq!(output(&engine, "//p:big").await?, "big 4", "told the clamp");
    assert_eq!(output(&engine, "//p:small").await?, "small 1");
    Ok(())
}

/// The single output of `addr`, trimmed (a cache hit if it already ran).
async fn output(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let r = Arc::clone(engine)
        .result_addr(
            engine.new_state(),
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    Ok(crate::common::artifact_string(&r).trim().to_string())
}

/// The `hashin` of `addr` on `engine`.
async fn hashin(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    Ok(Arc::clone(engine)
        .meta(engine.new_state(), &parse_addr(addr)?)
        .await?
        .hashin
        .clone())
}

/// The `${resource:cpu}` of a `cpu: 3` target is 3. For a target that declares
/// nothing, it is the 1 cpu that the target was granted.
#[tokio::test]
async fn target_sees_its_allotment() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "t", driver = "bash", run = "echo $N > $OUT", out = "t.txt", env = {"N": "${resource:cpu}"}, resources = {"cpu": 3})
target(name = "plain", driver = "bash", run = "echo $N > $OUT", out = "p.txt", env = {"N": "${resource:cpu}"})
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    assert_eq!(output(&engine, "//p:t").await?, "3");
    assert_eq!(output(&engine, "//p:plain").await?, "1");
    Ok(())
}

/// `${resource:memory}` is the declared memory, in bytes.
#[tokio::test]
async fn target_sees_its_memory_allotment() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "mem", driver = "bash", run = "echo $M > $OUT", out = "mem.txt", env = {"M": "${resource:memory}"}, resources = {"memory": "1G"})"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS), ("memory", 2 << 30)]))?;
    assert_eq!(output(&engine, "//p:mem").await?, (1u64 << 30).to_string());
    Ok(())
}

/// `${resource:gpu}` on a custom count pool is the declared count, in any
/// deferrable field (here `env` and the `run` text itself).
#[tokio::test]
async fn custom_pool_allotment_renders() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo $G ${resource:gpu} > $OUT", out = "t.txt", env = {"G": "${resource:gpu}"}, resources = {"gpu": 2})"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS), ("gpu", 3)]))?;
    assert_eq!(output(&engine, "//p:t").await?, "2 2");
    Ok(())
}

/// A large whole number in a BUILD file reaches the target's process exactly.
/// The cases are 2^53 + 1, which a float rounds to 2^53, and the largest number
/// allowed.
#[tokio::test]
async fn a_large_whole_number_is_exact_in_the_output() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo $A $B > $OUT", out = "t.txt", env = {"A": "${resource:a}", "B": "${resource:b}"}, resources = {"a": 9007199254740993, "b": 18446744073709551615})"#,
    );
    let engine = engine(
        ws.path(),
        caps(&[("cpu", 4 * MICROS), ("a", u64::MAX), ("b", u64::MAX)]),
    )?;
    assert_eq!(
        output(&engine, "//p:t").await?,
        "9007199254740993 18446744073709551615"
    );
    Ok(())
}

/// The link error `get_def` of `addr` fails with, rendered as the CLI does.
async fn link_error(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    Arc::clone(engine)
        .get_def(engine.new_state(), &parse_addr(addr)?)
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .ok_or_else(|| anyhow::anyhow!("{addr}: must be refused at link"))
}

fn assert_has(err: &str, needles: &[&str]) {
    for needle in needles {
        assert!(err.contains(needle), "missing {needle:?} in {err}");
    }
}

/// A `${resource:<pool>}` whose pool the engine has but the target does not
/// reserve is refused when the def is linked. The error names the field and the
/// fix, and a target that reserves the pool is accepted. When the target declares
/// 0 of the pool, the error says so. It must not tell the author to add what they
/// already wrote.
#[tokio::test]
async fn reference_to_an_unreserved_pool_is_refused_at_link() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "bad", driver = "bash", run = "echo $G > $OUT", out = "b.txt", env = {"G": "${resource:gpu}"})
target(name = "zero", driver = "bash", run = "echo $G > $OUT", out = "z.txt", env = {"G": "${resource:gpu}"}, resources = {"gpu": 0})
target(name = "ok", driver = "bash", run = "echo $G > $OUT", out = "o.txt", env = {"G": "${resource:gpu}"}, resources = {"gpu": 1})
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", MICROS), ("gpu", 1)]))?;
    assert_has(
        &link_error(&engine, "//p:bad").await?,
        &[
            "//p:bad",
            "env.G",
            "reserves no gpu",
            r#"add resources = {"gpu": <amount>}"#,
        ],
    );
    let zero = link_error(&engine, "//p:zero").await?;
    assert_has(
        &zero,
        &["//p:zero", "declares gpu: 0", "declare an amount above 0"],
    );
    assert!(!zero.contains("add resources"), "{zero}");
    assert_eq!(output(&engine, "//p:ok").await?, "1");
    Ok(())
}

/// A pool-shaped name that is no configured pool is a link error. The error lists
/// the two ways to declare the pool and the known pools. It has a "did you mean"
/// only when a known name is near.
#[tokio::test]
async fn reference_to_an_unconfigured_pool_is_refused_with_a_hint() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "typo", driver = "bash", run = "echo $X > $OUT", out = "t.txt", env = {"X": "${resource:cpus}"})
target(name = "gpus", driver = "bash", run = "echo ${resource:gpus} > $OUT", out = "g.txt", resources = {"gpu": 1})
target(name = "far", driver = "bash", run = "echo $X > $OUT", out = "f.txt", env = {"X": "-j${resource:licence_server}"})
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", MICROS), ("gpu", 1)]))?;
    assert_has(
        &link_error(&engine, "//p:typo").await?,
        &[
            "//p:typo",
            "env.X",
            "${resource:cpus}",
            "cpus is not a pool (did you mean cpu?)",
            "add resources: {cpus: <n>} to .hephconfig",
            "--resource cpus=<n>",
            "(known: cpu, gpu, memory)",
        ],
    );
    assert_has(
        &link_error(&engine, "//p:gpus").await?,
        &["//p:gpus", "run", "did you mean gpu?"],
    );
    let far = link_error(&engine, "//p:far").await?;
    assert_has(&far, &["licence_server is not a pool:"]);
    assert!(!far.contains("did you mean"), "{far}");
    Ok(())
}

/// `sandbox` is the engine's own pool, and it always exists. A target may not
/// declare it, because the engine itself takes one slot per managed run. A target
/// may not read it, because it is not part of the allotment. Both are link errors
/// that name the pool and how to size it. Neither reports an unknown pool.
#[tokio::test]
async fn the_sandbox_pool_is_neither_declared_nor_read_by_a_target() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "declares", driver = "bash", run = "echo t > $OUT", out = "d.txt", resources = {"sandbox": 1})
target(name = "reads", driver = "bash", run = "echo $S > $OUT", out = "r.txt", env = {"S": "${resource:sandbox}"})
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", MICROS)]))?;
    let declares = link_error(&engine, "//p:declares").await?;
    assert_has(
        &declares,
        &[
            "//p:declares declares resources.sandbox",
            "every managed run (exec, bash) takes one sandbox slot",
            "Remove sandbox from the target's resources",
            "--resource sandbox=<n>",
            "`resources: {sandbox: <n>}` in .hephconfig",
        ],
    );
    assert!(!declares.contains("is not a pool"), "{declares}");
    let reads = link_error(&engine, "//p:reads").await?;
    assert_has(
        &reads,
        &[
            "//p:reads",
            "env.S",
            "a target cannot read the sandbox pool",
            "Remove `${resource:sandbox}`",
            "--resource sandbox=<n>",
        ],
    );
    assert!(!reads.contains("is not a pool"), "{reads}");
    Ok(())
}

/// The allotment never reaches the key. A `cpu: 4` target is built under
/// capacity 1, so its `${resource:cpu}` is 1, and then under capacity 4. Both
/// runs have the same `hashin`, and the second gets the first's output.
#[tokio::test]
async fn jobs_flag_does_not_move_the_cache_key() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo $N > $OUT", out = "t.txt", env = {"N": "${resource:cpu}"}, resources = {"cpu": 4})"#,
    );
    let one = engine(ws.path(), caps(&[("cpu", MICROS)]))?;
    let (res, events) = build_events(&one, &["//p:t"]).await;
    res?;
    assert_eq!(starts(&events), vec!["//p:t"]);
    let before = hashin(&one, "//p:t").await?;

    let four = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    let (res, events) = build_events(&four, &["//p:t"]).await;
    res?;
    assert!(starts(&events).is_empty(), "{:?}", starts(&events));
    assert_eq!(before, hashin(&four, "//p:t").await?);
    assert_eq!(output(&four, "//p:t").await?, "1", "run 1's output");
    Ok(())
}

/// Builds `first` alone until it holds `first_cpu` of the cpu pool, then
/// `second` until the pool shows it queued. Then opens `gate`, lets both finish,
/// and returns the execute trace of the two.
async fn first_then_second(
    engine: &Arc<Engine>,
    first: &str,
    first_cpu: u64,
    second: &str,
    gate: &Path,
) -> anyhow::Result<Vec<(&'static str, String)>> {
    let (tx, mut rx): (_, EventReceiver) = tokio::sync::mpsc::unbounded_channel();
    let a = tokio::spawn(build(
        Arc::clone(engine),
        vec![first.to_string()],
        Some(tx.clone()),
    ));
    let start = Instant::now();
    let until = async |done: &dyn Fn(&ResourceSnapshot) -> bool| {
        while !engine.resource_snapshot().is_some_and(|s| done(&s)) {
            if start.elapsed() > DEADLINE {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        true
    };
    let admitted = until(&|s| held(s, "cpu") == first_cpu).await;
    let b = tokio::spawn(build(
        Arc::clone(engine),
        vec![second.to_string()],
        Some(tx),
    ));
    let queued = admitted && until(&|s| s.main.queued == 1).await;
    let snapshot = engine.resource_snapshot();
    // Open the gate whatever happened, so a failing probe never leaves a
    // target blocked behind it.
    std::fs::write(gate, "")?;
    let a = tokio::time::timeout(DEADLINE, a).await;
    let b = tokio::time::timeout(DEADLINE, b).await;
    anyhow::ensure!(
        admitted,
        "{first} was never admitted (snapshot {snapshot:?})"
    );
    anyhow::ensure!(queued, "{second} never queued (snapshot {snapshot:?})");
    a???;
    b???;
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok(execute_trace(&events))
}

const UNKNOWN_POOL: &str = "declares resources.docker, but docker is not a pool: add resources: {docker: <n>} to .hephconfig, or --resource docker=<n> for one run (known: cpu, memory)";

#[tokio::test]
async fn unknown_pool_is_a_def_time_error() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {"docker": 1})"#,
    );
    let engine = engine(ws.path(), BTreeMap::new())?;

    let rs = engine.new_state();
    let err = Arc::clone(&engine)
        .get_def(rs, &parse_addr("//p:t")?)
        .await
        .err()
        .expect("an unknown pool fails the def");
    assert!(
        format!("{err:#}").contains(&format!("//p:t {UNKNOWN_POOL}")),
        "{err:#}"
    );

    let (res, events) = build_events(&engine, &["//p:t"]).await;
    let err = res.expect_err("the run fails");
    assert!(format!("{err:#}").contains(UNKNOWN_POOL), "{err:#}");
    assert!(
        starts(&events).is_empty(),
        "nothing ran: {:?}",
        starts(&events)
    );
    Ok(())
}

/// For an amount that is not a count (`"64G"`) on an undeclared pool, the hint
/// names the unit that the new pool needs. A bare `<n>` would declare a count
/// pool, which refuses the same amount.
#[tokio::test]
async fn unknown_pool_hint_names_the_unit_of_the_amount() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {"scratch": "64G"})"#,
    );
    let engine = engine(ws.path(), BTreeMap::new())?;

    let rs = engine.new_state();
    let err = Arc::clone(&engine)
        .get_def(rs, &parse_addr("//p:t")?)
        .await
        .err()
        .expect("an unknown pool fails the def");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("declares resources.scratch") && msg.contains("{unit: bytes, value: <n>}"),
        "{msg}"
    );
    assert!(msg.contains("--resource"), "{msg}");
    Ok(())
}

/// The dep's error survives the memoizer and the consumer's wrapping: the
/// message still names `//p:lib`, the pool and the key.
#[tokio::test]
async fn unknown_pool_on_a_dep_still_names_the_dep() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "lib", driver = "bash", run = "echo lib > $OUT", out = "lib.txt", resources = {"docker": 1})
target(name = "app", driver = "bash", run = "cat $SRC > $OUT", out = "app.txt", deps = ["//p:lib"])
"#,
    );
    let engine = engine(ws.path(), BTreeMap::new())?;
    let (res, events) = build_events(&engine, &["//p:app"]).await;
    let err = format!("{:#}", res.expect_err("the run fails"));
    for needle in ["//p:lib", "docker", "resources.docker", UNKNOWN_POOL] {
        assert!(err.contains(needle), "missing {needle:?} in {err}");
    }
    assert!(
        starts(&events).is_empty(),
        "no dep is built: {:?}",
        starts(&events)
    );
    Ok(())
}

const GPU_TARGET: &str = r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {"gpu": 1})"#;

#[tokio::test]
async fn zero_capacity_pool_errors_at_admission_naming_the_override() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(ws.path(), "p", GPU_TARGET);
    let engine = engine(ws.path(), caps(&[("gpu", 0)]))?;
    let (res, events) = build_events(&engine, &["//p:t"]).await;
    let err = format!("{:#}", res.expect_err("a pool at capacity 0 fails the run"));
    for needle in [
        "//p:t acquires gpu, but pool gpu has capacity 0",
        "--resource gpu=<n>",
        "HEPH_RESOURCE_GPU=<n>",
        "resources: {gpu: <n>} in .hephconfig",
    ] {
        assert!(err.contains(needle), "missing {needle:?} in {err}");
    }
    assert!(
        starts(&events).is_empty(),
        "fails before the target runs: {:?}",
        starts(&events)
    );
    Ok(())
}

/// `heph validate`'s link walk (get_def, then link) passes on a pool at capacity
/// 0. The pool exists, and a run can set its capacity.
#[tokio::test]
async fn validate_passes_with_a_zero_capacity_pool() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(ws.path(), "p", GPU_TARGET);
    let engine = engine(ws.path(), caps(&[("gpu", 0)]))?;
    let rs = engine.new_state();
    let def = Arc::clone(&engine)
        .get_def(rs.clone(), &parse_addr("//p:t")?)
        .await?;
    Arc::clone(&engine)
        .link(rs, Arc::clone(&def.target_def))
        .await?;
    Ok(())
}

/// A per-run override of the config's 0 lets the target run. `--resource gpu=1`
/// and `HEPH_RESOURCE_GPU=1` both resolve to it in `Config.resources`.
#[tokio::test]
async fn override_lifts_a_zero_capacity_pool() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(ws.path(), "p", GPU_TARGET);
    let engine = engine(ws.path(), caps(&[("gpu", 1)]))?;
    let (res, events) = build_events(&engine, &["//p:t"]).await;
    res?;
    assert_eq!(starts(&events), vec!["//p:t"]);
    Ok(())
}

/// The declaration reaches no hash. A rebuild after an edit of `resources` is a
/// cache hit with the same `hashin`.
#[tokio::test]
async fn changing_resources_keeps_the_cache_hit() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let t = |cpu: u32| {
        format!(
            r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {{"cpu": {cpu}, "docker": 1}})"#
        )
    };
    let capacities = &[("cpu", 4 * MICROS), ("docker", 2)];
    let addr = parse_addr("//p:t")?;

    write_build(ws.path(), "p", &t(1));
    let first = engine(ws.path(), caps(capacities))?;
    let (res, events) = build_events(&first, &["//p:t"]).await;
    res?;
    assert_eq!(starts(&events), vec!["//p:t"], "the first build runs");
    let before = Arc::clone(&first)
        .meta(first.new_state(), &addr)
        .await?
        .hashin;

    write_build(ws.path(), "p", &t(2));
    let second = engine(ws.path(), caps(capacities))?;
    let def = Arc::clone(&second)
        .get_def(second.new_state(), &addr)
        .await?;
    assert_eq!(
        def.target_def.demand.declared("cpu"),
        Some(2 * MICROS),
        "the edit reached the def"
    );
    let (res, events) = build_events(&second, &["//p:t"]).await;
    res?;
    assert!(
        starts(&events).is_empty(),
        "an edited declaration must not rebuild: {:?}",
        starts(&events)
    );
    let after = Arc::clone(&second)
        .meta(second.new_state(), &addr)
        .await?
        .hashin;
    assert_eq!(before, after);
    Ok(())
}

/// A `relocate` (an in-process driver) declaring `cpu: 2` takes the pool: on a
/// 2-cpu pool it queues behind a running `cpu: 1` target, then runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn relocate_target_with_resources_reserves_and_runs() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            r#"{}
target(name = "leaf", driver = "bash", run = "echo leaf > $OUT", out = "leaf.txt", resources = {{"cpu": 0}})
target(name = "g", driver = "relocate", dep = "//p:leaf", prefix = "moved", resources = {{"cpu": 2}})
"#,
            gated("a", &gate, r#"{"cpu": 1}"#)
        ),
    );
    let engine = engine(ws.path(), caps(&[("cpu", 2 * MICROS)]))?;
    let def = Arc::clone(&engine)
        .get_def(engine.new_state(), &parse_addr("//p:g")?)
        .await?;
    assert_eq!(def.target_def.demand.declared("cpu"), Some(2 * MICROS));

    // `a` first, so `g` is the one that waits.
    let trace: Vec<_> = first_then_second(&engine, "//p:a", MICROS, "//p:g", &gate)
        .await?
        .into_iter()
        .filter(|(_, addr)| addr != "//p:leaf")
        .collect();
    assert_eq!(
        trace,
        vec![
            ("start", "//p:a".to_string()),
            ("end", "//p:a".to_string()),
            ("start", "//p:g".to_string()),
            ("end", "//p:g".to_string()),
        ],
        "g waited for a's cpu"
    );
    // `g` spawns no process, so its allotment reaches no env. Its output is the
    // dep's bytes, unchanged.
    assert_eq!(output(&engine, "//p:g").await?, "leaf");
    Ok(())
}

/// The engine replaces a group by its members in each consumer. The group never
/// executes, so it reserves nothing: a build of it starts only its members.
#[tokio::test]
async fn a_group_never_executes() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "leaf", driver = "bash", run = "echo leaf > $OUT", out = "leaf.txt")
target(name = "g", driver = "group", deps = ["//p:leaf"])
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", MICROS)]))?;
    let (res, events) = build_events(&engine, &["//p:g"]).await;
    res?;
    assert_eq!(starts(&events), vec!["//p:leaf"], "g never executes");
    assert_eq!(output(&engine, "//p:g").await?, "leaf");
    Ok(())
}

/// `${resource:memory}` with no memory declared is refused when the def is
/// linked. A cache hit then cannot hide the error after somebody removes the
/// declaration. With a declaration, the reference is accepted.
#[tokio::test]
async fn memory_reference_without_memory_is_a_def_time_error() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "bad", driver = "bash", run = "echo $M > $OUT", out = "b.txt", env = {"M": "${resource:memory}"})
target(name = "zero", driver = "bash", run = "echo $M > $OUT", out = "z.txt", env = {"M": "${resource:memory}"}, resources = {"memory": 0})
target(name = "cpu_only", driver = "bash", run = "echo $M > $OUT", out = "c.txt", env = {"M": "${resource:cpu}"})
target(name = "ok", driver = "bash", run = "echo $M > $OUT", out = "o.txt", env = {"M": "${resource:memory}"}, resources = {"memory": "1K"})
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", MICROS), ("memory", 1 << 20)]))?;
    for name in ["bad", "zero"] {
        let err = Arc::clone(&engine)
            .get_def(engine.new_state(), &parse_addr(&format!("//p:{name}"))?)
            .await
            .err()
            .unwrap_or_else(|| panic!("{name}: refused at link"));
        let msg = format!("{err:#}");
        assert!(msg.contains(&format!("//p:{name}")), "{msg}");
        let why = if name == "zero" {
            "declares memory: 0"
        } else {
            "reserves no memory"
        };
        assert!(msg.contains(why), "{msg}");
        assert!(msg.contains("env.M"), "{msg}");
    }
    assert_eq!(output(&engine, "//p:cpu_only").await?, "1");
    assert_eq!(output(&engine, "//p:ok").await?, "1024");
    Ok(())
}

/// `heph inspect def` serialises the def, and `resources` is on it as written. A
/// target that declares nothing prints no `resources` key.
#[tokio::test]
async fn inspect_def_prints_resources() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {"cpu": 0.5, "memory": "1G", "docker": 1})
target(name = "plain", driver = "bash", run = "echo t > $OUT", out = "t.txt")
"#,
    );
    let engine = engine(ws.path(), caps(&[("docker", 1)]))?;
    let def = Arc::clone(&engine)
        .get_def(engine.new_state(), &parse_addr("//p:t")?)
        .await?;
    let json = serde_json::to_value(&*def.target_def)?;
    assert_eq!(
        json.get("resources"),
        Some(&serde_json::json!({"cpu": "0.5", "docker": "1", "memory": "1G"})),
        "{json}"
    );
    let plain = Arc::clone(&engine)
        .get_def(engine.new_state(), &parse_addr("//p:plain")?)
        .await?;
    let json = serde_json::to_value(&*plain.target_def)?;
    assert!(json.get("resources").is_none(), "{json}");
    Ok(())
}

/// `heph validate`'s link walk reports an unknown pool with the message
/// that names the fix.
#[tokio::test]
async fn validate_reports_an_unknown_pool() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo t > $OUT", out = "t.txt", resources = {"docker": 1})"#,
    );
    let engine = engine(ws.path(), caps(&[("gpu", 0)]))?;
    let rs = engine.new_state();
    let res = async {
        let def = Arc::clone(&engine)
            .get_def(rs.clone(), &parse_addr("//p:t")?)
            .await?;
        Arc::clone(&engine)
            .link(rs.clone(), Arc::clone(&def.target_def))
            .await?;
        anyhow::Ok(())
    }
    .await;
    let err = format!("{:#}", res.expect_err("validate reports it"));
    assert!(
        err.contains(
            "//p:t declares resources.docker, but docker is not a pool: add resources: {docker: <n>} to .hephconfig, or --resource docker=<n> for one run (known: cpu, gpu, memory)"
        ),
        "{err}"
    );
    Ok(())
}

/// `(declared, reserved)` of `addr`'s `ExecuteStart`.
type Announced = (Option<BTreeMap<String, u64>>, Option<BTreeMap<String, u64>>);

fn announced(events: &[BuildEvent], addr: &str) -> Option<Announced> {
    events.iter().find_map(|e| match &e.kind {
        BuildEventKind::ExecuteStart {
            addr: a,
            declared,
            reserved,
            ..
        } if a == addr => Some((declared.clone(), reserved.clone())),
        _ => None,
    })
}

/// `RequestConfig` announces the capacity of every pool, and `max_workers`, the
/// cpu capacity in CPUs. `ExecuteStart` carries what the target declared and what
/// it was granted. The grant is clamped to the pool, and is `cpu: 1` for a target
/// that declares nothing. Each run also holds a `sandbox` slot, which belongs to
/// the engine and is never part of `reserved`.
#[tokio::test]
async fn request_config_announces_pools_and_execute_start_reserved() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "big", driver = "bash", run = "echo big > $OUT", out = "big.txt", resources = {"cpu": 16})
target(name = "plain", driver = "bash", run = "echo plain > $OUT", out = "plain.txt")
"#,
    );
    let engine = engine(
        ws.path(),
        caps(&[("cpu", 4 * MICROS), ("memory", 8 << 30), ("docker", 2)]),
    )?;
    let (res, events) = build_events(&engine, &["//p:big", "//p:plain"]).await;
    res?;

    let configs: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::RequestConfig {
                max_workers,
                resources,
                ..
            } => Some((*max_workers, resources.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        configs,
        vec![(
            4,
            BTreeMap::from([
                ("cpu".to_string(), Some(4 * MICROS)),
                ("docker".to_string(), Some(2)),
                ("memory".to_string(), Some(8 << 30)),
                // The engine's own, at its default of 4 per cpu.
                ("sandbox".to_string(), Some(16)),
            ])
        )],
        "one RequestConfig, every pool's capacity"
    );

    assert_eq!(
        announced(&events, "//p:big"),
        Some((
            Some(BTreeMap::from([("cpu".to_string(), 16 * MICROS)])),
            Some(BTreeMap::from([("cpu".to_string(), 4 * MICROS)])),
        )),
        "declared as written, reserved clamped to the pool"
    );
    assert_eq!(
        announced(&events, "//p:plain"),
        Some((
            Some(BTreeMap::new()),
            Some(BTreeMap::from([("cpu".to_string(), MICROS)])),
        )),
        "nothing declared, one cpu reserved"
    );
    Ok(())
}

/// An `AdmissionWaitStart`: `(addr, pool, need, free, ahead)`.
type WaitStart = (String, String, u64, u64, u64);

/// The admission-wait events of a stream: each Start, and the addrs of the
/// Ends.
fn admission_waits(events: &[BuildEvent]) -> (Vec<WaitStart>, Vec<String>) {
    let mut starts = Vec::new();
    let mut ends = Vec::new();
    for e in events {
        match &e.kind {
            BuildEventKind::AdmissionWaitStart {
                addr,
                pool,
                need,
                free,
                ahead,
                ..
            } => starts.push((addr.clone(), pool.clone(), *need, *free, *ahead)),
            BuildEventKind::AdmissionWaitEnd { addr } => ends.push(addr.clone()),
            _ => {}
        }
    }
    (starts, ends)
}

/// A wait past the notice threshold is announced as
/// `AdmissionWaitStart { pool, need, free, ahead }`. An `AdmissionWaitEnd` follows
/// it before the target's `ExecuteStart`. With three `cpu: 1` targets on a 1-cpu
/// pool, one runs and the other two wait, one behind the other. A run that does
/// not wait announces nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admission_wait_is_announced_past_the_notice_threshold() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            "{}{}{}",
            gated("a", &gate, r#"{"cpu": 1}"#),
            gated("b", &gate, r#"{"cpu": 1}"#),
            gated("c", &gate, r#"{"cpu": 1}"#)
        ),
    );
    let engine = engine_with_notice(
        ws.path(),
        caps(&[("cpu", MICROS)]),
        Some(Duration::from_millis(50)),
    )?;

    let (tx, mut rx): (_, EventReceiver) = tokio::sync::mpsc::unbounded_channel();
    let task = tokio::spawn(build(
        Arc::clone(&engine),
        ["//p:a", "//p:b", "//p:c"].map(String::from).to_vec(),
        Some(tx),
    ));
    let mut events = Vec::new();
    let start = Instant::now();
    // Both waiters announced while the gate is closed.
    while admission_waits(&events).0.len() < 2 && !task.is_finished() && start.elapsed() < DEADLINE
    {
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (gated_starts, _) = admission_waits(&events);
    let started_while_gated = starts(&events).len();
    std::fs::write(&gate, "")?;
    tokio::time::timeout(DEADLINE, task).await???;
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }

    assert_eq!(
        started_while_gated, 1,
        "one target ran while the gate was shut"
    );
    let mut seen: Vec<(String, u64, u64, u64)> = gated_starts
        .iter()
        .map(|(_, pool, need, free, ahead)| (pool.clone(), *need, *free, *ahead))
        .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            ("cpu".to_string(), MICROS, 0, 0),
            ("cpu".to_string(), MICROS, 0, 1),
        ],
        "the head waits with nothing ahead, the next behind it: {gated_starts:?}"
    );

    let (all_starts, mut ends) = admission_waits(&events);
    let mut waited: Vec<String> = all_starts.into_iter().map(|s| s.0).collect();
    waited.sort();
    ends.sort();
    assert_eq!(waited, ends, "every Start has its End");
    for addr in &waited {
        let pos =
            |want: &dyn Fn(&BuildEventKind) -> bool| events.iter().position(|e| want(&e.kind));
        let end = pos(&|k| matches!(k, BuildEventKind::AdmissionWaitEnd { addr: a } if a == addr));
        let exec = pos(&|k| matches!(k, BuildEventKind::ExecuteStart { addr: a, .. } if a == addr));
        assert!(
            end.is_some() && end < exec,
            "{addr}: the wait ends before the execute starts ({end:?}, {exec:?})"
        );
    }

    // With room for every target, nothing is announced.
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "x", driver = "bash", run = "echo x > $OUT", out = "x.txt", resources = {"cpu": 1})
target(name = "y", driver = "bash", run = "echo y > $OUT", out = "y.txt", resources = {"cpu": 1})
"#,
    );
    let engine = engine_with_notice(
        ws.path(),
        caps(&[("cpu", 4 * MICROS)]),
        Some(Duration::from_millis(50)),
    )?;
    let (res, events) = build_events(&engine, &["//p:x", "//p:y"]).await;
    res?;
    assert_eq!(
        admission_waits(&events),
        (vec![], vec![]),
        "an uncontended run announces no wait"
    );
    Ok(())
}

/// A `MakeWriter` into a shared buffer, for capturing log lines in-test.
#[derive(Clone, Default)]
pub(crate) struct Captured(pub(crate) Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0
            .lock()
            .map_err(|e| std::io::Error::other(e.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The clamp is logged at `info` once per addr per request, however many
/// dependents reach the clamped target. The test uses a current-thread runtime so
/// that the thread-local subscriber sees every engine task.
#[tokio::test]
async fn clamp_is_logged_once_per_addr_per_request() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "big", driver = "bash", run = "echo big > $OUT", out = "big.txt", resources = {"cpu": 16})
target(name = "a", driver = "bash", run = "echo a > $OUT", out = "a.txt", deps = ["//p:big"])
target(name = "b", driver = "bash", run = "echo b > $OUT", out = "b.txt", deps = ["//p:big"])
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    let log = Captured::default();
    let writer = log.clone();
    let res = {
        // The test holds a second live dispatcher. With only one, tracing-core
        // caches a callsite's interest from the thread that registers it first.
        // Under `cargo test` that is often another test's thread with no
        // subscriber, so the clamp line would be cached as "never" and lost
        // here. With two, interest comes from every live dispatcher. nextest
        // runs each test in its own process and does not have the problem.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let _guard = hcore::blocking::set_default(
            &tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(tracing_subscriber::filter::LevelFilter::DEBUG)
                .finish()
                .into(),
        );
        build_events(&engine, &["//p:a", "//p:b"]).await.0
    };
    res?;
    let text = String::from_utf8(log.0.lock().expect("log buffer").clone())?;
    let clamps: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("reservation clamped"))
        .collect();
    assert_eq!(clamps.len(), 1, "one clamp line: {text}");
    let line = clamps.first().copied().unwrap_or_default();
    assert!(line.contains("INFO") && line.contains("//p:big"), "{line}");
    // The grant that the log reports is the run's allotment. The `sandbox` slot
    // that every managed run also takes belongs to the engine, which removes it
    // from the grant before the run.
    let admitted: Vec<&str> = text
        .lines()
        .filter(|l| l.contains("admitted") && l.contains("granted"))
        .collect();
    assert_eq!(admitted.len(), 3, "one admission per target: {text}");
    for l in clamps.iter().chain(&admitted) {
        assert!(l.contains("\"cpu\""), "{l}");
        assert!(!l.contains("sandbox"), "the engine's slot is logged: {l}");
    }
    Ok(())
}

/// `${resource:cpu}` in an `env` value is replaced at run by the run's whole
/// CPUs. The def hash covers the text of the reference, so the key does not move
/// with the capacity that the run was granted.
#[tokio::test]
async fn reference_in_env_is_hashed_as_text_and_expanded_at_run() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = "echo $MAKEFLAGS/$RT > $OUT", out = "t.txt", env = {"MAKEFLAGS": "-j${resource:cpu}"}, runtime_env = {"RT": "rt${resource:cpu}"}, resources = {"cpu": 3})"#,
    );
    let four = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    assert_eq!(output(&four, "//p:t").await?, "-j3/rt3");
    let one = engine(ws.path(), caps(&[("cpu", MICROS)]))?;
    assert_eq!(hashin(&four, "//p:t").await?, hashin(&one, "//p:t").await?);
    Ok(())
}

/// The transitive `env` of a dependency takes no deferred reference of any kind,
/// `${resource:}` included. The dependent gets a link error that names the
/// variable. The text never reaches the process.
#[tokio::test]
async fn deferred_reference_in_transitive_env_is_refused() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "src", driver = "bash", run = "echo x > $OUT", out = "s.txt")
target(name = "res", driver = "bash", run = "echo x > $OUT", out = "r.txt",
       transitive = {"env": {"MAKEFLAGS": "-j${resource:cpu}"}})
target(name = "rd", driver = "bash", run = "echo x > $OUT", out = "rd.txt",
       transitive = {"env": {"R": "${read://p:src}"}})
target(name = "sr", driver = "bash", run = "echo x > $OUT", out = "sr.txt",
       transitive = {"env": {"S": "${src://p:src}"}})
target(name = "c_res", driver = "bash", run = "echo x > $OUT", out = "c1.txt",
       deps = ["//p:res"], resources = {"cpu": 2})
target(name = "c_rd", driver = "bash", run = "echo x > $OUT", out = "c2.txt", deps = ["//p:rd"])
target(name = "c_sr", driver = "bash", run = "echo x > $OUT", out = "c3.txt", deps = ["//p:sr"])
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    for (addr, name, reference) in [
        ("//p:c_res", "MAKEFLAGS", "${resource:cpu}"),
        ("//p:c_rd", "R", "${read://p:src}"),
        ("//p:c_sr", "S", "${src://p:src}"),
    ] {
        assert_has(
            &link_error(&engine, addr).await?,
            &[
                &format!("`transitive` has a reference in `env.{name}`, `{reference}`"),
                "Put the value in the consumer's own options.",
            ],
        );
    }
    Ok(())
}

/// heph does not own a reference whose argument is not pool-shaped
/// (`[a-z][a-z0-9_]{0,63}`). Its text reaches the target's environment unchanged,
/// like any other `${…}` that heph does not own, beside a real reference too.
#[tokio::test]
async fn non_pool_shaped_resource_reference_passes_through() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = 'echo "$X" > $OUT', out = "t.txt", env = {"X": "${resource:CPU} ${resource:-x} ${resource:1gpu} ${resource:cpu}"}, resources = {"cpu": 2})"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    assert_eq!(
        output(&engine, "//p:t").await?,
        "${resource:CPU} ${resource:-x} ${resource:1gpu} 2"
    );
    Ok(())
}

/// A nested shell brace form (`${A:-${B}}`) is the shell's: the target builds,
/// bash expands it, and a real reference in the same string still resolves.
#[tokio::test]
async fn nested_shell_brace_form_reaches_bash_untouched() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"target(name = "t", driver = "bash", run = 'B=b; echo "${A:-${B}} -j${resource:cpu}" > $OUT', out = "t.txt", resources = {"cpu": 2})"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    assert_eq!(output(&engine, "//p:t").await?, "b -j2");
    Ok(())
}

/// Custom pools in other units. The amount of a `bytes` pool is read as a size
/// and rendered in bytes. A fraction of a `cpu`-unit pool is rendered rounded up.
/// An amount that the pool's unit refuses is a link error that names the target,
/// the pool and the unit.
#[tokio::test]
async fn custom_pools_read_and_render_in_their_unit() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "vram", driver = "bash", run = "echo $V > $OUT", out = "v.txt",
       env = {"V": "${resource:vram}"}, resources = {"vram": "8G"})
target(name = "slots", driver = "bash", run = "echo $S > $OUT", out = "s.txt",
       env = {"S": "${resource:slots}"}, resources = {"slots": 0.5})
target(name = "half_gpu", driver = "bash", run = "echo x > $OUT", out = "g.txt",
       resources = {"gpu": 0.5})
"#,
    );
    let mut pools = caps(&[("cpu", 4 * MICROS), ("gpu", 2)]);
    for (name, unit, capacity) in [
        ("vram", Unit::Bytes, 16u64 << 30),
        ("slots", Unit::Cpu, 2 * MICROS),
    ] {
        pools.insert(
            PoolName::try_from(name.to_string())?,
            PoolSpec {
                unit,
                capacity: Some(Capacity::Amount(capacity)),
            },
        );
    }
    let engine = engine(ws.path(), pools)?;
    assert_eq!(output(&engine, "//p:vram").await?, "8589934592");
    assert_eq!(output(&engine, "//p:slots").await?, "1");
    assert_has(
        &link_error(&engine, "//p:half_gpu").await?,
        &["//p:half_gpu", "resources.gpu", "count", "\"0.5\""],
    );
    Ok(())
}

/// A target reserves what the driver's `parse` returned. An `apply_transitive`
/// that rebuilds the def without `resources`, as a loaded plugin's may, does not
/// drop the declaration.
#[tokio::test]
async fn resources_survive_apply_transitive() -> anyhow::Result<()> {
    struct DropsResources(pluginexec::Driver);
    #[async_trait::async_trait]
    impl heph::engine::driver_managed::ManagedDriver for DropsResources {
        fn config(
            &self,
            _req: hplugin::driver::ConfigRequest,
        ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "drops".to_string(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            heph::engine::driver_managed::ManagedDriver::schema(&self.0)
        }
        async fn parse(
            &self,
            req: hplugin::driver::ParseRequest,
            ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> anyhow::Result<hplugin::driver::ParseResponse> {
            heph::engine::driver_managed::ManagedDriver::parse(&self.0, req, ctoken).await
        }
        async fn apply_transitive(
            &self,
            req: hplugin::driver::ApplyTransitiveRequest,
            ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
            let mut res =
                heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.0, req, ctoken)
                    .await?;
            res.target_def.resources = Default::default();
            Ok(res)
        }
        async fn run<'a, 'io>(
            &self,
            req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
            ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
            heph::engine::driver_managed::ManagedDriver::run(&self.0, req, ctoken).await
        }
    }

    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "tool", driver = "drops", run = "echo x > $OUT", out = "tool.txt",
       transitive = {"env": {"T": "t"}})
target(name = "c", driver = "drops", run = "echo $G > $OUT", out = "c.txt", deps = ["//p:tool"],
       env = {"G": "${resource:gpu}"}, resources = {"gpu": 2})
"#,
    );
    let mut e = Engine::new(Config {
        resources: caps(&[("cpu", 4 * MICROS), ("gpu", 2)]),
        ..Config::for_tests(ws.path().to_path_buf())
    })?;
    let r = ws.path().to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| {
        Box::new(DropsResources(
            pluginexec::Driver::new_bash().with_host_path(),
        ))
    })?;
    let engine = Arc::new(e);
    engine.install_exec_runner_host();
    let def = Arc::clone(&engine)
        .get_def(engine.new_state(), &parse_addr("//p:c")?)
        .await?;
    assert_eq!(def.target_def.resources.declared("gpu"), Some("2"));
    assert_eq!(def.target_def.demand.declared("gpu"), Some(2));
    assert_eq!(output(&engine, "//p:c").await?, "2");
    Ok(())
}

/// The managed layer completes a value that names a `${src://…}` once the
/// artifact is staged. It substitutes a `${resource:…}` beside it in the same
/// pass, from the same allotment.
#[tokio::test]
async fn reference_beside_a_src_reference_is_substituted_in_one_pass() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    write_build(
        ws.path(),
        "p",
        r#"
target(name = "cfg", driver = "bash", run = "echo c > $OUT", out = "cfg.txt")
target(name = "t", driver = "bash", out = "t.txt", resources = {"cpu": 2},
       env = {"X": "${src://p:cfg}:${resource:cpu}"},
       run = 'test -f "${X%:*}" && echo "${X##*:}" > $OUT')
"#,
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS)]))?;
    assert_eq!(output(&engine, "//p:t").await?, "2");
    Ok(())
}

/// How a run cancelled while queued on `cpu` left the queue.
struct CancelledWhileQueued {
    /// The request's own outcome: its error, or the batch's error count.
    ended: anyhow::Result<usize>,
    failures: Vec<Arc<heph::engine::error::TargetFailure>>,
    /// What the pool looked like once the cancelled run had left, while the
    /// holder still ran.
    after: ResourceSnapshot,
    events: Vec<BuildEvent>,
}

/// `//p:busy` holds the only CPU behind a closed gate, and `//p:parked` queues
/// for that CPU in its own request. The request is cancelled once the snapshot
/// shows `//p:parked` queued and, with a `notice`, once its wait was announced.
/// The gate stays closed until the cancelled run has ended, so the CPU is never
/// free. That the run ends at all proves that it did not wait for the CPU.
async fn cancel_while_queued_on_cpu(
    notice: Option<Duration>,
) -> anyhow::Result<CancelledWhileQueued> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            "{}{}",
            gated("busy", &gate, r#"{"cpu": 1}"#),
            gated("parked", &gate, r#"{"cpu": 1}"#)
        ),
    );
    let engine = engine_with_notice(ws.path(), caps(&[("cpu", MICROS)]), notice)?;

    let busy = tokio::spawn(build(Arc::clone(&engine), vec!["//p:busy".into()], None));
    let start = Instant::now();
    while engine
        .resource_snapshot()
        .is_none_or(|s| held(&s, "cpu") < MICROS)
    {
        anyhow::ensure!(
            !busy.is_finished() && start.elapsed() < DEADLINE,
            "busy never held the cpu"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let (tx, mut rx): (_, EventReceiver) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let parked = tokio::spawn({
        let (engine, rs) = (Arc::clone(&engine), Arc::clone(&rs));
        async move {
            let m = Matcher::Addr(parse_addr("//p:parked")?);
            Arc::clone(&engine)
                .result(rs, &m, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(|batch| batch.errors.len())
        }
    });
    let mut events = Vec::new();
    let start = Instant::now();
    loop {
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }
        let queued = engine
            .resource_snapshot()
            .is_some_and(|s| s.main.queued == 1);
        let announced = notice.is_none() || !admission_waits(&events).0.is_empty();
        if queued && announced {
            break;
        }
        anyhow::ensure!(
            !parked.is_finished() && start.elapsed() < DEADLINE,
            "parked never queued for the cpu (snapshot {:?})",
            engine.resource_snapshot()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    rs.ctoken().cancel();
    let ended = tokio::time::timeout(DEADLINE, parked)
        .await
        .map_err(|_elapsed| anyhow::anyhow!("a run cancelled while queued on cpu hung"))??;
    anyhow::ensure!(
        !busy.is_finished(),
        "busy ended before the gate opened, so the cpu may have come back"
    );
    let after = engine
        .resource_snapshot()
        .ok_or_else(|| anyhow::anyhow!("no pool snapshot"))?;
    let failures = rs.take_failures();
    drop(rs);
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }

    std::fs::write(&gate, "")?;
    tokio::time::timeout(DEADLINE, busy).await???;
    Ok(CancelledWhileQueued {
        ended,
        failures,
        after,
        events,
    })
}

/// Asserts that the cancelled run ended as a cancellation, recorded no failure,
/// and left the queue without holding anything. Only `//p:busy` holds a CPU.
fn assert_left_as_a_cancellation(c: &CancelledWhileQueued) {
    match &c.ended {
        Err(e) => assert!(hplugin::error::is_cancelled(e), "{e:#}"),
        Ok(errors) => assert!(*errors > 0, "a cancelled run did not succeed"),
    }
    for f in &c.failures {
        assert!(
            f.record.cancelled,
            "{} recorded a failure, not a cancellation: {}",
            f.addr.format(),
            crate::common::failure_text(f)
        );
    }
    assert_eq!(c.after.main.queued, 0, "left the queue: {:?}", c.after);
    assert_eq!(held(&c.after, "cpu"), MICROS, "only busy's cpu is out");
    assert_eq!(held(&c.after, "sandbox"), 1, "only busy's sandbox is out");
    assert!(
        starts(&c.events).is_empty(),
        "the cancelled run never started: {:?}",
        starts(&c.events)
    );
}

/// A run cancelled while it waits for cpu leaves the queue at once, as a
/// cancellation, although the cpu is never free. The wait is under the notice
/// threshold, so nothing is announced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_cancelled_while_queued_on_cpu_leaves_at_once() -> anyhow::Result<()> {
    let c = cancel_while_queued_on_cpu(None).await?;
    assert_left_as_a_cancellation(&c);
    assert_eq!(
        admission_waits(&c.events),
        (vec![], vec![]),
        "a wait under the notice threshold announces nothing"
    );
    Ok(())
}

/// When a cancellation ends an announced wait, an `AdmissionWaitEnd` closes it.
/// Without this, a consumer of the events would keep showing that the cancelled
/// run waits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_announced_wait_on_cpu_is_closed() -> anyhow::Result<()> {
    let c = cancel_while_queued_on_cpu(Some(Duration::from_millis(20))).await?;
    assert_left_as_a_cancellation(&c);
    let (waits, ends) = admission_waits(&c.events);
    let waited: Vec<(&str, &str)> = waits
        .iter()
        .map(|(addr, pool, ..)| (addr.as_str(), pool.as_str()))
        .collect();
    assert_eq!(waited, [("//p:parked", "cpu")], "{waits:?}");
    assert_eq!(ends, ["//p:parked"]);
    let pos = |want: &dyn Fn(&BuildEventKind) -> bool| c.events.iter().position(|e| want(&e.kind));
    let start = pos(&|k| matches!(k, BuildEventKind::AdmissionWaitStart { .. }));
    let end = pos(&|k| matches!(k, BuildEventKind::AdmissionWaitEnd { .. }));
    assert!(
        start < end,
        "the End follows its Start ({start:?}, {end:?})"
    );
    Ok(())
}

/// How long a run that should start at once may take to end. It is short on
/// purpose. If the run waits for a gate that the test has not opened, the test
/// fails here and not at the timeout of the test runner.
const PASS_DEADLINE: Duration = Duration::from_secs(20);

/// Poll the pool snapshot until `cond` holds. `false` when it has not by
/// `deadline`, or once `gave_up` says there is nothing left to wait for.
async fn snapshot_within(
    engine: &Engine,
    deadline: Duration,
    cond: impl Fn(&ResourceSnapshot) -> bool,
    gave_up: impl Fn() -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        if engine.resource_snapshot().is_some_and(|s| cond(&s)) {
            return true;
        }
        if gave_up() || start.elapsed() > deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Whether the oldest waiter waits on `pool`.
fn head_waits_on(snap: &ResourceSnapshot, pool: &str) -> bool {
    snap.main
        .head
        .as_ref()
        .is_some_and(|h| h.unmet.iter().any(|n| n.pool.as_str() == pool))
}

/// Wait for every build in `builds`, each bounded by [`DEADLINE`].
async fn join_all(
    builds: &mut tokio::task::JoinSet<anyhow::Result<()>>,
    what: &str,
) -> anyhow::Result<()> {
    while let Some(ended) = tokio::time::timeout(DEADLINE, builds.join_next())
        .await
        .map_err(|_elapsed| anyhow::anyhow!("{what} hung past {DEADLINE:?}"))?
    {
        ended??;
    }
    Ok(())
}

/// A waiter that fits what is free starts ahead of the oldest waiter. `hold` has
/// the only `docker` slot behind a closed gate, and `next` queues for that slot.
/// `next` is the oldest waiter and waits for `docker`, with three cpus free.
/// `small` takes a tenth of a cpu and no `docker`, so it takes nothing that `next`
/// lacks. Built as its own request, it ends while the gate is still closed. With
/// a strict FIFO admission it would wait behind `next` until the gate opens, and
/// the test would fail at [`PASS_DEADLINE`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cpu_only_target_runs_while_the_head_waits_on_a_custom_pool() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    write_build(
        ws.path(),
        "p",
        &format!(
            "{}{}{}",
            gated("hold", &gate, r#"{"docker": 1}"#),
            gated("next", &gate, r#"{"docker": 1}"#),
            r#"
target(
    name = "small",
    driver = "bash",
    run = "echo small > $OUT",
    out = "small.txt",
    resources = {"cpu": 0.1},
)
"#,
        ),
    );
    let engine = engine(ws.path(), caps(&[("cpu", 4 * MICROS), ("docker", 1)]))?;

    // The gate opens whatever happens in this block, so a failed step leaves no
    // build waiting on it. The result of the block is checked after that.
    let mut gated_builds = tokio::task::JoinSet::new();
    let seen: anyhow::Result<()> = async {
        // `hold` takes the only docker slot.
        gated_builds.spawn(build(Arc::clone(&engine), vec!["//p:hold".into()], None));
        anyhow::ensure!(
            snapshot_within(&engine, DEADLINE, |s| held(s, "docker") == 1, || false).await,
            "hold never held the docker slot (snapshot {:?})",
            engine.resource_snapshot()
        );
        // A second docker target queues, as the oldest waiter.
        gated_builds.spawn(build(Arc::clone(&engine), vec!["//p:next".into()], None));
        let next_is_the_head =
            |s: &ResourceSnapshot| s.main.queued == 1 && head_waits_on(s, "docker");
        anyhow::ensure!(
            snapshot_within(&engine, DEADLINE, next_is_the_head, || false).await,
            "next never queued for docker (snapshot {:?})",
            engine.resource_snapshot()
        );
        // The cpu-only target runs as its own build.
        let small = build(Arc::clone(&engine), vec!["//p:small".into()], None);
        tokio::time::timeout(PASS_DEADLINE, small)
            .await
            .map_err(|_elapsed| {
                anyhow::anyhow!(
                    "small fits the free cpu and takes no docker, and still waited \
                     {PASS_DEADLINE:?} behind the head (snapshot {:?})",
                    engine.resource_snapshot()
                )
            })??;
        let after = engine
            .resource_snapshot()
            .ok_or_else(|| anyhow::anyhow!("no pool snapshot"))?;
        anyhow::ensure!(
            next_is_the_head(&after) && held(&after, "docker") == 1,
            "small ended, but not while the head waited on docker: {after:?}"
        );
        anyhow::ensure!(
            gated_builds.try_join_next().is_none(),
            "a gated build ended before the gate opened"
        );
        Ok(())
    }
    .await;
    std::fs::write(&gate, "")?;
    let ended = join_all(&mut gated_builds, "a gated build").await;
    seen?;
    ended
}

/// One step of [`a_wide_target_starts_after_exactly_its_patience`]'s chains:
/// a `cpu: 1` bash target after `dep` that marks its own start in `dir`,
/// then runs until the file `until` is there, or `drain` is.
fn zipper_step(name: &str, dep: Option<&str>, dir: &Path, until: Option<&str>) -> String {
    let dir = dir.display();
    let deps = dep.map_or_else(String::new, |d| format!(r#"deps = {{"d": ["//p:{d}"]}},"#));
    let wait = until.map_or_else(String::new, |u| {
        format!("while [ ! -e '{dir}/{u}' ] && [ ! -e '{dir}/drain' ]; do sleep 0.02; done; ")
    });
    format!(
        r#"
target(
    name = "{name}",
    driver = "bash",
    run = ": > '{dir}/{name}'; {wait}echo {name} > $OUT",
    out = "{name}.txt",
    {deps}
    resources = {{"cpu": 1}},
)
"#
    )
}

/// The oldest waiter is overtaken by exactly its patience, then the pool drains
/// for it. The pool has two cpus (what `-j 2` resolves to). There are two chains
/// of `cpu: 1` steps, `a1..a10` and `b1..b10`. `wide` needs both cpus and is
/// submitted once `a1` and `b1` hold them. Every later step fits the one cpu that
/// its predecessor freed, so each start takes a cpu that `wide` needs and is
/// charged to `wide`'s patience. `wide` starts after min(16 × 2, 4 × 2) = 8 cpus,
/// which is eight steps. A strict FIFO would start none of the steps ahead of it,
/// and an unbounded first fit would start all eighteen.
///
/// The steps of the two chains wait for each other, so the count does not depend
/// on timing. `a1` runs until the gate opens. Each `b` step runs until the next
/// `a` step has started, and each later `a` step until the `b` step with the same
/// number has. One step therefore always holds a cpu, so `wide` can never fit
/// early because both chains are between steps. The steps start in one order,
/// `a2 b2 a3 b3 …`. Once a step that fits the free cpu stays queued behind
/// `wide`, the test opens `drain`, which ends every wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wide_target_starts_after_exactly_its_patience() -> anyhow::Result<()> {
    const STEPS: usize = 10;
    let ws = tempfile::tempdir()?;
    let files = tempfile::tempdir()?;
    let dir = files.path();
    let mut content = String::from(
        r#"
target(
    name = "wide",
    driver = "bash",
    run = "echo wide > $OUT",
    out = "wide.txt",
    resources = {"cpu": 2},
)
"#,
    );
    for k in 1..=STEPS {
        let a_dep = (k > 1).then(|| format!("a{}", k - 1));
        let b_dep = (k > 1).then(|| format!("b{}", k - 1));
        let a_until = if k == 1 {
            "open".to_string()
        } else {
            format!("b{k}")
        };
        // The last `b` step has no `a` step to wait for. If the admission were
        // an unbounded first fit, the chains would run to their end and not hang.
        let b_until = (k < STEPS).then(|| format!("a{}", k + 1));
        content.push_str(&zipper_step(
            &format!("a{k}"),
            a_dep.as_deref(),
            dir,
            Some(&a_until),
        ));
        content.push_str(&zipper_step(
            &format!("b{k}"),
            b_dep.as_deref(),
            dir,
            b_until.as_deref(),
        ));
    }
    write_build(ws.path(), "p", &content);
    // The `sandbox` pool has room for every sandbox of the test, so a step waits
    // on cpu only and is charged for cpu only.
    let engine = engine(ws.path(), caps(&[("cpu", 2 * MICROS), ("sandbox", 64)]))?;

    // Both requests send into one channel. A step sends its `ExecuteStart` before
    // it runs, and `wide` is granted only once every step started ahead of it has
    // ended. So the stream shows correctly which steps started before `wide`.
    let (tx, mut rx): (_, EventReceiver) = tokio::sync::mpsc::unbounded_channel();
    let mut builds = tokio::task::JoinSet::new();
    let seen: anyhow::Result<()> = async {
        let chains = builds.spawn(build(
            Arc::clone(&engine),
            vec![format!("//p:a{STEPS}"), format!("//p:b{STEPS}")],
            Some(tx.clone()),
        ));
        let both_cpus_held = |s: &ResourceSnapshot| held(s, "cpu") == 2 * MICROS;
        anyhow::ensure!(
            snapshot_within(&engine, DEADLINE, both_cpus_held, || false).await,
            "a1 and b1 never held both cpus (snapshot {:?})",
            engine.resource_snapshot()
        );
        builds.spawn(build(
            Arc::clone(&engine),
            vec!["//p:wide".into()],
            Some(tx),
        ));
        anyhow::ensure!(
            snapshot_within(&engine, DEADLINE, |s| s.main.queued == 1, || false).await,
            "wide never queued for the cpus (snapshot {:?})",
            engine.resource_snapshot()
        );
        std::fs::write(dir.join("open"), "")?;
        // Wait for a step that fits the free cpu but stays queued behind `wide`:
        // nothing more is admitted ahead of `wide`. This is not asserted, because
        // the starts checked below show what happened.
        snapshot_within(
            &engine,
            PASS_DEADLINE,
            |s| s.main.queued == 2 && held(s, "cpu") == MICROS,
            || chains.is_finished(),
        )
        .await;
        Ok(())
    }
    .await;
    std::fs::write(dir.join("open"), "")?;
    std::fs::write(dir.join("drain"), "")?;
    let ended = join_all(&mut builds, "a build").await;
    seen?;
    ended?;

    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    let trace = starts(&events);
    assert_eq!(trace.len(), 2 * STEPS + 1, "every target ran: {trace:?}");
    let wide_at = trace
        .iter()
        .position(|a| *a == "//p:wide")
        .expect("wide started");
    // `a1` and `b1` held the cpus before `wide` was submitted. Nothing else could
    // start until the gate opened, which was after `wide` queued. `a1` and `b1`
    // are left out by name, so the count does not depend on when a start was
    // observed.
    let ahead: Vec<&str> = trace
        .iter()
        .take(wide_at)
        .copied()
        .filter(|a| !matches!(*a, "//p:a1" | "//p:b1"))
        .collect();
    assert_eq!(
        ahead,
        [
            "//p:a2", "//p:b2", "//p:a3", "//p:b3", "//p:a4", "//p:b4", "//p:a5", "//p:b5"
        ],
        "exactly min(16 × 2, 4 × 2) = 8 steps start between wide queuing and starting \
         (all starts: {trace:?})"
    );
    Ok(())
}
