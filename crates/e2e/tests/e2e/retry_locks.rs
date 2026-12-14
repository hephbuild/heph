#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! What a retried target holds between its attempts, end to end
//! (engine-retry I2, I6, D8, D10, D12): nothing `execute` acquires. Each
//! retry gives back the scratch slots, the credentials, the execute lock and
//! the pool reservation, waits holding nothing, and takes them again in the
//! execute's own order. The sandbox removal has *run* before the lock goes.
//!
//! Each test watches another run take what the retrier gave back, or proves
//! the order cannot deadlock. A deadlock fails under a timeout, never hangs.
//! The retrier is `engine::fault_driver`'s managed `bash`, failing on demand;
//! its gate holds an attempt so the test can act while it runs.
//!
//! Two engines over one root are two `heph` processes on one home: they share
//! the result, execute and scratch locks (`flock`), not the in-process state.
//! The retrier's caller holds its revision write lock across the attempts,
//! and with it the target's gateway, so no other *build* of the addr, at any
//! hashin, starts before the retrier is done. The other process takes the
//! execute lock directly, as the one run that takes it without the gateway
//! would (a cache hit rebuilt under its riding read), or builds another
//! target that shares the retrier's scratch slot.

use hcore::capacity::PoolSpec;
use hcore::hmemoizer::downcast_chain_ref;
use heph::engine::event::BuildEventKind;
use heph::engine::execute_retry::{RetryOutcome, RetryState};
use heph::engine::fault_driver::{DriverFaults, Fault, FaultDriver};
use heph::engine::request_state::RequestState;
use heph::engine::resource_pool::ResourceSnapshot;
use heph::engine::sandbox_cleaner::RemovalGate;
use heph::engine::{Config, Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hplugin::error::RetryableKind;
use hplugin::provider::PoolName;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Bound on anything that should finish: a deadlock fails the test.
const DEADLINE: Duration = Duration::from_secs(120);

/// One retry, after a wait no test sits out: 60s jittered into its upper
/// half, so never under 30s. What finishes within [`DURING_BACKOFF`] of the
/// failure happened while the retrier waited.
const LONG_BACKOFF: &str = r#"{"max_retries": 1, "backoff": {"initial": "60s", "max": "60s"}}"#;

/// Well inside [`LONG_BACKOFF`]'s shortest wait.
const DURING_BACKOFF: Duration = Duration::from_secs(20);

/// One retry, at once. (`backoff` durations are whole seconds or a duration
/// string in seconds and up; 0 is "no wait".)
const SHORT_BACKOFF: &str = r#"{"max_retries": 1, "backoff": {"initial": 0, "max": 0}}"#;

/// An engine over `root` (its home under it, so two engines over one root
/// share a home) with the buildfile provider, the managed `bash` driver and a
/// `fault` driver run by `faults`, `cpu` cpus and `sandbox` sandbox slots.
/// `setup` registers more, or sets test hooks, before the engine is shared.
fn engine(
    root: &Path,
    faults: &Arc<DriverFaults>,
    cpu: usize,
    sandbox: usize,
    setup: impl FnOnce(&mut Engine) -> anyhow::Result<()>,
) -> anyhow::Result<Arc<Engine>> {
    let mut cfg = Config {
        parallelism: Some(cpu),
        ..Config::for_tests(root.to_path_buf())
    };
    cfg.resources.insert(
        PoolName::sandbox(),
        PoolSpec::from_written(PoolName::SANDBOX, None, Some(&sandbox.to_string()))?,
    );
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
    let f = Arc::clone(faults);
    e.register_managed_driver(move |_| Box::new(FaultDriver::new(f)))?;
    setup(&mut e)?;
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

/// Fails retryably on its first run, which waits at the gate, then passes.
fn retry_once_gated() -> Arc<DriverFaults> {
    Arc::new(
        DriverFaults::new()
            .plan([Fault::Retryable(RetryableKind::Transport)])
            .gate([1]),
    )
}

fn write_build(root: &Path, pkg: &str, content: &str) {
    let dir = root.join(pkg);
    std::fs::create_dir_all(&dir).expect("create pkg dir");
    std::fs::write(dir.join("BUILD"), content).expect("write BUILD");
}

/// An exclusive scratch declaration `//<pkg>:c`.
const SCRATCH: &str = r#"
target(name = "c", driver = "scratch", path = ".cache/c", env = "C", access = "exclusive")
"#;

/// A target `name` on `driver` writing `word` to its output, with `extra`
/// fields (`retry`, `scratch`, …) spliced in.
fn target(name: &str, driver: &str, word: &str, extra: &str) -> String {
    format!(
        r#"
target(
    name = "{name}",
    driver = "{driver}",
    run = "echo {word} > $OUT",
    out = "{name}.txt",
    {extra}
)
"#
    )
}

type Build = tokio::task::JoinHandle<anyhow::Result<String>>;

/// Build `addr` in `rs`, on its own task. Its output's contents, trimmed.
fn spawn_build(engine: &Arc<Engine>, rs: &Arc<RequestState>, addr: &str) -> Build {
    let (engine, rs, addr) = (Arc::clone(engine), Arc::clone(rs), addr.to_owned());
    tokio::spawn(async move {
        let res = Arc::clone(&engine)
            .result_addr(
                rs,
                &parse_addr(&addr)?,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        // Read and dropped here: a held result rides a read lock.
        Ok(crate::common::artifact_string(&res).trim().to_owned())
    })
}

/// Build `addr` in a request of its own and wait for it, bounded.
async fn build(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    finish(
        addr,
        spawn_build(engine, &engine.new_state(), addr),
        DEADLINE,
    )
    .await
}

/// `fut`, or a failure naming `what` once `within` has passed.
async fn within<T>(what: &str, within: Duration, fut: impl Future<Output = T>) -> T {
    match tokio::time::timeout(within, fut).await {
        Ok(v) => v,
        Err(_elapsed) => panic!("{what}: not within {within:?}"),
    }
}

/// Wait until `faults` has started its `n`th run, bounded. A build that
/// ends first (a BUILD error, an early failure) fails the test at once, with
/// its own result, rather than after the deadline.
async fn started(what: &str, faults: &DriverFaults, n: usize, build: &mut Build) {
    racing(what, build, within(what, DEADLINE, faults.started(n))).await;
}

/// `fut`, failing the test at once, with the build's own result, if `build`
/// ends first.
async fn racing<T>(what: &str, build: &mut Build, fut: impl Future<Output = T>) -> T {
    tokio::select! {
        biased;
        v = fut => v,
        res = build => panic!("{what}: the build ended first: {res:?}"),
    }
}

/// The build's own result, once it ended within `limit`.
async fn finish(what: &str, task: Build, limit: Duration) -> anyhow::Result<String> {
    within(what, limit, task)
        .await
        .unwrap_or_else(|e| panic!("{what}: the build task panicked: {e}"))
}

/// The retry state a final failure carries.
fn retry_state(err: &anyhow::Error) -> &RetryState {
    downcast_chain_ref::<RetryState>(err)
        .unwrap_or_else(|| panic!("the failure carries no retry state: {err:#}"))
}

/// A retrier cancelled in its backoff ends promptly as a cancellation, after
/// one attempt.
async fn cancelled_in_backoff(rs: &RequestState, task: Build, faults: &DriverFaults) {
    rs.ctoken().cancel();
    let started = Instant::now();
    let err = match finish("the cancelled retrier", task, DEADLINE).await {
        Ok(out) => panic!("a retrier cancelled in its backoff passed: {out:?}"),
        Err(e) => e,
    };
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "a cancel in the backoff ends it at once, not after the wait: {:?}",
        started.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    let state = retry_state(&err);
    assert_eq!(state.outcome, Some(RetryOutcome::Cancelled), "{state:?}");
    assert_eq!(faults.runs(), 1, "no second attempt after the cancel");
}

fn snapshot(engine: &Engine) -> Option<ResourceSnapshot> {
    engine.resource_snapshot()
}

/// What `pool` holds, in its unit (micro-cpus for `cpu`), 0 when it is
/// absent.
fn held(snap: &ResourceSnapshot, pool: &str) -> u64 {
    snap.main
        .pools
        .iter()
        .find(|p| p.pool.as_str() == pool)
        .map_or(0, |p| p.held)
}

/// Wait until the snapshot satisfies `cond`, or fail naming `what`.
async fn snapshot_until(engine: &Engine, what: &str, cond: impl Fn(&ResourceSnapshot) -> bool) {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let s = snapshot(engine);
        if s.as_ref().is_some_and(&cond) {
            return;
        }
        assert!(Instant::now() < deadline, "never saw {what}: {s:?}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// During the backoff another target takes the cpu, the `sandbox` slot and
/// the exclusive scratch slot the retrier's first attempt held, and the pool
/// is empty meanwhile: the retrier waits holding none of it (I2).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn backoff_frees_everything() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &format!(
            "{SCRATCH}{}{}",
            target(
                "r",
                "fault",
                "r",
                &format!(r#"scratch = ["//p:c"], retry = {LONG_BACKOFF},"#)
            ),
            target("o", "bash", "o", r#"scratch = ["//p:c"],"#),
        ),
    );
    let faults = retry_once_gated();
    // One cpu and one slot: the other target fits only in what the retrier
    // gave back.
    let engine = engine(root, &faults, 1, 1, |_| Ok(()))?;

    let rs_r = engine.new_state();
    let mut r = spawn_build(&engine, &rs_r, "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    // Queued on the scratch slot the first attempt holds.
    let o = spawn_build(&engine, &engine.new_state(), "//p:o");
    faults.open(1);

    let out = finish("the other target, during the backoff", o, DURING_BACKOFF).await?;
    assert_eq!(out, "o");
    assert_eq!(faults.runs(), 1, "the retrier is still in its backoff");
    snapshot_until(&engine, "the pool empty during the backoff", |s| {
        held(s, PoolName::CPU) == 0 && held(s, PoolName::SANDBOX) == 0 && s.main.queued == 0
    })
    .await;
    assert_eq!(faults.runs(), 1, "the retrier is still in its backoff");

    cancelled_in_backoff(&rs_r, r, &faults).await;
    Ok(())
}

/// A driver that is not managed (no sandbox, so no `sandbox` slot) whose run
/// holds its cpu until the test releases it.
struct Hold {
    release: Arc<tokio::sync::Semaphore>,
}

#[async_trait::async_trait]
impl hplugin::driver::Driver for Hold {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "hold".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        Ok(hplugin::driver::ParseResponse {
            target_def: hplugin::driver::targetdef::TargetDef {
                addr: req.target_spec.addr.clone(),
                hash: b"hold".to_vec(),
                ..Default::default()
            },
        })
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        Ok(hplugin::driver::ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    async fn run<'a, 'io>(
        &self,
        _req: hplugin::driver::RunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        tokio::select! {
            permit = self.release.acquire() => permit?.forget(),
            () = ctoken.cancelled() => {
                return Err(anyhow::Error::new(hplugin::error::CancelledError));
            }
        }
        Ok(hplugin::driver::RunResponse::default())
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: hplugin::driver::RunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        anyhow::bail!("not a shell test")
    }
}

/// The retrier is younger than a managed head that waits on a cpu it cannot
/// get and has been overtaken as far as it may be (protected: its pools
/// drain for it), with one `sandbox` slot. The retry re-enters as an
/// ordinary waiter holding nothing: it yields to the head, the head gets the
/// slot the retrier gave back, and both finish. Holding the slot through the
/// re-admission would deadlock them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readmission_cannot_deadlock() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    let overtakers: String = (1..=3)
        .map(|i| target(&format!("o{i}"), "bash", "o", ""))
        .collect();
    write_build(
        root,
        "p",
        &format!(
            r#"target(name = "y", driver = "hold")
{}{}{overtakers}"#,
            target("h", "bash", "h", r#"resources = {"cpu": 4},"#),
            target("r", "fault", "r", &format!("retry = {SHORT_BACKOFF},")),
        ),
    );
    let faults = retry_once_gated();
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    let engine = engine(root, &faults, 4, 1, |e| {
        let release = Arc::clone(&release);
        e.register_driver(move |_| Box::new(Hold { release }))
    })?;

    // `y` holds one cpu and no sandbox slot, so `h`, which needs all four,
    // waits at the head.
    let mut y = spawn_build(&engine, &engine.new_state(), "//p:y");
    racing(
        "y",
        &mut y,
        snapshot_until(&engine, "y holding a cpu", |s| {
            held(s, PoolName::CPU) == hcore::capacity::MICROS_PER_CPU
        }),
    )
    .await;
    let h = spawn_build(&engine, &engine.new_state(), "//p:h");
    snapshot_until(&engine, "h waiting at the head", |s| {
        s.main.queued == 1 && s.main.head.is_some()
    })
    .await;
    // Overtaken on the one `sandbox` slot by three runs, then the retrier's
    // first attempt: it is protected from then on.
    for i in 1..=3 {
        assert_eq!(build(&engine, &format!("//p:o{i}")).await?, "o");
    }
    let mut r = spawn_build(&engine, &engine.new_state(), "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    let s = snapshot(&engine).expect("the pool is built");
    assert!(
        s.main.head.as_ref().is_some_and(|h| h.draining()),
        "h is protected once the retrier overtook it: {s:?}"
    );

    // The retry re-enters younger than the protected head: it queues
    // behind it, holding nothing.
    faults.open(1);
    snapshot_until(&engine, "the retry queued behind h", |s| {
        s.main.queued == 2 && held(s, PoolName::SANDBOX) == 0
    })
    .await;
    assert_eq!(faults.runs(), 1, "the retry yields to the protected head");

    release.add_permits(1);
    finish("y", y, DEADLINE).await?;
    assert_eq!(finish("h", h, DEADLINE).await?, "h");
    assert_eq!(finish("the retrier", r, DEADLINE).await?, "r");
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// Scratch is taken before the execute lock, and a retry takes it again from
/// the top, so a retrier never waits on scratch while holding what a run
/// queued on that scratch needs next.
///
/// - Two engines on one home run two targets against one exclusive slot,
///   one of them retrying, the other queued on the slot meanwhile: both
///   finish.
/// - At `-j 1`, another target queued on the retrier's scratch slot takes
///   it, and the one cpu, during the backoff; then the retry runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scratch_reentry_cannot_deadlock() -> anyhow::Result<()> {
    // Two engines, one home.
    {
        let ws = tempfile::tempdir()?;
        let root = ws.path();
        write_build(
            root,
            "p",
            &format!(
                "{SCRATCH}{}{}",
                target(
                    "t",
                    "fault",
                    "t",
                    &format!(r#"scratch = ["//p:c"], retry = {SHORT_BACKOFF},"#)
                ),
                target("u", "fault", "u", r#"scratch = ["//p:c"],"#),
            ),
        );
        let faults_a = retry_once_gated();
        let faults_b = Arc::new(DriverFaults::new());
        let a = engine(root, &faults_a, 4, 4, |_| Ok(()))?;
        let b = engine(root, &faults_b, 4, 4, |_| Ok(()))?;

        let mut run_a = spawn_build(&a, &a.new_state(), "//p:t");
        started("a's first attempt", &faults_a, 1, &mut run_a).await;
        // Queued on the slot a's first attempt holds.
        let run_b = spawn_build(&b, &b.new_state(), "//p:u");
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(faults_b.runs(), 0, "b ran while a held the exclusive slot");
        faults_a.open(1);

        assert_eq!(finish("b", run_b, DEADLINE).await?, "u");
        assert_eq!(finish("a, retried", run_a, DEADLINE).await?, "t");
        assert_eq!((faults_a.runs(), faults_b.runs()), (2, 1));
    }

    // `-j 1`, another target queued on the same slot.
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &format!(
            "{SCRATCH}{}{}",
            target(
                "r",
                "fault",
                "r",
                &format!(r#"scratch = ["//p:c"], retry = {SHORT_BACKOFF},"#)
            ),
            target("o", "bash", "o", r#"scratch = ["//p:c"],"#),
        ),
    );
    let faults = retry_once_gated();
    let engine = engine(root, &faults, 1, 4, |_| Ok(()))?;
    let mut r = spawn_build(&engine, &engine.new_state(), "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    let o = spawn_build(&engine, &engine.new_state(), "//p:o");
    faults.open(1);
    assert_eq!(finish("o", o, DEADLINE).await?, "o");
    assert_eq!(finish("the retrier", r, DEADLINE).await?, "r");
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// Whether another process (`other`, an engine on the same home) can take
/// `addr`'s execute lock right now. The guard is dropped at once.
fn execute_lock_free(other: &Engine, addr: &str) -> bool {
    let addr = parse_addr(addr).expect("a valid addr");
    match other.result_lock().try_lock_execute(&addr) {
        Ok(guard) => guard.is_some(),
        Err(e) => panic!("try the execute lock of {addr:?}: {e:#}"),
    }
}

/// Wait until `other` can take `addr`'s execute lock, within `limit`.
async fn execute_lock_freed(other: &Engine, addr: &str, what: &str, limit: Duration) {
    within(what, limit, async {
        while !execute_lock_free(other, addr) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// During the backoff the execute lock is free: another process takes it
/// while the retrier waits.
///
/// Another process takes it directly rather than by building the target: a
/// build of the addr, at any hashin, waits on the target's gateway, which the
/// retrier's caller holds across its attempts with the revision write lock
/// (I2: what stays held). The one run that takes the execute lock without the
/// gateway is a cache hit whose blobs are gone, rebuilt under its riding read
/// of another revision; the test takes the lock as that run would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lock_released_during_backoff() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &target("t", "fault", "t", &format!("retry = {LONG_BACKOFF},")),
    );
    let faults = retry_once_gated();
    let a = engine(root, &faults, 4, 4, |_| Ok(()))?;
    let b = engine(root, &Arc::new(DriverFaults::new()), 4, 4, |_| Ok(()))?;

    let rs_a = a.new_state();
    let mut run_a = spawn_build(&a, &rs_a, "//p:t");
    started("a's first attempt", &faults, 1, &mut run_a).await;
    assert!(
        !execute_lock_free(&b, "//p:t"),
        "a's attempt holds the execute lock"
    );
    faults.open(1);

    racing(
        "a",
        &mut run_a,
        execute_lock_freed(&b, "//p:t", "the lock, during a's backoff", DURING_BACKOFF),
    )
    .await;
    assert_eq!(faults.runs(), 1, "a is still in its backoff");

    cancelled_in_backoff(&rs_a, run_a, &faults).await;
    Ok(())
}

/// The retried attempt's sandbox removal has finished before the execute
/// lock goes back. The generation check is per process, so a removal still
/// queued once another process took the lock could delete that process's
/// live sandbox (the same path: one sandbox per addr). So while the removal
/// is held, another process cannot take the lock; once it has run, it can,
/// during the backoff.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reclaim_finishes_before_unlock() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &target("t", "fault", "t", &format!("retry = {LONG_BACKOFF},")),
    );
    let faults = Arc::new(DriverFaults::new().plan([Fault::Retryable(RetryableKind::Transport)]));
    let gate = RemovalGate::closed();
    let a = engine(root, &faults, 4, 4, |e| {
        e.set_sandbox_removal_gate(&gate);
        Ok(())
    })?;
    let b = engine(root, &Arc::new(DriverFaults::new()), 4, 4, |_| Ok(()))?;

    let rs_a = a.new_state();
    let mut run_a = spawn_build(&a, &rs_a, "//p:t");
    // a's first attempt failed and its removal is held by the gate.
    racing(
        "a",
        &mut run_a,
        snapshot_until(&a, "a's removal held", |s| s.main.removals_pending == 1),
    )
    .await;
    assert_eq!(faults.runs(), 1);
    // The attempt's cpu went back before its removal was queued: a reclaim
    // waiting behind the gate holds none.
    racing(
        "a",
        &mut run_a,
        snapshot_until(&a, "a's cpu back while its removal is held", |s| {
            held(s, PoolName::CPU) == 0 && s.main.removals_pending == 1
        }),
    )
    .await;
    let held_until = Instant::now() + Duration::from_secs(1);
    while Instant::now() < held_until {
        assert!(
            !execute_lock_free(&b, "//p:t"),
            "the execute lock went back while a's removal was still pending"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    gate.open();
    racing(
        "a",
        &mut run_a,
        execute_lock_freed(
            &b,
            "//p:t",
            "the lock, once the removal ran",
            DURING_BACKOFF,
        ),
    )
    .await;
    assert_eq!(faults.runs(), 1, "a is still in its backoff");
    cancelled_in_backoff(&rs_a, run_a, &faults).await;
    Ok(())
}

/// A retry is re-admitted in its first attempt's queue place (D10): ahead of
/// a waiter that queued before the retry asked again, but after the first
/// attempt arrived.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn readmission_keeps_its_place() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &format!(
            "{}{}{}",
            target("r", "fault", "r", &format!("retry = {SHORT_BACKOFF},")),
            target("w1", "wait", "w1", ""),
            target("w2", "wait", "w2", ""),
        ),
    );
    let faults = Arc::new(
        DriverFaults::new()
            .plan([Fault::Retryable(RetryableKind::Transport)])
            .gate([1, 2]),
    );
    let waiters = Arc::new(DriverFaults::new().named("wait").gate([1]));
    let engine = engine(root, &faults, 4, 1, |e| {
        let w = Arc::clone(&waiters);
        e.register_managed_driver(move |_| Box::new(FaultDriver::new(w)))
    })?;

    let mut r = spawn_build(&engine, &engine.new_state(), "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    let mut w1 = spawn_build(&engine, &engine.new_state(), "//p:w1");
    snapshot_until(&engine, "w1 queued", |s| s.main.queued == 1).await;
    let w2 = spawn_build(&engine, &engine.new_state(), "//p:w2");
    snapshot_until(&engine, "w2 queued", |s| s.main.queued == 2).await;

    // The slot goes to w1, the oldest waiter; the retry asks again while w1
    // runs, after w2 queued.
    faults.open(1);
    started("w1", &waiters, 1, &mut w1).await;
    snapshot_until(&engine, "the retry queued beside w2", |s| {
        s.main.queued == 2
    })
    .await;

    // When w1 is done, the slot goes to the retry, older than w2.
    waiters.open(1);
    started("the retry", &faults, 2, &mut r).await;
    assert_eq!(
        waiters.runs(),
        1,
        "w2 started before the retry, which arrived before it"
    );
    faults.open(1);

    assert_eq!(finish("the retrier", r, DEADLINE).await?, "r");
    assert_eq!(finish("w1", w1, DEADLINE).await?, "w1");
    assert_eq!(finish("w2", w2, DEADLINE).await?, "w2");
    assert_eq!((faults.runs(), waiters.runs()), (2, 2));
    Ok(())
}

/// A cancel while the retry waits for re-admission (the one `sandbox` slot
/// taken by another target in the meantime) ends the retrier promptly as a
/// cancellation, and leaves nothing behind: its queued request leaves the
/// pool, the other target finishes, and the retrier's own addr builds again
/// at once, so neither its execute lock nor a slot is still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_during_readmission() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &format!(
            "{}{}",
            target("r", "fault", "r", &format!("retry = {SHORT_BACKOFF},")),
            target("w", "wait", "w", ""),
        ),
    );
    let faults = retry_once_gated();
    let waiters = Arc::new(DriverFaults::new().named("wait").gate([1]));
    let engine = engine(root, &faults, 4, 1, |e| {
        let w = Arc::clone(&waiters);
        e.register_managed_driver(move |_| Box::new(FaultDriver::new(w)))
    })?;

    let rs_r = engine.new_state();
    let mut r = spawn_build(&engine, &rs_r, "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    let mut w = spawn_build(&engine, &engine.new_state(), "//p:w");
    snapshot_until(&engine, "w queued", |s| s.main.queued == 1).await;

    // The slot goes to w, which was waiting; the retry then asks again and
    // queues behind it.
    faults.open(1);
    started("w", &waiters, 1, &mut w).await;
    snapshot_until(&engine, "the retry queued for re-admission", |s| {
        s.main.queued == 1 && held(s, PoolName::SANDBOX) == 1
    })
    .await;
    assert_eq!(faults.runs(), 1, "the retry has not been admitted");

    rs_r.ctoken().cancel();
    let cancelled = Instant::now();
    let err = match finish("the cancelled retrier", r, DEADLINE).await {
        Ok(out) => panic!("a retrier cancelled in its re-admission passed: {out:?}"),
        Err(e) => e,
    };
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "a cancel in the re-admission ends it at once, not once a slot frees: {:?}",
        cancelled.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    let state = retry_state(&err);
    assert_eq!(state.outcome, Some(RetryOutcome::Cancelled), "{state:?}");
    assert_eq!(state.attempts.len(), 1, "{state:?}");
    snapshot_until(&engine, "the retry's request gone from the queue", |s| {
        s.main.queued == 0
    })
    .await;

    waiters.open(1);
    assert_eq!(finish("w", w, DEADLINE).await?, "w");
    snapshot_until(&engine, "the pool empty", |s| {
        held(s, PoolName::SANDBOX) == 0 && held(s, PoolName::CPU) == 0
    })
    .await;
    // The retrier's addr again, in a new request: its execute lock and the
    // slot are free, so it runs (and passes, past the fault plan).
    assert_eq!(build(&engine, "//p:r").await?, "r");
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// Wait for `rx`'s announcement that `addr` waits on a contended scratch
/// slot: past the engine's notice threshold (5s), so the wait is a real one.
async fn scratch_wait_announced(
    what: &str,
    rx: &mut heph::engine::event::EventReceiver,
    addr: &str,
    build: &mut Build,
) {
    let announced = async {
        while let Some(ev) = rx.recv().await {
            if let BuildEventKind::ScratchLockWaitStart { addr: a, .. } = &ev.kind
                && a == addr
            {
                return;
            }
        }
        panic!("{what}: the event stream ended first");
    };
    racing(what, build, within(what, DEADLINE, announced)).await;
}

/// A cancel while the retry waits to take its scratch slot again (another
/// target took it during the backoff) ends the retrier promptly as a
/// cancellation, after one attempt, and leaves nothing held: the other target
/// finishes and the retrier's addr builds again at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cancel_during_scratch_reacquire() -> anyhow::Result<()> {
    // A second of backoff, jittered into its upper half: the other target,
    // already queued on the slot, takes it before the retry asks again.
    const ONE_SECOND: &str = r#"{"max_retries": 1, "backoff": {"initial": 1, "max": 1}}"#;
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &format!(
            "{SCRATCH}{}{}",
            target(
                "r",
                "fault",
                "r",
                &format!(r#"scratch = ["//p:c"], retry = {ONE_SECOND},"#)
            ),
            target("o", "wait", "o", r#"scratch = ["//p:c"],"#),
        ),
    );
    let faults = retry_once_gated();
    let waiters = Arc::new(DriverFaults::new().named("wait").gate([1]));
    let engine = engine(root, &faults, 4, 4, |e| {
        let w = Arc::clone(&waiters);
        e.register_managed_driver(move |_| Box::new(FaultDriver::new(w)))
    })?;

    let (tx_r, mut rx_r) = tokio::sync::mpsc::unbounded_channel();
    let rs_r = engine.new_state_with_events(true, Some(tx_r));
    let mut r = spawn_build(&engine, &rs_r, "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    let (tx_o, mut rx_o) = tokio::sync::mpsc::unbounded_channel();
    let mut o = spawn_build(
        &engine,
        &engine.new_state_with_events(true, Some(tx_o)),
        "//p:o",
    );
    scratch_wait_announced("o queued on the slot", &mut rx_o, "//p:o", &mut o).await;

    // The slot goes to o during the backoff; the retry then waits for it.
    faults.open(1);
    started("o", &waiters, 1, &mut o).await;
    scratch_wait_announced("the retry waiting on the slot", &mut rx_r, "//p:r", &mut r).await;
    assert_eq!(faults.runs(), 1, "the retry has not taken the slot");

    rs_r.ctoken().cancel();
    let cancelled = Instant::now();
    let err = match finish("the cancelled retrier", r, DEADLINE).await {
        Ok(out) => panic!("a retrier cancelled on its scratch slot passed: {out:?}"),
        Err(e) => e,
    };
    assert!(
        cancelled.elapsed() < Duration::from_secs(10),
        "a cancel on the scratch slot ends it at once, not once the slot frees: {:?}",
        cancelled.elapsed()
    );
    assert!(hplugin::error::is_cancelled(&err), "{err:#}");
    let state = retry_state(&err);
    assert_eq!(state.outcome, Some(RetryOutcome::Cancelled), "{state:?}");
    assert_eq!(state.attempts.len(), 1, "{state:?}");

    waiters.open(1);
    assert_eq!(finish("o", o, DEADLINE).await?, "o");
    snapshot_until(&engine, "the pool empty", |s| {
        held(s, PoolName::SANDBOX) == 0 && held(s, PoolName::CPU) == 0
    })
    .await;
    // Its execute lock and the scratch slot are free: it runs, and passes.
    assert_eq!(build(&engine, "//p:r").await?, "r");
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// A second request for an addr whose retry is in flight in the same engine
/// does not run it again: it waits for the retrier and both see the retry's
/// passing result. One execute, two attempts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn second_request_during_retry_shares_it() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    write_build(
        root,
        "p",
        &target("r", "fault", "r", &format!("retry = {SHORT_BACKOFF},")),
    );
    let faults = Arc::new(
        DriverFaults::new()
            .plan([Fault::Retryable(RetryableKind::Transport)])
            .gate([1, 2]),
    );
    let engine = engine(root, &faults, 4, 4, |_| Ok(()))?;

    let mut first = spawn_build(&engine, &engine.new_state(), "//p:r");
    started("the first attempt", &faults, 1, &mut first).await;
    faults.open(1);
    started("the retry", &faults, 2, &mut first).await;
    // The retry is running, held at its gate.
    let mut second = spawn_build(&engine, &engine.new_state(), "//p:r");
    racing(
        "the second request",
        &mut second,
        tokio::time::sleep(Duration::from_millis(500)),
    )
    .await;
    assert_eq!(faults.runs(), 2, "the second request started a run");
    faults.open(1);
    assert_eq!(finish("the retrier", first, DEADLINE).await?, "r");
    assert_eq!(finish("the second request", second, DEADLINE).await?, "r");
    assert_eq!(faults.runs(), 2, "one execute: two attempts, no third run");
    Ok(())
}

/// A credential whose first acquisition lapses a few seconds later and whose
/// later ones live ten minutes. Each acquisition appends a line to `counter`
/// and yields the token `v<n>`; the first writes its absolute expiry, in unix
/// seconds, to `expiry`. (`tests/credential.rs`'s, which is another binary.)
fn lapsing_once_credential(counter: &Path, expiry: &Path) -> String {
    format!(
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; n=$(($(wc -l < '{c}'))); if [ \"$n\" = 1 ]; then e=$(($(date +%s)+3)); echo $e > '{e}'; printf '{{\"token\":\"v%s\",\"expires\":\"%s\"}}' \"$n\" \"$e\"; else printf '{{\"token\":\"v%s\",\"expires\":600}}' \"$n\"; fi"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
        c = counter.display(),
        e = expiry.display(),
    )
}

/// Wait until the wall clock is past the unix timestamp written to `expiry`.
pub(crate) async fn wait_past_expiry(expiry: &Path) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let written = std::fs::read_to_string(expiry)
        .with_context(|| format!("read the expiry the first acquisition wrote to {expiry:?}"))?;
    let at: u64 = written
        .trim()
        .parse()
        .with_context(|| format!("parse the expiry {written:?}"))?;
    let at = std::time::UNIX_EPOCH + Duration::from_secs(at);
    while std::time::SystemTime::now() <= at {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// Credentials are acquired again on each attempt (D12): material that
/// lapsed during the first attempt is fetched again for the second, which
/// sees the new token.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn credential_refetched_after_lapse() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    let counter = root.join("acquisitions");
    let expiry = root.join("expiry");
    write_build(root, "auth", &lapsing_once_credential(&counter, &expiry));
    write_build(
        root,
        "p",
        &format!(
            r#"
target(
    name = "r",
    driver = "fault",
    run = "printf '%s' \"$T\" > $OUT",
    out = "r.txt",
    credentials = ["//auth:t"],
    retry = {SHORT_BACKOFF},
)
"#
        ),
    );
    let faults = retry_once_gated();
    let engine = engine(root, &faults, 4, 4, |_| Ok(()))?;

    let mut r = spawn_build(&engine, &engine.new_state(), "//p:r");
    started("the first attempt", &faults, 1, &mut r).await;
    wait_past_expiry(&expiry).await?;
    faults.open(1);

    assert_eq!(
        finish("the retrier", r, DEADLINE).await?,
        "v2",
        "the second attempt is handed fresh material, not the lapsed one"
    );
    let acquisitions = std::fs::read_to_string(&counter)?.lines().count();
    assert_eq!(acquisitions, 2);
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// Under a session runner that is not heph's agent, exec cannot confirm the
/// failed run's process group empty, so it marks the failure still running
/// rather than retryable (I6): one run, whatever `retry` and `retry_on_log`
/// allow. The same target without the runner is retried, so it is the
/// runner that stops it: counted by runs, and read off each `ResultEnd.retry`
/// (`still_running` against `exhausted`). exec's own test
/// (`retry_on_log_under_a_runner_without_confirmation_is_still_running`)
/// checks the mark.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn still_running_under_runner() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let root = ws.path();
    let runs = |name: &str| root.join(format!("{name}.runs"));
    let flaky = |name: &str, runner: &str| {
        format!(
            r#"
target(
    name = "{name}",
    driver = "bash",
    run = "echo x >> '{runs}'; echo flaky; exit 3",
    out = "{name}.txt",
    {runner}
    retry_on_log = ["flaky"],
    retry = {SHORT_BACKOFF},
)
"#,
            runs = runs(name).display(),
        )
    };
    write_build(
        root,
        "xr",
        &format!(
            r#"
target(
    name = "runner",
    driver = "bash",
    run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-1", "runner": "wrap", "config": {{"prefix": [], "env": {{}}}}}}
JSON""",
    out = "runner.json",
)
{}{}"#,
            flaky("wrapped", r#"runner = "//xr:runner","#),
            flaky("local", ""),
        ),
    );
    let engine = engine(root, &Arc::new(DriverFaults::new()), 4, 4, |_| Ok(()))?;
    let count = |name: &str| -> anyhow::Result<usize> {
        Ok(std::fs::read_to_string(runs(name))?.lines().count())
    };

    let mut retry = std::collections::BTreeMap::new();
    for name in ["local", "wrapped"] {
        let addr = format!("//xr:{name}");
        let (res, events) = within(
            &addr,
            DEADLINE,
            crate::common::run_drain_events(
                &engine,
                &heph::htmatcher::Matcher::Addr(parse_addr(&addr)?),
            ),
        )
        .await;
        if let Ok(batch) = &res
            && batch.errors.is_empty()
        {
            panic!("{name}: a target that exits 3 passed");
        }
        let data = crate::retry::retry_of(&events, &[], &addr)
            .unwrap_or_else(|| panic!("{name}: no retry data"));
        retry.insert(name, data);
    }
    assert_eq!(
        count("local")?,
        2,
        "without the runner, the match is retried"
    );
    assert_eq!(retry["local"].outcome, "exhausted");
    assert_eq!(
        (retry["local"].attempts, retry["local"].max_attempts),
        (2, 2)
    );
    assert_eq!(
        retry["local"]
            .attempts_detail
            .first()
            .and_then(|a| a.kind.as_deref()),
        Some("log_match")
    );
    assert_eq!(count("wrapped")?, 1, "under the runner, never retried");
    assert_eq!(retry["wrapped"].outcome, "still_running");
    assert_eq!(retry["wrapped"].attempts, 1);
    Ok(())
}
