//! Turns a host that is linked into heph into the [`PluginHost`] that the engine uses. The host
//! implements [`Adapter`], as every host does. For a host in a plugin's library,
//! [`behind`](crate::behind) does this.

use crate::config::{SKIP_DIR_PREFIXES, state_dir};
use crate::host::{FileError, HostedEntry, HostedSource, PluginAssets, PluginHost, TreeHold};
use crate::local_tree::walk_local;
use crate::parts::{ComponentKind, PluginDriver, PluginInit, PluginParts};
use anyhow::{Context as _, bail};
use host_api::{
    Adapter, AdapterHost, ComponentParts, Directory, Guest, GuestAsset, GuestFiles, PluginTree,
    WalkIgnore,
};
use hplugin_store::{DecodedFile, FILE_TOKEN};
use plugin_abi::convert::asset::{Asset, Entry, Facts};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;

impl PluginParts {
    /// Adds `adapter`, reachable as `<plugin>.<name>` by the name it gives. Fails if what it says of
    /// itself is not valid, as the SDK does for a plugin's adapter.
    pub fn with_adapter(self, adapter: Arc<dyn Adapter>) -> anyhow::Result<Self> {
        let host = AdapterHost::new(adapter)?;
        let name = host.info().name.clone();
        Ok(self.with_host(name, Arc::new(Linked(host))))
    }
}

struct Linked(AdapterHost);

impl PluginHost for Linked {
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        Ok(self.0.check_requires(plugin, requires)?)
    }

    fn components(&self) -> &[ComponentKind] {
        &self.0.info().kinds
    }

    fn requires_summary(&self) -> String {
        self.0.info().requires_summary.clone()
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        Ok(parts(self.0.start(guest(init, source)?)?))
    }
}

fn guest(init: &PluginInit, source: HostedSource) -> anyhow::Result<Guest> {
    let PluginInit {
        name,
        root,
        home,
        skip_dirs,
        skip_globs,
        functions,
        // No host gets these, because a host in a library cannot have them.
        walker: _,
        codegen_index: _,
        runtime: _,
        drivers: _,
    } = init;
    let HostedSource {
        version,
        requires,
        tree,
        entries,
        options,
        // The engine's messages have it.
        manifest: _,
        // All that the guest is started from is in `tree`.
        assets: _,
    } = source;
    let state_dir = state_dir(home, name)?;
    std::fs::create_dir_all(&state_dir)
        .with_context(|| format!("making the plugin's directory {}", state_dir.display()))?;
    let prefixes = SKIP_DIR_PREFIXES.iter().map(|&it| it.to_owned()).collect();
    Ok(Guest::new(
        guest_files(name, &version, requires, &entries, &tree)?,
        options,
        root.clone(),
        state_dir,
        WalkIgnore::of(skip_dirs.clone(), prefixes, skip_globs.clone()),
        Arc::<hplugin::function::FunctionSlot>::clone(functions),
    ))
}

/// The files of the plugin `name` for the host that runs its `entries`: the assets of `tree` that these
/// entries name. The assets of its entries on other hosts are left out, as they are for a host in a
/// library ([`behind`](crate::behind)). The digest is in keys, so it must not depend on where the host is.
pub fn guest_files(
    name: &str,
    version: &str,
    requires: serde_json::Value,
    entries: &[HostedEntry],
    tree: &Arc<PluginAssets>,
) -> anyhow::Result<GuestFiles> {
    let assets: BTreeSet<&str> = entries.iter().map(|entry| entry.path.asset()).collect();
    let entries = entries.iter();
    let entries = entries.map(|entry| (entry.kind, entry.path.to_string()));
    let assets = assets.into_iter().map(|of| asset(name, of, tree));
    let assets = assets.collect::<anyhow::Result<Vec<_>>>()?;
    GuestFiles::new(name, version, requires, entries, assets)
}

fn asset(plugin: &str, name: &str, tree: &Arc<PluginAssets>) -> anyhow::Result<GuestAsset> {
    let hold = tree.get(name).context("the asset was not fetched")?;
    let facts = |file: &DecodedFile| Facts {
        sha256: Some(file.sha256),
        executable: file.executable,
    };
    let asset = match hold {
        TreeHold::Stored(held) if held.is_archive() => Asset::Directory {
            root: held.dir().to_path_buf(),
            files: held
                .files()
                .iter()
                .map(|file| Entry {
                    path: file.relpath.clone(),
                    facts: facts(file),
                })
                .collect(),
        },
        TreeHold::Stored(held) => {
            let file = held.file(FILE_TOKEN);
            let file = file.with_context(|| format!("the stored asset {name:?} has no file"))?;
            Asset::File {
                path: held.path_of(file),
                facts: facts(file),
            }
        }
        TreeHold::Local(root) => {
            let kind = std::fs::symlink_metadata(root).map(|it| it.file_type());
            let kind = kind.with_context(|| format!("reading the local asset {name:?}"))?;
            if kind.is_dir() {
                let directory = Local {
                    plugin: plugin.to_owned(),
                    asset: name.to_owned(),
                    root: root.clone(),
                    tree: Arc::clone(tree),
                };
                let directory = Arc::new(directory);
                return Ok(GuestAsset::unlisted(name, root.clone(), directory));
            }
            if !kind.is_file() {
                bail!("the local asset {name:?} is neither a regular file nor a directory");
            }
            Asset::File {
                path: root.clone(),
                facts: Facts {
                    sha256: None,
                    executable: false,
                },
            }
        }
    };
    let tree = PluginTree::from_asset(name, asset)?;
    Ok(tree.without_root_in_errors().into())
}

/// A `local` directory of a plugin.
#[derive(Debug)]
struct Local {
    plugin: String,
    asset: String,
    root: PathBuf,
    tree: Arc<PluginAssets>,
}

impl Directory for Local {
    fn has(&self, relpath: &str) -> anyhow::Result<bool> {
        match self.tree.file(&format!("{}/{relpath}", self.asset)) {
            Ok(_) => Ok(true),
            Err(FileError::Missing | FileError::NotStartup { .. }) => Ok(false),
            Err(FileError::Other(why)) => Err(why),
        }
    }

    fn list(&self) -> anyhow::Result<Vec<String>> {
        let tree = walk_local(&self.plugin, &self.asset, &self.root)?;
        Ok(tree.files.into_iter().map(|file| file.relpath).collect())
    }
}

/// Every field by its name, on both sides, so that a new kind does not compile until it is here.
fn parts(made: ComponentParts) -> PluginParts {
    let ComponentParts {
        drivers,
        functions,
        provider,
        hooks,
        runners,
        presenters,
        credentials,
        sources,
        cache_backends,
    } = made;
    PluginParts {
        provider,
        drivers: drivers.into_iter().map(PluginDriver::Managed).collect(),
        functions,
        hooks,
        runners,
        presenters,
        credential_decl: credentials,
        sources,
        cache_backends,
        // An adapter runs no plugin that has one.
        hosts: Vec::new(),
        // Its components are heph's own objects: nothing has to outlive them.
        holds: Vec::new(),
        // Both sides are one build, so each knows every kind.
        left_out: Vec::new(),
        connections: Vec::new(),
    }
}

#[cfg(test)]
mod tests;
