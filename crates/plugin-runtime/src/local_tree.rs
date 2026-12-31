//! Lists all files of a `local` asset, under the same rules as a stored asset.

use crate::assets::{HostAssetFile, HostAssetTree};
use anyhow::Context as _;
use hplugin_store::{NodeKind, check_tree};
use std::path::Path;

/// Every regular file under `root` (or `root` itself, for a file asset),
/// sorted by relpath bytes, with its exec bit. The whole listing must follow
/// the tree rules: no symlink or special file, UTF-8 names, and no two paths
/// that become equal after normalization and case folding.
pub fn walk_local(plugin: &str, name: &str, root: &Path) -> anyhow::Result<HostAssetTree> {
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

    /// A walk of a `local` directory sorts the files by bytes, reads their exec
    /// bits and applies the tree rules to the whole listing. A file asset gives
    /// a tree of one file, named by the asset.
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
