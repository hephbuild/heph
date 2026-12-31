//! `heph version --json` end to end through the binary: the document, `--fields
//! help` from `main`, and the exit codes for a bad `--fields`, a bad `--jq` and a
//! `--jq` runtime error. The tests run outside a workspace, because `version`
//! must work there.

use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

fn heph(args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("tempdir");
    let home = tempfile::tempdir().expect("home");
    Command::new(PathBuf::from(env!("CARGO_BIN_EXE_heph")))
        .arg("version")
        .args(args)
        .current_dir(dir.path())
        .env("HOME", home.path())
        .env("HEPH_CWD", dir.path())
        .env_remove("HEPH_PROFILES")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env("HEPH_NO_SESSION", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph")
}

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).expect("utf-8 stdout")
}

#[test]
fn version_json_is_one_compact_record() {
    let out = heph(&["--json"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = stdout(&out);
    assert_eq!(text.lines().count(), 1, "piped: one compact line: {text}");
    let doc: serde_json::Value = serde_json::from_str(&text).expect("JSON");
    assert_eq!(doc["output_contract"], 2);
    assert!(doc["version"].is_string(), "{doc}");
    // The text output gives the same version.
    let plain = heph(&[]);
    assert_eq!(
        stdout(&plain).trim_end(),
        doc["version"].as_str().unwrap_or_default()
    );
}

#[test]
fn version_jq_and_fields() {
    let out = heph(&["--jq", ".output_contract"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(stdout(&out), "2\n");

    let out = heph(&["--fields", "output_contract"]);
    assert_eq!(stdout(&out), "{\"output_contract\":2}\n");

    let out = heph(&["--fields", "help"]);
    assert_eq!(out.status.code(), Some(0));
    let table = stdout(&out);
    assert!(table.contains("heph version --json"), "{table}");
    assert!(table.contains("output_contract"), "{table}");
}

/// An unknown field is a usage error from clap, with exit code 2. A filter that
/// does not compile, or that fails while it runs, is heph's own failure, with
/// exit code 1.
#[test]
fn version_output_errors_exit_2_or_1() {
    for (args, code) in [
        (&["--fields", "nope"][..], 2),
        (&["--jq", ".a |"], 1),
        (&["--jq", "env"], 1),
        // A runtime error gets its exit code from `exit_code_for`, not from clap.
        (&["--jq", "error(\"boom\")"], 1),
    ] {
        let out = heph(args);
        assert_eq!(
            out.status.code(),
            Some(code),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(stdout(&out), "", "{args:?}");
    }
}
