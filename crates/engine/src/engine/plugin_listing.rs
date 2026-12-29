//! What a manifest plugin is beyond its components, for `heph tool plugin
//! list`: its version, where its manifest is pinned, the hosts it runs on and
//! the state of each asset. Read from the manifest kept at load and the
//! plugin store; nothing is fetched.

use std::path::Path;

use hcore::redact::redact_url;

use super::Engine;
use super::plugin_load::stored_variant;
use super::plugin_manifest::{Manifest, ManifestBase, Platform, ResolvedSource};

/// A manifest plugin as `tool plugin list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPluginInfo {
    /// The plugin's own version, as its manifest writes it.
    pub version: String,
    /// Where `.hephconfig` pins the manifest: a `url:` without userinfo or
    /// query, or a `path:` relative to the workspace root when under it.
    pub manifest: String,
    /// Whether its assets are `local`, used in place and live.
    pub local: bool,
    /// One row per host it runs on, by name.
    pub hosts: Vec<HostInfo>,
    /// The `entries` keys this heph does not know and skipped, sorted.
    pub skipped_entries: Vec<String>,
    /// One row per asset, by name.
    pub assets: Vec<AssetInfo>,
}

/// A host a manifest plugin runs on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostInfo {
    /// `<plugin>.<local>`, as the manifest names it.
    pub name: String,
    /// What the plugin needs from it, in the host's own format.
    pub requires: serde_json::Value,
    /// The `entries` kinds it runs, sorted by name.
    pub kinds: Vec<&'static str>,
}

/// One asset of a manifest plugin, on this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetInfo {
    pub name: String,
    /// Named by `entries`, so fetched at load; lazy otherwise.
    pub startup: bool,
    /// Whether the selected variant is in the plugin store; `None` for a
    /// `local` asset, used in place.
    pub fetched: Option<bool>,
    /// The selected variant's resolved url without userinfo or query (a
    /// relative url in a `path:` manifest: the file it names); `None` for a
    /// `local` asset or when no variant serves this platform.
    pub url: Option<String>,
    /// The selected variant's platform, `None` for a platform-less one.
    pub platform: Option<String>,
    /// This platform, when no variant serves it: the asset has no file here.
    pub no_file_for: Option<String>,
    /// Where a `local` asset is; `None` for any other.
    pub local_path: Option<String>,
}

impl Engine {
    /// `name`'s manifest details, when it is a loaded manifest plugin. Holds
    /// each stored asset's entry for a moment to tell whether it is fetched;
    /// fetches nothing.
    pub fn manifest_plugin_info(&self, name: &str) -> Option<ManifestPluginInfo> {
        let loaded = self.plugin_files.get(name)?;
        let store = self.plugin_files.store();
        Some(describe(
            &loaded.manifest,
            &loaded.base,
            &loaded.platform,
            &self.cfg.root,
            |variant| {
                let store = store?;
                Some(matches!(store.hold(variant, &|| false), Ok(Some(_))))
            },
        ))
    }
}

/// `m`'s details on `platform`, `fetched` answering whether a stored variant
/// is in the store (`None`: there is no store to ask).
pub fn describe(
    m: &Manifest,
    base: &ManifestBase,
    platform: &Platform,
    root: &Path,
    is_fetched: impl Fn(&hplugin_store::Variant) -> Option<bool>,
) -> ManifestPluginInfo {
    let hosts = m
        .hosts()
        .into_iter()
        .map(|h| {
            let mut kinds: Vec<&'static str> = h.entries.iter().map(|e| e.kind.key()).collect();
            kinds.sort_unstable();
            HostInfo {
                name: h.host.name.clone(),
                requires: h.host.requires.clone(),
                kinds,
            }
        })
        .collect();
    let startup = m.startup_assets();
    let mut local = false;
    let assets = m
        .assets
        .iter()
        .map(|(name, asset)| {
            let no_file = asset.select(platform).is_none();
            let no_file_for = no_file.then(|| platform.to_string());
            let selected = m.select_asset(name, platform, base).ok();
            let platform = selected
                .as_ref()
                .and_then(|s| s.variant.platform.as_ref())
                .map(Platform::to_string);
            let stored = || {
                let variant = stored_variant(selected.as_ref()?.variant)?;
                Some(is_fetched(&variant).unwrap_or(false))
            };
            let mut local_path = None;
            let (url, fetched) = match selected.as_ref().map(|s| &s.source) {
                Some(ResolvedSource::Local { path }) => {
                    local = true;
                    local_path = Some(shown_path(path, root));
                    (None, None)
                }
                Some(ResolvedSource::Url(url)) => {
                    (Some(redact_url(url.as_str()).into_owned()), stored())
                }
                Some(ResolvedSource::File { path, .. }) => (Some(shown_path(path, root)), stored()),
                None => (None, Some(false)),
            };
            AssetInfo {
                name: name.clone(),
                startup: startup.contains(name.as_str()),
                fetched,
                url,
                platform,
                no_file_for,
                local_path,
            }
        })
        .collect();
    ManifestPluginInfo {
        version: m.version.clone(),
        manifest: shown_base(base, root),
        local,
        hosts,
        skipped_entries: m.skipped_entries.clone(),
        assets,
    }
}

/// Where the config pins a manifest: a url without userinfo or query, or a
/// path as [`shown_path`] has it.
pub(crate) fn shown_base(base: &ManifestBase, root: &Path) -> String {
    match base {
        ManifestBase::Url(url) => redact_url(url).into_owned(),
        ManifestBase::Path(path) => shown_path(path, root),
    }
}

/// `path` relative to the workspace root when under it, so the listing reads
/// the same in every checkout; as is otherwise.
fn shown_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}
