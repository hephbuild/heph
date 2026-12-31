//! Guards that no consumer counts cache hits from the tier events.
//!
//! `LocalCacheMiss` and `RemoteCacheMiss` fire once per cache *tier* consulted,
//! not once per target. A target served from the remote is also a local miss, so
//! a hit rate computed from them counts every remote hit as a miss, and CI
//! reports a cold cache on a fully cached build. The per-target numbers are
//! `CacheOutcome` / `CacheHitRebuilt`, summed by `hcore::events::CacheCounts`,
//! which every consumer shares.
//!
//! A new consumer that matches on a tier miss compiles, passes its own tests,
//! and counts wrong. So this gate fails on a non-test source file outside the
//! allowlist that names either event.
//!
//! It reads `src/` of each workspace member and of the root package, without
//! each file's `#[cfg(test)] mod`: a test may send a tier event to prove that a
//! consumer *ignores* it. It only walks files and compares text, with no build.

use super::execrunner_gate::{repo_root, rust_files, workspace_members};

/// The tier events that no hit rate may be computed from.
const TIER_MISSES: &[&str] = &["LocalCacheMiss", "RemoteCacheMiss"];

/// Files allowed to name a tier miss outside their tests, and why.
const ALLOWED: &[(&str, &str)] = &[
    ("crates/core/src/events.rs", "defines the events"),
    ("crates/engine/src/engine/result.rs", "emits them"),
    (
        "crates/engine/src/engine/diag.rs",
        "touches the target's progress; counts nothing",
    ),
    (
        "crates/plugin-abi/src/convert/event.rs",
        "passes each event on to a hook as it is; counts nothing",
    ),
    (
        "crates/plugin-abi/src/convert/event/tests.rs",
        "the tests of that, in a file of their own",
    ),
    (
        "crates/plugin-gh/src/tally.rs",
        "an explicit no-op match arm; never counts them",
    ),
    (
        "crates/tui/src/tui/progress.rs",
        "an explicit no-op match arm; never counts them",
    ),
    (
        "crates/telemetry/src/telemetry/collector.rs",
        "the deprecated tier counters, documented as tier events",
    ),
];

/// `text` with each test module blanked out. A test module is a
/// `#[cfg(test)]` directly followed by a top-level `mod`. It runs through the
/// `}` that closes it at column 0, or ends on its own line for `mod x;`.
/// rustfmt puts a top-level module's closing brace there, and `lint`
/// enforces rustfmt.
///
/// Only the module's own lines go: production code after a mid-file test
/// module is still scanned. Its lines are blanked rather than removed, so a
/// line number in the result is the file's. A `#[cfg(test)]` on a single
/// item (a const, a helper fn) is not a module, and its item is kept.
///
/// A line that is exactly `}` inside a multi-line string in the module ends
/// it early. The test code after it is then scanned as production code, so
/// the gate can fail without a reason but misses nothing.
pub(crate) fn non_test(text: &str) -> String {
    enum At {
        Code,
        ModHeader,
        InMod,
    }
    let mut out = String::with_capacity(text.len());
    let mut at = At::Code;
    let mut lines = text.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let trimmed = line.trim_end();
        let blank = match at {
            At::Code => {
                let starts_mod = trimmed == "#[cfg(test)]"
                    && lines.peek().is_some_and(|next| next.starts_with("mod "));
                if starts_mod {
                    at = At::ModHeader;
                }
                starts_mod
            }
            At::ModHeader => {
                // `mod tests;` and `mod tests {}` end on their own line.
                at = if trimmed.ends_with(';') || trimmed.ends_with('}') {
                    At::Code
                } else {
                    At::InMod
                };
                true
            }
            At::InMod => {
                if trimmed == "}" {
                    at = At::Code;
                }
                true
            }
        };
        if !blank {
            out.push_str(line);
        } else if line.ends_with('\n') {
            out.push('\n');
        }
    }
    out
}

/// `line` up to the `//` that starts a line comment, if any. A `//` inside a
/// string literal, such as the addr `"//a:x"`, starts no comment, so the code
/// after it is still code. The scan handles escapes and the `'"'` char literal,
/// which is all that a scan by line needs.
fn strip_line_comment(line: &str) -> &str {
    let bytes = line.as_bytes();
    let mut in_str = false;
    let mut i = 0;
    while let Some(&b) = bytes.get(i) {
        match (in_str, b) {
            (true, b'\\') => i += 1,
            (_, b'"') => in_str = !in_str,
            (false, b'\'') if bytes.get(i + 1..i + 3) == Some(b"\"'") => i += 2,
            (false, b'/') if bytes.get(i + 1) == Some(&b'/') => {
                return line.get(..i).unwrap_or(line);
            }
            _ => {}
        }
        i += 1;
    }
    line
}

/// The 1-based line number of each code line in `code` naming a tier miss. A
/// line that only mentions one in a comment is not a use.
fn tier_mentions(code: &str) -> impl Iterator<Item = usize> + '_ {
    code.lines().enumerate().filter_map(|(n, line)| {
        let code = strip_line_comment(line);
        TIER_MISSES
            .iter()
            .any(|ev| code.contains(ev))
            .then_some(n + 1)
    })
}

/// Every non-test source file in the workspace, relative to the repo root.
fn source_files() -> Vec<(String, String)> {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    assert!(members.len() > 10, "parsed only {} members", members.len());

    let mut files = Vec::new();
    rust_files(&root.join("src"), &mut files);
    for member in &members {
        rust_files(&root.join(member).join("src"), &mut files);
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
fn no_consumer_counts_cache_tier_events() {
    let mut offenders = Vec::new();
    for (rel, text) in source_files() {
        if ALLOWED.iter().any(|(path, _)| *path == rel) {
            continue;
        }
        offenders.extend(tier_mentions(&non_test(&text)).map(|n| format!("{rel}:{n}")));
    }
    assert!(
        offenders.is_empty(),
        "these name `LocalCacheMiss`/`RemoteCacheMiss` outside a test:\n  {}\n\n\
         Those are tier events: they fire per cache tier consulted, so a remote \
         hit is also a local miss, and a hit rate folded from them counts every \
         remote-served target as a miss. Count targets with `CacheOutcome` and \
         `CacheHitRebuilt`, folded by `hcore::events::CacheCounts`. If the file \
         genuinely needs the tier event for something that is not counting \
         (a progress touch, a no-op arm), add it to ALLOWED with the reason.",
        offenders.join("\n  ")
    );
}

/// A file that does not name a tier miss in its production code must not be on
/// the allowlist.
#[test]
fn the_cache_tier_allowlist_is_minimal() {
    let root = repo_root();
    for (path, why) in ALLOWED {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("read allowlisted {path}: {e}"));
        assert!(
            tier_mentions(&non_test(&text)).next().is_some(),
            "`{path}` is allowlisted ({why}) but no longer names a tier miss \
             outside its tests — drop it from ALLOWED"
        );
    }
}

/// A `//` in a string is not a comment: an addr before the event name must
/// not hide it. A real comment still does.
#[test]
fn tier_mentions_see_past_a_string_containing_slashes() {
    let code = "let e = Ev { addr: \"//a:x\".into(), RemoteCacheMiss };\n\
                // RemoteCacheMiss in a comment\n\
                let x = 1; // LocalCacheMiss trailing\n\
                let q = '\"'; RemoteCacheMiss\n\
                let s = \"a \\\" // b\"; LocalCacheMiss\n";
    assert_eq!(tier_mentions(code).collect::<Vec<_>>(), vec![1, 4, 5]);
}

#[test]
fn non_test_blanks_the_test_module_only() {
    let text = "a\n#[cfg(test)]\nconst X: u8 = 1;\nb\n#[cfg(test)]\nmod tests {\nc\n}\n";
    assert_eq!(
        non_test(text),
        "a\n#[cfg(test)]\nconst X: u8 = 1;\nb\n\n\n\n\n"
    );
    assert_eq!(non_test("no tests\n"), "no tests\n");
}

/// Production code after a mid-file test module is still production code, and
/// keeps its line numbers: https://github.com/hephbuild/heph/issues/709
#[test]
fn non_test_keeps_code_after_a_mid_file_test_module() {
    let text = "fn a() {}\n\
                #[cfg(test)]\n\
                mod a_tests {\n    \
                    fn t() {\n        \
                        let _ = LocalCacheMiss;\n    \
                    }\n\
                }\n\
                \n\
                fn b() { RemoteCacheMiss }\n\
                \n\
                #[cfg(test)]\n\
                mod tests {\n    \
                    use super::*;\n\
                }\n";
    let code = non_test(text);
    assert_eq!(code.lines().count(), text.lines().count());
    assert_eq!(tier_mentions(&code).collect::<Vec<_>>(), vec![9]);
}

/// A module whose body is elsewhere (`mod tests;`) or empty ends on its own
/// line; the code after it is kept.
#[test]
fn non_test_ends_a_one_line_module_on_its_line() {
    let text =
        "#[cfg(test)]\nmod tests;\nLocalCacheMiss\n#[cfg(test)]\nmod t {}\nRemoteCacheMiss\n";
    assert_eq!(
        tier_mentions(&non_test(text)).collect::<Vec<_>>(),
        vec![3, 6]
    );
}

/// A file that does not end in a newline keeps its last line unchanged.
#[test]
fn non_test_keeps_a_last_line_without_a_newline() {
    assert_eq!(non_test("a\n#[cfg(test)]\nmod t;"), "a\n\n");
    assert_eq!(non_test("a\nb"), "a\nb");
}
