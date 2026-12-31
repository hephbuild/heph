//! `heph tool plugin list`: every registered plugin, its components by full
//! name, and for a manifest plugin its version, the hosts it runs on and its
//! assets.

use crate::tui::session::SessionSlot;
use anyhow::Context;
use std::io::Write;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::plugin_listing::{AssetInfo, HostInfo, ManifestPluginInfo, ProvidedHost};
use crate::engine::plugin_manifest::skipped_entry_text;
use crate::engine::{
    CacheBackendInfo, Engine, FailedPlugin, PluginConnection, PluginInfo, RefusedPlugin,
};
use crate::tui::LogSink;

use super::connection::{self, ErrorRow, FeaturesRow, ProtocolRow, RefusedRow};

#[derive(clap::Args, Clone)]
pub struct Args {
    #[command(flatten)]
    pub out: output::JsonArgs<PluginRow<'static>>,
}

/// One registered plugin in `heph tool plugin list --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct PluginRow<'a> {
    /// The plugin's name; its `manifest` when that could not be read, which is
    /// what names a plugin.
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
    /// Each host it provides, for other plugins to run on, `{name}`.
    hosts: Vec<ProvidedHostRow>,
    /// A manifest plugin's own version; `null` for a builtin.
    version: Option<String>,
    /// What its manifest says it is, on one line; `null` when it says nothing.
    description: Option<String>,
    /// Each host its entries run on, sorted by name, `{name, plugin, version,
    /// requires, kinds, protocol, features}`; empty for a builtin.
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
    /// `ok`; `partial` when a feature is off between it and this heph, as its
    /// host's `features` says; `refused` and `failed` when it is not loaded, as
    /// `refused` and `error` say. An open set.
    status: &'static str,
    /// Why this heph does not load it, `{reason, feature, upgrade, message}`:
    /// it then has no components. `null` for a plugin that loaded.
    refused: Option<RefusedRow>,
    /// Why it did not load, `{at, module, message}` as in `heph tool plugin
    /// check`, when `status` is `failed`: it then has no components. `null` for
    /// any other. `message` is one line, and its wording is not contract.
    error: Option<ErrorRow>,
    /// For the text, which words them itself.
    #[serde(skip)]
    connections: &'a [(String, PluginConnection)],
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

/// A host a plugin provides.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct ProvidedHostRow {
    /// The host's name, `<plugin>.<local>`.
    name: String,
}

impl ProvidedHostRow {
    pub fn new(host: &ProvidedHost) -> Self {
        Self {
            name: host.name.clone(),
        }
    }
}

/// A host a manifest plugin runs on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct HostRow {
    /// The host's name, `<plugin>.<local>`; readers key on it.
    name: String,
    /// The plugin that provides it; `null` for heph's own `core.native`.
    pub(super) plugin: Option<String>,
    /// That plugin's version; `null` for a builtin.
    version: Option<String>,
    /// What the plugin needs from the host, in the host's own format.
    requires: serde_json::Value,
    /// The `entries` kinds the host runs, sorted by name.
    kinds: Vec<String>,
    /// The numbers of the plugin protocol, `{picked, plugin, heph}`; `null`
    /// where the plugin and this heph have none to agree on.
    protocol: Option<ProtocolRow>,
    /// The features of the protocol, `{on, off, not_implemented}`; `null`
    /// where `protocol` is.
    features: Option<FeaturesRow>,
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

impl HostRow {
    /// The row of `h`, which made `connection` with the plugin.
    pub fn new(h: &HostInfo, connection: Option<&PluginConnection>) -> Self {
        Self {
            name: h.name.clone(),
            plugin: h.plugin.clone(),
            version: h.version.clone(),
            requires: h.requires.clone(),
            kinds: h.kinds.iter().map(|k| (*k).to_owned()).collect(),
            protocol: connection.map(ProtocolRow::from),
            features: connection.map(FeaturesRow::from),
        }
    }

    /// `text.lines (plugin "text" 1.0.0)  requires 1`; the name alone for a host
    /// of heph's own.
    pub fn line(&self) -> String {
        let (name, requires) = (&self.name, &self.requires);
        let of = match (&self.plugin, &self.version) {
            (Some(plugin), Some(version)) => {
                format!(" (plugin {plugin:?} {})", version.escape_debug())
            }
            _ => String::new(),
        };
        format!("{name}{of}  requires {requires}")
    }
}

impl AssetRow {
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Which of `platforms`, all that the asset has a file for, are not this
    /// machine's: `also linux/amd64, linux/arm64`.
    pub fn elsewhere(&self, platforms: &[String]) -> Option<String> {
        let here = self.platform.as_ref();
        let others: Vec<&str> = (platforms.iter())
            .filter(|platform| here != Some(platform))
            .map(String::as_str)
            .collect();
        let served = match self.no_file_for {
            Some(_) => "only",
            // One file for every platform has nothing to tell.
            None if here.is_none() => return None,
            None => "also",
        };
        (!others.is_empty()).then(|| format!("{served} {}", others.join(", ")))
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
        let host = |h: &HostInfo| HostRow::new(h, connection::on_host(p, &h.name));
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
            hosts: p.hosts.iter().map(ProvidedHostRow::new).collect(),
            version: manifest.map(|m| m.version.clone()),
            description: manifest.and_then(|m| m.description.clone()),
            runs_on: manifest
                .map(|m| m.hosts.iter().map(host).collect())
                .unwrap_or_default(),
            skipped_entries: manifest
                .map(|m| m.skipped_entries.clone())
                .unwrap_or_default(),
            manifest: manifest.map(|m| m.manifest.clone()),
            assets: manifest
                .map(|m| m.assets.iter().map(AssetRow::from).collect())
                .unwrap_or_default(),
            local: manifest.is_some_and(|m| m.local),
            status: connection::status(p),
            refused: None,
            error: None,
            connections: &p.connections,
        }
    }

    /// The row of a plugin that was refused, whose manifest is at `manifest` and
    /// says that it runs on `hosts`.
    pub fn refused(p: &'a RefusedPlugin, manifest: String, hosts: &[HostInfo]) -> Self {
        Self {
            version: p.version.clone(),
            description: p.said.description.clone(),
            runs_on: hosts.iter().map(|h| HostRow::new(h, None)).collect(),
            manifest: Some(manifest),
            status: connection::REFUSED,
            refused: Some(RefusedRow::from(p)),
            ..Self::empty(&p.name, &p.source)
        }
    }

    /// The row of a plugin that failed to load, whose manifest is at `manifest`
    /// and says that it runs on `hosts`.
    pub fn failed(p: &'a FailedPlugin, manifest: Option<String>, hosts: &[HostInfo]) -> Self {
        Self {
            version: p.version.clone(),
            description: p.said.description.clone(),
            runs_on: hosts.iter().map(|h| HostRow::new(h, None)).collect(),
            manifest,
            status: connection::FAILED,
            error: Some(ErrorRow::new(p.why(), p.error())),
            ..Self::empty(&p.name, &p.source)
        }
    }

    /// A row without components.
    fn empty(name: &'a str, source: &'a str) -> Self {
        Self {
            name,
            source,
            provider: None,
            drivers: &[],
            functions: &[],
            runners: &[],
            hooks: 0,
            cache_backends: Vec::new(),
            presenters: &[],
            sources: &[],
            hosts: Vec::new(),
            version: None,
            description: None,
            runs_on: Vec::new(),
            skipped_entries: Vec::new(),
            manifest: None,
            assets: Vec::new(),
            local: false,
            status: connection::OK,
            refused: None,
            error: None,
            connections: &[],
        }
    }
}

/// Every plugin `engine` registered or was built without, sorted by name.
pub fn rows(engine: &Engine) -> Vec<PluginRow<'_>> {
    let loaded = (engine.plugins().into_iter())
        .map(|p| PluginRow::new(p, engine.manifest_plugin_info(&p.name).as_ref()));
    let refused = (engine.refused_plugins().iter()).map(|p| {
        let manifest = engine.refused_plugin_manifest(p);
        PluginRow::refused(p, manifest, &engine.hosts_said(&p.said))
    });
    let failed = (engine.failed_plugins().iter()).map(|p| {
        let manifest = engine.failed_plugin_manifest(p);
        PluginRow::failed(p, manifest, &engine.hosts_said(&p.said))
    });
    let mut rows: Vec<_> = loaded.chain(refused).chain(failed).collect();
    rows.sort_by_key(|row| row.name);
    rows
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
    // This engine uses no cache, so the list works while a cache's backend
    // plugin is missing. That is when a user needs it most. The list also works
    // when a plugin is refused or fails to load, and shows that plugin as such.
    let (engine, _shutdown) = bootstrap::new_listing_engine(&global, session)?;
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

/// Whether nothing names `p`, as its manifest was not read: its name is then
/// where that is.
fn is_unread(p: &PluginRow<'_>) -> bool {
    p.manifest.as_deref() == Some(p.name)
}

/// The first line of `p`: its name and its version, or that it is a builtin.
/// Both are the publisher's text, so they are escaped.
fn header(p: &PluginRow<'_>) -> String {
    if is_unread(p) {
        return format!("{}  (manifest not read)", p.name);
    }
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

/// Each asset of the plugin whose manifest is at `manifest`, and what there is
/// to say of it: first those that are the plugin itself, as `entries` name
/// them, then the others.
pub fn asset_texts<'a>(assets: &'a [AssetRow], manifest: &str) -> [Vec<(&'a AssetRow, String)>; 2] {
    let (code, others): (Vec<_>, Vec<_>) = assets.iter().partition(|a| a.startup);
    let several = code.len() > 1;
    [(code, several), (others, true)].map(|(assets, named)| {
        let text = |a| (a, asset_text(a, manifest, named));
        assets.into_iter().map(text).collect()
    })
}

/// The text of `heph tool plugin list`. Each plugin has these lines, in order:
///
/// - A header: its name, and its version or that it is a builtin.
/// - For a manifest plugin: its description, its manifest, one `code` line per
///   asset that `entries` name, and one line per host it runs on.
/// - For a refused plugin: why, and what to do. For a failed one: why.
/// - For a plugin that agreed on a protocol number with this heph: its status
///   and the number, then one line per feature that is off.
/// - One indented line per component, under its full name. A host that the
///   plugin provides is a component too. The line names the host that runs the
///   component when the plugin runs on several.
/// - A cache backend's line also names the schemes it serves. One line per
///   `https://` host suffix it claims follows.
/// - The kinds this heph skipped, then the other assets.
pub fn render_text(rows: &[PluginRow<'_>]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in rows {
        lines.push(header(p));
        lines.extend(p.description.iter().map(|text| format!("  {text}")));
        if let Some(manifest) = p.manifest.as_ref().filter(|_| !is_unread(p)) {
            let live = if p.local { ", local (live)" } else { "" };
            lines.push(format!("  {:<KIND_WIDTH$}  {manifest}{live}", "manifest"));
        }
        let manifest = p.manifest.as_deref().unwrap_or_default();
        let [code, assets] = asset_texts(&p.assets, manifest);
        for (_, code) in code {
            lines.push(format!("  {:<KIND_WIDTH$}  {code}", "code"));
        }
        for h in &p.runs_on {
            lines.push(format!("  {:<KIND_WIDTH$}  {}", "runs on", h.line()));
        }
        if let Some(refused) = &p.refused {
            let message = refused.message();
            lines.push(format!("  {:<KIND_WIDTH$}  {message}", "refused"));
        }
        if let Some(error) = &p.error {
            let message = error.message();
            lines.push(format!("  {:<KIND_WIDTH$}  {message}", "failed"));
        }
        let label = [Some(p.name), p.version.as_deref()];
        let label = label.into_iter().flatten().collect::<Vec<_>>().join(" ");
        for (_, connection) in p.connections {
            let status = connection::state(connection);
            let protocol = connection::protocol_text(connection);
            lines.push(format!("  {:<KIND_WIDTH$}  {status}, {protocol}", "status"));
            for line in connection::off_text(connection, &label) {
                lines.push(format!("  {:<KIND_WIDTH$}  {line}", "off"));
            }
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
        for host in &p.hosts {
            lines.push(format!("  {:<KIND_WIDTH$}  {}", "host", host.name));
        }
        for key in &p.skipped_entries {
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}",
                "skipped",
                skipped_entry_text(key)
            ));
        }
        for (_, asset) in assets {
            lines.push(format!("  {:<KIND_WIDTH$}  {asset}", "asset"));
        }
    }
    lines
}

#[cfg(test)]
mod tests;
