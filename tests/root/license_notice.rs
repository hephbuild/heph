//! `NOTICE.md` lists every directory that is not under heph's own license.
//!
//! The list is what decides, not the presence of a `LICENSE` file, so a
//! vendored tree added without a line there would be claimed as heph's own, and
//! a line whose tree is gone would promise a license nobody can find.

use std::path::{Path, PathBuf};

/// Directories under `dir` holding a `LICENSE*` file, outermost only: a listed
/// directory covers what is inside it.
fn licensed_dirs(root: &Path, dir: &Path, found: &mut Vec<PathBuf>) {
    let mut children = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap_or_else(|e| panic!("list {}: {e}", dir.display())) {
        let entry = entry.expect("read a directory entry");
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if entry.file_type().expect("file type").is_dir() {
            // Build output and hidden directories are not part of the tree.
            if name != "target" && name != "node_modules" && !name.starts_with('.') {
                children.push(entry.path());
            }
        } else if name.starts_with("LICENSE") {
            found.push(dir.strip_prefix(root).expect("under root").to_path_buf());
            return;
        }
    }
    for child in children {
        licensed_dirs(root, &child, found);
    }
}

#[test]
fn notice_lists_every_directory_under_another_license() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut found = Vec::new();
    for top in ["crates", "gen", "proto", "src", "tools", "example"] {
        licensed_dirs(root, &root.join(top), &mut found);
    }
    let mut found: Vec<String> = found.iter().map(|p| p.display().to_string()).collect();
    found.sort();

    let notice = std::fs::read_to_string(root.join("NOTICE.md")).expect("read NOTICE.md");
    let (_, section) = notice
        .split_once("## Third-party code")
        .expect("NOTICE.md has a third-party section");
    let mut listed: Vec<String> = section
        .lines()
        .filter_map(|l| l.strip_prefix("- `")?.split_once('`'))
        .map(|(dir, _)| dir.to_string())
        .collect();
    listed.sort();
    assert_eq!(
        listed, found,
        "NOTICE.md's list (left) and the directories with a LICENSE file (right) differ"
    );
}
