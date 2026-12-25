//! The OCI plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that constructs the plugin's managed
//! drivers and hands them back as ABI-stable handles. The host loads this with
//! `hplugin_stabby::load_stable::load`, which verifies ABI compatibility via
//! stabby's type reports before use.
//!
//! Images themselves are declared by whatever provider the workspace already
//! uses (`BUILD` files). The one thing this plugin's own provider contributes is
//! `//@heph/oci:platform` — the builder-platform probe a `docker_build` without
//! explicit `platforms` depends on, so that platform reaches the cache key as an
//! input hash rather than as a parse-time side effect. No hooks. It also
//! exports its credential presenter, `oci.docker`, which the host registers
//! exactly as a builtin's, and its one BUILD function, `heph.oci.docker`.
//!
//! Two things are read from [`CreateConfig`]: the plugin's `name` (its
//! manifest's), under which the platform probe target names its driver, and the
//! resolved heph `home`, which the `oci.runner` driver mounts into its
//! container. Otherwise `docker_build` and the platform probe take the `docker`
//! binary from `PATH`, the same host capability the in-process build used, and
//! `oci.push` / `oci.pull` need no host binary at all.

use hplugin_oci::pluginoci;
use plugin_sdk::stabby::abi::{DynFunctionRegistry, NamedRunner, PluginComponents};
use plugin_sdk::stabby::{
    CreateConfig, create_entry, make_dyn_plugin_provider, make_dyn_runner, make_plugin_functions,
    named_boxed_managed_driver, named_presenters,
};
use std::sync::Arc;

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. `cfg` is the encoded
/// create config; this plugin reads its `name` and the resolved heph `home` out
/// of it. The plugin's function calls no other plugin's, so the engine's
/// function registry goes unused.
///
/// Nothing here aborts: the log sink is not installed yet, so an abort would
/// kill the host with a bare `SIGABRT` and no message. A `home` that is not
/// usable fails only `oci.runner`, the one driver that needs it — at run, with
/// the reason.
#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    _functions: DynFunctionRegistry,
) -> PluginComponents {
    create_entry(&cfg, build)
}

// What the host entries buy here: the log sink carries these drivers'
// diagnostics (an unpinned `oci_pull` tag, a log file that would not open), the
// log filter drops reqwest/hyper's chatter under every pull before it is
// forwarded, and the supervisor tracks every `docker buildx` this plugin spawns.
// A detached `buildx` is exactly the child that must not survive a hard kill of
// the host: it keeps writing into a sandbox the cleaner is deleting.
plugin_sdk::export_host_entries!();

hallocator::install!();

fn build(cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    // The plugin's name, from its manifest.
    let plugin = cfg.name;
    // The host's resolved heph home, or why it is not usable.
    let home = pluginoci::runner::home_from_host(&cfg.home.to_string_lossy());

    // Each driver is exported under the local name its `config()` reports.
    let mut drivers = stabby::vec::Vec::new();
    for driver in pluginoci::managed_drivers(home) {
        drivers.push(named_boxed_managed_driver(&plugin, driver)?);
    }

    let provider: Arc<dyn hplugin::provider::Provider> =
        Arc::new(pluginoci::platform::Provider::new(&plugin));

    // The runner this plugin *implements*, as opposed to the `oci_runner`
    // driver above, which only writes the `runner.json` naming it. Registered
    // by the host beside `local`/`wrap`/`session`: a container's lifecycle is
    // one no builtin expresses, since a target's cwd is per-exec and a session
    // launch argv is fixed when the runner target is built.
    let mut runners = stabby::vec::Vec::new();
    runners.push(NamedRunner {
        name: pluginoci::exec_runner::RUNNER_NAME.into(),
        runner: make_dyn_runner(Arc::new(pluginoci::exec_runner::OciRunner::new())),
    });

    // `heph.oci.docker`: the presentation naming the presenter below.
    let (functions, function_handle) =
        make_plugin_functions(&plugin, pluginoci::credential::functions(&plugin))?;

    Ok(PluginComponents {
        provider: stabby::option::Option::Some(make_dyn_plugin_provider(&plugin, provider)),
        drivers,
        runners,
        // `oci.docker`: a registry credential as a docker config (D7).
        presenters: named_presenters(pluginoci::credential::presenters()),
        functions,
        function_handle: function_handle.into(),
        ..PluginComponents::empty()
    })
}
