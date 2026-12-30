//! The toy protocol, whole or with one piece of it changed, and copies of this checkout.

#![allow(dead_code, reason = "each test binary uses its own part")]

use protogen::stamp::SOURCES;
use protogen::{Protocol, descriptor, seal};
use std::path::{Path, PathBuf};

pub const TOY: &str = include_str!("../toy/toy.proto");

/// `text` with each `(old, new)` replaced. An `old` that is not there exactly once would make a
/// test pass without testing anything.
pub fn with(text: &str, changes: &[(&str, &str)]) -> String {
    let mut out = text.to_owned();
    for (old, new) in changes {
        assert_eq!(out.matches(old).count(), 1, "`{old}` is there exactly once");
        out = out.replace(old, new);
    }
    out
}

pub fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Compiles `schema` with the real annotations.
pub fn compile(schema: &str) -> anyhow::Result<Vec<u8>> {
    descriptor::build_toy(&root(), schema)
}

/// Compiles `schema` and reads it.
pub fn read(schema: &str) -> anyhow::Result<Protocol> {
    Ok(Protocol::read(&compile(schema)?, "heph.toy")?)
}

/// A copy of everything that `protogen` reads in this checkout, for a test to change. Nothing
/// generated is in it, as in a fresh clone.
pub fn checkout() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let abi =
        ["ledger", "marks", "exceptions"].map(|n| format!("crates/plugin-abi/protocol/{n}.txt"));
    copy(Path::new("buf.yaml"), dir.path());
    copy(Path::new(protogen::vectors::REVS), dir.path());
    let goldens = (1..).map(seal::golden);
    for golden in goldens.take_while(|golden| root().join(golden).exists()) {
        copy(&golden, dir.path());
    }
    for path in abi.iter().map(String::as_str).chain(SOURCES) {
        copy(Path::new(path), dir.path());
    }
    dir
}

/// Copies a file or a directory of this checkout to the same place below `to`.
fn copy(path: &Path, to: &Path) {
    let from = root().join(path);
    if from.is_dir() {
        for entry in std::fs::read_dir(from).expect("list a directory") {
            copy(&path.join(entry.expect("an entry").file_name()), to);
        }
        return;
    }
    let to = to.join(path);
    std::fs::create_dir_all(to.parent().expect("a parent")).expect("create the directory");
    std::fs::copy(from, to).expect("copy a file");
}
