//! Guards which descriptors a child of heph is given.
//!
//! On macOS a child is given whatever another thread was in the middle of
//! opening, the output pipe of a running target included, and keeps it open for
//! as long as it lives (`crates/proc/src/descriptors.rs`). Only the child can
//! close that gap, so every spawn has to ask for it. One that does not works,
//! passes its own tests, and now and then makes heph wait for somebody else's
//! process.
//!
//! So in each file, the commands built and the calls to
//! `descriptors::pass_only_stdio` (or `_detached`) must be as many, but for
//! those listed here with a reason. It counts, and does not check that a call is
//! on the right command. Test code is left out.

use crate::execrunner_gate::{repo_root, rust_files, workspace_members};
use std::collections::BTreeMap;
use std::path::Path;

/// How many commands a file starts without the call, and why that is right.
const UNMARKED: &[(&str, usize, &str)] = &[
    (
        "crates/engine/src/engine/engine.rs",
        1,
        "`fusermount3`: Linux only, where nothing is opened without close-on-exec",
    ),
    (
        "crates/proc/src/process_supervisor/mod.rs",
        1,
        "the supervisor: `POSIX_SPAWN_CLOEXEC_DEFAULT` is the kernel's version of it",
    ),
    (
        "crates/proc/src/process_supervisor/server.rs",
        2,
        "`umount` and `fusermount3`, run by the supervisor once heph is gone: one \
         thread, and none of heph's descriptors",
    ),
    (
        "crates/selfupdate/src/lib.rs",
        1,
        "replaces heph (`exec`): no child, and what the caller passed goes along",
    ),
    (
        "crates/bench/src/main.rs",
        1,
        "the benchmark tool, not heph",
    ),
    (
        "crates/bench/src/dist.rs",
        1,
        "the benchmark tool, not heph",
    ),
    (
        "crates/bench-corpus/src/lib.rs",
        2,
        "the benchmark tool, not heph",
    ),
];

/// `text` without comments and without the items under a `#[cfg(..test..)]`.
fn production_code(text: &str) -> String {
    let mut out = String::new();
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let code = line.split_once("//").map_or(line, |(code, _)| code);
        let item = code.trim_start();
        if !(item.starts_with("#[cfg(") && item.contains("test") && !item.contains("not(")) {
            out.push_str(code);
            out.push('\n');
            continue;
        }
        let indent = code.len() - item.len();
        let end = format!("{}}}", " ".repeat(indent));
        // To the end of the item: a line closing it, or a one-line item.
        for line in lines.by_ref() {
            let attribute = line.trim_start().starts_with("#[");
            let one_line = line.len() - line.trim_start().len() == indent && line.ends_with(';');
            if line == end || (one_line && !attribute) {
                break;
            }
        }
    }
    out
}

/// The process commands built in `code`: `Command::new` of std or tokio, not
/// clap's and not a type whose name ends in `Command`.
fn commands(code: &str) -> usize {
    let built = code
        .match_indices("Command::new(")
        .filter(|(at, _)| {
            let before = code.get(..*at).unwrap_or_default();
            !before.ends_with("clap::")
                && !before.ends_with(|c: char| c.is_alphanumeric() || c == '_')
        })
        .count();
    built + code.matches("libc::posix_spawn(").count() + code.matches("libc::fork(").count()
}

fn marked(code: &str) -> usize {
    code.matches("descriptors::pass_only_stdio(").count()
        + code
            .matches("descriptors::pass_only_stdio_detached(")
            .count()
}

fn is_test_file(rel: &Path) -> bool {
    rel.components().any(|c| c.as_os_str() == "tests")
        || rel
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s == "tests" || s.ends_with("_tests"))
}

#[test]
fn every_child_is_given_only_its_own_descriptors() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for member in workspace_members(&manifest) {
        rust_files(&root.join(member).join("src"), &mut files);
    }

    let mut total = 0;
    let mut unmarked: BTreeMap<String, usize> = BTreeMap::new();
    for file in files {
        let rel = file.strip_prefix(&root).unwrap_or(&file);
        if is_test_file(rel) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("read a source file");
        let code = production_code(&text);
        total += marked(&code);
        let left = commands(&code).saturating_sub(marked(&code));
        if left > 0 {
            unmarked.insert(rel.display().to_string(), left);
        }
    }
    assert!(
        total >= 5,
        "found {total} marked spawns: this gate reads nothing"
    );

    let listed: BTreeMap<String, usize> = UNMARKED
        .iter()
        .map(|(file, n, _)| ((*file).to_string(), *n))
        .collect();
    assert_eq!(
        unmarked, listed,
        "left: how many commands each file starts without \
         `hproc::descriptors::pass_only_stdio`; right: how many it may (`UNMARKED`).\n\
         Go through `hexecrunner`, or call `pass_only_stdio(&mut cmd)` right before \
         the spawn (`pass_only_stdio_detached` for a child that outlives heph). If \
         neither applies, list the file with the reason."
    );
}

#[test]
fn only_production_commands_are_counted() {
    let text = r#"
fn a() {
    let c = std::process::Command::new("x"); // Command::new("no")
    crate::descriptors::pass_only_stdio(&mut c);
    clap::Command::new("no");
    ForegroundCommand::new("no");
}

#[cfg(test)]
mod testfs;

#[cfg(test)]
#[expect(clippy::panic, reason = "a test")]
mod tests {
    fn b() {
        Command::new("no");
    }
}

fn c() {
    Command::new("y");
}
"#;
    let code = production_code(text);
    assert_eq!((commands(&code), marked(&code)), (2, 1), "{code}");
}
