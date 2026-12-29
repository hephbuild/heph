//! `heph tool plugin list`: every registered plugin, its components by full
//! name, and for a manifest plugin its version, hosts and assets.

use crate::tui::session::SessionSlot;
use anyhow::Context;
use std::io::Write;
use std::sync::Arc;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::plugin_listing::{AssetInfo, HostInfo, ManifestPluginInfo};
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
    /// A manifest plugin's own version; `null` for a builtin.
    version: Option<String>,
    /// Each host its entries run on, sorted by name, `{name, requires,
    /// provides}`; empty for a builtin.
    hosts: Vec<HostRow>,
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

/// A host a manifest plugin runs on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, output::Shape)]
pub struct HostRow {
    /// The host's name, `<plugin>.<local>`; readers key on it.
    name: String,
    /// What the plugin needs from the host, in the host's own format.
    requires: serde_json::Value,
    /// The `entries` kinds the host runs, sorted by name.
    provides: Vec<String>,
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
}

impl HostRow {
    /// The row of `h`, which made `connection` with the plugin.
    pub fn new(h: &HostInfo, connection: Option<&PluginConnection>) -> Self {
        Self {
            name: h.name.clone(),
            requires: h.requires.clone(),
            provides: h.provides.iter().map(|k| (*k).to_owned()).collect(),
            protocol: connection.map(ProtocolRow::from),
            features: connection.map(FeaturesRow::from),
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
            version: manifest.map(|m| m.version.clone()),
            hosts: manifest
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

    /// The row of a plugin that was refused, whose manifest is at `manifest`.
    pub fn refused(p: &'a RefusedPlugin, manifest: String) -> Self {
        Self {
            version: p.version.clone(),
            manifest: Some(manifest),
            status: connection::REFUSED,
            refused: Some(RefusedRow::from(p)),
            ..Self::empty(&p.name, &p.source)
        }
    }

    /// The row of a plugin that failed to load, whose manifest is at `manifest`.
    pub fn failed(p: &'a FailedPlugin, manifest: Option<String>) -> Self {
        Self {
            version: p.version.clone(),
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
            version: None,
            hosts: Vec::new(),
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
    let refused = (engine.refused_plugins().iter())
        .map(|p| PluginRow::refused(p, engine.refused_plugin_manifest(p)));
    let failed = (engine.failed_plugins().iter())
        .map(|p| PluginRow::failed(p, engine.failed_plugin_manifest(p)));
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
    // Lists plugins and uses no cache: it must work while a cache's backend
    // plugin is missing, which is when it is most wanted (D23). The same goes
    // for a plugin that is refused, or fails to load, which it lists as that.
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

/// One header line per plugin (its name and where it came from); for a
/// manifest plugin its version and manifest; for a refused one why, and what
/// to do; for one that failed to load why; for one that agreed on a protocol number with this heph its status
/// and the number, with one line per feature that is off; then one indented line per
/// component under the full name it is reachable by, with the host that
/// runs it (a cache backend's line also names the schemes it serves, and is
/// followed by one line per `https://` host suffix it claims); then its
/// hosts, the kinds this heph skipped, and its assets.
pub fn render_text(rows: &[PluginRow<'_>]) -> Vec<String> {
    let mut lines = Vec::new();
    for p in rows {
        lines.push(format!("{}  ({})", p.name, p.source));
        if let (Some(version), Some(manifest)) = (&p.version, &p.manifest) {
            let live = if p.local { ", local (live)" } else { "" };
            lines.push(format!("  {:<KIND_WIDTH$}  {version}", "version"));
            lines.push(format!("  {:<KIND_WIDTH$}  {manifest}{live}", "manifest"));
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
            p.hosts
                .iter()
                .find(|h| h.provides.iter().any(|k| k == kind))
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
        for h in &p.hosts {
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}  requires {}  provides {}",
                "host",
                h.name,
                h.requires,
                h.provides.join(", ")
            ));
        }
        for key in &p.skipped_entries {
            lines.push(format!(
                "  {:<KIND_WIDTH$}  {}",
                "skipped",
                skipped_entry_text(key)
            ));
        }
        for a in &p.assets {
            let when = if a.startup { "start-up" } else { "lazy" };
            let state = match a.fetched {
                None => "local (live)",
                Some(true) => "fetched",
                Some(false) => "not fetched",
            };
            let mut line = format!("  {:<KIND_WIDTH$}  {}  {when}, {state}", "asset", a.name);
            if let Some(platform) = &a.platform {
                line.push_str(&format!("  {platform}"));
            }
            if let Some(url) = &a.url {
                line.push_str(&format!("  {url}"));
            }
            lines.push(line);
        }
    }
    lines
}

#[cfg(test)]
mod tests;
