//! The host side of a native plugin's `ctx.asset(name)`: one reader per
//! plugin instance, answering for that plugin's assets only.
//!
//! - **A start-up asset** answers from the plugin's tree, with no fetch.
//! - **A lazy stored asset** goes through the engine's [`AssetFetches`]: at
//!   most one fetch per engine per store key, shared by concurrent callers, a
//!   failure not kept, held until the engine ends (I5). The fetch runs off the
//!   async workers.
//! - **A `local` asset** is walked in place on every call, every listing held
//!   to the tree rules; its digests are the plugin's to compute (empty here).
//!
//! The reader holds the engine's state weakly: a handle the plugin keeps past
//! the engine's end answers with an error, and keeps nothing alive.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use anyhow::Context as _;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use hplugin_host::assets::{HostAssetFile, HostAssetTree, HostAssets};
use hplugin_store::{FILE_TOKEN, FileSource, HeldAsset, HttpSource, NodeKind, Source, check_tree};

use super::{LoadedPlugin, PluginFiles};
use crate::engine::plugin_host::{PluginAssets, TreeHold};
use crate::engine::plugin_load::stored_variant;
use crate::engine::plugin_manifest::ResolvedSource;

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
        let (variant, source) = {
            let selected = loaded
                .manifest
                .select_asset(&name, &loaded.platform, &loaded.base)
                .map_err(|err| anyhow::anyhow!("{err}"))?;
            let source: Arc<dyn Source> = match &selected.source {
                ResolvedSource::Local { path, .. } => {
                    let path = path.clone();
                    return local_tree(plugin, name, path).await;
                }
                ResolvedSource::Url(url) => Arc::new(HttpSource::new(url.fetch_url())),
                ResolvedSource::File { path, .. } => Arc::new(FileSource::new(path)),
            };
            let variant = stored_variant(selected.variant)
                .context("internal: a stored variant with no known encoding")?;
            (variant, source)
        };
        let fetch = files.upgrade().ok_or_else(gone)?.fetch(variant, source)?;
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
/// recorded files, or a file asset's one file, named by the asset rather
/// than by the store's fixed token (the entry stays name-free).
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

/// Every regular file under `root` (or `root` itself, for a file asset),
/// sorted by relpath bytes, with its exec bit. The whole listing is held to
/// the tree rules: no symlink or special file, UTF-8 names, no two paths one
/// after normalization and case folding.
fn walk_local(plugin: &str, name: &str, root: &Path) -> anyhow::Result<HostAssetTree> {
    use std::os::unix::fs::PermissionsExt as _;
    let meta = std::fs::symlink_metadata(root)
        .ok()
        .filter(|m| m.is_file() || m.is_dir())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "plugin {plugin} asset {name:?}: local asset ({}) is missing, or not a regular \
                 file or a directory",
                root.display()
            )
        })?;
    let exec = |m: &std::fs::Metadata| m.permissions().mode() & 0o111 != 0;
    if meta.is_file() {
        return Ok(HostAssetTree {
            root: root.to_path_buf(),
            is_file: true,
            files: vec![HostAssetFile {
                relpath: name.to_owned(),
                sha256: String::new(),
                executable: exec(&meta),
            }],
        });
    }
    let mut nodes: Vec<(String, NodeKind)> = Vec::new();
    let mut files = Vec::new();
    let mut dirs = vec![String::new()];
    while let Some(rel) = dirs.pop() {
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(&rel)
        };
        for entry in std::fs::read_dir(&dir).with_context(|| format!("list {}", dir.display()))? {
            let entry = entry.with_context(|| format!("list {}", dir.display()))?;
            let os_name = entry.file_name();
            let Some(entry_name) = os_name.to_str() else {
                let violation = hplugin_store::TreeViolation::NotUtf8 {
                    raw: os_name.as_encoded_bytes().to_vec(),
                };
                anyhow::bail!(local_refusal(plugin, name, root, &violation));
            };
            let relpath = if rel.is_empty() {
                entry_name.to_owned()
            } else {
                format!("{rel}/{entry_name}")
            };
            let meta = entry
                .metadata()
                .with_context(|| format!("stat {}", entry.path().display()))?;
            let ty = meta.file_type();
            let kind = if ty.is_file() {
                files.push(HostAssetFile {
                    relpath: relpath.clone(),
                    sha256: String::new(),
                    executable: exec(&meta),
                });
                NodeKind::File
            } else if ty.is_dir() {
                dirs.push(relpath.clone());
                NodeKind::Dir
            } else if ty.is_symlink() {
                NodeKind::Symlink
            } else {
                NodeKind::Other
            };
            nodes.push((relpath, kind));
        }
    }
    check_tree(nodes.iter().map(|(n, k)| (n.as_str(), *k)))
        .map_err(|v| anyhow::anyhow!(local_refusal(plugin, name, root, &v)))?;
    files.sort_unstable_by(|a, b| a.relpath.as_bytes().cmp(b.relpath.as_bytes()));
    Ok(HostAssetTree {
        root: root.to_path_buf(),
        is_file: false,
        files,
    })
}

/// A `local` asset directory that breaks the tree rules.
fn local_refusal(
    plugin: &str,
    name: &str,
    root: &Path,
    violation: &hplugin_store::TreeViolation,
) -> String {
    format!(
        "plugin {plugin} asset {name:?}: local asset directory ({}) {violation}",
        root.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `local` directory walk: files sorted by bytes, exec bits read, the
    /// tree rules held over the whole listing, and a file asset a one-file
    /// tree named by the asset.
    #[test]
    fn local_walk() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("t");
        std::fs::create_dir_all(root.join("b/c")).expect("mkdir");
        std::fs::write(root.join("b/c/x"), "x").expect("write");
        std::fs::write(root.join("a"), "a").expect("write");
        std::fs::write(root.join("B2"), "b").expect("write");
        std::fs::set_permissions(root.join("a"), std::fs::Permissions::from_mode(0o755))
            .expect("chmod");
        let tree = walk_local("p", "t", &root).expect("walk");
        let got: Vec<(&str, bool)> = tree
            .files
            .iter()
            .map(|f| (f.relpath.as_str(), f.executable))
            .collect();
        assert_eq!(got, [("B2", false), ("a", true), ("b/c/x", false)]);
        assert!(tree.files.iter().all(|f| f.sha256.is_empty()));
        assert!(!tree.is_file);

        let file = walk_local("p", "one", &root.join("a")).expect("file");
        assert_eq!(file.root, root.join("a"));
        assert!(file.is_file);
        assert_eq!(file.files.len(), 1);
        assert_eq!(file.files[0].relpath, "one");

        std::os::unix::fs::symlink("a", root.join("b/link")).expect("symlink");
        let err = walk_local("p", "t", &root).expect_err("symlink refused");
        assert!(
            format!("{err:#}").starts_with("plugin p asset \"t\": local asset directory ("),
            "{err:#}"
        );
    }
}
