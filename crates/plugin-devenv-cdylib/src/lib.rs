//! The devenv plugin as a loadable library.
//!
//! One driver, `devenv_runner`, and nothing else: no provider (devenv targets
//! are declared in BUILD files like anything else) and no exec runner.
//!
//! The absent exec runner is the point. Agent mode — holding one `devenv shell`
//! open for a whole build and running targets inside it — is the host's builtin
//! `session` runner, which this plugin selects from the `runner.json` it emits.
//! A plugin only implements a runner when it has a lifecycle of its own to
//! manage, and devenv does not: a held shell is exactly what `session` already
//! is.

use hplugin_devenv::plugindevenv;
use plugin_sdk::{CreateCx, Plugin, PluginDef};

plugin_sdk::export!(PluginDef::new(build));

/// A bad `bin:` option fails the plugin's load, naming the option.
fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let mut plugin = Plugin::new();
    for driver in plugindevenv::managed_drivers(&cx.options, &cx.state_dir)? {
        plugin = plugin.driver(driver.into());
    }
    Ok(plugin)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_testkit::{Loaded, load, loaded_with};

    fn loaded(option: &str, value: &str) -> anyhow::Result<Loaded> {
        let home = tempfile::tempdir()?;
        let mut load = load("devenv", home.path(), home.path());
        load.options.insert(option.to_owned(), value.into());
        loaded_with(load, build)
    }

    #[tokio::test]
    async fn its_release_manifest_is_true() {
        plugin_testkit::release_manifest::<HephPlugin>(env!("CARGO_MANIFEST_DIR"), &[])
            .expect("true");
    }

    /// The one driver is there under its name, and an option that the plugin
    /// does not know fails the load by name.
    #[tokio::test]
    async fn the_driver_is_there_and_an_unknown_option_is_refused() {
        let good = loaded("bin", "/opt/devenv").expect("load");
        assert!(good.skipped.is_empty(), "{good:?}");
        let drivers: Vec<_> = good.drivers.iter().map(|(name, _)| &**name).collect();
        assert_eq!(drivers, ["runner"]);

        let bad = loaded("bni", "/opt/devenv").expect_err("no such option");
        assert!(format!("{bad:#}").contains("bni"), "{bad:#}");
    }
}
