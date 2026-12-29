//! The engine half of the exec-runner seam: turn a runner *address* into a
//! rewritten spec.
//!
//! `hexecrunner` cannot do this itself. Reading a runner target's output is
//! `Engine::result_addr`, and the engine already depends on that crate through
//! every driver — naming it there would close a dependency cycle. So the
//! resolver is installed into the crate's process-global slot at engine
//! construction, the same way `hproc`'s supervisor sink is.

use crate::engine::Engine;
use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{Input, InputOrigin, TargetDef};
use crate::engine::expand::{HashinRunner, RunnerGroupSelection, keyed_on_hashin};
use crate::engine::meta::keyed_entries;
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::result::ResultOptions;
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hexecrunner::config::{RUNNER_JSON, RunnerConfig};
use hexecrunner::registry::RunnerRegistry;
use hexecrunner::{PrepareOutcome, RunnerHost, SpecRewrite};
use hmodel::htaddr::Addr;
use hplugin::eresult::EResult;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

/// Resolves runner addresses against the live engine and dispatches through the
/// registry.
pub struct EngineRunnerHost {
    /// Weak so the host, which lives in a process-global, cannot keep the
    /// engine alive past its own teardown.
    engine: Weak<Engine>,
    registry: Arc<RunnerRegistry>,
    /// Parsed configs, keyed on the runner target's **hashout**.
    ///
    /// The hashout is content-addressed, so a given hashout always parses to
    /// the same config — the cache is sound process-wide and bounded by the
    /// number of distinct runner configurations, which is tiny.
    ///
    /// Note what is *not* cached: the `result_addr` call itself. Memoizing that
    /// on the address would let a waiter skip the `DepDag` edge insert, which
    /// is the engine's only synchronous cycle check — a real dependency cycle
    /// would then hang in the memoizer instead of surfacing as a typed
    /// `CycleError`. `ProviderExecutor::result` documents this; the rule is
    /// "cache the derived value, never the resolution".
    parsed: Mutex<HashMap<String, RunnerConfig>>,
}

/// The runs going on in an engine, by [`RunRequest::run_id`]: what a run may
/// ask the engine for is read from its own def.
///
/// [`RunRequest::run_id`]: crate::engine::driver::RunRequest::run_id
pub(crate) type LiveRuns = parking_lot::Mutex<HashMap<String, Arc<LiveRun>>>;

/// One call of a driver's `run`.
pub(crate) struct LiveRun {
    /// The run's own state: its parent is `target`, so a runner resolved on it
    /// is an edge from the target that waits for it.
    rs: Arc<RequestState>,
    /// The def the run was given: after `apply_transitive`, with its groups
    /// not expanded.
    target: Arc<TargetDef>,
    driver: Arc<crate::engine::engine::Driver>,
}

/// Holds a run in [`LiveRuns`], until the driver's `run` returned or was
/// dropped.
pub(crate) struct RunRegistration {
    engine: Arc<Engine>,
    id: String,
}

impl RunRegistration {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
}

impl Drop for RunRegistration {
    fn drop(&mut self) {
        // Dropped after the lock: it can be the last holder of the whole request.
        let run = self.engine.live_runs.lock().remove(&self.id);
        drop(run);
    }
}

impl LiveRun {
    /// Refuse a runner that is not a hashed runner input of the run's target.
    ///
    /// The runner's output reaches the target's key through that input alone.
    /// Under any other runner the run would make an output that no key
    /// describes; and if that runner were built from the target, each would
    /// wait for the other, with no edge to show the cycle.
    fn refuse_undeclared(&self, asked: &TargetAddr) -> anyhow::Result<()> {
        let inputs = self.target.inputs.iter();
        let runners: Vec<&Input> = inputs.filter(|i| i.origin == InputOrigin::Runner).collect();
        if runners.iter().any(|i| i.hashed && i.r#ref == *asked) {
            return Ok(());
        }
        let has = if runners.is_empty() {
            "it declares no runner".to_string()
        } else {
            let runners = runners.iter().map(|i| {
                let unhashed = if i.hashed { "" } else { " (not hashed)" };
                format!("{}{unhashed}", i.r#ref)
            });
            format!("it declares {}", runners.collect::<Vec<_>>().join(", "))
        };
        anyhow::bail!(
            "{}: driver {:?} asked to run in the runner {asked}, which the target's cache key \
             does not cover: {has}. A driver declares the runner of each run as a hashed input \
             with the origin `Runner`",
            self.target.addr,
            self.driver.name,
        )
    }
}

impl EngineRunnerHost {
    pub fn new(engine: Weak<Engine>, registry: Arc<RunnerRegistry>) -> Self {
        Self {
            engine,
            registry,
            parsed: Mutex::new(HashMap::new()),
        }
    }

    /// The live run this exec belongs to.
    fn live_run(&self, run_id: &str) -> anyhow::Result<(Arc<Engine>, Arc<LiveRun>)> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("exec runner: engine is gone"))?;
        let run = engine.live_runs.lock().get(run_id).cloned();
        let run = run.ok_or_else(|| {
            anyhow::anyhow!(
                "exec runner: no run '{run_id}' is going on. A runner is resolved while the \
                 target that declares it runs, by the run's own id (`RunRequest::run_id`)."
            )
        })?;
        Ok((engine, run))
    }

    /// Read `runner.json` out of a resolved runner target's artifacts.
    ///
    /// The contract is exactly one file, named [`RUNNER_JSON`]. Enforced rather
    /// than "take the first": a driver that emits two files, or none, is a bug
    /// the runner's author needs told about by address, not something to guess
    /// past.
    pub(crate) fn read_config(res: &EResult, addr: &str) -> anyhow::Result<Vec<u8>> {
        use std::io::Read as _;

        let mut found: Option<Vec<u8>> = None;
        let mut seen: Vec<String> = Vec::new();
        for artifact in &res.artifacts {
            let walk = artifact
                .walk()
                .map_err(|e| anyhow::anyhow!("runner {addr}: read outputs: {e}"))?;
            for entry in walk {
                let entry =
                    entry.map_err(|e| anyhow::anyhow!("runner {addr}: read outputs: {e}"))?;
                let name = entry.path.to_string_lossy().to_string();
                let hcore::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry.kind
                else {
                    continue;
                };
                seen.push(name.clone());
                if !name.ends_with(RUNNER_JSON) {
                    continue;
                }
                if found.is_some() {
                    anyhow::bail!(
                        "runner {addr}: produced more than one {RUNNER_JSON}; a runner target's \
                         output must be exactly that one file"
                    );
                }
                let mut buf = Vec::new();
                data.read_to_end(&mut buf)
                    .map_err(|e| anyhow::anyhow!("runner {addr}: read {RUNNER_JSON}: {e}"))?;
                found = Some(buf);
            }
        }

        found.ok_or_else(|| {
            anyhow::anyhow!(
                "runner {addr}: produced no {RUNNER_JSON}. A runner target's output must be a \
                 single {RUNNER_JSON} file; this target produced: {}",
                if seen.is_empty() {
                    "nothing".to_string()
                } else {
                    seen.join(", ")
                }
            )
        })
    }

    /// Resolve the runner target for a run that declares it, and return its
    /// parsed config: the `runner.json` that the run's key covers.
    ///
    /// The resolution is a read of an input that was built before the run
    /// started, on the run's own state.
    ///
    /// The `Arc<EResult>` is dropped before this returns, and that is
    /// load-bearing rather than tidy: a resolved result carries a riding
    /// `flock` read guard on its address's result lock. Holding one for the
    /// lifetime of a spawned child would pin the runner target for every
    /// in-flight target at once, and any attempt to re-execute it would block
    /// on the write lock — a hang whose only symptom is an ENOENT on a lock
    /// file, with nothing pointing at locks.
    async fn resolve(
        &self,
        run_id: &str,
        addr: &TargetAddr,
    ) -> anyhow::Result<(RunnerConfig, Arc<LiveRun>)> {
        let (engine, run) = self.live_run(run_id)?;
        run.refuse_undeclared(addr)?;
        // A spawn's runner failure is reported as text, as it always was:
        // only `prepare_runner`'s callers read its causes.
        let cfg = resolve_config(
            &engine,
            Arc::clone(&run.rs),
            addr,
            &self.registry,
            Some(DeclaredBy {
                consumer: &run.target.addr,
                parsed: &self.parsed,
            }),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{e:#}"))?;
        Ok((cfg, run))
    }
}

/// Whether `target` runs through an exec runner.
pub(crate) fn names_a_runner(target: &TargetDef) -> bool {
    let mut inputs = target.inputs.iter();
    inputs.any(|i| i.origin == InputOrigin::Runner)
}

/// Refuse the runner at `addr` when its dependents are keyed on its `hashin`,
/// or it is a group of such a target (H7, [`HashinRunner`]), whatever the
/// driver labelled the input that names it.
///
/// Call it once the runner's result is in: the defs read here are then the
/// ones that result memoized on `rs`, so nothing is evaluated and no cycle can
/// be met outside the graph that reports it.
async fn refuse_hashin_runner(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    addr: &Addr,
) -> anyhow::Result<()> {
    let def = Arc::clone(engine)
        .get_def_no_track(Arc::clone(rs), addr)
        .await
        .with_context(|| format!("runner {addr}: read its definition"))?;
    let keyed = if def.target_def.transparent {
        Arc::clone(engine)
            .expanded_inputs_for(Arc::clone(rs), addr)
            .await
            .with_context(|| format!("runner {addr}: expand the group"))?
            .with_defs()
            .find(|(_, d)| keyed_on_hashin(&d.target_def))
            .map(|(_, d)| d.target_def.addr.clone())
    } else {
        keyed_on_hashin(&def.target_def).then(|| addr.clone())
    };
    match keyed {
        Some(keyed) => Err(HashinRunner {
            consumer: None,
            runner: addr.clone(),
            keyed,
            at: None,
        }
        .into()),
        None => Ok(()),
    }
}

/// Refuse to run `consumer` in what `res` holds of its runner input `runner`,
/// unless the consumer's key was made from it (D7, for the one input that no
/// run stages). The two come from one result, unless the runner's cache entry
/// went between the key and the run, and the runner built something else.
async fn check_within_key(
    engine: &Arc<Engine>,
    rs: &Arc<RequestState>,
    consumer: &Addr,
    runner: &TargetAddr,
    res: &EResult,
) -> anyhow::Result<()> {
    let expanded = Arc::clone(engine)
        .expanded_inputs_for(Arc::clone(rs), consumer)
        .await
        .with_context(|| format!("{consumer}: read its inputs"))?;
    let mut keyed = std::collections::HashSet::new();
    for (idx, (input, def)) in expanded.with_defs().enumerate() {
        // A runner that is a group is an input of its members, each via it.
        let declared = expanded.via(idx).map_or(&input.r#ref.r#ref, |v| &v.group);
        if input.origin != InputOrigin::Runner || *declared != runner.r#ref {
            continue;
        }
        let key = Arc::clone(engine)
            .dep_key(Arc::clone(rs), &def.target_def)
            .await?;
        let entries = keyed_entries(&input.r#ref, &key.entries)?;
        keyed.extend(entries.map(|m| m.hashout.clone()));
    }
    for artifact in &res.artifacts {
        let hashout = artifact
            .hashout()
            .with_context(|| format!("hashout of the runner {runner}"))?;
        if !keyed.contains(&hashout) {
            anyhow::bail!(
                "{consumer}: the runner {runner} is not the one that the target's cache key was \
                 made from ({hashout} is not in it). Its cache entry was removed or replaced \
                 during this build; run it again",
            );
        }
    }
    Ok(())
}

/// The run that [`resolve_config`] resolves one of the runner inputs for.
struct DeclaredBy<'a> {
    consumer: &'a Addr,
    /// See [`EngineRunnerHost::parsed`].
    parsed: &'a Mutex<HashMap<String, RunnerConfig>>,
}

/// Resolve the runner target at `addr` on `rs` and return its parsed,
/// validated config.
///
/// The resolution is `result_for` on `rs`, so it is an edge from `rs`'s
/// parent in that request's graph. For a run (`run`), the config is held to
/// the run's key, and its parse is cached by hashout; the resolution itself is
/// never cached.
async fn resolve_config(
    engine: &Arc<Engine>,
    rs: Arc<RequestState>,
    addr: &TargetAddr,
    registry: &RunnerRegistry,
    run: Option<DeclaredBy<'_>>,
) -> anyhow::Result<RunnerConfig> {
    let formatted = addr.r#ref.format();

    // Always resolved, never memoized here — see `parsed`. `addr` selects
    // no group (refused in `prepare`, and a prepared runner is built from a
    // bare address), so this reads every group: the config *is* the output.
    let res = Arc::clone(engine)
        .result_for(Arc::clone(&rs), addr, &ResultOptions::default())
        .await
        // Typed causes kept: a credential walk tells a cycle from a skip by
        // its `CycleError`.
        .with_context(|| format!("runner {formatted}: resolve"))?;
    refuse_hashin_runner(engine, &rs, &addr.r#ref).await?;
    if let Some(run) = &run {
        check_within_key(engine, &rs, run.consumer, addr, &res).await?;
    }
    let parsed = run.map(|r| r.parsed);

    let hashout = res
        .artifacts_meta
        .first()
        .map(|m| m.hashout.clone())
        .unwrap_or_default();

    if !hashout.is_empty()
        && let Some(parsed) = parsed
        && let Ok(cache) = parsed.lock()
        && let Some(hit) = cache.get(&hashout)
    {
        return Ok(hit.clone());
    }

    let bytes = EngineRunnerHost::read_config(&res, &formatted)?;
    // Drop the read guard before anything slow (a session start) runs.
    drop(res);

    let cfg = RunnerConfig::parse(&bytes, &formatted)?;
    registry.validate(&formatted, &cfg)?;

    if !hashout.is_empty()
        && let Some(parsed) = parsed
        && let Ok(mut cache) = parsed.lock()
    {
        cache.insert(hashout, cfg.clone());
    }
    Ok(cfg)
}

impl Engine {
    /// Register a run of `target` by `driver`, under an id of its own, for as
    /// long as what comes back is held.
    ///
    /// The id is process-unique, as request ids are: a process can hold
    /// several engines, and [`RunnerHost::owns`] picks one by it.
    pub(crate) fn begin_run(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Arc<TargetDef>,
        driver: &Arc<crate::engine::engine::Driver>,
    ) -> RunRegistration {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let id = format!("{}/run-{n}", rs.request_id());
        let run = Arc::new(LiveRun {
            rs: Arc::clone(rs),
            target: Arc::clone(target),
            driver: Arc::clone(driver),
        });
        self.live_runs.lock().insert(id.clone(), run);
        RunRegistration {
            engine: Arc::clone(self),
            id,
        }
    }

    /// Resolve the runner target at `addr` on `rs` and hold its parsed config,
    /// to spawn under with [`hexecrunner::RunnerRef::prepared`].
    ///
    /// For a caller whose resolution must be an edge from `rs`'s parent (a
    /// credential's walk resolves its runners on the credential's state, so a
    /// runner that depends on the credential's consumer is a `CycleError`),
    /// and whose spawns must not look the request up again. The runner's
    /// result is dropped before this returns (see `resolve`): what is held is
    /// the config and this engine's registry, which pin nothing.
    pub async fn prepare_runner(
        self: &Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<hexecrunner::PreparedRunner> {
        let cfg = resolve_config(
            self,
            rs,
            &TargetAddr::from(addr.clone()),
            &self.exec_runners,
            None,
        )
        .await?;
        Ok(hexecrunner::PreparedRunner::new(
            addr.clone(),
            cfg,
            Arc::clone(&self.exec_runners),
        ))
    }
}

impl Engine {
    /// Whether a target with `inputs` runs through an exec runner that keeps
    /// the presented credential files it started with (R-E3,
    /// [`ExecRunner::pins_presented_files`]), so a rewrite never reaches it.
    ///
    /// No runner input: the target runs here and sees every rename. A runner
    /// whose `runner.json` cannot be read, or that names no registered
    /// runner, is taken to pin: an event never claims a refresh the target
    /// may not see. (Its spawn fails on the same resolution anyway.)
    ///
    /// The resolution is the one the exec driver makes at spawn
    /// ([`EngineRunnerHost::resolve`]), from the same run, under the same
    /// pools: the runner is a hashed input, built before `hashin`, so this
    /// reads a result and waits on nothing the spawn would not. Each result,
    /// and its riding read lock, is dropped before anything else is asked.
    ///
    /// [`ExecRunner::pins_presented_files`]: hexecrunner::registry::ExecRunner::pins_presented_files
    pub(crate) async fn runner_pins_files(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        inputs: &[Input],
    ) -> bool {
        for input in inputs.iter().filter(|i| i.origin == InputOrigin::Runner) {
            let addr = &input.r#ref.r#ref;
            match self.runner_config(rs, addr).await {
                Ok(cfg) => {
                    if self
                        .exec_runners
                        .get(&cfg.runner)
                        .is_none_or(|r| r.pins_presented_files())
                    {
                        return true;
                    }
                }
                Err(e) => {
                    tracing::debug!(
                        runner = %addr.format(),
                        error = %format!("{e:#}"),
                        "could not tell whether the exec runner keeps the presented credential \
                         files; taking it to"
                    );
                    return true;
                }
            }
        }
        false
    }

    /// Refuse `target`, whose dependents are keyed on its `hashin`, under a
    /// runner that reads host variables at each spawn (H7): its run sees them,
    /// and no hash holds them.
    ///
    /// The other refusals of `hashin_mode::check` are made on the def. This
    /// one is in the runner's output, so it waits until the target is about
    /// to run, or to be realized for a dependent: a hit may have been built
    /// before the target said `"inputs"`, which is not in its key. The runner
    /// is a hashed input, so it is built by now. Answered once per request,
    /// and free for a target with no runner or another mode.
    ///
    /// `rs`'s parent is `target`.
    pub(crate) async fn refuse_unhashed_runner_env(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Arc<TargetDef>,
    ) -> anyhow::Result<()> {
        if !names_a_runner(target) || !keyed_on_hashin(target) {
            return Ok(());
        }
        let key = AddrKey(target.addr.clone());
        rs.memoized(&rs.data.mem_runner_env, key, || {
            enclose::enclose!((self => engine, rs, target) move || async move {
                engine.check_runner_env(&rs, &target).await
            })
        })
        .await
        .map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    async fn check_runner_env(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &TargetDef,
    ) -> anyhow::Result<()> {
        let runners = target.inputs.iter();
        for input in runners.filter(|i| i.origin == InputOrigin::Runner) {
            let runner = &input.r#ref.r#ref;
            let cfg = self.runner_config(rs, runner).await?;
            let names: Vec<String> = cfg.runtime_pass_env().map(|n| format!("`{n}`")).collect();
            if names.is_empty() {
                continue;
            }
            anyhow::bail!(
                "{}: `cache.key_on = \"inputs\"` cannot go with the runner {runner}, whose \
                 `runtime_pass_env` passes {}: the run can read the host's value, no cache key \
                 holds it, and dependents would keep results built from an old value. Drop {} \
                 from the runner's `runtime_pass_env`, or set `\"key_on\": \"output\"` in `cache` \
                 on the target",
                target.addr,
                names.join(", "),
                if names.len() == 1 { "it" } else { "them" },
            );
        }
        Ok(())
    }

    /// The `runner.json` the runner target at `addr` produced, parsed.
    async fn runner_config(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<RunnerConfig> {
        let formatted = addr.format();
        // A bare address selects no group, so `result_for` reads them all:
        // the config *is* the output.
        let runner = TargetAddr::from(addr.clone());
        let res = Arc::clone(self)
            .result_for(Arc::clone(rs), &runner, &ResultOptions::default())
            .await
            // Typed causes kept: a stop, or a runner that failed on its own,
            // is not the failure of the target that names it.
            .with_context(|| format!("runner {formatted}: resolve"))?;
        refuse_hashin_runner(self, rs, addr).await?;
        let bytes = EngineRunnerHost::read_config(&res, &formatted)?;
        drop(res);
        RunnerConfig::parse(&bytes, &formatted)
    }

    /// How a process inside a target run through the runner target at
    /// `addr` reaches `endpoint` on this host
    /// ([`HostRoute::route_to_client`]).
    ///
    /// Nothing here is cached and nothing reaches a hash: the runner target
    /// is one of the consumer's hashed inputs, built before it ran, so this
    /// is a read of a resolved result through the consumer's own request,
    /// the same read the run's runner host makes, and the result's read
    /// guard is dropped before the runner is asked (see
    /// [`EngineRunnerHost::resolve`]). A runner target that cannot be read
    /// here is unreachable: the answer fails closed, and the spawn would fail
    /// on the same resolution.
    ///
    /// [`HostRoute::route_to_client`]: hexecrunner::registry::HostRoute::route_to_client
    pub(crate) async fn runner_route_to_client(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        endpoint: &hexecrunner::client::ClientEndpoint,
    ) -> hexecrunner::client::ClientRoute {
        let cfg = match self.runner_config(rs, addr).await {
            Ok(cfg) => cfg,
            Err(e) => {
                return hexecrunner::client::ClientRoute::unreachable(format!(
                    "its runner.json could not be read: {e:#}"
                ));
            }
        };
        self.exec_runners
            .route_to_client(&addr.format(), &cfg, endpoint, rs.ctoken())
            .await
    }
}

#[async_trait::async_trait]
impl RunnerHost for EngineRunnerHost {
    fn owns(&self, run_id: &str) -> bool {
        self.engine
            .upgrade()
            .is_some_and(|e| e.live_runs.lock().contains_key(run_id))
    }

    fn alive(&self) -> bool {
        self.engine.strong_count() > 0
    }

    async fn prepare(
        &self,
        run_id: &str,
        addr: &TargetAddr,
        rewrite: SpecRewrite,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome> {
        // The config is the whole output, read with `All`: a `|group` would
        // key one group of what is read here (D3). Refused whatever the
        // driver labelled the input, before anything is resolved.
        if addr.output.is_some() {
            return Err(RunnerGroupSelection {
                consumer: None,
                runner: addr.clone(),
                at: None,
            }
            .into());
        }
        let (cfg, run) = self.resolve(run_id, addr).await?;
        let request_id = Some(run.rs.request_id().as_str());
        self.registry
            .prepare(request_id, &addr.r#ref.format(), &cfg, rewrite, tty, ctoken)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htpkg::PkgBuf;
    use std::path::PathBuf;

    /// The host refuses a runner ref that selects a group, whatever the
    /// driver labelled the input (D3): before it resolves anything, so the
    /// refusal holds with no engine behind it.
    #[tokio::test]
    async fn runner_host_refuses_group_ref() {
        let host = EngineRunnerHost::new(Weak::new(), Arc::new(RunnerRegistry::with_builtins()));
        let rewrite = SpecRewrite {
            program: PathBuf::from("/bin/true"),
            args: Vec::new(),
            env: Vec::new(),
            cwd: PathBuf::from("/"),
        };
        let runner = TargetAddr::parse("//t:r|g", &PkgBuf::from("")).expect("ref");
        let ctoken = StdCancellationToken::new();
        let err = match host.prepare("req", &runner, rewrite, false, &ctoken).await {
            Ok(_) => panic!("a runner ref with a |group was prepared"),
            Err(e) => e,
        };
        assert_eq!(
            format!("{err:#}"),
            r#"runner "//t:r|g" selects output group "g": a runner is read whole, so it takes no |group; name it "//t:r""#
        );
    }

    /// What stopped the read of a runner's config stays typed: a runner that
    /// failed is the one to blame, not the target naming it, and a stop is
    /// not a failure.
    #[tokio::test]
    async fn a_runner_that_cannot_be_read_keeps_its_cause() -> anyhow::Result<()> {
        use hbuiltins::pluginstatictarget::{Provider, Target};
        use hplugin::error::{UpstreamFailed, is_cancelled};

        let provider = Provider::new(vec![Target {
            addr: "//t:broken".to_string(),
            driver: "bash".to_string(),
            run: Some("exit 3".to_string()),
            out: HashMap::from([(String::new(), vec![RUNNER_JSON.to_string()])]),
            ..Default::default()
        }])?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(crate::engine::Config::for_tests(root.path()))?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);
        let runner = hmodel::htaddr::parse_addr("//t:broken")?;
        let consumer = hmodel::htaddr::parse_addr("//t:consumer")?;

        for stopped in [false, true] {
            let root = engine.new_state();
            if stopped {
                root.ctoken().cancel();
            }
            let rs = root.with_parent(consumer.clone());
            let e = match engine.runner_config(&rs, &runner).await {
                Ok(_) => panic!("stopped={stopped}: the runner was read"),
                Err(e) => e,
            };
            assert_eq!(is_cancelled(&e), stopped, "{e:#}");
            let blamed = hcore::hmemoizer::find::<UpstreamFailed>(&e).is_some();
            assert_eq!(blamed, !stopped, "{e:#}");
        }
        Ok(())
    }

    /// A run is held to the `runner.json` its key was made from: another
    /// output, as a runner rebuilt between the key and the run can have, is
    /// refused, for a runner named directly and through a group.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_runner_that_is_not_the_keys_is_refused() -> anyhow::Result<()> {
        use hbuiltins::pluginstatictarget::{Provider, Target};
        use hcore::htvalue::Value;

        let runner = |name: &str| Target {
            addr: format!("//t:{name}"),
            driver: "bash".to_string(),
            run: Some(format!("echo {name} > $OUT")),
            out: HashMap::from([(String::new(), vec![RUNNER_JSON.to_string()])]),
            ..Default::default()
        };
        let group = Target {
            addr: "//t:g".to_string(),
            driver: "group".to_string(),
            raw_config: HashMap::from([(
                "deps".to_string(),
                Value::List(vec![Value::String("//t:r".to_string())]),
            )]),
            ..Default::default()
        };
        let consumer = |name: &str, runner: &str| Target {
            addr: format!("//t:{name}"),
            driver: "bash".to_string(),
            run: Some("true".to_string()),
            raw_config: HashMap::from([("runner".to_string(), Value::String(runner.to_string()))]),
            ..Default::default()
        };
        let provider = Provider::new(vec![
            runner("r"),
            runner("rebuilt"),
            group,
            consumer("direct", "//t:r"),
            consumer("grouped", "//t:g"),
        ])?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(crate::engine::Config::for_tests(root.path()))?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);
        let at = |addr: &str| anyhow::Ok(TargetAddr::from(hmodel::htaddr::parse_addr(addr)?));

        for (consumer, runner) in [("//t:direct", "//t:r"), ("//t:grouped", "//t:g")] {
            let (consumer, runner) = (at(consumer)?.r#ref, at(runner)?);
            let rs = engine.new_state().with_parent(consumer.clone());
            for (built, kept) in [(&runner, true), (&at("//t:rebuilt")?, false)] {
                let res = Arc::clone(&engine)
                    .result_for(Arc::clone(&rs), built, &ResultOptions::default())
                    .await?;
                let held = check_within_key(&engine, &rs, &consumer, &runner, &res).await;
                match held {
                    Ok(()) => assert!(kept, "{consumer} ran under {built}"),
                    Err(e) => {
                        assert!(!kept, "{consumer} under {built}: {e:#}");
                        assert!(format!("{e:#}").contains("is not the one"), "{e:#}");
                    }
                }
            }
        }
        Ok(())
    }

    /// Both of the host's reads refuse a runner keyed on its inputs, direct or a
    /// member of a group, whatever the driver labelled the input (H7). A
    /// runner merely built with such a target is read.
    #[tokio::test]
    async fn runner_host_refuses_a_hashin_runner() -> anyhow::Result<()> {
        use hbuiltins::pluginstatictarget::{Provider, Target};
        use hcore::htvalue::Value;

        let runner = |name: &str, key_on: &str, deps: &[&str]| {
            Target {
            addr: format!("//t:{name}"),
            driver: "bash".to_string(),
            run: Some(
                r#"echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}}' > $OUT"#
                    .to_string(),
            ),
            out: HashMap::from([(String::new(), vec![RUNNER_JSON.to_string()])]),
            deps: deps
                .iter()
                .map(|d| ("in".to_string(), vec![(*d).to_string()]))
                .collect(),
            cache: Some(Value::Map(HashMap::from([(
                "key_on".to_string(),
                Value::String(key_on.to_string()),
            )]))),
            ..Default::default()
        }
        };
        let group = Target {
            addr: "//t:g".to_string(),
            driver: "group".to_string(),
            raw_config: HashMap::from([(
                "deps".to_string(),
                Value::List(vec![Value::String("//t:r".to_string())]),
            )]),
            ..Default::default()
        };
        let provider = Provider::new(vec![
            runner("r", "inputs", &[]),
            runner("built_with", "output", &["//t:r"]),
            group,
        ])?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(crate::engine::Config::for_tests(root.path()))?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        for (addr, refused) in [("//t:r", true), ("//t:g", true), ("//t:built_with", false)] {
            let at = hmodel::htaddr::parse_addr(addr)?;
            let prepared = engine.prepare_runner(engine.new_state(), &at).await;
            let config = engine.runner_config(&engine.new_state(), &at).await;
            for (read, res) in [
                ("prepare", prepared.map(drop)),
                ("config", config.map(drop)),
            ] {
                let Err(e) = res else {
                    assert!(!refused, "{read} {addr}: want a refusal");
                    continue;
                };
                assert!(refused, "{read} {addr}: {e:#}");
                let e = e
                    .downcast_ref::<HashinRunner>()
                    .with_context(|| format!("{read} {addr}: want the typed refusal"))?;
                assert_eq!(
                    (e.runner.format(), e.keyed.format()),
                    (addr.into(), "//t:r".into())
                );
                assert!(e.consumer.is_none());
            }
        }
        Ok(())
    }
}
