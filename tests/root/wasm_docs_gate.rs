//! Guards that no public text names `crates/plugin-wasm-cdylib`. That crate is a proof of concept that
//! may change or disappear, and users would take a public mention as a promise.

use super::execrunner_gate::repo_root;
use std::path::{Path, PathBuf};

/// Every file under `dir`.
fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("list {}: {e}", dir.display())) {
        let path = entry.expect("a directory entry").path();
        if path.is_dir() {
            files(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[test]
fn the_wasm_proof_of_concept_is_not_documented() {
    let root = repo_root();
    let mut texts = Vec::new();
    files(&root.join("docs"), &mut texts);
    for entry in std::fs::read_dir(&root).expect("list the root") {
        let entry = entry.expect("a directory entry");
        if entry.file_name().to_string_lossy().starts_with("README") {
            texts.push(entry.path());
        }
    }
    for expected in ["docs/CLI.md", "docs/PLUGINS.md", "README.md"] {
        assert!(texts.contains(&root.join(expected)), "reads no {expected}");
    }

    let naming: Vec<_> = texts
        .iter()
        .filter(|path| {
            let text = std::fs::read(path).expect("read a text");
            let text = String::from_utf8_lossy(&text).to_lowercase();
            text.contains("wasm") || text.contains("webassembly")
        })
        .collect();
    assert!(
        naming.is_empty(),
        "these name the proof of concept `wasm`, which no public text may do: {naming:?}"
    );
}
