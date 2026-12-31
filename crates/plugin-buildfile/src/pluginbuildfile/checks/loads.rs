//! The parse-only `load()` walk behind `build-lint-check`.
//!
//! It parses a package's BUILD files and everything they `load()`,
//! transitively, without evaluating any of them, and resolves every edge
//! through evaluation's own resolver ([`resolve_load`]). The provider runs it
//! once per check target `get`, so three times per package when all three
//! checks resolve.
//!
//! The provider gives the edges to the lint driver in its def, and the driver
//! never resolves a load. The sandbox stages read-only inputs as symlinked
//! subtrees, which [`find_build_files`](super::super::run_file::find_build_files)
//! skips. The same resolver would give a different answer there.
//!
//! A walk is not cached: each one stats its files and resolves its edges
//! again. Only what a parse gave is shared between walks ([`ParsedLoads`]).
//!
//! Every path in a [`LoadWalk`] is workspace-relative, `/`-separated UTF-8,
//! and every collection is ordered, so the walk serializes and hashes
//! deterministically.

use crate::pluginbuildfile::run_file::{
    Resolved, find_build_files, load_cycle, parse_build_file, resolve_load,
};
use anyhow::Context;
use hmodel::htaddr::Addr;
use hwalk::{CachedWalker, FileStamp};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

/// What one `load()` string in a file resolved to: [`Resolved`] with
/// workspace-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum LoadEdge {
    /// One file, evaluated in `pkg`.
    File { path: String, pkg: String },
    /// A directory's BUILD files (sorted, non-empty), evaluated in `pkg` and
    /// merged in this order, as evaluation merges them.
    Dir {
        dir: String,
        pkg: String,
        files: Vec<String>,
    },
}

impl LoadEdge {
    /// The files the load reads, in merge order.
    pub(crate) fn files(&self) -> impl Iterator<Item = &str> {
        let files: &[String] = match self {
            Self::File { path, .. } => std::slice::from_ref(path),
            Self::Dir { files, .. } => files,
        };
        files.iter().map(String::as_str)
    }

    /// The package the loaded files are evaluated in.
    #[cfg(test)]
    pub(crate) fn pkg(&self) -> &str {
        match self {
            Self::File { pkg, .. } | Self::Dir { pkg, .. } => pkg,
        }
    }
}

/// One file the walk reached.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct WalkedFile {
    /// The package the file is evaluated in: the workspace-relative directory
    /// holding it, so a `./` load in it resolves against that directory.
    pub pkg: String,
    /// Each distinct `load()` string in the file, literally as written, and
    /// what it resolved to.
    pub loads: BTreeMap<String, LoadEdge>,
    /// The path is a symbolic link. No package owns a linked file, so none
    /// formats it or reports it: its target may be outside the workspace, or
    /// be a file of another package. It is still read, and its interface is
    /// still used.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub symlink: bool,
}

/// A package's load graph: its BUILD files and every file they load,
/// transitively, each recorded once however many paths reach it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub(crate) struct LoadWalk {
    /// The package walked.
    pub pkg: String,
    /// Every file reached, the package's own BUILD files included, keyed by
    /// workspace-relative path.
    pub files: BTreeMap<String, WalkedFile>,
}

impl LoadWalk {
    /// Every file a check of the package reads: its own files plus every file
    /// they load, transitively. The lint target's inputs.
    pub(crate) fn inputs(&self) -> impl Iterator<Item = &str> {
        self.files.keys().map(String::as_str)
    }

    /// The files the package owns: those evaluated in the package itself,
    /// because its directory holds them. They are its BUILD files (`*.BUILD`
    /// helpers included) and any file of its own directory that it loads. A
    /// file it loads from another package is not one of them.
    ///
    /// The walk does not reach a file of this directory that the package does
    /// not load, so no package owns that file. No package owns a symlinked file
    /// either ([`WalkedFile::symlink`]).
    pub(crate) fn owned(&self) -> impl Iterator<Item = &str> {
        self.files
            .iter()
            .filter(|(_, f)| owns(&self.pkg, f))
            .map(|(path, _)| path.as_str())
    }

    /// The fs dep of every input, `//@heph/fs:file@f=<path>`.
    pub(crate) fn input_addrs(&self) -> impl Iterator<Item = Addr> {
        self.inputs().map(hbuiltins::pluginfs::file_addr)
    }

    /// Every file after all the files it loads, so each file's loaded
    /// interfaces exist before it is checked. Deterministic: roots are taken
    /// in path order and each file's loads in load-string order.
    ///
    /// Fails on an edge naming a file the walk did not record, and on a cycle.
    /// [`walk_package`] produces neither, but a walk read back from a def is
    /// not trusted.
    pub(crate) fn dependency_order(&self) -> anyhow::Result<Vec<&str>> {
        fn visit<'a>(
            walk: &'a LoadWalk,
            path: &'a str,
            done: &mut HashSet<&'a str>,
            stack: &mut HashSet<&'a str>,
            order: &mut Vec<&'a str>,
        ) -> anyhow::Result<()> {
            if done.contains(path) {
                return Ok(());
            }
            let file = walk
                .files
                .get(path)
                .with_context(|| format!("load graph names {path}, which it does not record"))?;
            if !stack.insert(path) {
                // Paths here are workspace-relative already: the root is "".
                return Err(load_cycle(Path::new(""), Path::new(path)));
            }
            for edge in file.loads.values() {
                for dep in edge.files() {
                    visit(walk, dep, done, stack, order)?;
                }
            }
            stack.remove(path);
            done.insert(path);
            order.push(path);
            Ok(())
        }

        let mut done = HashSet::with_capacity(self.files.len());
        let mut stack = HashSet::new();
        let mut order = Vec::with_capacity(self.files.len());
        for path in self.files.keys() {
            visit(self, path, &mut done, &mut stack, &mut order)?;
        }
        Ok(order)
    }
}

/// The ownership rule: `pkg` owns `file` exactly when the file is
/// evaluated in `pkg`, which [`resolve_load`] decides from the directory
/// holding it, and is not a symlink.
pub(crate) fn owns(pkg: &str, file: &WalkedFile) -> bool {
    file.pkg == pkg && !file.symlink
}

/// The `load()` strings of every file the walks of one provider parsed, so a
/// file that many packages load is parsed once and not once per walk.
///
/// Every walk still stats the file, and an entry counts only while its stamp
/// is the file's ([`hwalk::settled_stamp`]), so the next walk sees an edit.
/// Every walk parses a file that changed in the last two seconds. There is one
/// entry per path, replaced when the file changes. A file that does not parse
/// leaves no entry, so its error is raised every time.
///
/// A comparison of the file's bytes would not depend on a timestamp. But on
/// macOS, opening one file from every core at once costs more than parsing
/// these small files.
#[derive(Debug, Default)]
pub(crate) struct ParsedLoads {
    files: Mutex<HashMap<PathBuf, FileLoads>>,
    /// Files parsed so far.
    #[cfg(test)]
    pub(crate) parses: std::sync::atomic::AtomicUsize,
    /// How far the clock runs ahead, so that a file just written is settled.
    #[cfg(test)]
    ahead: std::time::Duration,
}

/// A file's `load()` strings as written, in file order, and the stamp the file
/// had before they were read.
type FileLoads = (FileStamp, Arc<[String]>);

impl ParsedLoads {
    /// Shared parses with the clock one hour ahead, so every file a test wrote
    /// is settled and its parse is shared. That is the harder case for seeing
    /// an edit.
    #[cfg(test)]
    pub(crate) fn settled() -> Self {
        Self {
            ahead: std::time::Duration::from_secs(3600),
            ..Self::default()
        }
    }

    /// The `load()` strings of the file at `path` as it is now. The lock is
    /// not held while parsing: walks that meet a new file at the same moment
    /// each parse it, and store the same answer.
    fn read(&self, path: &Path) -> anyhow::Result<Arc<[String]>> {
        let now = SystemTime::now();
        #[cfg(test)]
        let now = now + self.ahead;
        let stamp = hwalk::settled_stamp(path, now);
        if let Some((parsed, loads)) = self.lock()?.get(path)
            && stamp == Some(*parsed)
        {
            return Ok(Arc::clone(loads));
        }
        #[cfg(test)]
        self.parses
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let loads: Arc<[String]> = parse_build_file(path)?
            .loads()
            .iter()
            .map(|load| load.module_id.to_string())
            .collect();
        if let Some(stamp) = stamp {
            self.lock()?
                .insert(path.to_path_buf(), (stamp, Arc::clone(&loads)));
        }
        Ok(loads)
    }

    fn lock(&self) -> anyhow::Result<std::sync::MutexGuard<'_, HashMap<PathBuf, FileLoads>>> {
        self.files
            .lock()
            .map_err(|_e| anyhow::anyhow!("parsed loads lock poisoned"))
    }
}

/// Walk `pkg`'s load graph: parse its BUILD files (those matching `patterns`)
/// and every file they load, transitively, resolving each `load()` once.
/// `parsed` only saves parsing a text again; the walk is the same without it.
///
/// A package directory with no BUILD file, or a `pkg` escaping the workspace,
/// walks to nothing, as evaluation finds no targets there. The walk raises
/// every error that evaluation would raise on a load, with the same text: the
/// resolver's error, a parse error, or a `load() cycle`. Symbols are not
/// checked, because nothing is evaluated.
pub(crate) fn walk_package(
    root: &Path,
    walker: &CachedWalker,
    parsed: &ParsedLoads,
    pkg: &str,
    patterns: &[glob::Pattern],
) -> anyhow::Result<LoadWalk> {
    let mut walk = LoadWalk {
        pkg: pkg.to_string(),
        files: BTreeMap::new(),
    };
    if hmodel::htpkg::join_rel_checked("", pkg).is_err() {
        return Ok(walk);
    }
    let dir = root.join(pkg);
    if !dir.is_dir() {
        return Ok(walk);
    }
    let files = find_build_files(walker, &dir, patterns)?;
    if files.is_empty() {
        return Ok(walk);
    }
    let mut walker_state = Walker {
        root,
        walker,
        parsed,
        patterns,
        files: &mut walk.files,
        done_dirs: HashSet::new(),
        in_flight: HashSet::new(),
    };
    // As in evaluation, the package directory itself is on the chain. A load
    // back into it is then the same cycle that evaluation reports.
    walker_state.visit_dir(&dir, pkg, &files)?;
    Ok(walk)
}

/// One walk's state. It mirrors [`BuildFileLoader`](super::super::run_file::BuildFileLoader):
/// a directory and a file each go on the chain while their loads are being
/// walked, and are skipped once done.
struct Walker<'a> {
    root: &'a Path,
    walker: &'a CachedWalker,
    parsed: &'a ParsedLoads,
    patterns: &'a [glob::Pattern],
    files: &'a mut BTreeMap<String, WalkedFile>,
    done_dirs: HashSet<PathBuf>,
    in_flight: HashSet<PathBuf>,
}

impl Walker<'_> {
    fn visit_dir(&mut self, dir: &Path, pkg: &str, files: &[PathBuf]) -> anyhow::Result<()> {
        if self.done_dirs.contains(dir) {
            return Ok(());
        }
        if !self.in_flight.insert(dir.to_path_buf()) {
            return Err(load_cycle(self.root, dir));
        }
        for file in files {
            self.visit_file(file, pkg)?;
        }
        self.in_flight.remove(dir);
        self.done_dirs.insert(dir.to_path_buf());
        Ok(())
    }

    fn visit_file(&mut self, path: &Path, pkg: &str) -> anyhow::Result<()> {
        let rel = rel_path(self.root, path)?;
        if self.files.contains_key(&rel) {
            return Ok(());
        }
        if !self.in_flight.insert(path.to_path_buf()) {
            return Err(load_cycle(self.root, path));
        }
        let symlink = std::fs::symlink_metadata(path)
            .with_context(|| format!("stat {rel}"))?
            .file_type()
            .is_symlink();
        let mut loads = BTreeMap::new();
        for module in self.parsed.read(path)?.iter() {
            if loads.contains_key(module) {
                continue;
            }
            let edge = self
                .visit_load(pkg, module)
                .with_context(|| format!("{rel}: load(\"{module}\")"))?;
            loads.insert(module.to_string(), edge);
        }
        self.in_flight.remove(path);
        self.files.insert(
            rel,
            WalkedFile {
                pkg: pkg.to_string(),
                loads,
                symlink,
            },
        );
        Ok(())
    }

    fn visit_load(&mut self, current_pkg: &str, module: &str) -> anyhow::Result<LoadEdge> {
        match resolve_load(self.root, self.walker, current_pkg, module, self.patterns)? {
            Resolved::File { path, pkg } => {
                self.visit_file(&path, &pkg)?;
                Ok(LoadEdge::File {
                    path: rel_path(self.root, &path)?,
                    pkg,
                })
            }
            Resolved::Dir { dir, pkg, files } => {
                self.visit_dir(&dir, &pkg, &files)?;
                Ok(LoadEdge::Dir {
                    dir: rel_path(self.root, &dir)?,
                    files: files
                        .iter()
                        .map(|f| rel_path(self.root, f))
                        .collect::<anyhow::Result<_>>()?,
                    pkg,
                })
            }
        }
    }
}

/// `path` relative to `root`, as the UTF-8 string a def and an fs addr carry.
/// [`resolve_load`] keeps every path under the root, so the prefix always
/// strips; a path that is not UTF-8 cannot name an fs dep and fails.
fn rel_path(root: &Path, path: &Path) -> anyhow::Result<String> {
    let rel = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside the workspace", path.display()))?;
    rel.to_str()
        .map(str::to_string)
        .with_context(|| format!("{} is not a UTF-8 path", rel.display()))
}
