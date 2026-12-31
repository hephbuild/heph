//! Fixtures for the load-walk tests: a temp workspace, the walk over it, and
//! evaluation of the same package to compare the walk with.

use super::loads::{LoadWalk, ParsedLoads, walk_package};
use crate::pluginbuildfile::provider::{PackageList, default_build_file_patterns};
use crate::pluginbuildfile::run_file::{BuildFileLoader, RunResult};
use hplugin::function::FunctionRegistry;
use hwalk::CachedWalker;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use tempfile::TempDir;

/// A workspace holding `files` (workspace-relative path, content).
pub(super) fn ws(files: &[(&str, &str)]) -> TempDir {
    let tmp = tempfile::tempdir().expect("tempdir");
    for (path, content) in files {
        let abs = tmp.path().join(path);
        if let Some(parent) = abs.parent() {
            std::fs::create_dir_all(parent).expect("create dirs");
        }
        std::fs::write(&abs, content).expect("write fixture");
    }
    tmp
}

/// The load walk of `pkg`, with the default BUILD patterns and nothing parsed
/// before it.
pub(super) fn walk(root: &Path, pkg: &str) -> anyhow::Result<LoadWalk> {
    walk_with(&ParsedLoads::default(), root, pkg)
}

/// [`walk`], sharing the parses in `parsed` with other walks.
pub(super) fn walk_with(parsed: &ParsedLoads, root: &Path, pkg: &str) -> anyhow::Result<LoadWalk> {
    walk_package(
        root,
        &CachedWalker::disabled(),
        parsed,
        pkg,
        &default_build_file_patterns(),
    )
}

/// Evaluate `pkg` as the provider does. Returns every file the loader evaluated
/// (workspace-relative): the package's own BUILD files and every file a
/// `load()` reached. They come from a file cache that no other evaluation
/// shares.
pub(super) fn eval(root: &Path, pkg: &str) -> anyhow::Result<BTreeSet<String>> {
    let file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>> = Arc::default();
    loader(root, Arc::clone(&file_cache)).load_pkg(pkg)?;
    let opened = file_cache
        .lock()
        .expect("file cache")
        .keys()
        .map(|p| {
            p.strip_prefix(root)
                .expect("under root")
                .to_str()
                .expect("utf-8")
                .to_string()
        })
        .collect();
    Ok(opened)
}

/// Evaluate `pkg` as the provider does: its BUILD files merged into one module.
pub(super) fn eval_pkg(root: &Path, pkg: &str) -> anyhow::Result<Arc<RunResult>> {
    loader(root, Arc::default()).load_pkg(pkg)
}

/// A loader over `root` with the default BUILD patterns and the test drivers'
/// `Kwargs`, caching evaluated files in `file_cache`.
fn loader(
    root: &Path,
    file_cache: Arc<Mutex<HashMap<PathBuf, Arc<RunResult>>>>,
) -> BuildFileLoader {
    let patterns = default_build_file_patterns();
    let walker = Arc::new(CachedWalker::disabled());
    BuildFileLoader::new(
        root.to_path_buf(),
        patterns.clone(),
        file_cache,
        Arc::default(),
        Arc::new(FunctionRegistry::default()),
        crate::pluginbuildfile::types::tests::test_kwargs(),
        Arc::new(OnceLock::new()),
        Arc::clone(&walker),
        Arc::new(PackageList::new(
            root.to_path_buf(),
            patterns,
            Arc::new(hwalk::Ignore::default()),
            walker,
        )),
        Arc::default(),
    )
}

/// Every message in `err`'s chain, joined.
pub(super) fn chain(err: &anyhow::Error) -> String {
    err.chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The walk's own failure, without the `<file>: load("…")` context it adds
/// on the way back up: the message evaluation must also carry.
pub(super) fn walk_failure(err: &anyhow::Error) -> String {
    err.chain()
        .map(ToString::to_string)
        .filter(|m| !m.contains(": load(\""))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// The walk of `pkg` and its evaluation agree. Both reach the same files, or
/// both fail and evaluation's failure holds every message of the walk's.
/// Returns the walk's failure, if any, for the caller to check.
pub(super) fn assert_matches_eval(root: &Path, pkg: &str, name: &str) -> Option<String> {
    match (walk(root, pkg), eval(root, pkg)) {
        (Ok(walk), Ok(opened)) => {
            let walked: BTreeSet<String> = walk.inputs().map(str::to_string).collect();
            assert_eq!(
                walked, opened,
                "{name}: walk and evaluation read different files"
            );
            None
        }
        (Err(walk_err), Err(eval_err)) => {
            let eval_text = chain(&eval_err);
            // A failed evaluation is a diagnostic: starlark's message without
            // its `-->` layout, which the walk's raw error still has.
            // The `load() at` lines it ends with are evaluation's load sites,
            // which the walk names its own way.
            let diagnostic = hplugin::diagnostic::find_diagnostic(&eval_err).map(|d| {
                d.message
                    .lines()
                    .filter(|l| !l.starts_with("load() at "))
                    .collect::<Vec<_>>()
                    .join("\n")
            });
            for message in walk_err
                .chain()
                .map(ToString::to_string)
                .filter(|m| !m.contains(": load(\""))
            {
                assert!(
                    eval_text.contains(&message)
                        || diagnostic.as_deref().is_some_and(|d| message.contains(d)),
                    "{name}: evaluation's error does not carry the walk's `{message}`\n\
                     walk: {}\neval: {eval_text}",
                    chain(&walk_err)
                );
            }
            Some(walk_failure(&walk_err))
        }
        (Ok(walk), Err(eval_err)) => panic!(
            "{name}: the walk succeeded ({:?}) where evaluation failed: {}",
            walk.inputs().collect::<Vec<_>>(),
            chain(&eval_err)
        ),
        (Err(walk_err), Ok(_)) => panic!(
            "{name}: the walk failed where evaluation succeeded: {}",
            chain(&walk_err)
        ),
    }
}
