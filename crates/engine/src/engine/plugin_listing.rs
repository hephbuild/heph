//! What a manifest plugin is beyond its components, for `heph tool plugin
//! list`: its version, where its manifest is pinned, the hosts it runs on and
//! the state of each asset. It comes from the manifest kept at load and from
//! the plugin store. Nothing is fetched.

use std::path::Path;

use hcore::redact::redact_url;
use hplugin_store::{Store, Variant};

use super::plugin_host::{CORE_NATIVE, NamedHost, provider_of};
use super::plugin_load::stored_variant;
use super::plugin_manifest::{HostEntries, Manifest, ManifestBase, Platform, ResolvedSource};
use super::{Engine, PluginLoad};

/// A manifest plugin as `tool plugin list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPluginInfo {
    /// The plugin's own version, as its manifest writes it.
    pub version: String,
    /// What it says it is, ready to show ([`Manifest::shown_description`]).
    pub description: Option<String>,
    /// Where `.hephconfig` pins the manifest: a `url:` without userinfo or
    /// query, or a `path:` relative to the workspace root when under it.
    pub manifest: String,
    /// Whether its assets are `local`: used in place, so an edit takes effect
    /// without a new release.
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
    /// The plugin that provides it; `None` for the engine's own.
    pub plugin: Option<String>,
    /// That plugin's version; `None` for a builtin.
    pub version: Option<String>,
    /// What the plugin needs from it, in the host's own format.
    pub requires: serde_json::Value,
    /// The `entries` kinds it runs, sorted by name.
    pub kinds: Vec<&'static str>,
}

/// A host a plugin provides, for other plugins to run on.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ProvidedHost {
    /// `<plugin>.<local>`.
    pub name: String,
    /// The `entries` kinds its guests can have, in kind order.
    pub kinds: Vec<&'static str>,
    /// What it takes as a manifest's `host.requires`, in words.
    pub requires: String,
    /// The optional parts of heph's plugin protocol that its guests can use.
    /// `None` for a host that makes their components itself.
    pub carries: Option<Vec<String>>,
}

/// One asset of a manifest plugin, on this platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssetInfo {
    pub name: String,
    /// Whether `entries` name it, so that it is fetched at load. Any other asset
    /// is fetched on first use.
    pub startup: bool,
    /// Whether the selected variant is in the plugin store; `None` for a
    /// `local` asset, used in place.
    pub fetched: Option<bool>,
    /// The selected variant's resolved url without userinfo or query. For a
    /// relative url in a `path:` manifest, it is the file that the url names.
    /// `None` for a `local` asset or when no variant serves this platform.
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
    /// each stored asset's entry for a moment to tell whether it is fetched.
    /// Fetches nothing.
    pub fn manifest_plugin_info(&self, name: &str) -> Option<ManifestPluginInfo> {
        let loaded = self.plugin_files.get(name)?;
        let store = self.plugin_files.store();
        let mut info = describe(
            &loaded.manifest,
            &loaded.base,
            &loaded.platform,
            &self.cfg.root,
            |variant| Some(is_stored(store?, variant)),
        );
        self.add_versions(&mut info.hosts);
        Some(info)
    }

    /// Gives each host the version of its plugin, if that is loaded.
    pub(crate) fn add_versions(&self, hosts: &mut [HostInfo]) {
        for host in hosts {
            let provider = host.plugin.as_deref();
            let provider = provider.and_then(|plugin| self.plugin_files.get(plugin));
            host.version = provider.map(|it| it.manifest.version.clone());
        }
    }
}

impl PluginLoad {
    /// The assets of `m`, whose manifest is at `base`, on this platform, and
    /// whether each is in the store. A path beside the manifest is relative to
    /// it. Fetches nothing.
    pub fn assets_of(&self, m: &Manifest, base: &ManifestBase) -> Vec<AssetInfo> {
        let dir = match base {
            ManifestBase::Path(path) => path.parent(),
            ManifestBase::Url(_) => None,
        };
        let dir = dir.unwrap_or(Path::new(""));
        let is_fetched = |variant: &_| Some(is_stored(&self.store, variant));
        describe(m, base, &self.platform, dir, is_fetched).assets
    }
}

/// Whether `variant` is in `store`. Holds its entry for a moment to tell.
fn is_stored(store: &Store, variant: &Variant) -> bool {
    matches!(store.hold(variant, &|| false), Ok(Some(_)))
}

impl ProvidedHost {
    pub(crate) fn new(named: &NamedHost) -> Self {
        let NamedHost { name, host } = named;
        let carries = host.carries();
        Self {
            name: name.clone(),
            kinds: host.components().iter().map(|kind| kind.key()).collect(),
            requires: host.requires_summary(),
            carries: carries.map(|names| names.into_iter().map(str::to_owned).collect()),
        }
    }
}

/// `m`'s details on `platform`. `is_fetched` answers whether a stored variant
/// is in the store, or `None` when there is no store to ask.
pub fn describe(
    m: &Manifest,
    base: &ManifestBase,
    platform: &Platform,
    root: &Path,
    is_fetched: impl Fn(&Variant) -> Option<bool>,
) -> ManifestPluginInfo {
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
        description: m.shown_description(),
        manifest: shown_base(base, root),
        local,
        hosts: hosts_of(m),
        skipped_entries: m.skipped_entries.clone(),
        assets,
    }
}

/// The hosts that `m` runs on, without the versions of their plugins.
pub(crate) fn hosts_of(m: &Manifest) -> Vec<HostInfo> {
    let info = |h: HostEntries<'_>| {
        let mut kinds: Vec<&'static str> = h.entries.iter().map(|e| e.kind.key()).collect();
        kinds.sort_unstable();
        let name = &h.host.name;
        HostInfo {
            name: name.clone(),
            plugin: (name != CORE_NATIVE).then(|| provider_of(name).to_owned()),
            version: None,
            requires: h.host.requires.clone(),
            kinds,
        }
    };
    m.hosts().into_iter().map(info).collect()
}

/// Where the config pins a manifest: a url without userinfo or query, or a
/// path as [`shown_path`] has it.
pub(crate) fn shown_base(base: &ManifestBase, root: &Path) -> String {
    match base {
        ManifestBase::Url(url) => redact_url(url).into_owned(),
        ManifestBase::Path(path) => shown_path(path, root),
    }
}

/// `path` relative to the workspace root when it is under it, so the listing
/// is the same in every checkout. Any other path is unchanged.
fn shown_path(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .unwrap_or(path)
        .display()
        .to_string()
}
