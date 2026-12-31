//! `heph tool plugin check <name|dir|manifest|url>`: checks what `pack` checks
//! and lists the platforms each asset covers. Then it loads the plugin into a
//! throwaway engine, says what its connection is like, and evaluates every
//! module of a Starlark plugin.
//!
//! Unlike `pack`, it does not refuse a key this heph does not know, as a load
//! ignores it. An unknown kind of component is listed as skipped.

use std::io::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::Context as _;

use crate::commands::bootstrap;
use crate::engine::config_yaml::{self, Options, PluginIdentifier, PluginSpec};
use crate::engine::plugin_host::provider_of;
use crate::engine::plugin_manifest::{
    self, CORE_NATIVE, Manifest, ManifestBase, ManifestOrigin, Platform, skipped_entry_text,
};
use crate::engine::{
    self, ConfigYamlExt as _, Engine, FoundOrRefused, FoundPlugin, PluginConnection, PluginLoad,
    RefusedPlugin, plugin_pack, plugin_remote,
};

use super::connection::{self, ErrorRow, FAILED, RefusedRow};
use super::list::{AssetRow, HostRow, ProvidedHostRow, asset_texts};
use crate::engine::plugin_listing::ProvidedHost;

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
    /// What its manifest says it is, on one line; `null` when it says nothing.
    description: Option<String>,
    /// The keys in the manifest's `host` objects this heph does not know,
    /// `{host, key}`, sorted: they are advice, and skipped.
    skipped_host_keys: Vec<SkippedHostKey>,
    /// Each host it provides, for other plugins to run on, `{name}`.
    hosts: Vec<ProvidedHostRow>,
    /// For the text, which words them itself.
    #[serde(skip)]
    connections: Vec<PluginConnection>,
    /// For the text: what more there is to say of its hosts.
    #[serde(skip)]
    provides: Vec<ProvidedHost>,
    /// For the text: the assets as they are on this machine.
    #[serde(skip)]
    here: Vec<AssetRow>,
}

impl CheckReport {
    /// Whether heph itself evaluates modules of the plugin.
    fn has_modules(&self) -> bool {
        self.runs_on.iter().any(HostRow::is_of_buildfile)
    }
}

/// A key of a `host` object that this heph does not know.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct SkippedHostKey {
    /// The host that the object names.
    host: String,
    key: String,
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
async fn read(
    target: &str,
    load: &PluginLoad,
    root: Option<&Path>,
) -> anyhow::Result<FoundOrRefused> {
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
        && let Some(plugin) = configured(target, load, root)?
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

/// The plugin called `name` in the `plugins:` of the workspace at `root`.
/// `None` when there is none and `name` is a path; an error when it is neither.
fn configured(
    name: &str,
    load: &PluginLoad,
    root: Option<&Path>,
) -> anyhow::Result<Option<FoundOrRefused>> {
    let is_path = Path::new(name).exists();
    // Outside a workspace, only a path can be checked.
    let found = match root {
        Some(root) => config_yaml::load_from_root(root)
            .and_then(|config| load.configured(&config.plugins, root, name)),
        None => Ok(None),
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
/// `load`'s store, and no other asset. The workspace at `root`, if there is one,
/// has the plugins that go by name: `target`, and those whose hosts it runs on.
pub async fn check(
    target: &str,
    load: &PluginLoad,
    root: Option<&Path>,
) -> anyhow::Result<Checked> {
    let FoundPlugin {
        manifest: m,
        base,
        spec,
    } = match read(target, load, root).await? {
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
                    description: None,
                    skipped_host_keys: Vec::new(),
                    hosts: Vec::new(),
                    connections: Vec::new(),
                    provides: Vec::new(),
                    here: Vec::new(),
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
        description: m.shown_description(),
        skipped_host_keys: (m.skipped_host_keys().into_iter())
            .map(|(host, key)| SkippedHostKey {
                host: host.to_owned(),
                key: key.to_owned(),
            })
            .collect(),
        hosts: Vec::new(),
        connections: Vec::new(),
        provides: Vec::new(),
        here: Vec::new(),
    };
    let mut checked = Checked {
        report,
        failure: None,
    };
    if let Err(e) = load_and_evaluate(&m, spec, load, root, &mut checked).await {
        checked.failed(e);
    }
    // After the load, which downloads the start-up assets.
    checked.report.here = (load.assets_of(&m, &base).iter())
        .map(AssetRow::from)
        .collect();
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
        report.hosts = plugin.hosts.iter().map(ProvidedHostRow::new).collect();
        report.provides = plugin.hosts.clone();
        report.connections = (plugin.connections.iter())
            .map(|(_, c)| c.clone())
            .collect();
    }
}

/// The one builtin plugin with a host, which every check has.
const BUILDFILE: &str = "buildfile";

impl HostRow {
    /// Whether it runs modules, and no code of the plugin's own.
    fn is_of_buildfile(&self) -> bool {
        self.plugin.as_deref() == Some(BUILDFILE)
    }
}

/// The entries in the `plugins:` of the workspace at `root` for the plugins
/// whose hosts `m` runs on, and for those that these run on. One that is not
/// there is left to the load, which says what to add.
fn host_plugins(
    m: &Manifest,
    load: &PluginLoad,
    root: Option<&Path>,
) -> anyhow::Result<Vec<PluginSpec>> {
    let providers = |m: &Manifest| -> Vec<String> {
        let hosts = m.hosts();
        let hosts = hosts.iter().filter(|h| h.host.name != CORE_NATIVE);
        let providers = hosts.map(|h| provider_of(&h.host.name));
        let providers = providers.filter(|plugin| *plugin != BUILDFILE);
        providers.map(str::to_owned).collect()
    };
    let mut wanted = providers(m);
    // Outside a workspace there are none.
    let (false, Some(root)) = (wanted.is_empty(), root) else {
        return Ok(Vec::new());
    };
    let config = config_yaml::load_from_root(root)?;
    let mut found: Vec<FoundPlugin> = Vec::new();
    while let Some(plugin) = wanted.pop() {
        if plugin == m.name || found.iter().any(|p| p.manifest.name == plugin) {
            continue;
        }
        let configured = load.configured(&config.plugins, root, &plugin);
        match configured.with_context(|| format!("looking for the plugin {plugin:?}"))? {
            Some(Ok(plugin)) => {
                wanted.extend(providers(&plugin.manifest));
                found.push(plugin);
            }
            Some(Err(refused)) => return Err(refused.into_error()),
            None => {}
        }
    }
    Ok(found.into_iter().map(|plugin| plugin.spec).collect())
}

/// Loads `spec`, whose manifest is `m`, into an engine over an empty
/// workspace, beside the builtins, the `buildfile` plugin and the plugins whose
/// hosts it runs on, then evaluates every Starlark plugin module. `checked` gets
/// what the plugin is loaded as.
async fn load_and_evaluate(
    m: &Manifest,
    spec: PluginSpec,
    load: &PluginLoad,
    root: Option<&Path>,
    checked: &mut Checked,
) -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir().context("creating the check's workspace")?;
    let config = config_yaml::ConfigYaml::default().resolve(dir.path())?;
    let home = config.home_dir.to_path_buf();
    let mut engine = Engine::new(config)?;
    bootstrap::register_builtin_plugins(&mut engine, &home)?;
    bootstrap::register_builtin_factories(&mut engine, &home)?;
    let buildfile = PluginSpec {
        identifier: PluginIdentifier::Builtin(BUILDFILE.to_owned()),
        options: Options::new(),
        checksum: None,
        remote_cache_writes: false,
    };
    let mut specs = vec![buildfile];
    specs.extend(host_plugins(m, load, root)?);
    specs.push(spec);
    engine.leave_out_refused_plugins();
    engine.register_plugins_with(&specs, load)?;
    // A plugin is refused with that of its host, which is then at fault.
    let refused = engine.refused_plugins();
    let culprit = refused.iter().find(|p| !p.is_for_its_host());
    if let Some(refused) = culprit.or(refused.first()) {
        if refused.name != m.name {
            return Err(refused.clone().into_error());
        }
        checked.refused(refused.clone());
        return Ok(());
    }
    checked.loaded(&engine);
    // The check reads and writes no remote cache, and its workspace
    // configures none: tolerate a missing backend, as every command that
    // uses no cache does.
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

/// The text `check` prints: the plugin, the files that are the plugin itself,
/// its status with each feature that is off or that a component does without,
/// each kind this heph skips, its other assets, and that it loads. A file is as
/// `list` has it, with the other platforms that there is one for.
pub fn render_text(c: &Checked) -> Vec<String> {
    let r = &c.report;
    let label = format!("{} {}", r.name, r.version);
    let label = label.trim_end();
    let mut lines = vec![format!("plugin {label} ({})", r.manifest)];
    lines.extend(r.description.iter().map(|text| format!("  {text}")));
    if r.refused.is_some() {
        // Why is the command's error.
        lines.push(format!("  status  {}", r.status));
    }
    let [code, assets] = asset_texts(&r.here, &r.manifest);
    let file = |(asset, text): &(&AssetRow, String)| {
        let platforms = r.assets.iter().find(|a| a.name == asset.name());
        let elsewhere = platforms.and_then(|a| asset.elsewhere(&a.platforms));
        let elsewhere = elsewhere.map(|it| format!("  {it}")).unwrap_or_default();
        format!("{text}{elsewhere}")
    };
    lines.extend(code.iter().map(|a| format!("  code  {}", file(a))));
    lines.extend(r.runs_on.iter().map(|h| format!("  runs on  {}", h.line())));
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
    for host in &r.provides {
        lines.push(format!("  host  {}", host.name));
        lines.push(format!("    runs  {}", host.kinds.join(", ")));
        lines.push(format!("    accepts  {}", host.requires));
        // One that makes the components itself passes nothing on.
        if let Some(carries) = &host.carries {
            let carries = match carries.is_empty() {
                true => "nothing optional".to_owned(),
                false => carries.join(", "),
            };
            lines.push(format!("    carries  {carries}"));
        }
    }
    for key in &r.skipped_entries {
        lines.push(format!("  skipped  {}", skipped_entry_text(key)));
    }
    for SkippedHostKey { host, key } in &r.skipped_host_keys {
        lines.push(format!(
            "  skipped  {key:?}  a key of host {host:?} that this heph does not know"
        ));
    }
    lines.extend(assets.iter().map(|a| format!("  asset  {}", file(a))));
    if c.failure.is_none() {
        let modules = match r.has_modules() {
            true => ", and every module evaluates",
            false => "",
        };
        lines.push(format!("loads{modules}"));
    }
    lines
}

pub fn execute(args: &Args) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone()))?
}

async fn execute_async(args: Args) -> anyhow::Result<()> {
    let load = PluginLoad::user()?;
    let root = engine::get_root().ok();
    let checked = check(&args.target, &load, root.as_deref()).await?;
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
