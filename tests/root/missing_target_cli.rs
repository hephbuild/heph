//! A missing target at the process boundary (D7): every read that names one
//! exact address reports it the same way (GRAPH-13), `inspect deps` marks
//! the missing dep (GRAPH-17), and a workspace with no plugins says so
//! (CLI-08).
//!
//! Drives the built `heph` binary: each command builds its own engine, so
//! the shared resolution and the stream it writes to have no in-process
//! form.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `abc` exists; `dep` depends on it and on `missing`, which does not.
const BUILD: &str = "target(name = \"abc\", driver = \"bash\", run = \"true\")\n\
                     target(name = \"dep\", driver = \"bash\", run = \"true\", deps = [\":abc\", \":missing\"])\n";

fn workspace(config: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), config).expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(ws.path().join("p/BUILD"), BUILD).expect("write p/BUILD");
    ws
}

fn run(ws: &Path, args: &[&str]) -> Output {
    let home = tempfile::tempdir().expect("home");
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home.path())
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SESSION", "1")
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(out: &Output) -> String {
    format!(
        "exit {:?}\n--- stdout\n{}\n--- stderr\n{}",
        out.status.code(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// GRAPH-13: every `inspect` that takes an address, and `heph log`, give
/// the same `error: no target …` and hints for a target that does not
/// exist, exit 1, with nothing on stdout. They used to give five different
/// answers, some exit 0.
#[test]
fn missing_target_same_message_in_every_inspect_and_log() {
    let ws = workspace(CONFIG);
    let commands: [&[&str]; 11] = [
        &["inspect", "spec", "//p:abd"],
        &["inspect", "lint", "//p:abd"],
        &["inspect", "failure", "//p:abd"],
        &["inspect", "def", "//p:abd"],
        &["inspect", "deps", "//p:abd"],
        &["inspect", "hashin", "//p:abd"],
        &["inspect", "hashout", "//p:abd"],
        &["inspect", "outputs", "//p:abd"],
        &["inspect", "path", "//p:abc", "//p:abd"],
        &["inspect", "revdeps", "//p:abd"],
        &["log", "//p:abd"],
    ];
    let mut first: Option<String> = None;
    for args in commands {
        let out = run(ws.path(), args);
        let what = format!("{args:?}\n{}", describe(&out));
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert!(out.stdout.is_empty(), "{what}");
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            stderr.starts_with("error: no target `abd` in package //p\n")
                && stderr.contains("did you mean `//p:abc`?"),
            "{what}"
        );
        match &first {
            None => first = Some(stderr),
            Some(first) => assert_eq!(&stderr, first, "{what}"),
        }
    }
}

/// `inspect failure --json`'s `null` is told apart by the exit code: 1 with
/// `error: no target …` for a target that does not exist, 0 with nothing on
/// stderr for one that exists and has no recorded failure.
#[test]
fn inspect_failure_json_null_exit_tells_missing_from_no_record() {
    let ws = workspace(CONFIG);
    let out = run(ws.path(), &["inspect", "failure", "--json", "//p:abd"]);
    let what = describe(&out);
    assert_eq!(out.status.code(), Some(1), "{what}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "null\n", "{what}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with("error: no target `abd` in package //p\n")
            && stderr.contains("did you mean `//p:abc`?"),
        "{what}"
    );

    let out = run(ws.path(), &["inspect", "failure", "--json", "//p:abc"]);
    let what = describe(&out);
    assert_eq!(out.status.code(), Some(0), "{what}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "null\n", "{what}");
    assert!(out.stderr.is_empty(), "{what}");
}

/// GRAPH-17: `inspect deps` of a target with a missing dep lists its refs,
/// marks the missing one, and exits 1 with that dep's error; `--json` rows
/// carry `missing`, null for a ref that resolves.
#[test]
fn inspect_deps_marks_the_missing_dep() {
    let ws = workspace(CONFIG);
    let out = run(ws.path(), &["inspect", "deps", "//p:dep"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        [
            "//p:abc",
            "//p:missing   (missing: no target `missing` in package //p)"
        ],
        "{}",
        describe(&out)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .starts_with("error: no target `missing` in package //p"),
        "{}",
        describe(&out)
    );

    let out = run(ws.path(), &["inspect", "deps", "--json", "//p:dep"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(&out)));
    assert_eq!(
        rows,
        [
            serde_json::json!({"ref": "//p:abc", "missing": null, "origin": "deps", "hashed": true}),
            serde_json::json!({
                "ref": "//p:missing",
                "missing": "no target `missing` in package //p",
                "origin": "deps",
                "hashed": true,
            }),
        ],
        "{}",
        describe(&out)
    );
}

/// GRAPH-12 (CQ-2): the addresses an `-e` names resolve concurrently, and the
/// error is still the first missing one in the expression's order, whichever
/// resolves first.
#[test]
fn e_names_the_first_missing_address_in_order() {
    let ws = workspace(CONFIG);
    for (expr, first) in [
        ("//p:abc || //p:zzz || //p:abd", "zzz"),
        ("//p:abc || //p:abd || //p:zzz", "abd"),
    ] {
        let out = run(ws.path(), &["query", "-e", expr]);
        let what = format!("{expr}\n{}", describe(&out));
        assert_eq!(out.status.code(), Some(1), "{what}");
        assert!(
            String::from_utf8_lossy(&out.stderr)
                .starts_with(&format!("error: no target `{first}` in package //p\n")),
            "{what}"
        );
    }
}

/// CLI-08: an empty `.hephconfig` loads as no plugins; the run says so
/// rather than only that the target was not found.
#[test]
fn empty_hephconfig_warns_no_plugins() {
    let ws = workspace("");
    let out = run(ws.path(), &["run", "//p:abc"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        stderr.matches("no plugins configured").count(),
        1,
        "{}",
        describe(&out)
    );
    // It says how to fix it (PV-4).
    assert!(
        stderr.contains("add e.g. `plugins: [{builtin: buildfile}]`")
            && stderr.contains("heph tool config-schema"),
        "{}",
        describe(&out)
    );

    // The control: a config that lists plugins says nothing of the kind.
    let ws = workspace(CONFIG);
    let out = run(ws.path(), &["run", "//p:abc"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("no plugins configured"),
        "{}",
        describe(&out)
    );
}
