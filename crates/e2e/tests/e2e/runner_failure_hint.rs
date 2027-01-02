//! The `failure_hint` of a `runner.json` (`docs/EXEC_RUNNERS.md`, "A hint for
//! failed targets"): a target whose command fails under the runner shows it, and
//! no other target does.

use crate::common::Workspace;
use crate::run_json::{JsonRun, run_json, run_json_cancel_on_file};
use heph::htmatcher::Matcher;
use hmodel::htaddr::parse_addr;
use serde_json::{Value, json};
use std::time::Duration;

const HINT: &str = "for a missing tool, ask the owner of this runner";

/// A runner target `name` that adds nothing to a command. Its `runner.json` has
/// also the fields of `more`.
fn runner(name: &str, more: Value) -> String {
    let mut file = json!({"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}});
    let fields = file.as_object_mut().expect("an object");
    fields.extend(more.as_object().expect("an object").clone());
    // JSON escapes a control character with a backslash, which `r` keeps.
    format!(
        "target(name = \"{name}\", driver = \"bash\", out = \"runner.json\", \
         run = r'''cat > $OUT <<'JSON'\n{file}\nJSON''')\n"
    )
}

fn with_hint(hint: &str) -> String {
    runner("hints", json!({ "failure_hint": hint }))
}

/// The target `t`, in the runner `runner`.
fn target(runner: &str, more: &str) -> String {
    format!("target(name = \"t\", runner = \"//p:{runner}\", {more})\n")
}

fn matcher(addr: &str) -> Matcher {
    Matcher::Addr(parse_addr(addr).expect("an address"))
}

async fn run(ws: &Workspace, build: &str) -> JsonRun {
    ws.write_build_file("p", build);
    run_json(&ws.engine, &matcher("//p:t"), &["--json"], None).await
}

fn hint(text: &str) -> Value {
    json!([{"kind": "other", "text": text}])
}

/// Without the hint, nobody tells the user why a target that worked before its
/// runner now finds no tool.
#[tokio::test]
async fn a_failed_command_shows_the_hint_of_its_runner() {
    for command in [
        r#"driver = "bash", run = "heph-e2e-no-such-tool""#,
        r#"driver = "bash", run = "exit 3""#,
        r#"driver = "exec", run = ["heph-e2e-no-such-tool"]"#,
    ] {
        let ws = Workspace::new();
        let run = run(&ws, &(with_hint(HINT) + &target("hints", command))).await;
        assert_eq!(run.entry("//p:t")["hints"], hint(HINT), "{command}");
        for text in [&run.boxes, &run.report] {
            assert_eq!(text.matches(HINT).count(), 1, "{command}: {text}");
        }
        ws.engine.failure_slots().writes_drained().await;
        let addr = parse_addr("//p:t").expect("an address");
        let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &addr);
        let view = view.expect("a view").expect("a recorded failure");
        let view = serde_json::to_value(view).expect("json");
        assert_eq!(view["hints"], hint(HINT), "{command}");
    }
}

/// A hint can come from a plugin, so it must not control the terminal.
#[tokio::test]
async fn the_hint_is_one_line_without_control_characters() {
    let ws = Workspace::new();
    let build =
        with_hint("one\n  two\u{1b}[2J") + &target("hints", r#"driver = "bash", run = "exit 3""#);
    let run = run(&ws, &build).await;
    let shown = "one two\\x1b[2J";
    assert_eq!(run.entry("//p:t")["hints"], hint(shown));
    assert!(run.boxes.contains(shown), "{}", run.boxes);
}

/// The hint is about a command that failed. Here no command failed, or another
/// reason is known.
#[tokio::test]
async fn no_other_target_shows_the_hint() {
    let fails = r#"driver = "bash", run = "exit 3""#;
    for (case, build) in [
        (
            "the target passes",
            target("hints", r#"driver = "bash", run = "true""#),
        ),
        (
            "the runner has no hint",
            runner("plain", json!({})) + &target("plain", fails),
        ),
        (
            "the hint is empty",
            runner("empty", json!({"failure_hint": ""})) + &target("empty", fails),
        ),
        (
            "the target is out of time",
            target(
                "hints",
                r#"driver = "bash", run = "sleep 60", timeout = "1s""#,
            ),
        ),
        (
            "the command passes but writes no output",
            target("hints", r#"driver = "bash", run = "true", out = "missing""#),
        ),
        (
            "a dependency failed, so the target never starts",
            format!(
                "target(name = \"dep\", {fails})\n{}",
                target(
                    "hints",
                    r#"driver = "bash", run = "true", deps = ["//p:dep"]"#
                )
            ),
        ),
    ] {
        let ws = Workspace::new();
        let run = run(&ws, &(with_hint(HINT) + &build)).await;
        assert_eq!(run.res.is_ok(), case == "the target passes", "{case}");
        let entries = serde_json::to_string(&run.entries).expect("json");
        for text in [&entries, &run.boxes, &run.report] {
            assert!(!text.contains(HINT), "{case}: {text}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_target_does_not_show_the_hint() {
    let dir = tempfile::tempdir().expect("tempdir");
    let started = dir.path().join("started");
    let command = format!(
        "driver = \"bash\", run = \": > {}; sleep 60\"",
        started.display()
    );
    let ws = Workspace::new();
    ws.write_build_file("p", &(with_hint(HINT) + &target("hints", &command)));
    let matcher = matcher("//p:t");
    let run = run_json_cancel_on_file(&ws.engine, &matcher, &["--json"], &started);
    let run = tokio::time::timeout(Duration::from_secs(60), run).await;
    let run = run.expect("the run stops");
    let entry = run.entry("//p:t");
    assert_eq!(entry["outcome"], "cancelled", "{entry:#}");
    assert_eq!(entry["hints"], json!([]), "{entry:#}");
    assert!(!run.boxes.contains(HINT), "{}", run.boxes);
}
