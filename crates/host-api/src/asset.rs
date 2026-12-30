//! One asset of a guest ([`GuestAsset`]).

use crate::PluginTree;
use crate::tree::SharedPins;
use anyhow::ensure;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// One asset of a guest, for a host that needs a file on disk ([`root`](Self::root)) or the list of all
/// files ([`tree`](Self::tree)).
#[derive(Debug)]
pub struct GuestAsset(Files);

#[derive(Debug)]
enum Files {
    Listed(PluginTree),
    Unlisted(Unlisted),
}

/// A directory of the author's own, which nobody has listed yet. heph knows the rules that a published
/// plugin's files keep, and holds it to them. For heph's own crates.
#[doc(hidden)]
pub trait Directory: std::fmt::Debug + Send + Sync {
    /// Whether it has the file `relpath`. A file that breaks the rules is an error.
    fn has(&self, relpath: &str) -> anyhow::Result<bool>;

    /// All its files. An error if anything in it breaks the rules.
    fn list(&self) -> anyhow::Result<Vec<String>>;
}

/// It lists itself once, when somebody asks for all files. Until then each file is looked for alone.
#[derive(Debug)]
struct Unlisted {
    name: String,
    root: PathBuf,
    directory: Arc<dyn Directory>,
    pins: SharedPins,
    listed: OnceLock<PluginTree>,
    /// Whether a file was there when it was first asked for. The list has to agree: a driver may hash
    /// what is on it, and the guest has gone by these answers.
    answered: Mutex<BTreeMap<String, bool>>,
}

impl From<PluginTree> for GuestAsset {
    fn from(tree: PluginTree) -> Self {
        Self(Files::Listed(tree))
    }
}

impl GuestAsset {
    /// The directory `root`, which `directory` looks into. For heph's own crates.
    #[doc(hidden)]
    pub fn unlisted(name: impl Into<String>, root: PathBuf, directory: Arc<dyn Directory>) -> Self {
        Self(Files::Unlisted(Unlisted {
            name: name.into(),
            root,
            directory,
            pins: SharedPins::default(),
            listed: OnceLock::new(),
            answered: Mutex::default(),
        }))
    }

    /// The asset's name.
    pub fn name(&self) -> &str {
        match &self.0 {
            Files::Listed(tree) => tree.name(),
            Files::Unlisted(it) => &it.name,
        }
    }

    /// Whether it is one file rather than a directory.
    pub fn is_file(&self) -> bool {
        match &self.0 {
            Files::Listed(tree) => tree.is_file(),
            Files::Unlisted(_) => false,
        }
    }

    /// Its directory on disk, or the file itself. **Unverified**: see [`PluginTree::root`].
    pub fn root(&self) -> &Path {
        match &self.0 {
            Files::Listed(tree) => tree.root(),
            Files::Unlisted(it) => &it.root,
        }
    }

    /// It with all its files. This lists the directory of a `local` asset, and fails if anything in it
    /// could not be published ([`GuestFiles`](crate::GuestFiles)).
    pub fn tree(&self) -> anyhow::Result<&PluginTree> {
        match &self.0 {
            Files::Listed(tree) => Ok(tree),
            Files::Unlisted(it) => it.tree(),
        }
    }

    pub(crate) fn read(&self, relpath: &str) -> anyhow::Result<Vec<u8>> {
        match &self.0 {
            Files::Listed(tree) => tree.read(relpath),
            Files::Unlisted(it) => it.read(relpath),
        }
    }

    pub(crate) fn pin_with(&mut self, pins: &SharedPins) {
        let of = match &mut self.0 {
            Files::Listed(tree) => return tree.pin_with(pins),
            Files::Unlisted(it) => &mut it.pins,
        };
        *of = SharedPins::clone(pins);
    }
}

impl Unlisted {
    fn tree(&self) -> anyhow::Result<&PluginTree> {
        // Held meanwhile, so that no answer is given that the list is not compared with.
        let answered = self.answered.lock();
        let answered = answered.unwrap_or_else(PoisonError::into_inner);
        if let Some(tree) = self.listed.get() {
            return Ok(tree);
        }
        let tree = self.of(self.directory.list()?);
        for (file, had) in answered.iter() {
            ensure!(
                tree.has(file) == *had,
                "asset {}: file {file:?} was {} since the plugin was started; start heph again",
                self.name,
                if *had { "removed" } else { "added" }
            );
        }
        Ok(self.listed.get_or_init(|| tree))
    }

    fn read(&self, relpath: &str) -> anyhow::Result<Vec<u8>> {
        let mut answered = {
            let answered = self.answered.lock();
            answered.unwrap_or_else(PoisonError::into_inner)
        };
        if let Some(tree) = self.listed.get() {
            drop(answered);
            return tree.read(relpath);
        }
        // A look that fails says nothing of the file.
        let has = self.directory.has(relpath)?;
        answered.entry(relpath.to_owned()).or_insert(has);
        drop(answered);
        let file = has.then(|| relpath.to_owned());
        self.of(file).read(relpath)
    }

    /// The tree of these `files` of it.
    fn of(&self, files: impl IntoIterator<Item = String>) -> PluginTree {
        PluginTree::local(&self.name, self.root.clone(), files, &self.pins)
    }
}

#[cfg(test)]
mod tests;
