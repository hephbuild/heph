//! `heph tool plugin check <name|dir|manifest|url>`: everything `pack` checks
//! (except that a key this heph does not know is not refused, as a load
//! ignores it; a kind of component is listed as skipped), the platforms each
//! asset covers, then the plugin loaded into a throwaway engine, what its
//! connection is like, and every module of a Starlark plugin evaluated.

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;

use crate::commands::bootstrap;
use crate::engine::config_yaml::{self, Options, PluginIdentifier, PluginSpec};
use crate::engine::plugin_manifest::{
    self, Manifest, ManifestBase, ManifestOrigin, Platform, skipped_entry_text,
};
use crate::engine::{
    self, ConfigYamlExt as _, Engine, FoundOrRefused, FoundPlugin, PluginConnection, PluginLoad,
    RefusedPlugin, plugin_pack, plugin_remote,
};

use super::connection::{self, ErrorRow, FAILED, RefusedRow};
use super::list::HostRow;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// A plugin of `plugins:` by name, a plugin's directory, its manifest, or
    /// a published manifest's url
    #[arg(value_name = "NAME|DIR|MANIFEST|URL")]
    pub target: String,
    #[command(flatten)]
    pub out: output::JsonArgs<CheckReport>,
}

/// `heph tool plugin check --json`: what the manifest declares and whether
/// the plugin loads and evaluates on this heph.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct CheckReport {
    /// The plugin's name.
    name: String,
    /// The plugin's version; empty when a manifest from before heph's plugin
    /// protocol has none.
    version: String,
    /// The manifest checked: its path, or its url without userinfo or query.
    manifest: String,
    /// A url manifest's checksum, `sha256:<hex>`; `null` for a path, and for a
    /// manifest from before heph's plugin protocol.
    checksum: Option<String>,
    /// The manifest's `entries` keys this heph does not know, sorted: it
    /// skips those components, and `pack` refuses them.
    skipped_entries: Vec<String>,
    /// Each asset by name, `{name, startup, platforms}`.
    assets: Vec<CheckAsset>,
    /// Publisher warnings (plain `http`).
    warnings: Vec<String>,
    /// The first failure loading or evaluating the plugin, `{at, module,
    /// message}`; `null` when it loads and every module evaluates.
    error: Option<ErrorRow>,
    /// `ok`; `partial` when a feature is off between it and this heph, as its
    /// host's `features` says; `refused` as `refused` says, and `failed` as
    /// `error` says, when it does not load. An open set.
    status: &'static str,
    /// Why this heph refuses it, `{reason, feature, upgrade, message}`; `null`
    /// for a plugin that loads, or that fails for another reason.
    refused: Option<RefusedRow>,
    /// Each host its entries run on, sorted by name, `{name, requires, kinds,
    /// protocol, features}`; empty when it does not load.
    runs_on: Vec<HostRow>,
    /// The full name of each host it provides, for other plugins to run on.
    hosts: Vec<String>,
    /// For the text, which words them itself.
    #[serde(skip)]
    connections: Vec<PluginConnection>,
}

/// One asset and the platforms it covers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct CheckAsset {
    name: String,
    /// Named by `entries` and fetched at load; lazy otherwise.
    startup: bool,
    /// Each variant's platform, `linux/amd64`, in platform order; `all` for
    /// a variant serving every platform.
    platforms: Vec<String>,
}

/// What `check` found: the report, and the failure it carries as an error.
#[derive(Debug)]
pub struct Checked {
    pub report: CheckReport,
    pub failure: Option<anyhow::Error>,
}

/// The plugin `target` names, with its manifest read.
async fn read(target: &str, load: &PluginLoad) -> anyhow::Result<FoundOrRefused> {
    let spec = |identifier, checksum| PluginSpec {
        identifier,
        options: Options::new(),
        checksum,
        remote_cache_writes: false,
    };
    if target.starts_with("https://") || target.starts_with("http://") {
        let base = ManifestBase::Url(target.to_owned());
        return match plugin_remote::fetch_manifest(target).await {
            Ok(fetched) => Ok(Ok(FoundPlugin {
                manifest: fetched.manifest,
                base,
                spec: spec(
                    PluginIdentifier::Url(target.to_owned()),
                    Some(fetched.checksum),
                ),
            })),
            Err(e) => refused_or(e, &base),
        };
    }
    if engine::validate_plugin_name(target).is_ok()
        && let Some(plugin) = configured(target, load)?
    {
        return Ok(plugin);
    }
    let path = plugin_pack::find_manifest(Path::new(target))?;
    let path =
        std::path::absolute(&path).with_context(|| format!("resolving {}", path.display()))?;
    let src = path.display().to_string();
    let bytes = std::fs::read(&path).with_context(|| format!("reading plugin manifest {src}"))?;
    let base = ManifestBase::Path(path);
    match plugin_manifest::parse_manifest_bytes(&bytes, &src, ManifestOrigin::Path) {
        Ok(manifest) => Ok(Ok(FoundPlugin {
            manifest,
            base,
            spec: spec(PluginIdentifier::Path(src), None),
        })),
        Err(e) => refused_or(e.into(), &base),
    }
}

/// The plugin called `name` in this workspace's `plugins:`. `None` when there
/// is none and `name` is a path; an error when it is neither.
fn configured(name: &str, load: &PluginLoad) -> anyhow::Result<Option<FoundOrRefused>> {
    let is_path = Path::new(name).exists();
    // Outside a workspace, only a path can be checked.
    let found = match engine::get_root() {
        Ok(root) => config_yaml::load_from_root(&root)
            .and_then(|config| load.configured(&config.plugins, &root, name)),
        Err(_) => Ok(None),
    };
    match found {
        Ok(Some(plugin)) => Ok(Some(plugin)),
        Ok(None) if is_path => Ok(None),
        Ok(None) => anyhow::bail!(
            "no plugin with a manifest is called {name:?} in `plugins:`, and there is no file or \
             directory {name:?} here. `heph tool plugin list` has the plugins of this workspace"
        ),
        Err(why) if is_path => {
            tracing::warn!(
                error = %format_args!("{why:#}"),
                "checking the path {name:?}: cannot tell whether `plugins:` has a plugin of that name"
            );
            Ok(None)
        }
        Err(why) => Err(why.context(format!("looking for the plugin {name:?} in `plugins:`"))),
    }
}

/// `error` as the refusal of the plugin whose manifest is at `base`, if it is
/// from before the plugin protocol.
fn refused_or(error: anyhow::Error, base: &ManifestBase) -> anyhow::Result<FoundOrRefused> {
    let refused = (error.downcast_ref()).and_then(|e| RefusedPlugin::of_manifest(e, base));
    match refused {
        Some(refused) => Ok(Err(Box::new(refused))),
        None => Err(error),
    }
}

/// The platforms each asset covers.
fn assets(m: &Manifest) -> Vec<CheckAsset> {
    let startup = m.startup_assets();
    m.assets
        .iter()
        .map(|(name, asset)| CheckAsset {
            name: name.clone(),
            startup: startup.contains(name.as_str()),
            platforms: asset
                .variants()
                .map(|v| {
                    v.platform
                        .as_ref()
                        .map_or_else(|| "all".to_owned(), Platform::to_string)
                })
                .collect(),
        })
        .collect()
}

/// Checks the plugin `target` names. A manifest that does not parse or
/// publish is an error; a plugin that does not load or evaluate is in the
/// report, and in [`Checked::failure`]. Start-up assets are fetched into
/// `load`'s store, and no other asset.
pub async fn check(target: &str, load: &PluginLoad) -> anyhow::Result<Checked> {
    let FoundPlugin {
        manifest: m,
        base,
        spec,
    } = match read(target, load).await? {
        Ok(found) => found,
        Err(refused) => {
            let mut checked = Checked {
                report: CheckReport {
                    name: refused.name.clone(),
                    version: refused.version.clone().unwrap_or_default(),
                    manifest: refused.manifest(),
                    checksum: None,
                    skipped_entries: Vec::new(),
                    assets: Vec::new(),
                    warnings: Vec::new(),
                    error: None,
                    status: FAILED,
                    refused: None,
                    runs_on: Vec::new(),
                    hosts: Vec::new(),
                    connections: Vec::new(),
                },
                failure: None,
            };
            checked.refused(*refused);
            return Ok(checked);
        }
    };
    let warnings = m
        .check_publishable(Some(&base))?
        .into_iter()
        .map(|w| w.to_string())
        .collect();
    let report = CheckReport {
        name: m.name.clone(),
        version: m.version.clone(),
        manifest: match &base {
            ManifestBase::Url(url) => hcore::redact::redact_url(url).into_owned(),
            ManifestBase::Path(_) => m.src.clone(),
        },
        checksum: spec.checksum.clone(),
        skipped_entries: m.skipped_entries.clone(),
        assets: assets(&m),
        warnings,
        error: None,
        status: FAILED,
        refused: None,
        runs_on: Vec::new(),
        hosts: Vec::new(),
        connections: Vec::new(),
    };
    let mut checked = Checked {
        report,
        failure: None,
    };
    if let Err(e) = load_and_evaluate(spec, load, &mut checked).await {
        checked.failed(e);
    }
    Ok(checked)
}

impl Checked {
    fn failed(&mut self, e: anyhow::Error) {
        self.report.error = Some(ErrorRow::new(&e, format!("{e:#}")));
        self.failure = Some(e);
    }

    fn refused(&mut self, plugin: RefusedPlugin) {
        self.report.status = connection::REFUSED;
        self.report.refused = Some(RefusedRow::from(&plugin));
        self.failed(plugin.into_error());
    }

    /// The plugin is loaded into `engine`.
    fn loaded(&mut self, engine: &Engine) {
        let report = &mut self.report;
        let Some(plugin) = (engine.plugins().into_iter()).find(|p| p.name == report.name) else {
            return;
        };
        report.status = connection::status(plugin);
        let manifest = engine.manifest_plugin_info(&plugin.name);
        report.runs_on = (manifest.iter().flat_map(|m| &m.hosts))
            .map(|h| HostRow::new(h, connection::on_host(plugin, &h.name)))
            .collect();
        report.hosts = plugin.hosts.clone();
        report.connections = (plugin.connections.iter())
            .map(|(_, c)| c.clone())
            .collect();
    }
}

/// Loads `spec` into an engine over an empty workspace, beside the builtins
/// and the `buildfile` plugin, then evaluates every Starlark plugin module.
/// `checked` gets what the plugin is loaded as.
async fn load_and_evaluate(
    spec: PluginSpec,
    load: &PluginLoad,
    checked: &mut Checked,
) -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir().context("creating the check's workspace")?;
    let root = dir.path().to_path_buf();
    let config = config_yaml::ConfigYaml::default().resolve(&root)?;
    let home = config.home_dir.to_path_buf();
    let mut engine = Engine::new(config)?;
    bootstrap::register_builtin_plugins(&mut engine, &home)?;
    bootstrap::register_builtin_factories(&mut engine, &home)?;
    let buildfile = PluginSpec {
        identifier: PluginIdentifier::Builtin("buildfile".to_owned()),
        options: Options::new(),
        checksum: None,
        remote_cache_writes: false,
    };
    engine.leave_out_refused_plugins();
    engine.register_plugins_with(&[buildfile, spec], load)?;
    if let Some(refused) = engine.refused_plugins().first() {
        checked.refused(refused.clone());
        return Ok(());
    }
    checked.loaded(&engine);
    // The check reads and writes no remote cache, and its workspace
    // configures none: tolerate a missing backend as every command that
    // uses no cache does (D23).
    engine
        .finish_remote_caches(crate::engine::MissingBackend::Skip)
        .context("building the check's remote caches")?;
    let engine = Arc::new(engine);
    let registry = engine.function_registry();
    let schemas: hplugin::driver::DriverSchemas = engine
        .driver_names()
        .into_iter()
        .filter_map(|name| Some((name.clone(), engine.driver_schema(&name)?)))
        .collect();
    let errors = tokio::task::spawn_blocking(move || {
        crate::pluginbuildfile::scripted::evaluate_plugins(&registry, &schemas, Arc::new(|| false))
    })
    .await
    .map_err(|e| anyhow::anyhow!("evaluating the plugin's modules: {e}"))?;
    match errors.into_iter().next() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The text `check` prints: the plugin, its status with each feature that is
/// off or that a component does without, each kind this heph skips, each
/// asset with its platforms, warnings, and whether every module evaluated.
pub fn render_text(c: &Checked) -> Vec<String> {
    let r = &c.report;
    let label = format!("{} {}", r.name, r.version);
    let label = label.trim_end();
    let mut lines = vec![format!("plugin {label} ({})", r.manifest)];
    if r.refused.is_some() {
        // Why is the command's error.
        lines.push(format!("  status  {}", r.status));
    }
    for c in &r.connections {
        let protocol = connection::protocol_text(c);
        lines.push(format!("  status  {}, {protocol}", connection::state(c)));
        for line in connection::off_text(c, label) {
            lines.push(format!("  off  {line}"));
        }
        for n in &c.not_implemented {
            lines.push(format!(
                "  not implemented  {}  {}: {}",
                n.feature.name,
                n.components.join(", "),
                n.feature.effect
            ));
        }
    }
    for key in &r.skipped_entries {
        lines.push(format!("  skipped  {}", skipped_entry_text(key)));
    }
    for a in &r.assets {
        let when = if a.startup { "start-up" } else { "lazy" };
        lines.push(format!(
            "  asset  {}  {when}  {}",
            a.name,
            a.platforms.join(", ")
        ));
    }
    if c.failure.is_none() {
        lines.push("loads, and every module evaluates".to_owned());
    }
    lines
}

pub fn execute(args: &Args) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone()))?
}

async fn execute_async(args: Args) -> anyhow::Result<()> {
    let load = PluginLoad::user()?;
    let checked = check(&args.target, &load).await?;
    {
        let mut err = std::io::stderr().lock();
        for w in &checked.report.warnings {
            writeln!(err, "{w}").context("writing check's warnings")?;
        }
    }
    if args.out.enabled() {
        args.out.record(&checked.report, &output::never_cancelled)?;
    } else {
        let mut out = std::io::stdout().lock();
        for line in render_text(&checked) {
            writeln!(out, "{line}").context("writing check's report")?;
        }
    }
    match checked.failure {
        Some(e) => Err(e),
        None => Ok(()),
    }
}
