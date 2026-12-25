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
use crate::engine::driver::targetdef::{Input, InputOrigin, TargetDef, UnrunKey};
use crate::engine::expand::{HashinRunner, RunnerGroupSelection, keyed_unrun};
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

impl EngineRunnerHost {
    pub fn new(engine: Weak<Engine>, registry: Arc<RunnerRegistry>) -> Self {
        Self {
            engine,
            registry,
            parsed: Mutex::new(HashMap::new()),
        }
    }

    /// The live request this exec belongs to.
    ///
    /// `Engine::requests` holds only *root* request states — `with_parent`
    /// children share the same data and are never registered — so what comes
    /// back is root-scoped. That is fine here and worth being explicit about:
    /// the dep edge this resolution registers is `root → runner`, not
    /// `consumer → runner`. The consumer's edge already exists, because the
    /// runner is one of its hashed inputs; that Input is also what makes a
    /// self-referential runner a `CycleError` rather than a deadlock. This
    /// lookup is a read of an already-resolved result, not the thing that makes
    /// cycles safe.
    fn request(&self, request_id: &str) -> anyhow::Result<(Arc<Engine>, Arc<RequestState>)> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("exec runner: engine is gone"))?;
        let rs = {
            let requests = engine.requests.lock().map_err(|_poisoned| {
                anyhow::anyhow!("exec runner: request registry lock poisoned")
            })?;
            requests.get(request_id).and_then(Weak::upgrade)
        };
        let rs = rs.ok_or_else(|| {
            anyhow::anyhow!(
                "exec runner: request '{request_id}' is no longer live. The runner is resolved \
                 while the target that named it is executing, so this means the request was \
                 dropped mid-execution."
            )
        })?;
        Ok((engine, rs))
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

    /// Resolve the runner target and return its parsed config.
    ///
    /// The `Arc<EResult>` is dropped before this returns, and that is
    /// load-bearing rather than tidy: a resolved result carries a riding
    /// `flock` read guard on its address's result lock. Holding one for the
    /// lifetime of a spawned child would pin the runner target for every
    /// in-flight target at once, and any attempt to re-execute it would block
    /// on the write lock — a hang whose only symptom is an ENOENT on a lock
    /// file, with nothing pointing at locks.
    async fn resolve(&self, request_id: &str, addr: &TargetAddr) -> anyhow::Result<RunnerConfig> {
        let (engine, rs) = self.request(request_id)?;
        // A spawn's runner failure is reported as text, as it always was:
        // only `prepare_runner`'s callers read its causes.
        resolve_config(&engine, rs, addr, &self.registry, Some(&self.parsed))
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}"))
    }
}

/// Whether `target` runs through an exec runner.
pub(crate) fn names_a_runner(target: &TargetDef) -> bool {
    let mut inputs = target.inputs.iter();
    inputs.any(|i| i.origin == InputOrigin::Runner)
}

/// Refuse the runner at `addr` when its dependents can have a key without it
/// having run here, or it is a group of such a target (H7, [`HashinRunner`]), whatever the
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
            .find_map(|(_, d)| keyed_unrun(&d.target_def))
    } else {
        keyed_unrun(&def.target_def)
    };
    match keyed {
        Some((keyed, mode)) => Err(HashinRunner {
            consumer: None,
            runner: addr.clone(),
            keyed,
            mode,
            at: None,
        }
        .into()),
        None => Ok(()),
    }
}

/// Resolve the runner target at `addr` on `rs` and return its parsed,
/// validated config.
///
/// The resolution is `result_for` on `rs`, so it is an edge from `rs`'s
/// parent in that request's graph. `parsed`, when given, caches the parse by
/// hashout (see [`EngineRunnerHost::parsed`]); the resolution itself is never
/// cached.
async fn resolve_config(
    engine: &Arc<Engine>,
    rs: Arc<RequestState>,
    addr: &TargetAddr,
    registry: &RunnerRegistry,
    parsed: Option<&Mutex<HashMap<String, RunnerConfig>>>,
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

    /// Refuse `target`, one whose dependents need no run of it ([`UnrunKey`]),
    /// under a runner that reads host variables at each spawn (H7): its run
    /// sees them, and no hash holds them.
    ///
    /// The other refusals of `hashin_mode::check` are made on the def. This
    /// one is in the runner's output, so it waits until the target is about
    /// to run, or to be realized for a dependent: a hit may have been built
    /// before the target was given its mode, which is not in its key. The runner
    /// is a hashed input, so it is built by now. Answered once per request,
    /// and free for a target with no runner or another mode.
    ///
    /// `rs`'s parent is `target`.
    pub(crate) async fn refuse_unhashed_runner_env(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Arc<TargetDef>,
    ) -> anyhow::Result<()> {
        let Some(mode) = target.dependents_key().unrun() else {
            return Ok(());
        };
        if !names_a_runner(target) {
            return Ok(());
        }
        rs.data
            .mem_runner_env
            .once(
                AddrKey(target.addr.clone()),
                enclose::enclose!((self => engine, rs, target) move || async move {
                    engine.check_runner_env(&rs, &target, mode).await
                }),
            )
            .await
            .map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    async fn check_runner_env(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &TargetDef,
        mode: UnrunKey,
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
                "{}: {mode} cannot go with the runner {runner}, whose `runtime_pass_env` passes \
                 {}: the run can read the host's value, no cache key holds it, and dependents \
                 would keep results built from an old value. Drop {} from the runner's \
                 `runtime_pass_env`, or set {} on the target",
                target.addr,
                names.join(", "),
                if names.len() == 1 { "it" } else { "them" },
                mode.way_out(),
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
    /// ([`ExecRunner::route_to_client`]).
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
    /// [`ExecRunner::route_to_client`]: hexecrunner::registry::ExecRunner::route_to_client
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
    fn owns(&self, request_id: &str) -> bool {
        self.engine
            .upgrade()
            .and_then(|e| e.requests.lock().ok().map(|r| r.contains_key(request_id)))
            .unwrap_or(false)
    }

    fn alive(&self) -> bool {
        self.engine.strong_count() > 0
    }

    async fn prepare(
        &self,
        request_id: &str,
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
        let cfg = self.resolve(request_id, addr).await?;
        self.registry
            .prepare(&addr.r#ref.format(), &cfg, rewrite, tty, ctoken)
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
