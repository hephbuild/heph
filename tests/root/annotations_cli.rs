//! `heph.*` annotations at the process boundary (D16): BUILD evaluation warns
//! about an unknown `heph.*` key or `heph.source` field and goes on, the
//! warning never reaching stdout under `--json` or `--raw`; `heph validate`
//! refuses both.
//!
//! Drives the built `heph` binary: what is under test is the exit code and the
//! bytes on each stream.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// An unknown key in heph's namespace.
const UNKNOWN_KEY: &str = r#"{"heph.future": 1, "team.owner": "payments"}"#;
/// A known `heph.source` entry with a field heph does not know.
const UNKNOWN_FIELD: &str =
    r#"{"heph.source": {"action": "test", "files": ["*.go"], "colour": "red"}}"#;
/// Every name known, plus an opaque key.
const KNOWN: &str = r#"{"heph.source": {"action": "test", "files": ["*.go"]}, "team.owner": "x"}"#;

/// A workspace whose package `p` has one `bash` target `t` printing `out`,
/// carrying `annotations`.
fn workspace(annotations: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        ws.path().join(".hephconfig2"),
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    )
    .expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(
        ws.path().join("p/BUILD"),
        format!(
            "target(name = \"t\", driver = \"bash\", run = \"echo out\", cache = False, \
             annotations = {annotations})\n"
        ),
    )
    .expect("write p/BUILD");
    ws
}

fn run(ws: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(args)
        .current_dir(ws)
        .env("HOME", home)
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn describe(out: &Output) -> String {
    format!(
        "status: {}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// `heph validate --json`'s problems, after checking stdout is one JSON
/// document and nothing else.
fn validate(annotations: &str) -> (Output, Vec<String>) {
    let ws = workspace(annotations);
    let home = tempfile::tempdir().expect("home");
    // A fresh workspace's .gitignore lacks heph's section, which validate
    // reports too.
    let out = run(ws.path(), home.path(), &["tool", "codegen", "gitignore"]);
    assert!(out.status.success(), "{}", describe(&out));
    let out = run(ws.path(), home.path(), &["validate", "--json"]);
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is one JSON document ({e}):\n{}", describe(&out)));
    let problems = doc["problems"]
        .as_array()
        .unwrap_or_else(|| panic!("problems is a list:\n{}", describe(&out)))
        .iter()
        .filter_map(|p| p.as_str().map(str::to_string))
        .collect();
    (out, problems)
}

/// `heph validate` refuses an unknown `heph.*` key and an unknown
/// `heph.source` field, naming each; known names and opaque keys pass.
#[test]
fn validate_refuses_unknown_heph_names() {
    for (annotations, named) in [(UNKNOWN_KEY, "heph.future"), (UNKNOWN_FIELD, "colour")] {
        let (out, problems) = validate(annotations);
        assert!(!out.status.success(), "{named}: {}", describe(&out));
        assert!(
            problems
                .iter()
                .any(|p| p.contains("//p:t") && p.contains(named)),
            "{named} names the target and the name: {problems:?}\n{}",
            describe(&out)
        );
    }

    let (out, problems) = validate(KNOWN);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(problems.is_empty(), "{problems:?}");
}

/// At evaluation the same names only warn: the target resolves and runs, and
/// the warning never reaches stdout, which holds exactly what the command
/// prints under `--json` and the target's bytes under `--raw`.
#[test]
fn eval_warning_never_reaches_stdout() {
    for (annotations, named) in [
        (UNKNOWN_KEY, "heph.future"),
        (UNKNOWN_FIELD, "heph.source.colour"),
    ] {
        let ws = workspace(annotations);
        let home = tempfile::tempdir().expect("home");

        let out = run(ws.path(), home.path(), &["query", "-e", "//p:t", "--json"]);
        assert!(out.status.success(), "{}", describe(&out));
        let doc: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|e| panic!("stdout is one JSON document ({e}):\n{}", describe(&out)));
        assert_eq!(doc[0]["addr"], "//p:t", "{}", describe(&out));
        // The warning was given — on stderr — so its absence from stdout
        // means something.
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(named), "{named}: {}", describe(&out));

        let out = run(ws.path(), home.path(), &["run", "--raw", "//p:t"]);
        assert!(out.status.success(), "{}", describe(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "out\n",
            "stdout is the target's bytes alone:\n{}",
            describe(&out)
        );
    }
}
