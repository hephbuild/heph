//! `heph inspect deps` lists the credentials a target names: each is a row,
//! marked `(credential)` in the text output and `origin: "credentials"`,
//! `hashed: false` in `--json`. The interactive form's expansion of a
//! credential is tested beside its model, in `src/commands/inspect/
//! deps_explorer.rs`.
//!
//! Drives the built `heph` binary: these are commands, each building its own
//! engine.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: bash\n";

/// `//app:a` depends on `//infra:d` and names the credential `//auth:x`;
/// `//app:gone` names it too, and depends on `//infra:nope`, which does not
/// exist.
fn workspace() -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), CONFIG).expect("write config");
    for (pkg, build) in [
        (
            "infra",
            "target(name = \"d\", driver = \"bash\", out = \"d.txt\", run = \"echo d > $OUT\")\n",
        ),
        (
            "auth",
            "target(name = \"x\", driver = \"auth.credential\", \
             sources = [heph.auth.env([\"VALUE\"])], \
             present = {\"env\": {\"TOKEN\": \"${value}\"}})\n",
        ),
        (
            "app",
            "target(name = \"a\", driver = \"bash\", out = \"a.txt\", deps = [\"//infra:d\"], \
             credentials = [\"//auth:x\"], run = \"true > $OUT\")\n\
             target(name = \"gone\", driver = \"bash\", out = \"g.txt\", deps = [\"//infra:nope\"], \
             credentials = [\"//auth:x\"], run = \"true > $OUT\")\n",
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
        .env_remove("VALUE")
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

/// The credential is a row: the ref first, then `(credential)`, so the ref
/// stays the line's first field; `--json` says it with `origin` and
/// `hashed`. Listing it acquires nothing: `VALUE` is unset, and the
/// command still succeeds.
#[test]
fn inspect_deps_lists_a_credential_marked() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "deps", "//app:a"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "//infra:d\n//auth:x   (credential)\n",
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
                "ref": "//auth:x",
                "missing": null,
                "origin": "credentials",
                "hashed": false,
            }),
        ],
        "{}",
        describe(&out)
    );
}

/// A target one of whose deps does not exist still lists its credential,
/// marked, beside the missing dep (GRAPH-17), and the command exits 1.
#[test]
fn inspect_deps_marks_a_credential_beside_a_missing_dep() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "deps", "//app:gone"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "{}", describe(&out));
    assert!(
        lines[0].starts_with("//infra:nope   (missing: "),
        "{}",
        describe(&out)
    );
    assert_eq!(lines[1], "//auth:x   (credential)", "{}", describe(&out));
}
