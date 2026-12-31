//! Every subprocess heph spawns goes through this crate.
//!
//! [`spawn`] and [`output`] take the runner's *address* first and a
//! [`proc_exec::Spec`] second. A runner rewrites the argv, env and cwd of the spec
//! and hands it back. The host then spawns the result with [`hproc::proc_exec`].
//!
//! **A runner is a spec rewrite, not a process abstraction.** [`spawn`] returns a
//! real [`proc_exec::Handle`]. So the bounded drain, the PTY line discipline, the
//! `DRAIN_DEADLINE` handling, the `setsid`/`killpg` contract and the supervisor
//! registration are the same with and without a runner.
//!
//! The price is that every runner must be expressible as "spawn a different local
//! process". A true remote-execution runner does not fit. It would have to do what
//! an agent runner does: spawn a small local client process that stands for the
//! remote one.
//!
//! # Who resolves the runner
//!
//! Resolving a runner address means reading the target's output, with
//! `Engine::result_addr`. This crate cannot name the engine, because the engine
//! already depends on it through the drivers. So the resolver is a trait object
//! ([`RunnerHost`]), installed when the engine is constructed, as `hproc`'s
//! supervisor sink is.
//!
//! A cdylib statically links its **own** copy of this crate, so its host
//! registry is a different global from the host binary's and starts empty. The
//! plugin SDK installs a host there when the plugin starts, and that host asks
//! heph through the run itself. A non-local runner with no host installed is an
//! error, never a silent local spawn: see [`prepare`].
//!
//! The registry is a *list* of hosts only for test binaries, which build many
//! engines in one process. A shipped `heph` installs exactly one. See
//! [`RunnerHost::owns`].

pub mod agent;
pub mod client;
pub mod config;
pub mod foreground;
pub mod machine;
pub mod registry;
pub mod session;

use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use hplugin::driver::TargetAddr;
use hproc::proc_exec;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// Which runner an exec goes through, and the run that asks for it.
///
/// It carries an *address* and no config, except for a [`PreparedRunner`]. The
/// config is in the runner target's output, and the host reads it (see
/// [`RunnerHost`]). `run_id` is the run's own
/// (`hplugin::driver::RunRequest::run_id`): the host resolves the runner for that
/// run, and only when the run's target declares it.
#[derive(Debug, Clone, Copy)]
pub struct RunnerRef<'a> {
    pub run_id: &'a str,
    /// `None` is the builtin `local` runner: spawn directly on this host.
    ///
    /// The ref as the target declared it, `|group` included. A runner is read
    /// whole, and the key of a group selection does not cover the whole target.
    /// So the host refuses a ref that selects a group.
    pub addr: Option<&'a TargetAddr>,
    /// A runner its caller already resolved. It is dispatched through the
    /// registry it carries, with no host lookup and no request.
    prepared: Option<&'a PreparedRunner>,
}

impl RunnerRef<'static> {
    /// The builtin `local` runner, which changes nothing in the spec.
    ///
    /// It takes no run id. The host needs one only to reach the right engine
    /// state when it reads a runner target, and a local runner has no target.
    pub fn local() -> Self {
        Self {
            run_id: "",
            addr: None,
            prepared: None,
        }
    }
}

impl<'a> RunnerRef<'a> {
    /// A runner named by target address.
    pub fn target(run_id: &'a str, addr: &'a TargetAddr) -> Self {
        Self {
            run_id,
            addr: Some(addr),
            prepared: None,
        }
    }

    /// A runner its caller has already resolved (see [`PreparedRunner`]).
    pub fn prepared(runner: &'a PreparedRunner) -> Self {
        Self {
            run_id: "",
            addr: Some(&runner.addr),
            prepared: Some(runner),
        }
    }

    /// Whether this is the builtin `local` runner (no resolution, no rewrite).
    pub fn is_local(&self) -> bool {
        self.addr.is_none()
    }
}

/// A runner resolved ahead of its spawns: its address, its parsed config and
/// the registry of the engine that resolved it.
///
/// It is for a caller that must resolve the runner on a request state it chooses,
/// so that the resolution is an edge in that request's graph, and then spawn
/// without a request lookup. A spawn through it dispatches straight to
/// `registry`, never through [`host_for`]. It holds the parsed config and not the
/// runner target's result, so it keeps no result alive.
#[derive(Clone)]
pub struct PreparedRunner {
    /// Built from an [`Addr`], so it never selects a group.
    addr: TargetAddr,
    config: config::RunnerConfig,
    registry: Arc<registry::RunnerRegistry>,
}

impl PreparedRunner {
    pub fn new(
        addr: Addr,
        config: config::RunnerConfig,
        registry: Arc<registry::RunnerRegistry>,
    ) -> Self {
        Self {
            addr: addr.into(),
            config,
            registry,
        }
    }

    /// The runner target's address.
    pub fn addr(&self) -> &Addr {
        &self.addr.r#ref
    }
}

impl std::fmt::Debug for PreparedRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedRunner")
            .field("addr", &self.addr)
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

/// The part of a [`proc_exec::Spec`] a runner may rewrite.
///
/// It is deliberately not the whole `Spec`. Stdio is live
/// [`std::os::fd::OwnedFd`]s, which must never cross a plugin boundary.
/// `setsid`/`ctty` are the caller's process-group contract with the supervisor,
/// and a runner must not change them. So a runner gets plain data only, and the
/// descriptors stay where they were opened.
///
/// `args`/`env`/`cwd` stay OS strings throughout. A non-UTF-8 env value or path is
/// legal on every supported target, and a lossy conversion here would corrupt it
/// without an error.
///
/// `Debug` is hand-written, since a credential is presented in `env`: it shows
/// the variables' names and how many arguments there are, and never a value.
#[derive(Clone, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SpecRewrite {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub env: Vec<(OsString, OsString)>,
    pub cwd: PathBuf,
}

impl std::fmt::Debug for SpecRewrite {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            program,
            args,
            env,
            cwd,
        } = self;
        f.debug_struct("SpecRewrite")
            .field("program", program)
            .field("args_count", &args.len())
            .field("env_names", &env.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("cwd", cwd)
            .finish()
    }
}

/// How `PATH` is composed when the target may not be the one supplying it.
///
/// Both a runner and its target can set `PATH`. It is a *list*, so heph keeps the
/// entries of both, in this order:
///
/// ```text
/// PATH = prefix ++ what the target declared ++ what the runner provides
/// ```
///
/// - **prefix** is the target's own tools. They come first, so a target that
///   declares a tool gets *that* one even when the environment it runs in ships
///   another.
/// - **The target's** own `env`/`pass_env` comes next: it asked for it explicitly.
/// - **The runner's** comes after them: the environment is the base, not an
///   override.
///
/// [`PathPolicy::suffix`] goes behind all of these.
///
/// [`PathPolicy::fallback`] is the driver's sandbox `PATH`. A *local* spawn uses
/// it when none of the three produced anything. It is deliberately not part of the
/// order above. A driver that always added it would put `/usr/bin` ahead of the
/// environment the target asked to run in, and a tool of the host would shadow the
/// runner's.
#[derive(Debug, Clone, Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct PathPolicy {
    /// Entries that come first wherever the target runs: its declared tools.
    pub prefix: Vec<OsString>,
    /// Used only when nothing else provides a `PATH`, and never under a runner
    /// that supplies an environment of its own.
    pub fallback: Option<OsString>,
    /// Entries that come **last**, behind everything the environment provides.
    ///
    /// They are for tools that heph supplies rather than the target. Such a tool
    /// is there when the environment has none, and never shadows a binary that
    /// the environment ships. `prefix` is the opposite: the target declared it,
    /// and it wins over everything.
    ///
    /// The suffix is added to the environment that *this process* spawns. It
    /// deliberately does not reach a runner that carries the environment
    /// elsewhere, because its entries are host paths and a container has another
    /// filesystem. Such a runner gets only the prefix: those are the target's own
    /// tools, on paths that the runner must make visible.
    pub suffix: Vec<OsString>,
}

impl PathPolicy {
    pub fn with_prefix(mut self, prefix: Vec<OsString>) -> Self {
        self.prefix = prefix;
        self
    }

    pub fn with_fallback(mut self, fallback: impl Into<OsString>) -> Self {
        self.fallback = Some(fallback.into());
        self
    }

    pub fn with_suffix(mut self, suffix: Vec<OsString>) -> Self {
        self.suffix = suffix;
        self
    }
}

/// The `PATH` key, as an `OsStr` comparison target.
fn is_path_key(k: &OsString) -> bool {
    k == "PATH"
}

fn get_env(env: &[(OsString, OsString)], key: &str) -> Option<OsString> {
    env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

/// Join `PATH` fragments in order, dropping empties and repeats.
///
/// The fragments often overlap: a runner's `PATH` and a driver's fallback both
/// tend to end in `/usr/bin`. Each repeat would add a lookup to every `execvp`
/// that the target makes.
pub fn join_path(fragments: impl IntoIterator<Item = OsString>) -> Option<OsString> {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<OsString> = Vec::new();
    for fragment in fragments {
        for entry in std::env::split_paths(&fragment) {
            if entry.as_os_str().is_empty() {
                continue;
            }
            if seen.insert(entry.clone()) {
                out.push(entry.into_os_string());
            }
        }
    }
    if out.is_empty() {
        return None;
    }
    std::env::join_paths(out).ok()
}

impl SpecRewrite {
    /// A runner does not call this. It changes the rewrite that it is handed, so
    /// that a field it does not know about is kept.
    pub fn new(
        program: PathBuf,
        args: Vec<OsString>,
        env: Vec<(OsString, OsString)>,
        cwd: PathBuf,
    ) -> Self {
        Self {
            program,
            args,
            env,
            cwd,
        }
    }

    /// Split the rewritable half out of a spec, leaving the descriptors and the
    /// process-group flags behind.
    fn split(spec: &proc_exec::Spec) -> Self {
        Self {
            program: spec.program.clone(),
            args: spec.args.clone(),
            env: spec.env.clone(),
            cwd: spec.cwd.clone(),
        }
    }

    /// Apply a rewritten half back onto the spec it came from.
    fn apply(self, spec: &mut proc_exec::Spec) {
        spec.program = self.program;
        spec.args = self.args;
        spec.env = self.env;
        spec.cwd = self.cwd;
    }
}

/// Resolves a runner address and rewrites the spec it applies to.
///
/// The engine implements it, because it can read a runner target's output, and
/// installs it into this crate's process-global list with [`install_host`]. It is
/// a trait because the engine depends on the drivers that call [`spawn`]: naming
/// the engine here would close a dependency cycle.
#[async_trait::async_trait]
pub trait RunnerHost: Send + Sync {
    /// Whether this host can resolve `run_id`, i.e. whether that run is live in it.
    ///
    /// **Choosing between hosts matters only for tests.** A shipped `heph` runs
    /// one command per process and constructs exactly one engine, so it installs
    /// one host. A plugin cdylib also has one, which the plugin SDK installs. A
    /// test binary installs many into the same process-global list:
    /// `testkit`'s `WorkspaceBuilder::build` installs one per workspace, and
    /// `Workspace::reopen` builds a second engine over the same root.
    ///
    /// That is why the hosts are a list and not a `OnceLock`. With a `OnceLock`,
    /// every later workspace would resolve against the first engine, which does
    /// not know its runs. Run ids are unique in the process, so at most one host
    /// answers.
    fn owns(&self, run_id: &str) -> bool;

    /// Whether the engine behind this host is still alive.
    ///
    /// The next install removes dead hosts. This also matters only for tests: a
    /// test binary that builds dozens of engines would otherwise keep every dead
    /// one on the list.
    fn alive(&self) -> bool;

    /// Rewrite `rewrite` for the runner at `addr`, within the run `run_id`,
    /// whose target must declare that runner. `tty` is
    /// [`registry::RunnerCtx::tty`]: the target runs on a terminal.
    ///
    /// `addr` is the ref as declared. A host fails one that carries a `|group`,
    /// because a runner is read whole.
    ///
    /// It may start a session (an agent runner holds a live environment), so it
    /// is async and can be slow on the first use of a runner.
    async fn prepare(
        &self,
        run_id: &str,
        addr: &TargetAddr,
        rewrite: SpecRewrite,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<PrepareOutcome>;

    /// The complete command to start instead of `command`: [`prepare`](Self::prepare),
    /// with `PATH` composed by `path`. The `PATH` in `command` already starts with
    /// `path`'s prefix.
    ///
    /// The host that the plugin SDK installs in a plugin has heph do all of it.
    async fn prepare_command(
        &self,
        run_id: &str,
        addr: &TargetAddr,
        command: SpecRewrite,
        path: &PathPolicy,
        tty: bool,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<SpecRewrite> {
        let declared = get_env(&command.env, "PATH");
        let outcome = self.prepare(run_id, addr, command, tty, ctoken).await?;
        Ok(finish(path, declared, outcome))
    }

    /// Adds the CAs of this machine ([`machine`]) to the environment of `command`,
    /// which belongs to the run `run_id`. heph calls this before the runner
    /// rewrites the command. The default changes nothing.
    ///
    /// `declared` names the variables that the target sets itself. Their values
    /// stay.
    ///
    /// Fails only where the spawn would fail too: heph cannot read the runner, or
    /// the runner does not start. A failure to find the CAs fails no target.
    async fn prepare_local(
        &self,
        _run_id: &str,
        command: SpecRewrite,
        _declared: BTreeSet<String>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<SpecRewrite> {
        Ok(command)
    }
}

/// What a runner did, beyond the rewrite itself.
#[derive(Debug)]
pub struct PrepareOutcome {
    pub rewrite: SpecRewrite,
    /// The runner puts the target in an environment of its own, so the driver's
    /// fallback `PATH` must not be added here: see [`PathPolicy`].
    ///
    /// True for an agent runner. Its environment is the agent's `environ`, which
    /// this process cannot see. The agent composes the final `PATH` from what this
    /// side sends it.
    pub supplies_environment: bool,
}

/// The installed hosts for *this* copy of the crate, newest last.
///
/// It is a list **only for test binaries**, which build several engines in one
/// process. In a shipped `heph` it holds exactly one host. See
/// [`RunnerHost::owns`] for what breaks with a single slot.
static HOSTS: OnceLock<std::sync::Mutex<Vec<Arc<dyn RunnerHost>>>> = OnceLock::new();

fn hosts() -> &'static std::sync::Mutex<Vec<Arc<dyn RunnerHost>>> {
    HOSTS.get_or_init(|| std::sync::Mutex::new(Vec::new()))
}

/// Install a runner host.
///
/// Called once per engine: once per process in a shipped `heph`, once per
/// workspace in a test binary. The plugin SDK also calls it once in each loaded
/// cdylib, which links its own copy of this static.
pub fn install_host(host: Arc<dyn RunnerHost>) {
    let Ok(mut list) = hosts().lock() else {
        tracing::error!("exec-runner host registry poisoned; runner resolution will fail");
        return;
    };
    list.retain(|h| h.alive());
    list.push(host);
}

/// Whether any runner host has been installed in *this* copy of the crate.
pub fn host_installed() -> bool {
    hosts().lock().map(|l| !l.is_empty()).unwrap_or(false)
}

/// The host that owns `run_id`, if one is installed here.
fn host_for(run_id: &str) -> Option<Arc<dyn RunnerHost>> {
    let list = hosts().lock().ok()?;
    list.iter().rev().find(|h| h.owns(run_id)).map(Arc::clone)
}

/// Run one `prepare` against the host installed in *this* component, on behalf
/// of a caller that has none of its own.
///
/// This is heph's side of a plugin's `prepare`. A cdylib's copy of this crate does
/// not have the engine's host, because statics are not shared across a dylib
/// boundary. So the plugin sends its `prepare` to heph, which answers from the
/// host that the engine installed.
///
/// The *whole* `prepare` runs on this side deliberately. If heph sent the resolved
/// `runner.json` to the plugin instead, every cdylib would have its own session
/// pool. A build that uses two plugins would then hold two `devenv shell`s open for
/// one environment, and each plugin would have to end its own. The host owns the
/// pool: a plugin sends a spec and gets a spec.
pub async fn prepare_for_plugin(
    run_id: &str,
    addr: &TargetAddr,
    rewrite: SpecRewrite,
    tty: bool,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<PrepareOutcome> {
    let host = host_of_plugins(run_id, addr)?;
    host.prepare(run_id, addr, rewrite, tty, ctoken).await
}

fn host_of_plugins(run_id: &str, addr: &TargetAddr) -> anyhow::Result<Arc<dyn RunnerHost>> {
    host_for(run_id).ok_or_else(|| {
        anyhow::anyhow!(
            "exec runner {}: no runner host knows a run '{}' on the host side of the plugin seam. \
             A runner is resolved while the target that declares it runs",
            addr,
            run_id,
        )
    })
}

/// What a plugin's run starts instead of `command`: [`prepare_for_plugin`], with
/// `PATH` composed too, so that the plugin adds nothing. `path` is the `PATH` policy
/// of the plugin's driver. Its prefix is already in `command`.
pub async fn prepare_command(
    run_id: &str,
    addr: &TargetAddr,
    command: SpecRewrite,
    path: &PathPolicy,
    tty: bool,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<SpecRewrite> {
    let host = host_of_plugins(run_id, addr)?;
    host.prepare_command(run_id, addr, command, path, tty, ctoken)
        .await
}

/// Adds the CAs of this machine to the environment of a target's command, before
/// its runner rewrites the command ([`RunnerHost::prepare_local`]).
///
/// Call it once for each run, whatever way the run is then spawned. If no host
/// in this process knows the run, the command stays unchanged.
pub async fn prepare_local(
    run_id: &str,
    command: SpecRewrite,
    declared: BTreeSet<String>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<SpecRewrite> {
    let Some(host) = host_for(run_id) else {
        return Ok(command);
    };
    tokio::select! {
        biased;
        () = ctoken.cancelled() => anyhow::bail!("cancelled"),
        prepared = host.prepare_local(run_id, command, declared, ctoken) => prepared,
    }
}

/// Resolve the runner and rewrite the spec in place.
///
/// A local runner changes only `PATH` and returns at once. It is the default for
/// every target in an unconfigured workspace, so it must stay cheap.
///
/// A non-local runner with no installed host is an **error**, never a local spawn.
/// A local spawn would run the target outside the environment that its cache key
/// stands for, which is a wrong build with no error. (`hproc`'s supervisor tracker
/// does nothing when it is not installed. That is right for a best-effort reaper
/// and wrong here.)
///
/// `tty` is whether the target's stdio is a terminal ([`registry::RunnerCtx::tty`]).
/// The caller says so, because `spec` cannot: the foreground path spawns outside
/// `proc_exec`, and its `ctty` is a placeholder.
async fn prepare(
    runner: RunnerRef<'_>,
    spec: &mut proc_exec::Spec,
    path: &PathPolicy,
    tty: bool,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    let Some(addr) = runner.addr else {
        // No runner provides a `PATH`, so it is the prefix and the target's own,
        // or the driver's fallback when both are empty.
        let declared = get_env(&spec.env, "PATH");
        compose_path(&mut spec.env, path, declared, true);
        append_path(&mut spec.env, path.suffix.iter().cloned());
        return Ok(());
    };

    // Captured before the runner changes it, to tell what the *target* declared
    // from what the runner provides. A `PATH` in the rewritten env could be
    // either, and the two have different places in the order.
    let declared = get_env(&spec.env, "PATH");

    // The prefix has to be in the environment the runner *carries*, not only in
    // the one this process spawns. `oci` turns the target's environment into
    // `docker exec -e KEY=VALUE` arguments and hands back the *client's*
    // environment. A `PATH` composed only after `prepare` would then change the
    // docker client's, and the target in the container would not get its declared
    // tools. Nothing would fail: the target would use the image's own tools, so it
    // would run another binary than the one its cache key names.
    //
    // The composition after `prepare` still runs. It orders the runner's own
    // `PATH` behind the prefix, for every runner that leaves the environment in
    // place. `join_path` drops repeats, so doing both is safe.
    if let Some(carried) = carried_path(path, declared.as_ref()) {
        set_path(&mut spec.env, carried);
    }

    let command = match runner.prepared {
        // Resolved by the caller: its own registry, no host and no request.
        Some(prepared) => {
            let outcome = prepared
                .registry
                .prepare(
                    None,
                    &addr.r#ref.format(),
                    &prepared.config,
                    SpecRewrite::split(spec),
                    tty,
                    ctoken,
                )
                .await?;
            finish(path, declared, outcome)
        }
        None => {
            let host = resolve_host(runner.run_id, addr)?;
            let command = SpecRewrite::split(spec);
            host.prepare_command(runner.run_id, addr, command, path, tty, ctoken)
                .await?
        }
    };
    command.apply(spec);
    Ok(())
}

/// The installed host that owns `run_id`, or the error that says why
/// none does.
fn resolve_host(run_id: &str, addr: &TargetAddr) -> anyhow::Result<Arc<dyn RunnerHost>> {
    host_for(run_id).ok_or_else(|| {
        if host_installed() {
            anyhow::anyhow!(
                "target requests exec runner {} but no installed runner host knows a run '{}'. A \
                 runner is resolved while the target that declares it runs, by the run's own id \
                 (`RunRequest::run_id`).",
                addr,
                run_id,
            )
        } else {
            anyhow::anyhow!(
                "target requests exec runner {} but no runner host is installed in this \
                 component. A plugin cdylib links its own copy of the exec-runner crate, and the \
                 plugin SDK installs a host there when the plugin starts; without one, targets run \
                 locally only.",
                addr,
            )
        }
    })
}

/// A runner's rewrite, with its `PATH` composed around it.
fn finish(path: &PathPolicy, declared: Option<OsString>, outcome: PrepareOutcome) -> SpecRewrite {
    let PrepareOutcome {
        mut rewrite,
        supplies_environment,
    } = outcome;

    // The runner's own `PATH`: a value equal to what the target declared is not
    // the runner's.
    let provided = get_env(&rewrite.env, "PATH").filter(|now| Some(now) != declared.as_ref());
    compose_path(
        &mut rewrite.env,
        path,
        declared,
        // An agent runner's environment is in the agent, not here, and the agent
        // composes the final `PATH`. A fallback added here would put the
        // driver's `/usr/bin` ahead of the environment the target asked to run
        // in.
        !supplies_environment,
    );
    if let Some(provided) = provided {
        append_path(&mut rewrite.env, std::iter::once(provided));
    }
    finish_suffix(&mut rewrite.env, path, supplies_environment);
    rewrite
}

/// Put [`PathPolicy::suffix`] last, behind the environment the target runs in.
///
/// When the runner left that environment in `spec.env`, the suffix is appended to
/// its `PATH` here.
///
/// When the runner supplies its own environment, that `PATH` is not here: an
/// agent's is in the agent. A suffix appended here would come *ahead* of it once
/// the agent joins the two, and heph's `sed` would shadow the one a devenv pinned.
/// So the suffix is sent as [`agent::PATH_SUFFIX_ENV`], and the agent appends it
/// after its own `PATH`.
///
/// A runner that carries the environment elsewhere (`oci`) has already taken its
/// copy and never sees the suffix. That is intended: see [`PathPolicy::suffix`].
fn finish_suffix(
    env: &mut Vec<(OsString, OsString)>,
    path: &PathPolicy,
    supplies_environment: bool,
) {
    if !supplies_environment {
        append_path(env, path.suffix.iter().cloned());
        return;
    }
    env.retain(|(k, _)| k != agent::PATH_SUFFIX_ENV);
    if let Some(suffix) = join_path(path.suffix.iter().cloned()) {
        env.push((OsString::from(agent::PATH_SUFFIX_ENV), suffix));
    }
}

/// `prefix ++ declared`, plus the fallback when `use_fallback` and nothing else
/// produced anything.
fn compose_path(
    env: &mut Vec<(OsString, OsString)>,
    path: &PathPolicy,
    declared: Option<OsString>,
    use_fallback: bool,
) {
    let composed = join_path(path.prefix.iter().cloned().chain(declared));
    let composed = match composed {
        Some(p) => Some(p),
        None if use_fallback => path.fallback.clone(),
        None => None,
    };
    // On `None`, leave the `PATH` that is there: a runner may have just set it. An
    // empty one would make every `execvp` in the target fail with a confusing
    // ENOENT.
    if let Some(p) = composed {
        set_path(env, p);
    }
}

/// The `PATH` handed to the runner: the target's prefix ahead of what it
/// declared.
///
/// It is separate from the composition that follows `prepare`. A runner may carry
/// the environment elsewhere, and then this is the only copy the target ever sees.
/// See [`PathPolicy`].
fn carried_path(path: &PathPolicy, declared: Option<&OsString>) -> Option<OsString> {
    join_path(path.prefix.iter().cloned().chain(declared.cloned()))
}

/// Append `items` behind whatever `PATH` the environment already has.
fn append_path(env: &mut Vec<(OsString, OsString)>, items: impl IntoIterator<Item = OsString>) {
    let so_far = get_env(env, "PATH");
    if let Some(joined) = join_path(so_far.into_iter().chain(items)) {
        set_path(env, joined);
    }
}

fn set_path(env: &mut Vec<(OsString, OsString)>, value: OsString) {
    if let Some(slot) = env.iter_mut().find(|(k, _)| is_path_key(k)) {
        slot.1 = value;
    } else {
        env.push((OsString::from("PATH"), value));
    }
}

/// Batch run under `runner`: spawn, capture stdout/stderr, wait, return.
///
/// The runner equivalent of [`proc_exec::output`].
pub async fn output(
    runner: RunnerRef<'_>,
    spec: proc_exec::Spec,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<std::process::Output> {
    output_with_path(runner, spec, &PathPolicy::default(), ctoken).await
}

/// [`output`], with the caller's `PATH` composition.
pub async fn output_with_path(
    runner: RunnerRef<'_>,
    mut spec: proc_exec::Spec,
    path: &PathPolicy,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<std::process::Output> {
    let named = runner.addr.map(ToString::to_string);
    let tty = spec.ctty;
    prepare(runner, &mut spec, path, tty, ctoken).await?;
    // The error names what was *actually* executed. Under a wrap runner that is
    // the first word of the runner's prefix, not the caller's program, so a bare
    // `No such file or directory` would point the reader at the wrong binary.
    let program = spec.program.clone();
    proc_exec::output(spec, ctoken)
        .await
        .map_err(|e| match named {
            Some(addr) => {
                anyhow::Error::new(e).context(format!("exec runner {addr} spawned {program:?}"))
            }
            None => anyhow::Error::new(e),
        })
}

/// Streaming spawn under `runner`, returning a real [`proc_exec::Handle`].
///
/// The runner equivalent of [`proc_exec::spawn`]. The handle has the same type as
/// that of a direct spawn, so every drain/wait/cancel path applies unchanged.
///
/// The spawn's `io::Error` stays untouched inside the `anyhow` chain, so a caller
/// can still look for [`std::io::ErrorKind::NotFound`] to render a "not on PATH"
/// diagnostic. [`spawn_io`] is the variant that keeps the error typed.
pub async fn spawn(
    runner: RunnerRef<'_>,
    spec: proc_exec::Spec,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<proc_exec::Handle> {
    let (handle, _) = spawn_io(runner, spec, ctoken).await?;
    Ok(handle?)
}

/// Like [`spawn`], but the spawn failure stays a [`std::io::Error`] so the
/// caller can branch on its `kind()`.
///
/// There are two error channels, deliberately. Resolving the runner can fail (a
/// missing runner target, an unreachable session). That is an `anyhow` error, to
/// which the caller has nothing useful to add. When the `execve` itself fails, the
/// caller describes it, because only the caller knows what PATH it configured and
/// what the program was for.
///
/// [`SpawnedAs`] comes back with the error, so the diagnostic can name the program
/// that was *actually* spawned. Under a runner that is not the one the caller asked
/// for.
pub async fn spawn_io(
    runner: RunnerRef<'_>,
    spec: proc_exec::Spec,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(std::io::Result<proc_exec::Handle>, SpawnedAs)> {
    spawn_io_with_path(runner, spec, &PathPolicy::default(), ctoken).await
}

/// [`spawn_io`], with the caller's `PATH` composition: see [`PathPolicy`].
///
/// The exec driver needs it, because it knows which `PATH` entries are the target's
/// declared tools and which ones heph supplies.
pub async fn spawn_io_with_path(
    runner: RunnerRef<'_>,
    mut spec: proc_exec::Spec,
    path: &PathPolicy,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(std::io::Result<proc_exec::Handle>, SpawnedAs)> {
    // `ctty` is set exactly when stdin is a PTY slave the target will own: a build
    // target's `--shell`, on the driver's own PTY.
    let tty = spec.ctty;
    prepare(runner, &mut spec, path, tty, ctoken).await?;
    let spawned_as = SpawnedAs {
        program: spec.program.clone(),
        cwd: spec.cwd.clone(),
    };
    Ok((proc_exec::spawn(spec), spawned_as))
}

/// What [`spawn_io`] actually tried to execute, for the caller's error message.
#[derive(Debug, Clone)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SpawnedAs {
    pub program: PathBuf,
    pub cwd: PathBuf,
}

impl SpawnedAs {
    pub fn new(program: PathBuf, cwd: PathBuf) -> Self {
        Self { program, cwd }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htpkg::PkgBuf;
    use std::collections::BTreeMap;

    fn addr() -> TargetAddr {
        hmodel::htaddr::Addr::new(PkgBuf::from("tools"), "runner".to_string(), BTreeMap::new())
            .into()
    }

    fn spec(program: &str) -> proc_exec::Spec {
        proc_exec::Spec {
            program: PathBuf::from(program),
            args: vec![],
            env: vec![],
            cwd: PathBuf::from("/"),
            stdin: proc_exec::StdioSpec::Null,
            stdout: proc_exec::StdioSpec::Null,
            stderr: proc_exec::StdioSpec::Null,
            setsid: false,
            ctty: false,
        }
    }

    fn os(s: &str) -> OsString {
        OsString::from(s)
    }

    fn path_of(env: &[(OsString, OsString)]) -> Option<String> {
        get_env(env, "PATH").map(|v| v.to_string_lossy().into_owned())
    }

    fn policy(prefix: &[&str], fallback: Option<&str>) -> PathPolicy {
        PathPolicy {
            prefix: prefix.iter().map(|p| os(p)).collect(),
            fallback: fallback.map(os),
            suffix: vec![],
        }
    }

    fn policy_with_suffix(prefix: &[&str], suffix: &[&str]) -> PathPolicy {
        PathPolicy {
            prefix: prefix.iter().map(|p| os(p)).collect(),
            fallback: None,
            suffix: suffix.iter().map(|p| os(p)).collect(),
        }
    }

    /// The order is the target's tools, then what the target declared, then the
    /// environment it runs in.
    #[test]
    fn the_targets_tools_lead_and_what_it_declared_follows() {
        let mut env = vec![(os("PATH"), os("/declared"))];
        compose_path(
            &mut env,
            &policy(&["/tools"], Some("/fallback")),
            Some(os("/declared")),
            true,
        );
        assert_eq!(path_of(&env).as_deref(), Some("/tools:/declared"));
    }

    /// The driver's sandbox `PATH` is only a fallback: it applies when nothing else
    /// produced one.
    #[test]
    fn the_fallback_applies_only_when_nothing_else_did() {
        let mut env = vec![];
        compose_path(&mut env, &policy(&[], Some("/usr/bin:/bin")), None, true);
        assert_eq!(path_of(&env).as_deref(), Some("/usr/bin:/bin"));

        let mut env = vec![];
        compose_path(
            &mut env,
            &policy(&["/tools"], Some("/usr/bin:/bin")),
            None,
            true,
        );
        assert_eq!(
            path_of(&env).as_deref(),
            Some("/tools"),
            "the fallback must not follow the target's own tools onto PATH"
        );
    }

    /// A runner that supplies an environment gets no fallback. A `/usr/bin` added
    /// here would come ahead of the environment the target asked to run in, and a
    /// tool of the host would shadow the runner's.
    #[test]
    fn a_runner_that_supplies_an_environment_gets_no_fallback() {
        let mut env = vec![];
        compose_path(&mut env, &policy(&[], Some("/usr/bin:/bin")), None, false);
        assert_eq!(path_of(&env), None);
    }

    /// A local spawn composes from the policy and the `PATH` already in the env.
    /// From the policy alone, a target that declares a tool and no runner would get
    /// its tool dir as its whole `PATH`, and lose the `PATH` it already had.
    #[tokio::test]
    async fn a_local_spawn_keeps_the_path_it_already_had_behind_its_tools() {
        let mut spec = spec("/bin/true");
        spec.env.push((os("PATH"), os("/usr/local/bin:/usr/bin")));
        let ctoken = StdCancellationToken::new();
        let policy = policy(&["/sandbox/bin"], Some("/fallback"));
        prepare(RunnerRef::local(), &mut spec, &policy, false, &ctoken)
            .await
            .expect("local prepare");
        assert_eq!(
            path_of(&spec.env).as_deref(),
            Some("/sandbox/bin:/usr/local/bin:/usr/bin")
        );
    }

    /// The prefix (the target's declared tools) has to be in the environment handed
    /// *to* the runner. `oci` turns that environment into `docker exec -e KEY=VALUE`
    /// arguments and hands back the *docker client's*, so it is the only copy the
    /// target ever sees.
    ///
    /// With a prefix added only after `prepare`, the target in the container would
    /// not get its tools. Nothing would fail: it would use the image's own tools,
    /// and run another binary than the one its cache key names.
    #[test]
    fn the_path_handed_to_a_runner_leads_with_the_targets_prefix() {
        let carried = carried_path(
            &policy(&["/sandbox/bin", "/heph/coreutils/bin"], Some("/fallback")),
            Some(&os("/declared")),
        );
        assert_eq!(
            carried.as_deref(),
            Some(std::ffi::OsStr::new(
                "/sandbox/bin:/heph/coreutils/bin:/declared"
            )),
            "the target's tools and heph's builtins must lead the PATH the runner carries"
        );
    }

    /// The suffix is for tools that *heph* supplies rather than the target. They
    /// must never shadow what the environment ships, so they come last: after the
    /// target's tools, what the target declared, and the environment.
    #[tokio::test]
    async fn what_heph_supplies_composes_behind_the_environment() {
        let mut spec = spec("/bin/true");
        spec.env.push((os("PATH"), os("/declared")));
        let ctoken = StdCancellationToken::new();
        let policy = policy_with_suffix(&["/sandbox/bin"], &["/heph/coreutils/bin"]);
        prepare(RunnerRef::local(), &mut spec, &policy, false, &ctoken)
            .await
            .expect("local prepare");
        assert_eq!(
            path_of(&spec.env).as_deref(),
            Some("/sandbox/bin:/declared:/heph/coreutils/bin")
        );
    }

    /// This process never sees the environment of a runner that supplies its own,
    /// so it cannot put the suffix behind it. Appended to `PATH` here, heph's
    /// builtins would come *ahead* of an agent's own `PATH`. So the suffix is sent
    /// separately, and the agent puts it last.
    #[test]
    fn a_runner_that_supplies_an_environment_gets_the_suffix_separately() {
        let policy = policy_with_suffix(&["/sandbox/bin"], &["/heph/coreutils/bin"]);
        let mut env = vec![(os("PATH"), os("/sandbox/bin"))];
        finish_suffix(&mut env, &policy, true);
        assert_eq!(path_of(&env).as_deref(), Some("/sandbox/bin"));
        assert_eq!(
            get_env(&env, agent::PATH_SUFFIX_ENV),
            Some(os("/heph/coreutils/bin"))
        );

        // One that left the environment in place composes it directly.
        let mut env = vec![(os("PATH"), os("/sandbox/bin:/runner/bin"))];
        finish_suffix(&mut env, &policy, false);
        assert_eq!(
            path_of(&env).as_deref(),
            Some("/sandbox/bin:/runner/bin:/heph/coreutils/bin")
        );
        assert_eq!(get_env(&env, agent::PATH_SUFFIX_ENV), None);
    }

    /// The suffix is not part of what a runner carries. Its entries are host paths,
    /// and a runner may use another filesystem. A container would get a directory
    /// of symlinks to a binary built for the wrong platform.
    ///
    /// The prefix is carried: those are the target's own tools, on paths that the
    /// runner must make visible.
    #[test]
    fn what_heph_supplies_is_not_carried_to_a_runner() {
        let carried = carried_path(
            &policy_with_suffix(&["/sandbox/bin"], &["/heph/coreutils/bin"]),
            Some(&os("/declared")),
        );
        assert_eq!(
            carried.as_deref(),
            Some(std::ffi::OsStr::new("/sandbox/bin:/declared")),
            "a runner carries the target's own PATH, not heph's host-path builtins"
        );
    }

    /// The fallback is the driver's sandbox `PATH`, and it is not part of what a
    /// runner carries. It would put the host's `/usr/bin` in the environment the
    /// target asked to run in.
    #[test]
    fn nothing_is_carried_to_a_runner_when_there_is_no_prefix_and_no_declaration() {
        assert_eq!(carried_path(&policy(&[], Some("/usr/bin")), None), None);
    }

    #[test]
    fn joining_a_path_drops_empties_and_repeats() {
        let joined = join_path([os("/a:/b"), os(""), os("/b:/c")]);
        assert_eq!(
            joined.map(|v| v.to_string_lossy().into_owned()).as_deref(),
            Some("/a:/b:/c")
        );
        assert_eq!(join_path([os(""), os("")]), None);
    }

    #[test]
    fn local_runner_is_local() {
        assert!(RunnerRef::local().is_local());
        let a = addr();
        assert!(!RunnerRef::target("req", &a).is_local());
    }

    /// The rewritable half must carry the fields a runner changes and leave the
    /// descriptors and process-group flags behind. Those are the caller's contract
    /// with the supervisor, and a runner must not change them.
    #[test]
    fn split_and_apply_round_trips_the_rewritable_half() {
        let mut s = spec("/bin/echo");
        s.setsid = true;
        s.args = vec![OsString::from("hello")];

        let mut half = SpecRewrite::split(&s);
        half.program = PathBuf::from("/usr/bin/devenv");
        half.args = vec![OsString::from("shell"), OsString::from("--")];
        half.env.push((OsString::from("K"), OsString::from("V")));
        half.apply(&mut s);

        assert_eq!(s.program, PathBuf::from("/usr/bin/devenv"));
        assert_eq!(s.args, vec![OsString::from("shell"), OsString::from("--")]);
        assert_eq!(s.env, vec![(OsString::from("K"), OsString::from("V"))]);
        // Untouched by the rewrite.
        assert!(s.setsid);
    }

    /// Non-UTF-8 argv and env survive a rewrite. They are legal on every supported
    /// target, and a lossy conversion would corrupt them without an error.
    #[test]
    fn rewritable_half_preserves_non_utf8_bytes() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![0xff, 0xfe, b'x']);
        let mut s = spec("/bin/echo");
        s.args = vec![raw.clone()];
        s.env = vec![(OsString::from("K"), raw.clone())];

        let half = SpecRewrite::split(&s);
        assert_eq!(half.args, vec![raw.clone()]);
        assert_eq!(half.env, vec![(OsString::from("K"), raw)]);
    }

    /// A non-local runner with no installed host must be an error. A local spawn
    /// would run the target outside the environment that its cache key stands for.
    #[tokio::test]
    async fn non_local_runner_without_host_is_an_error() {
        // No unit test of this crate calls `install_host`, so the process-global
        // list stays empty.
        let a = addr();
        let ctoken = StdCancellationToken::new();
        let err = output(RunnerRef::target("req", &a), spec("/bin/true"), &ctoken)
            .await
            .expect_err("must not fall back to a local spawn");
        let msg = format!("{err:#}");
        assert!(msg.contains("no runner host is installed"), "{msg}");
        assert!(msg.contains("//tools:runner"), "{msg}");
    }

    /// heph composes a plugin's `PATH` without a policy from the plugin, from a `PATH`
    /// that already has the target's tools. The result is the `PATH` that heph's own
    /// driver gets with those tools as its prefix.
    #[test]
    fn a_plugins_path_is_that_of_hephs_own_driver() {
        for (tools, own, runners, wanted) in [
            ("/t", Some("/own"), Some("/r:/t"), Some("/t:/own:/r")),
            ("/t", None, Some("/r"), Some("/t:/r")),
            ("/t", None, None, Some("/t")),
            ("", None, Some("/r"), Some("/r")),
            ("", None, None, None),
        ] {
            let policy = PathPolicy {
                prefix: vec![os(tools)],
                ..PathPolicy::default()
            };
            let own = own.map(os);
            let carried = carried_path(&policy, own.as_ref());
            for supplies_environment in [false, true] {
                // The runner has its own `PATH`, or leaves the one it was given.
                let path = runners.map(os).or_else(|| carried.clone());
                let outcome = || PrepareOutcome {
                    rewrite: SpecRewrite {
                        program: PathBuf::from("/bin/tool"),
                        args: Vec::new(),
                        env: path.iter().map(|path| (os("PATH"), path.clone())).collect(),
                        cwd: PathBuf::from("/work"),
                    },
                    supplies_environment,
                };
                let plugins = finish(&PathPolicy::default(), carried.clone(), outcome());
                let hephs = finish(&policy, own.clone(), outcome());
                assert_eq!(get_env(&plugins.env, "PATH"), wanted.map(os));
                assert_eq!(get_env(&hephs.env, "PATH"), wanted.map(os));
            }
        }
    }

    #[test]
    fn debug_shows_no_value_of_a_command() {
        let rewrite = SpecRewrite {
            program: PathBuf::from("/bin/tool"),
            args: vec![os("--token=sup3r-secret")],
            env: vec![(os("TOKEN"), os("sup3r-secret"))],
            cwd: PathBuf::from("/work"),
        };
        let outcome = PrepareOutcome {
            rewrite: rewrite.clone(),
            supplies_environment: false,
        };
        for shown in [
            format!("{rewrite:?}"),
            format!("{outcome:?}"),
            format!("{outcome:#?}"),
        ] {
            assert!(shown.contains("TOKEN"), "{shown}");
            assert!(shown.contains("/bin/tool"), "{shown}");
            assert!(!shown.contains("sup3r"), "{shown}");
        }
    }

    /// A prepared runner dispatches through the registry it carries, and its rewrite
    /// reaches the child. It needs no request and no installed host: none is
    /// installed in these tests.
    #[tokio::test]
    async fn a_prepared_runner_dispatches_through_its_registry() {
        let cfg = config::RunnerConfig::parse(
            br#"{"version": 1, "fingerprint": "fp", "runner": "wrap",
                 "config": {"env": {"PREPARED_MARK": "yes"}}}"#,
            "//tools:runner",
        )
        .expect("parse runner.json");
        let prepared = PreparedRunner::new(
            addr().r#ref,
            cfg,
            Arc::new(registry::RunnerRegistry::with_builtins()),
        );
        let mut probe = spec("/bin/sh");
        probe.args = vec![os("-c"), os("printf '%s' \"$PREPARED_MARK\"")];
        probe.stdout = proc_exec::StdioSpec::Piped;
        let ctoken = StdCancellationToken::new();
        let out = output(RunnerRef::prepared(&prepared), probe, &ctoken)
            .await
            .expect("spawn under the prepared runner");
        assert!(out.status.success());
        assert_eq!(out.stdout, b"yes");
    }

    /// The local path must not require a host, must not consult one, and must
    /// spawn exactly what it was given.
    #[tokio::test]
    async fn local_runner_spawns_unchanged() {
        let ctoken = StdCancellationToken::new();
        let out = output(RunnerRef::local(), spec("/bin/echo"), &ctoken)
            .await
            .expect("spawn /bin/echo");
        assert!(out.status.success());
    }
}
