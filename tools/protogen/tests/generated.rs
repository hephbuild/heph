//! What `protogen generate`, which `gen` runs, does to a checkout. That what it writes compiles and
//! works is held by `plugin-abi`'s own tests: `toy`, `number1` and `protocol`.

mod common;

use common::{checkout, root, with};
use protogen::stamp::{self, GENERATED, STAMP};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

const TOY: &str = "crates/plugin-abi/tests/toy/toy.proto";

fn generate(root: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_protogen"))
        .arg("generate")
        .current_dir(root)
        .output()
        .expect("running protogen")
}

fn generates(root: &Path) {
    let out = generate(root);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "generate failed: {err}");
    stamp::check(root).expect("the stamp fits");
}

/// The text of every generated file, by its path below `root`, the stamp's with them.
fn written(root: &Path) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for dir in GENERATED {
        for entry in std::fs::read_dir(root.join(dir)).expect("list the generated files") {
            let path = entry.expect("an entry").path();
            let text = std::fs::read_to_string(&path).expect("read a generated file");
            let name = path.strip_prefix(root).expect("below the root");
            files.insert(name.to_str().expect("utf-8").to_owned(), text);
        }
    }
    files
}

/// Makes every generated file old, to see later which of them were written again.
fn age(root: &Path) {
    for name in written(root).keys() {
        let file = std::fs::File::options().write(true).open(root.join(name));
        file.expect("open a generated file")
            .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1))
            .expect("set its time");
    }
}

/// The generated files written since [`age`].
fn touched(root: &Path) -> Vec<String> {
    let mut names: Vec<String> = written(root).into_keys().collect();
    names.retain(|name| {
        let meta = std::fs::metadata(root.join(name)).expect("a generated file");
        let time = meta.modified().expect("its time");
        time > SystemTime::UNIX_EPOCH + Duration::from_secs(1)
    });
    names
}

/// Replaces `old` in the file `name`, which has to have it exactly once.
fn change(root: &Path, name: &str, old: &str, new: &str) {
    let path = root.join(name);
    let text = std::fs::read_to_string(&path).expect("read a source");
    std::fs::write(&path, with(&text, &[(old, new)])).expect("write a source");
}

/// Two runs in two processes, whose hash maps have other orders, and `gen`'s own, which CI ran on
/// another platform than most of these tests. The generated code is in no commit, so nobody reviews
/// it. If two machines would generate different code, this test has to fail.
#[test]
fn every_run_writes_the_same_bytes() {
    let (a, b) = (checkout(), checkout());
    generates(a.path());
    generates(b.path());
    let (a, b) = (written(a.path()), written(b.path()));
    for dir in GENERATED {
        for name in [
            "codec", "features", "ops", "pb", "reshapes", "views", "wire",
        ] {
            let name = format!("{dir}/{name}.rs");
            assert!(a.contains_key(&name), "{name} is generated");
        }
    }
    assert_eq!(a.len(), 2 * 7 + 1, "and nothing else but the stamp");

    stamp::check(&root()).expect("this checkout's `gen` has run");
    let here = written(&root());
    // Not `assert_eq!`, which would print whole files.
    let differs = |other: &BTreeMap<String, String>| -> Vec<String> {
        let names = a.keys().chain(other.keys());
        let mut names: Vec<String> = names
            .filter(|n| a.get(*n) != other.get(*n))
            .cloned()
            .collect();
        names.sort_unstable();
        names.dedup();
        names
    };
    assert_eq!(differs(&b), Vec::<String>::new(), "from another run");
    assert_eq!(differs(&here), Vec::<String>::new(), "from this checkout's");
}

/// Cargo builds whatever has a new time, so `gen` with nothing to do must cost no build.
#[test]
fn a_run_with_nothing_to_do_touches_nothing() {
    let dir = checkout();
    generates(dir.path());
    age(dir.path());
    generates(dir.path());
    assert_eq!(touched(dir.path()), Vec::<String>::new());
}

#[test]
fn a_change_rewrites_only_the_files_it_changes() {
    let dir = checkout();
    generates(dir.path());
    age(dir.path());
    let toy = "crates/plugin-abi/tests/toy/generated";
    std::fs::write(dir.path().join(toy).join("old.rs"), "").expect("a left-over file");
    let old = "effect: \"notes are not shown\"";
    change(dir.path(), TOY, old, "effect: \"nobody sees a note\"");

    generates(dir.path());
    assert_eq!(
        touched(dir.path()),
        [STAMP, &format!("{toy}/features.rs")],
        "the effect is a constant of the feature, and `old.rs` is gone"
    );
}

/// The generator refuses a schema that isn't sealed. What was there stays, and doesn't pass for the
/// code of the new schema.
#[test]
fn a_refused_schema_writes_nothing() {
    let dir = checkout();
    generates(dir.path());
    age(dir.path());
    let records = "proto/protocol/records.proto";
    let old = "  bytes source = 2;";
    change(dir.path(), records, old, "  string source = 2;");

    let out = generate(dir.path());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(err.contains("run `cargo run -p protogen -- seal`"), "{err}");
    assert_eq!(touched(dir.path()), Vec::<String>::new());
    let err = stamp::check(dir.path()).expect_err("out of date");
    assert!(err.contains(&format!("{records} has changed")), "{err}");
}

/// `gen` builds this crate in a clone where nothing generated exists.
#[test]
fn the_generator_needs_no_crate_of_heph() {
    let manifest = include_str!("../Cargo.toml");
    let (_, dependencies) = manifest
        .split_once("\n[dependencies]\n")
        .expect("its dependencies");
    assert!(!dependencies.contains("path ="), "{dependencies}");
}

/// Neither as modules of the crate, where `lint` meets them, nor by their names, as an editor
/// formats the file it saves.
#[test]
fn rustfmt_leaves_them_alone() {
    let names = written(&root()).into_keys().filter(|name| name != STAMP);
    let out = Command::new("rustfmt")
        .args([
            "--check",
            "--edition",
            "2024",
            "crates/plugin-abi/src/protocol/mod.rs",
        ])
        .args(names)
        .current_dir(root())
        .output()
        .expect("running rustfmt");
    let text = String::from_utf8_lossy(&out.stdout);
    let first: Vec<&str> = text.lines().take(3).collect();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{first:?} {err}");
}
