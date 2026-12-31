//! The plugin that a host runs ([`Guest`]) and its files ([`GuestFiles`]).

use crate::tree::SharedPins;
use crate::{ComponentKind, GuestAsset, NoSuchFile, PluginTree};
use anyhow::{Context as _, bail};
use hmodel::plugin_path::PluginPath;
use hplugin::config::Options;
use hplugin::function::FunctionCaller;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

/// A plugin that a host runs.
#[derive(Clone)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Guest {
    pub files: GuestFiles,
    /// The plugin's `options:` in the workspace's configuration. A user may have written a secret
    /// there. One that can change an output goes into the driver's def hash, or into the runner's
    /// `fingerprint`.
    pub options: Options,
    pub workspace_root: PathBuf,
    /// A directory of the guest's own. heph creates it and never cleans it. Every version of the guest
    /// and every heph process in the workspace share it, at the same time. So name what you keep there
    /// after all that it depends on: the content that it came from, the build of the host, the platform
    /// and the settings.
    pub state_dir: PathBuf,
    pub walk_ignore: WalkIgnore,
    /// Calls the functions of any plugin. A component can keep it for later. A call fails until heph
    /// has loaded every plugin, so it always fails in [`Adapter::start`](crate::Adapter::start).
    pub functions: Arc<dyn FunctionCaller>,
}

impl Guest {
    /// For heph's own crates.
    #[doc(hidden)]
    pub fn new(
        files: GuestFiles,
        options: Options,
        workspace_root: PathBuf,
        state_dir: PathBuf,
        walk_ignore: WalkIgnore,
        functions: Arc<dyn FunctionCaller>,
    ) -> Self {
        Self {
            files,
            options,
            workspace_root,
            state_dir,
            walk_ignore,
            functions,
        }
    }

    /// The name that the guest is loaded under. Users reach its components by it.
    pub fn name(&self) -> &str {
        self.files.name()
    }

    /// Its version, for messages only.
    pub fn version(&self) -> &str {
        self.files.version()
    }

    /// What its manifest requires of the host. The host has already accepted it
    /// ([`Adapter::check_requires`](crate::Adapter::check_requires)).
    pub fn requires(&self) -> &serde_json::Value {
        self.files.requires()
    }

    /// The path that the manifest's `entries` have for `kind`, for [`GuestFiles::read`]. An error if
    /// they have none.
    pub fn entry(&self, kind: ComponentKind) -> anyhow::Result<&str> {
        self.files.entry(kind)
    }
}

impl std::fmt::Debug for Guest {
    /// Without the options' values, which may be secret.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Guest")
            .field("files", &self.files)
            .field("options", &self.options.keys().collect::<Vec<_>>())
            .field("workspace_root", &self.workspace_root)
            .field("state_dir", &self.state_dir)
            .field("walk_ignore", &self.walk_ignore)
            .finish_non_exhaustive()
    }
}

/// The directories and files that a walk of the workspace leaves out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WalkIgnore {
    /// These directories.
    pub dirs: Vec<PathBuf>,
    /// Any directory whose own name starts with one of these.
    pub dir_prefixes: Vec<String>,
    /// Patterns in the syntax of `wax`, matched against the path relative to the workspace root.
    ///
    /// - A pattern that ends in a plain name also keeps the walk out of a directory that it matches.
    /// - So does a pattern that ends in `/**` or `/**/*`, if it matches the directory without that end.
    /// - Any other pattern leaves out files only.
    ///
    /// `hwalk::Ignore::with_dir_prefixes` does all of this.
    pub globs: Vec<String>,
}

impl WalkIgnore {
    /// For heph's own crates.
    #[doc(hidden)]
    pub fn of(dirs: Vec<PathBuf>, dir_prefixes: Vec<String>, globs: Vec<String>) -> Self {
        Self {
            dirs,
            dir_prefixes,
            globs,
        }
    }
}

/// What a guest is made of: what its manifest says to the host, and the assets that its `entries`
/// name.
///
/// A file is named by its path in the plugin, as in the manifest: `<asset>`, or `<asset>/<path>` where
/// the asset is a directory or an archive. It must be spelled as on disk, with the same upper and lower
/// case.
///
/// While an author writes a plugin, an asset can be a directory of theirs (`local`), which can hold
/// anything. What could not be published is refused there too: a symlink, a socket, a name that is not
/// portable, two names that differ only in upper and lower case.
///
/// - [`read`](Self::read) checks only the file that it reads and the directories on its path.
/// - [`paths`](Self::paths) and [`GuestAsset::tree`] cover all files, so they fail if anything in the
///   directory could not be published. The author must move it out, or name a smaller directory in the
///   manifest.
/// - A host that is a plugin's library gets the list of all files with the guest. So heph refuses such
///   a guest before it reaches the host, whatever the host would have read.
///
/// A clone is the same guest, not a copy of its files.
#[derive(Clone)]
pub struct GuestFiles(Arc<Inner>);

struct Inner {
    name: String,
    version: String,
    requires: serde_json::Value,
    /// The key of each entry and its path, sorted by key.
    entries: Vec<(String, String)>,
    assets: BTreeMap<String, GuestAsset>,
}

impl GuestFiles {
    /// For heph's own crates. `assets` are the ones that `entries` name.
    #[doc(hidden)]
    pub fn new(
        name: impl Into<String>,
        version: impl Into<String>,
        requires: serde_json::Value,
        entries: impl IntoIterator<Item = (ComponentKind, String)>,
        assets: impl IntoIterator<Item = impl Into<GuestAsset>>,
    ) -> anyhow::Result<Self> {
        let entries = entries.into_iter();
        let entries = entries.map(|(kind, path)| (kind.key().to_owned(), path));
        Self::keyed(name, version, requires, entries, assets)
    }

    /// [`new`](Self::new) with the manifest's own keys. A later heph can pass a kind that is not known
    /// here.
    #[doc(hidden)]
    pub fn keyed(
        name: impl Into<String>,
        version: impl Into<String>,
        requires: serde_json::Value,
        entries: impl IntoIterator<Item = (String, String)>,
        assets: impl IntoIterator<Item = impl Into<GuestAsset>>,
    ) -> anyhow::Result<Self> {
        let mut entries: Vec<_> = entries.into_iter().collect();
        entries.sort_unstable();
        let next = entries.iter().skip(1);
        if let Some(((kind, _), _)) = entries.iter().zip(next).find(|(a, b)| a.0 == b.0) {
            bail!("the entry `{kind}` is there twice");
        }
        let mut by_name = BTreeMap::new();
        // Each guest has its own pins. A long-lived process, such as an editor's, can start an edited
        // guest again, and that guest must read its new files.
        let pins = SharedPins::default();
        for asset in assets {
            let mut asset: GuestAsset = asset.into();
            asset.pin_with(&pins);
            let before = by_name.insert(asset.name().to_owned(), asset);
            if let Some(before) = before {
                bail!("the asset {:?} is there twice", before.name());
            }
        }
        Ok(Self(Arc::new(Inner {
            name: name.into(),
            version: version.into(),
            requires,
            entries,
            assets: by_name,
        })))
    }

    /// The name that the guest is loaded under.
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// Its version, for messages only.
    pub fn version(&self) -> &str {
        &self.0.version
    }

    /// What its manifest requires of the host.
    pub fn requires(&self) -> &serde_json::Value {
        &self.0.requires
    }

    /// The path that the manifest's `entries` have for `kind`. An error if they have none.
    pub fn entry(&self, kind: ComponentKind) -> anyhow::Result<&str> {
        let mut entries = self.entries();
        let entry = entries.find_map(|(of, path)| (of == kind).then_some(path));
        entry.with_context(|| format!("plugin {} has no entry `{kind}` on this host", self.name()))
    }

    /// The manifest's `entries` that run on this host.
    pub fn entries(&self) -> impl Iterator<Item = (ComponentKind, &str)> {
        let entries = self.keyed_entries();
        entries.filter_map(|(kind, path)| Some((ComponentKind::from_key(kind)?, path)))
    }

    /// [`entries`](Self::entries) by the manifest's own keys. These include kinds that are newer than
    /// this host, which only a relay is ever given.
    pub fn keyed_entries(&self) -> impl Iterator<Item = (&str, &str)> {
        let entries = self.0.entries.iter();
        entries.map(|(kind, path)| (kind.as_str(), path.as_str()))
    }

    /// The assets that the entries name, by name, for a host that needs a file on disk.
    pub fn assets(&self) -> impl Iterator<Item = &GuestAsset> {
        self.0.assets.values()
    }

    /// The path of every file, sorted.
    pub fn paths(&self) -> anyhow::Result<impl Iterator<Item = String>> {
        let trees: anyhow::Result<Vec<_>> = self.assets().map(GuestAsset::tree).collect();
        let listing = || format!("listing the files of plugin {}", self.name());
        let trees = trees.with_context(listing)?.into_iter();
        Ok(trees.flat_map(|tree| tree.files().map(|file| path_of(tree, file))))
    }

    /// The content of the file `path`, checked. The read fails if the file differs from the published
    /// one. It also fails if a file of a `local` asset has changed since an earlier read or digest of
    /// it. If the file is not there, the error has a [`NoSuchFile`].
    pub fn read(&self, path: &str) -> anyhow::Result<Vec<u8>> {
        let (asset, file) = self.file(path)?;
        asset
            .read(&file)
            .with_context(|| format!("reading {path:?} of plugin {}", self.name()))
    }

    /// [`read`](Self::read), for a file that is UTF-8.
    pub fn read_text(&self, path: &str) -> anyhow::Result<String> {
        let text = String::from_utf8(self.read(path)?);
        text.with_context(|| format!("{path:?} of plugin {} is not UTF-8", self.name()))
    }

    /// The asset that has the file `path`, and the file's path within it.
    fn file(&self, path: &str) -> anyhow::Result<(&GuestAsset, String)> {
        let plugin = self.name();
        let parsed = PluginPath::parse(path)
            .map_err(|why| anyhow::anyhow!("plugin {plugin} has no file {path:?}: {why}"))?;
        let asset = parsed.asset();
        let none = || NoSuchFile::Asset {
            plugin: plugin.to_owned(),
            path: path.to_owned(),
            asset: asset.to_owned(),
        };
        let tree = self.0.assets.get(asset).ok_or_else(none)?;
        let file = match (tree.is_file(), parsed.relpath()) {
            (true, None) => asset,
            (false, Some(file)) => file,
            (true, Some(_)) => bail!("plugin {plugin} has no file {path:?}: {asset:?} is a file"),
            (false, None) => bail!("{path:?} of plugin {plugin} is a directory, not a file"),
        };
        Ok((tree, file.to_owned()))
    }
}

impl std::fmt::Debug for GuestFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let assets: Vec<_> = self.assets().map(GuestAsset::name).collect();
        f.debug_struct("GuestFiles")
            .field("name", &self.0.name)
            .field("version", &self.0.version)
            .field("entries", &self.0.entries)
            .field("assets", &assets)
            .finish_non_exhaustive()
    }
}

/// The path within the plugin of the file `file` of `tree`.
fn path_of(tree: &PluginTree, file: &str) -> String {
    match tree.is_file() {
        true => tree.name().to_owned(),
        false => format!("{}/{file}", tree.name()),
    }
}

#[cfg(test)]
mod tests;
