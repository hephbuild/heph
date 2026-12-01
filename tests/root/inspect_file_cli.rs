//! `heph inspect file` at the process boundary (target annotations spec, D23,
//! D26): its exit codes, and `--json` as one `{rows, skipped}` object whose
//! row fields are all present, in the documented order, with nothing but the
//! document on stdout.
//!
//! Drives the built `heph` binary: what is under test is the exit code and the
//! bytes on each stream. What the rows hold is `crates/e2e`'s `inspect_file`.

use std::path::Path;
use std::process::{Command, Output, Stdio};

/// A workspace whose package `p` has a target `t` annotated to test
/// `*_test.go`, and a target `w` carrying an unknown `heph.*` key, which
/// BUILD evaluation warns about.
fn workspace() -> tempfile::TempDir {
    let ws = tempfile::tempdir().expect("tempdir");
    std::fs::write(
        ws.path().join(".hephconfig2"),
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n  - builtin: bash\n",
    )
    .expect("write config");
    std::fs::create_dir_all(ws.path().join("p")).expect("mkdir p");
    std::fs::write(
        ws.path().join("p/BUILD"),
        r#"target(name = "t", driver = "bash", run = "true", cache = False, annotations = {"heph.source": {"action": "test", "files": ["*_test.go"]}})
target(name = "w", driver = "bash", run = "true", cache = False, annotations = {"heph.future": 1})
"#,
    )
    .expect("write p/BUILD");
    std::fs::write(ws.path().join("p/a_test.go"), "package p\n").expect("write a_test.go");
    std::fs::write(ws.path().join("p/notes.txt"), "notes\n").expect("write notes.txt");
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

/// Stdout parsed as one JSON document, nothing else beside it.
fn document(out: &Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("stdout is one JSON document ({e}):\n{}", describe(out)))
}

/// Exit 0 on a match and on no match (empty `rows`); exit 1 for a path
/// outside the root and for a file that does not exist, each naming the path
/// (D23).
#[test]
fn inspect_file_exit_codes() {
    let ws = workspace();
    let home = tempfile::tempdir().expect("home");

    let out = run(
        ws.path(),
        home.path(),
        &["inspect", "file", "p/a_test.go", "--json"],
    );
    assert!(out.status.success(), "{}", describe(&out));
    let doc = document(&out);
    assert_eq!(doc["rows"][0]["addr"], "//p:t", "{}", describe(&out));

    let out = run(ws.path(), home.path(), &["inspect", "file", "p/a_test.go"]);
    assert!(out.status.success(), "{}", describe(&out));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("//p:t"),
        "the text output lists the row:\n{}",
        describe(&out)
    );

    let out = run(
        ws.path(),
        home.path(),
        &["inspect", "file", "p/notes.txt", "--json"],
    );
    assert!(out.status.success(), "{}", describe(&out));
    let doc = document(&out);
    assert_eq!(doc["rows"], serde_json::json!([]), "{}", describe(&out));

    let out = run(ws.path(), home.path(), &["inspect", "file", "p/notes.txt"]);
    assert!(out.status.success(), "{}", describe(&out));

    let outside = tempfile::tempdir().expect("outside");
    let outside_file = outside.path().join("x_test.go");
    std::fs::write(&outside_file, "package x\n").expect("write outside file");
    let outside_arg = outside_file.to_str().expect("utf-8 tempdir");
    for json in [false, true] {
        let mut args = vec!["inspect", "file", outside_arg];
        if json {
            args.push("--json");
        }
        let out = run(ws.path(), home.path(), &args);
        assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("x_test.go")
                && String::from_utf8_lossy(&out.stderr).contains("outside the workspace root"),
            "the error names the path:\n{}",
            describe(&out)
        );
        assert!(out.stdout.is_empty(), "{}", describe(&out));
    }

    for json in [false, true] {
        let mut args = vec!["inspect", "file", "p/missing_test.go"];
        if json {
            args.push("--json");
        }
        let out = run(ws.path(), home.path(), &args);
        assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("missing_test.go"),
            "the error names the path:\n{}",
            describe(&out)
        );
        assert!(out.stdout.is_empty(), "{}", describe(&out));
    }
}

/// The fields of a row, in the order example 6 prints them.
const ROW_FIELDS: [&str; 12] = [
    "addr",
    "action",
    "label",
    "scope",
    "source",
    "command",
    "port_slots",
    "command_text",
    "env",
    "debug",
    "truncated",
    "symbols",
];

/// `--json` is one object `{rows, skipped}`; a row has every field, the empty
/// ones included, in example 6's order; `--fields` and `--jq` apply; the
/// evaluation warning goes to stderr, never stdout.
#[test]
fn inspect_file_json_shape() {
    let ws = workspace();
    let home = tempfile::tempdir().expect("home");

    let out = run(
        ws.path(),
        home.path(),
        &["inspect", "file", "p/a_test.go", "--json"],
    );
    assert!(out.status.success(), "{}", describe(&out));
    let doc = document(&out);
    let obj = doc.as_object().expect("an object");
    assert_eq!(
        obj.keys().map(String::as_str).collect::<Vec<_>>(),
        ["rows", "skipped"],
        "{}",
        describe(&out)
    );
    let row = doc["rows"][0].as_object().expect("a row object");
    let mut keys: Vec<&str> = row.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut want = ROW_FIELDS.to_vec();
    want.sort_unstable();
    assert_eq!(keys, want, "every row field is present: {row:?}");
    assert_eq!(row["action"], "test");
    assert_eq!(row["source"], "disk");
    assert_eq!(row["env"], serde_json::json!({}), "empty env is {{}}");
    assert!(row["debug"].is_null(), "a non-debug row's debug is null");
    assert!(row["command"].is_array(), "command is an argv");
    assert_eq!(row["port_slots"], serde_json::json!([]));

    // Order: each key of the first row follows the one before it in the
    // bytes, as a reader that streams the object sees them.
    let text = String::from_utf8_lossy(&out.stdout);
    let (_, mut rest) = text.split_once("\"rows\"").expect("rows in the document");
    for key in ROW_FIELDS {
        (_, rest) = rest
            .split_once(&format!("\"{key}\""))
            .unwrap_or_else(|| panic!("{key} after the one before it:\n{text}"));
    }

    // The unknown `heph.future` key was warned about, on stderr only.
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("heph.future"), "{}", describe(&out));
    assert!(!text.contains("heph.future"), "{}", describe(&out));

    let out = run(
        ws.path(),
        home.path(),
        &["inspect", "file", "p/notes.txt", "--fields", "skipped"],
    );
    assert!(out.status.success(), "{}", describe(&out));
    let doc = document(&out);
    let obj = doc.as_object().expect("an object");
    assert_eq!(
        obj.keys().map(String::as_str).collect::<Vec<_>>(),
        ["skipped"],
        "{}",
        describe(&out)
    );
    assert!(
        doc["skipped"]
            .as_array()
            .is_some_and(|s| s.iter().any(|e| e["reason"] == "glob_miss")),
        "{}",
        describe(&out)
    );

    let out = run(
        ws.path(),
        home.path(),
        &["inspect", "file", "p/a_test.go", "--jq", ".rows[0].addr"],
    );
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "//p:t",
        "{}",
        describe(&out)
    );
}
