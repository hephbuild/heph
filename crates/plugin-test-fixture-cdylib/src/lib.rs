//! [`plugin_test_fixture`] as a shared library. It is a test fixture and never
//! shipped. Its behaviour is in that crate, and this one gives the components to
//! the SDK. A script that asks for a kind of component that the plugin interface
//! does not serve fails the load. [`Host`] has what the plugin may ask of heph.

mod late;

use anyhow::Context as _;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::ManagedDriver;
use hplugin::config::Options;
use plugin_sdk::{Assets, CreateCx, Plugin, PluginDef, PluginTree};
use plugin_test_fixture::{Asset, AssetFile, Fixture, FunctionCaller, HostSide};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// Counts what the plugin allocates, for `tests/seam_cost.rs` of `plugin-test-fixture`.
#[global_allocator]
static ALLOCATOR: plugin_test_fixture::cost::Counting = plugin_test_fixture::cost::Counting;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let mut options = options(&cx.options)?;
    let writes_a_runner = writes_a_runner(&mut options, &cx.state_dir)?;
    let created = plugin_test_fixture::Created {
        name: cx.name.to_string(),
        root: cx.workspace_root,
        // heph does not tell a loaded plugin where its home is.
        home: None,
        options,
    };
    let host = Host {
        functions: cx.functions,
        assets: cx.assets,
    };
    let Fixture {
        provider,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        credential_decl,
        sources,
        backends,
        hosts,
    } = plugin_test_fixture::create(created, Arc::new(host))?;
    let mut plugin = Plugin::new().credentials(credential_decl);
    if let Some(provider) = provider {
        plugin = plugin.provider(provider);
    }
    for driver in drivers.into_iter().chain(writes_a_runner) {
        plugin = plugin.driver(driver.into());
    }
    plugin = functions.into_iter().fold(plugin, Plugin::function);
    plugin = hooks.into_iter().fold(plugin, Plugin::hook);
    plugin = runners.into_iter().fold(plugin, Plugin::runner);
    plugin = presenters.into_iter().fold(plugin, Plugin::presenter);
    plugin = sources.into_iter().fold(plugin, Plugin::source);
    plugin = backends.into_iter().fold(plugin, Plugin::cache_backend);
    plugin = hosts.into_iter().fold(plugin, Plugin::adapter);
    Ok(plugin)
}

/// The options as JSON values, the form that the fixture's scripts use.
fn options(options: &Options) -> anyhow::Result<BTreeMap<String, serde_json::Value>> {
    let options = options.iter();
    let options = options.map(|(k, v)| Ok((k.clone(), serde_json::to_value(v)?)));
    let options: anyhow::Result<_> = options.collect();
    options.context("reading the options")
}

/// The driver `runner` of a real plugin, which writes a `runner.json`. It is the oci
/// plugin's if the option `docker` is set, or the devenv plugin's if `devenv` is
/// set. The option says where the driver finds its tool. `state_dir` is the plugin's own directory.
fn writes_a_runner(
    options: &mut BTreeMap<String, serde_json::Value>,
    state_dir: &Path,
) -> anyhow::Result<Option<Box<dyn ManagedDriver>>> {
    let mut text = |key: &str| {
        let option = options.remove(key);
        option.and_then(|v| v.as_str().map(ToOwned::to_owned))
    };
    if let Some(docker) = text("docker") {
        let driver = hplugin_oci::pluginoci::runner::Driver::new();
        return Ok(Some(Box::new(driver.with_docker_bin(docker))));
    }
    let Some(devenv) = text("devenv") else {
        return Ok(None);
    };
    let options = [("bin".to_owned(), serde_yaml::Value::String(devenv))].into();
    let driver = hplugin_devenv::plugindevenv::Driver::from_options(&options, state_dir)?;
    Ok(Some(Box::new(driver)))
}

/// What the plugin may ask of heph. It may keep this after its creation.
struct Host {
    functions: Arc<dyn FunctionCaller>,
    assets: Assets,
}

#[async_trait::async_trait]
impl HostSide for Host {
    fn functions(&self) -> Arc<dyn FunctionCaller> {
        self.functions.clone()
    }

    async fn asset(
        &self,
        name: &str,
        ctoken: Option<&(dyn Cancellable + Send + Sync)>,
    ) -> anyhow::Result<Asset> {
        let tree = match ctoken {
            Some(c) => self.assets.asset_cancellable(name, c).await?,
            None => self.assets.asset(name).await?,
        };
        Ok(read(&tree))
    }
}

fn read(tree: &PluginTree) -> Asset {
    let files = tree.files().map(|f| AssetFile {
        path: f.to_owned(),
        digest: tree.digest(f).map(|d| (d.sha256, d.executable)),
        content: tree.read(f),
    });
    Asset {
        root: tree.root().to_owned(),
        is_file: tree.is_file(),
        files: files.collect(),
    }
}
