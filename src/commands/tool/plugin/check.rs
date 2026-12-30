//! `heph tool plugin check <dir|manifest|url>`: everything `pack` checks
//! (except that a key this heph does not know is not refused, as a load
//! ignores it; a kind of component is listed as skipped), the platforms each
//! asset covers, then the plugin loaded into a throwaway engine and every
//! module of a Starlark plugin evaluated.

use std::io::Write as _;
use std::sync::Arc;

use anyhow::Context as _;

use crate::commands::bootstrap;
use crate::engine::config_yaml::{self, Options, PluginIdentifier, PluginSpec};
use crate::engine::plugin_manifest::{
    self, Manifest, ManifestBase, ManifestOrigin, Platform, skipped_entry_text,
};
use crate::engine::{ConfigYamlExt as _, Engine, PluginLoad, plugin_pack, plugin_remote};
use crate::pluginbuildfile::scripted::PluginEvalFailed;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The plugin's directory, its manifest, or a published manifest's url
    #[arg(value_name = "DIR|MANIFEST|URL")]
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
    /// The plugin's version.
    version: String,
    /// The manifest checked: its path, or its url without userinfo or query.
    manifest: String,
    /// A url manifest's checksum, `sha256:<hex>`; `null` for a path.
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
    error: Option<CheckError>,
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

/// Why the plugin did not load or evaluate.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct CheckError {
    /// The failing statement, `@<name>/<relpath>:<line>`, when the error has
    /// one.
    at: Option<String>,
    /// The module that failed, `@<name>/<relpath>`, for an evaluation error.
    module: Option<String>,
    /// The whole message.
    message: String,
}

/// What `check` found: the report, and the failure it carries as an error.
#[derive(Debug)]
pub struct Checked {
    pub report: CheckReport,
    pub failure: Option<anyhow::Error>,
}

/// The manifest `target` names, with the base its relative urls resolve
/// against and the `.hephconfig` entry that loads it.
async fn read(target: &str) -> anyhow::Result<(Manifest, ManifestBase, PluginSpec)> {
    if target.starts_with("https://") || target.starts_with("http://") {
        let fetched = plugin_remote::fetch_manifest(target).await?;
        let spec = PluginSpec {
            identifier: PluginIdentifier::Url(target.to_owned()),
            options: Options::new(),
            checksum: Some(fetched.checksum),
            remote_cache_writes: false,
        };
        return Ok((fetched.manifest, ManifestBase::Url(target.to_owned()), spec));
    }
    let path = plugin_pack::find_manifest(std::path::Path::new(target))?;
    let path =
        std::path::absolute(&path).with_context(|| format!("resolving {}", path.display()))?;
    let src = path.display().to_string();
    let bytes = std::fs::read(&path).with_context(|| format!("reading plugin manifest {src}"))?;
    let m = plugin_manifest::parse_manifest_bytes(&bytes, &src, ManifestOrigin::Path)?;
    let spec = PluginSpec {
        identifier: PluginIdentifier::Path(src),
        options: Options::new(),
        checksum: None,
        remote_cache_writes: false,
    };
    Ok((m, ManifestBase::Path(path), spec))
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
    let (m, base, spec) = read(target).await?;
    let warnings = m
        .check_publishable(Some(&base))?
        .into_iter()
        .map(|w| w.to_string())
        .collect();
    let checksum = spec.checksum.clone();
    let mut report = CheckReport {
        name: m.name.clone(),
        version: m.version.clone(),
        manifest: match &base {
            ManifestBase::Url(url) => hcore::redact::redact_url(url).into_owned(),
            ManifestBase::Path(_) => m.src.clone(),
        },
        checksum,
        skipped_entries: m.skipped_entries.clone(),
        assets: assets(&m),
        warnings,
        error: None,
    };
    let failure = match load_and_evaluate(spec, load).await {
        Ok(()) => None,
        Err(e) => {
            // Under a memoizer's nesting, which `chain()` does not see into.
            let typed = hcore::hmemoizer::downcast_chain_ref::<PluginEvalFailed>(&e);
            report.error = Some(CheckError {
                at: typed.and_then(|t| t.at().map(str::to_owned)),
                module: typed.and_then(|t| t.module().map(str::to_owned)),
                message: format!("{e:#}"),
            });
            Some(e)
        }
    };
    Ok(Checked { report, failure })
}

/// Loads `spec` into an engine over an empty workspace, beside the builtins
/// and the `buildfile` plugin, then evaluates every Starlark plugin module.
async fn load_and_evaluate(spec: PluginSpec, load: &PluginLoad) -> anyhow::Result<()> {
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
    engine.register_plugins_with(&[buildfile, spec], load)?;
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

/// The text `check` prints: the plugin, each kind this heph skips, each
/// asset with its platforms, warnings, and whether every module evaluated.
pub fn render_text(c: &Checked) -> Vec<String> {
    let r = &c.report;
    let mut lines = vec![format!("plugin {} {} ({})", r.name, r.version, r.manifest)];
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
