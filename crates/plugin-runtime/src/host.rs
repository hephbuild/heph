//! Plugin hosts: the component that turns a manifest plugin's entries into
//! [`PluginParts`]. A plugin provides one with [`PluginParts::with_host`]. This
//! is all that a host and heph's engine know of each other.

use crate::assets::HostAssets;
use crate::parts::{ComponentKind, PluginInit, PluginParts};
use hconfig::Options;
use hmodel::plugin_path::PluginPath;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub use host_api::RequiresError;

/// Runs a manifest plugin's entries. A plugin's, from [`PluginParts::hosts`],
/// is `<plugin>.<local>`; the engine's own is `core.native`.
pub trait PluginHost: Send + Sync {
    /// Accepts or refuses a manifest's `host.requires` for `plugin`, before
    /// any asset is fetched. The engine puts `plugin "x" 1.4.0 (manifest <src>)`
    /// in front of the message, so start it with `requires`. For a
    /// [`RequiresError::Misshapen`], the engine reports an error in the manifest
    /// and leaves out the plugin's version, which is not at fault.
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()>;

    /// The kinds this host can produce; each entry it runs is one of them.
    fn components(&self) -> &[ComponentKind];

    /// The `requires` that this host accepts, such as `protocol 1 to 3` or
    /// `API level 1`. The error for an unknown host shows it in its list of
    /// registered hosts.
    fn requires_summary(&self) -> String;

    /// The optional parts of heph's plugin protocol that work between heph and a
    /// guest, sorted. `None` for a host that makes its guests' components itself,
    /// because they have what the host has.
    fn carries(&self) -> Option<Vec<&str>> {
        None
    }

    /// Builds one plugin's parts from the entries it runs on this host. Called
    /// once per plugin on each host the plugin uses; every asset an entry
    /// names is already fetched into `source.tree`.
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts>;
}

/// Why a guest is not loaded, as a complete message for the user. It names the
/// guest and its host, and says what to do. `cause` is the error itself.
#[derive(Debug)]
pub struct GuestFailed {
    pub message: String,
    pub cause: anyhow::Error,
}

impl std::fmt::Display for GuestFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

// It reports no source, because the message already has the words of `cause`.
impl std::error::Error for GuestFailed {}

/// A host a plugin registers: reachable as `<plugin>.<local>`.
pub struct HostDef {
    pub local: String,
    pub host: Arc<dyn PluginHost>,
}

/// What a host is given to instantiate one plugin.
pub struct HostedSource {
    /// Informational: messages only, never hashed.
    pub version: String,
    /// What the manifest says it requires of this host, which has accepted it
    /// ([`PluginHost::check_requires`]).
    pub requires: serde_json::Value,
    /// The plugin's whole tree, shared by every host of the plugin.
    pub tree: Arc<PluginAssets>,
    /// Only the entries this host runs, in kind order.
    pub entries: Vec<HostedEntry>,
    /// The `.hephconfig` entry's `options`.
    pub options: Options,
    /// The manifest as messages name it.
    pub manifest: String,
    /// Answers the plugin's in-process asset reads (`ctx.asset`). Start-up
    /// assets come from `tree`, and a lazy one is fetched once per engine. It
    /// holds the engine's state weakly, so a plugin that keeps it after the
    /// engine is gone does not keep that state alive.
    pub assets: Arc<dyn HostAssets>,
}

/// One entry a host runs: the kind and the plugin path serving it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedEntry {
    pub kind: ComponentKind,
    pub path: PluginPath,
}

/// What keeps one asset of a plugin's tree usable: a hold on its store entry,
/// so no gc removes it, or, for a `local` asset, its path alone.
#[derive(Debug)]
pub enum TreeHold {
    Stored(hplugin_store::HeldAsset),
    Local(PathBuf),
}

impl TreeHold {
    /// Where a file of the asset is on disk. `relpath` is `None` for a file
    /// asset. For a stored asset, `relpath` must match a name in the recorded
    /// file list byte for byte, and the filesystem is never asked. For a
    /// `local` asset, the path is only joined.
    pub fn path_of(&self, relpath: Option<&str>) -> Option<PathBuf> {
        match self {
            Self::Stored(held) => {
                let relpath = match (held.is_archive(), relpath) {
                    (false, None) => hplugin_store::FILE_TOKEN,
                    (true, Some(rel)) => rel,
                    _ => return None,
                };
                held.file(relpath).map(|f| held.path_of(f))
            }
            Self::Local(path) => Some(match relpath {
                None => path.clone(),
                Some(rel) => path.join(rel),
            }),
        }
    }

    /// The asset's root: the store entry's directory, or the `local` path.
    pub fn root(&self) -> &Path {
        match self {
            Self::Stored(held) => held.dir(),
            Self::Local(path) => path,
        }
    }
}

/// A plugin's tree: it maps each fetched asset's name to its [`TreeHold`]. The
/// assets are never merged into one directory. The engine keeps the tree beside
/// the plugin's `PluginInfo`, so every asset stays held for the plugin's life.
#[derive(Debug, Default)]
pub struct PluginAssets {
    assets: BTreeMap<String, TreeHold>,
}

impl PluginAssets {
    pub fn new(assets: BTreeMap<String, TreeHold>) -> Self {
        Self { assets }
    }

    pub fn get(&self, asset: &str) -> Option<&TreeHold> {
        self.assets.get(asset)
    }

    /// The fetched asset names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.assets.keys().map(String::as_str)
    }

    /// Where `path` is on disk, if its asset is fetched and, for a stored
    /// asset, records it.
    pub fn path_of(&self, path: &PluginPath) -> Option<PathBuf> {
        self.get(path.asset())?.path_of(path.relpath())
    }

    /// The file on disk that the plugin path `path` names. For a stored asset,
    /// the name must match the recorded file list byte for byte. For a `local`
    /// asset, each component of the path is checked against the same tree rules.
    /// No error names a path on disk.
    pub fn file(&self, path: &str) -> Result<PathBuf, FileError> {
        let parsed = PluginPath::parse(path).map_err(|e| FileError::Other(anyhow::anyhow!(e)))?;
        let hold = self
            .get(parsed.asset())
            .ok_or_else(|| FileError::NotStartup {
                asset: parsed.asset().to_owned(),
            })?;
        match hold {
            TreeHold::Stored(_) => hold.path_of(parsed.relpath()).ok_or(FileError::Missing),
            TreeHold::Local(root) => local_file(root, parsed.relpath()),
        }
    }
}

/// Why the host could not read a plugin path.
#[derive(Debug)]
pub enum FileError {
    /// The path's asset is not in the start-up tree: lazy, or not in the
    /// manifest at all (the tree cannot tell the two apart).
    NotStartup { asset: String },
    /// The asset has no file at that path, byte for byte.
    Missing,
    /// Any other failure, such as a broken tree rule or an IO error. The
    /// message is ready for the user.
    Other(anyhow::Error),
}

/// The file `relpath` of the `local` asset at `root`. `None` means that the
/// asset is the file. The rules are those of a stored asset: a portable name, no
/// symlink, and a regular file. Every component must also be spelled exactly as
/// on disk, because a case-insensitive filesystem opens `Functions.star` for
/// `functions.star`.
fn local_file(root: &Path, relpath: Option<&str>) -> Result<PathBuf, FileError> {
    let other = |m: String| FileError::Other(anyhow::anyhow!(m));
    let Some(rel) = relpath else {
        let meta = std::fs::symlink_metadata(root)
            .map_err(|e| other(format!("reading the local asset: {e}")))?;
        if !meta.is_file() {
            return Err(other("the local asset is not a regular file".to_owned()));
        }
        return Ok(root.to_path_buf());
    };
    hplugin_store::check_tree([(rel, hplugin_store::NodeKind::File)])
        .map_err(|v| other(format!("{rel}: {v}")))?;
    let mut at = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    while let Some(name) = parts.next() {
        let listed = std::fs::read_dir(&at)
            .map_err(|e| other(format!("listing {rel}: {e}")))?
            .filter_map(Result::ok)
            .any(|entry| entry.file_name() == name);
        if !listed {
            return Err(FileError::Missing);
        }
        at.push(name);
        let meta =
            std::fs::symlink_metadata(&at).map_err(|e| other(format!("reading {rel}: {e}")))?;
        if meta.file_type().is_symlink() {
            return Err(other(format!(
                "{rel}: {name} is a symlink; a plugin tree holds none"
            )));
        }
        let last = parts.peek().is_none();
        if (last && !meta.is_file()) || (!last && !meta.is_dir()) {
            return Err(FileError::Missing);
        }
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lazy asset, a near-miss case and a symlink in a `local` tree are
    /// refused on every filesystem.
    #[test]
    fn a_local_tree_is_read_under_the_rules_of_a_stored_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("lib")).unwrap();
        std::fs::write(dir.path().join("functions.star"), "").unwrap();
        std::fs::write(dir.path().join("lib/x.star"), "").unwrap();
        let tree = PluginAssets::new(BTreeMap::from([(
            "src".to_owned(),
            TreeHold::Local(dir.path().to_path_buf()),
        )]));
        let file = |path: &str| {
            tree.file(path).map_err(|e| match e {
                FileError::NotStartup { asset } => format!("not startup: {asset}"),
                FileError::Missing => "missing".to_owned(),
                FileError::Other(e) => format!("{e:#}"),
            })
        };

        assert_eq!(
            file("src/lib/x.star").unwrap(),
            dir.path().join("lib/x.star")
        );
        assert_eq!(file("docs/x.star").unwrap_err(), "not startup: docs");
        assert_eq!(file("src/Functions.star").unwrap_err(), "missing");
        assert_eq!(file("src/LIB/x.star").unwrap_err(), "missing");
        assert_eq!(file("src/lib").unwrap_err(), "missing");
        std::os::unix::fs::symlink("functions.star", dir.path().join("link.star")).unwrap();
        let err = file("src/link.star").unwrap_err();
        assert!(err.contains("is a symlink"), "{err}");
    }
}
