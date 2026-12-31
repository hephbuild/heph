//! Guards that there is one table of the secrets to remove from plugin log
//! lines.
//!
//! The engine puts every credential's material into a process-global table,
//! and heph removes what is in it from each line a plugin forwards. The table
//! and the code that prints a plugin's line live in `crates/plugin-runtime`,
//! which every plugin interface uses. An interface with its own copy would read
//! a table that the engine never fills, and would print credentials in clear.
//! The tests of both copies would still pass, because each fills its own table.
//!
//! So the table's parts are defined in one file. The only way to print a line
//! under a plugin's own target is a callsite built at runtime, and only that
//! file may use one. This also finds a renamed copy, which still needs it.
//!
//! The scan is a directory walk and a small lexer, without a build, so that it
//! stays cheap.

use super::execrunner_gate::{repo_root, rust_files, workspace_members};
use super::plugin_agnostic_gate::scan;

/// The file that holds the table.
const HOME: &str = "crates/plugin-runtime/src/logs.rs";

/// What makes a file hold such a table: its type, the functions that fill it,
/// and what prints a plugin's line.
const PARTS: &[&str] = &[
    "struct LiveRedactions",
    "fn add_log_redaction",
    "fn rotate_log_redaction",
    "fn seed_log_redaction",
    "identify_callsite!",
    "callsite::register(",
];

/// Which of [`PARTS`] `text`'s code (not its comments, strings or tests) has.
fn parts_in(text: &str) -> Vec<&'static str> {
    let scanned = scan(text);
    PARTS
        .iter()
        .copied()
        .filter(|part| scanned.code.iter().any(|(_, line)| line.contains(part)))
        .collect()
}

/// Every file with a part of the table, and the parts it has.
fn holders(files: impl IntoIterator<Item = (String, String)>) -> Vec<(String, Vec<&'static str>)> {
    files
        .into_iter()
        .map(|(name, text)| {
            let parts = parts_in(&text);
            (name, parts)
        })
        .filter(|(_, parts)| !parts.is_empty())
        .collect()
}

#[test]
fn plugin_logs_have_one_table_of_secrets() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let mut dirs = vec![root.join("src")];
    dirs.extend(
        workspace_members(&manifest)
            .iter()
            .map(|m| root.join(m).join("src")),
    );
    let mut files = Vec::new();
    for dir in &dirs {
        rust_files(dir, &mut files);
    }
    let texts = files.iter().filter_map(|file| {
        let rel = file.strip_prefix(&root).unwrap_or(file);
        let text = std::fs::read_to_string(file).ok()?;
        Some((rel.display().to_string(), text))
    });
    assert_eq!(
        holders(texts),
        vec![(HOME.to_owned(), PARTS.to_vec())],
        "the table of secrets cut from plugin log lines must exist once, whole, in {HOME}. A \
         second one is filled by nobody, so the interface that reads it prints credentials: \
         forward a plugin's line through `hplugin_runtime::logs::emit` instead"
    );
}

/// The gate finds a second table, copied whole or renamed, and nothing in a
/// file that only uses the first.
#[test]
fn a_second_table_is_found() {
    let home = std::fs::read_to_string(repo_root().join(HOME)).expect("read the table");
    let copy = "crates/other/src/logs.rs";
    let found = |text: &str| {
        holders([
            (HOME.to_owned(), home.clone()),
            (copy.to_owned(), text.to_owned()),
        ])
        .iter()
        .any(|(name, _)| name == copy)
    };
    assert!(found(&home), "a copy of the file");
    assert!(
        found("fn site() { FieldSet::new(F, tracing_core::identify_callsite!(cs)) }"),
        "a renamed copy"
    );
    assert!(!found(
        "// fn add_log_redaction\nfn f() { hplugin_runtime::logs::add_log_redaction(key, v); }"
    ));
}
