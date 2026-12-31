//! What a build of `plugin-abi` says when `gen` was forgotten: its real `build.rs`, run by cargo in a
//! small checkout with the same paths.

use protogen::stamp::{self, STAMP};
use std::path::Path;
use std::process::Command;

const SCHEMA: &str = "proto/protocol/run.proto";
const TOY: &str = "crates/plugin-abi/tests/toy/toy.proto";
const PB: &str = "crates/plugin-abi/src/protocol/generated/pb.rs";
const TOY_PB: &str = "crates/plugin-abi/tests/toy/generated/pb.rs";
const BESIDE: &str = "crates/plugin-abi/src/beside.rs";
const MANIFEST: &str = "[package]\nname = \"plugin-abi\"\nversion = \"0.1.0\"\nedition = \"2024\"\n\
                        [workspace]\n";

fn put(root: &Path, path: &str, text: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().expect("a parent")).expect("create a directory");
    std::fs::write(path, text).expect("write a file");
}

/// A checkout as `gen` leaves it.
fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    for (path, text) in [
        ("crates/plugin-abi/Cargo.toml", MANIFEST),
        (
            "crates/plugin-abi/build.rs",
            include_str!("../../../crates/plugin-abi/build.rs"),
        ),
        ("crates/plugin-abi/src/lib.rs", "mod beside;"),
        (BESIDE, ""),
        ("tools/protogen/Cargo.toml", "[package]"),
        (
            "tools/protogen/src/stamp.rs",
            include_str!("../src/stamp.rs"),
        ),
        ("tools/protogen/src/tree.rs", "// the generator"),
        (SCHEMA, "// a schema"),
        ("proto/protocol/event.proto", "// more of it"),
        (TOY, "// a toy"),
        (PB, "// generated"),
        (TOY_PB, "// generated"),
    ] {
        put(dir.path(), path, text);
    }
    stamp::write(dir.path()).expect("stamp it");
    dir
}

/// `cargo check` of the crate: whether it passed, and what it printed.
fn build(root: &Path) -> (bool, String) {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let out = Command::new(cargo)
        .args(["check", "--offline", "-v", "--color=never", "--target-dir"])
        .arg(root.join("target"))
        .current_dir(root.join("crates/plugin-abi"))
        // This shell's cache and feature selection are for heph's own workspace.
        .env("RUSTC_WRAPPER", "")
        .env_remove("__CARGO_TEST_CHANNEL_OVERRIDE_DO_NOT_USE_THIS")
        .env_remove("CARGO_UNSTABLE_FEATURE_UNIFICATION")
        .env_remove("CARGO_RESOLVER_FEATURE_UNIFICATION")
        .env_remove("CARGO_BUILD_TARGET")
        .output()
        .expect("running cargo");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stderr).into(),
    )
}

fn passes(root: &Path, why: &str) -> String {
    let (ok, log) = build(root);
    assert!(ok, "{why}: {log}");
    log
}

/// Every way in which the generated code can be out of date. Each case starts from a checkout that
/// has just been built, so that cargo has to notice the change too, and ends with `gen` again.
#[test]
fn a_forgotten_gen_is_one_clear_error() {
    let dir = checkout();
    let root = dir.path();
    let remove = |path: &str| {
        let path = root.join(path);
        let removed = if path.is_dir() {
            std::fs::remove_dir_all(path)
        } else {
            std::fs::remove_file(path)
        };
        removed.expect("remove it");
    };
    let generated = Path::new(PB)
        .parent()
        .and_then(Path::to_str)
        .expect("a directory");
    // The path, its new text (`None`: it is removed), and what is said of it.
    let cases: [(&str, Option<&str>, String); 13] = [
        (generated, None, "is missing".to_owned()),
        (STAMP, None, "is missing".to_owned()),
        (PB, None, format!("is out of date: {PB} is gone")),
        (TOY_PB, None, format!("is out of date: {TOY_PB} is gone")),
        (
            PB,
            Some("// by hand"),
            format!("is out of date: {PB} has changed"),
        ),
        (
            TOY_PB,
            Some("// <<<<<<<"),
            format!("is out of date: {TOY_PB} has changed"),
        ),
        (
            SCHEMA,
            Some("// changed"),
            format!("is out of date: {SCHEMA} has changed"),
        ),
        (SCHEMA, None, format!("is out of date: {SCHEMA} is gone")),
        (
            "proto/protocol/new.proto",
            Some(""),
            "is out of date: proto/protocol/new.proto is new".to_owned(),
        ),
        (
            TOY,
            Some("// changed"),
            format!("is out of date: {TOY} has changed"),
        ),
        (
            "tools/protogen/src/tree.rs",
            Some("//"),
            "is out of date: tools/protogen/src/tree.rs has changed".to_owned(),
        ),
        (
            "tools/protogen/Cargo.toml",
            Some("# buffa"),
            "is out of date: tools/protogen/Cargo.toml has changed".to_owned(),
        ),
        // What a full disk leaves of the stamp.
        (
            STAMP,
            Some("0123456789abcdef crates/pl"),
            "is out of date: ".to_owned(),
        ),
    ];
    for (path, text, says) in cases {
        passes(root, "before");
        match text {
            Some(text) => put(root, path, text),
            None => remove(path),
        }
        let case = format!("{path} becomes {text:?}");
        let (ok, log) = build(root);
        assert!(!ok, "{case}: built");
        let says = format!("error: plugin-abi@0.1.0: the plugin protocol's generated code {says}");
        let said: Vec<&str> = log.lines().filter(|l| l.contains("Run `gen`")).collect();
        assert_eq!(said.len(), 1, "{case}: {log}");
        assert!(said[0].starts_with(&says), "{case}: {}", said[0]);
        assert!(
            !log.contains("error[E"),
            "{case}: nothing was compiled: {log}"
        );
        // As `gen` would: it writes what is missing and stamps it all.
        put(root, PB, "// generated");
        put(root, TOY_PB, "// generated");
        stamp::write(root).expect("stamp it");
    }
    passes(root, "after the last");
}

/// When a build script runs again, cargo rebuilds the crate and everything that depends on it. So it
/// may run again only for a change to what the code is generated from.
#[test]
fn a_change_elsewhere_checks_nothing_again() {
    let dir = checkout();
    let root = dir.path();
    // Its program's name has dashes or underscores, depending on cargo.
    let ran = |log: &str| log.replace('-', "_").contains("build_script_build`");
    assert!(ran(&passes(root, "the first build")));
    assert!(!ran(&passes(root, "nothing changed")));
    put(root, BESIDE, "// changed");
    put(root, "docs/PLUGINS.md", "changed");
    let log = passes(root, "a file beside it");
    assert!(!ran(&log) && log.contains("Checking plugin-abi"), "{log}");
}

/// What an editor and the Finder leave there is no source.
#[test]
fn a_hidden_file_is_no_change() {
    let dir = checkout();
    for name in [".DS_Store", ".#run.proto", ".run.proto.swp", "run.proto~"] {
        put(dir.path(), &format!("proto/protocol/{name}"), "x");
    }
    passes(dir.path(), "with an editor's files");
}
