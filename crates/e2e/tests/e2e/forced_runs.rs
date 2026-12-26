//! Runs that rebuild targets other runs are reading, on one home, at once.
//!
//! The rule under test: a rebuild never waits for a reader. When it did, a run
//! that held what it had read while waiting for another run's rebuild could
//! wait forever, because that rebuild waited for it. Each `cN_…` test sets up
//! one such cycle (`N` as numbered in #852's design), asserts that both runs
//! finish **while the other's results are still held**, and then that the held
//! results read the bytes their own run resolved.
//!
//! Each run is an engine of its own, sharing the lock files and the local cache
//! with the other and nothing in memory, as two processes do.
//!
//! **Bytes.** Unless a test says otherwise a target is not reproducible: its
//! output names the engine that built it (`x by one`), so a result that reads
//! another run's rebuild shows it.
//!
//! **Interleaving.** Nothing here sleeps for a race to happen. A [`Gate`] stops
//! an engine as it parses or runs one target, both without holding a thread or
//! a process; a held result is a reader; and a gateway the test holds itself
//! stands for a third run building that target.
//!
//! **Hangs.** Every wait has a deadline, and dropping [`Home`] cancels every
//! request, so a run that is stuck fails its test and is gone.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use anyhow::Context as _;
use hcore::events::{BuildEvent, BuildEventKind};
use hcore::hasync::{Cancellable, StdCancellationToken};
use hcore::htvalue::Value;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::request_state::RequestState;
use heph::engine::{
    BatchResult, Config, Discovery, EResult, Engine, LockBackend, OutputMatcher, ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::pluginexec;
use heph::pluginstatictarget::{Provider, Target};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

/// Turns a hang into a failure. Nothing here takes a second when it works.
const HANG: Duration = Duration::from_secs(60);

/// How long [`Home::staged`] looks for a reader.
const STAGE: Duration = Duration::from_secs(10);

const HOUR: Duration = Duration::from_secs(60 * 60);

/// A point an engine stops at until the test opens it. Once open it stays so.
#[derive(Clone)]
struct Gate {
    reached: Arc<Semaphore>,
    open: Arc<Semaphore>,
}

impl Gate {
    fn new() -> Self {
        Self {
            reached: Arc::new(Semaphore::new(0)),
            open: Arc::new(Semaphore::new(0)),
        }
    }

    async fn pass(&self, ctoken: &(dyn Cancellable + Send + Sync)) -> anyhow::Result<()> {
        self.reached.add_permits(1);
        tokio::select! {
            () = ctoken.cancelled() => anyhow::bail!("cancelled at a gate"),
            open = self.open.acquire() => drop(open.context("the gate was closed")?),
        }
        Ok(())
    }

    /// Wait until an engine is stopped here.
    async fn reached(&self, what: &str) -> anyhow::Result<()> {
        let _permit = tokio::time::timeout(HANG, self.reached.acquire())
            .await
            .with_context(|| format!("never reached: {what}"))??;
        Ok(())
    }

    fn open(&self) {
        self.open.add_permits(1);
    }
}

/// The bash driver, stopping at gates and writing who built a target.
struct Stub {
    bash: pluginexec::Driver,
    /// Gates on resolving a target's def, which happens before any lock on it
    /// is taken: the target holds nothing the other run could need.
    parse: HashMap<&'static str, Gate>,
    /// Gates on running a target, under every lock a run of it holds.
    run: HashMap<&'static str, Gate>,
    /// Who writes the output of the targets in `stamped`; `None` leaves what
    /// the script wrote, the same whoever runs it.
    label: Option<&'static str>,
    stamped: Vec<String>,
    /// Write each output as a script a credential can run as its tool.
    scripts: bool,
}

/// What `target`'s output holds when `label` built it.
fn built_by(target: &str, label: &str) -> String {
    format!("{} by {label}\n", target.trim_start_matches("//p:"))
}

/// Every `… by …` in `r`, in order: `x by one`.
fn builders(r: &EResult) -> Vec<String> {
    common::artifact_string(r)
        .lines()
        .filter(|l| l.contains(" by "))
        .map(|l| l.trim_start_matches("# ").to_owned())
        .collect()
}

#[async_trait::async_trait]
impl ManagedDriver for Stub {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "stub".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        if let Some(gate) = self.parse.get(req.target_spec.addr.format().as_str()) {
            gate.pass(ctoken).await?;
        }
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let addr = req.request.target.addr.format();
        if let Some(gate) = self.run.get(addr.as_str()) {
            gate.pass(ctoken).await?;
        }
        let out = req
            .sandbox_pkg_dir
            .join(format!("{}.txt", addr.trim_start_matches("//p:")));
        let ran = ManagedDriver::run(&self.bash, req, ctoken).await?;
        if let Some(label) = self.label
            && self.stamped.contains(&addr)
        {
            let mut content = built_by(&addr, label);
            if self.scripts {
                content = format!("#!/bin/sh\n# {content}printf '{{\"t\":\"material\"}}'\n");
            }
            write_executable(&out, &content)?;
        }
        Ok(ran)
    }
}

fn write_executable(path: &Path, content: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, content).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("making {} executable", path.display()))
}

fn strings(l: &[&str]) -> Value {
    Value::List(l.iter().map(|d| Value::String((*d).into())).collect())
}

/// `addr`, writing `<name>.txt`.
fn target(addr: &str, deps: &[&str], runtime_deps: &[&str]) -> Target {
    let name = addr.trim_start_matches("//p:");
    Target {
        addr: addr.to_string(),
        driver: "stub".to_string(),
        run: Some(format!("echo {name} > $OUT")),
        out: HashMap::from([(String::new(), vec![format!("{name}.txt")])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_string()).collect(),
        )]),
        raw_config: HashMap::from([("runtime_deps".to_string(), strings(runtime_deps))]),
        ..Default::default()
    }
}

/// `addr` with another definition, as after an edit: another revision.
fn edited(addr: &str, runtime_deps: &[&str]) -> Target {
    Target {
        run: Some("echo edited > $OUT".to_string()),
        ..target(addr, &[], runtime_deps)
    }
}

/// A target every run runs: a place for a [`Gate`] inside another's build.
fn uncached(addr: &str) -> Target {
    Target {
        cache: Some(Value::Bool(false)),
        ..target(addr, &[], &[])
    }
}

fn group(addr: &str, members: &[&str]) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "group".to_string(),
        raw_config: HashMap::from([("deps".to_string(), strings(members))]),
        ..Default::default()
    }
}

/// `x` and `y`, and the group `g` of both.
fn x_y_and_group() -> Vec<Target> {
    vec![
        target("//p:x", &[], &[]),
        target("//p:y", &[], &[]),
        group("//p:g", &["//p:x", "//p:y"]),
    ]
}

/// `x`, and `y` whose build first reaches `x` through an unhashed dep, along
/// with `w`: an engine running `w` is building `y`.
fn y_reaching_x() -> Vec<Target> {
    vec![
        target("//p:x", &[], &[]),
        target("//p:y", &[], &["//p:x", "//p:w"]),
        uncached("//p:w"),
        group("//p:g", &["//p:x", "//p:y"]),
    ]
}

/// One heph home, and every engine opened on it.
struct Home {
    engines: Mutex<Vec<Arc<Engine>>>,
    dir: hcore::fsutil::TempDir,
}

impl Drop for Home {
    fn drop(&mut self) {
        let engines = self.engines.lock().unwrap_or_else(PoisonError::into_inner);
        for e in engines.iter() {
            e.cancel_all_requests();
        }
        // Let what was cancelled unwind on the other workers before the
        // directory goes, or it would write the directory back.
        let since = std::time::Instant::now();
        while engines.iter().any(|e| Arc::strong_count(e) > 1)
            && since.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// What sets one engine of a [`Home`] apart.
#[derive(Default)]
struct Setup<'a> {
    parse: &'a [(&'static str, &'a Gate)],
    run: &'a [(&'static str, &'a Gate)],
    /// Leave what the scripts wrote: every engine builds the same bytes.
    reproducible: bool,
    backend: LockBackend,
}

impl Home {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            engines: Mutex::default(),
            dir: hcore::fsutil::tempdir()?,
        })
    }

    /// An engine on this home over `targets`, signing what it builds `label`.
    fn engine(
        &self,
        label: &'static str,
        targets: Vec<Target>,
        setup: Setup<'_>,
    ) -> anyhow::Result<Arc<Engine>> {
        let gates = |l: &[(&'static str, &Gate)]| -> HashMap<&'static str, Gate> {
            l.iter().map(|(a, g)| (*a, (*g).clone())).collect()
        };
        let stub = Stub {
            bash: pluginexec::Driver::new_bash(),
            parse: gates(setup.parse),
            run: gates(setup.run),
            label: (!setup.reproducible).then_some(label),
            stamped: ["x", "y", "p", "q", "a", "b"]
                .iter()
                .map(|n| format!("//p:{n}"))
                .collect(),
            scripts: targets.iter().any(|t| t.driver == "auth.credential"),
        };
        let mut e = Engine::new(Config {
            lock_backend: setup.backend,
            ..Config::for_tests(self.dir.path())
        })?;
        let provider = Provider::new(targets)?;
        e.register_provider(move |_| Box::new(provider))?;
        e.register_managed_driver(move |_| Box::new(stub))?;
        let e = Arc::new(e);
        e.install_exec_runner_host();
        self.engines
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&e));
        Ok(e)
    }

    /// Build `addrs` over `targets` as `label`, until nothing of it is left
    /// running or held.
    async fn seed(
        &self,
        label: &'static str,
        targets: Vec<Target>,
        addrs: &[&str],
    ) -> anyhow::Result<()> {
        let e = self.engine(label, targets, Setup::default())?;
        for addr in addrs {
            tokio::time::timeout(HANG, common::run_drain(&e, addr))
                .await
                .with_context(|| format!("seeding {addr}"))?;
        }
        Ok(())
    }

    /// Whether the run whose inputs stop at `inputs` comes to hold `rev` among
    /// them. The caller holds its target's gateway, without which nothing writes
    /// it: what uses it is a reader. And that run's key, which reads `rev` in
    /// passing, was settled before its inputs.
    async fn staged(engine: &Engine, rev: &Revision, inputs: &Gate) -> anyhow::Result<bool> {
        let addr = parse_addr(rev.addr)?;
        if tokio::time::timeout(STAGE, inputs.reached("a run's inputs"))
            .await
            .is_err()
        {
            return Ok(false);
        }
        let looked = std::time::Instant::now();
        while looked.elapsed() < STAGE {
            if engine.result_lock().revision_in_use(&addr, &rev.hashin) {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Ok(false)
    }
}

/// A target, and the key `engine` gives it.
struct Revision {
    addr: &'static str,
    hashin: String,
}

async fn revision(engine: &Arc<Engine>, addr: &'static str) -> anyhow::Result<Revision> {
    let hashin = Arc::clone(engine)
        .meta(engine.new_state(), &parse_addr(addr)?)
        .await?
        .hashin;
    Ok(Revision { addr, hashin })
}

/// Whether the local cache has an entry for `rev`.
fn cached(engine: &Engine, rev: &Revision) -> anyhow::Result<bool> {
    Ok(engine
        .output_listing(&parse_addr(rev.addr)?, Some(&rev.hashin))?
        .is_some())
}

fn plain() -> ResultOptions {
    ResultOptions::default()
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

/// A run in progress. What it returns stays in `run`, and so held, until the
/// test takes it.
struct Running<T> {
    run: JoinHandle<anyhow::Result<T>>,
    events: UnboundedReceiver<BuildEvent>,
}

/// `heph run <m>`, started.
fn start(
    engine: &Arc<Engine>,
    m: Matcher,
    outputs: OutputMatcher,
    opts: ResultOptions,
    fail_fast: bool,
) -> Running<BatchResult> {
    let (tx, events) = tokio::sync::mpsc::unbounded_channel();
    let engine = Arc::clone(engine);
    let run = tokio::spawn(async move {
        let rs = engine.new_state_with_events(fail_fast, Some(tx));
        Arc::clone(&engine).result(rs, &m, outputs, &opts).await
    });
    Running { run, events }
}

/// `heph run <addrs>` reading every output, started.
fn select(
    engine: &Arc<Engine>,
    addrs: &[&str],
    opts: ResultOptions,
) -> anyhow::Result<Running<BatchResult>> {
    Ok(start(
        engine,
        named(addrs)?,
        OutputMatcher::All,
        opts,
        false,
    ))
}

/// `heph run <addr>` on one address, started.
fn start_addr(
    engine: &Arc<Engine>,
    addr: &'static str,
    outputs: OutputMatcher,
    opts: ResultOptions,
) -> Running<Arc<EResult>> {
    let (tx, events) = tokio::sync::mpsc::unbounded_channel();
    let engine = Arc::clone(engine);
    let run = tokio::spawn(async move {
        let rs = engine.new_state_with_events(false, Some(tx));
        Arc::clone(&engine)
            .result_addr(rs, &parse_addr(addr)?, outputs, &opts)
            .await
    });
    Running { run, events }
}

impl<T> Running<T> {
    async fn wait_for(
        &mut self,
        what: &str,
        is: impl Fn(&BuildEventKind) -> bool,
    ) -> anyhow::Result<()> {
        tokio::time::timeout(HANG, async {
            while let Some(ev) = self.events.recv().await {
                if is(&ev.kind) {
                    return Ok(());
                }
            }
            anyhow::bail!("the run ended before {what}")
        })
        .await
        .with_context(|| format!("waiting for {what}"))?
    }

    /// Wait until the run has resolved `target`.
    async fn finished(&mut self, target: &str) -> anyhow::Result<()> {
        let target = parse_addr(target)?;
        self.wait_for(
            &format!("the end of {}", target.format()),
            |k| matches!(k, BuildEventKind::ResultEnd { addr, .. } if *addr == target),
        )
        .await
    }

    /// Wait until the run has begun resolving `target`.
    async fn started(&mut self, target: &str) -> anyhow::Result<()> {
        self.wait_for(
            &format!("the start of {target}"),
            |k| matches!(k, BuildEventKind::ResultStart { addr, .. } if *addr == target),
        )
        .await
    }

    /// The targets the run said it waits to lock, for a failure's message.
    fn waits(&mut self) -> Vec<String> {
        let mut waits = Vec::new();
        while let Ok(ev) = self.events.try_recv() {
            match ev.kind {
                BuildEventKind::ResultLockWaitStart { addr, .. } => waits.push(addr),
                BuildEventKind::ResultLockWaitEnd { addr, .. } => waits.retain(|a| *a != addr),
                _ => {}
            }
        }
        waits
    }
}

async fn finish<T>(run: JoinHandle<anyhow::Result<T>>) -> anyhow::Result<T> {
    tokio::time::timeout(HANG, run)
        .await
        .context("the run never finished")??
}

/// `heph run --force <addr>`, to the end of its process: its result let go of
/// and its background jobs, the cleanup of what it superseded among them, over.
/// Returns who built what it read.
async fn force_to_the_end(engine: &Arc<Engine>, addr: &'static str) -> anyhow::Result<Vec<String>> {
    let rs = engine.new_state();
    let run = {
        let (engine, rs) = (Arc::clone(engine), Arc::clone(&rs));
        tokio::spawn(async move {
            engine
                .result_addr(rs, &parse_addr(addr)?, OutputMatcher::All, &forced())
                .await
        })
    };
    let read = builders(&*finish(run).await?);
    common::drain(rs).await;
    Ok(read)
}

/// Both runs' results, each finished while the other's were still held: a
/// result is only let go of by the caller. A failure adds what each run said it
/// waits for, which no assertion depends on.
async fn both<A, B>(mut a: Running<A>, mut b: Running<B>) -> anyhow::Result<(A, B)> {
    let (one, two) = tokio::join!(
        tokio::time::timeout(HANG, &mut a.run),
        tokio::time::timeout(HANG, &mut b.run)
    );
    let hung = match (&one, &two) {
        (Ok(_), Ok(_)) => None,
        (Err(_), Err(_)) => Some("the two runs lock each other out"),
        (Err(_), Ok(_)) => Some("the first run waits for what the finished second one holds"),
        (Ok(_), Err(_)) => Some("the second run waits for what the finished first one holds"),
    };
    if let Some(hung) = hung {
        anyhow::bail!(
            "{hung}: the first waits for {:?}, the second for {:?}",
            a.waits(),
            b.waits()
        );
    }
    Ok((
        one?.context("joining the first run")?
            .context("the first run")?,
        two?.context("joining the second run")?
            .context("the second run")?,
    ))
}

/// Who built each output of the batch, sorted. Fails on a failed target.
fn batch_builders(batch: &BatchResult) -> anyhow::Result<Vec<String>> {
    if let Some((addr, e)) = batch.errors.first() {
        anyhow::bail!("{} failed: {e:#}", addr.format());
    }
    let mut all: Vec<String> = batch.ok.iter().flat_map(|(_, r)| builders(r)).collect();
    all.sort();
    Ok(all)
}

fn is_revision_changed(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.is::<heph::engine::error::RevisionChangedError>()
            || c.downcast_ref::<heph::engine::error::TargetFailure>()
                .is_some_and(|tf| tf.revision_changed.is_some())
    })
}

// ---- C1, C2: finished targets held while others are still to be forced ----

/// Two engines over `x`, `y` and `g`; the first cannot resolve `y`, the second
/// `x`, until the returned gates open.
fn x_first_and_y_first(
    home: &Home,
    reproducible: bool,
) -> anyhow::Result<([Arc<Engine>; 2], [Gate; 2])> {
    let gates = [Gate::new(), Gate::new()];
    let engine = |label, gated, gate: &Gate| {
        let setup = Setup {
            parse: &[(gated, gate)],
            reproducible,
            ..Setup::default()
        };
        home.engine(label, x_y_and_group(), setup)
    };
    let one = engine("one", "//p:y", &gates[0])?;
    let two = engine("two", "//p:x", &gates[1])?;
    Ok(([one, two], gates))
}

/// Let two runs over [`x_first_and_y_first`] engines meet: the first is done
/// with `x` and still has `y` to build, the second the other way round.
async fn cross<A, B>(
    one: &mut Running<A>,
    two: &mut Running<B>,
    gates: &[Gate; 2],
) -> anyhow::Result<()> {
    one.finished("//p:x").await?;
    two.finished("//p:y").await?;
    gates.iter().for_each(Gate::open);
    Ok(())
}

/// C1 and C2 as a selection: `addrs` in both runs. With `reproducible` only
/// the locks are in play.
async fn selections_cross(addrs: &[&str], reproducible: bool) -> anyhow::Result<()> {
    let no_scratch = ResultOptions {
        no_scratch: true,
        ..ResultOptions::default()
    };
    for opts in [forced(), no_scratch] {
        let home = Home::new()?;
        let ([one, two], gates) = x_first_and_y_first(&home, reproducible)?;
        let mut one = select(&one, addrs, opts.clone())?;
        let mut two = select(&two, addrs, opts)?;
        cross(&mut one, &mut two, &gates).await?;

        let (one, two) = both(one, two).await?;
        for (batch, label) in [(&one, "one"), (&two, "two")] {
            let built = batch_builders(batch)?;
            if reproducible {
                let read: String = batch
                    .ok
                    .iter()
                    .map(|(_, r)| common::artifact_string(r))
                    .collect();
                let mut read: Vec<&str> = read.lines().collect();
                read.sort_unstable();
                assert_eq!(read, ["x", "y"]);
            } else {
                assert_eq!(built, [format!("x by {label}"), format!("y by {label}")]);
            }
        }
    }
    Ok(())
}

/// C1 over reproducible targets: only the locks are in play.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c1_two_forced_selections_both_finish() -> anyhow::Result<()> {
    selections_cross(&["//p:x", "//p:y"], true).await
}

/// C1: and each run hands out what it built itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c1_two_forced_selections_keep_their_own_bytes() -> anyhow::Result<()> {
    selections_cross(&["//p:x", "//p:y"], false).await
}

/// C2: the same members, through a transparent group a selection names.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_two_forced_selections_of_a_group_both_finish() -> anyhow::Result<()> {
    selections_cross(&["//p:g"], true).await
}

/// C2, `--force //p:g`: one address is enough, and so is asking for no output,
/// for which a group still hands out every member's.
async fn single_groups_cross(reproducible: bool) -> anyhow::Result<()> {
    for outputs in [OutputMatcher::All, OutputMatcher::None] {
        let home = Home::new()?;
        let ([one, two], gates) = x_first_and_y_first(&home, reproducible)?;
        let mut one = start_addr(&one, "//p:g", outputs.clone(), forced());
        let mut two = start_addr(&two, "//p:g", outputs.clone(), forced());
        cross(&mut one, &mut two, &gates).await?;

        let (one, two) = both(one, two).await?;
        for (r, label) in [(one, "one"), (two, "two")] {
            if reproducible {
                assert_eq!(common::artifact_string(&r), "x\ny\n");
            } else {
                let built = [format!("x by {label}"), format!("y by {label}")];
                assert_eq!(builders(&r), built);
            }
        }
    }
    Ok(())
}

/// C2 on a single address, over reproducible targets.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_two_forced_group_addresses_both_finish() -> anyhow::Result<()> {
    single_groups_cross(true).await
}

/// C2 on a single address: and each run hands out what it built itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_two_forced_group_addresses_keep_their_own_bytes() -> anyhow::Result<()> {
    single_groups_cross(false).await
}

// ---- C2 with runtime deps, C3, C5: staged inputs held during a build ----

/// How a run names the two targets it forces.
#[derive(Clone, Copy)]
enum Named {
    Selection,
    /// As the members of one group, by its address.
    Group,
}

/// One run forces `a` and `q`, the other `b` and `p`. `a` stages `p`, and
/// before it runs needs `q`, which its own run forces; `b` stages `q` and needs
/// `p`. `a_and_b` says through what, and has `a` also need `wa`, and `b` `wb`,
/// through something their keys leave out: a run of one of these means the key
/// is settled and the inputs are being taken.
///
/// The test holds the gateways of `p` and `q`, as a third run building them
/// would, until `a` is seen reading `p` and `b` reading `q`. From there each
/// run's rebuild is of a target the other one reads.
async fn staged_inputs_cross(a_and_b: fn() -> Vec<Target>, by: Named) -> anyhow::Result<()> {
    let targets = || {
        let mut all = vec![
            target("//p:p", &[], &[]),
            target("//p:q", &[], &[]),
            uncached("//p:wa"),
            uncached("//p:wb"),
            group("//p:g1", &["//p:a", "//p:q"]),
            group("//p:g2", &["//p:b", "//p:p"]),
        ];
        all.extend(a_and_b());
        all
    };
    let home = Home::new()?;
    home.seed("seed", targets(), &["//p:p", "//p:q"]).await?;
    let third = home.engine("third", targets(), Setup::default())?;
    let (p, q) = (
        revision(&third, "//p:p").await?,
        revision(&third, "//p:q").await?,
    );
    let ctoken = StdCancellationToken::new();
    let locks = third.result_lock();
    let p_gateway = locks.lock_target(&parse_addr("//p:p")?, &ctoken).await?;
    let q_gateway = locks.lock_target(&parse_addr("//p:q")?, &ctoken).await?;

    // Each run starts on the target it forces before the one that reaches it as
    // a dep: the first to ask is the one that decides it is forced.
    let (gate_a, gate_b) = (Gate::new(), Gate::new());
    let (inputs_a, inputs_b) = (Gate::new(), Gate::new());
    let engine = |label, parse, run| {
        let setup = Setup {
            parse: &[parse],
            run: &[run],
            ..Setup::default()
        };
        home.engine(label, targets(), setup)
    };
    let one = engine("one", ("//p:a", &gate_a), ("//p:wa", &inputs_a))?;
    let two = engine("two", ("//p:b", &gate_b), ("//p:wb", &inputs_b))?;
    type Results = Vec<Arc<EResult>>;
    let start = |engine: &Arc<Engine>, addrs: [&str; 2], group: &'static str| {
        let m = named(&addrs)?;
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        let engine = Arc::clone(engine);
        let run = tokio::spawn(async move {
            let rs = engine.new_state_with_events(false, Some(tx));
            let e = Arc::clone(&engine);
            let results: Results = match by {
                Named::Selection => {
                    let batch = e.result(rs, &m, OutputMatcher::All, &forced()).await?;
                    batch_builders(&batch)?;
                    batch.ok.into_iter().map(|(_, r)| r).collect()
                }
                Named::Group => {
                    let addr = parse_addr(group)?;
                    vec![
                        e.result_addr(rs, &addr, OutputMatcher::All, &forced())
                            .await?,
                    ]
                }
            };
            Ok(results)
        });
        anyhow::Ok(Running { run, events })
    };
    let mut one = start(&one, ["//p:a", "//p:q"], "//p:g1")?;
    let mut two = start(&two, ["//p:b", "//p:p"], "//p:g2")?;
    one.started("//p:q").await?;
    two.started("//p:p").await?;
    gate_a.open();
    gate_b.open();
    let (p_staged, q_staged) = tokio::join!(
        Home::staged(&third, &p, &inputs_a),
        Home::staged(&third, &q, &inputs_b)
    );
    inputs_a.open();
    inputs_b.open();
    drop((p_gateway, q_gateway));

    let (one, two) = both(one, two).await?;
    for (results, want) in [
        (&one, ["a by one", "q by one"]),
        (&two, ["b by two", "p by two"]),
    ] {
        let mut read: Vec<String> = results.iter().flat_map(|r| builders(r)).collect();
        read.sort();
        assert_eq!(read, want);
    }
    // Last, so that a run which never holds the two at once still shows whether
    // it finishes.
    assert!(
        p_staged? && q_staged?,
        "both runs finished, but the race never formed: they were not both seen holding a \
         staged input while waiting for the target they force"
    );
    Ok(())
}

fn through_runtime_deps() -> Vec<Target> {
    vec![
        target("//p:a", &["//p:p"], &["//p:q", "//p:wa"]),
        target("//p:b", &["//p:q"], &["//p:p", "//p:wb"]),
    ]
}

/// C2 on a single address whose members reach each other's targets through
/// `runtime_deps`: no selection says what is forced, only the group does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c2_forced_group_addresses_crossing_through_runtime_deps_both_finish() -> anyhow::Result<()>
{
    staged_inputs_cross(through_runtime_deps, Named::Group).await
}

/// C3: forced targets first reached through `runtime_deps`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c3_two_forced_runs_crossing_through_runtime_deps_both_finish() -> anyhow::Result<()> {
    staged_inputs_cross(through_runtime_deps, Named::Selection).await
}

/// C3 through a value read at run, which is unhashed and not staged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c3_two_forced_runs_crossing_through_runtime_reads_both_finish() -> anyhow::Result<()> {
    fn reading(addr: &str, staged: &str, read: &str, inputs: &str) -> Target {
        Target {
            run: Some(format!(
                ": '${{runtime_read://{read}}}'; echo read > $OUT",
                read = read.trim_start_matches("//")
            )),
            ..target(addr, &[staged], &[inputs])
        }
    }
    staged_inputs_cross(
        || {
            vec![
                reading("//p:a", "//p:p", "//p:q", "//p:wa"),
                reading("//p:b", "//p:q", "//p:p", "//p:wb"),
            ]
        },
        Named::Selection,
    )
    .await
}

fn map(entries: &[(&str, Value)]) -> Value {
    Value::Map(
        entries
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    )
}

/// The credential `addr`, presenting the field `t` of its one `source`.
fn credential_from(addr: &str, source: Value) -> Target {
    let present = map(&[("env", map(&[("T", Value::String("${t}".into()))]))]);
    Target {
        addr: addr.to_string(),
        driver: "auth.credential".to_string(),
        raw_config: HashMap::from([
            ("sources".to_string(), Value::List(vec![source])),
            ("present".to_string(), present),
        ]),
        ..Default::default()
    }
}

/// `addr`, staging `staged` and holding `credential`.
fn holding(addr: &str, staged: &str, credential: &str) -> Target {
    let mut t = target(addr, &[staged], &[]);
    t.raw_config
        .insert("credentials".to_string(), strings(&[credential]));
    t
}

/// C5 through a producer: the staged input is held while the target a
/// credential is read from runs, which needs what the other run reads.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c5_two_forced_runs_crossing_through_credential_producers_both_finish() -> anyhow::Result<()>
{
    fn producer(addr: &str, needs: &str, inputs: &str) -> Target {
        Target {
            run: Some(r#"echo '{"t":"material"}' > cred.json"#.to_string()),
            out: HashMap::from([("credential".to_string(), vec!["cred.json".to_string()])]),
            cache: Some(Value::Bool(false)),
            ..target(addr, &[], &[needs, inputs])
        }
    }
    staged_inputs_cross(
        || {
            vec![
                holding("//p:a", "//p:p", "//p:cq"),
                holding("//p:b", "//p:q", "//p:cp"),
                credential_from("//p:cq", Value::String("//p:mq".into())),
                credential_from("//p:cp", Value::String("//p:mp".into())),
                producer("//p:mq", "//p:q", "//p:wa"),
                producer("//p:mp", "//p:p", "//p:wb"),
            ]
        },
        Named::Selection,
    )
    .await
}

/// C5: the staged input is held while a credential's tool builds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c5_two_forced_runs_crossing_through_credential_tools_both_finish() -> anyhow::Result<()> {
    /// A credential whose one source runs `tool`, the output of `//p:<name>`,
    /// with `other` as a second tool.
    fn credential(addr: &str, tool: &str, other: &str) -> Target {
        let cli = format!("{}.txt", tool.trim_start_matches("//p:"));
        let source = map(&[
            ("kind", Value::String("exec".into())),
            ("run", strings(&[&cli])),
            ("fields", map(&[("t", Value::String("t".into()))])),
            ("tools", strings(&[other, tool])),
        ]);
        credential_from(addr, source)
    }
    staged_inputs_cross(
        || {
            vec![
                holding("//p:a", "//p:p", "//p:cq"),
                holding("//p:b", "//p:q", "//p:cp"),
                credential("//p:cq", "//p:q", "//p:wa"),
                credential("//p:cp", "//p:p", "//p:wb"),
            ]
        },
        Named::Selection,
    )
    .await
}

// ---- C4, C6, C7: a rebuild that reaches what its reader holds ----

/// A reader's `y`: what it was, or the rebuild if that landed first. Its `x`,
/// read before the rebuild began, has only one right answer.
fn assert_read_x_then_either_y(read: &[String], rebuilt_by: &str) {
    assert_eq!(read.first().map(String::as_str), Some("x by seed"));
    let y = read.get(1).map(String::as_str);
    let rebuilt = format!("y by {rebuilt_by}");
    assert!(
        read.len() == 2 && (y == Some("y by seed") || y == Some(rebuilt.as_str())),
        "{read:?}"
    );
}

/// C4: a run reading a group holds `x` and goes on to `y`, which a forced run
/// is rebuilding; that rebuild reaches `x`, forced too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c4_a_group_reader_and_a_rebuild_reaching_what_it_holds_both_finish() -> anyhow::Result<()>
{
    let home = Home::new()?;
    home.seed("seed", y_reaching_x(), &["//p:g"]).await?;
    let (y, w) = (Gate::new(), Gate::new());
    let one = home.engine(
        "one",
        y_reaching_x(),
        Setup {
            parse: &[("//p:y", &y)],
            ..Setup::default()
        },
    )?;
    let two = home.engine(
        "two",
        y_reaching_x(),
        Setup {
            run: &[("//p:w", &w)],
            ..Setup::default()
        },
    )?;

    let mut one = start_addr(&one, "//p:g", OutputMatcher::All, plain());
    one.finished("//p:x").await?;
    let two = select(&two, &["//p:y", "//p:x"], forced())?;
    w.reached("the forced run building y").await?;
    y.open();
    w.open();

    let (one, two) = both(one, two).await?;
    assert_read_x_then_either_y(&builders(&one), "two");
    assert_eq!(batch_builders(&two)?, ["x by two", "y by two"]);
    Ok(())
}

/// `t` whose local entry expires after `hours`.
fn expiring(t: Target, hours: u32) -> Target {
    Target {
        cache: Some(Value::Map(HashMap::from([(
            "max_age_local".to_string(),
            Value::String(format!("{hours}h")),
        )]))),
        ..t
    }
}

/// C6: neither run is forced. The first started while both entries were fresh;
/// for the second, a day later, both have expired, and its rebuild of `y`
/// reaches `x`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c6_a_plain_run_and_one_rebuilding_expired_entries_both_finish() -> anyhow::Result<()> {
    let targets = || {
        vec![
            expiring(target("//p:x", &[], &[]), 24),
            expiring(target("//p:y", &[], &["//p:x", "//p:w"]), 24),
            uncached("//p:w"),
        ]
    };
    let home = Home::new()?;
    home.seed("seed", targets(), &["//p:x", "//p:y"]).await?;
    let (y, w) = (Gate::new(), Gate::new());
    let one_engine = home.engine(
        "one",
        targets(),
        Setup {
            parse: &[("//p:y", &y)],
            ..Setup::default()
        },
    )?;
    let two = home.engine(
        "two",
        targets(),
        Setup {
            run: &[("//p:w", &w)],
            ..Setup::default()
        },
    )?;

    let mut one = select(&one_engine, &["//p:x", "//p:y"], plain())?;
    one.finished("//p:x").await?;
    one_engine.advance_wall_clock(25 * HOUR);
    two.advance_wall_clock(25 * HOUR);
    let two = select(&two, &["//p:y"], plain())?;
    w.reached("the second run rebuilding the expired y").await?;
    y.open();
    w.open();

    let (one, two) = both(one, two).await?;
    assert_read_x_then_either_y(&batch_builders(&one)?, "two");
    assert_eq!(batch_builders(&two)?, ["y by two"]);
    Ok(())
}

/// C6 the symmetric way: each run holds the entry the other one finds expired.
/// One definition cannot do that to two runs (an entry written after a run
/// started is fresh for it), but `max_age_local` reaches no hash, so runs from
/// before and after an edit of it can.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c6_two_plain_runs_each_holding_what_expired_for_the_other_both_finish()
-> anyhow::Result<()> {
    let targets = |x_hours, y_hours| {
        vec![
            expiring(target("//p:x", &[], &[]), x_hours),
            expiring(target("//p:y", &[], &[]), y_hours),
        ]
    };
    let home = Home::new()?;
    home.seed("seed", targets(24, 24), &["//p:x", "//p:y"])
        .await?;
    let gates = [Gate::new(), Gate::new()];
    let engine = |label, targets, gated, gate: &Gate| {
        let setup = Setup {
            parse: &[(gated, gate)],
            ..Setup::default()
        };
        let e = home.engine(label, targets, setup)?;
        e.advance_wall_clock(25 * HOUR);
        anyhow::Ok(e)
    };
    let one = engine("one", targets(48, 24), "//p:y", &gates[0])?;
    let two = engine("two", targets(24, 48), "//p:x", &gates[1])?;

    let mut one = select(&one, &["//p:x", "//p:y"], plain())?;
    let mut two = select(&two, &["//p:x", "//p:y"], plain())?;
    cross(&mut one, &mut two, &gates).await?;

    let (one, two) = both(one, two).await?;
    assert_eq!(batch_builders(&one)?, ["x by seed", "y by one"]);
    assert_eq!(batch_builders(&two)?, ["x by two", "y by seed"]);
    Ok(())
}

/// C7: the plain run holds `x` and has a new `y` to build, so it waits for the
/// forced run, which is building the old one; that build reaches `x`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c7_a_forced_run_and_a_plain_run_waiting_to_build_both_finish() -> anyhow::Result<()> {
    let home = Home::new()?;
    home.seed("seed", y_reaching_x(), &["//p:x"]).await?;
    let (y, w) = (Gate::new(), Gate::new());
    let after_an_edit = vec![target("//p:x", &[], &[]), edited("//p:y", &["//p:x"])];
    let one = home.engine(
        "one",
        after_an_edit,
        Setup {
            parse: &[("//p:y", &y)],
            ..Setup::default()
        },
    )?;
    let two = home.engine(
        "two",
        y_reaching_x(),
        Setup {
            run: &[("//p:w", &w)],
            ..Setup::default()
        },
    )?;

    let mut one = select(&one, &["//p:x", "//p:y"], plain())?;
    one.finished("//p:x").await?;
    let two = select(&two, &["//p:y", "//p:x"], forced())?;
    w.reached("the forced run building y").await?;
    y.open();
    w.open();

    let (one, two) = both(one, two).await?;
    assert_eq!(batch_builders(&one)?, ["x by seed", "y by one"]);
    assert_eq!(batch_builders(&two)?, ["x by two", "y by two"]);
    Ok(())
}

// ---- C8 and clean ----

/// `x` and `y`, keeping several revisions of each.
fn with_history(ts: [Target; 2]) -> Vec<Target> {
    ts.into_iter()
        .map(|t| Target {
            cache: Some(Value::Map(HashMap::from([
                ("enabled".to_string(), Value::Bool(true)),
                ("history".to_string(), Value::Int(10)),
            ]))),
            ..t
        })
        .collect()
}

/// `heph tool clean //p:x //p:y`, started.
fn start_clean(engine: &Arc<Engine>) -> anyhow::Result<JoinHandle<anyhow::Result<usize>>> {
    let m = named(&["//p:x", "//p:y"])?;
    let engine = Arc::clone(engine);
    Ok(tokio::spawn(async move {
        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &m, Discovery::Complete)
            .await?;
        anyhow::ensure!(stats.errored == 0, "{stats:?}");
        Ok(stats.revisions_removed)
    }))
}

/// Wait until a clean has come to `idle`'s target: either it is still in its
/// gateway, or it is past it and took the revision nobody reads.
async fn clean_reached(engine: &Engine, idle: &Revision) -> anyhow::Result<()> {
    let addr = parse_addr(idle.addr)?;
    let since = std::time::Instant::now();
    loop {
        if engine.result_lock().try_lock_target(&addr)?.is_none() || !cached(engine, idle)? {
            return Ok(());
        }
        anyhow::ensure!(
            since.elapsed() < HANG,
            "the clean never came to {}",
            idle.addr
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Seed `x` and `y`, each beside a revision from before an edit. The engine
/// that runs next, the read revisions, and the idle ones.
async fn x_and_y_beside_idle(
    home: &Home,
    backend: LockBackend,
) -> anyhow::Result<(Arc<Engine>, [Revision; 2], [Revision; 2])> {
    let before = || with_history([edited("//p:x", &[]), edited("//p:y", &[])]);
    let both = ["//p:x", "//p:y"];
    home.seed("idle", before(), &both).await?;
    home.seed("seed", current(), &both).await?;
    let old = home.engine("old", before(), Setup::default())?;
    let idle = [
        revision(&old, "//p:x").await?,
        revision(&old, "//p:y").await?,
    ];
    let one = home.engine(
        "one",
        current(),
        Setup {
            backend,
            ..Setup::default()
        },
    )?;
    let read = [
        revision(&one, "//p:x").await?,
        revision(&one, "//p:y").await?,
    ];
    for rev in idle.iter().chain(&read) {
        anyhow::ensure!(cached(&one, rev)?, "{} was not seeded", rev.addr);
    }
    Ok((one, read, idle))
}

fn current() -> Vec<Target> {
    with_history([target("//p:x", &[], &[]), target("//p:y", &[], &[])])
}

/// C8: each run holds one target, a clean of both is under way, and each run
/// then builds the other target, whose gateway that clean takes.
async fn runs_cross_a_clean(backend: LockBackend) -> anyhow::Result<()> {
    let home = Home::new()?;
    let (one, read, idle) = x_and_y_beside_idle(&home, backend).await?;
    // The in-memory locks are one engine's own, so there the three requests are
    // one process's, as an embedder's are.
    let engine = |label| match backend {
        LockBackend::Mem => Ok(Arc::clone(&one)),
        LockBackend::Fs => home.engine(label, current(), Setup::default()),
    };
    let (two, cleaner) = (engine("two")?, engine("cleaner")?);

    let ask = |e: &Arc<Engine>, rs: &Arc<RequestState>, addr, opts: ResultOptions| {
        let (e, rs) = (Arc::clone(e), Arc::clone(rs));
        tokio::spawn(async move {
            e.result_addr(rs, &parse_addr(addr)?, OutputMatcher::All, &opts)
                .await
        })
    };
    let request = |e: &Arc<Engine>| {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        (e.new_state_with_events(false, Some(tx)), events)
    };
    let ((one_rs, one_events), (two_rs, two_events)) = (request(&one), request(&two));
    let x = finish(ask(&one, &one_rs, "//p:x", plain())).await?;
    let y = finish(ask(&two, &two_rs, "//p:y", plain())).await?;
    let clean = start_clean(&cleaner)?;
    for rev in &idle {
        clean_reached(&cleaner, rev).await?;
    }

    let new_y = Running {
        run: ask(&one, &one_rs, "//p:y", forced()),
        events: one_events,
    };
    let new_x = Running {
        run: ask(&two, &two_rs, "//p:x", forced()),
        events: two_events,
    };
    let (new_y, new_x) = both(new_y, new_x).await?;
    assert!(!clean.is_finished(), "clean did not wait for the readers");
    let two_label = match backend {
        LockBackend::Mem => "one",
        LockBackend::Fs => "two",
    };
    assert_eq!(builders(&x), ["x by seed"]);
    assert_eq!(builders(&y), ["y by seed"]);
    assert_eq!(builders(&new_y), ["y by one"]);
    assert_eq!(builders(&new_x), [format!("x by {two_label}")]);

    drop((x, y, new_x, new_y, one_rs, two_rs));
    finish(clean).await.context("the clean")?;
    for rev in &read {
        assert!(!cached(&cleaner, rev)?, "{} was not cleaned", rev.addr);
    }
    Ok(())
}

/// C8 across processes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c8_two_runs_and_a_clean_of_what_they_hold_all_finish() -> anyhow::Result<()> {
    runs_cross_a_clean(LockBackend::Fs).await
}

/// C8 inside one process, under the in-memory locks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn c8_two_requests_and_a_clean_under_memory_locks_all_finish() -> anyhow::Result<()> {
    runs_cross_a_clean(LockBackend::Mem).await
}

/// A clean waits for a reader, deletes nothing under it, and deletes the
/// revision once it is let go of.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_clean_deletes_a_read_revision_once_it_is_released() -> anyhow::Result<()> {
    for backend in [LockBackend::Fs, LockBackend::Mem] {
        let home = Home::new()?;
        let (one, read, idle) = x_and_y_beside_idle(&home, backend).await?;
        let held = finish(start_addr(&one, "//p:x", OutputMatcher::All, plain()).run).await?;

        let clean = start_clean(&one)?;
        clean_reached(&one, &idle[0]).await?;
        assert!(!clean.is_finished(), "clean did not wait for the reader");
        assert!(cached(&one, &read[0])?, "deleted under its reader");
        assert_eq!(builders(&held), ["x by seed"]);

        drop(held);
        assert_eq!(finish(clean).await.context("the clean")?, 4);
        for rev in read.iter().chain(&idle) {
            assert!(!cached(&one, rev)?, "{} was not cleaned", rev.addr);
        }
    }
    Ok(())
}

// ---- A run keeps the bytes it resolved ----

/// `p` is rebuilt, to other bytes, after another run folded its hashout into a
/// key and before that run stages it. Both succeed, and what the consumer read
/// is what its key names: whether it found `p` cached or built it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_forced_between_a_hashout_and_its_staging_stages_the_keyed_bytes()
-> anyhow::Result<()> {
    let targets = || {
        let mut consumer = target("//p:c", &["//p:p"], &[]);
        // Copies who built `p`.
        consumer.run = Some("read -r who < $SRC; echo \"$who\" > $OUT".to_string());
        // Hashed, so the key of `c` waits for it.
        consumer
            .deps
            .insert("slow".to_string(), vec!["//p:slow".to_string()]);
        vec![target("//p:p", &[], &[]), uncached("//p:slow"), consumer]
    };
    for cached_before in [true, false] {
        let home = Home::new()?;
        if cached_before {
            home.seed("seed", targets(), &["//p:p"]).await?;
        }
        let slow = Gate::new();
        let one = home.engine(
            "one",
            targets(),
            Setup {
                run: &[("//p:slow", &slow)],
                ..Setup::default()
            },
        )?;
        let two = home.engine("two", targets(), Setup::default())?;

        let mut one = start_addr(&one, "//p:c", OutputMatcher::All, plain());
        one.finished("//p:p").await?;
        slow.reached("the key of c, waiting for slow").await?;
        assert_eq!(force_to_the_end(&two, "//p:p").await?, ["p by two"]);
        // Its cleanup is over, and left what `one` resolved.
        let p = revision(&two, "//p:p").await?;
        assert!(
            two.stores_superseded(&parse_addr(p.addr)?, &p.hashin)?,
            "the old p was deleted while a run resolves, cached before: {cached_before}"
        );
        slow.open();

        let c = finish(one.run)
            .await
            .with_context(|| format!("the consumer, p cached before: {cached_before}"))?;
        let resolved = if cached_before { "seed" } else { "one" };
        assert_eq!(builders(&c), [format!("p by {resolved}")]);

        // `c` was not cached under the key the new `p` gives it.
        let later = home.engine("later", targets(), Setup::default())?;
        let c = finish(start_addr(&later, "//p:c", OutputMatcher::All, plain()).run).await?;
        assert_eq!(builders(&c), ["p by two"]);
    }
    Ok(())
}

/// Another run rebuilds a target this one finished and still has to hand out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_forced_run_hands_out_what_it_built_after_another_replaced_it() -> anyhow::Result<()> {
    for fail_fast in [false, true] {
        let home = Home::new()?;
        let y = Gate::new();
        let one = home.engine(
            "one",
            x_y_and_group(),
            Setup {
                parse: &[("//p:y", &y)],
                ..Setup::default()
            },
        )?;
        let two = home.engine("two", x_y_and_group(), Setup::default())?;

        let m = named(&["//p:x", "//p:y"])?;
        let mut one = start(&one, m, OutputMatcher::All, forced(), fail_fast);
        one.finished("//p:x").await?;
        let new_x = finish(start_addr(&two, "//p:x", OutputMatcher::All, forced()).run).await?;
        y.open();

        let one = finish(one.run).await?;
        assert_eq!(batch_builders(&one)?, ["x by one", "y by one"]);
        assert_eq!(builders(&new_x), ["x by two"]);
    }
    Ok(())
}

/// A request that let go of `x` and asks for it again after another run replaced
/// it, and cleaned up what it replaced, is told so: it is not served the bytes
/// written since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_released_output_replaced_since_is_a_changed_revision() -> anyhow::Result<()> {
    let home = Home::new()?;
    home.seed("seed", x_y_and_group(), &["//p:x"]).await?;
    let one = home.engine("one", x_y_and_group(), Setup::default())?;
    let two = home.engine("two", x_y_and_group(), Setup::default())?;

    let rs = one.new_state();
    let read = || {
        let (one, rs) = (Arc::clone(&one), Arc::clone(&rs));
        finish(tokio::spawn(async move {
            one.result_addr(rs, &parse_addr("//p:x")?, OutputMatcher::All, &plain())
                .await
        }))
    };
    assert_eq!(builders(&*read().await?), ["x by seed"]);
    assert_eq!(force_to_the_end(&two, "//p:x").await?, ["x by two"]);
    // Nothing was resolving, so the old bytes are gone.
    let x = revision(&two, "//p:x").await?;
    assert!(!two.stores_superseded(&parse_addr(x.addr)?, &x.hashin)?);

    match read().await {
        Ok(r) => anyhow::bail!("served {:?}", builders(&r)),
        Err(e) => assert!(is_revision_changed(&e), "{e:#}"),
    }
    Ok(())
}

/// A plain run keeps a target it finished, though another build of it, from
/// edited sources, trims the revision before this run hands it out: a target
/// keeps one by default.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_plain_run_keeps_a_finished_target_another_build_would_trim() -> anyhow::Result<()> {
    let home = Home::new()?;
    let y = Gate::new();
    let one = home.engine(
        "one",
        x_y_and_group(),
        Setup {
            parse: &[("//p:y", &y)],
            ..Setup::default()
        },
    )?;
    let two = home.engine("two", vec![edited("//p:x", &[])], Setup::default())?;

    let mut one = select(&one, &["//p:x", "//p:y"], plain())?;
    one.finished("//p:x").await?;
    // Its trim runs in the background: drained, so it is over.
    let new_x = tokio::time::timeout(HANG, common::run_drain(&two, "//p:x"))
        .await
        .context("the edited build")?;
    assert_eq!(new_x, built_by("//p:x", "two"));
    y.open();

    let one = finish(one.run).await?;
    assert_eq!(batch_builders(&one)?, ["x by one", "y by one"]);
    Ok(())
}
