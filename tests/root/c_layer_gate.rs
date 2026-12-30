//! Guards on the `C layer` jobs, whose failures are quiet: a path left out of
//! the gate's filter, a checker that is off, or a pass that no job runs.

use super::ci_gate::{field, filters, job, job_ids, parsed, steps};
use super::execrunner_gate::rust_files;
use std::collections::BTreeSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

/// Its `SOURCES` are what the generated code comes from, which is in no commit.
#[expect(dead_code, reason = "this test needs one list of it")]
#[path = "../../tools/protogen/src/stamp.rs"]
mod stamp;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

/// What of `plugin-abi` may change without the job: what only describes or
/// converts messages, which shares no state between threads.
const NOT_LISTED: [&str; 16] = [
    "protocol/",
    "src/ability",
    "src/chain.rs",
    // The old interface's.
    "src/convert_stabby.rs",
    "src/states_prefix.rs",
    "src/convert/",
    "src/feature.rs",
    "src/ledger.rs",
    "src/limits",
    "src/positions.rs",
    "src/records.rs",
    "src/reshape",
    "src/secret.rs",
    "src/vectors/",
    "tests/protocol.rs",
    "tests/protocol/",
];

fn files(pathspecs: &[String]) -> BTreeSet<String> {
    let out = Command::new("git")
        .args(["ls-files", "-co", "--exclude-standard", "--"])
        .args(pathspecs)
        .current_dir(ROOT)
        .output()
        .expect("running git");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "git ls-files {pathspecs:?}: {err}");
    let out = String::from_utf8(out.stdout).expect("utf-8");
    out.lines().map(str::to_string).collect()
}

/// A new file of a crate that `run.sh` tests is in the filter, or is in [`NOT_LISTED`].
#[test]
fn the_filter_names_what_the_checkers_compile() {
    let script = std::fs::read_to_string(Path::new(ROOT).join("tools/c-layer/run.sh"));
    let script = script.expect("run.sh");
    let words: Vec<&str> = script.split_whitespace().collect();
    let mut compiled: Vec<String> = words
        .windows(2)
        .filter(|w| w[0] == "-p")
        .map(|w| format!("crates/{}", w[1]))
        .collect();
    assert!(compiled.contains(&"crates/plugin-link-native".to_string()));
    compiled.extend(["tools/c-layer", "Cargo.toml", "Cargo.lock"].map(String::from));
    compiled.extend(stamp::SOURCES.map(String::from));

    // git's `:(glob)` reads what a filter may hold as the action does.
    let mut covered = BTreeSet::new();
    for path in &filters(&parsed())["c_layer"] {
        let taken = files(&[format!(":(glob){path}")]);
        assert!(!taken.is_empty(), "the filter `c_layer`: nothing is {path}");
        covered.extend(taken);
    }
    let forgotten: Vec<String> = files(&compiled)
        .into_iter()
        .filter(|f| !covered.contains(f))
        .filter(|f| {
            let of_abi = f.strip_prefix("crates/plugin-abi/");
            !of_abi.is_some_and(|f| NOT_LISTED.iter().any(|p| f.starts_with(p)))
        })
        .collect();
    assert!(
        forgotten.is_empty(),
        "add to the filter `c_layer` in heph.yml, or to NOT_LISTED: {forgotten:?}"
    );
}

/// The names of the tests among `items`, which are those of the module `at`.
fn tests_in(at: &str, items: &[syn::Item], names: &mut Vec<String>) {
    for item in items {
        match item {
            syn::Item::Mod(inner) => {
                let items = inner.content.as_ref().map(|(_, items)| &**items);
                let at = format!("{at}{}::", inner.ident);
                tests_in(&at, items.unwrap_or_default(), names);
            }
            syn::Item::Fn(f) => {
                let last =
                    |attr: &syn::Attribute| Some(attr.path().segments.last()?.ident == "test");
                if f.attrs.iter().filter_map(last).any(|test| test) {
                    names.push(format!("{at}{}", f.sig.ident));
                }
            }
            _ => {}
        }
    }
}

/// The tests of `plugin-abi` and of the planted crate as nextest names them:
/// by the module, which the file's place says.
fn test_names() -> Vec<String> {
    let mut names = Vec::new();
    for top in [
        "crates/plugin-abi/src",
        "crates/plugin-abi/tests/session",
        "crates/plugin-abi/tests/toy",
        "tools/c-layer/planted/rust/src",
    ] {
        let top = Path::new(ROOT).join(top);
        let mut files = Vec::new();
        rust_files(&top, &mut files);
        for file in files {
            let text = std::fs::read_to_string(&file).expect("a source");
            let module = file
                .strip_prefix(&top)
                .expect("below it")
                .with_extension("");
            let steps = module.iter().map(|s| s.to_str().expect("utf-8"));
            let steps = steps.filter(|s| !["mod", "lib"].contains(s));
            let at: String = steps.map(|s| format!("{s}::")).collect();
            let parsed = syn::parse_file(&text).expect("Rust");
            tests_in(&at, &parsed.items, &mut names);
        }
    }
    names
}

/// Each text that `pattern` takes, which holds no more than groups of
/// alternatives and the anchors.
fn spelled(pattern: &str) -> Vec<String> {
    let Some((before, rest)) = pattern.split_once('(') else {
        let plain = |c: char| c.is_alphanumeric() || "_:^$".contains(c);
        assert!(pattern.chars().all(plain), "teach `spelled`: {pattern}");
        return vec![pattern.to_owned()];
    };
    let (mut depth, mut from, mut alternatives) = (0, 0, Vec::new());
    for (at, c) in rest.char_indices() {
        match c {
            '(' => depth += 1,
            '|' | ')' if depth == 0 => {
                alternatives.push(rest.get(from..at).expect("between two characters"));
                from = at + 1;
                if c == ')' {
                    break;
                }
            }
            ')' => depth -= 1,
            _ => {}
        }
    }
    let after = rest.get(from..).expect("behind a character");
    let one = |it: &&str| spelled(&format!("{before}{it}{after}"));
    alternatives.iter().flat_map(one).collect()
}

/// What of the `test()` predicates in `script` takes none of `names`. nextest
/// says nothing of one that takes no test, so a renamed module would leave the
/// checkers with fewer tests, and green.
fn takes_no_test(script: &str, names: &[String]) -> Vec<String> {
    let mut spellings = Vec::new();
    for predicate in script.split("test(").skip(1) {
        if let Some(name) = predicate.strip_prefix('=') {
            let name = name.split(')').next().expect("a name");
            spellings.push(format!("^{name}$"));
        } else if let Some(pattern) = predicate.strip_prefix('/') {
            let pattern = pattern.split('/').next().expect("a pattern");
            // As one group, for alternatives of the whole pattern.
            spellings.extend(spelled(&format!("({pattern})")));
        }
    }
    assert!(spellings.len() > 10, "{spellings:?}");
    spellings.retain(|spelling| {
        let start = spelling.strip_prefix('^').expect("an anchored pattern");
        !names.iter().any(|name| match start.strip_suffix('$') {
            Some(whole) => name == whole,
            None => name.starts_with(start),
        })
    });
    spellings
}

#[test]
fn each_filter_of_a_pass_takes_a_test() {
    let script = Path::new(ROOT).join("tools/c-layer/run.sh");
    let script = std::fs::read_to_string(script).expect("run.sh");
    let mut names = test_names();
    assert_eq!(takes_no_test(&script, &names), [""; 0]);
    // As if `link` had another name.
    names.retain(|name| !name.starts_with("link::"));
    assert_eq!(takes_no_test(&script, &names), ["^link::"]);
}

const PASSES: [&str; 4] = ["c-asan", "c-tsan", "miri", "rust-tsan"];

/// Stands for clang, whose program it writes, and for nix, which runs cargo.
/// `REAL`: the exit code of what isn't planted. `SILENT`: the planted error that
/// is not reported. `EMPTY`: nextest finds no test.
const FAKE_TOOL: &str = r#"#!/bin/sh
out= last=
for arg; do [ "$last" != -o ] || out=$arg; last=$arg; done
does="exit $REAL"
case "$*" in
  *"$SILENT"*) does="exit 0" ;;
  */planted/*) does="echo 'AddressSanitizer: heap-buffer-overflow'
    echo 'runtime error: signed integer overflow'
    echo 'LeakSanitizer: detected memory leaks'
    echo 'ThreadSanitizer: data race'; echo 'Undefined Behavior'; exit 1" ;;
  *--no-tests=fail*) [ -z "$EMPTY" ] || does="exit 4" ;;
esac
# The planted crate has no `.config/nextest.toml`, so no profile of heph's.
[ -z "$NEXTEST_PROFILE" ] || case "$*" in *nextest*/planted/*) does="exit 96" ;; esac
[ -n "$out" ] || eval "$does"
printf '#!/bin/sh\n%s\n' "$does" > "$out" && chmod +x "$out"
"#;

/// The exit code and the output of `run.sh` with fake tools, and with the
/// profile that `heph.yml` sets for every job.
fn run_sh(passes: &[&str], env: &[(&str, &str)]) -> (Option<i32>, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let programs = dir.path().join("programs");
    std::fs::create_dir(&programs).expect("mkdir");
    if !env.iter().any(|(key, _)| *key == "EMPTY") {
        std::fs::write(programs.join("one.c"), "").expect("writing a program");
    }
    for tool in ["clang", "clang++", "nix"] {
        let path = dir.path().join(tool);
        std::fs::write(&path, FAKE_TOOL).expect("writing a tool");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    let path = std::env::var("PATH").expect("PATH");
    let out = Command::new("bash")
        .arg(Path::new(ROOT).join("tools/c-layer/run.sh"))
        .args(passes)
        .env("PATH", format!("{}:{path}", dir.path().display()))
        .env("HEPH_C_LAYER_CLANG", dir.path().join("clang"))
        .env("HEPH_C_LAYER_PROGRAMS", &programs)
        .env_remove("HEPH_C_LAYER_TESTS")
        .envs([("REAL", "0"), ("SILENT", "nothing"), ("EMPTY", "")])
        .env("NEXTEST_PROFILE", "ci")
        .envs(env.iter().copied())
        .output()
        .expect("running run.sh");
    let log = [out.stdout, out.stderr].concat();
    (out.status.code(), String::from_utf8_lossy(&log).into())
}

#[test]
fn a_pass_fails_with_what_it_runs() {
    let (code, log) = run_sh(&[], &[]);
    assert_eq!(code, Some(0), "{log}");
    assert!(log.contains(&format!("passed: {}", PASSES.join(" "))));
    let (code, log) = run_sh(&[], &[("REAL", "1")]);
    assert_eq!(code, Some(1), "{log}");
    assert!(log.contains(&format!("failed: {}\n", PASSES.join(" "))));
}

#[test]
fn a_misspelled_pass_fails_before_any_runs() {
    let (code, log) = run_sh(&["c-asan", "mirri"], &[]);
    assert_eq!(code, Some(2), "{log}");
    assert!(log.contains("no pass named 'mirri'") && !log.contains("== c-asan"));
}

#[test]
fn a_pass_with_nothing_to_run_fails() {
    for pass in PASSES {
        let (code, log) = run_sh(&[pass], &[("EMPTY", "1")]);
        assert_eq!(code, Some(1), "{pass}: {log}");
    }
}

/// Each planted error on its own: a checker can lose one kind of report.
#[test]
fn a_checker_that_misses_a_planted_error_fails_its_pass() {
    let mut planted = vec![
        ("c-asan", "planted/overflow.cpp"),
        ("c-asan", "planted/undefined.c"),
        ("c-tsan", "planted/race.c"),
        ("miri", "tests::reads_freed_memory"),
        ("rust-tsan", "tests::writes_from_two_threads"),
    ];
    if cfg!(target_os = "linux") {
        planted.push(("c-asan", "planted/leak.c"));
    }
    for (pass, error) in planted {
        let (code, log) = run_sh(&[pass], &[("SILENT", error)]);
        assert_eq!(code, Some(1), "{pass} without {error}: {log}");
        assert!(log.contains("the checker is off"), "{error}: {log}");
    }
}

/// Every pass, on each platform that has it.
#[test]
fn the_workflow_runs_every_pass_on_its_platforms() {
    let wf = parsed();
    let runner =
        "${{ needs.gate.outputs.c_layer == 'false' && 'ubuntu-latest' || matrix.runs-on }}";
    let mut runs = BTreeSet::new();
    for id in job_ids(&wf) {
        let j = job(&wf, &id).expect("the job");
        let legs = j.get("strategy").and_then(|s| s.get("matrix"));
        let legs = legs.and_then(|m| m.get("include")?.as_sequence());
        let runners: Vec<&str> = match legs {
            Some(legs) if field(j, "runs-on") == runner => {
                legs.iter().map(|leg| field(leg, "runs-on")).collect()
            }
            _ => vec![field(j, "runs-on")],
        };
        for step in steps(j) {
            let Some(passes) = field(step, "run").strip_prefix("tools/c-layer/run.sh ") else {
                continue;
            };
            for pass in passes.split_whitespace() {
                runs.extend(runners.iter().map(|runner| format!("{pass} on {runner}")));
            }
        }
    }
    let mut expected = BTreeSet::new();
    for runner in ["macos-latest", "ubuntu-latest", "ubuntu-24.04-arm"] {
        expected.extend(["c-asan", "c-tsan"].map(|pass| format!("{pass} on {runner}")));
    }
    expected.extend(["miri", "rust-tsan"].map(|pass| format!("{pass} on ubuntu-latest")));
    let missing: Vec<_> = expected.difference(&runs).collect();
    let unknown: Vec<_> = runs.difference(&expected).collect();
    assert!(
        missing.is_empty() && unknown.is_empty(),
        "heph.yml: missing {missing:?}, unknown {unknown:?}"
    );
}
