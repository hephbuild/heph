//! Guards the count behind `hcore::blocking::has_scoped_default`.
//!
//! `hcore::blocking::run` moves a job onto a pool thread, which has no scoped
//! tracing default of its own. When the caller has one (a test capturing
//! logs, the session recorder's thread), the job carries it along, so its
//! events reach the same subscriber. tracing tells a scoped default from the
//! global one only in its `Debug` text, which nothing may depend on (U44), so
//! `hcore::blocking::{set_default, with_default}` count the scoped defaults
//! they set, and `run` reads that count.
//!
//! A scoped default set through tracing's own functions is not counted. It
//! still works on its own thread, and every job run under it silently logs to
//! the global dispatcher instead: a capture misses those events, and nothing
//! fails. This file refuses those calls everywhere but `crates/core/src/blocking.rs`.
//!
//! Scans every workspace member, tests included (a test harness is the usual
//! place a scoped default is set), and the root package's `src/` and `tests/`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::execrunner_gate::{repo_root, workspace_members};

/// The one file allowed to call tracing's scoped-default functions: it wraps
/// them in the counted ones.
const ALLOWED: &str = "crates/core/src/blocking.rs";

/// This file names the patterns it refuses.
const SELF: &str = "tests/root/scoped_dispatch_gate.rs";

/// tracing's uncounted ways to set a scoped default: the free functions (by
/// path, so an import of one is caught too), `SubscriberInitExt::set_default`,
/// and `WithSubscriber`, whose futures set one around each poll.
const UNCOUNTED: &[&str] = &[
    "subscriber::with_default",
    "dispatcher::with_default",
    "subscriber::set_default",
    "dispatcher::set_default",
    ".set_default()",
    ".with_subscriber(",
    ".with_current_subscriber()",
];

/// Every `.rs` file under `dir`, skipping build output.
fn source_files(dir: &Path, out: &mut BTreeSet<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            source_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.insert(path);
        }
    }
}

fn scanned_files(root: &Path) -> BTreeSet<PathBuf> {
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    assert!(
        members.len() > 10,
        "parsed only {} workspace members: the manifest layout changed and this \
         gate is now scanning almost nothing",
        members.len()
    );
    let mut files = BTreeSet::new();
    for member in &members {
        source_files(&root.join(member), &mut files);
    }
    for dir in ["src", "tests"] {
        source_files(&root.join(dir), &mut files);
    }
    files
}

/// The (1-based) lines of `text` that call an uncounted scoped-default function.
fn offending_lines(text: &str) -> impl Iterator<Item = usize> + '_ {
    text.lines().enumerate().filter_map(|(n, line)| {
        // A line that only mentions the call in prose is not a call.
        let code = line.split_once("//").map_or(line, |(code, _)| code);
        UNCOUNTED
            .iter()
            .any(|pat| code.contains(pat))
            .then_some(n + 1)
    })
}

#[test]
fn every_scoped_tracing_default_is_counted() {
    let root = repo_root();
    let mut offenders: Vec<String> = Vec::new();
    for file in scanned_files(&root) {
        let rel = file.strip_prefix(&root).unwrap_or(&file);
        if rel == Path::new(ALLOWED) || rel == Path::new(SELF) {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        offenders.extend(offending_lines(&text).map(|n| format!("{}:{n}", rel.display())));
    }
    assert!(
        offenders.is_empty(),
        "these set a scoped tracing default that `hcore::blocking::run` cannot \
         see, so a job run under it logs to the global dispatcher instead:\n  {}\n\n\
         Use `hcore::blocking::with_default(&dispatch, f)` or \
         `hcore::blocking::set_default(&dispatch)` (`tracing::Dispatch::new(sub)` \
         or `sub.into()` gives the dispatch).",
        offenders.join("\n  ")
    );
}

/// The exemption must stay load-bearing: `blocking.rs` is allowed because it
/// wraps tracing's function, and must keep doing so.
#[test]
fn the_exempt_file_wraps_tracings_set_default() {
    let root = repo_root();
    let text = std::fs::read_to_string(root.join(ALLOWED)).expect("read blocking.rs");
    assert!(
        offending_lines(&text).next().is_some(),
        "`{ALLOWED}` no longer calls tracing's scoped-default functions: drop \
         its exemption, or point it at the file that does"
    );
}

#[test]
fn a_comment_is_not_a_call_and_an_import_is() {
    let text = "// tracing::subscriber::with_default(sub, f)\n\
                use tracing::dispatcher::set_default;\n\
                let _g = registry().set_default();\n\
                hcore::blocking::with_default(&d, f);\n\
                Targets::new().with_default(LevelFilter::INFO);\n";
    assert_eq!(offending_lines(text).collect::<Vec<_>>(), vec![2, 3]);
}
