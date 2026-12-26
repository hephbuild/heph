//! `heph tool clean` of an entry it cannot read, as a newer heph sharing the
//! cache leaves one: it stays, and the command fails, after its summary or its
//! `--json` record.
//!
//! Drives the built `heph` binary: the exit code is the command's own.

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn clean(ws: &Path, home: &Path, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_heph"))
        .args(["tool", "clean", "//ghost:t"])
        .args(extra)
        .current_dir(ws)
        .env("HOME", home)
        .env("HEPH_CWD", ws)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .expect("run heph tool clean")
}

#[test]
fn clean_fails_when_it_keeps_an_entry_it_cannot_read() {
    let ws = tempfile::tempdir().expect("tempdir");
    let home = tempfile::tempdir().expect("home");
    std::fs::write(
        ws.path().join(".hephconfig2"),
        "plugins:\n  - builtin: buildfile\n  - builtin: exec\n",
    )
    .expect("write config");

    let none = clean(ws.path(), home.path(), &[]);
    assert!(none.status.success(), "nothing to clean: {none:?}");

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let entered = runtime.enter();
    let engine = hengine::engine::Engine::new(hengine::engine::Config::for_tests(ws.path()))
        .expect("engine");
    let addr = heph::htaddr::parse_addr("//ghost:t").expect("addr");
    engine
        .store_unreadable_revision(&addr, "h1")
        .expect("store the entry");
    drop(engine);
    drop(entered);

    let text = clean(ws.path(), home.path(), &[]);
    let stderr = String::from_utf8_lossy(&text.stderr);
    assert_eq!(text.status.code(), Some(1), "{text:?}");
    assert!(
        stderr.contains("could not be fully cleaned") && stderr.contains("manifest-v9999.borsh"),
        "it says what it kept:\n{stderr}"
    );

    // Still there, so it fails again, and the record is still printed.
    let json = clean(ws.path(), home.path(), &["--json"]);
    assert_eq!(json.status.code(), Some(1), "{json:?}");
    let doc: serde_json::Value = serde_json::from_slice(&json.stdout).expect("one JSON document");
    assert_eq!(doc["errored"], 1, "{doc}");
    assert_eq!(doc["revisions_removed"], 0, "{doc}");
}
