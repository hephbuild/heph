use super::*;
use plugin_abi::convert::asset::{Asset, Entry, Facts};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

/// Where the files' digests come from: the plugin store, or the files themselves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum From {
    Stored,
    Local,
}

fn write(path: &Path, content: &[u8]) {
    std::fs::create_dir_all(path.parent().expect("a directory")).expect("mkdir");
    std::fs::write(path, content).expect("write");
}

/// A guest whose files are written to `root`: the asset `src`, a directory with `a.txt`, which holds
/// `a`, and `d/b.txt`, and the asset `main.txt`, which is a file.
fn guest_with(root: &Path, from: From, a: &[u8]) -> GuestFiles {
    let facts = |content: &[u8]| Facts {
        sha256: (from == From::Stored).then(|| Sha256::digest(content).into()),
        executable: false,
    };
    let files: [(&str, &[u8]); 2] = [("a.txt", a), ("d/b.txt", b"b")];
    for (path, content) in files {
        write(&root.join("src").join(path), content);
    }
    write(&root.join("main"), b"main");
    let files = files.map(|(path, content)| Entry {
        path: path.to_owned(),
        facts: facts(content),
    });
    let src = Asset::Directory {
        root: root.join("src"),
        files: files.into(),
    };
    let main = Asset::File {
        path: root.join("main"),
        facts: facts(b"main"),
    };
    let assets = [("src", src), ("main.txt", main)];
    let assets = assets.map(|(name, asset)| PluginTree::from_asset(name, asset).expect("tree"));
    let entries = [
        (ComponentKind::Functions, "main.txt".to_owned()),
        (ComponentKind::Drivers, "src/a.txt".to_owned()),
    ];
    GuestFiles::new("greet", "1.0.0", json!(1), entries, assets).expect("a guest")
}

fn guest(root: &Path, from: From) -> GuestFiles {
    guest_with(root, from, b"a")
}

fn message<T>(result: anyhow::Result<T>) -> String {
    match result {
        Ok(_) => panic!("it should fail"),
        Err(why) => format!("{why:#}"),
    }
}

/// Every read of a `local` file must match the first read of it through the guest or a clone. A read of
/// a stored file must match the digest in the store.
#[test]
fn an_edit_after_a_read_fails_the_next() {
    for from in [From::Local, From::Stored] {
        let dir = tempfile::tempdir().expect("tempdir");
        let files = guest(dir.path(), from);
        for (path, content) in [
            ("src/a.txt", "a"),
            ("main.txt", "main"),
            ("src/d/b.txt", "b"),
        ] {
            assert_eq!(files.read_text(path).expect("unchanged"), content);
        }

        for (path, at) in [("src/a.txt", "src/a.txt"), ("main.txt", "main")] {
            std::fs::write(dir.path().join(at), "edited").expect("edit");
            let why = message(files.read(path));
            assert!(
                why.starts_with(&format!("reading {path:?} of plugin greet: "))
                    && why.contains("content does not match its recorded digest"),
                "{from:?}: {why}"
            );
        }
        let b = dir.path().join("src/d/b.txt");
        std::fs::set_permissions(b, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        let why = message(files.read("src/d/b.txt"));
        assert!(why.contains("its exec bit changed"), "{from:?}: {why}");
    }
}

/// A long-lived process, such as an editor's, can start an edited guest again. The digests that the
/// earlier guest pinned hold for that guest only.
#[test]
fn an_edited_guest_can_be_started_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    // `guest` writes the files, so both guests are made before the edit.
    let [first, second] = [(); 2].map(|()| guest(dir.path(), From::Local));
    first.read("src/a.txt").expect("unchanged");
    std::fs::write(dir.path().join("src/a.txt"), "edited").expect("edit");

    assert_eq!(second.read("src/a.txt").expect("the edit"), b"edited");
    // A clone shares the pins of the first guest.
    let why = message(first.clone().read("src/a.txt"));
    assert!(
        why.contains("content does not match its recorded digest"),
        "{why}"
    );
}

/// The path is the one that the manifest uses, and the content can be any bytes.
#[test]
fn a_file_is_read_by_its_path_in_the_plugin() {
    let dir = tempfile::tempdir().expect("tempdir");
    let files = guest_with(dir.path(), From::Local, b"\xff\x00");
    assert_eq!(files.read("src/a.txt").expect("bytes"), b"\xff\x00");
    let main = files.entry(ComponentKind::Functions).expect("an entry");
    assert_eq!(files.read_text(main).expect("text"), "main");
    assert_eq!(
        files.paths().expect("the list").collect::<Vec<_>>(),
        ["main.txt", "src/a.txt", "src/d/b.txt"]
    );

    assert_eq!(
        message(files.entry(ComponentKind::CacheBackends).map(drop)),
        "plugin greet has no entry `cache_backends` on this host"
    );
    let why = message(files.read_text("src/a.txt"));
    assert!(
        why.starts_with("\"src/a.txt\" of plugin greet is not UTF-8"),
        "{why}"
    );
    for (path, why) in [
        ("docs/a.txt", "\"docs\" is none of them"),
        ("main.txt/a.txt", "\"main.txt\" is a file"),
        ("src", "\"src\" of plugin greet is a directory, not a file"),
        ("src/c.txt", "asset src has no file \"c.txt\""),
        // Refused even on a file system that ignores case.
        ("src/A.txt", "asset src has no file \"A.txt\""),
        ("src/d", "asset src has no file \"d\""),
        ("src/../main", "plugin greet has no file \"src/../main\": "),
        ("/etc/passwd", "plugin greet has no file \"/etc/passwd\": "),
        ("", "plugin greet has no file \"\": "),
    ] {
        let said = message(files.read(path));
        assert!(said.contains(why), "{path:?}: {said}");
        let root = dir.path().display().to_string();
        assert!(!said.contains(&root), "{path:?}: {said}");
    }
}

/// The value of an option may be a secret.
#[test]
fn debug_output_has_no_values_of_options() {
    struct Nobody;

    #[async_trait::async_trait]
    impl FunctionCaller for Nobody {
        async fn call(
            &self,
            _: &str,
            _: &str,
            _: &hplugin::function::FnCallContext<'_>,
            _: hplugin::function::FnArgs,
        ) -> anyhow::Result<hplugin::function::FnOutcome> {
            anyhow::bail!("not under test")
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let mut options = Options::default();
    options.insert("token".to_owned(), "hunter2".into());
    let guest = Guest::new(
        guest(dir.path(), From::Local),
        options,
        "/ws".into(),
        "/state".into(),
        WalkIgnore::default(),
        Arc::new(Nobody),
    );
    let shown = format!("{guest:?}");
    assert!(shown.contains("token"), "{shown}");
    assert!(!shown.contains("hunter2"), "{shown}");
}
