//! Finding a `plugins:` entry by the name of its plugin, which only its
//! manifest has. For a command that takes one plugin and loads no other.

use std::path::Path;

use super::{PluginLoad, RefusedPlugin, all_failures, read_manifest, resolve_path};
use crate::engine::config_yaml::{PluginIdentifier, PluginSpec};
use crate::engine::plugin_manifest::{Manifest, ManifestBase};

/// A plugin with its manifest read, and how to load it.
#[derive(Debug)]
pub struct FoundPlugin {
    pub manifest: Manifest,
    /// What the manifest's relative urls resolve against.
    pub base: ManifestBase,
    /// The entry to load it with. A `path:` in it is absolute, so it works from
    /// any workspace.
    pub spec: PluginSpec,
}

/// A plugin that was looked for: found, or refused by what its manifest says.
pub type FoundOrRefused = Result<FoundPlugin, Box<RefusedPlugin>>;

impl PluginLoad {
    /// The manifest plugin called `name` among `plugins`, whose relative paths
    /// are from `root`. `None` when there is none. An entry whose manifest
    /// cannot be read might be the plugin, so it is an error when no other
    /// entry is. Fetches each `url:` manifest that is not in the store, but no
    /// asset.
    pub fn configured(
        &self,
        plugins: &[PluginSpec],
        root: &Path,
        name: &str,
    ) -> anyhow::Result<Option<FoundOrRefused>> {
        use rayon::prelude::*;

        let read: Vec<_> = (plugins.par_iter())
            .filter(|spec| !matches!(spec.identifier, PluginIdentifier::Builtin(_)))
            .map(|spec| (spec, read_manifest(spec, root, self)))
            .collect();
        let mut unread = Vec::new();
        for (spec, read) in read {
            let plugin = match read {
                Ok(Ok(plugin)) => plugin,
                Ok(Err(refused)) if refused.name == name => return Ok(Some(Err(refused))),
                Ok(Err(_)) => continue,
                Err(why) => {
                    unread.push(why);
                    continue;
                }
            };
            if plugin.manifest.name != name {
                continue;
            }
            let mut spec = spec.clone();
            if let PluginIdentifier::Path(path) = &mut spec.identifier {
                *path = resolve_path(path, root).display().to_string();
            }
            return Ok(Some(Ok(FoundPlugin {
                manifest: plugin.manifest,
                base: plugin.base,
                spec,
            })));
        }
        all_failures(unread)?;
        Ok(None)
    }
}
