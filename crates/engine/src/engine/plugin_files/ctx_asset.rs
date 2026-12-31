//! The host side of a native plugin's `ctx.asset(name)`: one reader per
//! plugin instance, answering for that plugin's assets only.
//!
//! - **A start-up asset** is read from the plugin's tree, with no fetch.
//! - **A lazy stored asset** goes through the engine's [`AssetFetches`]: at
//!   most one fetch per engine per store key, shared by concurrent callers. A
//!   failure is not kept. A fetched asset is held until the engine ends, so no
//!   `gc` removes it before then. The fetch runs off the async workers.
//! - **A `local` asset** is walked in place on every call, and every listing
//!   must follow the tree rules. Its digests are empty here: the plugin
//!   computes them.
//!
//! The reader holds the engine's state weakly: a handle the plugin keeps past
//! the engine's end answers with an error, and keeps nothing alive.

use std::path::PathBuf;
use std::sync::{Arc, Weak};

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use hplugin_runtime::assets::{HostAssetFile, HostAssetTree, HostAssets};
use hplugin_runtime::local_tree::walk_local;
use hplugin_store::{FILE_TOKEN, HeldAsset};

use super::fetches::Lazy;
use super::{LoadedPlugin, PluginFiles};
use crate::engine::plugin_host::{PluginAssets, TreeHold};
use crate::engine::plugin_load::stored_variant;

/// One plugin's `ctx.asset` answers.
pub(crate) struct PluginAssetReader {
    plugin: String,
    loaded: Arc<LoadedPlugin>,
    tree: Weak<PluginAssets>,
    files: Weak<PluginFiles>,
}

impl std::fmt::Debug for PluginAssetReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PluginAssetReader")
            .field("plugin", &self.plugin)
            .finish_non_exhaustive()
    }
}

impl PluginAssetReader {
    pub(crate) fn new(
        plugin: String,
        loaded: Arc<LoadedPlugin>,
        tree: &Arc<PluginAssets>,
        files: &Arc<PluginFiles>,
    ) -> Self {
        Self {
            plugin,
            loaded,
            tree: Arc::downgrade(tree),
            files: Arc::downgrade(files),
        }
    }

    async fn read(
        plugin: String,
        loaded: Arc<LoadedPlugin>,
        tree: Weak<PluginAssets>,
        files: Weak<PluginFiles>,
        name: String,
    ) -> anyhow::Result<HostAssetTree> {
        if !loaded.manifest.assets.contains_key(&name) {
            anyhow::bail!("plugin {plugin} has no asset {name:?}");
        }
        let gone =
            || anyhow::anyhow!("reading plugin {plugin} asset {name:?}: the engine has ended");
        let local = {
            let tree = tree.upgrade().ok_or_else(gone)?;
            match tree.get(&name) {
                Some(TreeHold::Stored(held)) => return Ok(stored_tree(held, &name)),
                Some(TreeHold::Local(path)) => Some(path.clone()),
                None => None,
            }
        };
        if let Some(path) = local {
            return local_tree(plugin, name, path).await;
        }
        // Selected as the asset's file targets select it (`PluginFiles::plan`).
        let (variant, lazy) = {
            let selected = loaded
                .manifest
                .select_asset(&name, &loaded.platform, &loaded.base)
                .map_err(|err| anyhow::anyhow!("{err}"))?;
            let lazy = match Lazy::new(&plugin, &name, &selected.source) {
                Ok(lazy) => lazy,
                Err(path) => return local_tree(plugin, name, path).await,
            };
            let variant = stored_variant(selected.variant)
                .context("internal: a stored variant with no known encoding")?;
            (variant, lazy)
        };
        let fetch = files.upgrade().ok_or_else(gone)?.fetch(variant, lazy)?;
        let held = fetch
            .await
            .with_context(|| format!("fetching plugin {plugin} asset {name}"))?;
        Ok(stored_tree(&held, &name))
    }
}

impl HostAssets for PluginAssetReader {
    fn asset(&self, name: &str) -> BoxFuture<'static, anyhow::Result<HostAssetTree>> {
        Self::read(
            self.plugin.clone(),
            Arc::clone(&self.loaded),
            Weak::clone(&self.tree),
            Weak::clone(&self.files),
            name.to_owned(),
        )
        .boxed()
    }
}

/// A stored asset as the plugin sees it: an archive's directory and its
/// recorded files, or a file asset's one file. That file is named by the
/// asset, because the store entry holds only a fixed token for it.
fn stored_tree(held: &HeldAsset, name: &str) -> HostAssetTree {
    let file = |relpath: String, f: &hplugin_store::DecodedFile| HostAssetFile {
        relpath,
        sha256: hex::encode(f.sha256),
        executable: f.executable,
    };
    if held.is_archive() {
        return HostAssetTree {
            root: held.dir().to_path_buf(),
            is_file: false,
            files: held
                .files()
                .iter()
                .map(|f| file(f.relpath.clone(), f))
                .collect(),
        };
    }
    match held.file(FILE_TOKEN) {
        Some(f) => HostAssetTree {
            root: held.path_of(f),
            is_file: true,
            files: vec![file(name.to_owned(), f)],
        },
        // A file entry always records its token; an entry without one
        // answers as an empty tree rather than a path that is not there.
        None => HostAssetTree {
            root: held.dir().to_path_buf(),
            is_file: false,
            files: Vec::new(),
        },
    }
}

/// A `local` asset, walked now, off the async workers.
async fn local_tree(plugin: String, name: String, root: PathBuf) -> anyhow::Result<HostAssetTree> {
    hcore::blocking::run(move || walk_local(&plugin, &name, &root)).await
}
