//! Connects to a server from where a target connects
//! ([`Engine::check_network`]).

use crate::engine::Engine;
use crate::engine::driver::targetdef::path::Content;
use crate::engine::driver::targetdef::{InputOrigin, TargetDef};
use crate::engine::driver::{NetworkCheck, NetworkCheckRequest, TargetAddr, Timeout};
use crate::engine::error::CancelledError;
use crate::engine::execrunner_host::RunnerAnswer;
use crate::engine::invoke_sandbox::{InvokeSandbox, invoke_parent};
use crate::engine::request_state::RequestState;
use crate::engine::run_timeout::{GRACE, enforce, is_timed_out};
use anyhow::Context as _;
use hcore::hasync::{Cancellable, StdCancellationToken};
use hdriver_support::network_check::HelperOutput;
use hdriver_support::run_log::{RunLog, Streams};
use hexecrunner::config::{RUNNER_JSON, RunnerConfig};
use hexecrunner::machine::settings::RunnerCas;
use hexecrunner::{PreparedRunner, RunnerRef};
use hmodel::htaddr::Addr;
use hproc::proc_exec::{self, StdioSpec};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

/// What [`Engine::check_network`] connects to, and how.
#[derive(Debug, Clone, Copy)]
pub struct NetworkAsk<'a> {
    /// The server, as the user wrote it.
    pub host: &'a str,
    /// The program and the arguments of heph's helper.
    pub helper: &'a [String],
    /// The folder of the caller. Some entrypoints run in it.
    pub cwd: &'a Path,
    /// How long the check may take. The build and the start of the runner do not
    /// count.
    pub limit: Timeout,
}

/// Where a target connects from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectedFrom {
    /// From a command on this machine.
    ThisMachine,
    /// From a command in this runner.
    Runner(Addr),
    /// From heph's own process.
    Heph,
}

/// What came of [`Engine::check_network`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetworkChecked {
    pub from: ConnectedFrom,
    pub came: NetworkCheck,
}

/// The runner whose network a check is about.
struct CheckedRunner {
    addr: Addr,
    cfg: RunnerConfig,
    cas: Arc<RunnerCas>,
}

impl Engine {
    /// Connect to a server from where the target `addr` connects, with the same
    /// environment. This builds at most the target's runner, and does not run the
    /// target's command. For a runner target, this connects from that runner.
    ///
    /// An error is one that would fail the target too, or a cancellation.
    pub async fn check_network(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        ask: NetworkAsk<'_>,
    ) -> anyhow::Result<NetworkChecked> {
        let def = Arc::clone(self).get_def(Arc::clone(rs), addr).await?;
        let target = &def.target_def;
        let driver = self
            .drivers_by_name
            .get(&def.driver)
            .with_context(|| format!("find the driver of {addr}"))?;
        let itself = is_runner(target);
        let runner_addr = runner_of(target);
        let from = match &runner_addr {
            Some(runner) => ConnectedFrom::Runner(runner.r#ref.clone()),
            None => ConnectedFrom::ThisMachine,
        };
        // Outside the limit, because it can build the runner and start it.
        let runner = match &runner_addr {
            Some(runner) => match self.checked_runner(rs, runner).await? {
                Ok(runner) => Some(runner),
                Err(why) => {
                    let came = NetworkCheck::refused(why);
                    return Ok(NetworkChecked { from, came });
                }
            },
            None => None,
        };
        // The credentials of a runner target are for its build, and no target that
        // uses the runner gets them.
        let presented = if itself {
            BTreeSet::new()
        } else {
            self.credential_env_names(rs, addr, &target.inputs)
                .await
                .with_context(|| format!("read the credentials of {addr}"))?
        };

        let registered = (!itself).then(|| self.begin_run(rs, target, driver));
        let ca_bundle = match &registered {
            Some(run) => {
                let found = self.ca_bundle(run.id(), target, rs.ctoken()).await?;
                found.bundle()
            }
            None => None,
        };

        // Under heph's home, which every runner sees (`RunnerCtx::visible_dirs`). A
        // runner does not always see the system's folder for temporary files.
        let sandbox = hcore::blocking::run({
            let parent = invoke_parent(&self.home, addr);
            let pending = rs.bg_pending();
            move || InvokeSandbox::create(&parent, Some(pending))
        })
        .await
        .context("create a folder for the check")?;
        let sandbox_dir = sandbox.dir().to_path_buf();
        // The prefix of a runner can wait forever, and then the helper never starts.
        let own = StdCancellationToken::new();
        let pending: Pin<Box<dyn Future<Output = anyhow::Result<NetworkCheck>> + Send + '_>> =
            match (&registered, runner) {
                (None, Some(runner)) => {
                    Box::pin(self.check_in_runner(runner, ask.helper, sandbox_dir, &own))
                }
                (registered, _) => {
                    let mut req = NetworkCheckRequest {
                        request_id: rs.request_id(),
                        run_id: registered.as_ref().map_or("", |r| r.id()),
                        target,
                        sandbox_dir,
                        ca_bundle,
                        tree_root_path: self.cfg.root.clone(),
                        cwd: None,
                        base_env: None,
                        host: ask.host,
                        helper: ask.helper,
                        limit: ask.limit.duration(),
                    };
                    if let Some(entrypoint) = &target.entrypoint {
                        let env = self.machine.own_env().iter();
                        let env = env.map(|(k, v)| (k.clone(), v.clone())).collect();
                        let options = self.entrypoint_options(addr, entrypoint, ask.cwd, env);
                        req.cwd = options.cwd;
                        req.base_env = options.base_env;
                    }
                    driver.driver.check_network(req, &own)
                }
            };
        // Kept here, because `enforce` drops what a run returned after its limit.
        let mut last_said = String::new();
        let run = async {
            let came = pending.await;
            if let Ok(NetworkCheck::Refused { said, .. }) = &came {
                last_said.clone_from(said);
            }
            came
        };
        let limit = ask.limit;
        let came = enforce(run, &own, rs.ctoken(), addr, limit, GRACE, None).await;
        drop(registered);
        if let Err(e) = hcore::blocking::run(move || sandbox.teardown()).await {
            tracing::warn!(%addr, error = %e, "could not remove the folder of the check");
        }
        if rs.ctoken().is_cancelled() {
            return Err(anyhow::Error::new(CancelledError));
        }
        let came = match came {
            Ok(NetworkCheck::Ran { stdout, unset_env }) => {
                let mut unset = presented;
                unset.extend(unset_env);
                NetworkCheck::Ran {
                    stdout,
                    unset_env: unset.into_iter().collect(),
                }
            }
            Ok(came) => came,
            Err(e) if is_timed_out(&e) => NetworkCheck::Refused {
                reason: format!("the check did not end within {limit} where the target runs"),
                said: last_said,
            },
            Err(e) => NetworkCheck::refused(format!(
                "the check did not run where the target runs: {e:#}"
            )),
        };
        let from = match came {
            NetworkCheck::FromHeph => ConnectedFrom::Heph,
            NetworkCheck::Ran { .. } | NetworkCheck::Refused { .. } => from,
        };
        Ok(NetworkChecked { from, came })
    }

    /// The runner at `addr`, started. The inner error is why a check in it cannot be
    /// trusted.
    async fn checked_runner(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &TargetAddr,
    ) -> anyhow::Result<Result<CheckedRunner, String>> {
        // Asked also on a machine with nothing to add. A runner that does not answer
        // can be another machine, where the helper does not exist.
        let (cfg, answer) = self.runner_answer(rs, addr).await?;
        Ok(match answer {
            RunnerAnswer::ThisMachine(cas) => Ok(CheckedRunner {
                addr: addr.r#ref.clone(),
                cfg,
                cas,
            }),
            RunnerAnswer::OtherMachine => {
                Err("the commands in the runner run on another machine".to_string())
            }
            RunnerAnswer::Unknown(why) => Err(why.to_string()),
        })
    }

    /// Run the helper as a target with no variables of its own would run in
    /// `runner`.
    async fn check_in_runner(
        &self,
        runner: CheckedRunner,
        helper: &[String],
        cwd: PathBuf,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<NetworkCheck> {
        let CheckedRunner { addr, cfg, cas } = runner;
        let (program, args) = helper.split_first().context("the helper has no program")?;
        // No driver starts this command, so heph sets the variables itself. A target
        // runs without the added CAs too if heph has none for it.
        let env = match self.machine.bundle(&cas.cas).await {
            Ok(bundle) => {
                let names = self.ca_vars().iter();
                names.map(|k| (k.into(), bundle.clone().into())).collect()
            }
            Err(why) => {
                tracing::debug!(runner = %addr, ?why, "the check gets no added CAs");
                Vec::new()
            }
        };
        let spec = proc_exec::Spec {
            program: PathBuf::from(program),
            args: args.iter().map(Into::into).collect(),
            env,
            cwd,
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Piped,
            setsid: true,
            ctty: false,
        };
        let prepared = PreparedRunner::new(addr, cfg, Arc::clone(&self.exec_runners));
        let mut output = HelperOutput::default();
        let ran = drive(&prepared, spec, &mut output, ctoken).await;
        Ok(output.answer(ran, BTreeSet::new()))
    }
}

async fn drive(
    runner: &PreparedRunner,
    spec: proc_exec::Spec,
    output: &mut HelperOutput,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let (handle, spawned_as) =
        hexecrunner::spawn_io(RunnerRef::prepared(runner), spec, ctoken).await?;
    let handle = handle.with_context(|| format!("start {}", spawned_as.program.display()))?;
    let mut log = RunLog::captured(Some(&mut output.stdout), Some(&mut output.stderr));
    let status = log
        .drive(handle, Streams::BOTH, ctoken, |_, _| {})
        .await?
        .context("wait for the helper")?;
    anyhow::ensure!(status.success(), "the helper failed: {status}");
    Ok(())
}

/// The runner that a report on `target` is about: the target itself if it is one.
pub(crate) fn runner_of(target: &TargetDef) -> Option<TargetAddr> {
    if is_runner(target) {
        return Some(TargetAddr::from(target.addr.clone()));
    }
    let mut inputs = target.inputs.iter();
    let runner = inputs.find(|i| i.origin == InputOrigin::Runner)?;
    Some(runner.r#ref.clone())
}

/// Whether `target` is a runner: its whole output is one [`RUNNER_JSON`].
pub(crate) fn is_runner(target: &TargetDef) -> bool {
    let mut paths = target.outputs.iter().flat_map(|o| o.paths.iter());
    match (paths.next(), paths.next()) {
        (Some(path), None) => match &path.content {
            // The same test as of the file itself (`EngineRunnerHost::read_config`).
            Content::FilePath(file) => file.ends_with(RUNNER_JSON),
            Content::DirPath(_) | Content::Glob(_) => false,
        },
        _ => false,
    }
}
