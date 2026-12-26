//! Guards that nothing but a driver takes an input's `origin_id` apart.
//!
//! An `origin_id` is the driver's own name for where its run reads an input,
//! and opaque to everything else: the host compares it for equality and binds
//! its bytes in the cache key (`docs/CACHE_KEYS.md`). Code that reads a group
//! name or a kind out of one works for the driver it was written against and
//! is wrong for the next. What an input is called is `Input.dep_name`, and the
//! option it was declared in is `Input.origin`.
//!
//! The rule: non-test code outside the driver crates never splits an
//! `origin_id`, looks for a part of it or slices it. A new crate is scanned
//! until it is listed as a driver crate.
//!
//! A text scan, no build, so it sees only an operation written on the name
//! itself. An alias escapes it (`let id = &input.origin_id; id.split('|')`),
//! and so does an id behind any call but `as_str` and `as_ref`.

use super::cache_tier_gate::non_test;
use super::execrunner_gate::{repo_root, rust_files, workspace_members};

/// The crates that define drivers. Each makes its own ids, so what is in them
/// is its own business.
const DRIVER_CRATES: &[&str] = &[
    "crates/builtins",
    "crates/plugin-archive",
    "crates/plugin-buildfile",
    "crates/plugin-devenv",
    "crates/plugin-exec",
    "crates/plugin-gh",
    "crates/plugin-go",
    "crates/plugin-http",
    "crates/plugin-nix",
    "crates/plugin-oci",
];

/// What may stand between the name and the operation, and changes nothing.
const VIEWS: &[&str] = &[".as_str()", ".as_ref()"];

/// How an id is taken apart, as it reads right after the name.
const OPERATIONS: &[&str] = &[
    ".split",
    ".rsplit",
    ".starts_with",
    ".ends_with",
    ".strip_",
    ".find(",
    ".rfind(",
    ".contains(",
    ".trim_start_matches",
    ".trim_end_matches",
    ".get(",
    ".chars()",
    ".replace(",
    "[",
];

/// The 1-based lines of `code` where an `origin_id` is taken apart.
fn taken_apart(code: &str) -> Vec<usize> {
    const NAME: &str = "origin_id";
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let code: String = code
        .lines()
        .flat_map(|line| [line.split_once("//").map_or(line, |(code, _)| code), "\n"])
        .collect();
    let mut lines = Vec::new();
    for (at, _) in code.match_indices(NAME) {
        let (before, from) = code.split_at(at);
        let mut rest = from.strip_prefix(NAME).unwrap_or_default();
        if before.ends_with(is_word) || rest.starts_with(is_word) {
            continue;
        }
        rest = rest.trim_start();
        while let Some(after) = VIEWS.iter().find_map(|view| rest.strip_prefix(view)) {
            rest = after.trim_start();
        }
        if OPERATIONS.iter().any(|op| rest.starts_with(op)) {
            lines.push(before.matches('\n').count() + 1);
        }
    }
    lines
}

#[test]
fn only_a_driver_takes_an_origin_id_apart() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    for driver in DRIVER_CRATES {
        assert!(
            members.iter().any(|m| m == driver),
            "{driver} is listed as a driver crate and is not a workspace member"
        );
    }
    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for member in &members {
        if !DRIVER_CRATES.contains(&member.as_str()) {
            rust_files(&root.join(member).join("src"), &mut files);
        }
    }
    let mut seen = 0usize;
    let mut offenders = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        let code = non_test(&text);
        seen += code.matches("origin_id").count();
        let rel = file.strip_prefix(&root).unwrap_or(&file).display();
        offenders.extend(taken_apart(&code).into_iter().map(|n| format!("{rel}:{n}")));
    }
    // The engine, the SDK, the ABI and driver-support all handle ids.
    assert!(
        seen > 20,
        "found `origin_id` only {seen} times outside the driver crates: the field was renamed, \
         and this gate is scanning almost nothing"
    );
    assert!(
        offenders.is_empty(),
        "these take an input's `origin_id` apart:\n  {}\n\nOnly the driver that wrote an \
         `origin_id` knows what is in it. The dep's name is `Input.dep_name`, and the option the \
         target declared it in is `Input.origin`. A crate that defines a driver goes in \
         DRIVER_CRATES.",
        offenders.join("\n  ")
    );
}

#[test]
fn every_way_of_taking_an_id_apart_is_seen() {
    for code in [
        "let g = input.origin_id.split_once('|');",
        "origin_id.rsplit('|').next()",
        "if input.origin_id.starts_with(\"dep|\") {",
        "origin_id.ends_with(name)",
        "origin_id.strip_prefix(\"dep|\")",
        "i.origin_id.find('|')",
        "i.origin_id.contains(\"dep\")",
        "i.origin_id.trim_start_matches(\"dep|\")",
        "i.origin_id.trim_end_matches(char::is_numeric)",
        "i.origin_id.get(4..)",
        "i.origin_id.chars().skip(4)",
        "i.origin_id.replace('|', \" \")",
        "&i.origin_id[4..]",
        "i.origin_id.as_str().split('|')",
        "i.origin_id\n    .as_ref()\n    // the group\n    .splitn(3, '|')",
    ] {
        assert_eq!(taken_apart(code), [1], "{code}");
    }
    assert_eq!(taken_apart("a\n\nx.origin_id.split('|')"), [3]);
}

#[test]
fn handling_an_id_whole_is_not_flagged() {
    for code in [
        "a.origin_id == b.origin_id",
        "ids.contains(i.origin_id.as_str())",
        "by_origin.get(&input.origin_id)",
        "origin_id: format!(\"dep|{group}\"),",
        "put_bytes(buf, input.origin_id.as_bytes());",
        "let ids = [i.origin_id];",
        "// origin_id.split('|') would be wrong",
        "dep_origin_id.split('|')",
        "origin_ids[0]",
        "",
    ] {
        assert!(taken_apart(code).is_empty(), "{code}");
    }
}
