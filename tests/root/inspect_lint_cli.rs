//! `inspect lint` at the process boundary: a package argument names the
//! package's `lint-inspect` target, the text form prints the document's
//! `text`, and `--json` passes the document through as written. The command
//! knows no plugin, so a plain shell target stands in for the plugin's.

use std::path::Path;
use std::process::{Command, Output, Stdio};

const CONFIG: &str = "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n";

/// `//p:lint-inspect` writes a document; `//q` has no such target.
const BUILD: &str = r#"target(
    name = "lint-inspect",
    driver = "bash",
    run = ["printf '%s' '{\"schema\":1,\"extra\":[1,2],\"text\":\"line one\\nline two\"}' > $OUT"],
    out = "lint-inspect.json",
)
"#;

fn workspace() -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(ws.path().join(".hephconfig"), CONFIG).expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(ws.path().join("p/BUILD"), BUILD).expect("write p/BUILD");
    std::fs::create_dir_all(ws.path().join("q")).expect("mkdir q");
    std::fs::write(ws.path().join("q/BUILD"), "").expect("write q/BUILD");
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

#[test]
fn prints_the_package_documents_text() {
    let ws = workspace();
    for args in [
        &["inspect", "lint", "//p"][..],
        &["inspect", "lint", "//p:lint-inspect"],
    ] {
        let out = run(ws.path(), args);
        assert_eq!(out.status.code(), Some(0), "{args:?}\n{}", describe(&out));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "line one\nline two\n",
            "{args:?}\n{}",
            describe(&out)
        );
    }
}

#[test]
fn json_passes_the_document_through() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "lint", "//p", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", describe(&out));
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(
        doc,
        serde_json::json!({"schema": 1, "extra": [1, 2], "text": "line one\nline two"}),
        "{}",
        describe(&out)
    );
}

#[test]
fn a_package_without_the_target_is_a_missing_target() {
    let ws = workspace();
    let out = run(ws.path(), &["inspect", "lint", "//q"]);
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .starts_with("error: no target `lint-inspect` in package //q"),
        "{}",
        describe(&out)
    );
}
