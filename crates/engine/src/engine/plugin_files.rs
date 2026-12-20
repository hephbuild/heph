//! The engine's own `//@heph/plugin/<plugin>` packages: one target per file a
//! manifest plugin ships, `file@path=<asset>[/<relpath>]` (the address is
//! frozen; see [`hmodel::htaddr::plugin_file_addr`]).
//!
//! - **Resolved through `get` alone.** The packages list no target and are not
//!   listed themselves, so `heph query //...` never enumerates them: listing an
//!   archive asset's files would need its download.
//! - **Refused at the call, naming the path:** a path outside the plugin-path
//!   grammar, an unknown asset, an archive asset without a relpath, a relpath
//!   on a file asset. A missing file or a directory inside an archive asset
//!   fails when the consuming target is staged: the asset may not be fetched
//!   before then.
//! - **Config** holds the plugin name and the path, never an absolute path or
//!   a digest (pinned by `asset_target_config_golden`); the driver resolves the
//!   asset through the plugin's loaded manifest.
//!
//! The component is the engine's, registered under the reserved plugin name
//! `plugin` (no manifest or builtin can take it), so its driver is `plugin`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use anyhow::Context as _;
use async_trait::async_trait;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hmodel::htaddr::{PLUGIN_FILE_ARG, PLUGIN_FILE_TARGET, plugin_of_package};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse,
    targetdef::{
        Output, TargetDef,
        path::{CodegenMode, Content, Path},
    },
};
use hplugin::provider::{
    ConfigRequest as ProviderConfigRequest, ConfigResponse as ProviderConfigResponse, GetError,
    GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest, ListResponse,
    ProbeRequest, ProbeResponse, TargetSpec,
};

use crate::engine::plugin_manifest::{Manifest, PathKindError, PluginPath};

/// The reserved plugin name the engine registers this component under; its
/// driver is reachable by the same name.
pub(crate) const PLUGIN_FILES_PLUGIN: &str = "plugin";

/// Config key: the plugin whose file the target is.
pub(crate) const CONFIG_PLUGIN: &str = "plugin";
/// Config key: the plugin path, `<asset>` or `<asset>/<relpath>`.
pub(crate) const CONFIG_PATH: &str = "path";

/// Where a plugin file lands in a consumer's sandbox:
/// `__heph/plugin/<plugin>/<path>`. Sandbox-relative, so no store path
/// reaches an argv, an env or an output.
pub(crate) fn out_path(plugin: &str, path: &PluginPath) -> String {
    format!("__heph/plugin/{plugin}/{}", path.as_str())
}

/// What the engine keeps of a loaded manifest plugin to resolve its files:
/// the manifest as read at load (I21 a: the same read the hashout and the
/// staging use). The run (next) adds the pinned base, the platform and the
/// start-up tree.
#[derive(Debug)]
pub(crate) struct LoadedPlugin {
    pub manifest: Manifest,
}

/// Every loaded manifest plugin's files, by plugin name. Filled once per
/// plugin by the load; read by the provider and the driver.
#[derive(Debug, Default)]
pub(crate) struct PluginFiles {
    plugins: RwLock<HashMap<String, Arc<LoadedPlugin>>>,
}

impl PluginFiles {
    pub(crate) fn insert(&self, name: String, plugin: LoadedPlugin) {
        if let Ok(mut plugins) = self.plugins.write() {
            plugins.insert(name, Arc::new(plugin));
        }
    }

    fn get(&self, name: &str) -> Option<Arc<LoadedPlugin>> {
        self.plugins.read().ok()?.get(name).cloned()
    }

    /// `path` of `plugin`, checked against its manifest: everything that can
    /// be refused before the asset is fetched. `None` when no manifest plugin
    /// of that name is loaded.
    pub(crate) fn resolve(&self, plugin: &str, path: &str) -> Option<anyhow::Result<PluginPath>> {
        let loaded = self.get(plugin)?;
        Some(resolve_in(&loaded, plugin, path))
    }
}

fn resolve_in(loaded: &LoadedPlugin, plugin: &str, path: &str) -> anyhow::Result<PluginPath> {
    let parsed = PluginPath::parse(path)
        .map_err(|err| anyhow::anyhow!("plugin {plugin} has no file {path:?}: {err}"))?;
    let asset = loaded.manifest.assets.get(parsed.asset()).ok_or_else(|| {
        anyhow::anyhow!(
            "plugin {plugin} has no file {path:?}: it lists no asset {}",
            parsed.asset()
        )
    })?;
    // A `local` asset's kind is the filesystem's: checked once it is read.
    if let Some(kind) = asset.kind()
        && let Err(err) = parsed.check_kind(kind)
    {
        let asset = parsed.asset();
        anyhow::bail!(match err {
            PathKindError::ArchiveWithoutRelpath => format!(
                "plugin {plugin} has no file {path:?}: {asset} is an archive asset; name a file \
                 inside it, {asset}/<relpath>"
            ),
            PathKindError::RelpathOnFile => format!(
                "plugin {plugin} has no file {path:?}: {asset} is a file asset; name it {asset}"
            ),
        });
    }
    Ok(parsed)
}

/// The provider of every `@heph/plugin/<plugin>` package: `get` only.
pub(crate) struct Provider {
    files: Arc<PluginFiles>,
}

impl Provider {
    pub(crate) fn new(files: Arc<PluginFiles>) -> Self {
        Self { files }
    }
}

impl hplugin::provider::Provider for Provider {
    fn config(&self, _req: ProviderConfigRequest) -> anyhow::Result<ProviderConfigResponse> {
        Ok(ProviderConfigResponse {
            name: String::new(),
        })
    }

    fn address_args(&self) -> Vec<String> {
        vec![PLUGIN_FILE_ARG.to_owned()]
    }

    fn list<'a>(
        &'a self,
        _req: ListRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>
    {
        Box::pin(async move {
            Ok(Box::new(std::iter::empty())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListResponse>> + Send,
                >)
        })
    }

    /// Lists no package: a plugin's files are reached by address only.
    fn list_packages<'a>(
        &'a self,
        _req: ListPackagesRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    > {
        Box::pin(async move {
            Ok(Box::new(std::iter::empty())
                as Box<
                    dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send,
                >)
        })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move {
            let Some(plugin) = plugin_of_package(req.addr.package.as_str()) else {
                return Err(GetError::NotFound);
            };
            if req.addr.name != PLUGIN_FILE_TARGET {
                return Err(GetError::NotFound);
            }
            let Some(path) = req.addr.args.get(PLUGIN_FILE_ARG) else {
                return Err(GetError::Other(anyhow::anyhow!(
                    "{}: a plugin file names its path, {}@{PLUGIN_FILE_ARG}=<asset>[/<relpath>]",
                    req.addr,
                    PLUGIN_FILE_TARGET
                )));
            };
            let Some(resolved) = self.files.resolve(plugin, path) else {
                return Err(GetError::Other(anyhow::anyhow!(
                    "{}: no plugin named {plugin:?} is loaded from a manifest",
                    req.addr
                )));
            };
            let resolved = resolved.map_err(GetError::Other)?;
            Ok(GetResponse {
                meta: None,
                target_spec: TargetSpec {
                    addr: req.addr.clone(),
                    driver: PLUGIN_FILES_PLUGIN.to_owned(),
                    config: spec_config(plugin, resolved.as_str()),
                    ..Default::default()
                },
            })
        })
    }

    fn probe<'a>(
        &'a self,
        _req: ProbeRequest,
        _ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
    }
}

/// A plugin file target's config: the plugin name and the path, nothing else.
fn spec_config(plugin: &str, path: &str) -> HashMap<String, Value> {
    HashMap::from([
        (CONFIG_PLUGIN.to_owned(), Value::String(plugin.to_owned())),
        (CONFIG_PATH.to_owned(), Value::String(path.to_owned())),
    ])
}

/// The parsed def: what the run resolves again through the plugin's tree.
#[derive(Debug, serde::Serialize)]
struct PluginFileDef {
    plugin: String,
    path: String,
}

/// The driver of plugin file targets. Never cached (`TargetDef.cache` stays
/// off): a `url` asset's bytes live in the plugin store, a `local` one's in
/// place.
pub(crate) struct Driver {
    files: Arc<PluginFiles>,
}

impl Driver {
    pub(crate) fn new(files: Arc<PluginFiles>) -> Self {
        Self { files }
    }
}

fn config_str<'a>(config: &'a HashMap<String, Value>, key: &str) -> anyhow::Result<&'a str> {
    match config.get(key) {
        Some(Value::String(s)) => Ok(s),
        _ => anyhow::bail!("plugin file target: config {key:?} is not a string"),
    }
}

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: String::new(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let config = &req.target_spec.config;
        let plugin = config_str(config, CONFIG_PLUGIN)?;
        let path = config_str(config, CONFIG_PATH)?;
        let resolved = self
            .files
            .resolve(plugin, path)
            .with_context(|| format!("no plugin named {plugin:?} is loaded from a manifest"))??;
        // The def hash is the config alone (I6): the plugin-derived identity
        // is the artifact's hashout, which every consumer's key folds in.
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(b"plugin_file\0");
        h.update(plugin.as_bytes());
        h.update(b"\0");
        h.update(path.as_bytes());
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(PluginFileDef {
                    plugin: plugin.to_owned(),
                    path: path.to_owned(),
                }),
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out_path(plugin, &resolved)),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
                hash: format!("{:x}", h.digest()).into_bytes(),
                // Not in `hash` above: a declaration moves no key. The run
                // is a view, like `fs`: a url asset's fetch is awaited
                // before admission, under the store's download gate, and a
                // local asset's run reads one file. The target is synthetic,
                // so nothing declares a cost and the advertised 0 holds.
                resources: hplugin::driver::Resources::default()
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::VIEW_CPU,
                    )
                    .context("plugin file resources")?,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        let def = req.target.def::<PluginFileDef>();
        anyhow::bail!(
            "plugin {} file {:?}: plugin file targets do not run yet",
            def.plugin,
            def.path
        )
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("a plugin file has no shell")
    }
}

/// The config a [`spec_config`] writes, `key=value` sorted by key, for the
/// golden test.
#[cfg(test)]
fn shown_config(plugin: &str, path: &str) -> Vec<String> {
    let mut shown: Vec<String> = spec_config(plugin, path)
        .into_iter()
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            other => format!("{k}={other:?}"),
        })
        .collect();
    shown.sort();
    shown
}

#[cfg(test)]
mod tests;
