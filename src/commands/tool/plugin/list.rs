//! `heph tool plugin list`: every registered plugin, its components by full
//! name, and for a manifest plugin its version, the hosts it runs on and its
//! assets.

use crate::tui::session::SessionSlot;
use anyhow::Context;
use std::io::Write;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::plugin_listing::{AssetInfo, HostInfo, ManifestPluginInfo};
use crate::engine::plugin_manifest::skipped_entry_text;
use crate::engine::{CacheBackendInfo, Engine, PluginInfo};
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    #[command(flatten)]
    pub out: output::JsonArgs<PluginRow<'static>>,
}

/// One registered plugin in `heph tool plugin list --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct PluginRow<'a> {
    /// The plugin's name.
    name: &'a str,
    /// Where it came from: `builtin plugin "fs"`, or a manifest plugin's
    /// name, version and manifest.
    source: &'a str,
    /// The full name of its provider; `null` when it has none.
    provider: Option<&'a str>,
    /// The full name of each driver it contributed.
    drivers: &'a [String],
    /// Each function it contributed, as called from a BUILD file: `heph.<plugin>.<fn>`.
    functions: &'a [String],
    /// The full name of each runner it contributed.
    runners: &'a [String],
    /// How many hooks it registered.
    hooks: usize,
    /// Each remote cache backend it contributed, with the URI schemes it
    /// serves: a cache whose URI has one of them needs this plugin.
    cache_backends: Vec<CacheBackendRow<'a>>,
    /// The full name of each credential presenter it contributed.
    presenters: &'a [String],
    /// The full name of each credential source it contributed.
    sources: &'a [String],
    /// The full name of each host it provides, for other plugins to run on.
    hosts: &'a [String],
    /// A manifest plugin's own version; `null` for a builtin.
    version: Option<String>,
    /// Each host its entries run on, sorted by name, `{name, requires,
    /// kinds}`; empty for a builtin.
    runs_on: Vec<HostRow>,
    /// The `entries` keys of its manifest this heph does not know, sorted:
    /// those components are not loaded. Empty for a builtin.
    skipped_entries: Vec<String>,
    /// Where `.hephconfig` pins its manifest: a url without userinfo or
    /// query, or a path relative to the workspace root; `null` for a builtin.
    manifest: Option<String>,
    /// Each asset by name, `{name, startup, fetched, url, platform}`; empty
    /// for a builtin.
    assets: Vec<AssetRow>,
    /// Whether its assets are `local`: used in place and live.
    local: bool,
}

/// One remote cache backend in [`PluginRow::cache_backends`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct CacheBackendRow<'a> {
    /// The backend's full name.
    name: &'a str,
    /// The URI schemes it serves, without `://` (`objstore`, `mem`).
    schemes: &'a [String],
    /// The `https://` hosts it claims: a cache on one is refused when the
    /// engine starts, naming the URI on one of its schemes.
    https_hosts: Vec<HttpsHostRow<'a>>,
}

/// One `https://` host suffix in [`CacheBackendRow::https_hosts`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct HttpsHostRow<'a> {
    /// The host suffix, matched on a label boundary (`example.com`).
    suffix: &'a str,
    /// The patterns of the hosts under the suffix it claims, over the whole
    /// host: `*` is a run within one label, `**` any run, `{name}` a
    /// non-empty one. Any other host under the suffix is a plain HTTP cache.
    hosts: &'a [String],
}

impl<'a> From<&'a CacheBackendInfo> for CacheBackendRow<'a> {
    fn from(b: &'a CacheBackendInfo) -> Self {
        Self {
            name: &b.name,
            schemes: &b.schemes,
            https_hosts: b
                .https_hosts
                .iter()
                .map(|h| HttpsHostRow {
                    suffix: &h.suffix,
                    hosts: &h.hosts,
                })
                .collect(),
        }
    }
}

/// A host a manifest plugin runs on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct HostRow {
    /// The host's name, `<plugin>.<local>`; readers key on it.
    name: String,
    /// What the plugin needs from the host, in the host's own format.
    requires: serde_json::Value,
    /// The `entries` kinds the host runs, sorted by name.
    kinds: Vec<String>,
}

/// One asset of a manifest plugin, on this platform.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct AssetRow {
    name: String,
    /// Named by `entries` and fetched at load; lazy otherwise.
    startup: bool,
    /// Whether it is in the plugin store; `null` for a `local` asset.
    fetched: Option<bool>,
    /// The resolved url without userinfo or query; `null` for a `local`
    /// asset.
    url: Option<String>,
    /// The selected variant's platform, `linux/amd64`; `null` for a
    /// platform-less one.
    platform: Option<String>,
    /// This platform, when the asset has no file for it. For the text.
    #[serde(skip)]
    no_file_for: Option<String>,
    /// The path of a `local` asset. For the text.
    #[serde(skip)]
    local_path: Option<String>,
}

impl From<&HostInfo> for HostRow {
    fn from(h: &HostInfo) -> Self {
        Self {
            name: h.name.clone(),
            requires: h.requires.clone(),
            kinds: h.kinds.iter().map(|k| (*k).to_owned()).collect(),
        }
    }
}

impl From<&AssetInfo> for AssetRow {
    fn from(a: &AssetInfo) -> Self {
        Self {
            name: a.name.clone(),
            startup: a.startup,
            fetched: a.fetched,
            url: a.url.clone(),
            platform: a.platform.clone(),
            no_file_for: a.no_file_for.clone(),
            local_path: a.local_path.clone(),
        }
    }
}

impl<'a> PluginRow<'a> {
    /// `p`'s row, with `manifest`'s details when it is a manifest plugin.
    pub fn new(p: &'a PluginInfo, manifest: Option<&ManifestPluginInfo>) -> Self {
        Self {
            name: &p.name,
            source: &p.source,
            provider: p.provider.as_deref(),
            drivers: &p.drivers,
            functions: &p.functions,
            runners: &p.runners,
            hooks: p.hooks,
            cache_backends: p.cache_backends.iter().map(CacheBackendRow::from).collect(),
            presenters: &p.presenters,
            sources: &p.sources,
            hosts: &p.hosts,
            version: manifest.map(|m| m.version.clone()),
            runs_on: manifest
                .map(|m| m.hosts.iter().map(HostRow::from).collect())
                .unwrap_or_default(),
            skipped_entries: manifest
                .map(|m| m.skipped_entries.clone())
                .unwrap_or_default(),
            manifest: manifest.map(|m| m.manifest.clone()),
            assets: manifest
                .map(|m| m.assets.iter().map(AssetRow::from).collect())
                .unwrap_or_default(),
            local: manifest.is_some_and(|m| m.local),
        }
    }
}

/// Every plugin `engine` registered, sorted by name.
pub fn rows(engine: &Engine) -> Vec<PluginRow<'_>> {
    engine
        .plugins()
        .into_iter()
        .map(|p| PluginRow::new(p, engine.manifest_plugin_info(&p.name).as_ref()))
        .collect()
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    // Lists plugins and uses no cache: it must work while a cache's backend
    // plugin is missing, which is when it is most wanted (D23).
    let (engine, _shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let rows = rows(&engine);
    if args.out.enabled() {
        return args.out.list_iter(rows, &output::never_cancelled);
    }
    let mut out = std::io::stdout().lock();
    for line in render_text(&rows) {
        writeln!(out, "{line}").context("writing the plugin list")?;
    }
    Ok(())
}

/// The kind column's width: the longest kind, `presenter`.
const KIND_WIDTH: usize = 9;

/// The first line of `p`: its name and its version, or that it is a builtin.
/// Both are the publisher's text, so they are escaped.
fn header(p: &PluginRow<'_>) -> String {
    let name = p.name.escape_debug();
    match (&p.version, &p.manifest) {
        (_, None) => format!("{name}  (builtin)"),
        (Some(version), _) => format!("{name}  {}", version.escape_debug()),
        (None, _) => name.to_string(),
    }
}

/// `address`, or the file name alone when it lies beside `manifest`.
fn beside<'a>(address: &'a str, manifest: &str) -> &'a str {
    let dir = manifest.rsplit_once('/').map(|(dir, _)| dir);
    match address.rsplit_once('/') {
        Some((of, file)) if Some(of) == dir && !file.is_empty() => file,
        _ => address,
    }
}

/// An asset of the plugin whose manifest is at `manifest`: its name if
/// `named`, its file, its platform, and whether it is here.
fn asset_text(a: &AssetRow, manifest: &str, named: bool) -> String {
    let mut columns = Vec::new();
    columns.extend(named.then(|| a.name.clone()));
    let address = a.url.as_ref().or(a.local_path.as_ref());
    // A `local` asset can be the workspace root itself.
    let address = address.filter(|address| !address.is_empty());
    columns.extend(address.map(|address| beside(address, manifest).to_owned()));
    // The selected variant's platform is always this machine's.
    columns.extend(a.platform.iter().map(|p| format!("{p} (this machine)")));
    columns.push(match (&a.no_file_for, a.fetched) {
        (Some(platform), _) => format!("no file for {platform} (this machine)"),
        (None, None) => "local (live)".to_owned(),
        (None, Some(true)) => "downloaded".to_owned(),
        (None, Some(false)) => "not downloaded yet".to_owned(),
    });
    columns.join("  ")
}

/// One header line per plugin (its name, and its version or that it is a
/// builtin); for a manifest plugin its manifest, one `code` line per asset
/// that is the plugin itself, as `entries` name it, and one line per host it
/// runs on; then one indented line per
/// component under the full name it is reachable by, a host it provides
/// included, with the host that runs it where the plugin runs on several (a
/// cache backend's line also names the schemes it serves, and is
/// followed by one line per `https://` host suffix it claims); then the
/// kinds this heph skipped, and its other assets.
pub fn render_text(rows: &[PluginRow<'_>]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in rows {
        lines.push(header(p));
        if let Some(manifest) = &p.manifest {
            let live = if p.local { ", local (live)" } else { "" };
            lines.push(format!("  {:<KIND_WIDTH$}  {manifest}{live}", "manifest"));
        }
        let manifest = p.manifest.as_deref().unwrap_or_default();
        let (code, assets): (Vec<_>, Vec<_>) = p.assets.iter().partition(|a| a.startup);
        for a in &code {
            let code = asset_text(a, manifest, code.len() > 1);
            lines.push(format!("  {:<KIND_WIDTH$}  {code}", "code"));
        }
        for h in &p.runs_on {
            let (host, requires) = (&h.name, &h.requires);
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {host}  requires {requires}",
                "runs on"
            ));
        }
        let host_of = |kind: &str| {
            // With one host, its `runs on` line has said which.
            p.runs_on
                .iter()
                .filter(|_| p.runs_on.len() > 1)
                .find(|h| h.kinds.iter().any(|k| k == kind))
                .map(|h| format!("  (on {})", h.name))
                .unwrap_or_default()
        };
        let components = p
            .provider
            .iter()
            .map(|n| ("provider", "providers", *n))
            .chain(p.drivers.iter().map(|n| ("driver", "drivers", n.as_str())))
            .chain(
                p.functions
                    .iter()
                    .map(|n| ("function", "functions", n.as_str())),
            )
            .chain(p.runners.iter().map(|n| ("runner", "runners", n.as_str())));
        for (kind, key, name) in components {
            lines.push(format!("  {kind:<KIND_WIDTH$}  {name}{}", host_of(key)));
        }
        for b in &p.cache_backends {
            let schemes: Vec<String> = b.schemes.iter().map(|s| format!("{s}://")).collect();
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}  ({}){}",
                "backend",
                b.name,
                schemes.join(", "),
                host_of("cache_backends")
            ));
            for h in &b.https_hosts {
                lines.push(format!(
                    "  {:<KIND_WIDTH$}    https  {}  (under {})",
                    "",
                    h.hosts.join(", "),
                    h.suffix
                ));
            }
        }
        let credentials = p
            .presenters
            .iter()
            .map(|n| ("presenter", "presenters", n.as_str()))
            .chain(p.sources.iter().map(|n| ("source", "sources", n.as_str())));
        for (kind, key, name) in credentials {
            lines.push(format!("  {kind:<KIND_WIDTH$}  {name}{}", host_of(key)));
        }
        if p.hooks > 0 {
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}{}",
                "hooks",
                p.hooks,
                host_of("hooks")
            ));
        }
        for name in p.hosts {
            lines.push(format!("  {:<KIND_WIDTH$}  {name}", "host"));
        }
        for key in &p.skipped_entries {
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}",
                "skipped",
                skipped_entry_text(key)
            ));
        }
        for a in assets {
            let asset = asset_text(a, manifest, true);
            lines.push(format!("  {:<KIND_WIDTH$}  {asset}", "asset"));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
