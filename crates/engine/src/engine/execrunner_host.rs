//! The engine half of the exec-runner seam: turn a runner *address* into a
//! rewritten spec.
//!
//! `hexecrunner` cannot do this itself. Reading a runner target's output needs
//! `Engine::result_for`, and the engine already depends on that crate through
//! every driver, so naming the engine there would close a dependency cycle.
//! Instead, the engine installs the resolver into the crate's process-global
//! list of hosts, as it does with `hproc`'s supervisor sink.

use crate::engine::Engine;
use crate::engine::driver::targetdef::{Input, InputOrigin, TargetDef};
use crate::engine::driver::{Driver, TargetAddr};
use crate::engine::error::CancelledError;
use crate::engine::expand::{HashinRunner, RunnerGroupSelection, keyed_on_hashin};
use crate::engine::meta::keyed_entries;
use crate::engine::network_check::{is_runner, runner_of};
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::result::ResultOptions;
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hexecrunner::config::{RUNNER_JSON, RunnerConfig};
use hexecrunner::machine::attempts::Attempts;
use hexecrunner::machine::settings::{Found, Machine, Nothing, RunnerCas};
use hexecrunner::machine::variables::CaVars;
use hexecrunner::registry::{Network, RunnerRegistry};
use hexecrunner::{PrepareOutcome, PreparedRunner, RunnerHost, SpecRewrite};
use hmodel::htaddr::Addr;
use hplugin::eresult::EResult;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

/// Resolves runner addresses against the live engine and dispatches through the
/// registry.
pub struct EngineRunnerHost {
    /// Weak, so that the host, which a process-global holds, cannot keep the
    /// engine alive after its teardown.
    engine: Weak<Engine>,
    registry: Arc<RunnerRegistry>,
    /// Parsed configs, keyed on the runner target's **hashout**.
    ///
    /// The hashout is content-addressed, so a given hashout always parses to
    /// the same config. The cache is therefore sound for the whole process, and
    /// it holds at most one entry per distinct runner configuration, of which
    /// there are few.
    ///
    /// The `result_for` call itself is *not* cached: cache the derived value,
    /// never the resolution. Memoizing the call on the address would let a
    /// waiter skip the `DepDag` edge insert, which is the engine's only
    /// synchronous cycle check. A real dependency cycle would then hang in the
    /// memoizer instead of failing with a typed `CycleError`. See
    /// `ProviderExecutor::result`.
    parsed: Mutex<HashMap<String, RunnerConfig>>,
    /// The answer of each runner target, with the config it was asked for. heph
    /// asks a runner again only if its config changes.
    networks: Mutex<HashMap<Addr, (RunnerConfig, NetworkAnswer)>>,
    /// The reasons that heph has warned of. Many runner targets can have the same
    /// one, such as an old plugin.
    warned: Mutex<HashSet<Arc<str>>>,
}

/// The runs in progress in an engine, by [`RunRequest::run_id`]. The engine
/// reads from a run's own def what that run may ask for.
///
/// [`RunRequest::run_id`]: crate::engine::driver::RunRequest::run_id
pub(crate) type LiveRuns = parking_lot::Mutex<HashMap<String, Arc<LiveRun>>>;

/// One call of a driver's `run`.
pub(crate) struct LiveRun {
    /// The run's own state. Its parent is `target`, so resolving a runner on it
    /// adds an edge from the target that waits for the runner.
    rs: Arc<RequestState>,
    /// The def the run was given: after `apply_transitive`, with its groups
    /// not expanded.
    target: Arc<TargetDef>,
    driver: Arc<crate::engine::engine::Driver>,
    /// The runners that this run resolved. A run needs its runner's config twice:
    /// for the runner's CAs and to prepare the command.
    ///
    /// This is no memo on the address, which [`EngineRunnerHost::parsed`]
    /// forbids. The first resolution of the run is on `rs` too, so it already
    /// made the edge that shows a cycle.
    resolved: Mutex<HashMap<TargetAddr, RunnerConfig>>,
    /// The `failure_hint` of the runner that prepared the run's last command.
    /// Empty if no runner did, or if the runner supplies none.
    hint: Mutex<String>,
}

/// On which machine the commands in a runner run ([`RunnerRegistry::network`]).
#[derive(Debug, Clone)]
pub(crate) enum RunnerAnswer {
    /// This machine. These are the CAs that the runner's environment trusts
    /// already.
    ThisMachine(Arc<RunnerCas>),
    OtherMachine,
    /// The runner cannot say, or heph could not find out, for this reason. heph has
    /// logged a warning.
    Unknown(Arc<str>),
}

/// heph keeps each answer, also [`RunnerAnswer::Unknown`]. Only after an error does
/// it ask again.
type NetworkAnswer = Arc<Attempts<RunnerAnswer>>;

/// How long a runner has to say on which machine its commands run. Its targets wait
/// for that.
const NETWORK_LIMIT: Duration = Duration::from_secs(5);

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

    /// `e`, the failure of this run, with the hint that the runner of its command
    /// supplies. Only a command that failed gets it: the hint does not explain a
    /// stop, a timeout or a failure of heph.
    pub(crate) fn with_runner_hint(&self, e: anyhow::Error) -> anyhow::Error {
        if hplugin::error::is_cancelled(&e) || !crate::engine::failure_record::command_failed(&e) {
            return e;
        }
        let run = self.engine.live_runs.lock().get(&self.id).cloned();
        let hint = run.map(|run| {
            let mut hint = run.hint.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *hint)
        });
        match hint {
            Some(hint) if !hint.is_empty() => e.context(hplugin::diagnostic::RunnerHintFrame(hint)),
            _ => e,
        }
    }
}

impl Drop for RunRegistration {
    fn drop(&mut self) {
        // Dropped after the lock is released: `run` can be the last holder of
        // the whole request.
        let run = self.engine.live_runs.lock().remove(&self.id);
        drop(run);
    }
}

impl LiveRun {
    /// Refuse a runner that is not a hashed runner input of the run's target.
    ///
    /// The runner's output reaches the target's key through that input alone.
    /// Under any other runner, the run would make an output that no key
    /// describes. If that runner were built from the target, each would also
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
            networks: Mutex::default(),
            warned: Mutex::default(),
        }
    }

    /// The CAs of the runner at `addr`, which the run `run_id` declares.
    ///
    /// Fails only where the spawn would fail too: heph cannot read the runner, the
    /// runner does not start, or the run is cancelled.
    async fn runner_cas(
        &self,
        machine: &Machine,
        run_id: &str,
        addr: &TargetAddr,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunnerAnswer> {
        let (cfg, _) = self.resolve(run_id, addr).await?;
        self.cas_of(machine, &addr.r#ref, &cfg, ctoken).await
    }

    /// The CAs of the runner at `addr`, whose config is `cfg`. Fails only if the
    /// runner does not start.
    async fn cas_of(
        &self,
        machine: &Machine,
        addr: &Addr,
        cfg: &RunnerConfig,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunnerAnswer> {
        // Outside the attempt below, whose failure is only a warning. A runner
        // that does not start fails the target.
        let runner = addr.format();
        self.registry.start(&runner, cfg, ctoken).await?;
        let answer = {
            let mut networks = self.networks.lock().unwrap_or_else(PoisonError::into_inner);
            match networks.get(addr) {
                Some((of, answer)) if of == cfg => Arc::clone(answer),
                _ => {
                    let answer = NetworkAnswer::default();
                    let asked = (cfg.clone(), Arc::clone(&answer));
                    networks.insert(addr.clone(), asked);
                    answer
                }
            }
        };
        let answer = answer.get(|| async {
            let cas = async {
                let asked = self.registry.network(&runner, cfg, ctoken);
                let network = tokio::time::timeout(NETWORK_LIMIT, asked).await;
                let network = network.with_context(|| {
                    format!(
                        "the exec runner `{}` did not say within {} seconds on which machine its \
                         commands run",
                        cfg.runner,
                        NETWORK_LIMIT.as_secs()
                    )
                })??;
                match network {
                    Network::ThisMachine { env, cas } => {
                        let of_runner = machine.of_runner(env).await?;
                        let of_runner = of_runner.and_pem(cas).await?;
                        Ok(RunnerAnswer::ThisMachine(Arc::new(of_runner)))
                    }
                    Network::OtherMachine => {
                        tracing::debug!(
                            runner,
                            "the commands in the exec runner run on another machine, whose CAs heph \
                             cannot read yet; they get no CA bundle"
                        );
                        Ok(RunnerAnswer::OtherMachine)
                    }
                    Network::Unknown { reason } => {
                        let reason = Arc::from(reason);
                        self.warn_unknown(&runner, &reason);
                        Ok(RunnerAnswer::Unknown(reason))
                    }
                    // `Network` is open for the authors of plugins.
                    other => anyhow::bail!("{other:?} is no answer that heph knows"),
                }
            };
            cas.await.inspect_err(|e: &anyhow::Error| {
                tracing::warn!(
                    runner,
                    error = %format!("{e:#}"),
                    "could not tell which CAs the exec runner has; its targets run without \
                     those added to this machine"
                );
            })
        });
        // Dropped on a cancel, so that it does not count as an attempt. The targets
        // of another request that wait for it then make their own.
        tokio::select! {
            biased;
            () = ctoken.cancelled() => Err(CancelledError.into()),
            answer = answer => Ok(answer.unwrap_or_else(RunnerAnswer::Unknown)),
        }
    }

    /// Warn that the runner at the address `runner` does not say on which machine its
    /// commands run. Each reason gets one warning.
    fn warn_unknown(&self, runner: &str, reason: &Arc<str>) {
        let mut warned = self.warned.lock().unwrap_or_else(PoisonError::into_inner);
        if warned.insert(Arc::clone(reason)) {
            tracing::warn!(
                runner,
                reason = &**reason,
                "heph does not know on which machine the commands in the exec runner run; its targets \
                 run without the CAs added to this machine"
            );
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
    /// The output must be exactly one file, named [`RUNNER_JSON`]. A driver that
    /// emits two files, or none, has a bug. The error names the runner's address
    /// so that its author can fix it; taking the first file would hide the bug.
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
    /// The resolution, on the run's own state, only reads an input that was
    /// built before the run started.
    ///
    /// The `Arc<EResult>` must be dropped before this returns, because a
    /// resolved result holds a `flock` read guard on the result lock of its
    /// address. If a run held it for as long as its child process lives, every
    /// running target would keep the runner target locked. An attempt to execute
    /// the runner again would then block on the write lock. The only symptom of
    /// that hang is an ENOENT on a lock file, and nothing says that a lock is
    /// the cause.
    async fn resolve(
        &self,
        run_id: &str,
        addr: &TargetAddr,
    ) -> anyhow::Result<(RunnerConfig, Arc<LiveRun>)> {
        // The config is the whole output, so every group is read. A `|group`
        // would put only one of them in the consumer's key. It is refused
        // before anything is resolved, however the driver labelled the input.
        if addr.output.is_some() {
            return Err(RunnerGroupSelection {
                consumer: None,
                runner: addr.clone(),
                at: None,
            }
            .into());
        }
        let (engine, run) = self.live_run(run_id)?;
        run.refuse_undeclared(addr)?;
        let resolved = || run.resolved.lock().unwrap_or_else(PoisonError::into_inner);
        let known = resolved().get(addr).cloned();
        if let Some(cfg) = known {
            return Ok((cfg, run));
        }
        // A spawn reports a runner failure as text, because only the callers of
        // `prepare_runner` read its causes.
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
        resolved().insert(addr.clone(), cfg.clone());
        Ok((cfg, run))
    }
}

/// What commands get of the CAs added to this machine: see
/// [`Engine::network_report`].
#[derive(Debug)]
pub struct NetworkReport {
    /// `None` if heph did not look, or could not.
    pub found: Option<Found>,
    /// The runner of the target.
    pub runner: Option<Addr>,
    pub outcome: NetworkOutcome,
}

/// What a run gets.
#[derive(Debug)]
pub enum NetworkOutcome {
    /// The path of its bundle.
    Bundle(PathBuf),
    Nothing(Nothing),
    /// The runner does not say on which machine its commands run, or heph could not
    /// find out, for this reason.
    RunnerUnanswered(Arc<str>),
    /// The commands run on another machine, whose CAs heph cannot read yet.
    OtherMachine,
    /// There is a bundle, but it cannot reach the driver
    /// ([`Driver::gets_ca_bundle`]).
    PluginCannotReceive,
}

impl NetworkOutcome {
    /// What a run of `driver` gets.
    pub(crate) fn for_driver(self, driver: &dyn Driver) -> Self {
        match self {
            Self::Bundle(_) if !driver.gets_ca_bundle() => Self::PluginCannotReceive,
            other => other,
        }
    }

    pub(crate) fn bundle(self) -> Option<PathBuf> {
        match self {
            Self::Bundle(path) => Some(path),
            Self::Nothing(_)
            | Self::RunnerUnanswered(_)
            | Self::OtherMachine
            | Self::PluginCannotReceive => None,
        }
    }
}

/// What a command gets on a machine with added CAs, in a runner with the answer
/// `answer`.
async fn bundle_with(machine: &Machine, answer: RunnerAnswer) -> NetworkOutcome {
    match answer {
        // `machine` has already warned about a failure.
        RunnerAnswer::ThisMachine(runner) => match machine.bundle(&runner.cas).await {
            Ok(path) => NetworkOutcome::Bundle(path),
            Err(why) => NetworkOutcome::Nothing(why),
        },
        RunnerAnswer::OtherMachine => NetworkOutcome::OtherMachine,
        RunnerAnswer::Unknown(why) => NetworkOutcome::RunnerUnanswered(why),
    }
}

/// What a command gets whose runner has the answer `answer`. On a machine with
/// nothing to add, this does not wait for `answer`, so heph asks no runner there.
async fn find_bundle(
    machine: &Machine,
    answer: impl Future<Output = anyhow::Result<RunnerAnswer>>,
) -> anyhow::Result<NetworkOutcome> {
    match machine.check().await {
        Ok(()) => Ok(bundle_with(machine, answer.await?).await),
        Err(why) => Ok(NetworkOutcome::Nothing(why)),
    }
}

fn no_runner_host() -> RunnerAnswer {
    RunnerAnswer::Unknown("no host for exec runners is installed".into())
}

/// Gives the CAs added to this machine to the commands that heph starts for a
/// credential. It does not hold the engine, so it is for a command that can outlive
/// it.
#[derive(Clone)]
pub(crate) struct CredentialCas {
    machine: Arc<Machine>,
    vars: CaVars,
    runner_host: Option<Arc<EngineRunnerHost>>,
}

impl CredentialCas {
    pub(crate) fn of(engine: &Engine) -> Self {
        Self {
            machine: Arc::clone(&engine.machine),
            vars: engine.ca_vars().clone(),
            runner_host: engine.runner_host.get().cloned(),
        }
    }

    /// Point the CA variables of `env` at the bundle for a command that starts in
    /// `runner`, or on this machine without one. The credential sets the variables
    /// `declared`, so they keep their values.
    ///
    /// Fails only after a cancel, or if the runner does not start. A failure to find
    /// the CAs is a warning and leaves `env` as it is.
    pub(crate) async fn add_to(
        &self,
        env: &mut Vec<(OsString, OsString)>,
        declared: &BTreeSet<String>,
        runner: Option<&PreparedRunner>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<()> {
        let answer = async {
            match (runner, &self.runner_host) {
                (None, _) => Ok(RunnerAnswer::ThisMachine(Arc::default())),
                (Some(runner), Some(host)) => {
                    let (addr, cfg) = (runner.addr(), runner.config());
                    host.cas_of(&self.machine, addr, cfg, ctoken).await
                }
                (Some(_), None) => Ok(no_runner_host()),
            }
        };
        let found = tokio::select! {
            biased;
            () = ctoken.cancelled() => return Err(CancelledError.into()),
            found = find_bundle(&self.machine, answer) => found?,
        };
        if let Some(bundle) = found.bundle() {
            self.vars.point_at(&bundle, env, declared);
        }
        Ok(())
    }
}

impl Engine {
    /// The started runner at `addr`: its config, and its CAs.
    pub(crate) async fn runner_answer(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &TargetAddr,
    ) -> anyhow::Result<(RunnerConfig, RunnerAnswer)> {
        let host = self.runner_host.get();
        let host = host.context("no host for exec runners is installed")?;
        let cfg = resolve_config(self, Arc::clone(rs), addr, &self.exec_runners, None).await?;
        let cas = host.cas_of(&self.machine, &addr.r#ref, &cfg, rs.ctoken());
        let cas = cas.await?;
        Ok((cfg, cas))
    }

    /// The CAs added to this machine, and what a run gets of them. The search is the
    /// one that runs themselves go through.
    ///
    /// With `target`, the run is that target's, or one in that target if it is a
    /// runner. Which variables its commands get is up to its driver, so the report
    /// does not say it. This builds at most the runner, and only on a machine that
    /// has something to add. An error is one that would fail the target too.
    pub async fn network_report(
        self: &Arc<Self>,
        target: Option<(&Arc<RequestState>, &Addr)>,
    ) -> anyhow::Result<NetworkReport> {
        let (runner, driver) = match target {
            Some((rs, addr)) => {
                let def = Arc::clone(self).get_def(Arc::clone(rs), addr).await?;
                // The runs in a runner are those of other targets, and each has the
                // driver of its own target.
                let driver = if is_runner(&def.target_def) {
                    None
                } else {
                    let driver = self.drivers_by_name.get(&def.driver);
                    Some(driver.with_context(|| format!("find the driver of {addr}"))?)
                };
                let runner = runner_of(&def.target_def);
                (runner.map(|runner| (Arc::clone(rs), runner)), driver)
            }
            None => (None, None),
        };
        let runner_addr = runner.as_ref().map(|(_, r)| r.r#ref.clone());
        let checked = self.machine.check().await;
        let answer = match (&checked, &runner) {
            (Ok(()), Some((rs, addr))) => self.runner_answer(rs, addr).await?.1,
            _ => RunnerAnswer::ThisMachine(Arc::default()),
        };
        let of_runner = match &answer {
            RunnerAnswer::ThisMachine(cas) => Arc::clone(cas),
            RunnerAnswer::OtherMachine | RunnerAnswer::Unknown(_) => Arc::default(),
        };
        let outcome = match checked {
            Ok(()) => bundle_with(&self.machine, answer).await,
            Err(why) => NetworkOutcome::Nothing(why),
        };
        let outcome = match driver {
            Some(driver) => outcome.for_driver(&*driver.driver),
            None => outcome,
        };
        Ok(NetworkReport {
            found: self.machine.found(&of_runner).await.ok(),
            runner: runner_addr,
            outcome,
        })
    }

    /// Where this engine looks for the CAs added to this machine.
    pub fn machine(&self) -> &Machine {
        &self.machine
    }
}

/// Whether `target` runs through an exec runner.
pub(crate) fn names_a_runner(target: &TargetDef) -> bool {
    let mut inputs = target.inputs.iter();
    inputs.any(|i| i.origin == InputOrigin::Runner)
}

/// Refuse the runner at `addr` when its dependents are keyed on its `hashin`,
/// or when it is a group with such a target among its members. The runner's
/// output, and so its `fingerprint`, would then reach no key ([`HashinRunner`]).
/// The refusal does not depend on how the driver labelled the input that names
/// the runner.
///
/// Call it only after the runner's result is resolved. That result memoized on
/// `rs` the defs that this reads, so this evaluates nothing, and it cannot meet
/// a cycle outside the graph that reports cycles.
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
/// unless the consumer's key was made from it. The check of staged inputs
/// against the key does not cover a runner, because no run stages it.
///
/// The key and `res` normally come from one result. They differ when the
/// runner's cache entry was removed between the key and the run, and the runner
/// then built something else.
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
        // A runner that is a group is expanded into its members, and `via`
        // names the group that each member came from.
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

/// The run for which [`resolve_config`] resolves a runner input.
struct DeclaredBy<'a> {
    consumer: &'a Addr,
    /// See [`EngineRunnerHost::parsed`].
    parsed: &'a Mutex<HashMap<String, RunnerConfig>>,
}

/// Resolve the runner target at `addr` on `rs` and return its parsed,
/// validated config.
///
/// The resolution is `result_for` on `rs`, so it is an edge from `rs`'s
/// parent in that request's graph. For a run (`run`), the config must be the one
/// that the run's key was made from, and the parsed config is cached by hashout.
/// The resolution itself is never cached.
async fn resolve_config(
    engine: &Arc<Engine>,
    rs: Arc<RequestState>,
    addr: &TargetAddr,
    registry: &RunnerRegistry,
    run: Option<DeclaredBy<'_>>,
) -> anyhow::Result<RunnerConfig> {
    let formatted = addr.r#ref.format();

    // Always resolved, never memoized here: see `EngineRunnerHost::parsed`.
    // `addr` selects no group, because `prepare` refuses one and a prepared
    // runner is built from a bare address. So this reads every group: the
    // config is the whole output.
    let res = Arc::clone(engine)
        .result_for(Arc::clone(&rs), addr, &ResultOptions::default())
        .await
        // This keeps the typed causes: a credential walk tells a cycle from a
        // skip by its `CycleError`.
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
    engine.machine.check_runner_json(&formatted, &cfg)?;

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
    /// long as the returned registration is held.
    ///
    /// The id is unique in the process, as request ids are, because a process
    /// can hold several engines and [`RunnerHost::owns`] picks one by this id.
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
            resolved: Mutex::default(),
            hint: Mutex::default(),
        });
        self.live_runs.lock().insert(id.clone(), run);
        RunRegistration {
            engine: Arc::clone(self),
            id,
        }
    }

    /// The CA bundle for the run `run_id` of `target`
    /// ([`RunRequest::ca_bundle`](crate::engine::driver::RunRequest::ca_bundle)).
    ///
    /// Fails only after a cancel, and where the spawn would fail too: heph cannot
    /// read the target's runner, or the runner does not start. A failure to find the
    /// CAs is a warning and gives no bundle.
    pub(crate) async fn ca_bundle(
        &self,
        run_id: &str,
        target: &TargetDef,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkOutcome> {
        let answer = async {
            let mut inputs = target.inputs.iter();
            let runner = inputs.find(|i| i.origin == InputOrigin::Runner);
            match (runner, self.runner_host.get()) {
                (None, _) => Ok(RunnerAnswer::ThisMachine(Arc::default())),
                (Some(runner), Some(host)) => {
                    let (machine, addr) = (&self.machine, &runner.r#ref);
                    host.runner_cas(machine, run_id, addr, ctoken).await
                }
                // The spawn fails for this reason too.
                (Some(_), None) => Ok(no_runner_host()),
            }
        };
        tokio::select! {
            biased;
            () = ctoken.cancelled() => anyhow::bail!("cancelled"),
            found = find_bundle(&self.machine, answer) => found,
        }
    }

    /// Resolve the runner target at `addr` on `rs` and hold its parsed config,
    /// to spawn under with [`hexecrunner::RunnerRef::prepared`].
    ///
    /// It is for a caller whose resolution must be an edge from `rs`'s parent,
    /// and whose spawns must not look the request up again. A credential's walk
    /// is one: it resolves its runners on the credential's state, so a runner
    /// that depends on the credential's consumer is a `CycleError`.
    ///
    /// The runner's result is dropped before this returns (see
    /// `EngineRunnerHost::resolve`). The caller holds only the config and this
    /// engine's registry, which keep no lock.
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
    /// the presented credential files it started with
    /// ([`ExecRunner::pins_presented_files`]), so a rewrite never reaches it.
    ///
    /// A target with no runner input runs on this host and sees every rename.
    /// This also answers `true` for a runner whose `runner.json` cannot be read
    /// or names no registered runner, so that an event never claims a refresh
    /// that the target may not see. The spawn fails on the same resolution
    /// anyway.
    ///
    /// The exec driver makes the same resolution at spawn
    /// ([`EngineRunnerHost::resolve`]), from the same run and under the same
    /// pools. The runner is a hashed input, built before `hashin`, so this only
    /// reads a result, and waits on nothing that the spawn would not wait on.
    /// Each result, and the read lock it holds, is dropped before the next
    /// question.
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

    /// Refuse `target`, when its dependents are keyed on its `hashin`, under a
    /// runner that reads host variables at each spawn: the target's run sees
    /// them, and no hash holds them.
    ///
    /// `hashin_mode::check` makes the other refusals from the def. This one
    /// needs the runner's output, so it waits until the target is about to run,
    /// or to be realized for a dependent. A cache hit needs the check too: it
    /// may have been built before the target said `"inputs"`, which is not in
    /// its key. The runner is a hashed input, so it is already built. The check
    /// runs once per request, and costs nothing for a target with no runner or
    /// with another mode.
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
        // the config is the whole output.
        let runner = TargetAddr::from(addr.clone());
        let res = Arc::clone(self)
            .result_for(Arc::clone(rs), &runner, &ResultOptions::default())
            .await
            // This keeps the typed causes: a stop, or a runner that failed on
            // its own, is not the failure of the target that names it.
            .with_context(|| format!("runner {formatted}: resolve"))?;
        refuse_hashin_runner(self, rs, addr).await?;
        let bytes = EngineRunnerHost::read_config(&res, &formatted)?;
        drop(res);
        let cfg = RunnerConfig::parse(&bytes, &formatted)?;
        self.machine.check_runner_json(&formatted, &cfg)?;
        Ok(cfg)
    }

    /// How a process inside a target run through the runner target at
    /// `addr` reaches `endpoint` on this host
    /// ([`HostRoute::route_to_client`]).
    ///
    /// Nothing here is cached and nothing reaches a hash. The runner target is
    /// one of the consumer's hashed inputs, built before the consumer ran. So
    /// this only reads a resolved result through the consumer's own request, as
    /// the run's runner host does. The result's read guard is dropped before
    /// the runner is asked (see [`EngineRunnerHost::resolve`]).
    ///
    /// When the runner target cannot be read, the answer is that the endpoint
    /// is unreachable. The spawn would fail on the same resolution.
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
        let (cfg, run) = self.resolve(run_id, addr).await?;
        let request_id = Some(run.rs.request_id().as_str());
        let prepared = self
            .registry
            .prepare(request_id, &addr.r#ref.format(), &cfg, rewrite, tty, ctoken)
            .await?;
        *run.hint.lock().unwrap_or_else(PoisonError::into_inner) = cfg.failure_hint;
        Ok(prepared)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hexecrunner::machine::settings::{MachineConfig, Mode};
    use hexecrunner::machine::store::{OsCas, OsStore};
    use hmodel::htpkg::PkgBuf;
    use std::path::PathBuf;

    /// What [`Says`] does when heph asks on which machine its commands run.
    enum Reply {
        Answers(Network),
        /// Answers the first question only after the limit.
        IsLateOnce(Network),
        Hangs,
    }

    /// A runner that gives one answer, and counts how often it is asked.
    struct Says(Reply, Arc<std::sync::atomic::AtomicUsize>);

    #[async_trait::async_trait]
    impl hexecrunner::registry::ExecRunner for Says {
        fn name(&self) -> &str {
            "says"
        }

        async fn prepare(
            &self,
            _: &hexecrunner::registry::RunnerCtx<'_>,
            command: SpecRewrite,
        ) -> anyhow::Result<SpecRewrite> {
            Ok(command)
        }

        async fn network(
            &self,
            _: &hexecrunner::registry::RunnerCtx<'_>,
        ) -> anyhow::Result<Network> {
            let before = self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            match &self.0 {
                Reply::Answers(network) => Ok(network.clone()),
                Reply::IsLateOnce(network) => {
                    if before == 0 {
                        tokio::time::sleep(NETWORK_LIMIT + Duration::from_secs(1)).await;
                    }
                    Ok(network.clone())
                }
                Reply::Hangs => std::future::pending().await,
            }
        }
    }

    /// Asks a runner that replies with `reply` three times. Returns why its targets
    /// get no CAs, for each time, and how often the runner was asked.
    async fn asked_three_times(reply: Reply) -> anyhow::Result<(Vec<Option<String>>, usize)> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(Engine::new(crate::engine::Config::for_tests(root.path()))?);
        let asked = Arc::default();
        let mut registry = RunnerRegistry::with_builtins();
        registry.register(Arc::new(Says(reply, Arc::clone(&asked))))?;
        let host = EngineRunnerHost::new(Arc::downgrade(&engine), Arc::new(registry));
        let cfg: RunnerConfig = serde_json::from_value(
            serde_json::json!({"version": 1, "fingerprint": "f", "runner": "says"}),
        )?;
        let addr = hmodel::htaddr::parse_addr("//t:r")?;
        // A cancelled run does not use up an attempt.
        let stopped = StdCancellationToken::new();
        stopped.cancel();
        let e = host.cas_of(&engine.machine, &addr, &cfg, &stopped).await;
        let e = e.map(drop).expect_err("cancelled");
        assert!(hplugin::error::is_cancelled(&e));

        let (ctoken, mut why) = (StdCancellationToken::new(), Vec::new());
        for _ in 0..3 {
            let answer = host.cas_of(&engine.machine, &addr, &cfg, &ctoken);
            why.push(match answer.await? {
                RunnerAnswer::ThisMachine(_) => None,
                RunnerAnswer::OtherMachine => Some("another machine".to_string()),
                RunnerAnswer::Unknown(why) => Some(why.to_string()),
            });
        }
        Ok((why, asked.load(std::sync::atomic::Ordering::SeqCst)))
    }

    /// A container engine can be slow only while it starts. The targets after that
    /// get the CAs.
    #[tokio::test(start_paused = true)]
    async fn a_late_answer_about_the_machine_does_not_count() -> anyhow::Result<()> {
        let network = Network::this_machine(Vec::new());
        let (why, asked) = asked_three_times(Reply::IsLateOnce(network)).await?;
        assert_eq!(asked, 2);
        let [Some(first), None, None] = &why[..] else {
            panic!("{why:?}");
        };
        let says = "`says` did not say within 5 seconds";
        assert!(first.contains(says), "{first}");
        Ok(())
    }

    /// Without this, a plugin that is too old to answer causes one warning for each
    /// of its runner targets.
    #[tokio::test]
    async fn runners_with_the_same_reason_get_one_warning() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = Arc::new(Engine::new(crate::engine::Config::for_tests(root.path()))?);
        let mut registry = RunnerRegistry::with_builtins();
        let old = Network::unknown("the plugin is old");
        let asked = Arc::default();
        registry.register(Arc::new(Says(Reply::Answers(old), Arc::clone(&asked))))?;
        let host = EngineRunnerHost::new(Arc::downgrade(&engine), Arc::new(registry));
        let cfg: RunnerConfig = serde_json::from_value(
            serde_json::json!({"version": 1, "fingerprint": "f", "runner": "says"}),
        )?;
        let token = StdCancellationToken::new();
        let all = async {
            for addr in ["//t:a", "//t:b", "//t:c"] {
                let addr = hmodel::htaddr::parse_addr(addr)?;
                let got = host.cas_of(&engine.machine, &addr, &cfg, &token).await?;
                assert!(
                    matches!(&got, RunnerAnswer::Unknown(why) if &**why == "the plugin is old")
                );
            }
            host.warn_unknown("//t:d", &Arc::from("the daemon does not answer"));
            anyhow::Ok(())
        };
        let warn = tracing_subscriber::filter::LevelFilter::WARN;
        let (ran, log) = crate::engine::result::tests::capture_logs(warn, all).await;
        ran?;
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 3);
        assert_eq!(log.matches("the plugin is old").count(), 1, "{log}");
        assert!(log.contains("the daemon does not answer"), "{log}");
        assert_eq!(log.matches("WARN").count(), 2, "{log}");
        Ok(())
    }

    /// The base64 of a certificate that says it is a CA.
    const CA: &str = "MBQwEgIBAQYDVR0TAQH/BAUwAwEB/w==";

    /// The same for the public CA of [`OnlyPublic`].
    const PUBLIC_CA: &str = "MBQwEgIBAgYDVR0TAQH/BAUwAwEB/w==";

    fn pem(base64: &str) -> Vec<u8> {
        format!("-----BEGIN CERTIFICATE-----\n{base64}\n-----END CERTIFICATE-----\n").into_bytes()
    }

    /// A machine without added CAs.
    #[derive(Debug)]
    struct OnlyPublic;

    impl OsStore for OnlyPublic {
        fn read(&self) -> anyhow::Result<OsCas> {
            let public = hexecrunner::machine::certs::parse(&pem(PUBLIC_CA))?;
            Ok(OsCas {
                public: public.into_iter().collect(),
                ..OsCas::default()
            })
        }
    }

    /// What a run gets in a runner that answers `network`: the text of its bundle, or
    /// why it has none. Also heph's warnings.
    async fn bundle_in_runner(
        network: Network,
    ) -> anyhow::Result<(Result<String, NetworkOutcome>, String)> {
        use hbuiltins::pluginstatictarget::{Provider, Target};
        use hcore::htvalue::Value;

        let json = r#"{"version": 1, "fingerprint": "fp", "runner": "says", "config": {}}"#;
        let runner = Target {
            addr: "//t:r".to_string(),
            driver: "bash".to_string(),
            run: Some(format!("echo '{json}' > $OUT")),
            out: HashMap::from([(String::new(), vec![RUNNER_JSON.to_string()])]),
            ..Default::default()
        };
        let declares = ("runner".to_string(), Value::String("//t:r".to_string()));
        let consumer = Target {
            addr: "//t:c".to_string(),
            driver: "bash".to_string(),
            run: Some("true".to_string()),
            raw_config: HashMap::from([declares]),
            ..Default::default()
        };
        let provider = Provider::new(vec![runner, consumer])?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(crate::engine::Config {
            // With `On`, a run gets a bundle on a machine without added CAs too.
            machine: MachineConfig {
                mode: Mode::On,
                store: Arc::new(OnlyPublic),
                ..Default::default()
            },
            ..crate::engine::Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        engine.register_exec_runner(Arc::new(Says(Reply::Answers(network), Arc::default())))?;
        let engine = Arc::new(engine);
        let registry = Arc::clone(&engine.exec_runners);
        let host = EngineRunnerHost::new(Arc::downgrade(&engine), registry);
        assert!(engine.runner_host.set(Arc::new(host)).is_ok());

        let consumer = hmodel::htaddr::parse_addr("//t:c")?;
        let rs = engine.new_state().with_parent(consumer.clone());
        let def = Arc::clone(&engine)
            .get_def_no_track(Arc::clone(&rs), &consumer)
            .await?;
        let driver = Arc::clone(&engine.drivers_by_name["bash"]);
        let run = engine.begin_run(&rs, &def.target_def, &driver);
        let token = StdCancellationToken::new();
        let asked = engine.ca_bundle(run.id(), &def.target_def, &token);
        let warn = tracing_subscriber::filter::LevelFilter::WARN;
        let (got, log) = crate::engine::result::tests::capture_logs(warn, asked).await;
        Ok(match got? {
            NetworkOutcome::Bundle(path) => (Ok(std::fs::read_to_string(path)?), log),
            other => (Err(other), log),
        })
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_gets_the_cas_that_its_runner_has() -> anyhow::Result<()> {
        for (cas, has) in [(pem(CA), true), (Vec::new(), false)] {
            let (bundle, log) = bundle_in_runner(Network::this_machine(cas)).await?;
            let bundle = bundle.expect("a bundle");
            assert_eq!(bundle.contains(CA), has, "{bundle}");
            assert!(bundle.contains(PUBLIC_CA), "{bundle}");
            assert_eq!(log, "");
        }
        Ok(())
    }

    /// The file of the bundle does not exist on another machine. A variable that
    /// names it would break every download there.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_on_another_machine_gets_no_bundle() -> anyhow::Result<()> {
        let (bundle, log) = bundle_in_runner(Network::OtherMachine).await?;
        assert!(
            matches!(bundle, Err(NetworkOutcome::OtherMachine)),
            "{bundle:?}"
        );
        assert_eq!(log, "");
        Ok(())
    }

    /// The run still starts, and heph says why it gets nothing.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_on_an_unknown_machine_gets_no_bundle_and_a_warning() -> anyhow::Result<()> {
        for (network, says) in [
            (Network::unknown("no idea"), "no idea"),
            (
                Network::this_machine(b"not PEM".to_vec()),
                "there is no certificate in it",
            ),
        ] {
            let (bundle, log) = bundle_in_runner(network).await?;
            let Err(NetworkOutcome::RunnerUnanswered(why)) = bundle else {
                panic!("{bundle:?}");
            };
            assert!(why.contains(says), "{why}");
            assert_eq!(log.matches("WARN").count(), 1, "{log}");
            for part in [says, "//t:r", "without"] {
                assert!(log.contains(part), "no {part:?}: {log}");
            }
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_about_the_machine_is_kept() -> anyhow::Result<()> {
        for (network, reason) in [
            (Network::this_machine(Vec::new()), None),
            (Network::OtherMachine, Some("another machine")),
            (Network::unknown("no idea"), Some("no idea")),
        ] {
            let (why, asked) = asked_three_times(Reply::Answers(network)).await?;
            assert_eq!(why, vec![reason.map(str::to_owned); 3]);
            assert_eq!(asked, 1);
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_runner_that_does_not_say_its_machine_in_time_is_asked_twice() -> anyhow::Result<()> {
        let (why, asked) = asked_three_times(Reply::Hangs).await?;
        assert_eq!(asked, 2);
        for why in why {
            let why = why.expect("no CAs");
            assert!(why.contains("`says` did not say within 5 seconds"), "{why}");
        }
        Ok(())
    }

    /// Without the check, a runner's answer could put any text into the file that
    /// tools take their CAs from.
    #[tokio::test]
    async fn an_answer_without_certificates_gives_no_cas() -> anyhow::Result<()> {
        let network = Network::this_machine(b"not PEM".to_vec());
        let (why, asked) = asked_three_times(Reply::Answers(network)).await?;
        assert_eq!(asked, 2);
        for why in why {
            let why = why.expect("no CAs");
            assert!(why.contains("there is no certificate in it"), "{why}");
        }
        Ok(())
    }

    /// The host refuses a runner ref that selects a group, however the driver
    /// labelled the input. It refuses before it resolves anything, so this test
    /// needs no engine.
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

    /// The cause that stopped the read of a runner's config stays typed. A
    /// runner that failed is to blame, not the target that names it, and a stop
    /// is not a failure.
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

    /// A run accepts only the `runner.json` that its key was made from. A runner
    /// rebuilt between the key and the run can have another output, which is
    /// refused, for a runner named directly and for one named through a group.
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

    /// The spawn of a target reads its runner's config twice. Only the first read
    /// may walk the runner's result again, and a memo must not let in a runner
    /// that the target does not declare.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_run_resolves_its_runner_once() -> anyhow::Result<()> {
        use hbuiltins::pluginstatictarget::{Provider, Target};
        use hcore::htvalue::Value;

        let json = r#"{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}}"#;
        let runner = |name: &str| Target {
            addr: format!("//t:{name}"),
            driver: "bash".to_string(),
            run: Some(format!("echo '{json}' > $OUT")),
            out: HashMap::from([(String::new(), vec![RUNNER_JSON.to_string()])]),
            ..Default::default()
        };
        let consumer = Target {
            addr: "//t:c".to_string(),
            driver: "bash".to_string(),
            run: Some("true".to_string()),
            raw_config: HashMap::from([("runner".to_string(), Value::String("//t:r".to_string()))]),
            ..Default::default()
        };
        let provider = Provider::new(vec![runner("r"), runner("other"), consumer])?;
        let root = hcore::fsutil::tempdir()?;
        let mut engine = Engine::new(crate::engine::Config::for_tests(root.path()))?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_bash().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);
        let at = |addr: &str| anyhow::Ok(TargetAddr::from(hmodel::htaddr::parse_addr(addr)?));
        let host = EngineRunnerHost::new(
            Arc::downgrade(&engine),
            Arc::new(RunnerRegistry::with_builtins()),
        );

        let consumer = at("//t:c")?.r#ref;
        let rs = engine.new_state().with_parent(consumer.clone());
        let def = Arc::clone(&engine)
            .get_def_no_track(Arc::clone(&rs), &consumer)
            .await?;
        let driver = Arc::clone(&engine.drivers_by_name["bash"]);
        let registered = engine.begin_run(&rs, &def.target_def, &driver);

        let declared = at("//t:r")?;
        let (mut cfg, run) = host.resolve(registered.id(), &declared).await?;
        assert_eq!(cfg.fingerprint, "fp");
        // The second read gives this config back only if it resolves nothing.
        cfg.fingerprint = "kept".to_string();
        let kept = HashMap::from([(declared.clone(), cfg)]);
        *run.resolved.lock().expect("lock") = kept;
        let (again, _) = host.resolve(registered.id(), &declared).await?;
        assert_eq!(again.fingerprint, "kept");

        let other = host.resolve(registered.id(), &at("//t:other")?).await;
        let refused = format!("{:#}", other.err().context("an undeclared runner")?);
        assert!(refused.contains("does not cover"), "{refused}");
        Ok(())
    }

    /// Both of the host's reads refuse a runner that is keyed on its inputs,
    /// named directly or a member of a group, however the driver labelled the
    /// input. A runner that is only built with such a target is accepted.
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
