use super::*;
use crate::{ComponentKind, GuestFiles, NoSuchFile};
use anyhow::bail;
use std::sync::{MutexGuard, PoisonError};

/// A directory with the files `has`. The names in `bad` break the rules.
#[derive(Debug, Default)]
struct Dir(Mutex<Has>);

#[derive(Debug, Default)]
struct Has {
    has: Vec<&'static str>,
    bad: Vec<&'static str>,
    lists: usize,
}

impl Dir {
    fn it(&self) -> MutexGuard<'_, Has> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn with(&self, change: impl FnOnce(&mut Has)) {
        change(&mut self.it());
    }

    fn lists(&self) -> usize {
        self.it().lists
    }
}

impl Directory for Dir {
    fn has(&self, relpath: &str) -> anyhow::Result<bool> {
        let it = self.it();
        ensure!(!it.bad.contains(&relpath), "{relpath} is a symlink");
        Ok(it.has.contains(&relpath))
    }

    fn list(&self) -> anyhow::Result<Vec<String>> {
        let mut it = self.it();
        it.lists += 1;
        if let Some(bad) = it.bad.first() {
            bail!("{bad} is a symlink");
        }
        Ok(it.has.iter().map(|&file| file.to_owned()).collect())
    }
}

/// A guest whose asset `src` has the files `a` and `b`, on disk too.
fn guest() -> (tempfile::TempDir, Arc<Dir>, GuestFiles) {
    let root = tempfile::tempdir().expect("a directory");
    for file in ["a", "b", "c"] {
        std::fs::write(root.path().join(file), file).expect("write");
    }
    let dir = Arc::new(Dir::default());
    dir.with(|it| it.has = vec!["b", "a"]);
    let asset = GuestAsset::unlisted("src", root.path().to_owned(), Arc::<Dir>::clone(&dir));
    let entries = [(ComponentKind::Functions, "src/a".to_owned())];
    let requires = serde_json::json!(1);
    let files = GuestFiles::new("greet", "1", requires, entries, [asset]).expect("a guest");
    (root, dir, files)
}

fn message<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("it should fail"),
        Err(why) => format!("{why:#}"),
    }
}

/// The digest of all files, as a driver that hashes its own code computes it.
fn all(files: &GuestFiles) -> anyhow::Result<String> {
    let asset = files.assets().next().expect("the asset");
    asset.tree()?.digest_of("")
}

/// A file that breaks the rules does not stop a read of another file. It does stop a caller that asks
/// for all files.
#[test]
fn a_directory_is_listed_when_all_files_are_asked_for() {
    let (root, dir, files) = guest();
    dir.with(|it| it.bad = vec!["link"]);
    assert_eq!(files.read("src/a").expect("a file"), b"a");
    let asset = files.assets().next().expect("the asset");
    assert_eq!((asset.name(), asset.is_file()), ("src", false));
    assert_eq!(asset.root(), root.path());
    assert_eq!(dir.lists(), 0);

    let why = message(files.read("src/link"));
    let refused = "reading \"src/link\" of plugin greet: link is a symlink";
    assert_eq!(why, refused);
    let listing = "listing the files of plugin greet: link is a symlink";
    assert_eq!(message(files.paths().map(drop)), listing);
    assert_eq!(message(asset.tree()), "link is a symlink");

    // A failed listing is not kept: the next one starts again.
    dir.with(|it| it.bad.clear());
    let paths: Vec<_> = files.paths().expect("the list").collect();
    assert_eq!(paths, ["src/a", "src/b"]);
    let lists = dir.lists();
    all(&files).expect("a digest");
    assert_eq!(dir.lists(), lists, "it is listed once");
}

/// The files that a driver hashes are the files that can be read, both before and after the digest.
#[test]
fn a_digest_fits_what_was_read() {
    // After the digest: a new file is not one of the guest's files.
    let (_root, dir, files) = guest();
    all(&files).expect("a digest");
    dir.with(|it| it.has.push("c"));
    let why = files.read("src/c").expect_err("not the guest's");
    let none = NoSuchFile::File {
        asset: "src".to_owned(),
        file: "c".to_owned(),
    };
    assert_eq!(why.downcast_ref(), Some(&none));

    // Before the digest: a file that was read is removed, or a file that was missing is added.
    let changed = |change: fn(&mut Has), read: &str| {
        let (_root, dir, files) = guest();
        let _missed = files.read(read);
        dir.with(change);
        message(all(&files))
    };
    let removed = changed(|it| it.has.retain(|&file| file != "a"), "src/a");
    let why = "asset src: file \"a\" was removed since the plugin was started; start heph again";
    assert_eq!(removed, why);
    let added = changed(|it| it.has.push("c"), "src/c");
    assert!(added.contains("file \"c\" was added since"), "{added}");
}

/// A read pins the file, whether or not all files are listed after it.
#[test]
fn a_read_pins_the_file() {
    let (root, _, files) = guest();
    files.read("src/a").expect("a file");
    std::fs::write(root.path().join("a"), "edited").expect("edit");
    let edited = "content does not match its recorded digest";
    let why = message(files.read("src/a"));
    assert!(why.contains(edited), "{why}");
    all(&files).expect("of what was read");
    let why = message(files.read("src/a"));
    assert!(why.contains(edited), "{why}");
}

/// A host can tell a file that is not there from a file that cannot be read.
#[test]
fn a_file_that_is_not_there_has_an_error_of_its_own() {
    let (_root, dir, files) = guest();
    dir.with(|it| {
        it.bad = vec!["link"];
        it.has.push("gone");
    });
    // The file disappears between the lookup and the read. The error does not say where it was on disk.
    let gone = message(files.read("src/gone"));
    let said = "reading \"src/gone\" of plugin greet: asset src file \"gone\": stat gone: ";
    assert!(gone.starts_with(said), "{gone}");
    let none = |path: &str| {
        let why = files.read(path).expect_err("nothing to read");
        why.downcast_ref::<NoSuchFile>().cloned()
    };
    let asset = NoSuchFile::Asset {
        plugin: "greet".to_owned(),
        path: "docs/a".to_owned(),
        asset: "docs".to_owned(),
    };
    assert_eq!(none("docs/a"), Some(asset));
    let file = NoSuchFile::File {
        asset: "src".to_owned(),
        file: "x".to_owned(),
    };
    assert_eq!(none("src/x"), Some(file));
    assert_eq!(none("src/link"), None);
}

/// A failed lookup does not say whether the file is there, so the list is not compared with it.
#[test]
fn a_look_that_fails_is_no_answer() {
    let (_root, dir, files) = guest();
    dir.with(|it| it.bad = vec!["a"]);
    let why = message(files.read("src/a"));
    assert_eq!(why, "reading \"src/a\" of plugin greet: a is a symlink");
    dir.with(|it| it.bad.clear());
    all(&files).expect("the file was there all along");
    assert_eq!(files.read("src/a").expect("a file"), b"a");
}
