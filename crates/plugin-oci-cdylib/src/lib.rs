//! The OCI plugin as a loadable library: its drivers, its runner, its
//! credential presenter and its BUILD function.
//!
//! The workspace's own provider declares the images (`BUILD` files). This
//! plugin's provider adds only `//@heph/oci:platform`, which finds the platform
//! of the builder. A `docker_build` without explicit `platforms` depends on it,
//! so that the platform reaches the cache key as an input hash.
//!
//! The plugin reads two things from what heph gives it: the plugin's name (its
//! manifest's), under which the platform target names its driver, and the
//! plugin's own directory. The runner writes small files there, to see whether a
//! container has the files of this machine.
//! `docker_build` and the platform target take the `docker` binary from `PATH`.
//! `oci.push` and `oci.pull` need no host binary.

use hplugin_oci::pluginoci::{self, credential, exec_runner::OciRunner, platform};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let mut plugin = Plugin::new()
        .provider(Arc::new(platform::Provider::new(&cx.name)))
        // The exec runner itself. The `oci.runner` driver only writes the
        // `runner.json` that names it. No builtin runner fits a container: a
        // target's cwd differs per exec, and the launch argv of a `session` is
        // fixed when the runner target is built.
        .runner(Arc::new(OciRunner::new(&cx.state_dir)));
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
        assert!(loaded.off.is_empty(), "{loaded:?}");
    }
}
