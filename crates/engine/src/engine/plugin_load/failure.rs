//! Which `plugins:` entry an error of a load belongs to, so that a caller can
//! show it at the entry ([`PluginsNotLoaded`]).

use std::path::{Path, PathBuf};

use hcore::hmemoizer;
use hplugin::load_error::{NotLoadedEntry, PluginFileError, PluginsNotLoaded};

use super::manifest::{ManifestOrigin, VariantSource, parse_manifest, url};
use super::resolve_path;
use crate::engine::config_yaml::{PluginIdentifier, PluginSpec};

/// Marks an error as that of the entry at this place among the config's
/// `plugins:`. It is an error context with no text.
#[derive(Debug)]
pub(crate) struct EntryFailed(pub(crate) usize);

impl EntryFailed {
    /// `e` with the same text, marked as the entry's.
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

/// The error of a load of `plugins`. It says which entries failed, and which
/// files to watch for a change that fixes them.
pub(crate) fn of_entries(e: anyhow::Error, plugins: &[PluginSpec], root: &Path) -> anyhow::Error {
    let mut entries = Vec::new();
    let _end = hmemoizer::walk::<std::convert::Infallible>(&e, &mut |frame| {
        if let Some(failed) = frame.downcast_ref::<EntryFailed>()
            && let Some(spec) = plugins.get(failed.0)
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
