use hexecrunner::machine::settings::MachineConfig;
use std::sync::{Arc, Weak};
use std::thread::available_parallelism;

use anyhow::Context;
use hcore::shutdown::CommandOver;
use tokio::runtime::{Builder, Runtime};
use tokio::sync::mpsc;

use crate::engine::config::ConfigYamlExt;
use crate::engine::config_yaml;
use crate::engine::runtime_load::{self, PollDelay};
use crate::tui::session::SessionSlot;
use crate::{
    engine, pluginarchive, pluginbuildfile, pluginexec, pluginhostbin, pluginhttp, pluginnix,
    plugintemplate, plugintextfile,
};

/// Builds the multi-thread runtime used by every command entry point.
///
/// `max_blocking_threads` is well above the number of targets that the engine
/// runs at once (by default, one per core for targets that declare no `cpu`), because every `block_in_place` site parks a runtime worker and takes
/// a replacement from the blocking pool. A full pool silently degrades to inline
/// execution. `8 × N + 64` leaves room at any core count, and tokio's default of
/// `512` does not grow with it.
///
/// The heavy synchronous work (cache writes, zstd, starlark evaluation, the Go
/// package walks) runs on this pool too, through `hcore::blocking`, which bounds
/// it. That keeps these `n` workers free to poll the reactor and the timer wheel.
pub fn build_runtime() -> std::io::Result<Runtime> {
    let n = available_parallelism().map(|p| p.get()).unwrap_or(8);
    let mut builder = Builder::new_multi_thread();
    builder
        .worker_threads(n)
        .max_blocking_threads(8 * n + 64)
        // An idle thread keeps the memory that was freed on it, because mimalloc has a heap for
        // each thread. Jobs come so often that with tokio's 10 s hardly a thread ends during a
        // build. A build of 2,000 Go packages from scratch peaks at 1.7 GB with 10 s and at 1.0 GB
        // with this on macOS, at 2.0 GB and 1.2 GB on Linux (a VM), and takes no longer. 50 ms
        // saves less on macOS and nothing measurable on Linux. The price, on Linux only, is about
        // 6 ms (1%) more for a warm build, a query or a one-file edit.
        .thread_keep_alive(std::time::Duration::from_millis(10))
        .enable_all();
    if runtime_load::poll_delay_wanted() {
        runtime_load::record_poll_delay(&mut builder);
    }
    builder.build()
}

/// Runs the future of a command. Every command entry point goes through here, so
/// that each gets the blocking pool of `build_runtime` (the plain
/// `#[tokio::main]` attribute cannot set `max_blocking_threads`). Builds the
/// runtime, drives `fut` to completion, waits for the end of every engine the
/// command built ([`EngineEnds`]), drains their hooks ([`HookDrain`]), and drops
/// the runtime at the end of the scope.
///
/// The SQLite flush, the sandbox rmdir (both in `Engine::drop`) and the
/// sandbox-cleanup queue the renderer waits on have already run *inside*
/// `fut`: the last `Arc<Engine>` lives in the app task, so its drop completes
/// before `fut` resolves. That drop only starts what may take seconds: a
/// runner's shutdown, the end of a plugin's processes, the FUSE unmount. This
/// function waits for them, once the TUI has given the terminal back. After that
/// the runtime drop only joins idle worker and blocking threads.
///
/// The first Ctrl-C (or a TERM or HUP that heph caught) ends that wait. The
/// command is over, so it cancels nothing, and heph exits as it was about to.
pub fn block_on<F: Future>(fut: F) -> anyhow::Result<F::Output> {
    block_on_draining(fut, &HOOKS, &ENDS, &COMMAND_OVER)
}

/// [`block_on`] over a given [`HookDrain`], [`EngineEnds`] and [`CommandOver`],
/// so a test can use its own.
fn block_on_draining<F: Future>(
    fut: F,
    hooks: &HookDrain,
    ends: &EngineEnds,
    over: &CommandOver,
) -> anyhow::Result<F::Output> {
    let runtime = build_runtime().context("build tokio runtime")?;
    // After the runtime, so dropped before it.
    let ends = ends.open();
    let out = runtime.block_on(fut);
    over.set();
    // On this runtime, not after it: a cdylib hook's delivery task was
    // spawned here, and dropping the runtime would cancel it. Not after the
    // ends: one of a loaded plugin is told to finish only here.
    let mut last = Box::pin(async {
        tokio::join!(ends.wait(END_NOTICE_AFTER), hooks.drain(HOOK_DRAIN_BUDGET))
    });
    let cut = runtime.block_on(async {
        tokio::select! {
            biased;
            _ = &mut last => false,
            () = over.pressed() => true,
        }
    });
    // Only a runtime asked to record it has one (`HEPH_POLL_DELAY_TRACE=1`).
    if let Some(delay) = PollDelay::sample(&runtime.metrics()) {
        tracing::info!(%delay, "Poll delay: how long ready tasks waited for a worker");
    }
    if cut {
        WAIT_CUT.store(true, std::sync::atomic::Ordering::Release);
        // Dropped, they would wait for the same plugins again.
        let _never_dropped = std::mem::ManuallyDrop::new(last);
        runtime.shutdown_background();
    }
    Ok(out)
}

/// Set once this process's command has returned, and told of each stop that is
/// accepted after that: it ends the wait for what the command left
/// ([`block_on`]).
static COMMAND_OVER: CommandOver = CommandOver::new();

/// Whether a stop ended that wait: heph then waits for nothing more
/// ([`end_at_a_signal`]).
static WAIT_CUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The hooks of every engine [`new_engine`] built in this process.
static HOOKS: HookDrain = HookDrain::new();

/// How long a command's exit waits on its hooks' final writes.
///
/// The gha hook bounds its own close-time sync to 10s; this is the ceiling for
/// a hook that bounds nothing, so a hung plugin delays the exit rather than
/// holding it forever.
const HOOK_DRAIN_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// Hooks to drain when the command ends.
///
/// A request's end only *signals* its hooks (`on_close`). The final write of an
/// out-of-process hook, such as the gha plugin's last comment edit, lands after
/// that, and only [`Hook::drain`](engine::hook::Hook::drain) waits for it.
/// Without the drain, the exit cuts that edit off and the comment keeps its
/// older text.
///
/// The hooks are held here because the engine has dropped by the time the
/// command's future resolves. Holding a hook past its engine is safe because a
/// plugin's library is never unloaded.
pub(crate) struct HookDrain(std::sync::Mutex<Vec<Arc<dyn engine::hook::Hook>>>);

impl HookDrain {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(Vec::new()))
    }

    fn add(&self, hooks: impl IntoIterator<Item = Arc<dyn engine::hook::Hook>>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .extend(hooks);
    }

    /// Await every added hook's drain, within `budget` overall. Each hook is
    /// drained once: they are taken out as they are drained.
    async fn drain(&self, budget: std::time::Duration) {
        let hooks = std::mem::take(
            &mut *self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if hooks.is_empty() {
            return;
        }
        let all = futures::future::join_all(hooks.iter().map(|h| h.drain()));
        if tokio::time::timeout(budget, all).await.is_err() {
            tracing::warn!(
                budget_s = budget.as_secs(),
                hooks = ?hooks.iter().map(|h| h.name()).collect::<Vec<_>>(),
                "a hook did not finish its final write in time; exiting without it"
            );
        }
    }
}

/// The ends of the engines [`new_engine`] built for the running command.
static ENDS: EngineEnds = EngineEnds::new();

/// How long a command waits for its engines' ends before it says so.
const END_NOTICE_AFTER: std::time::Duration = std::time::Duration::from_secs(1);

/// The engines whose end a command waits for once its app has returned.
///
/// An engine is dropped while the TUI is still up, and its end can take 10
/// seconds when a plugin's runner does not shut down. If the drop waited for
/// it, heph would look frozen, and nothing could say why. While an engine's
/// [`EngineEnding`](engine::EngineEnding) is kept here, its drop only starts
/// the end, and [`block_on`] waits for it after the TUI has given the terminal
/// back.
///
/// `None` while no command runs: nobody would wait, so nothing is kept and an
/// engine ends in its drop.
struct EngineEnds(std::sync::Mutex<Option<Vec<engine::EngineEnding>>>);

impl EngineEnds {
    const fn new() -> Self {
        Self(std::sync::Mutex::new(None))
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Option<Vec<engine::EngineEnding>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Leaves `engine`'s end to the running command, if there is one.
    fn add(&self, engine: &engine::Engine) {
        if let Some(kept) = self.kept().as_mut() {
            kept.push(engine.ending());
        }
    }

    /// Keeps the ends of the engines added from here on.
    fn open(&self) -> OpenEnds<'_> {
        // Never replaced: an ending let go unclosed is waited for by nobody.
        self.kept().get_or_insert_default();
        OpenEnds(self)
    }
}

/// An [`EngineEnds`] that a command will wait for.
struct OpenEnds<'a>(&'a EngineEnds);

impl OpenEnds<'_> {
    /// Waits for every added engine to end, all at once, so that however many
    /// there are, they take one engine's limit. Says what it waits for when
    /// that takes longer than `notice_after`.
    async fn wait(&self, notice_after: std::time::Duration) {
        let Some(ends) = self.0.kept().take() else {
            return;
        };
        let mut all = std::pin::pin!(futures::future::join_all(
            ends.iter().map(engine::EngineEnding::close)
        ));
        if tokio::time::timeout(notice_after, &mut all).await.is_ok() {
            return;
        }
        let mut runners: Vec<_> = ends.iter().flat_map(|e| e.shutting_down()).collect();
        runners.sort_unstable();
        runners.dedup();
        if runners.is_empty() {
            tracing::info!(
                "waiting for the plugins' processes to end and the sandbox mount to be removed; press Ctrl-C to exit now"
            );
        } else {
            tracing::info!(runners = %runners.join(", "), "waiting for exec runners to shut down; press Ctrl-C to exit now");
        }
        all.await;
    }
}

impl Drop for OpenEnds<'_> {
    /// Nothing is left to do after [`Self::wait`]. When the command panicked
    /// instead, its engines still end before heph does.
    fn drop(&mut self) {
        let ends = self.0.kept().take();
        for end in ends.into_iter().flatten() {
            end.close_blocking();
        }
    }
}

/// Producer-side handle for the in-process shutdown signal. Both the SIGINT
/// listener and the TUI's Ctrl+C key handler call `trigger()` on this; the
/// state machine in `spawn_shutdown_handler` is the single consumer.
///
/// While `SuppressionHandle::set(true)` is in effect, `trigger()` silently drops
/// presses, so neither kernel SIGINT nor TUI Ctrl+C cancels engine work. That is
/// only while the TUI has handed the keyboard to a `--shell` session
/// (`tui::PauseFor::Input`). A pause that only borrows the terminal for *output*
/// (a diagnostic, a stdout flush, a target running with the terminal attached)
/// must not suppress. The key handler does not read while paused, so dropping
/// the SIGINT too would leave the run with no Ctrl-C at all.
// The types live in `heph-core::shutdown` so that the TUI can hold a trigger
// without depending on this bin module.
pub use hcore::shutdown::{ShutdownTrigger, SuppressionHandle};

/// Built-in hook that feeds the build-event stream into the usage-telemetry
/// counters (the PostHog exit reporter snapshots them). Registered only when
/// telemetry is enabled (see `new_engine_at`). The flush, the synchronous
/// `snapshot()` read, and the non-event recorders stay as direct calls.
struct TelemetryHook;

impl engine::hook::Hook for TelemetryHook {
    fn name(&self) -> String {
        "telemetry".to_string()
    }
    fn on_event(&self, ev: &hcore::events::BuildEvent) {
        crate::telemetry::observe_event(&ev.kind);
    }
    fn on_close(&self) {}
}

/// Read the telemetry opt-out flag straight from the config file, independent of
/// engine construction, so the top-level CLI reporter can decide whether to send
/// without holding an `Engine`. Any failure (no repo root, unreadable/invalid
/// config) defaults to enabled. The env kill switch still applies on top.
pub fn telemetry_enabled_from_config() -> bool {
    let Ok(root) = engine::get_root() else {
        return true;
    };
    config_yaml::load_from_root_lenient(&root)
        .map(|f| f.telemetry_enabled())
        .unwrap_or(true)
}

/// How the exec/bash drivers get the builtin-utility shim directory.
///
/// Only the host knows the heph home, and only the `coreutils` crate writes the
/// shims, so the driver gets a closure and needs neither. The closure runs on
/// first use, so a command that never runs a target (`query`, `inspect`) never
/// touches the filesystem for it.
fn coreutils_shims(home_dir: &std::path::Path) -> pluginexec::CoreutilsShims {
    let home = home_dir.to_path_buf();
    Arc::new(move || {
        let exe = std::env::current_exe()
            .context("locate the heph binary the builtin-utility shims point at")?;
        hcoreutils::shim_dir(&home, &exe)
    })
}

/// The always-on builtins the binary adds beside the engine's own (`fs`,
/// `group`, `scratch`, `auth`, `query`): each one plugin, named after itself.
/// None takes options. The `go` and `devenv` plugins, and every vendor's, are
/// not compiled in: they ship as cdylibs loaded from a `path:`/`url:` manifest
/// entry, named by that manifest.
pub fn register_builtin_plugins(
    e: &mut engine::Engine,
    home_dir: &std::path::Path,
) -> anyhow::Result<()> {
    use engine::PluginParts;
    e.register_plugin(pluginhostbin::PLUGIN_NAME, |_| {
        Ok(PluginParts::default()
            .with_provider(Box::new(pluginhostbin::Provider))
            .with_driver(Box::new(pluginhostbin::Driver)))
    })?;
    e.register_plugin(plugintextfile::DRIVER_NAME, |_| {
        Ok(PluginParts::default().with_driver(Box::new(plugintextfile::Driver)))
    })?;
    e.register_plugin(plugintemplate::DRIVER_NAME, |_| {
        Ok(PluginParts::default().with_driver(Box::new(plugintemplate::Driver)))
    })?;
    // `http_fetch`: downloads a URL (templated over the target's addr args) into a
    // cacheable file output. Tool binaries come from the internet this way.
    e.register_plugin(pluginhttp::DRIVER_NAME, |_| {
        Ok(PluginParts::default().with_managed_driver(Box::new(pluginhttp::Driver)))
    })?;
    // `archive.extract` / `archive.create`: unpack and pack archives
    // in-process (`docs/ARCHIVE.md`).
    e.register_plugin(pluginarchive::PLUGIN_NAME, |_| {
        Ok(PluginParts::default()
            .with_managed_driver(Box::new(pluginarchive::extract::Driver))
            .with_managed_driver(Box::new(pluginarchive::create::Driver)))
    })?;
    let nix_dir = home_dir.join("nix-driver");
    e.register_plugin(pluginnix::DRIVER_NAME, |_| {
        Ok(PluginParts::default().with_managed_driver(Box::new(pluginnix::Driver::new(nix_dir))))
    })?;
    Ok(())
}

/// Opt-in built-in factories, instantiated only when a `plugins: - { builtin:
/// <name> }` entry selects them.
///
/// Public so a config generated elsewhere (`heph-bench`'s Tier B corpus) can be
/// checked against the set the binary actually accepts.
pub fn register_builtin_factories(
    e: &mut engine::Engine,
    home_dir: &std::path::Path,
) -> anyhow::Result<()> {
    register_builtin_factories_with(e, home_dir, pluginbuildfile::ShadowedChecks::default())
}

/// [`register_builtin_factories`], with the buildfile provider recording its
/// shadowed check targets into `shadowed`, which `heph validate` reads.
/// Public so `crates/e2e` builds the buildfile plugin through this factory
/// and reads the same record.
pub fn register_builtin_factories_with(
    e: &mut engine::Engine,
    home_dir: &std::path::Path,
    shadowed: pluginbuildfile::ShadowedChecks,
) -> anyhow::Result<()> {
    use engine::PluginParts;
    e.register_plugin_factory("buildfile", move |init, opts| {
        pluginbuildfile::plugin_parts(init, opts, shadowed.clone())
    })?;
    // The exec and bash drivers take a closure and not the path itself. Most of
    // the workspace links `plugin-exec`, and this way it does not depend on the
    // crates of all the utilities. The closure runs on first use, so a
    // `heph query` never touches the filesystem.
    let (coreutils_exec, coreutils_bash) = (coreutils_shims(home_dir), coreutils_shims(home_dir));
    e.register_plugin_factory("exec", move |_init, opts| {
        Ok(PluginParts::default().with_managed_driver(Box::new(
            pluginexec::Driver::from_options_exec(opts)?
                .with_coreutils(hcoreutils::COREUTILS_VERSION, coreutils_exec.clone()),
        )))
    })?;
    let ca_vars = e.ca_vars().clone();
    e.register_plugin_factory("bash", move |_init, opts| {
        Ok(PluginParts::default().with_managed_driver(Box::new(
            pluginexec::Driver::from_options_bash(opts)?
                .with_ca_variables(ca_vars.clone())
                .with_coreutils(hcoreutils::COREUTILS_VERSION, coreutils_bash.clone()),
        )))
    })?;
    // Tests only: a host every engine builder offers, so a test can load a
    // manifest plugin with no real library (`engine_builders_see_manifest_plugins`).
    #[cfg(test)]
    test_host::register(e)?;
    Ok(())
}

/// A builtin plugin `testhost` registering host `testhost.echo`, and a
/// manifest plugin `fake` on it exposing `heph.fake.hello`: a manifest plugin
/// any engine builder loads without a real library.
#[cfg(test)]
pub(crate) mod test_host {
    use std::sync::Arc;

    use crate::engine::plugin_host::{ComponentKind, HostDef, HostedSource, PluginHost};
    use crate::engine::{self, PluginInit, PluginParts, config_yaml};
    use hcore::htvalue::Value;
    use hcore::htvalue::signature::{FnSignature, ParamType};
    use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};

    /// What a builder's workspace needs beside its `.hephconfig`.
    pub(crate) const FILES: &[(&str, &str)] = &[
        (
            "fake/fake.json",
            r#"{"manifest": 1, "name": "fake", "version": "1.0.0",
                "host": {"name": "testhost.echo", "requires": 1},
                "entries": {"functions": "lib"},
                "assets": {"lib": [{"local": "lib.txt"}]}}"#,
        ),
        ("fake/lib.txt", "lib"),
    ];

    /// The `plugins:` that load `fake` (after any builtin a builder needs).
    pub(crate) const PLUGINS: &str = "  - builtin: testhost\n  - path: fake/fake.json\n";

    /// [`PLUGINS`] parsed.
    pub(crate) fn specs() -> Vec<config_yaml::PluginSpec> {
        let file: config_yaml::ConfigYaml =
            serde_yaml::from_str(&format!("plugins:\n{PLUGINS}")).expect("test plugins parse");
        file.plugins
    }

    /// Writes [`FILES`] under `root`.
    pub(crate) fn write(root: &std::path::Path) {
        for (path, content) in FILES {
            let abs = root.join(path);
            std::fs::create_dir_all(abs.parent().expect("parent")).expect("mkdir");
            std::fs::write(&abs, content).expect("write");
        }
    }

    /// A load on a store under `root`'s `.heph/`, for test builders.
    pub(crate) fn load(root: &std::path::Path) -> engine::PluginLoad {
        engine::PluginLoad::new(
            &root.join(".heph").join("plugin-store"),
            engine::plugin_manifest::Platform::host(),
        )
    }

    /// Whether `e` loaded `fake`: its function is registered.
    pub(crate) fn sees_hello(e: &engine::Engine) -> bool {
        e.plugins()
            .iter()
            .any(|p| p.functions.iter().any(|f| f == "heph.fake.hello"))
    }

    pub(crate) fn register(e: &mut engine::Engine) -> anyhow::Result<()> {
        e.register_plugin_factory("testhost", |_init, _opts| {
            Ok(PluginParts {
                hosts: vec![HostDef {
                    local: "echo".to_owned(),
                    host: Arc::new(EchoHost),
                }],
                ..Default::default()
            })
        })
    }

    struct EchoHost;

    impl PluginHost for EchoHost {
        fn check_requires(
            &self,
            _plugin: &str,
            _requires: &serde_json::Value,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn components(&self) -> &[ComponentKind] {
            &[ComponentKind::Functions]
        }

        fn requires_summary(&self) -> String {
            "anything".to_owned()
        }

        fn instantiate(
            &self,
            _init: &PluginInit,
            _src: HostedSource,
        ) -> anyhow::Result<PluginParts> {
            Ok(PluginParts::default().with_functions(vec![PluginFnDef {
                name: "hello".to_owned(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(Hello),
            }]))
        }
    }

    struct Hello;

    #[async_trait::async_trait]
    impl PluginFn for Hello {
        async fn call(&self, _ctx: &FnCallContext<'_>, _args: FnArgs) -> anyhow::Result<FnOutcome> {
            Ok(FnOutcome::from(Value::String("hello".to_owned())))
        }
    }
}

/// Whether `HEPH_NO_LISTED_FACTS` turns listed facts off: off when unset, empty,
/// `0`, or (any case) `false`/`no`/`off`; on for anything else, so a value
/// that is not plainly "off" errs toward resolving every candidate.
fn listed_facts_kill_switch(v: Option<&std::ffi::OsStr>) -> bool {
    let Some(v) = v else { return false };
    let Some(s) = v.to_str() else { return true };
    let s = s.trim();
    !(s.is_empty()
        || s == "0"
        || ["false", "no", "off"]
            .iter()
            .any(|off| s.eq_ignore_ascii_case(off)))
}

/// Build the engine for one command. `global` is the command line's global
/// options; the engine reads its pool overrides (`-j`, `--resource`) from it.
/// The workspace it resolves is recorded in `session`, the process's session
/// threaded from `main`, for the `meta.json` of the session a later `run_app`
/// opens. Only workspace fields are stored: a command that never reaches
/// `run_app` opens no session. The engine announces each run's live log to
/// the same slot, recorded once a session is open.
///
/// What a *run* can switch (`--force`, `--shell`, `--frozen`, `--no-scratch`) is
/// in `ResultOptions`, not in the engine. So one engine serves an ordinary
/// request and an audit request, and each switch has one source of truth.
pub fn new_engine(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_with(
        global,
        BadEnv::Refuse,
        Some(session),
        pluginbuildfile::ShadowedChecks::default(),
        engine::MissingBackend::Fail,
    )
}

/// [`new_engine`] for a command that must work while a remote cache's
/// backend plugin is missing: one that uses no cache (`heph auth`, `heph
/// query`, the graph `inspect`s, `heph log`, the LSP).
/// Such a cache is left out with a warning instead of refusing to start.
/// Every other cache is kept, so signing in still fetches tools through them.
pub fn new_lenient_engine(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_lenient_engine_at(&workspace_root()?, global, Some(session))
}

/// [`new_lenient_engine`] over the workspace at `root` instead of the one the
/// cwd resolves to, so a test can build that engine through the same path.
pub fn new_lenient_engine_at(
    root: &std::path::Path,
    global: &super::GlobalOptions,
    session: Option<&Arc<SessionSlot>>,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_at(
        root,
        global,
        BadEnv::Refuse,
        session,
        pluginbuildfile::ShadowedChecks::default(),
        engine::MissingBackend::Skip,
        RefusedPlugins::Fail,
    )
}

/// [`new_engine`] without the plugins that this heph refuses, which
/// `Engine::refused_plugins` then has. It is for `heph tool plugin add`, the
/// command that replaces a refused plugin. A cache whose backend may have been
/// in such a plugin is left out too.
pub fn new_engine_without_refused(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
    missing: engine::MissingBackend,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_at(
        &workspace_root()?,
        global,
        BadEnv::Refuse,
        Some(session),
        pluginbuildfile::ShadowedChecks::default(),
        missing,
        RefusedPlugins::LeaveOut,
    )
}

/// [`new_engine_without_refused`], and without the plugins that do not load for
/// any other reason, which `Engine::failed_plugins` then has. It is for `heph
/// tool plugin list`, which reports each of them and runs nothing.
pub fn new_listing_engine(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_at(
        &workspace_root()?,
        global,
        BadEnv::Refuse,
        Some(session),
        pluginbuildfile::ShadowedChecks::default(),
        engine::MissingBackend::Skip,
        RefusedPlugins::LeaveOutWithFailed,
    )
}

/// What a plugin that this heph refuses does to engine construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefusedPlugins {
    Fail,
    LeaveOut,
    /// Left out, and so is one that fails for any other reason.
    LeaveOutWithFailed,
}

/// [`new_engine`] for `heph validate`: also returns the record the buildfile
/// provider keeps of every check target a package's own target shadows,
/// filled as the provider lists each package.
pub fn new_validate_engine(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
) -> anyhow::Result<(
    Arc<engine::Engine>,
    ShutdownTrigger,
    pluginbuildfile::ShadowedChecks,
)> {
    new_validate_engine_at(&workspace_root()?, global, Some(session))
}

/// [`new_validate_engine`] over the workspace at `root` instead of the one
/// the cwd resolves to (`get_root` is memoized from the cwd), so a test can
/// build validate's engine through the same path.
pub fn new_validate_engine_at(
    root: &std::path::Path,
    global: &super::GlobalOptions,
    session: Option<&Arc<SessionSlot>>,
) -> anyhow::Result<(
    Arc<engine::Engine>,
    ShutdownTrigger,
    pluginbuildfile::ShadowedChecks,
)> {
    let shadowed = pluginbuildfile::ShadowedChecks::default();
    let (engine, trigger) = new_engine_at(
        root,
        global,
        BadEnv::Refuse,
        session,
        shadowed.clone(),
        engine::MissingBackend::Fail,
        RefusedPlugins::Fail,
    )?;
    Ok((engine, trigger, shadowed))
}

/// The workspace root resolved from the cwd and its `plugins:` entries, read
/// without building an engine: what `tool gc` and `resolve-plugins --force`
/// resolve store keys from.
pub fn workspace_plugins() -> anyhow::Result<(std::path::PathBuf, Vec<config_yaml::PluginSpec>)> {
    let root = workspace_root()?;
    let file = config_yaml::load_from_root(&root)?;
    Ok((root, file.plugins))
}

/// The workspace root resolved from the cwd.
pub fn workspace_root() -> anyhow::Result<std::path::PathBuf> {
    match engine::get_root() {
        Ok(r) => Ok(r),
        Err(inner) => anyhow::bail!("Error: {}", inner),
    }
}

/// The engine for a caller with no command line of its own: shell
/// completion and the credential helpers, which a shell or another tool runs
/// and which execute no target. A malformed `HEPH_RESOURCE_<NAME>` is ignored
/// with a warning there rather than breaking `<TAB>` or `git push`; the next
/// real command still refuses it. They record no session.
pub fn new_helper_engine() -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_with(
        &super::GlobalOptions::default(),
        BadEnv::Ignore,
        None,
        pluginbuildfile::ShadowedChecks::default(),
        engine::MissingBackend::Skip,
    )
}

/// An engine over `root`'s home that only reads what other heph processes wrote
/// there, for the log and output readers of `heph session attach`. Its config
/// is resolved from `root`, not from the cwd. It has no plugin, no hook, no
/// session and no SIGINT handler: attach's own Ctrl-C detaches, and must not
/// cancel or hard-exit through an engine's. Returns the home it resolved, which
/// the caller checks against the one the session recorded.
pub fn new_reader_engine(
    global: &super::GlobalOptions,
    root: &std::path::Path,
) -> anyhow::Result<(Arc<engine::Engine>, std::path::PathBuf)> {
    let (_file, config) = engine_config(root, global, BadEnv::Ignore, std::env::vars_os())
        .context("resolving the recorded workspace's config")?;
    let home = config.home_dir.to_path_buf();
    let engine = engine::Engine::new(config).context("building a reader engine")?;
    Ok((Arc::new(engine), home))
}

/// An engine over this workspace that loads no plugin, for a command about the
/// machine and not about a target. Like [`new_engine`], it refuses a malformed
/// variable.
pub fn new_engine_without_plugins(
    global: &super::GlobalOptions,
) -> anyhow::Result<Arc<engine::Engine>> {
    let root = workspace_root()?;
    let (_file, config) = engine_config(&root, global, BadEnv::Refuse, std::env::vars_os())
        .context("resolving the workspace's config")?;
    let engine = engine::Engine::new(config).context("building an engine without plugins")?;
    Ok(Arc::new(engine))
}

/// What a malformed `HEPH_RESOURCE_<NAME>` does to engine construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BadEnv {
    Refuse,
    Ignore,
}

/// Lay `vars`' `HEPH_RESOURCE_<NAME>` and `global`'s flags over `pools`. With
/// [`BadEnv::Ignore`], an environment layer that does not parse is dropped
/// whole (with a warning) and the flags alone are applied.
fn apply_run_overrides(
    pools: &mut std::collections::BTreeMap<hplugin::provider::PoolName, hcore::capacity::PoolSpec>,
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    global: &super::GlobalOptions,
    bad_env: BadEnv,
) -> anyhow::Result<()> {
    let flags = global.resource_overrides()?;
    let layered = super::global::env_resource_overrides(vars)
        .context("reading HEPH_RESOURCE_<NAME>")
        .and_then(|env| {
            let mut with_env = pools.clone();
            super::global::apply_resource_overrides(&mut with_env, env, &flags)
                .context("applying the run's resource overrides")?;
            Ok(with_env)
        });
    match (layered, bad_env) {
        (Ok(with_env), _) => *pools = with_env,
        (Err(e), BadEnv::Refuse) => return Err(e),
        (Err(e), BadEnv::Ignore) => {
            tracing::warn!(error = %format!("{e:#}"), "ignoring HEPH_RESOURCE_<NAME>");
            super::global::apply_resource_overrides(pools, Default::default(), &flags)
                .context("applying the run's resource overrides")?;
        }
    }
    Ok(())
}

/// The engine's runtime config for one command: the workspace's config file
/// under `root`, with the run's own choices (the command line, `vars`' and the
/// process's environment) laid over it. What [`new_engine_with`] hands
/// `Engine::new`, and the config file it read, for the plugins.
fn engine_config(
    root: &std::path::Path,
    global: &super::GlobalOptions,
    bad_env: BadEnv,
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> anyhow::Result<(config_yaml::ConfigYaml, engine::Config)> {
    let file = config_yaml::load_from_root(root)?;
    let config = engine_config_of(&file, root, global, bad_env, vars)?;
    Ok((file, config))
}

/// [`engine_config`] of a config that is already read.
fn engine_config_of(
    file: &config_yaml::ConfigYaml,
    root: &std::path::Path,
    global: &super::GlobalOptions,
    bad_env: BadEnv,
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> anyhow::Result<engine::Config> {
    // The config file is the all-optional, profile-layered YAML; `resolve`
    // applies every default in one place and yields the engine's runtime config.
    let mut config = file.resolve(root)?;

    // The kill switch for listed facts: every candidate a fact would have
    // decided is resolved instead. Read here, never by the engine. It is
    // outside every cache key on purpose. A query target's dep list is already
    // in its def hash, so a key moves only when trust changed the dep set, and
    // only a wrong listed fact can do that. A trust marker in the key would
    // only split keys that are equal.
    config.listed_facts_trust = engine::listed::ListedFactsTrust::from_kill_switch(
        listed_facts_kill_switch(std::env::var_os("HEPH_NO_LISTED_FACTS").as_deref()),
    );

    // A run's choice, like `--fail-fast`: never in the config file.
    config.keep_failed_sandboxes = global.keep_failed_sandboxes;

    // Pool capacities: flag over `HEPH_RESOURCE_<NAME>` over the config file;
    // the engine supplies the default for a pool none of them names. Read here,
    // like the kill switch above, so the engine never looks at the environment.
    // Parsed against the config's units, which is why they wait until now.
    apply_run_overrides(&mut config.resources, vars, global, bad_env)?;

    // The CAs added to this machine reach no cache key.
    let machine = MachineConfig::of_process(global.inherited.as_ref().clone());
    config.machine = match bad_env {
        BadEnv::Refuse => machine?,
        BadEnv::Ignore => machine.unwrap_or_default(),
    };
    // One list for every command: the `exec` plugin's option. `bash` takes it from
    // the engine's config. A second entry of `exec` is an error later.
    let exec = config_yaml::PluginIdentifier::Builtin("exec".to_string());
    if let Some(exec) = file.plugins.iter().find(|p| p.identifier == exec) {
        config.ca_vars = pluginexec::ca_variables(&exec.options)?;
    }
    Ok(config)
}

/// Whether building an engine over `file` warns "no plugins configured". An
/// empty (or comment-only) `.hephconfig` loads as no plugins, so no BUILD file
/// is read and every address is "not found". A helper engine (completion,
/// credential helpers, the [`BadEnv::Ignore`] callers) does not warn, because
/// its stderr lands in the middle of a shell prompt.
fn warns_no_plugins(file: &config_yaml::ConfigYaml, bad_env: BadEnv) -> bool {
    file.plugins.is_empty() && bad_env == BadEnv::Refuse
}

fn new_engine_with(
    global: &super::GlobalOptions,
    bad_env: BadEnv,
    session: Option<&Arc<SessionSlot>>,
    shadowed: pluginbuildfile::ShadowedChecks,
    missing: engine::MissingBackend,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    new_engine_at(
        &workspace_root()?,
        global,
        bad_env,
        session,
        shadowed,
        missing,
        RefusedPlugins::Fail,
    )
}

/// [`new_engine`]'s engine without its per-process wiring: no hook added to
/// the exit drain, its end left to its drop, no SIGINT producer, no shutdown
/// handler.
///
/// It is for the BUILD-file LSP, which builds a new engine when a local plugin
/// changes and wires itself once, with [`cancel_on_ctrl_c`]. With the wiring,
/// each rebuild would leave two never-ending tasks and the old engine's hooks
/// behind. Lenient, as [`new_lenient_engine`]: the server leaves out a cache
/// whose backend plugin is missing, so that the editor still has a server.
pub fn new_rebuildable_engine(
    global: &super::GlobalOptions,
    session: &Arc<SessionSlot>,
) -> anyhow::Result<Arc<engine::Engine>> {
    build_unwired_engine_at(
        &workspace_root()?,
        global,
        BadEnv::Refuse,
        Some(session),
        pluginbuildfile::ShadowedChecks::default(),
        engine::MissingBackend::Skip,
        RefusedPlugins::Fail,
    )
}

/// [`new_engine`]'s Ctrl-C, wired once for engines built by
/// [`new_rebuildable_engine`]: a SIGINT (or a trigger on the returned
/// [`ShutdownTrigger`]) cancels the in-flight work of the engine `current`
/// returns at that moment, and a second one aborts. Needs a runtime entered.
pub fn cancel_on_ctrl_c(
    current: impl Fn() -> Option<Arc<engine::Engine>> + Send + 'static,
) -> ShutdownTrigger {
    let (trigger, rx) = ShutdownTrigger::recording(&CANCEL_REQUESTED, &COMMAND_OVER);
    spawn_sigint_producer(trigger.clone());
    spawn_shutdown_handler_with(current, rx, &COMMAND_OVER);
    trigger
}

fn new_engine_at(
    root: &std::path::Path,
    global: &super::GlobalOptions,
    bad_env: BadEnv,
    session: Option<&Arc<SessionSlot>>,
    shadowed: pluginbuildfile::ShadowedChecks,
    missing: engine::MissingBackend,
    refused: RefusedPlugins,
) -> anyhow::Result<(Arc<engine::Engine>, ShutdownTrigger)> {
    let engine =
        build_unwired_engine_at(root, global, bad_env, session, shadowed, missing, refused)?;

    // Waited for when the command ends, whichever command it is.
    HOOKS.add(engine.hooks());
    ENDS.add(&engine);

    let (trigger, rx) = ShutdownTrigger::recording(&CANCEL_REQUESTED, &COMMAND_OVER);
    spawn_sigint_producer(trigger.clone());
    spawn_shutdown_handler(Arc::downgrade(&engine), rx, &COMMAND_OVER);
    Ok((engine, trigger))
}

fn build_unwired_engine_at(
    root: &std::path::Path,
    global: &super::GlobalOptions,
    bad_env: BadEnv,
    session: Option<&Arc<SessionSlot>>,
    shadowed: pluginbuildfile::ShadowedChecks,
    missing: engine::MissingBackend,
    refused: RefusedPlugins,
) -> anyhow::Result<Arc<engine::Engine>> {
    let file = match refused {
        RefusedPlugins::Fail => config_yaml::load_from_root(root)?,
        // An entry with no checksum is left out by the load of the plugins.
        RefusedPlugins::LeaveOut | RefusedPlugins::LeaveOutWithFailed => {
            config_yaml::load_from_root_lenient(root)?
        }
    };
    let config = engine_config_of(&file, root, global, bad_env, std::env::vars_os())?;

    // Point `SIGQUIT` dumps at the resolved home as soon as it is known, so they
    // land beside the stall log and the in-flight report and not in the temp-dir
    // fallback. This comes before the engine is built and plugins are downloaded
    // and loaded, because a startup hang is likeliest there.
    crate::diag::set_dump_dir(&config.home_dir);
    // The session a later `run_app` opens records which workspace it ran in,
    // and the cwd heph resolved it from (`HEPH_CWD` when set).
    let cwd = engine::get_cwd().context("resolving the working directory")?;
    if let Some(session) = session {
        session.set_workspace(&cwd, root, &config.home_dir);
    }

    // Captured before `config` is moved into the engine: the nix driver's state
    // dir hangs off `home_dir`.
    let home_dir = config.home_dir.clone();

    let mut e = engine::Engine::new(config)?;
    // Each run's live log becomes a `RunLog` record of the session, so
    // another terminal can follow it. The slot gives the engine no session id,
    // because the id must never reach a target's environment.
    if let Some(session) = session {
        e.set_run_log_announcer(Arc::clone(session) as _);
    }

    // Always on, with no flag: nobody passes a flag for a hang before the run that
    // hangs. Its `on_event` is relaxed atomics only, so a build that never stalls
    // pays a few instructions per event and nothing else.
    e.register_hook(Arc::new(engine::diag::DiagHook::new(Arc::clone(
        engine::diag::global(),
    ))))?;

    // `fs` (provider + driver) is registered by `Engine::new` itself, with the
    // engine's own skip dirs. The remaining built-ins have no config.
    register_builtin_plugins(&mut e, &home_dir)?;
    register_builtin_factories_with(&mut e, &home_dir, shadowed)?;

    // Apply every `plugins:` entry: a `builtin:` instantiates the matching
    // factory above; a `path:`/`url:` reads a manifest, fetches its start-up
    // assets into the plugin store, and has its hosts instantiate it. The
    // engine owns that machinery (see `engine::plugin_load`).
    if warns_no_plugins(&file, bad_env) {
        tracing::warn!(
            root = %root.display(),
            "no plugins configured: `.hephconfig` lists no `plugins:`, so no BUILD file is read and no target can be found; add e.g. `plugins: [{{builtin: buildfile}}]` (`heph tool config-schema` lists every key)"
        );
    }
    match refused {
        RefusedPlugins::Fail => {}
        RefusedPlugins::LeaveOut => e.leave_out_refused_plugins(),
        RefusedPlugins::LeaveOutWithFailed => e.leave_out_failed_plugins(),
    }
    e.register_plugins(&file.plugins)?;
    // Every plugin is registered, so a remote cache's backend is either known
    // or missing. The command chose whether a missing one is fatal or left out.
    // When a refused plugin was left out, the backend may have been in it.
    let missing = if e.refused_plugins().is_empty() {
        missing
    } else {
        engine::MissingBackend::Skip
    };
    e.finish_remote_caches(missing)?;
    // Telemetry reports the remote-cache backend kinds (a plugin backend's
    // declared label, never the URIs), known now that every plugin is in.
    let remote_cache_backends = e.remote_cache_kinds();

    // Usage telemetry is a built-in, auto-enabled hook: it folds the build-event
    // stream into the process-global counters the exit reporter flushes to
    // PostHog. Registered only when telemetry is enabled, so an opt-out pays no
    // per-event cost. Non-event signals (execute_ms, artifacts, graph size, the
    // CLI invocation) are still recorded via direct `telemetry::record_*` calls,
    // and the synchronous `snapshot()` read the engine uses stays direct.
    if crate::telemetry::is_enabled(|| file.telemetry_enabled()) {
        e.register_hook(Arc::new(TelemetryHook))?;
    }

    let engine = Arc::new(e);
    engine.install_exec_runner_host();

    // Telemetry: record the enabled provider + driver type names (built-ins plus
    // whatever the config turned on) and the remote-cache count for the exit
    // reporter. Set-once.
    crate::telemetry::record_plugins(
        engine.providers_by_name.keys().cloned().collect(),
        engine.drivers_by_name.keys().cloned().collect(),
        remote_cache_backends,
    );
    Ok(engine)
}

/// Bridge OS SIGINT into the shutdown trigger. The terminal may swallow
/// Ctrl-C while the TUI is in raw mode (ISIG cleared), in which case this
/// task never fires and the TUI's key handler drives the trigger instead.
/// Both producers are gated by the same `SuppressionHandle`.
///
/// The listener is armed here, before the task is spawned. `ctrl_c()` arms
/// nothing until it is first polled, so until the spawned task runs, SIGINT
/// keeps its default action. A Ctrl-C in that window would kill heph instead of
/// cancelling, even when the command already prints (`heph log -f`'s "waiting
/// for a run to start").
fn spawn_sigint_producer(trigger: ShutdownTrigger) {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigint = match signal(SignalKind::interrupt()) {
        Ok(sigint) => sigint,
        Err(e) => {
            tracing::warn!(error = %e, "listening for ctrl-c; it will kill heph instead of cancelling");
            return;
        }
    };
    tokio::spawn(async move {
        while sigint.recv().await.is_some() {
            trigger.trigger();
        }
    });
}

/// Make SIGTERM and SIGHUP a cancel, as Ctrl-C is: each goes through
/// `trigger`, so it cancels the in-flight work, a second one hard-aborts, and
/// the command exits 130.
///
/// Only a command that a cancel ends calls this: `heph run` and the commands
/// built on `progress_app`. TERM and HUP still kill a long-lived command
/// (`tool build-lsp`, `log -f`), since a cancel would not end it.
///
/// Armed for the rest of the process: a tokio handler is never uninstalled.
/// While an entrypoint's tool holds the terminal, the trigger drops what these
/// send and the relay forwards the signal to the tool instead
/// ([`SignalRelay`]).
///
/// When heph was started with HUP ignored, HUP stays ignored, so `nohup heph
/// run …` keeps running when its terminal closes. The disposition is the one `main`
/// recorded before anything installed a handler
/// (`hcore::process::record_inherited`); a handler installed here would
/// replace the `SIG_IGN` for good. TERM is a cancel either way.
pub fn cancel_on_term_and_hup(trigger: &ShutdownTrigger) {
    use tokio::signal::unix::{SignalKind, signal};

    let hup_ignored = inherited_ignored(libc::SIGHUP);
    for (kind, name) in [
        (SignalKind::terminate(), "SIGTERM"),
        (SignalKind::hangup(), "SIGHUP"),
    ] {
        if name == "SIGHUP" && hup_ignored {
            tracing::debug!("SIGHUP was ignored when heph started (nohup); it stays ignored");
            continue;
        }
        let mut listener = match signal(kind) {
            Ok(listener) => listener,
            Err(e) => {
                tracing::warn!(error = %e, signal = name, "listening for the signal; it will kill heph instead of cancelling");
                continue;
            }
        };
        let trigger = trigger.clone();
        tokio::spawn(async move {
            while listener.recv().await.is_some() {
                trigger.trigger();
            }
        });
    }
}

/// Whether `sig` was `SIG_IGN` when this process started, as `main` recorded
/// it. False when nothing was recorded (a test binary, an embedder).
fn inherited_ignored(sig: libc::c_int) -> bool {
    inherited_ignored_in(hcore::process::inherited_dispositions(), sig)
}

fn inherited_ignored_in(
    recorded: &[(hcore::process::Signal, hcore::process::Disposition)],
    sig: libc::c_int,
) -> bool {
    let sig = hcore::process::Signal::from_raw(sig);
    recorded
        .iter()
        .any(|&(s, d)| s == sig && d == hcore::process::Disposition::Ignore)
}

/// Whether the user cancelled. Two things set it:
///
/// - A stop that the engine's shutdown trigger accepted while heph was the run's
///   owner. It is set on acceptance ([`ShutdownTrigger::recording`]), so a press
///   before the handover counts even if its consumer reads it after the tool
///   exited.
/// - A SIGINT, SIGTERM or SIGHUP that heph received while an entrypoint's tool
///   ran ([`SignalRelay::install`]).
///
/// Nothing sets it after the tool exited.
static CANCEL_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the user cancelled this process's command: a Ctrl-C key, or a
/// SIGINT, SIGTERM or SIGHUP, that got through to the shutdown handler, or
/// that heph received while an entrypoint's tool ran (the relay forwards it
/// to the tool, and records it).
///
/// Three things do not count: a stop after the tool exited, a fail-fast
/// cancellation, which never goes through the trigger, and a signal sent to the
/// tool alone, which heph never sees.
///
/// `main` reads it for the exit code: a cancelled command exits 130, even when
/// a failure came first or the same signal killed the tool.
pub fn cancel_requested() -> bool {
    CANCEL_REQUESTED.load(std::sync::atomic::Ordering::Acquire)
}

/// While an entrypoint's tool runs, record each SIGINT, SIGTERM and SIGHUP
/// heph receives as a cancel, from the signal handler itself. Such a signal is
/// a cancel, exit 130, even when the same signal killed the tool.
///
/// Both this handler and the relay's listener task record, because either alone
/// can be too late. The terminal signals heph and the tool at once, and `main`
/// could read the flag before the task ran. The task records a signal before
/// forwarding it ([`relay_one`]), because the forward can kill the tool, and
/// this handler can run after that tool was reaped.
///
/// Registered once per process, beside tokio's own handlers (both go through
/// `signal-hook-registry`, which chains them). When heph was started with HUP
/// ignored (`nohup`), a HUP is no cancel, as in [`cancel_on_term_and_hup`].
fn record_relayed_cancels() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            if !is_cancel_signal(sig) {
                continue;
            }
            // SAFETY: the action is three atomic operations, which are
            // async-signal-safe; it allocates, locks and blocks on nothing.
            let registered =
                unsafe { signal_hook_registry::register(sig, record_cancel_in_handler) };
            if let Err(e) = registered {
                tracing::warn!(error = %e, signal = sig, "recording a relayed cancel; a signal that ends the tool will exit 1 instead of 130");
            }
        }
    });
}

/// Whether `signo`, received while an entrypoint's tool runs, cancels the
/// command: INT and TERM, and HUP unless heph was started with it ignored
/// (`nohup`).
fn is_cancel_signal(signo: libc::c_int) -> bool {
    match signo {
        libc::SIGINT | libc::SIGTERM => true,
        libc::SIGHUP => !inherited_ignored(libc::SIGHUP),
        _ => false,
    }
}

/// Whether a signal heph observes at this moment is late: the tool has exited
/// and no other invocation's tool still runs. It is only two atomic loads, so a
/// signal handler may call it.
fn after_the_tool() -> bool {
    hcore::shutdown::is_after_tool() && !hcore::shutdown::is_transparent()
}

/// The signal handler's action: a cancel, unless it is late. The relay uses the
/// same test ([`relay_one`]).
fn record_cancel_in_handler() {
    if after_the_tool() {
        return;
    }
    CANCEL_REQUESTED.store(true, std::sync::atomic::Ordering::Release);
}

/// What the relay's listener does with one signal it observed. A late one
/// (`late`, [`after_the_tool`]) is forwarded nowhere: a TERM or HUP then
/// cancels what heph is still finishing (`finishing`). Any other is
/// forwarded to the tool (`forward`), and a cancel signal (`cancels`,
/// [`is_cancel_signal`]) is first recorded in `cancel`.
///
/// Recorded *before* the forward, here and not only in the signal handler. The
/// forward can kill the tool, and once the tool is reaped every later observer
/// reads the signal as late.
///
/// The handler's own record can come after that reap. Tokio's action runs before
/// it in the handler's chain and wakes the relay, and a thread descheduled
/// between the two can resume after the tool was reaped. A run ended by a TERM
/// to heph would then exit 1, not 130. The record made here always happens
/// before the tool can die of the forwarded signal, because the forward
/// synchronizes through the relay's channel with the driver that reaps the tool.
///
/// The kernel can also deliver a signal to the tool itself: a group kill, or the
/// terminal's own signal where the tool shares heph's group. The tool shares it
/// under `--raw`, whose exit is the tool's anyway, and in a default run that
/// inherits heph's fds. Such a signal has only the handler's record before the
/// tool can die of it.
fn relay_one(
    late: bool,
    cancels: bool,
    cancel: &std::sync::atomic::AtomicBool,
    forward: impl FnOnce(),
    finishing: impl FnOnce(),
) {
    if late {
        finishing();
        return;
    }
    if cancels {
        cancel.store(true, std::sync::atomic::Ordering::Release);
    }
    forward();
}

/// Single consumer for the shutdown trigger. First press broadcasts
/// cancellation to every in-flight request, letting drivers kill+reap their
/// children and the TUI restore the terminal before unwinding naturally.
/// Second press hard-exits with code 130, and the process supervisor sidecar
/// reaps any remaining tracked process groups. A press once the command is
/// over is neither: it ends the last wait of [`block_on`].
///
/// Engine is held as a `Weak` so the spawned task can't keep the engine
/// alive past the command's natural lifetime. Must be called from inside a
/// tokio runtime; `bootstrap::new_engine` is only invoked from command entry
/// points already running on a `bootstrap::block_on` runtime.
fn spawn_shutdown_handler(
    engine: Weak<engine::Engine>,
    rx: mpsc::UnboundedReceiver<()>,
    over: &'static CommandOver,
) {
    spawn_shutdown_handler_with(move || engine.upgrade(), rx, over);
}

/// [`spawn_shutdown_handler`] cancelling whichever engine `engine` returns
/// at each press.
fn spawn_shutdown_handler_with(
    engine: impl Fn() -> Option<Arc<engine::Engine>> + Send + 'static,
    mut rx: mpsc::UnboundedReceiver<()>,
    over: &'static CommandOver,
) {
    tokio::spawn(async move {
        let mut presses = 0usize;
        while rx.recv().await.is_some() {
            // Nothing is left to cancel: the press ends the wait for what the
            // command left, however many came before it.
            if over.is_set() {
                over.press();
                continue;
            }
            // The trigger decides whether a press counts, not this task. A press
            // accepted before an entrypoint was handed the terminal happened
            // before its tool existed, so it cancels heph, even when this task
            // reads it just after the handover. The spawn checks for that cancel.
            // Dropping the press here would lose that Ctrl-C. The trigger
            // recorded it as a cancel ([`CANCEL_REQUESTED`]) when it accepted it,
            // so a press this task reads only after the tool exited still exits
            // 130.
            //
            // After an entrypoint's tool exited, a press cancels what heph is
            // still finishing (uploads, cleanup) and nothing else: no message, no
            // hard abort, and the exit status stays the tool's.
            if hcore::shutdown::is_after_tool() {
                if let Some(e) = engine() {
                    e.cancel_all_requests();
                }
                continue;
            }
            presses += 1;
            if presses == 1 {
                tracing::warn!(
                    "ctrl-c received, cancelling in-flight work (press ctrl-c again to abort)"
                );
                if let Some(e) = engine() {
                    e.cancel_all_requests();
                }
            } else {
                tracing::error!("second ctrl-c, aborting");
                hard_abort(|code| exit_now(code));
            }
        }
    });
}

/// The relay's listener. It forwards every signal in
/// [`RELAYED_SIGNALS`](hexecrunner::foreground::RELAYED_SIGNALS) that reaches
/// heph, as is and unfiltered, into the receiver [`signal_relay`] returns.
/// `Engine::invoke` hands that receiver to the driver that spawns an
/// entrypoint. The driver decides what the terminal already delivered, because
/// only it knows the tool's pid.
///
/// The channel exists from the start of the invocation, so the request can
/// carry its receiver. The listeners are installed only by
/// [`SignalRelay::install`], which the run's handover calls right before the
/// tool is spawned. Before that heph is an ordinary run: Ctrl-C, TERM and HUP
/// cancel it, SIGQUIT dumps diagnostics and SIGUSR2 a profile. Nothing is
/// queued for a tool that does not exist yet, so a QUIT sent to inspect a slow
/// dep build cannot kill the tool later.
///
/// Once the listeners are installed, TERM, HUP, USR1 and USR2 do not kill heph
/// for the rest of the process, because a tokio handler is never uninstalled.
/// So the listeners stay, and change what they do after
/// [`hcore::shutdown::tool_exited`], once no other invocation's tool still runs.
/// They then forward nothing, and a TERM or HUP calls `after_tool`, which
/// cancels what heph is still finishing (uploads, cleanup) so it exits
/// promptly. Ctrl-C reaches the same cancel through the shutdown trigger.
///
/// An INT, TERM or HUP heph receives while the tool runs is a cancel of the
/// command ([`cancel_requested`]): if the tool then fails, heph exits 130.
pub struct SignalRelay {
    tx: engine::driver::SignalSender,
    after_tool: Arc<dyn Fn() + Send + Sync>,
}

impl std::fmt::Debug for SignalRelay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignalRelay").finish_non_exhaustive()
    }
}

/// The relay's channel, its listeners not yet installed. `after_tool` is
/// what a TERM or HUP does once the tool has exited.
pub fn signal_relay(
    after_tool: impl Fn() + Send + Sync + 'static,
) -> (SignalRelay, engine::driver::SignalReceiver) {
    let (tx, rx) = engine::driver::signal_channel();
    (
        SignalRelay {
            tx,
            after_tool: Arc::new(after_tool),
        },
        rx,
    )
}

impl SignalRelay {
    /// Install the listeners. Must be called on a thread inside the runtime
    /// (the handover fires on one).
    ///
    /// tokio arms the OS handler inside `signal()` before the listener it
    /// returns is subscribed. A signal that lands between the two is lost, not
    /// relayed. That window is a few microseconds per signal, once per
    /// invocation. Arming every handler up front would be worse, because it
    /// would swallow TERM and HUP before the handover.
    pub fn install(self) -> anyhow::Result<()> {
        use tokio::signal::unix::{SignalKind, signal};

        // `signal` panics outside a runtime; make that an error instead.
        let handle = tokio::runtime::Handle::try_current()
            .context("installing the signal relay outside the runtime")?;
        let _enter = handle.enter();
        let listeners = hexecrunner::foreground::RELAYED_SIGNALS
            .iter()
            .map(|&signo| {
                signal(SignalKind::from_raw(signo))
                    .map(|l| (signo, l))
                    .with_context(|| format!("listening for signal {signo} to relay it"))
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        record_relayed_cancels();
        for (signo, mut listener) in listeners {
            let tx = self.tx.clone();
            let after_tool = Arc::clone(&self.after_tool);
            let cancels = is_cancel_signal(signo);
            handle.spawn(async move {
                while listener.recv().await.is_some() {
                    relay_one(
                        after_the_tool(),
                        cancels,
                        &CANCEL_REQUESTED,
                        || {
                            // A closed receiver: this invocation's tool is
                            // gone, and there is nothing to forward to.
                            let _forwarded = tx.send(engine::driver::Signal::from_raw(signo));
                        },
                        || {
                            if signo == libc::SIGTERM || signo == libc::SIGHUP {
                                after_tool();
                            }
                        },
                    );
                }
            });
        }
        Ok(())
    }
}

/// The second-Ctrl-C abort sequence, with the actual exit call taken as a
/// parameter so tests can observe the ordering without killing the test
/// process. [`exit_now`] runs no destructors, so the restore must happen here,
/// before `exit`. Otherwise a raw-mode terminal stays raw, with its cursor
/// hidden, after heph exits.
///
/// `restore_terminal` is a no-op unless a raw-mode session (the TUI)
/// registered a restore closure, so a non-interactive run's second Ctrl-C
/// still exits with no extra work and no stray writes to a redirected
/// stdout/stderr.
fn hard_abort(exit: impl FnOnce(i32)) {
    hcore::shutdown::restore_terminal();
    exit(130);
}

/// Ends the process with `code`, at once.
///
/// `std::process::exit` would run the exit handlers first, and there each
/// plugin library waits up to 10 seconds for what its author's `Drop`s still
/// do. heph needs none of them: the kernel frees its locks, and the supervisor
/// kills its children once the socket to it closes.
fn exit_now(code: i32) -> ! {
    // SAFETY: takes no pointer, and may be called from any thread and from a
    // signal handler.
    unsafe { libc::_exit(code) }
}

/// From here on SIGINT, SIGTERM and SIGHUP end heph at once, with `code`, and
/// heph says so if its exit takes longer than a second.
///
/// `main` calls this last. What is left are the exit handlers, which can wait
/// for a plugin that hangs (see [`exit_now`]). The command's runtime is gone by
/// then, but tokio's signal handlers stay, so a signal it caught would do
/// nothing at all, however often it is sent. One is enough: there is nothing
/// left to cancel. `code` is the one heph is about to exit with, which a signal
/// this late does not change.
///
/// A signal that nothing caught keeps its default action, and one that is
/// ignored (`nohup`) stays ignored.
///
/// When a stop already ended [`block_on`]'s wait, heph ends here.
pub fn end_at_a_signal(code: u8) {
    if WAIT_CUT.load(std::sync::atomic::Ordering::Acquire) {
        // A reader that is gone changes nothing about the exit.
        let _flushed = std::io::Write::flush(&mut std::io::stdout());
        exit_now(code.into());
    }
    static CODE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    extern "C" fn end(_signal: libc::c_int) {
        exit_now(CODE.load(std::sync::atomic::Ordering::Acquire).into());
    }
    CODE.store(code, std::sync::atomic::Ordering::Release);
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed `sigaction` is a valid out-parameter.
        let mut now: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: reads the action into a live struct, and sets none.
        let read = unsafe { libc::sigaction(signal, std::ptr::null(), &mut now) } == 0;
        if read && ![libc::SIG_DFL, libc::SIG_IGN].contains(&now.sa_sigaction) {
            // SAFETY: `end` does only what a signal handler may.
            unsafe { libc::signal(signal, end as *const () as libc::sighandler_t) };
        }
    }
    hcore::shutdown::say_if_exit_waits();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// An idle thread keeps the memory that was freed on it, so the threads of
    /// a burst must not stay for the rest of a build. tokio's default is 10 s.
    #[test]
    fn the_threads_of_a_burst_are_gone_soon_after_it() {
        use std::{cell::RefCell, sync::Barrier, sync::mpsc};
        thread_local! {
            static UNTIL_IT_ENDS: RefCell<Option<mpsc::Sender<()>>> = const { RefCell::new(None) };
        }
        const BURST: usize = 8;
        let runtime = build_runtime().expect("runtime");
        let (alive, threads) = mpsc::channel();
        // No thread can run two of the jobs.
        let all_there = Arc::new(Barrier::new(BURST));
        for _ in 0..BURST {
            let (alive, all_there) = (alive.clone(), all_there.clone());
            runtime.spawn_blocking(move || {
                UNTIL_IT_ENDS.set(Some(alive));
                all_there.wait();
            });
        }
        drop(alive);
        let end = threads.recv_timeout(std::time::Duration::from_secs(6));
        assert_eq!(end, Err(mpsc::RecvTimeoutError::Disconnected));
    }

    /// A cancel signal the relay observes while the tool runs is recorded
    /// before it is forwarded, so before the tool can die of it and be reaped:
    /// the signal handler's own record may not have run yet (here, never),
    /// and after the reap it would read the signal as late (exit 1, not 130).
    /// A signal that is no cancel is forwarded unrecorded, and a late one is
    /// neither forwarded nor recorded.
    #[test]
    fn a_relayed_cancel_is_recorded_before_the_tool_can_die_of_it() {
        let cancel = AtomicBool::new(false);
        let mut at_forward = None;
        relay_one(
            false,
            true,
            &cancel,
            || at_forward = Some(cancel.load(Ordering::Acquire)),
            || panic!("not late"),
        );
        assert_eq!(at_forward, Some(true), "recorded before the forward");

        let cancel = AtomicBool::new(false);
        let mut forwarded = false;
        relay_one(
            false,
            false,
            &cancel,
            || forwarded = true,
            || panic!("not late"),
        );
        assert!(forwarded, "a USR1 still reaches the tool");
        assert!(!cancel.load(Ordering::Acquire), "a USR1 is no cancel");

        let cancel = AtomicBool::new(false);
        let mut finished = false;
        relay_one(true, true, &cancel, || panic!("late"), || finished = true);
        assert!(finished, "a late TERM cancels what heph is finishing");
        assert!(!cancel.load(Ordering::Acquire), "a late TERM is no cancel");
    }

    /// Only a signal recorded as ignored reads as ignored: under `nohup` HUP
    /// keeps its `SIG_IGN` while TERM is still a cancel, and with nothing
    /// recorded both get a handler.
    #[test]
    fn inherited_ignore_is_per_signal() {
        use hcore::process::{Disposition, Signal};
        let nohup = [
            (Signal::from_raw(libc::SIGHUP), Disposition::Ignore),
            (Signal::from_raw(libc::SIGTERM), Disposition::Default),
        ];
        assert!(inherited_ignored_in(&nohup, libc::SIGHUP));
        assert!(!inherited_ignored_in(&nohup, libc::SIGTERM));
        assert!(!inherited_ignored_in(&[], libc::SIGHUP));
    }

    /// A hook whose final write is a task on the command's runtime, as a cdylib
    /// hook's delivery task is: `drain` waits for it.
    #[derive(Default)]
    struct SlowFlush {
        task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
        written: std::sync::atomic::AtomicBool,
        drains: std::sync::atomic::AtomicUsize,
    }

    impl engine::hook::Hook for SlowFlush {
        fn name(&self) -> String {
            "slow".to_string()
        }
        fn on_event(&self, _: &hcore::events::BuildEvent) {}
        fn on_close(&self) {}
        fn drain(&self) -> futures::future::BoxFuture<'_, ()> {
            Box::pin(async move {
                self.drains
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let task = self.task.lock().expect("lock").take();
                if let Some(t) = task {
                    t.await.expect("flush task");
                }
            })
        }
    }

    #[test]
    fn a_command_exits_only_after_its_hooks_final_write() {
        // Without the drain, the process can exit with a hook's last write still
        // in flight, and the gha comment of a `heph query` keeps its stale state.
        let hooks = HookDrain::new();
        let hook = Arc::new(SlowFlush::default());
        hooks.add([Arc::clone(&hook) as Arc<dyn engine::hook::Hook>]);
        let h = Arc::clone(&hook);
        block_on_draining(
            async move {
                // The request ends, its hook starts the final write, and the
                // command returns without waiting for it.
                let h2 = Arc::clone(&h);
                let task = tokio::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    h2.written.store(true, std::sync::atomic::Ordering::SeqCst);
                });
                *h.task.lock().expect("lock") = Some(task);
            },
            &hooks,
            &EngineEnds::new(),
            &CommandOver::new(),
        )
        .expect("runtime");
        assert!(hook.written.load(std::sync::atomic::Ordering::SeqCst));

        // Drained once: a second command in the same process does not wait on
        // the first one's hooks again.
        let (ends, over) = (EngineEnds::new(), CommandOver::new());
        block_on_draining(async {}, &hooks, &ends, &over).expect("runtime");
        assert_eq!(hook.drains.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A hook whose final write never lands.
    struct Hung;

    impl engine::hook::Hook for Hung {
        fn name(&self) -> String {
            "hung".to_string()
        }
        fn on_event(&self, _: &hcore::events::BuildEvent) {}
        fn on_close(&self) {}
        fn drain(&self) -> futures::future::BoxFuture<'_, ()> {
            Box::pin(futures::future::pending())
        }
    }

    #[test]
    fn a_hook_that_never_finishes_does_not_hold_the_exit() {
        let hooks = HookDrain::new();
        hooks.add([Arc::new(Hung) as Arc<dyn engine::hook::Hook>]);
        let runtime = build_runtime().expect("runtime");
        let started = std::time::Instant::now();
        runtime.block_on(hooks.drain(std::time::Duration::from_millis(100)));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    /// An exec runner whose shutdown is `on_shutdown`.
    struct Runner<F> {
        name: &'static str,
        on_shutdown: F,
    }

    #[async_trait::async_trait]
    impl<F: Fn() + Send + Sync> hexecrunner::registry::ExecRunner for Runner<F> {
        fn name(&self) -> &str {
            self.name
        }
        async fn prepare(
            &self,
            _ctx: &hexecrunner::registry::RunnerCtx<'_>,
            rewrite: hexecrunner::SpecRewrite,
        ) -> anyhow::Result<hexecrunner::SpecRewrite> {
            Ok(rewrite)
        }
        fn shutdown(&self) {
            (self.on_shutdown)();
        }
    }

    /// An engine with one plugin, and the directory it writes into.
    fn engine_with(parts: engine::PluginParts) -> (Arc<engine::Engine>, hcore::fsutil::TempDir) {
        let _rt = test_rt();
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let mut e =
            engine::Engine::new(engine::Config::for_tests(dir.path())).expect("test engine");
        e.register_plugin("p", |_| Ok(parts)).expect("register");
        (Arc::new(e), dir)
    }

    fn engine_with_runner(
        name: &'static str,
        on_shutdown: impl Fn() + Send + Sync + 'static,
    ) -> (Arc<engine::Engine>, hcore::fsutil::TempDir) {
        engine_with(engine::PluginParts {
            runners: vec![Arc::new(Runner { name, on_shutdown })],
            ..Default::default()
        })
    }

    /// Returns once the returned sender is dropped.
    fn gate() -> (std::sync::mpsc::Sender<()>, impl Fn() + Send + Sync) {
        let (open, shut) = std::sync::mpsc::channel::<()>();
        let shut = std::sync::Mutex::new(shut);
        (open, move || {
            let _opened = shut.lock().expect("lock").recv();
        })
    }

    /// More than what these tests do takes, less than the 10 seconds an engine
    /// gives its runners: a wait in the wrong place is over by then.
    const BEFORE_THE_LIMIT: std::time::Duration = std::time::Duration::from_secs(8);

    /// The app returns while a runner is still shutting down, and by then the TUI
    /// has given the terminal back. The command waits for the runner after that,
    /// and its result stays what the app returned. The same holds when something
    /// still holds the engine.
    #[test]
    fn a_command_waits_for_its_engines_after_the_app_returned() {
        use crate::commands::progress_app::run_with_progress;
        use crate::tui::LogSink;

        for (fails, held_elsewhere) in [(false, false), (true, false), (false, true)] {
            let (seen, order) = std::sync::mpsc::channel();
            let (open, shut) = gate();
            let (engine, _dir) = engine_with_runner("p", {
                let seen = seen.clone();
                move || {
                    shut();
                    // Time for a command that waits for nothing to return.
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    seen.send("shut down").expect("send");
                }
            });
            let _held = held_elsewhere.then(|| Arc::clone(&engine));
            let ends = EngineEnds::new();
            let out = block_on_draining(
                async {
                    ends.add(&engine);
                    let session = Arc::new(SessionSlot::new());
                    let sink = LogSink::new_direct_with(Arc::clone(&session));
                    let (trigger, _rx) = ShutdownTrigger::new();
                    let started = std::time::Instant::now();
                    let body = move |_ctx| async move {
                        drop(engine);
                        anyhow::ensure!(!fails, "the app's own error");
                        Ok(())
                    };
                    let out =
                        run_with_progress("t", sink, &session, true, false, trigger, body).await;
                    assert!(started.elapsed() < BEFORE_THE_LIMIT, "the app waited");
                    seen.send("app returned").expect("send");
                    drop(open);
                    out
                },
                &HookDrain::new(),
                &ends,
                &CommandOver::new(),
            )
            .expect("runtime");
            assert_eq!(
                order.try_iter().collect::<Vec<_>>(),
                ["app returned", "shut down"],
                "fails: {fails}, held elsewhere: {held_elsewhere}"
            );
            assert_eq!(
                out.err().map(|e| e.to_string()),
                fails.then(|| "the app's own error".to_owned())
            );
        }
    }

    /// All engines are waited for at once: each of these two shuts down only
    /// together with the other, so in turn, the first would take its whole
    /// limit. The test keeps both, so nothing but the wait ends them.
    #[test]
    fn the_engines_of_a_command_end_at_once() {
        let both = Arc::new(std::sync::Barrier::new(2));
        let (seen, ended) = std::sync::mpsc::channel();
        let engines = [(); 2].map(|()| {
            let (both, seen) = (Arc::clone(&both), seen.clone());
            engine_with_runner("p", move || {
                both.wait();
                seen.send(()).expect("send");
            })
        });
        let ends = EngineEnds::new();
        let started = std::time::Instant::now();
        block_on_draining(
            async { engines.iter().for_each(|(e, _dir)| ends.add(e)) },
            &HookDrain::new(),
            &ends,
            &CommandOver::new(),
        )
        .expect("runtime");
        assert!(started.elapsed() < BEFORE_THE_LIMIT);
        assert_eq!(ended.try_iter().count(), 2);
    }

    /// This runner shuts down only once the hook is drained, so in turn it would
    /// take its whole limit, and the hook's final write would wait for that.
    #[test]
    fn a_hook_is_drained_while_a_runner_shuts_down() {
        let (hooks, hook) = (HookDrain::new(), Arc::new(SlowFlush::default()));
        hooks.add([Arc::clone(&hook) as Arc<dyn engine::hook::Hook>]);
        let (engine, _dir) = engine_with_runner("p", move || {
            while hook.drains.load(std::sync::atomic::Ordering::SeqCst) == 0 {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });
        let (ends, over) = (EngineEnds::new(), CommandOver::new());
        let started = std::time::Instant::now();
        block_on_draining(async { ends.add(&engine) }, &hooks, &ends, &over).expect("runtime");
        assert!(started.elapsed() < BEFORE_THE_LIMIT);
    }

    /// A command that panics leaves no engine behind that has not ended.
    #[test]
    fn the_engines_of_a_command_that_panics_still_end() {
        let (seen, ended) = std::sync::mpsc::channel();
        let (engine, _dir) = engine_with_runner("p", move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            seen.send(()).expect("send");
        });
        let ends = EngineEnds::new();
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            block_on_draining(
                async {
                    ends.add(&engine);
                    drop(engine);
                    panic!("the command's own panic");
                },
                &HookDrain::new(),
                &ends,
                &CommandOver::new(),
            )
        }));
        assert!(panicked.is_err());
        assert_eq!(ended.try_iter().count(), 1);
    }

    /// No command runs, so nobody would wait: the engine ends in its drop.
    #[test]
    fn an_engine_built_outside_a_command_ends_in_its_drop() {
        let (seen, ended) = std::sync::mpsc::channel();
        let (engine, _dir) = engine_with_runner("p", move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            seen.send(()).expect("send");
        });
        let (ends, over) = (EngineEnds::new(), CommandOver::new());
        // One that is over is none that runs.
        block_on_draining(async {}, &HookDrain::new(), &ends, &over).expect("runtime");
        ends.add(&engine);
        drop(engine);
        assert_eq!(ended.try_iter().count(), 1);
    }

    /// What `wait` logs when it says what it waits for right away, and `until`
    /// is dropped once it has said something.
    fn end_notice(ends: &EngineEnds, until: std::sync::mpsc::Sender<()>) -> String {
        struct Written {
            log: Vec<u8>,
            until: Option<std::sync::mpsc::Sender<()>>,
        }
        #[derive(Clone)]
        struct Log(Arc<std::sync::Mutex<Written>>);
        impl Log {
            fn written(&self) -> std::sync::MutexGuard<'_, Written> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
            }
        }
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let mut written = self.written();
                written.log.extend_from_slice(buf);
                written.until = None;
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let log = Log(Arc::new(std::sync::Mutex::new(Written {
            log: Vec::new(),
            until: Some(until),
        })));
        let subscriber = tracing_subscriber::fmt()
            .with_writer({
                let log = log.clone();
                move || log.clone()
            })
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .finish();
        let runtime = build_runtime().expect("runtime");
        hcore::blocking::with_default(&tracing::Dispatch::new(subscriber), || {
            runtime.block_on(ends.open().wait(std::time::Duration::ZERO));
        });
        let written = log.written().log.clone();
        String::from_utf8(written).expect("utf-8")
    }

    /// One line, and it names what is waited for: the runners, each once, or
    /// that none is left and it is the rest that takes the time.
    #[test]
    fn a_command_says_what_it_waits_for() {
        let (open, shut) = gate();
        let shut = Arc::new(shut);
        let engines = ["slow", "slower", "slow"].map(|name| {
            let shut = Arc::clone(&shut);
            engine_with_runner(name, move || shut())
        });
        let (quick, _dir) = engine_with_runner("quick", || {});
        let ends = EngineEnds::new();
        let _open = ends.open();
        engines.iter().for_each(|(e, _dir)| ends.add(e));
        ends.add(&quick);
        // So that it has returned when the line is written.
        quick.ending().close_blocking();
        assert_eq!(
            end_notice(&ends, open),
            " INFO waiting for exec runners to shut down; press Ctrl-C to exit now runners=slow, slower\n"
        );

        /// Stands for a plugin's process that takes long to end.
        struct Held<F: Fn() + Send + Sync>(F);
        impl<F: Fn() + Send + Sync> Drop for Held<F> {
            fn drop(&mut self) {
                (self.0)();
            }
        }
        let (open, shut) = gate();
        let (engine, _dir) = engine_with(engine::PluginParts {
            holds: vec![Arc::new(Held(shut))],
            ..Default::default()
        });
        let ends = EngineEnds::new();
        let _open = ends.open();
        ends.add(&engine);
        assert_eq!(
            end_notice(&ends, open),
            " INFO waiting for the plugins' processes to end and the sandbox mount to be removed; press Ctrl-C to exit now\n"
        );
    }

    /// `--keep-failed-sandboxes` reaches the engine's config through the one
    /// function every command builds it with; without it, a failed target's
    /// sandbox is removed.
    #[test]
    fn keep_failed_sandboxes_reaches_the_engine_config() {
        let root = tempfile::tempdir().expect("tempdir");
        std::fs::write(root.path().join(".hephconfig"), "").expect("write .hephconfig");
        let config = |global: &super::super::GlobalOptions| {
            engine_config(root.path(), global, BadEnv::Refuse, Vec::new())
                .expect("engine config")
                .1
        };
        assert!(!config(&super::super::GlobalOptions::default()).keep_failed_sandboxes);
        let keep = super::super::GlobalOptions {
            keep_failed_sandboxes: true,
            ..Default::default()
        };
        assert!(config(&keep).keep_failed_sandboxes);
    }

    /// An empty `.hephconfig` warns "no plugins configured" for a command's
    /// engine, never for a helper engine's (completion, credential helpers),
    /// and a config that lists a plugin warns for neither. This is a unit test
    /// because a helper engine prints no tracing at all, so a test at the
    /// process boundary would pass whether or not the check holds.
    #[test]
    fn no_plugins_warns_only_for_a_command_engine() {
        let load = |text: &str| {
            let root = tempfile::tempdir().expect("tempdir");
            std::fs::write(root.path().join(".hephconfig"), text).expect("write .hephconfig");
            config_yaml::load_from_root(root.path()).expect("load .hephconfig")
        };
        let empty = load("# nothing yet\n");
        assert!(
            warns_no_plugins(&empty, BadEnv::Refuse),
            "a command's engine"
        );
        assert!(!warns_no_plugins(&empty, BadEnv::Ignore), "a helper engine");
        let listed = load("plugins:\n  - builtin: buildfile\n");
        for bad_env in [BadEnv::Refuse, BadEnv::Ignore] {
            assert!(!warns_no_plugins(&listed, bad_env), "{bad_env:?}");
        }
    }

    #[test]
    fn listed_facts_kill_switch_values() {
        use std::ffi::OsStr;
        assert!(!listed_facts_kill_switch(None), "unset");
        for off in ["", "0", "false", "FALSE", "no", "Off"] {
            assert!(!listed_facts_kill_switch(Some(OsStr::new(off))), "{off:?}");
        }
        for on in ["1", "true", "yes"] {
            assert!(listed_facts_kill_switch(Some(OsStr::new(on))), "{on:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert!(
                listed_facts_kill_switch(Some(OsStr::from_bytes(b"\xff"))),
                "non-UTF-8"
            );
        }
    }

    /// A malformed `HEPH_RESOURCE_<NAME>` fails a command but is ignored,
    /// whole, by the helper engines (completion, credential helpers); a good
    /// one applies either way.
    #[test]
    fn bad_resource_env_is_ignored_only_by_helpers() {
        use hcore::capacity::Capacity;
        let vars = |pairs: &[(&str, &str)]| -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
            pairs
                .iter()
                .map(|(k, v)| ((*k).into(), (*v).into()))
                .collect()
        };
        let global = super::super::GlobalOptions::default();
        let gpu = || hplugin::provider::PoolName::try_from("gpu".to_string()).expect("pool");
        for bad in [
            &[("HEPH_RESOURCE_GPU", "abc")][..],
            &[("HEPH_RESOURCE_1GPU", "1")],
            &[("HEPH_RESOURCE_GPU", "2"), ("HEPH_RESOURCE_CPU", "lots")],
        ] {
            let mut pools = Default::default();
            assert!(
                apply_run_overrides(&mut pools, vars(bad), &global, BadEnv::Refuse).is_err(),
                "{bad:?}"
            );
            let mut pools = Default::default();
            apply_run_overrides(&mut pools, vars(bad), &global, BadEnv::Ignore)
                .unwrap_or_else(|e| panic!("{bad:?}: {e:#}"));
            assert!(pools.is_empty(), "{bad:?}: the whole layer is dropped");
        }
        for bad_env in [BadEnv::Refuse, BadEnv::Ignore] {
            let mut pools = Default::default();
            apply_run_overrides(
                &mut pools,
                vars(&[("HEPH_RESOURCE_GPU", "2")]),
                &global,
                bad_env,
            )
            .expect("good env");
            assert_eq!(
                pools.get(&gpu()).and_then(|s| s.capacity),
                Some(Capacity::Amount(2))
            );
        }
    }

    /// Engine::new captures the ambient runtime for its request memoizers;
    /// these are plain #[test]s, so provide one. Static: handles captured
    /// from it stay valid for the life of the test process.
    fn test_rt() -> tokio::runtime::EnterGuard<'static> {
        static RT: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        RT.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("test runtime")
        })
        .enter()
    }

    fn build_engine_from_yaml(yaml: &str) -> anyhow::Result<(tempfile::TempDir, engine::Engine)> {
        let dir = tempfile::tempdir()?;
        let e = build_engine_at(dir.path(), yaml)?;
        Ok((dir, e))
    }

    /// The test builder over the workspace at `root`: its `plugins:` applied
    /// the way a run applies them, manifest plugins loaded through a store
    /// under `root`.
    fn build_engine_at(root: &std::path::Path, yaml: &str) -> anyhow::Result<engine::Engine> {
        let _rt = test_rt();
        let file: config_yaml::ConfigYaml = serde_yaml::from_str(yaml)?;
        let config = file.resolve(root)?;
        let home_dir = config.home_dir.clone();
        let mut e = engine::Engine::new(config)?;

        // `fs` is auto-registered by `Engine::new`.
        register_builtin_plugins(&mut e, &home_dir)?;
        register_builtin_factories(&mut e, &home_dir)?;
        e.register_plugins_with(&file.plugins, &test_host::load(root))?;
        Ok(e)
    }

    /// Every engine builder, the production one and each test builder, loads
    /// a manifest plugin and sees its function: none applies builtins on its
    /// own and skips the manifest entries.
    #[test]
    fn engine_builders_see_manifest_plugins() {
        let _rt = test_rt();
        let config = format!("plugins:\n{}", test_host::PLUGINS);
        type Builder = fn(&std::path::Path, &str) -> bool;
        let builders: [(&str, Builder); 4] = [
            ("production (new_engine_at)", |root, config| {
                std::fs::write(root.join(".hephconfig"), config).expect("write config");
                let (e, _trigger) = new_engine_at(
                    root,
                    &super::super::GlobalOptions::default(),
                    BadEnv::Refuse,
                    None,
                    pluginbuildfile::ShadowedChecks::default(),
                    engine::MissingBackend::Fail,
                    RefusedPlugins::Fail,
                )
                .expect("production engine");
                test_host::sees_hello(&e)
            }),
            ("bootstrap tests", |root, config| {
                test_host::sees_hello(&build_engine_at(root, config).expect("engine"))
            }),
            ("completion tests", |root, _| {
                test_host::sees_hello(&crate::commands::completion::tests::engine_with(
                    root.to_path_buf(),
                    &test_host::specs(),
                ))
            }),
            ("validate tests", |root, _| {
                let (e, _) =
                    crate::commands::validate::tests::shadow_engine(root, &test_host::specs());
                test_host::sees_hello(&e)
            }),
        ];
        for (name, build) in builders {
            let dir = tempfile::tempdir().expect("tempdir");
            test_host::write(dir.path());
            assert!(
                build(dir.path(), &config),
                "{name}: heph.fake.hello missing"
            );
        }
    }

    #[test]
    fn applies_listed_builtins() {
        let yaml = r#"
plugins:
  - builtin: buildfile
    options:
      patterns: [BUILD]
  - builtin: exec
  - builtin: bash
"#;
        let (_dir, e) = build_engine_from_yaml(yaml).expect("engine");
        assert!(e.providers_by_name.contains_key("buildfile"));
        assert!(e.drivers_by_name.contains_key("exec"));
        assert!(e.drivers_by_name.contains_key("bash"));
        assert!(e.providers_by_name.contains_key("fs"));
    }

    /// The names reserved for heph are those that its builtins claimed when
    /// plugins were first built for good, and stay those.
    #[test]
    fn builtins_claim_the_fixed_names_and_no_other() {
        use hplugin::credential::{HEPH_FILE_NAMES, HEPH_KINDS};
        // Names that a builtin has taken since. A new one goes here.
        const YIELDING: &[(&str, &str)] = &[];

        const FIXED: &str = "nothing may be added to the reserved names: a plugin that is built \
                             already may have the name, and heph would refuse it";
        assert_eq!(HEPH_FILE_NAMES, ["netrc"], "{FIXED}");
        let kinds = ["basic", "bearer", "files", "id_token"];
        assert_eq!(HEPH_KINDS, kinds, "{FIXED}");

        let yaml = "plugins: [{builtin: buildfile}, {builtin: exec}, {builtin: bash}]";
        let (_dir, e) = build_engine_from_yaml(yaml).expect("engine");
        let mut claims: Vec<(&str, &str)> = e.presenter_reservations().own_claims().collect();
        let plugins = e.plugins();
        for backend in plugins.iter().flat_map(|plugin| &plugin.cache_backends) {
            claims.extend(backend.schemes.iter().map(|s| ("scheme", s.as_str())));
            let hosts = backend.https_hosts.iter();
            claims.extend(hosts.map(|host| ("https host", host.suffix.as_str())));
        }
        let fixed = |claim: &(&str, &str)| match *claim {
            ("file name", name) => HEPH_FILE_NAMES.contains(&name),
            ("material kind", name) => HEPH_KINDS.contains(&name),
            _ => false,
        };
        claims.retain(|claim| !YIELDING.contains(claim));
        for claim @ (what, name) in &claims {
            assert!(
                fixed(claim),
                "the {what} `{name}` is new among the builtins' names. It gives way to a loaded \
                 plugin that claims it too, so what needs it has to do without it then. Put it in \
                 `YIELDING` here; {FIXED}"
            );
        }
        // None is reserved that no builtin had.
        assert_eq!(claims.len(), HEPH_FILE_NAMES.len() + HEPH_KINDS.len());
    }

    /// Every provider and driver a fully configured binary registers (before any
    /// cdylib), by the name a BUILD file or `provider_state` uses. A rename fails
    /// here. `bin-e2e`'s `plugin_dylib` pins the names of the cdylibs.
    #[test]
    fn shipped_names_match_the_name_map() {
        let yaml = r#"
plugins:
  - builtin: buildfile
  - builtin: exec
  - builtin: bash
"#;
        let (_dir, e) = build_engine_from_yaml(yaml).expect("engine");
        fn sorted<'a>(names: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
            let mut names: Vec<&str> = names.map(String::as_str).collect();
            names.sort_unstable();
            names
        }
        assert_eq!(
            sorted(e.providers_by_name.keys()),
            // No `auth`: its `heph.auth.*` functions are the plugin's, so it
            // needs no provider to carry them.
            // `plugin`: the engine's `//@heph/plugin/<plugin>` files.
            ["buildfile", "fs", "hostbin", "plugin", "query"]
        );
        assert_eq!(
            sorted(e.drivers_by_name.keys()),
            [
                "archive.create",
                "archive.extract",
                "auth.credential",
                "bash",
                // The BUILD-file check targets' drivers.
                "buildfile.format",
                "buildfile.format_check",
                "buildfile.lint_check",
                "exec",
                "fs",
                "group",
                "hostbin",
                "http_fetch",
                "nix",
                "plugin",
                "relocate",
                "scratch",
                "template",
                "textfile",
            ]
        );
    }

    #[test]
    fn fs_skip_splits_dirs_and_globs() {
        let yaml = r#"
fs:
  skip: [vendor, "./node_modules", "**/node_modules/**"]
"#;
        // Literal entries (incl. the `./` "current dir" form) resolve to absolute
        // root-relative skip dirs; glob entries become skip globs. Both are handed
        // to the fs plugin and every provider factory.
        let (dir, e) = build_engine_from_yaml(yaml).expect("engine");
        assert!(
            e.skip_dirs().contains(&dir.path().join("vendor")),
            "{:?}",
            e.skip_dirs()
        );
        // `./node_modules` normalizes to the bare root-relative `node_modules`.
        assert!(
            e.skip_dirs().contains(&dir.path().join("node_modules")),
            "{:?}",
            e.skip_dirs()
        );
        // `.git` is an always-on engine built-in, ahead of the config globs.
        assert_eq!(
            e.skip_globs(),
            vec!["**/.git/**".to_string(), "**/node_modules/**".to_string()]
        );
        assert!(e.providers_by_name.contains_key("fs"));
        assert!(e.drivers_by_name.contains_key("fs"));
    }

    #[test]
    fn unknown_builtin_errors() {
        let yaml = "plugins:\n  - builtin: nope\n";
        let err = build_engine_from_yaml(yaml).err().expect("must error");
        assert!(err.to_string().contains("nope"), "{err}");
    }

    #[test]
    fn empty_config_only_loads_builtins() {
        let (_dir, e) = build_engine_from_yaml("").expect("engine");
        assert!(!e.providers_by_name.contains_key("buildfile"));
        assert!(!e.drivers_by_name.contains_key("exec"));
        assert!(e.providers_by_name.contains_key("fs"));
        assert!(e.drivers_by_name.contains_key("fs"));
    }

    /// Build an engine + a shutdown trigger wired to the consumer state
    /// machine, but skip the SIGINT producer. Tests drive the trigger directly,
    /// so no real signal is sent.
    fn build_engine_with_trigger() -> (tempfile::TempDir, Arc<engine::Engine>, ShutdownTrigger) {
        // Of a command that never returns: nothing sets it.
        static OVER: CommandOver = CommandOver::new();
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        let engine = Arc::new(
            engine::Engine::new(engine::Config {
                parallelism: None,
                ..engine::Config::for_tests(root)
            })
            .expect("engine"),
        );
        let (trigger, rx) = ShutdownTrigger::new();
        spawn_shutdown_handler(Arc::downgrade(&engine), rx, &OVER);
        (dir, engine, trigger)
    }

    async fn await_cancelled(token: &crate::hasync::StdCancellationToken) -> bool {
        for _ in 0..100 {
            if token.is_cancelled() {
                return true;
            }
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        token.is_cancelled()
    }

    #[tokio::test]
    async fn trigger_cancels_in_flight_requests() {
        let (_dir, engine, trigger) = build_engine_with_trigger();
        let rs = engine.new_state();
        assert!(!rs.ctoken().is_cancelled());

        trigger.trigger();

        assert!(
            await_cancelled(rs.ctoken()).await,
            "trigger must propagate to in-flight request tokens"
        );
    }

    #[tokio::test]
    async fn suppression_drops_trigger_then_resumes() {
        let (_dir, engine, trigger) = build_engine_with_trigger();
        let rs = engine.new_state();
        let suppression = trigger.suppression();

        // Suppressed: trigger must be a no-op.
        suppression.set(true);
        trigger.trigger();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !rs.ctoken().is_cancelled(),
            "suppressed trigger must not cancel"
        );

        // Resumed: trigger must take effect.
        suppression.set(false);
        trigger.trigger();
        assert!(
            await_cancelled(rs.ctoken()).await,
            "trigger after resume must cancel"
        );
    }

    // Serialized: `hcore::shutdown`'s restore-closure slot is a process-global
    // static, so these must not run concurrently with each other (or with
    // `crates/core`'s own tests of the same static, which live in a separate
    // binary and can't collide with this one).
    static TERMINAL_RESTORE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// `hard_abort` restores the terminal *before* it exits, because the exit
    /// runs no destructors. Without this, a raw-mode terminal stays raw and its
    /// cursor stays hidden after the second Ctrl-C.
    ///
    /// The exit is injected so the test can observe the ordering without killing
    /// the test process.
    #[test]
    fn hard_abort_restores_terminal_before_exiting() {
        let _guard = TERMINAL_RESTORE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        let restored = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let restored_in_closure = std::sync::Arc::clone(&restored);
        hcore::shutdown::set_terminal_restore(move || {
            restored_in_closure.store(true, std::sync::atomic::Ordering::SeqCst);
        });

        let mut exit_code = None;
        hard_abort(|code| exit_code = Some(code));

        assert!(
            restored.load(std::sync::atomic::Ordering::SeqCst),
            "hard_abort must restore the terminal before exiting"
        );
        assert_eq!(exit_code, Some(130), "must exit with code 130");

        hcore::shutdown::clear_terminal_restore();
    }

    /// Set in the re-executed copies of this test binary whose exit hangs, to
    /// what they do.
    const HUNG_EXIT_CHILD: &str = "HEPH_BOOTSTRAP_HUNG_EXIT_CHILD";

    /// What a copy says once its exit hangs.
    const HANGS: &str = "the exit hangs";

    /// The last thing a copy prints, with no line break after it.
    const PRINTED: &str = "the end of the output";

    /// A copy of this test binary that runs [`hung_exit_child`] alone.
    struct HungExit(std::process::Child);

    impl HungExit {
        fn start(what: &str) -> Self {
            let exe = std::env::current_exe().expect("this test binary");
            let child = std::process::Command::new(exe)
                .args(["--exact", "commands::bootstrap::tests::hung_exit_child"])
                .args(["--nocapture", "--test-threads=1"])
                .env(HUNG_EXIT_CHILD, what)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("start the copy");
            Self(child)
        }

        /// Returns once the copy, whose log is on its stdout, says `what`, with
        /// what it says after that.
        fn wait_until_it_says(&mut self, what: &str) -> impl std::io::Read + use<> {
            use std::io::{BufRead as _, Read as _};
            let out = self.0.stdout.take().expect("piped");
            let mut out = std::io::BufReader::new(out);
            let said = out
                .by_ref()
                .lines()
                .map_while(Result::ok)
                .any(|line| line.contains(what));
            assert!(said, "the copy ended before it said {what:?}");
            out
        }

        fn signal(&self, sig: libc::c_int) {
            let pid = libc::pid_t::try_from(self.0.id()).expect("a pid");
            // SAFETY: a child of this test that nobody has waited for.
            assert_eq!(unsafe { libc::kill(pid, sig) }, 0);
        }

        /// The code it ends with, or `None` if it still runs after a while or
        /// a signal killed it.
        fn code(mut self) -> Option<i32> {
            let started = std::time::Instant::now();
            while started.elapsed() < std::time::Duration::from_secs(10) {
                if let Some(status) = self.0.try_wait().expect("wait") {
                    return status.code();
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            self.0.kill().expect("kill the copy");
            self.0.wait().expect("reap the copy");
            None
        }
    }

    /// Not a test of its own: what the copies do.
    #[test]
    fn hung_exit_child() {
        extern "C" fn hang() {
            let said = format!("\n{HANGS}\n");
            // SAFETY: a live buffer of that length; a short write fails the test.
            unsafe { libc::write(libc::STDOUT_FILENO, said.as_ptr().cast(), said.len()) };
            loop {
                // Not `park`: the thread's locals can be gone by now.
                std::thread::sleep(std::time::Duration::from_secs(60));
            }
        }
        let Some(what) = std::env::var_os(HUNG_EXIT_CHILD) else {
            return;
        };
        tracing_subscriber::fmt().init();
        // SAFETY: a function of this binary, which stays loaded.
        assert_eq!(unsafe { libc::atexit(hang) }, 0);
        let presses_twice = what == "presses twice";
        let (hooks, ends) = (HookDrain::new(), EngineEnds::new());
        // Neither ends within the time the test gives the copy.
        let (_never, shut) = gate();
        let engine = (what == "waits").then(|| engine_with_runner("stuck", shut));
        if engine.is_some() {
            hooks.add([Arc::new(Hung) as Arc<dyn engine::hook::Hook>]);
        }
        block_on_draining(
            async {
                let (trigger, rx) = ShutdownTrigger::recording(&CANCEL_REQUESTED, &COMMAND_OVER);
                spawn_shutdown_handler_with(|| None, rx, &COMMAND_OVER);
                if presses_twice {
                    trigger.trigger();
                    trigger.trigger();
                    std::future::pending::<()>().await;
                }
                spawn_sigint_producer(trigger.clone());
                cancel_on_term_and_hup(&trigger);
                if let Some((engine, _dir)) = &engine {
                    ends.add(engine);
                }
            },
            &hooks,
            &ends,
            &COMMAND_OVER,
        )
        .expect("runtime");
        // As `main` ends a command that failed, without a line break to flush
        // what it printed.
        let code = if cancel_requested() { 130 } else { 7 };
        print!("{PRINTED}");
        end_at_a_signal(code);
        std::process::exit(code.into());
    }

    /// Once the command is over, one Ctrl-C ends the wait for its engines and
    /// hooks, and the exit handlers with it. It cancels nothing, so heph exits
    /// as it was about to, not with 130, and what it printed is all there.
    #[test]
    fn one_press_ends_the_wait_for_what_the_command_left() {
        for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            let mut heph = HungExit::start("waits");
            let mut said = heph.wait_until_it_says("press Ctrl-C to exit now");
            heph.signal(sig);
            assert_eq!(heph.code(), Some(7), "signal {sig}");
            let mut rest = String::new();
            std::io::Read::read_to_string(&mut said, &mut rest).expect("the copy's stdout");
            assert!(rest.ends_with(PRINTED), "signal {sig}: {rest}");
        }
    }

    /// `exit` runs the exit handlers, and a plugin's may hang there: the second
    /// Ctrl-C has to end heph all the same.
    #[test]
    fn a_second_press_ends_heph_though_an_exit_handler_hangs() {
        assert_eq!(HungExit::start("presses twice").code(), Some(130));
    }

    /// Once the command is over, nothing reads the signals that heph caught for
    /// it. One of them ends the wait for a hung exit handler, and heph exits as
    /// it was about to. Before that, heph says that this is what Ctrl-C does.
    #[test]
    fn a_signal_ends_heph_while_an_exit_handler_hangs() {
        let notice = "press Ctrl-C to exit now";
        for (sig, once) in [
            (libc::SIGINT, notice),
            (libc::SIGTERM, HANGS),
            (libc::SIGHUP, HANGS),
        ] {
            let mut heph = HungExit::start("ends");
            heph.wait_until_it_says(once);
            heph.signal(sig);
            assert_eq!(heph.code(), Some(7), "signal {sig}");
        }
    }

    /// A non-interactive run never registers a restore closure. `hard_abort`
    /// must still exit cleanly and must not panic.
    #[test]
    fn hard_abort_is_a_plain_exit_when_nothing_was_registered() {
        let _guard = TERMINAL_RESTORE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        hcore::shutdown::clear_terminal_restore();

        let mut exit_code = None;
        hard_abort(|code| exit_code = Some(code));

        assert_eq!(exit_code, Some(130));
    }
}
