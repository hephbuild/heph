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
    /// A directory of the guest's own. heph has made it and never cleans it. Every version of the
    /// guest, and every heph process at work in the workspace, has the same one at the same time. So
    /// what you keep there has a name made of all that it depends on: the content that it came from,
    /// the build of the host, the platform and the settings.
    pub state_dir: PathBuf,
    pub walk_ignore: WalkIgnore,
    /// Calls the functions of any plugin, for a component to keep: until heph has loaded every plugin
    /// a call fails, and so in [`Adapter::start`](crate::Adapter::start).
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

    /// What its manifest requires of the host, which has said that it fits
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

/// Where a walk of the workspace does not go.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct WalkIgnore {
    /// These directories.
    pub dirs: Vec<PathBuf>,
    /// Any directory whose own name starts with one of these.
    pub dir_prefixes: Vec<String>,
    /// What one of these patterns matches, tried on the path relative to the workspace root, in the
    /// syntax of `wax`. A directory is not entered if one matches it that ends in a plain name, or if
    /// one that ends in `/**` or `/**/*` matches it without that end; any other pattern leaves out
    /// files only. `hwalk::Ignore::with_dir_prefixes` does all of this.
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
/// the asset is a directory or an archive. It has to be spelled as on disk, upper and lower case too.
///
/// While somebody writes a plugin, an asset can be a directory of theirs (`local`), where anything may
/// lie. What could not be published is refused there too: a symlink, a socket, a name that is not
/// portable, two names that differ in upper and lower case only.
///
/// - [`read`](Self::read) refuses the one file, and the directories on its way.
/// - [`paths`](Self::paths) and [`GuestAsset::tree`] are about all files, so they fail if there is
///   anything of the kind anywhere in the directory. Its author has to move it out, or to name a
///   smaller directory in the manifest.
/// - A host that is a plugin's library gets the list of all files with the guest. So heph refuses such
///   a guest before the host hears of it, whatever the host would have read.
///
/// A clone is the same guest, not a copy of its files.
#[derive(Clone)]
pub struct GuestFiles(Arc<Inner>);

struct Inner {
    name: String,
    version: String,
    requires: serde_json::Value,
    /// By their keys.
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

    /// [`new`](Self::new), where a later heph may have a kind that is not known here.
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
        // Its own, so that an edited guest that is started again in the same process, as an editor's is,
        // reads its new files.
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

    /// [`entries`](Self::entries) by the manifest's own keys. Those of kinds that came after this host
    /// was built are here too: only a relay is ever given one.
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

    /// The content of the file `path`. It is checked: a file that is no longer what the plugin was
    /// published with fails, and so does a file of a `local` asset that has changed since an earlier
    /// read or digest of it. The error of a file that is not there has a [`NoSuchFile`].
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

/// The path in the plugin of `file` of `tree`.
fn path_of(tree: &PluginTree, file: &str) -> String {
    match tree.is_file() {
        true => tree.name().to_owned(),
        false => format!("{}/{file}", tree.name()),
    }
}

#[cfg(test)]
mod tests;
