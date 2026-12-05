//! Every temporary directory in the workspace is a `hcore::fsutil::TempDir`.
//!
//! An engine run, a stage or a cache seals what it writes read-only (`0555`
//! directories). `tempfile::TempDir`'s drop removes itself with
//! `remove_dir_all`, which cannot unlink the children of such a directory,
//! and it ignores the failure: the whole directory stays in `$TMPDIR` for
//! good. That was 466 directories on one machine in one day, some holding a
//! ~240 MB Go toolchain. `hcore::fsutil::TempDir` restores the write bits and
//! removes them.
//!
//! A test that creates a `tempfile` directory compiles, passes, and leaks
//! only once something it ran sealed a tree in it, so nothing else notices.
//! This gate fails on any of these outside the allowlist:
//!
//!   - `tempfile::tempdir()` / `tempfile::tempdir_in(..)` / `tempfile::TempDir`;
//!   - a `use tempfile::…` naming `tempdir`, `tempdir_in` or `TempDir`, or a
//!     glob (which brings them in unqualified);
//!   - a `tempfile::Builder` chain ending in `.tempdir()` / `.tempdir_in(..)`
//!     whose statement does not hand the result to `hcore::fsutil::TempDir::from`.
//!
//! Temp *files* (`NamedTempFile`, `tempfile::tempfile()`) are not directories
//! and are not checked.
//!
//! Scope: every `.rs` file of every workspace member and of the root package,
//! production code included. Production code holds no temp dir today; one
//! that does would leak the same way.
//!
//! Cheap on purpose: a walk and some string work, no build.

use super::cache_tier_gate::strip_line_comment;
use super::execrunner_gate::{repo_root, rust_files, workspace_members};

/// Paths (a file, or a directory with its trailing `/`) allowed to create a
/// `tempfile` directory, and why.
const ALLOWED: &[(&str, &str)] = &[
    (
        "crates/bin-e2e/",
        "links no workspace crate by design: it spawns the shipped binary as a \
         user would, so `hcore` is not a dependency it may take",
    ),
    (
        "crates/core/src/fsutil.rs",
        "defines `TempDir` over `tempfile`, and its test proves tempfile's leak",
    ),
    (
        "tests/root/tempdir_gate.rs",
        "this gate, which spells the patterns it looks for",
    ),
];

/// What to write instead, quoted by every failure.
const INSTEAD: &str = "Use `hcore::fsutil::tempdir()` (type `hcore::fsutil::TempDir`; inside \
     `crates/core`, `crate::fsutil::tempdir()`), or `htestkit::WorkspaceBuilder` / the e2e \
     `common::Workspace` for a workspace with an engine. A `tempfile::Builder` chain keeps \
     its options and ends in `.map(hcore::fsutil::TempDir::from)`. Why: `tempfile::TempDir`'s \
     drop cannot remove the read-only (0555) trees an engine run, a stage or a cache leaves \
     in it, and ignores the failure, so the whole directory leaks into $TMPDIR.";

/// Fully qualified spellings that are always an offence.
const QUALIFIED: &[&str] = &["tempfile::tempdir", "tempfile::TempDir"];

/// Names a `use tempfile::…` may not import.
const IMPORTS: &[&str] = &["tempdir", "tempdir_in", "TempDir"];

/// The `tempfile::Builder` methods that create a directory.
const BUILDER_DIRS: &[&str] = &[".tempdir()", ".tempdir_in("];

/// What a builder chain's statement must contain to be the paved road.
const WRAPPED: &str = "TempDir::from";

/// The 1-based line numbers in `text` that create or import a `tempfile`
/// directory. Comments are not code: a line only mentioning one is fine.
fn offences(text: &str) -> Vec<usize> {
    let code: Vec<&str> = text.lines().map(strip_line_comment).collect();
    let mut found = Vec::new();
    for (i, &line) in code.iter().enumerate() {
        let offends = if QUALIFIED.iter().any(|p| line.contains(p)) {
            true
        } else if let Some(at) = line.find("use tempfile::") {
            // A `use` may span lines (`use tempfile::{\n  TempDir,\n};`).
            let stmt = statement(&code, i, line.get(at..).unwrap_or(line));
            stmt.contains('*')
                || stmt
                    .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                    .any(|tok| IMPORTS.contains(&tok))
        } else {
            BUILDER_DIRS.iter().any(|p| line.contains(p))
                && !statement(&code, i, line).contains(WRAPPED)
        };
        if offends {
            found.push(i + 1);
        }
    }
    found
}

/// `first` and the code lines after line `i`, through the one that ends the
/// statement with `;` (at most 8 lines on: a chain is short, and a missing
/// `;` must not swallow the file).
fn statement(code: &[&str], i: usize, first: &str) -> String {
    let mut stmt = first.to_owned();
    if first.trim_end().ends_with(';') {
        return stmt;
    }
    for line in code.iter().skip(i + 1).take(8) {
        stmt.push('\n');
        stmt.push_str(line);
        if line.trim_end().ends_with(';') {
            break;
        }
    }
    stmt
}

/// Whether the allowlist entry `path` covers the file `rel`.
fn covers(path: &str, rel: &str) -> bool {
    if path.ends_with('/') {
        rel.starts_with(path)
    } else {
        rel == path
    }
}

/// Every `.rs` file of the root package and of each workspace member,
/// relative to the repo root.
fn source_files() -> Vec<(String, String)> {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    assert!(
        members.len() > 10,
        "parsed only {} workspace members: the manifest layout changed and this gate \
         is scanning almost nothing",
        members.len()
    );
    let mut files = Vec::new();
    for dir in ["src", "tests", "benches", "examples"] {
        rust_files(&root.join(dir), &mut files);
    }
    for member in &members {
        rust_files(&root.join(member), &mut files);
    }
    files
        .into_iter()
        .filter_map(|file| {
            let text = std::fs::read_to_string(&file).ok()?;
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .display()
                .to_string();
            Some((rel, text))
        })
        .collect()
}

#[test]
fn every_temp_dir_is_a_paved_road_temp_dir() {
    let files = source_files();
    assert!(
        files.len() > 500,
        "found only {} source files: the walk is broken and this gate is scanning \
         almost nothing",
        files.len()
    );
    let mut offenders = Vec::new();
    for (rel, text) in &files {
        if ALLOWED.iter().any(|(path, _)| covers(path, rel)) {
            continue;
        }
        offenders.extend(offences(text).into_iter().map(|n| format!("{rel}:{n}")));
    }
    assert!(
        offenders.is_empty(),
        "these create a `tempfile` temp directory:\n  {}\n\n{INSTEAD}\n\nA crate that \
         cannot depend on `core` (it is a dependency of `core`) goes on ALLOWED in \
         tests/root/tempdir_gate.rs, with its reason.",
        offenders.join("\n  ")
    );
}

/// The allowlist must not rot: an entry that no longer creates a `tempfile`
/// directory leaves the list.
#[test]
fn the_tempdir_allowlist_is_minimal() {
    let files = source_files();
    for (path, why) in ALLOWED {
        let used = files
            .iter()
            .any(|(rel, text)| covers(path, rel) && !offences(text).is_empty());
        assert!(
            used,
            "`{path}` is allowlisted ({why}) but creates no `tempfile` directory any \
             more: drop it from ALLOWED"
        );
    }
}

#[test]
fn offences_see_each_spelling() {
    let cases: &[(&str, &[usize])] = &[
        ("let d = tempfile::tempdir().unwrap();", &[1]),
        ("let d = tempfile::tempdir_in(p)?;", &[1]),
        ("fn f(d: &tempfile::TempDir) {}", &[1]),
        ("let d = tempfile::TempDir::with_prefix(\"x\")?;", &[1]),
        ("use tempfile::tempdir;", &[1]),
        ("use tempfile::TempDir;", &[1]),
        ("use tempfile::*;", &[1]),
        (
            "use tempfile::{\n    NamedTempFile,\n    TempDir,\n};",
            &[1],
        ),
        // A `//` inside a string starts no comment.
        ("f(\"//p:a\", tempfile::tempdir()?);", &[1]),
        (
            "let d = tempfile::Builder::new()\n    .prefix(\"hs\")\n    .tempdir_in(\"/tmp\")\n    .expect(\"tempdir\");",
            &[3],
        ),
        ("let d = Builder::new().tempdir()?;", &[1]),
    ];
    for (text, want) in cases {
        assert_eq!(offences(text), *want, "{text}");
    }
}

#[test]
fn offences_pass_the_paved_road_and_temp_files() {
    let fine = [
        "let d = hcore::fsutil::tempdir()?;",
        "let d = crate::fsutil::tempdir()?;",
        "fn f(d: &hcore::fsutil::TempDir) {}",
        "use hcore::fsutil::{TempDir, tempdir};",
        "use tempfile::NamedTempFile;",
        "use tempfile::{NamedTempFile, SpooledTempFile};",
        "let f = tempfile::NamedTempFile::new()?;",
        "let f = tempfile::tempfile()?;",
        // Prose is not code.
        "// Not `tempfile::TempDir`: it leaks read-only trees.",
        "/// A `tempfile::tempdir()` would leak.",
        "let d = tempfile::Builder::new()\n    .prefix(\"hs\")\n    .tempdir_in(\"/tmp\")\n    .map(hcore::fsutil::TempDir::from)\n    .expect(\"tempdir\");",
    ];
    for text in fine {
        assert_eq!(offences(text), Vec::<usize>::new(), "{text}");
    }
}
