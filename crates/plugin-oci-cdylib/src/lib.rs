//! The OCI plugin as a loadable library: its drivers, its runner, its
//! credential presenter and its BUILD function.
//!
//! Images themselves are declared by whatever provider the workspace already
//! uses (`BUILD` files). The one thing this plugin's own provider contributes is
//! `//@heph/oci:platform` — the builder-platform probe a `docker_build` without
//! explicit `platforms` depends on, so that platform reaches the cache key as an
//! input hash rather than as a parse-time side effect.
//!
//! One thing is read from what heph hands over: the plugin's name (its
//! manifest's), under which the platform probe target names its driver.
//! Otherwise `docker_build` and the platform probe take the `docker` binary from
//! `PATH`, the same host capability the in-process build used, and `oci.push` /
//! `oci.pull` need no host binary at all.

use hplugin_oci::pluginoci::{self, credential, exec_runner::OciRunner, platform};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let mut plugin = Plugin::new()
        .provider(Arc::new(platform::Provider::new(&cx.name)))
        // The runner this plugin *implements*, as opposed to the `oci.runner`
        // driver, which only writes the `runner.json` naming it. A container's
        // lifecycle is one no builtin expresses: a target's cwd is per-exec, and a
        // session launch argv is fixed when the runner target is built.
        .runner(Arc::new(OciRunner::new()));
    for driver in pluginoci::managed_drivers() {
        plugin = plugin.driver(driver.into());
    }
    let functions = credential::functions(&cx.name).into_iter();
    let plugin = functions.fold(plugin, Plugin::function);
    let presenters = credential::presenters().into_iter();
    Ok(presenters.fold(plugin, Plugin::presenter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::provider::{ConfigRequest, Provider as _};
    use std::path::Path;

    #[tokio::test]
    async fn its_release_manifest_is_true() {
        plugin_testkit::release_manifest::<HephPlugin>(env!("CARGO_MANIFEST_DIR"), &[])
            .expect("true");
    }

    /// Every component is there under its name, though nothing runs yet where
    /// the plugin is made.
    #[tokio::test]
    async fn every_component_is_there() {
        let home = tempfile::tempdir().expect("tempdir");
        let root = Path::new("/ws");
        let loaded = plugin_testkit::loaded("images", root, home.path(), build);
        let loaded = loaded.expect("load");
        let provider = loaded.provider.as_ref().expect("the provider");
        let provider = provider.config(ConfigRequest {}).expect("its config");
        // The plugin's own.
        assert_eq!(provider.name, "");
        let drivers: Vec<_> = loaded.drivers.iter().map(|(name, _)| &**name).collect();
        assert_eq!(
            drivers,
            [
                "image",
                "layer",
                "index",
                "docker_build",
                "pull",
                "push",
                "load",
                "tag",
                "exists",
                "builder_platform",
                "runner"
            ]
        );
        let runners: Vec<_> = loaded.runners.iter().map(|r| r.name()).collect();
        let presenters: Vec<_> = loaded.presenters.iter().map(|p| p.name()).collect();
        let functions: Vec<_> = loaded.functions.iter().map(|f| &*f.name).collect();
        assert_eq!(runners, ["oci"]);
        assert_eq!(presenters, ["docker"]);
        assert_eq!(functions, ["docker"]);
        assert!(loaded.skipped.is_empty(), "{loaded:?}");
    }
}
