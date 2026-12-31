//! The plugins' libraries that cargo builds as examples, for the tests that load one.

use anyhow::{Context as _, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

/// The library that cargo built from `package`'s example `name`, beside the test that asks.
///
/// It is an error if there is none, or if a file that it was built from has changed since. When cargo
/// is given a test's name, `--test` or another package, it does not rebuild the library, and the test
/// would run an outdated plugin.
pub fn example(package: &str, name: &'static str) -> anyhow::Result<PathBuf> {
    use std::env::consts::{DLL_PREFIX, DLL_SUFFIX};
    static CHANGED: Mutex<BTreeMap<PathBuf, Option<PathBuf>>> = Mutex::new(BTreeMap::new());
    let run = format!("run `cargo build -p {package} --examples` first");
    // How far above this test `target/<profile>/` is depends on cargo's version.
    let exe = std::env::current_exe().context("this test's path")?;
    let file = format!("examples/{DLL_PREFIX}{name}{DLL_SUFFIX}");
    let mut found = exe.ancestors().map(|dir| dir.join(&file));
    let library = found.find(|library| library.exists());
    let library = library.with_context(|| format!("there is no {file}: {run}"))?;
    // Checked once per process, because some tests ask often.
    let mut all = CHANGED.lock().unwrap_or_else(PoisonError::into_inner);
    let changed = match all.get(&library) {
        Some(changed) => changed.clone(),
        None => {
            let changed = changed_since(&library)?;
            all.insert(library.clone(), changed.clone());
            changed
        }
    };
    if let Some(changed) = changed {
        bail!("{library:?} is stale, {changed:?} has changed since: {run}");
    }
    Ok(library)
}

/// A file that `library` was built from and that is newer than it, or that is gone. Cargo writes the
/// list of these files beside the library, for every crate of the workspace that is in it.
fn changed_since(library: &Path) -> anyhow::Result<Option<PathBuf>> {
    let list = library.with_extension("d");
    let list = std::fs::read_to_string(&list).with_context(|| list.display().to_string())?;
    let list = list.trim_end().split_once(": ");
    let (_, sources) = list.context("cargo's list is not `library: sources`")?;
    let built = library.metadata().and_then(|library| library.modified());
    let built = built.context("when the library was built")?;
    // A space in a path has a backslash before it.
    let sources = sources.replace("\\ ", "\0");
    let mut sources = sources.split(' ').map(|path| path.replace('\0', " "));
    let changed = |path: &String| {
        let at = std::fs::metadata(path).and_then(|source| source.modified());
        at.map_or(true, |at| at > built)
    };
    Ok(sources.find(changed).map(PathBuf::from))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn a_library_older_than_a_source_is_stale() {
        let dir = tempfile::tempdir().expect("a directory");
        let [library, first, second] =
            ["libit.so", "first.rs", "a second.rs"].map(|name| dir.path().join(name));
        let at = |path: &Path, second: u64| {
            let file = std::fs::File::create(path).expect("a file");
            let time = std::time::UNIX_EPOCH + Duration::from_secs(second);
            file.set_modified(time).expect("its time");
        };
        let list = format!(
            "{}: {} {}\n",
            library.display(),
            first.display(),
            second.display().to_string().replace(' ', "\\ ")
        );
        std::fs::write(dir.path().join("libit.d"), list).expect("the list");
        let changed = || changed_since(&library).expect("a list and a library");

        at(&library, 5);
        at(&first, 4);
        at(&second, 5);
        assert_eq!(changed(), None);
        at(&second, 6);
        assert_eq!(changed(), Some(second));
        std::fs::remove_file(&first).expect("no source");
        assert_eq!(changed(), Some(first));
    }

    #[test]
    fn a_library_that_is_not_there_says_what_to_run() {
        let none = example("it", "no_such_example").expect_err("none");
        let none = none.to_string();
        assert!(
            none.ends_with(": run `cargo build -p it --examples` first"),
            "{none}"
        );
    }
}
