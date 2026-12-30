//! Which `plugins:` entry an error of a load belongs to, for whoever shows it
//! at the entry ([`PluginsNotLoaded`]).

use std::path::{Path, PathBuf};

use hcore::hmemoizer;
use hplugin::load_error::{NotLoadedEntry, PluginFileError, PluginsNotLoaded};

use super::manifest::{ManifestBase, ManifestOrigin, VariantSource, parse_manifest, url};
use super::resolve_path;
use crate::engine::config_yaml::{PluginIdentifier, PluginSpec};

/// What an entry names, as a load knows it once the entry is read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EntrySource {
    Builtin(String),
    Manifest(ManifestBase),
}

impl EntrySource {
    /// What `entry` names, under the workspace root `root`.
    pub(crate) fn of(entry: &PluginIdentifier, root: &Path) -> Self {
        match entry {
            PluginIdentifier::Builtin(name) => Self::Builtin(name.clone()),
            PluginIdentifier::Url(url) => Self::Manifest(ManifestBase::Url(url.clone())),
            PluginIdentifier::Path(p) => Self::Manifest(ManifestBase::Path(resolve_path(p, root))),
        }
    }
}

/// The error is one entry's: a context with no text.
#[derive(Debug)]
pub(crate) struct EntryFailed(pub(crate) EntrySource);

impl EntryFailed {
    /// `e`, which reads as before and is known to be the entry's.
    pub(crate) fn mark(self, e: anyhow::Error) -> anyhow::Error {
        hmemoizer::nest(e.context(self))
    }
}

impl std::fmt::Display for EntryFailed {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for EntryFailed {}

/// The error of a load of `plugins`, saying which entries failed and what to
/// watch for a change that mends it.
pub(crate) fn of_entries(e: anyhow::Error, plugins: &[PluginSpec], root: &Path) -> anyhow::Error {
    let mut entries = Vec::new();
    let _end = hmemoizer::walk::<std::convert::Infallible>(&e, &mut |frame| {
        if let Some(failed) = frame.downcast_ref::<EntryFailed>()
            && let Some(spec) = plugins
                .iter()
                .find(|s| EntrySource::of(&s.identifier, root) == failed.0)
        {
            entries.push(NotLoadedEntry {
                entry: spec.identifier.clone(),
                message: hmemoizer::chain_message(frame.level()),
                in_a_file: hmemoizer::find::<PluginFileError>(frame.level()).is_some(),
            });
        }
        std::ops::ControlFlow::Continue(())
    });
    PluginsNotLoaded {
        entries,
        local_paths: local_paths(plugins, root),
    }
    .mark(e)
}

/// The manifests of the `path:` entries, and the `local` assets of each that
/// can be read.
fn local_paths(plugins: &[PluginSpec], root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for spec in plugins {
        let PluginIdentifier::Path(p) = &spec.identifier else {
            continue;
        };
        let path = resolve_path(p, root);
        let manifest = std::fs::File::open(&path).ok().and_then(|f| {
            parse_manifest(f, &path.display().to_string(), ManifestOrigin::Path).ok()
        });
        let variants = manifest
            .iter()
            .flat_map(|m| m.assets.values())
            .flat_map(|asset| asset.variants());
        out.extend(variants.filter_map(|variant| match &variant.source {
            VariantSource::Local { path: local } => Some(url::resolve_local(local, &path)),
            VariantSource::Url { .. } => None,
        }));
        out.push(path);
    }
    out.sort();
    out.dedup();
    out
}
