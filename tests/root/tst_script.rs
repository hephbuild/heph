//! `tst` must run every pass and fail if any did.
//!
//! The script lives in `devenv.nix` and has no test of its own otherwise: a
//! regression to `|| true` would turn CI green over a red suite, and one back
//! to `&&` would hide everything after the first failing pass again. Both are a
//! one-word edit. This runs the script's own text against a stub `cargo` that
//! records each call and fails the one it is told to.
//!
//! Each of the four passes is two calls — `cargo nextest run`, then
//! `cargo test --doc`, because nextest does not run doctests — so a full `tst`
//! is eight calls.

use super::execrunner_gate::rust_files;
use super::lint_gate::{devenv_script, workspace_members};
use super::plugin_agnostic_gate::{read_literal, starts_literal};
use std::collections::BTreeSet;
use std::path::Path;
use std::process::Command;

/// Passes per `tst`: the workspace, then three feature passes.
const PASSES: usize = 4;

/// Calls per `tst`: each pass is a nextest run and a doctest run.
const CALLS: usize = 2 * PASSES;

/// The body of a `scripts.<name>.exec`, with the lists Nix fills in filled in.
fn script(name: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("devenv.nix");
    let devenv = std::fs::read_to_string(&path).expect("read devenv.nix");
    devenv_script(&devenv, name)
}

fn tst_script() -> String {
    script("tst")
}

/// Run `tst` with a stub `cargo` that exits 1 on the call numbered `fail_on`
/// (1-based; 0 never fails). Returns the exit code and each call's arguments.
///
/// `TST_SCOPE` is cleared unless `scope` sets it: CI runs this test inside a
/// step that exports one, and the default-scope assertions must not read it.
fn run_tst(fail_on: usize, args: &[&str], scope: Option<&str>) -> (i32, Vec<String>) {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("calls");
    let stub = dir.path().join("cargo");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\necho \"$*\" >> '{log}'\nn=$(wc -l < '{log}')\n[ \"$n\" -eq {fail_on} ] && exit 1\nexit 0\n",
            log = log.display(),
        ),
    )
    .expect("write stub cargo");
    let mut perms = std::fs::metadata(&stub).expect("stat stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod stub");
    let script = dir.path().join("tst");
    std::fs::write(&script, tst_script()).expect("write script");

    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new("bash");
    cmd.arg(&script).args(args).env("PATH", path);
    match scope {
        Some(scope) => cmd.env("TST_SCOPE", scope),
        None => cmd.env_remove("TST_SCOPE"),
    };
    let status = cmd.status().expect("run bash");
    let calls = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect();
    (status.code().unwrap_or(-1), calls)
}

#[test]
fn every_pass_runs_and_any_failure_fails_the_script() {
    for fail_on in 1..=CALLS {
        let (code, calls) = run_tst(fail_on, &[], None);
        assert_eq!(
            calls.len(),
            CALLS,
            "call {fail_on} failing stopped the rest: {calls:?}"
        );
        assert_ne!(code, 0, "call {fail_on} failed and tst exited 0");
    }
    let (code, calls) = run_tst(0, &[], None);
    assert_eq!((code, calls.len()), (0, CALLS));
}

#[test]
fn every_pass_keeps_going_and_gets_the_extra_args() {
    let (_, calls) = run_tst(0, &["some_filter", "--", "--exact"], None);
    assert_eq!(calls.len(), CALLS, "{calls:?}");
    for call in &calls {
        assert!(call.contains("--no-fail-fast"), "{call}");
        assert!(call.ends_with("some_filter -- --exact"), "{call}");
    }
}

/// Each pass is a nextest run followed by a doctest run over the same crates.
/// Dropping the doc call loses the doctests silently: nextest does not run them.
#[test]
fn each_pass_runs_nextest_then_the_doctests_of_the_same_scope() {
    let (_, calls) = run_tst(0, &[], None);
    for pair in calls.chunks(2) {
        let [nextest, doc] = pair else {
            panic!("an odd number of calls: {calls:?}");
        };
        let nextest_scope = nextest
            .strip_prefix("nextest run ")
            .unwrap_or_else(|| panic!("not a nextest run: {nextest}"));
        let doc_scope = doc
            .strip_prefix("test ")
            .unwrap_or_else(|| panic!("not a cargo test: {doc}"));
        assert!(doc_scope.contains("--doc"), "{doc}");
        // The package selection is everything after the shared flags; the doc
        // call must select at least what the nextest call did. An expression
        // narrows the tests, not the packages, and doctests know none.
        let selection = |call: &str| -> Vec<String> {
            call.replace(&format!("-E {PROTOCOL_FILTER}"), "")
                .split_whitespace()
                .filter(|w| !w.starts_with("--no-") && *w != "--locked" && *w != "--doc")
                .map(str::to_string)
                .collect()
        };
        assert_eq!(
            selection(nextest_scope),
            selection(doc_scope),
            "the doctest call does not cover the nextest call's crates"
        );
    }
}

/// A bare `tst` that runs no test at all is a broken selection, not a pass. A
/// filter, though, legitimately matches nothing in the feature passes, and must
/// not fail them.
#[test]
fn no_tests_fails_a_bare_run_and_warns_under_a_filter() {
    let nextest_calls = |calls: Vec<String>| -> Vec<String> {
        calls
            .into_iter()
            .filter(|c| c.starts_with("nextest run"))
            .collect()
    };

    let bare = nextest_calls(run_tst(0, &[], None).1);
    assert_eq!(bare.len(), PASSES, "{bare:?}");
    for call in &bare {
        assert!(call.contains("--no-tests=fail"), "{call}");
    }

    let filtered = nextest_calls(run_tst(0, &["some_filter"], None).1);
    assert_eq!(filtered.len(), PASSES, "{filtered:?}");
    for call in &filtered {
        assert!(call.contains("--no-tests=warn"), "{call}");
    }
}

#[test]
fn the_default_first_pass_is_the_workspace_without_bin_e2e() {
    let (_, calls) = run_tst(0, &[], None);
    for call in calls.iter().take(2) {
        assert!(call.contains(" --workspace --exclude bin-e2e"), "{call}");
    }
}

/// `TST_SCOPE` replaces the first pass's crates — both its calls — and leaves
/// the feature passes alone.
#[test]
fn tst_scope_replaces_the_first_pass_scope_and_only_that() {
    // Two crates that no feature pass names.
    let (code, calls) = run_tst(0, &["f"], Some("-p tui -p e2e"));
    assert_eq!((code, calls.len()), (0, CALLS), "{calls:?}");
    for call in calls.iter().take(2) {
        assert!(call.contains(" -p tui -p e2e f"), "{call}");
        assert!(!call.contains("--workspace"), "{call}");
    }
    for call in calls.iter().skip(2) {
        assert!(!call.contains("-p tui"), "{call}");
        assert!(
            call.contains("-p plugin-stabby --features host")
                || call.contains("-p plugin-sdk --features stabby")
                || call.contains("--features plugin-protocol"),
            "{call}"
        );
    }
}

/// The package names a cargo command selects with `-p`.
fn selected(call: &str) -> BTreeSet<String> {
    let words: Vec<&str> = call.split_whitespace().collect();
    words
        .windows(2)
        .filter(|w| w.first() == Some(&"-p"))
        .filter_map(|w| w.last().map(|name| name.to_string()))
        .collect()
}

/// The value of `key` in one section of a manifest, as written, on one line.
fn manifest_value<'a>(manifest: &'a str, section: &str, key: &str) -> Option<&'a str> {
    manifest
        .lines()
        .map(str::trim)
        .skip_while(|l| *l != section)
        .skip(1)
        .take_while(|l| !l.starts_with('['))
        .filter_map(|l| l.split_once('='))
        .find(|(k, _)| k.trim().trim_matches('"') == key)
        .map(|(_, v)| v.trim())
}

/// Every member that declares the cargo feature `plugin-protocol` is in the pass
/// that turns it on, in `tst` and in `lint`, and nothing else is.
///
/// The feature is off by default, so a crate left out compiles to nothing in
/// every other pass: its tests never run, and no `--no-tests=fail` can say so,
/// because the pass still has the other crates' tests. Read from the manifests,
/// so a new crate fails here until it is in `pluginProtocolCrateNames`.
#[test]
fn every_crate_of_the_plugin_protocol_is_in_its_test_and_lint_passes() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest = |dir: &str| {
        std::fs::read_to_string(root.join(dir).join("Cargo.toml")).expect("read a Cargo.toml")
    };
    let declaring: BTreeSet<String> = workspace_members(&manifest("."))
        .iter()
        // Not the root, which only passes it on to `engine`.
        .map(|dir| manifest(dir))
        .filter(|m| manifest_value(m, "[features]", "plugin-protocol").is_some())
        .map(|m| {
            let name = manifest_value(&m, "[package]", "name").expect("a package has a name");
            name.trim_matches('"').to_string()
        })
        .collect();
    assert!(
        declaring.contains("plugin-abi"),
        "the manifests are not read as this test expects: {declaring:?}"
    );

    let on = "--features plugin-protocol";
    let (_, calls) = run_tst(0, &[], None);
    let tests: Vec<&String> = calls.iter().filter(|c| c.contains(on)).collect();
    assert_eq!(tests.len(), 2, "a nextest run and a doctest run: {calls:?}");
    let lint = script("lint");
    let clippy: Vec<&str> = lint
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("cargo clippy") && l.contains(on))
        .collect();
    assert_eq!(clippy.len(), 1, "one clippy pass in `lint`: {clippy:?}");

    for call in tests.into_iter().map(String::as_str).chain(clippy) {
        assert_eq!(
            selected(call),
            declaring,
            "left: what this pass selects; right: the crates that declare \
             `plugin-protocol`. Make `pluginProtocolCrateNames` in devenv.nix \
             list exactly those. {call}"
        );
    }
}

/// What the pass with `plugin-protocol` runs, as a nextest expression: every
/// test of the other crates, and of `engine` only what is under a name that
/// starts with `protocol_`.
const PROTOCOL_FILTER: &str = "not package(=engine) or test(/(^|::)protocol_/)";

/// Only the pass with `plugin-protocol` is narrowed: an expression on another
/// pass would leave tests out that no pass runs. The narrowing stands before
/// the extra args, and nextest runs what matches both.
#[test]
fn only_the_plugin_protocol_pass_is_narrowed() {
    let (_, calls) = run_tst(0, &["some_filter"], None);
    let narrowed: Vec<&String> = calls.iter().filter(|c| c.contains(" -E ")).collect();
    let [call] = narrowed.as_slice() else {
        panic!("one call has an expression: {narrowed:?}");
    };
    assert!(call.starts_with("nextest run "), "{call}");
    assert!(
        call.contains(&format!(
            " --features plugin-protocol -E {PROTOCOL_FILTER} some_filter"
        )),
        "{call}"
    );
}

/// A piece of Rust source, as far as [`behind_the_feature`] tells them apart.
#[derive(Debug, PartialEq)]
enum Tok {
    Word(String),
    Str(String),
    Punct(char),
}

/// The source without comments, each piece with its 1-based line.
fn tokens(text: &str) -> Vec<(usize, Tok)> {
    let chars: Vec<char> = text.chars().collect();
    let at = |i: usize| chars.get(i).copied();
    let mut out = Vec::new();
    let (mut i, mut line) = (0, 1);
    while let Some(c) = at(i) {
        let start = i;
        match (c, at(i + 1)) {
            ('/', Some('/')) => {
                while at(i).is_some_and(|c| c != '\n') {
                    i += 1;
                }
            }
            ('/', Some('*')) => {
                let mut nest = 0usize;
                while i < chars.len() {
                    match (at(i), at(i + 1)) {
                        (Some('/'), Some('*')) => {
                            nest += 1;
                            i += 2;
                        }
                        (Some('*'), Some('/')) => {
                            nest -= 1;
                            i += 2;
                            if nest == 0 {
                                break;
                            }
                        }
                        _ => i += 1,
                    }
                }
            }
            ('"' | 'r' | 'b', _) if starts_literal(&chars, i) => {
                let (s, end, _) = read_literal(&chars, i);
                out.push((line, Tok::Str(s)));
                i = end;
            }
            // A char literal, or else a lifetime, whose quote says nothing.
            ('\'', Some('\\')) => {
                i += 3;
                while at(i).is_some_and(|c| c != '\'') {
                    i += 1;
                }
                i += 1;
            }
            ('\'', _) => i += if at(i + 2) == Some('\'') { 3 } else { 1 },
            _ if c.is_alphanumeric() || c == '_' => {
                while at(i).is_some_and(|c| c.is_alphanumeric() || c == '_') {
                    i += 1;
                }
                out.push((line, Tok::Word(chars[start..i].iter().collect())));
            }
            _ => {
                if !c.is_whitespace() {
                    out.push((line, Tok::Punct(c)));
                }
                i += 1;
            }
        }
        let end = i.min(chars.len());
        line += chars[start..end].iter().filter(|c| **c == '\n').count();
    }
    out
}

/// What is between an attribute's brackets: all of it, and for a
/// `cfg_attr(condition, attributes)` the part after the condition.
struct Attr<'a> {
    all: &'a [(usize, Tok)],
    adds: Option<&'a [(usize, Tok)]>,
}

impl<'a> Attr<'a> {
    fn new(all: &'a [(usize, Tok)]) -> Self {
        let mut nest = 0usize;
        let comma = all.iter().position(|(_, t)| {
            match t {
                Tok::Punct('(') => nest += 1,
                Tok::Punct(')') => nest = nest.saturating_sub(1),
                _ => {}
            }
            nest == 1 && *t == Tok::Punct(',')
        });
        let adds = (Self::first(all) == Some("cfg_attr"))
            .then(|| comma.and_then(|c| all.get(c + 1..)))
            .flatten();
        Self { all, adds }
    }

    fn first(toks: &[(usize, Tok)]) -> Option<&str> {
        Self::words(toks).next()
    }

    fn words(toks: &[(usize, Tok)]) -> impl Iterator<Item = &str> {
        toks.iter().filter_map(|(_, t)| match t {
            Tok::Word(w) => Some(w.as_str()),
            _ => None,
        })
    }

    /// Whether what it stands on is there, or runs, only with the feature.
    /// `cfg(not(feature = "plugin-protocol"))` says the opposite, and a
    /// `cfg_attr` counts for what it adds: a lint level changes no test.
    fn needs_the_feature(&self) -> bool {
        let is = |t: Option<&(usize, Tok)>, p: char| t.is_some_and(|(_, t)| *t == Tok::Punct(p));
        let word = |t: Option<&(usize, Tok)>, w: &str| matches!(t, Some((_, Tok::Word(found))) if found == w);
        let mut named = (0..self.all.len()).filter(|&i| {
            matches!(self.all.get(i), Some((_, Tok::Str(s))) if s == "plugin-protocol")
                && i >= 2
                && is(self.all.get(i - 1), '=')
                && word(self.all.get(i - 2), "feature")
        });
        match Self::first(self.all) {
            Some("cfg") => named.any(|i| {
                !(i >= 4 && is(self.all.get(i - 3), '(') && word(self.all.get(i - 4), "not"))
            }),
            Some("cfg_attr") => {
                named.next().is_some()
                    && Self::words(self.adds.unwrap_or_default())
                        .any(|w| matches!(w, "test" | "ignore" | "path" | "cfg"))
            }
            _ => false,
        }
    }

    /// `#[test]`, `#[tokio::test(…)]`, `#[rstest]`, `cfg_attr(…, test)`.
    fn makes_a_test(&self) -> bool {
        let name = self.adds.unwrap_or(self.all);
        let path = name
            .iter()
            .take_while(|(_, t)| matches!(t, Tok::Word(_) | Tok::Punct(':')))
            .count();
        Self::words(name.get(..path).unwrap_or_default())
            .last()
            .is_some_and(|w| w.contains("test"))
    }
}

/// What an attribute of `text` puts behind `plugin-protocol` and that is or can
/// hold a test: a file, a module, a test function, a macro call (what it
/// expands to can't be read here). Each with its line, and whether the name it
/// is under starts with `protocol_`, the file's own path aside.
///
/// It reads text and doesn't resolve anything: an attribute that a macro
/// writes is not seen.
fn behind_the_feature(text: &str) -> Vec<(usize, String, bool)> {
    let toks = tokens(text);
    let word = |i: usize| match toks.get(i) {
        Some((_, Tok::Word(w))) => Some(w.as_str()),
        _ => None,
    };
    let is = |i: usize, p: char| matches!(toks.get(i), Some((_, Tok::Punct(c))) if *c == p);
    let named = |name: &str| name.starts_with("protocol_");

    let mut found = Vec::new();
    let mut attrs: Vec<Attr> = Vec::new();
    // The inline modules around `i`: the brace depth each stands at, and
    // whether its name puts what it holds in the pass.
    let mut around: Vec<(usize, bool)> = Vec::new();
    let mut depth = 0usize;
    let mut i = 0;
    while let Some(&(line, _)) = toks.get(i) {
        let inner = is(i, '#') && is(i + 1, '!') && is(i + 2, '[');
        if inner || (is(i, '#') && is(i + 1, '[')) {
            let open = i + 1 + usize::from(inner);
            let mut end = open;
            let mut nest = 0usize;
            while end < toks.len() {
                if is(end, '[') {
                    nest += 1;
                } else if is(end, ']') {
                    nest -= 1;
                    if nest == 0 {
                        break;
                    }
                }
                end += 1;
            }
            let attr = Attr::new(toks.get(open + 1..end).unwrap_or_default());
            if !inner {
                attrs.push(attr);
            } else if attr.needs_the_feature() {
                let inside = around.iter().any(|(_, named)| *named);
                found.push((line, "#![…]".to_string(), inside));
            }
            i = end + 1;
            continue;
        }

        let block = std::mem::take(&mut attrs);
        if block.iter().any(Attr::needs_the_feature) {
            let mut j = i;
            while let Some("pub" | "async" | "unsafe" | "const" | "extern") = word(j) {
                j += 1;
                if is(j, '(') {
                    while j < toks.len() && !is(j, ')') {
                        j += 1;
                    }
                    j += 1;
                } else if matches!(toks.get(j), Some((_, Tok::Str(_)))) {
                    j += 1;
                }
            }
            let item = match word(j) {
                Some(kind @ "mod") => Some((kind, word(j + 1).unwrap_or_default())),
                Some(kind @ "fn") if block.iter().any(Attr::makes_a_test) => {
                    Some((kind, word(j + 1).unwrap_or_default()))
                }
                // The definition of a macro is no test; its call may be some.
                Some("macro_rules") => None,
                _ => {
                    // A path before the `!`; one `:` alone ends a field's name.
                    while is(j, ':')
                        || is(j, '$')
                        || (word(j).is_some() && is(j + 1, ':') && is(j + 2, ':'))
                    {
                        j += 1;
                    }
                    word(j).filter(|_| is(j + 1, '!')).map(|m| ("macro", m))
                }
            };
            if let Some((kind, name)) = item {
                let inside =
                    around.iter().any(|(_, named)| *named) || (kind != "macro" && named(name));
                found.push((line, format!("{kind} {name}"), inside));
            }
        }

        if word(i) == Some("mod") && is(i + 2, '{') {
            around.push((depth, word(i + 1).is_some_and(named)));
        } else if is(i, '{') {
            depth += 1;
        } else if is(i, '}') {
            depth = depth.saturating_sub(1);
            around.retain(|(at, _)| *at < depth);
        }
        i += 1;
    }
    found
}

/// The `[[test]]` targets of a manifest that need `plugin-protocol`.
fn test_targets_behind_the_feature(manifest: &str) -> Vec<String> {
    let lines: Vec<&str> = manifest
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .collect();
    lines
        .iter()
        .enumerate()
        .filter(|(_, l)| **l == "[[test]]")
        .filter_map(|(at, _)| {
            let target: Vec<&str> = lines
                .iter()
                .skip(at + 1)
                .take_while(|l| !l.starts_with('['))
                .copied()
                .collect();
            let name = target
                .iter()
                .filter_map(|l| l.split_once('='))
                .find(|(k, _)| k.trim() == "name")
                .map(|(_, v)| v.trim().trim_matches('"').to_string())
                .unwrap_or_default();
            let needs = target.iter().any(|l| l.contains("\"plugin-protocol\""));
            needs.then_some(name)
        })
        .collect()
}

/// Every test of `engine` that is behind `plugin-protocol` is under a name that
/// starts with `protocol_`, which is all that the pass with the feature runs of
/// `engine`. With another name it runs in no pass, and nothing else says so.
#[test]
fn every_engine_test_behind_the_plugin_protocol_has_a_name_its_pass_runs() {
    let engine = Path::new(env!("CARGO_MANIFEST_DIR")).join("crates/engine");
    let mut files = Vec::new();
    rust_files(&engine.join("src"), &mut files);
    rust_files(&engine.join("tests"), &mut files);

    let mut seen = BTreeSet::new();
    let mut unnamed = Vec::new();
    for file in &files {
        let rel = file.strip_prefix(&engine).unwrap_or(file);
        // In `src` a file's path is its module's. A file in `tests/` can be a
        // binary of its own, whose name is in no test's name.
        let by_path = rel.starts_with("src")
            && rel
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with("protocol_"));
        let text = std::fs::read_to_string(file).expect("read a source file");
        for (line, what, named) in behind_the_feature(&text) {
            if !named && !by_path {
                unnamed.push(format!("crates/engine/{}:{line}: {what}", rel.display()));
            }
            seen.insert(what);
        }
    }
    let manifest = std::fs::read_to_string(engine.join("Cargo.toml")).expect("read Cargo.toml");
    unnamed.extend(
        test_targets_behind_the_feature(&manifest)
            .into_iter()
            .map(|name| format!("crates/engine/Cargo.toml: [[test]] {name}")),
    );

    assert!(
        seen.contains("mod protocol_key"),
        "the sources are not read as this test expects: `engine`'s key test is \
         behind the feature, and this found only {seen:?}"
    );
    assert!(
        unnamed.is_empty(),
        "behind `plugin-protocol`, under a name that `tst` runs in no pass:\n  {}\n\
         With the feature on, `tst` runs of `engine` only the tests under a module or \
         a function whose name starts with `protocol_`. Give it such a name. For a \
         macro call, a `#![cfg(…)]` or a `[[test]]`, the names of the tests can't be \
         read here: put the tests in such a module, and the attribute on the module.",
        unnamed.join("\n  ")
    );
}

#[test]
fn what_is_behind_the_plugin_protocol_is_read_from_the_source() {
    let on = r#"#[cfg(feature = "plugin-protocol")]"#;
    // The source, and what is found: each with whether the pass runs it.
    let cases: &[(String, &[(&str, bool)])] = &[
        (
            format!("{on}\nmod protocol_a;"),
            &[("mod protocol_a", true)],
        ),
        (format!("{on}\nmod a;"), &[("mod a", false)]),
        (
            format!("{on} mod my_protocol_a;"),
            &[("mod my_protocol_a", false)],
        ),
        (format!("{on} mod protocol;"), &[("mod protocol", false)]),
        (format!("{on} pub(crate) mod a {{}}"), &[("mod a", false)]),
        (
            format!("#[cfg(test)]\n{on}\n/// Doc.\n// Why.\nmod a;"),
            &[("mod a", false)],
        ),
        (
            "#[cfg(all(\n    test,\n    feature = \"plugin-protocol\",\n))]\nmod a;".into(),
            &[("mod a", false)],
        ),
        // A test function, whichever attribute comes first; no other function.
        (format!("{on}\n#[test]\nfn a() {{}}"), &[("fn a", false)]),
        (
            format!("#[test]\n{on}\nfn protocol_a() {{}}"),
            &[("fn protocol_a", true)],
        ),
        (
            format!("#[tokio::test(flavor = \"multi_thread\")]\n{on}\nasync fn a() {{}}"),
            &[("fn a", false)],
        ),
        (
            format!("{on} pub fn a() {{}} {on} use b::c; {on} struct D;"),
            &[],
        ),
        (
            r#"#[cfg(all(test, feature = "plugin-protocol"))] fn helper() {}"#.into(),
            &[],
        ),
        (
            r#"#[cfg_attr(feature = "plugin-protocol", test)] fn a() {}"#.into(),
            &[("fn a", false)],
        ),
        (
            r#"#[test] #[cfg_attr(not(feature = "plugin-protocol"), ignore)] fn a() {}"#.into(),
            &[("fn a", false)],
        ),
        // A lint level changes no test.
        (
            r#"#[cfg_attr(all(test, feature = "plugin-protocol"), expect(dead_code))] mod a;"#
                .into(),
            &[],
        ),
        // The feature off, and other features.
        (
            r#"#[cfg(not(feature = "plugin-protocol"))] mod a;"#.into(),
            &[],
        ),
        (r#"#[cfg(feature = "test-support")] mod a;"#.into(), &[]),
        (r#"#[doc = "plugin-protocol"] mod a;"#.into(), &[]),
        // The name of a macro is in no test's name.
        (
            format!("{on} protocol_cases! {{ a, b }}"),
            &[("macro protocol_cases", false)],
        ),
        (format!("{on} a::cases!(b);"), &[("macro cases", false)]),
        (format!("{on} macro_rules! cases {{ () => {{}} }}"), &[]),
        (
            format!("macro_rules! c {{ ($n:ident) => {{ {on} #[test] fn $n() {{}} }} }}"),
            &[("fn ", false)],
        ),
        // The module around it gives the name, and only while it is open.
        (
            format!(
                "mod protocol_a {{ {on} #[test] fn a() {{ if x {{}} }} {on} cases!(); }} {on} mod b;"
            ),
            &[("fn a", true), ("macro cases", true), ("mod b", false)],
        ),
        (
            r#"#![cfg(feature = "plugin-protocol")] #[test] fn a() {}"#.into(),
            &[("#![…]", false)],
        ),
        // Text that only looks like it.
        (format!("// {on}\n/* /* */ {on} */ mod a;"), &[]),
        (format!("const A: &str = r##\"{on} mod a;\"##; mod b;"), &[]),
        (
            format!(
                "fn a<'x>(q: char) -> bool {{ q == '\"' || q == '\\'' || q == '{{' }} {on} mod b;"
            ),
            &[("mod b", false)],
        ),
    ];
    for (source, want) in cases {
        let got = behind_the_feature(source);
        let got: Vec<(&str, bool)> = got.iter().map(|(_, w, n)| (w.as_str(), *n)).collect();
        assert_eq!(got.as_slice(), *want, "{source}");
    }

    let lines = format!("//! a\n/* b\n*/\nconst C: &str = \"d\n\";\n{on}\nmod e;\n");
    assert_eq!(
        behind_the_feature(&lines),
        [(7, "mod e".to_string(), false)]
    );
}

#[test]
fn test_targets_behind_the_plugin_protocol_are_read_from_the_manifest() {
    let manifest = r#"
[features]
plugin-protocol = ["hplugin-abi/plugin-protocol"]

[[test]]
name = "a"
required-features = ["plugin-protocol"]

[[test]]
# required-features = ["plugin-protocol"]
name = "b"

[[test]]
required-features = [
    "test-support",
    "plugin-protocol",
]
name = "protocol_c"

[[bench]]
name = "d"
required-features = ["plugin-protocol"]
"#;
    assert_eq!(
        test_targets_behind_the_feature(manifest),
        ["a", "protocol_c"]
    );
}
