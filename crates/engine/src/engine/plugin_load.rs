//! Resolving the `plugins:` config into a live registry: applying built-ins,
//! then loading every manifest plugin (`path:`/`url:`) through its
//! `manifest: 1` manifest and the plugin store. The bin builds the engine and
//! registers the in-process plugin factories; the engine owns turning config
//! into loaded plugins (here).
//!
//! Loading a manifest plugin goes in three steps:
//! 1. its manifest is read and checked: a `url:` manifest from the store,
//!    keyed by its `.hephconfig` checksum (fetched on a cold store), a
//!    `path:` manifest from disk on every run;
//! 2. before any asset is fetched, its name, hosts, entry kinds, `requires`
//!    and the start-up assets' variants for this platform are checked
//!    ([`Engine::load_manifest_plugins`]);
//! 3. its start-up assets are fetched into the store (a `local` asset is used
//!    in place), its hosts instantiate it, and it is inserted in
//!    `.hephconfig` order.
//!
//! A stored asset was verified when it was built and is never re-hashed.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Context;
use hfetch::progress::DownloadUi;
use hplugin_store::{Removal, Store, StoreKey};

use super::Engine;
use super::config_yaml;
use super::plugin_host::PendingPlugin;
use super::plugin_manifest::{ManifestBase, ManifestOrigin, Platform};

mod assets;
mod failure;
pub mod manifest;
pub mod pack;
pub mod remote;
#[cfg(test)]
mod tests;

pub(crate) use assets::stored_variant;
use assets::{StoreFetch, read_url_manifest, url_manifest_variant, user_store_root};
pub(crate) use failure::{EntryFailed, EntrySource};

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
    /// platform: each `url:` manifest's own key, and the selected variant of
    /// each of its assets, start-up or lazy, that is stored rather than used
    /// in place. Step 1 only: no asset is fetched and nothing is
    /// instantiated, but a `url:` manifest missing from the store is fetched,
    /// since its assets are known only from it. `root` anchors relative
    /// `path:` entries. What `tool gc` keeps and `resolve-plugins --force`
    /// removes.
    pub fn referenced_keys(
        &self,
        plugins: &[config_yaml::PluginSpec],
        root: &Path,
    ) -> anyhow::Result<HashSet<StoreKey>> {
        let mut keys = HashSet::new();
        for spec in plugins {
            if let config_yaml::PluginIdentifier::Url(url) = &spec.identifier
                && let Some(checksum) = spec.checksum.as_deref()
            {
                keys.insert(url_manifest_variant(url, checksum)?.key());
            }
            if matches!(spec.identifier, config_yaml::PluginIdentifier::Builtin(_)) {
                continue;
            }
            let pending = read_manifest(spec, root, self)?;
            keys.extend(
                pending
                    .manifest
                    .assets
                    .values()
                    .filter_map(|a| a.select(&self.platform))
                    .filter_map(stored_variant)
                    .map(|v| v.key()),
            );
        }
        Ok(keys)
    }

    /// `tool gc`'s store sweep: every stored asset `plugins` does not
    /// reference (see [`Self::referenced_keys`]) and unused for 30 days
    /// before `now` goes; a held one is skipped and reported with its holder.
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
    /// reference, whatever its age, and nothing else; a held one is skipped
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
        let root = self.cfg.root.clone();
        let loaded = self.apply_builtins(plugins).and_then(|manifests| {
            if manifests.is_empty() {
                return Ok(());
            }
            let load = PluginLoad::user()?;
            self.load_manifest_specs(&manifests, &load)
        });
        loaded.map_err(|e| failure::of_entries(e, plugins, &root))
    }

    /// [`Self::register_plugins`] with the store, platform and progress line
    /// given.
    pub fn register_plugins_with(
        &mut self,
        plugins: &[config_yaml::PluginSpec],
        load: &PluginLoad,
    ) -> anyhow::Result<()> {
        let root = self.cfg.root.clone();
        let loaded = self
            .apply_builtins(plugins)
            .and_then(|manifests| self.load_manifest_specs(&manifests, load));
        loaded.map_err(|e| failure::of_entries(e, plugins, &root))
    }

    /// Applies the `builtin:` entries in order, so a builtin host serves a
    /// manifest plugin listed before it; returns the manifest entries.
    fn apply_builtins<'a>(
        &mut self,
        plugins: &'a [config_yaml::PluginSpec],
    ) -> anyhow::Result<Vec<&'a config_yaml::PluginSpec>> {
        let mut manifests = Vec::new();
        for spec in plugins {
            match &spec.identifier {
                config_yaml::PluginIdentifier::Builtin(name) => self
                    .apply_builtin(name, &spec.options)
                    .with_context(|| format!("apply builtin plugin `{name}`"))
                    .map_err(|e| EntryFailed(EntrySource::Builtin(name.clone())).mark(e))?,
                _ => manifests.push(spec),
            }
        }
        Ok(manifests)
    }

    /// Reads every manifest in parallel, then loads them in config order.
    fn load_manifest_specs(
        &mut self,
        specs: &[&config_yaml::PluginSpec],
        load: &PluginLoad,
    ) -> anyhow::Result<()> {
        use rayon::prelude::*;

        if specs.is_empty() {
            return Ok(());
        }
        let root = self.cfg.root.clone();
        // Collected whole, then checked in order: the error reported is the
        // first entry's, whichever worker finished first.
        let read: Vec<anyhow::Result<PendingPlugin>> = specs
            .par_iter()
            .map(|spec| {
                read_manifest(spec, &root, load)
                    .map_err(|e| EntryFailed(EntrySource::of(&spec.identifier, &root)).mark(e))
            })
            .collect();
        let pending = read.into_iter().collect::<anyhow::Result<Vec<_>>>()?;
        let fetch = StoreFetch {
            store: &load.store,
            downloads: &load.downloads,
        };
        // Where the plugins' lazy assets are fetched to, when a run needs one.
        self.plugin_files.set_store(load.store.clone());
        self.load_manifest_plugins(pending, &load.platform, &fetch)
    }
}

/// Step 1 for one `plugins:` entry: its manifest read and checked, with the
/// base its relative urls resolve against.
fn read_manifest(
    spec: &config_yaml::PluginSpec,
    root: &Path,
    load: &PluginLoad,
) -> anyhow::Result<PendingPlugin> {
    let (manifest, base) = match &spec.identifier {
        config_yaml::PluginIdentifier::Url(url) => {
            let shown = hcore::redact::redact_url(url);
            // Refused at config parse too; a spec built in code reaches here.
            let Some(checksum) = spec.checksum.as_deref() else {
                anyhow::bail!(config_yaml::url_without_checksum_message(url));
            };
            let bytes = read_url_manifest(&load.store, &load.downloads, url, checksum)?;
            let manifest = manifest::parse_manifest_bytes(&bytes, &shown, ManifestOrigin::Url)?;
            (manifest, ManifestBase::Url(url.clone()))
        }
        config_yaml::PluginIdentifier::Path(p) => {
            let path = resolve_path(p, root);
            let src = path.display().to_string();
            let file = std::fs::File::open(&path)
                .with_context(|| format!("reading plugin manifest {src}"))?;
            let manifest = manifest::parse_manifest(file, &src, ManifestOrigin::Path)?;
            (manifest, ManifestBase::Path(path))
        }
        config_yaml::PluginIdentifier::Builtin(_) => {
            anyhow::bail!("internal: builtin plugin reached manifest loading")
        }
    };
    Ok(PendingPlugin {
        manifest,
        base,
        options: spec.options.clone(),
        remote_cache_writes: spec.remote_cache_writes,
    })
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

/// Removes the dylib cache heph kept before the plugin store,
/// `~/.heph/plugins/<os>-<arch>/` (keyed by URL, with checksum stamps beside
/// it). Returns whether there was one.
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
