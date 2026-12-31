// `allow`, not `expect`: every integration-test binary in the crate includes
// this module and uses a different subset of it. Whether an item is dead or an
// import unused varies per binary, so an `expect` would be unfulfilled in some
// of them.
#![allow(
    dead_code,
    unused_imports,
    reason = "shared test harness; each test binary uses a different subset"
)]

pub mod failure_load;

use anyhow::{Context as _, Result};
use heph::engine::{Config, Engine, PluginParts};
use heph::pluginarchive;
use heph::pluginbuildfile;
use heph::pluginexec;
use heph::pluginhttp;
use heph::pluginstatictarget;
use hplugin::credential::{CredentialPresenter, PluginCredentialDecl};
use hplugin::function::PluginFnDef;
use htestkit::WorkspaceBuilder;
use plugin_testkit::Plugin;
use std::sync::Arc;

pub use htestkit::{artifact_bytes, artifact_paths, artifact_string, root};

/// The builtin `archive` plugin, as `register_builtin_plugins` registers it.
pub fn archive_parts() -> PluginParts {
    PluginParts::default()
        .with_managed_driver(Box::new(pluginarchive::extract::Driver))
        .with_managed_driver(Box::new(pluginarchive::create::Driver))
}

/// The plugins whose presenters and BUILD functions a [`Workspace`] configures
/// beside auth's. A real workspace names these plugin entries when it presents
/// through aws, gcp, gh, kubernetes or docker. It also names them when it calls
/// `heph.aws.*`, `heph.gcp.*`, `heph.gh.*`, `heph.k8s.*`, `heph.oci.docker` or
/// `heph.azure.workload`. The harness does the same.
///
/// `oci` here is its presenter and its function only. `azure` is its function
/// only, because it has no presenter. `heph.auth.oidc("gh.actions")` and
/// `when = "ci:gh.actions"` use the identity-token provider and the CI detector
/// that `gh` declares as a plugin, not through its presenter.
pub type PresenterPlugin = (
    &'static str,
    fn() -> Vec<Arc<dyn CredentialPresenter>>,
    fn(&str) -> Vec<PluginFnDef>,
    fn() -> PluginCredentialDecl,
);

/// The presenters of a plugin that has none (`azure`).
fn no_presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    Vec::new()
}

/// Every function the `gh` cdylib exports.
fn gh_functions(plugin: &str) -> Vec<PluginFnDef> {
    let mut defs = hplugin_gh::release::functions(plugin);
    defs.extend(hplugin_gh::credential::functions(plugin));
    defs
}

pub const PRESENTER_PLUGINS: [PresenterPlugin; 6] = [
    (
        hplugin_aws::PLUGIN,
        hplugin_aws::presenters,
        hplugin_aws::functions::functions,
        PluginCredentialDecl::default,
    ),
    (
        hplugin_gcp::PLUGIN,
        hplugin_gcp::presenters,
        hplugin_gcp::functions::functions,
        PluginCredentialDecl::default,
    ),
    (
        "gh",
        hplugin_gh::credential::presenters,
        gh_functions,
        hplugin_gh::credential::credential_decl,
    ),
    (
        hplugin_k8s::PLUGIN,
        hplugin_k8s::presenters,
        hplugin_k8s::functions::functions,
        PluginCredentialDecl::default,
    ),
    (
        "oci",
        hplugin_oci::pluginoci::credential::presenters,
        hplugin_oci::pluginoci::credential::functions,
        PluginCredentialDecl::default,
    ),
    (
        hplugin_azure::PLUGIN,
        no_presenters,
        hplugin_azure::functions::functions,
        PluginCredentialDecl::default,
    ),
];

/// The parts of the builtin `http_fetch` plugin, as the binary registers them.
fn http_fetch_parts() -> PluginParts {
    PluginParts::default()
        .with_managed_driver(Box::new(pluginhttp::Driver))
        .with_presenters(pluginhttp::bearer::presenters())
        .with_functions(pluginhttp::bearer::functions(pluginhttp::DRIVER_NAME))
}

/// A [`PresenterPlugin`]'s parts, all of them over the plugin interface that
/// its library's cross, so a call does what a real workspace's does.
fn presenter_plugin_parts(
    init: &heph::engine::PluginInit,
    (name, presenters, functions, credential_decl): PresenterPlugin,
) -> Result<PluginParts> {
    // The source kinds (`aws.sso_account`, `gh.app_token`), and what
    // `heph.gh.release_asset` declares.
    let (sources, drivers) = match name {
        hplugin_aws::PLUGIN => (hplugin_aws::sources(name), Vec::new()),
        "gh" => (
            hplugin_gh::credential::sources(),
            hplugin_gh::managed_drivers(),
        ),
        _ => (Vec::new(), Vec::new()),
    };
    plugin_testkit::parts(name, &init.root, &init.home, move |_| {
        let plugin = Plugin::new().credentials(credential_decl());
        let plugin = drivers
            .into_iter()
            .fold(plugin, |plugin, driver| plugin.driver(driver.into()));
        let plugin = functions(name).into_iter().fold(plugin, Plugin::function);
        let plugin = presenters().into_iter().fold(plugin, Plugin::presenter);
        Ok(sources.into_iter().fold(plugin, Plugin::source))
    })
    .with_context(|| format!("load the {name} plugin"))
}

/// The parts of a plugin that has these functions and nothing else, over the
/// plugin interface that a library's cross: every call and what it declares is
/// encoded and decoded.
pub fn function_parts(
    init: &heph::engine::PluginInit,
    functions: Vec<PluginFnDef>,
) -> Result<PluginParts> {
    plugin_testkit::parts(&init.name, &init.root, &init.home, |_| {
        Ok(functions.into_iter().fold(Plugin::new(), Plugin::function))
    })
}

/// A fresh engine rooted at `root`, with the buildfile provider, the bash
/// driver and a single read+write remote cache at `remote_uri`. Each call gets
/// its own empty in-memory cache tier, so two calls over one root are two
/// `heph` invocations sharing the on-disk cache.
pub fn build_engine(root: &std::path::Path, remote_uri: &str) -> Arc<Engine> {
    build_engine_with_remote(root, Some(remote_uri))
}

/// [`build_engine`] with the remote optional: `None` configures no remote.
pub fn build_engine_with_remote(root: &std::path::Path, remote_uri: Option<&str>) -> Arc<Engine> {
    let mut e = Engine::new(Config {
        remote_caches: remote_uri
            .map(|uri| heph::engine::RemoteCacheDef {
                name: "shared".to_string(),
                uri: uri.to_string(),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            })
            .into_iter()
            .collect(),
        ..Config::for_tests(root)
    })
    .expect("engine");
    e.register_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
        .expect("register buildfile provider");
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .expect("register bash driver");
    Arc::new(e)
}

/// The buildfile provider at `root`, wired to the engine's function registry
/// and driver schemas as the plugin's own factory wires it: `heph.types`'
/// driver `Kwargs` and `target()`'s deferrable-field check read the schemas.
pub fn buildfile_provider(
    root: std::path::PathBuf,
    init: &heph::engine::PluginInit,
) -> Box<pluginbuildfile::Provider> {
    Box::new(
        pluginbuildfile::Provider::new(
            root,
            init.runtime.clone(),
            std::sync::Arc::clone(&init.functions),
        )
        .with_drivers(pluginbuildfile::DriverSource::engine(
            std::sync::Arc::clone(&init.drivers),
        )),
    )
}

/// A recorded failure as its record says it: the diagnostic's message, then
/// each cause on its own line. A recorded `TargetFailure` holds no error
/// chain, so this is what a test reads in place of `{:#}`.
pub fn failure_text(f: &hplugin::error::TargetFailure) -> String {
    let mut text = f.record.diagnostic.message.clone();
    for cause in &f.record.causes {
        text.push('\n');
        text.push_str(cause);
    }
    text
}

/// A recorded failure's log tail as a renderer reads it: through its
/// record's log reference.
pub fn failure_tail(f: &hplugin::error::TargetFailure) -> Option<hcore::failure_log::LogTail> {
    hcore::failure_log::read_tail(
        f.record.log.as_ref()?,
        hcore::failure_log::TAIL_LINES_CAP,
        hcore::failure_log::TAIL_MAX_BYTES,
    )
}

/// Whether a test that needs user xattrs must fail, not skip, on a
/// filesystem without them: in CI (`CI` set, as GitHub Actions does), or
/// with `HEPH_REQUIRE_XATTRS` set. Every CI runner's temp directory stores
/// them, so a skip there would hide a test that never ran.
pub fn xattrs_required() -> bool {
    std::env::var_os("CI").is_some() || std::env::var_os("HEPH_REQUIRE_XATTRS").is_some()
}

/// Release `rs` and wait for its background work (remote uploads) to drain,
/// as `heph run` does before exiting.
///
/// Takes the request by value and drops it before waiting: some background
/// work is only *submitted* when the request state drops (the post-write cache
/// trim) and holds a slot until then, so a waiter that keeps `rs` alive waits
/// on a counter that cannot reach zero. `heph run` unwinds in this order too.
pub async fn drain(rs: Arc<heph::engine::request_state::RequestState>) {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    let bg = rs.bg_pending();
    drop(rs);
    let deadline = Instant::now() + Duration::from_secs(10);
    while bg.load(Ordering::Acquire) > 0 {
        assert!(Instant::now() < deadline, "background upload never drained");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Run a target with all its outputs and return its artifact string, after
/// draining any background remote upload. Without the drain the upload could
/// still be in flight when the caller inspects the remote.
pub async fn run_drain(engine: &Arc<Engine>, addr: &str) -> String {
    let addr = heph::htaddr::parse_addr(addr).expect("parse addr");
    let rs = engine.new_state();
    let result = engine
        .clone()
        .result_addr(
            rs.clone(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .expect("run target");
    drain(rs).await;
    artifact_string(&result)
}

/// [`run_drain`], plus the `hashin` that same request keyed the target on. The
/// request computes it from its deps' results as it resolved them (a fresh
/// run's, a local hit's or a remote hit's). It is not recomputed afterwards.
pub async fn run_drain_hashin(engine: &Arc<Engine>, addr: &str) -> (String, String) {
    let addr = heph::htaddr::parse_addr(addr).expect("parse addr");
    let rs = engine.new_state();
    let result = engine
        .clone()
        .result_addr(
            rs.clone(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await
        .expect("run target");
    // Memoized on `rs` by the run itself.
    let hashin = engine
        .clone()
        .meta(rs.clone(), &addr)
        .await
        .expect("hashin of the run")
        .hashin;
    let out = artifact_string(&result);
    drop(result);
    drain(rs).await;
    (out, hashin)
}

/// `heph r <matcher>` on one event-collecting request: the batch result and
/// every event the request emitted, after the background work drained.
pub async fn run_drain_events(
    engine: &Arc<Engine>,
    m: &heph::htmatcher::Matcher,
) -> (
    anyhow::Result<heph::engine::BatchResult>,
    Vec<heph::engine::event::BuildEvent>,
) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let res = Arc::clone(engine)
        .result(
            rs.clone(),
            m,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    drain(rs).await;
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (res, events)
}

/// What a [`Workspace::with_refresh_timing_and`] adds to the usual engine.
#[derive(Debug, Default)]
pub struct Extras {
    /// The `oci.runner` driver and the `oci` exec runner, in the `oci`
    /// plugin beside its presenters.
    pub oci_runner: bool,
    /// Build sandbox paths mapped through these FUSE lower and upper roots
    /// (`Engine::set_fake_fuse_dirs`): path arithmetic only, nothing mounted.
    pub fake_fuse_dirs: Option<(std::path::PathBuf, std::path::PathBuf)>,
    /// The engine's parallelism instead of the host's CPUs: what sizes the
    /// `cpu` pool, and through it the `sandbox` pool, so a test that needs
    /// a number of targets running at once gets it on any runner.
    pub parallelism: Option<usize>,
    /// A plugin `e2e_pins` with one exec runner, [`PINNING_RUNNER`]: it runs
    /// the command here, unchanged, and keeps `pins_presented_files`'
    /// default, so heph takes it to pin the presented credential files.
    pub pinning_runner: bool,
    /// The engine's sign-in fixture as plugin `fake` (component
    /// `fake.account`), steered through this control.
    pub sign_in: Option<Arc<heph::engine::sign_in_fixture::Control>>,
    /// How heph has that fixture.
    pub sign_in_link: Link,
}

/// What is between heph and a plugin's component.
#[derive(Debug, Default, Clone, Copy)]
pub enum Link {
    /// Nothing: heph calls it.
    #[default]
    InProcess,
    /// The plugin interface that a library's components cross, to a plugin that
    /// is linked in.
    Protocol,
}

impl Extras {
    /// Whether these add nothing [`reopen`](Workspace::reopen) could not
    /// rebuild: it keeps the parallelism.
    fn is_empty(&self) -> bool {
        !self.oci_runner
            && self.fake_fuse_dirs.is_none()
            && !self.pinning_runner
            && self.sign_in.is_none()
    }
}

/// The name a `runner.json` gives to select [`Extras::pinning_runner`]'s
/// runner.
pub const PINNING_RUNNER: &str = "e2e_pinning";

/// An exec runner that changes nothing and says nothing about the presented
/// files: what a third-party runner that has not answered looks like.
struct PinningRunner;

#[async_trait::async_trait]
impl hexecrunner::registry::ExecRunner for PinningRunner {
    fn name(&self) -> &str {
        PINNING_RUNNER
    }

    async fn prepare(
        &self,
        _ctx: &hexecrunner::registry::RunnerCtx<'_>,
        rewrite: hexecrunner::SpecRewrite,
    ) -> Result<hexecrunner::SpecRewrite> {
        Ok(rewrite)
    }
}

pub struct Workspace {
    inner: htestkit::Workspace,
    /// The configuration [`reopen`](Workspace::reopen) must reproduce. `None`
    /// for a workspace whose engine it cannot rebuild.
    reopen_with: Option<ReopenConfig>,
}

/// Everything `reopen` needs to build an engine that resolves the same targets
/// from the same inputs as the one the workspace was built with.
///
/// `Config` fields like `fs_skip` decide which files a tree-walking plugin
/// sees, so they decide the declared inputs and the `hashin`. An engine without
/// them would write into the same on-disk cache under different keys. A test
/// asserting a cache hit across the two engines would then compare two
/// different targets and prove nothing.
struct ReopenConfig {
    parallelism: Option<usize>,
    fs_skip: Vec<String>,
    keep_failed_sandboxes: bool,
    remote_caches: Vec<heph::engine::RemoteCacheDef>,
    refresh_timing: Option<heph::engine::credential_refresh::Timing>,
}

impl std::ops::Deref for Workspace {
    type Target = htestkit::Workspace;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Workspace {
    pub fn new() -> Self {
        Self::with_parallelism(None)
    }

    pub fn with_parallelism(parallelism: impl Into<Option<usize>>) -> Self {
        Self::build(parallelism.into(), false, Vec::new())
    }

    /// [`new`](Self::new) under `--keep-failed-sandboxes`: a failed target's
    /// sandbox stays on disk, for a test that reads it after the failure.
    pub fn keeping_failed_sandboxes() -> Self {
        Self::build(None, true, Vec::new())
    }

    /// [`new`](Self::new) with the config file's `caches:`; [`reopen`]
    /// keeps them. An `http://` cache may talk plaintext HTTP.
    ///
    /// [`reopen`]: Self::reopen
    pub fn with_remote_caches(caches: Vec<heph::engine::RemoteCacheDef>) -> Self {
        Self::build(None, false, caches)
    }

    /// [`with_remote_caches`](Self::with_remote_caches) under `-j <parallelism>`.
    pub fn with_remote_caches_and_parallelism(
        caches: Vec<heph::engine::RemoteCacheDef>,
        parallelism: usize,
    ) -> Self {
        Self::build(Some(parallelism), false, caches)
    }

    /// [`new`](Self::new) whose refresh-ahead timers run with `timing` (a
    /// shorter floor and slice); [`reopen`](Self::reopen) keeps it.
    pub fn with_refresh_timing(timing: heph::engine::credential_refresh::Timing) -> Self {
        Self::build_with(None, false, Vec::new(), Some(timing), Extras::default())
    }

    /// [`with_refresh_timing`](Self::with_refresh_timing) plus `extras`. Such
    /// a workspace cannot be [`reopen`](Self::reopen)ed.
    pub fn with_refresh_timing_and(
        timing: heph::engine::credential_refresh::Timing,
        extras: Extras,
    ) -> Self {
        Self::build_with(None, false, Vec::new(), Some(timing), extras)
    }

    /// The usual engine plus `extras`. Such a workspace cannot be
    /// [`reopen`](Self::reopen)ed.
    pub fn with_extras(extras: Extras) -> Self {
        Self::build_with(None, false, Vec::new(), None, extras)
    }

    fn build(
        p: Option<usize>,
        keep_failed_sandboxes: bool,
        remote_caches: Vec<heph::engine::RemoteCacheDef>,
    ) -> Self {
        Self::build_with(
            p,
            keep_failed_sandboxes,
            remote_caches,
            None,
            Extras::default(),
        )
    }

    fn build_with(
        p: Option<usize>,
        keep_failed_sandboxes: bool,
        remote_caches: Vec<heph::engine::RemoteCacheDef>,
        refresh_timing: Option<heph::engine::credential_refresh::Timing>,
        extras: Extras,
    ) -> Self {
        let reopenable = extras.is_empty();
        let Extras {
            oci_runner,
            fake_fuse_dirs,
            parallelism,
            pinning_runner,
            sign_in,
            sign_in_link,
        } = extras;
        let p = p.or(parallelism);
        let builder = WorkspaceBuilder::new()
            .expect("workspace tempdir")
            .with_remote_caches(remote_caches.clone())
            .with_provider(|init| buildfile_provider(init.root.to_path_buf(), init))
            .with_managed_driver(Box::new(pluginexec::Driver::new_exec().with_host_path()))
            .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .with_plugin(pluginhttp::DRIVER_NAME, |_| Ok(http_fetch_parts()))
            .with_driver(Box::new(heph::plugintemplate::Driver))
            .with_plugin(pluginarchive::PLUGIN_NAME, |_| Ok(archive_parts()));
        let builder = PRESENTER_PLUGINS.into_iter().fold(builder, |b, plugin| {
            let name = plugin.0;
            b.with_plugin(name, move |init| {
                let mut parts = presenter_plugin_parts(init, plugin)?;
                // The runner and its driver, which the oci library has beside
                // the presenters: one plugin named `oci`. heph calls them in
                // process.
                if oci_runner && name == "oci" {
                    parts = parts.with_managed_driver(Box::new(
                        hplugin_oci::pluginoci::runner::Driver::new(),
                    ));
                    parts.runners.push(Arc::new(
                        hplugin_oci::pluginoci::exec_runner::OciRunner::new(),
                    ));
                }
                Ok(parts)
            })
        });
        let builder = if pinning_runner {
            builder.with_plugin("e2e_pins", |_| {
                let mut parts = PluginParts::default();
                parts.runners.push(Arc::new(PinningRunner));
                Ok(parts)
            })
        } else {
            builder
        };
        let builder = if let Some(control) = sign_in {
            builder.with_plugin("fake", move |init| {
                let source = heph::engine::sign_in_fixture::source(control);
                match sign_in_link {
                    Link::InProcess => Ok(PluginParts::default().with_sources(vec![source])),
                    Link::Protocol => {
                        let make = |_| Ok(Plugin::new().source(source));
                        plugin_testkit::parts("fake", &init.root, &init.home, make)
                    }
                }
            })
        } else {
            builder
        };
        let builder = if let Some((lower, upper)) = fake_fuse_dirs {
            builder.with_engine(move |e| e.set_fake_fuse_dirs(lower, upper))
        } else {
            builder
        };
        let builder = if let Some(p) = p {
            builder.with_parallelism(p)
        } else {
            builder
        };
        let builder = if keep_failed_sandboxes {
            builder.keeping_failed_sandboxes()
        } else {
            builder
        };
        let builder = if let Some(t) = refresh_timing {
            builder.with_engine(move |e| e.set_refresh_timing(t))
        } else {
            builder
        };
        Self {
            inner: builder.build().expect("build workspace"),
            reopen_with: reopenable.then_some(ReopenConfig {
                parallelism: p,
                fs_skip: Vec::new(),
                keep_failed_sandboxes,
                remote_caches,
                refresh_timing,
            }),
        }
    }

    /// A second `Engine` over this workspace's root: what the *next* `heph`
    /// invocation sees. It has the same on-disk cache and lock directory, and
    /// the same providers, drivers and input-visibility config. Its in-memory
    /// provider and driver caches are empty.
    ///
    /// Needed by any test that must observe a *changed* BUILD file. The spec a
    /// target resolves to is memoized per engine, so rewriting the BUILD file
    /// and re-running through the same engine replays the original definition
    /// and produces no new cache revision.
    ///
    /// Only workspaces built by [`new`](Workspace::new) /
    /// [`with_parallelism`](Workspace::with_parallelism) can be reopened.
    /// [`with_static`](Workspace::with_static) owns a provider instance this
    /// cannot reconstruct. A different provider set would resolve different
    /// targets into the same cache.
    pub fn reopen(&self) -> Result<Arc<Engine>> {
        self.reopen_scoped(Default::default())
    }

    /// [`reopen`](Self::reopen) with an explicit scratch lineage policy: what a
    /// second `heph` invocation sees after the branch changed.
    pub fn reopen_scoped(&self, scratch: heph::engine::ScratchOptions) -> Result<Arc<Engine>> {
        self.reopen_inner(scratch, None)
    }

    /// [`reopen`](Self::reopen) with the config file's `caches:` changed to
    /// `caches`: the next invocation after a config edit.
    pub fn reopen_with_remote_caches(
        &self,
        caches: Vec<heph::engine::RemoteCacheDef>,
    ) -> Result<Arc<Engine>> {
        self.reopen_inner(Default::default(), Some(caches))
    }

    fn reopen_inner(
        &self,
        scratch: heph::engine::ScratchOptions,
        caches: Option<Vec<heph::engine::RemoteCacheDef>>,
    ) -> Result<Arc<Engine>> {
        let cfg = self.reopen_with.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "this workspace's provider set cannot be rebuilt; reopen is unsupported"
            )
        })?;
        let root = self.inner.dir.path().to_path_buf();
        let mut engine = Engine::new(Config {
            parallelism: cfg.parallelism,
            fs_skip: cfg.fs_skip.clone(),
            keep_failed_sandboxes: cfg.keep_failed_sandboxes,
            remote_caches: caches.unwrap_or_else(|| cfg.remote_caches.clone()),
            remote_cache_allow_http: true,
            scratch,
            ..Config::for_tests(root.clone())
        })
        .context("reopen: build engine over the existing workspace root")?;
        if let Some(t) = cfg.refresh_timing {
            engine.set_refresh_timing(t);
        }
        engine
            .register_provider(move |init| buildfile_provider(root, init))
            .context("reopen: register buildfile provider")?;
        engine
            .register_managed_driver(|_| Box::new(pluginexec::Driver::new_exec().with_host_path()))
            .context("reopen: register exec driver")?;
        engine
            .register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .context("reopen: register bash driver")?;
        engine
            .register_plugin(pluginhttp::DRIVER_NAME, |_| Ok(http_fetch_parts()))
            .context("reopen: register the http_fetch plugin")?;
        engine
            .register_driver(|_| Box::new(heph::plugintemplate::Driver))
            .context("reopen: register template driver")?;
        engine
            .register_driver(|_| Box::new(heph::plugintextfile::Driver))
            .context("reopen: register textfile driver")?;
        engine
            .register_plugin(pluginarchive::PLUGIN_NAME, |_| Ok(archive_parts()))
            .context("reopen: register the archive plugin")?;
        for plugin in PRESENTER_PLUGINS {
            let name = plugin.0;
            engine
                .register_plugin(name, |init| presenter_plugin_parts(init, plugin))
                .with_context(|| format!("reopen: register the {name} plugin"))?;
        }
        let engine = Arc::new(engine);
        engine.install_exec_runner_host();
        Ok(engine)
    }

    pub fn with_static(targets: Vec<pluginstatictarget::Target>) -> Result<Self> {
        let provider = pluginstatictarget::Provider::new(targets)?;
        let ws = WorkspaceBuilder::new()?
            .with_provider(move |_| Box::new(provider))
            .with_managed_driver(Box::new(pluginexec::Driver::new_exec().with_host_path()))
            .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .build()?;
        Ok(Self {
            inner: ws,
            reopen_with: None,
        })
    }
}
