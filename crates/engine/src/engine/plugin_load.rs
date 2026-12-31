//! Resolving the `plugins:` config into a live registry: applying built-ins,
//! then loading every manifest plugin (`path:`/`url:`) through its
//! `manifest: 1` manifest and the plugin store. The binary builds the engine
//! and registers the in-process plugin factories. This module turns the config
//! into loaded plugins.
//!
//! Loading a manifest plugin goes in three steps:
//! 1. its manifest is read and checked: a `url:` manifest from the store,
//!    keyed by its `.hephconfig` checksum (fetched on a cold store), a
//!    `path:` manifest from disk on every run;
//! 2. before any asset is fetched, its name and the start-up assets' variants
//!    for this platform are checked ([`Engine::load_manifest_plugins`]);
//! 3. once its hosts are loaded and accept its entry kinds and `requires`, its
//!    start-up assets are fetched into the store (a `local` asset is used in
//!    place) and its hosts instantiate it. All plugins are inserted in
//!    `.hephconfig` order.
//!
//! A stored asset was verified when it was built and is never re-hashed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context;
use hfetch::progress::DownloadUi;
use hplugin_abi::agree::Entry;
use hplugin_store::{Removal, Store, StoreKey};

use super::Engine;
use super::config_yaml;
use super::plugin_host::{LibraryRequires, PendingPlugin, library_requires, protocol_switches};
use super::plugin_manifest::{CORE_NATIVE, ManifestBase, ManifestOrigin, Platform};

mod assets;
mod configured;
mod failure;
pub mod manifest;
pub mod pack;
mod refused;
pub mod remote;
#[cfg(test)]
mod tests;

pub use configured::{FoundOrRefused, FoundPlugin};
use refused::all_failures;
pub use refused::{FailedPlugin, RefusedPlugin};
pub(crate) use refused::{LeavesOut, NotLoaded};

pub(crate) use assets::stored_variant;
use assets::{StoreFetch, read_url_manifest, url_manifest_variant, user_store_root};

/// What loading manifest plugins needs beyond the engine: the plugin store,
/// the platform whose variants are selected, and where download progress is
/// drawn. [`PluginLoad::user`] is the shipped one; tests point it at a
/// temporary store.
#[derive(Debug)]
pub struct PluginLoad {
    pub(crate) store: Store,
    pub(crate) platform: Platform,
    pub(crate) downloads: DownloadUi,
}

impl PluginLoad {
    /// The user's store (`~/.heph/plugins/store`), this heph's platform, and
    /// progress drawn on stderr: plugins load while the engine is built,
    /// before any TUI owns the terminal.
    pub fn user() -> anyhow::Result<Self> {
        Ok(Self::new(&user_store_root()?, Platform::host()).with_downloads(DownloadUi::stderr()))
    }

    /// A store rooted at `store_root`, selecting `platform`'s variants,
    /// drawing no progress.
    pub fn new(store_root: &Path, platform: Platform) -> Self {
        Self {
            store: Store::new(store_root),
            platform,
            downloads: DownloadUi::new(None),
        }
    }

    /// Draws download progress on `downloads`.
    #[must_use]
    pub fn with_downloads(mut self, downloads: DownloadUi) -> Self {
        self.downloads = downloads;
        self
    }

    /// Every store key the manifest entries of `plugins` resolve to on this
    /// platform. `tool gc` keeps these keys, and `resolve-plugins --force`
    /// removes them. They are each `url:` manifest's own key, and the selected
    /// variant of each asset, start-up or lazy, that is stored rather than used
    /// in place.
    ///
    /// No asset is fetched and nothing is instantiated. A `url:` manifest
    /// missing from the store is fetched, since its assets are known only from
    /// it. A plugin from before the plugin protocol is an error, as it is to an
    /// engine, so that nothing is removed when there is one. `root` anchors
    /// relative `path:` entries.
    pub fn referenced_keys(
        &self,
        plugins: &[config_yaml::PluginSpec],
        root: &Path,
    ) -> anyhow::Result<HashSet<StoreKey>> {
        let (mut keys, mut refused) = (HashSet::new(), Vec::new());
        for spec in plugins {
            if let config_yaml::PluginIdentifier::Url(url) = &spec.identifier
                && let Some(checksum) = spec.checksum.as_deref()
            {
                keys.insert(url_manifest_variant(url, checksum)?.key());
            }
            if matches!(spec.identifier, config_yaml::PluginIdentifier::Builtin(_)) {
                continue;
            }
            let plugin = match read_manifest(spec, root, self)? {
                Ok(plugin) => plugin,
                Err(old) => {
                    refused.push(old.into_error());
                    continue;
                }
            };
            keys.extend(
                (plugin.manifest.assets.values())
                    .filter_map(|a| a.select(&self.platform))
                    .filter_map(stored_variant)
                    .map(|v| v.key()),
            );
        }
        all_failures(refused)?;
        Ok(keys)
    }

    /// `tool gc`'s store sweep. Removes every stored asset that `plugins` does
    /// not reference (see [`Self::referenced_keys`]) and that was unused for 30
    /// days before `now`. A held one is skipped and reported with its holder.
    pub fn gc(
        &self,
        plugins: &[config_yaml::PluginSpec],
        root: &Path,
        now: std::time::SystemTime,
    ) -> anyhow::Result<Removal> {
        let referenced = self
            .referenced_keys(plugins, root)
            .context("resolving the plugin assets this workspace references")?;
        self.store
            .gc(&referenced, now)
            .context("sweeping the plugin store")
    }

    /// `resolve-plugins --force`: removes every stored asset `plugins`
    /// reference, whatever its age, and nothing else. A held one is skipped
    /// and reported with its holder.
    pub fn force(
        &self,
        plugins: &[config_yaml::PluginSpec],
        root: &Path,
    ) -> anyhow::Result<Removal> {
        let referenced = self
            .referenced_keys(plugins, root)
            .context("resolving the plugin assets this workspace references")?;
        self.store
            .force(referenced)
            .context("removing this workspace's plugin assets")
    }
}

impl Engine {
    /// Apply every `plugins:` entry. `builtin:` entries instantiate the matching
    /// in-process factory (registered before this call); `path:`/`url:` entries
    /// load a manifest plugin through the user's plugin store.
    pub fn register_plugins(&mut self, plugins: &[config_yaml::PluginSpec]) -> anyhow::Result<()> {
        let builtin = |p: &config_yaml::PluginSpec| {
            matches!(p.identifier, config_yaml::PluginIdentifier::Builtin(_))
        };
        let load = match plugins.iter().all(builtin) {
            // Builtins need no store, and so no home directory.
            true => None,
            false => Some(PluginLoad::user()?),
        };
        self.register_all(plugins, load.as_ref())
    }

    /// [`Self::register_plugins`] with the store, platform and progress line
    /// given.
    pub fn register_plugins_with(
        &mut self,
        plugins: &[config_yaml::PluginSpec],
        load: &PluginLoad,
    ) -> anyhow::Result<()> {
        self.register_all(plugins, Some(load))
    }

    /// An entry that fails does not stop the others. The error at the end has
    /// every failed entry, whatever step it failed at. `load` is `None` only
    /// when every entry is a `builtin:`.
    fn register_all(
        &mut self,
        plugins: &[config_yaml::PluginSpec],
        load: Option<&PluginLoad>,
    ) -> anyhow::Result<()> {
        // Done first, because a wrong switch is not the fault of any plugin.
        self.hosts.set_core(protocol_switches()?);
        let mut not_loaded = NotLoaded::default();
        let manifests = self.apply_builtins(plugins, &mut not_loaded);
        let loaded = match load {
            Some(load) if !manifests.is_empty() => {
                self.load_manifest_specs(&manifests, load, not_loaded)
            }
            _ => self.end_load(not_loaded),
        };
        loaded.map_err(|e| failure::of_entries(e, plugins, &self.cfg.root))
    }

    /// Applies the `builtin:` entries in order, before any manifest plugin
    /// loads. So a builtin host serves a manifest plugin that is listed before
    /// it. Returns the manifest entries, each with its place among `plugins`.
    fn apply_builtins<'a>(
        &mut self,
        plugins: &'a [config_yaml::PluginSpec],
        not_loaded: &mut NotLoaded,
    ) -> Vec<(usize, &'a config_yaml::PluginSpec)> {
        let mut manifests = Vec::new();
        for (at, spec) in plugins.iter().enumerate() {
            let config_yaml::PluginIdentifier::Builtin(name) = &spec.identifier else {
                manifests.push((at, spec));
                continue;
            };
            let applied = self
                .apply_builtin(name, &spec.options)
                .with_context(|| format!("apply builtin plugin `{name}`"));
            if let Err(why) = applied {
                not_loaded.builtin(at, name, why);
            }
        }
        manifests
    }

    /// Reads every manifest in parallel, then loads them in config order.
    fn load_manifest_specs(
        &mut self,
        specs: &[(usize, &config_yaml::PluginSpec)],
        load: &PluginLoad,
        mut not_loaded: NotLoaded,
    ) -> anyhow::Result<()> {
        use rayon::prelude::*;

        let root = self.cfg.root.clone();
        let read: Vec<anyhow::Result<ReadManifest>> = specs
            .par_iter()
            .map(|(_, spec)| {
                let mut read = read_manifest(spec, &root, load)?;
                if let Ok(plugin) = &mut read {
                    read_requires(plugin, &load.platform)?;
                }
                Ok(read)
            })
            .collect();
        let mut pending = Vec::with_capacity(read.len());
        for ((at, spec), read) in specs.iter().zip(read) {
            match read {
                Ok(Ok(plugin)) => pending.push((*at, plugin)),
                Ok(Err(old)) => not_loaded.refused(*at, *old),
                // This load is for `add`, which gives the entry its checksum.
                Err(_)
                    if self.leaves_out == LeavesOut::Refused
                        && spec.url_without_checksum().is_some() =>
                {
                    not_loaded.without_checksum();
                }
                Err(why) => not_loaded.unread(*at, base_of(spec, &root), &root, why),
            }
        }
        let fetch = StoreFetch {
            store: &load.store,
            downloads: &load.downloads,
        };
        // Where the plugins' lazy assets are fetched to, when a run needs one.
        self.plugin_files.set_store(load.store.clone());
        self.load_pending(&pending, &load.platform, &fetch, not_loaded)
    }
}

/// The plugin of a manifest that could be read, or its refusal when it is from
/// before heph's plugin protocol.
type ReadManifest = Result<PendingPlugin, Box<RefusedPlugin>>;

/// Where the manifest of a `path:` or `url:` entry is.
fn base_of(spec: &config_yaml::PluginSpec, root: &Path) -> ManifestBase {
    match &spec.identifier {
        config_yaml::PluginIdentifier::Url(url) => ManifestBase::Url(url.clone()),
        config_yaml::PluginIdentifier::Path(p) | config_yaml::PluginIdentifier::Builtin(p) => {
            ManifestBase::Path(resolve_path(p, root))
        }
    }
}

/// Reads and checks the manifest of one `plugins:` entry. The result has the
/// base that its relative urls resolve against.
fn read_manifest(
    spec: &config_yaml::PluginSpec,
    root: &Path,
    load: &PluginLoad,
) -> anyhow::Result<ReadManifest> {
    let (manifest, base) = match &spec.identifier {
        config_yaml::PluginIdentifier::Url(url) => {
            let shown = hcore::redact::redact_url(url);
            // The config parser refuses this too. A spec built in code and one
            // from a lenient load reach here without that check.
            let Some(checksum) = spec.checksum.as_deref() else {
                anyhow::bail!(config_yaml::url_without_checksum_message(url));
            };
            let bytes = read_url_manifest(&load.store, &load.downloads, url, checksum)?;
            let manifest = manifest::parse_manifest_bytes(&bytes, &shown, ManifestOrigin::Url);
            (manifest, ManifestBase::Url(url.clone()))
        }
        config_yaml::PluginIdentifier::Path(p) => {
            let path = resolve_path(p, root);
            let src = path.display().to_string();
            let file = std::fs::File::open(&path)
                .with_context(|| format!("reading plugin manifest {src}"))?;
            let manifest = manifest::parse_manifest(file, &src, ManifestOrigin::Path);
            (manifest, ManifestBase::Path(path))
        }
        config_yaml::PluginIdentifier::Builtin(_) => {
            anyhow::bail!("internal: builtin plugin reached manifest loading")
        }
    };
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(error) => {
            let Some(id) = error.built_before() else {
                return Err(error.into());
            };
            let refused = match &base {
                ManifestBase::Url(url) => {
                    let config = &pinned_in(root, url);
                    id.built_before_protocol(Entry::Url { config })
                }
                ManifestBase::Path(_) => id.built_before_protocol(Entry::Path),
            };
            return Ok(Err(Box::new(RefusedPlugin::new(id, base, refused))));
        }
    };
    Ok(Ok(PendingPlugin {
        manifest,
        base,
        options: spec.options.clone(),
        remote_cache_writes: spec.remote_cache_writes,
    }))
}

/// Fills in the `requires` of `core.native` that the manifest of a `path:`
/// entry leaves out. It comes from the library, which has to be `local` on
/// `platform`. When the library cannot be read, `requires` stays left out:
/// loading the library then says what is wrong with it.
fn read_requires(plugin: &mut PendingPlugin, platform: &Platform) -> anyhow::Result<()> {
    let ManifestBase::Path(at) = &plugin.base else {
        return Ok(());
    };
    let m = &mut plugin.manifest;
    let left_out = |e: &&manifest::Entry| e.host.name == CORE_NATIVE && e.host.requires.is_null();
    let Some(entry) = m.entries.iter().find(left_out) else {
        return Ok(());
    };
    let asset = m.assets.get(entry.path.asset());
    // A later step refuses a plugin that has no variant for `platform`.
    let Some(variant) = asset.and_then(|asset| asset.select(platform)) else {
        return Ok(());
    };
    let Some(library) = entry.local_file(variant, at) else {
        let refused = manifest::check_requires(&entry.host, ManifestOrigin::Url);
        return refused.map_err(|why| m.err(why).into());
    };
    if let Ok(LibraryRequires::Says(requires)) = library_requires(&library) {
        let hosts = m.entries.iter_mut().map(|e| &mut e.host);
        for host in hosts.filter(|host| host.name == CORE_NATIVE) {
            host.requires = requires.to_json();
        }
    }
    Ok(())
}

/// The config files at `root` with an entry for `url`, as a message names
/// them. For a spec that comes from no file, it is the base file.
fn pinned_in(root: &Path, url: &str) -> String {
    let profiles = config_yaml::profiles_from_env();
    let files = config_yaml::files_with_plugin_url(root, &profiles, url);
    if files.is_empty() {
        return config_yaml::config_file_name_at(root).to_owned();
    }
    files.join(" and ")
}

/// A `path:` as `.hephconfig` writes it, resolved lexically: `~/` (or a bare
/// `~`) expands to `$HOME`, and a relative path joins `base`, the workspace
/// root. Symlinks are not followed.
fn resolve_path(p: &str, base: &Path) -> PathBuf {
    let expanded = match std::env::var_os("HOME") {
        Some(home) if p == "~" => PathBuf::from(home),
        // Only a real `~/` prefix joins onto $HOME.
        Some(home) => match p.strip_prefix("~/") {
            Some(rest) => PathBuf::from(home).join(rest),
            None => PathBuf::from(p),
        },
        None => PathBuf::from(p),
    };
    if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    }
}

/// Removes the dylib cache that an older heph, without the plugin store, left
/// at `~/.heph/plugins/<os>-<arch>/`. It is keyed by URL, with checksum stamps
/// beside it. Returns whether there was one.
pub fn remove_legacy_plugin_cache() -> anyhow::Result<bool> {
    let user_dir = hcore::userdir::heph_user_dir().context("locating the plugin cache")?;
    remove_legacy_plugin_cache_in(&user_dir)
}

fn remove_legacy_plugin_cache_in(user_dir: &Path) -> anyhow::Result<bool> {
    let dir = user_dir.join("plugins").join(format!(
        "{}-{}",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => {
            Err(e).with_context(|| format!("removing the old plugin cache {}", dir.display()))
        }
    }
}
