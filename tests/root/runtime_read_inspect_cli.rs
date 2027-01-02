//! `${runtime_read://…}` at the process boundary. `query`, `inspect def` and
//! `inspect deps` never build the producer. `inspect deps --json` gives each
//! input's `origin` and whether it is `hashed`; the text output has only the
//! refs. The engine side is in `crates/e2e/tests/e2e/runtime_read.rs`.
//!
//! Drives the built `heph` binary: these are commands, each building its own
//! engine.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: bash\n";

/// `//app:a` depends on `//infra:d` and runtime-reads `//infra:v`, whose
/// `run` is `producer`.
fn workspace(producer: &str) -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), CONFIG).expect("write config");
    for (pkg, build) in [
        (
            "infra",
            format!(
                "target(name = \"d\", driver = \"bash\", out = \"d.txt\", run = \"echo d > $OUT\")\n\
                 target(name = \"v\", driver = \"bash\", out = \"v.txt\", run = {producer:?})\n"
            ),
        ),
        (
            "app",
            "target(name = \"a\", driver = \"bash\", out = \"a.txt\", deps = [\"//infra:d\"], \
             run = 'printf \"%s\" \"${runtime_read://infra:v}\" > $OUT')\n"
                .to_string(),
        ),
    ] {
        std::fs::create_dir_all(ws.path().join(pkg)).expect("mkdir pkg");
        std::fs::write(ws.path().join(pkg).join("BUILD"), build).expect("write BUILD");
    }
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
        .env("HEPH_ADDED_CAS", "off")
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

/// The producer leaves a mark and fails when it is built. Every read-only
/// command over the consumer succeeds and leaves no mark. The final `run` is the
/// control: it shows that a build of the producer does leave the mark and fail.
#[test]
fn inspect_queries_never_build_a_runtime_read_producer() {
    let marks = tempfile::tempdir().expect("marks");
    let mark = marks.path().join("built");
    let ws = workspace(&format!("echo x >> {}; exit 1", mark.display()));
    let commands: [&[&str]; 5] = [
        &["query", "//app:a"],
        &["query", "--json", "--fields", "+driver,+deps", "//app:a"],
        &["inspect", "def", "//app:a"],
        &["inspect", "deps", "//app:a"],
        &["inspect", "deps", "--json", "//app:a"],
    ];
    for args in commands {
        let out = run(ws.path(), args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", describe(&out));
        assert!(!mark.exists(), "{args:?} built the producer");
    }
    let out = run(ws.path(), &["run", "//app:a"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(mark.exists(), "the producer builds when the consumer runs");
}

/// `--json` gives `origin` and `hashed` for each input. The text output is one
/// ref per line.
#[test]
fn inspect_deps_json_marks_origin_and_hashed() {
    let ws = workspace("printf one > $OUT");
    let out = run(ws.path(), &["inspect", "deps", "//app:a"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "//infra:d\n//infra:v\n",
        "{}",
        describe(&out)
    );

    let out = run(ws.path(), &["inspect", "deps", "--json", "//app:a"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let rows: Vec<serde_json::Value> =
        serde_json::from_slice(&out.stdout).unwrap_or_else(|e| panic!("{e}: {}", describe(&out)));
    assert_eq!(
        rows,
        [
            serde_json::json!({"ref": "//infra:d", "missing": null, "origin": "deps", "hashed": true}),
            serde_json::json!({
                "ref": "//infra:v",
                "missing": null,
                "origin": "runtime_read",
                "hashed": false,
            }),
        ],
        "{}",
        describe(&out)
    );
}
