//! `heph inspect failure <addr>` reads a target's failure slot and builds
//! nothing. The command only prints what
//! `heph::commands::inspect::failure::inspect_view` returns, so the tests call
//! that function on the slots of a real engine, filled by real runs.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::commands::inspect::failure::{FailureView, inspect_view};
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// Resolve `addr`, which must fail.
async fn fail(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
    let rs = engine.new_state();
    let res = engine
        .clone()
        .result_addr(
            rs,
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "{addr} must fail");
    Ok(())
}

fn view(engine: &Engine, addr: &str) -> anyhow::Result<Option<FailureView>> {
    inspect_view(engine, &parse_addr(addr)?)
}

/// A BUILD file that does not evaluate: `inspect failure //d:t` returns the
/// file's record (no addr, its file, eval, no run facts); the fix and a
/// green run clear it.
#[tokio::test]
async fn inspect_failure_of_target_in_broken_file_returns_file_record() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("d", "target(name = \"t\"\nbroken(\n");
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//d:t")?.expect("the file's record");
    assert_eq!(v.addr, None);
    assert_eq!(v.file.as_deref(), Some("d/BUILD"));
    assert_eq!(v.stage, hcore::diagnostic::Stage::Eval);
    assert_eq!(
        (v.hashin, v.failed_at, v.log, v.log_lines),
        (None, None, None, None)
    );

    // slot_cleared_after_fix_and_green_run, for the file's slot.
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", out = "o.txt", run = "echo ok > o.txt")"#,
    );
    // A new heph, as the next command is: it lists the file's slot.
    let engine = ws.reopen()?;
    Arc::clone(&engine)
        .result_addr(
            engine.new_state(),
            &parse_addr("//d:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert_eq!(view(&engine, "//d:t")?, None);
    Ok(())
}

/// Assert `v` is a record of a failure before the run: no run facts.
fn assert_before_run(v: &FailureView) {
    assert!(v.before_run(), "{v:?}");
    assert_eq!(
        (&v.hashin, v.failed_at, &v.log, v.log_lines),
        (&None, None, &None, None),
        "{v:?}"
    );
}

/// A BUILD file raises an error while it evaluates (a runtime error, not a
/// syntax one). The record is the file's, at the eval stage.
#[tokio::test]
async fn inspect_failure_after_eval_failure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        "target(name = \"t\", driver = \"bash\", run = \"true\")\nx = 1 + \"a\"\n",
    );
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//d:t")?.expect("the file's record");
    assert_eq!(v.stage, hcore::diagnostic::Stage::Eval, "{v:?}");
    assert_eq!(v.file.as_deref(), Some("d/BUILD"), "{v:?}");
    assert!(!v.message.is_empty(), "{v:?}");
    assert_before_run(&v);
    Ok(())
}

/// The driver refuses the target's options. The record is the
/// target's own, at the parse stage, with nothing about a run.
#[tokio::test]
async fn inspect_failure_after_parse_failure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", run = "true", timeout = "not-a-duration")"#,
    );
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//d:t")?.expect("a recorded failure");
    assert_eq!(v.addr.as_deref(), Some("//d:t"), "{v:?}");
    assert_eq!(v.stage, hcore::diagnostic::Stage::Parse, "{v:?}");
    assert_before_run(&v);
    Ok(())
}

/// The target names a dependency that does not exist. The record is the consumer's,
/// at the link stage, with nothing about a run.
#[tokio::test]
async fn inspect_failure_after_link_failure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", run = "true", deps = ["//d:missing"])"#,
    );
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//d:t")?.expect("a recorded failure");
    assert_eq!(v.addr.as_deref(), Some("//d:t"), "{v:?}");
    assert_eq!(v.stage, hcore::diagnostic::Stage::Link, "{v:?}");
    assert_before_run(&v);
    Ok(())
}

/// A run that printed nothing and failed still gets its slot. The slot has the
/// run facts, and no log because the log would be empty.
#[tokio::test]
async fn inspect_failure_after_empty_log_failure() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", run = "exit 3", cache = False)"#,
    );
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//d:t")?.expect("a recorded failure");
    assert_eq!(v.stage, hcore::diagnostic::Stage::Run, "{v:?}");
    assert!(!v.before_run(), "{v:?}");
    assert!(v.hashin.as_deref().is_some_and(|h| !h.is_empty()), "{v:?}");
    assert!(v.failed_at.is_some(), "{v:?}");
    assert_eq!(v.log, None, "{v:?}");
    assert_eq!(v.log_lines, None, "{v:?}");
    Ok(())
}

/// The slot of a run that wrote nothing holds only its manifest until the
/// claim's `diagnostic.json` is written. The manifest says that the run wrote
/// nothing, so `inspect failure` can read the slot as soon as the run has ended.
/// It does not wait for that write, and never reports that there is no slot.
#[tokio::test]
async fn inspect_failure_reads_an_empty_runs_slot_before_its_diagnostic() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", run = "exit 3", cache = False)"#,
    );
    fail(&ws.engine, "//d:t").await?;
    let v = view(&ws.engine, "//d:t")?.expect("the slot reads with no drain");
    assert!(!v.before_run(), "{v:?}");
    assert!(v.hashin.as_deref().is_some_and(|h| !h.is_empty()), "{v:?}");
    assert_eq!(v.log, None, "{v:?}");
    assert_eq!(v.log_lines, None, "{v:?}");
    Ok(())
}

/// A workspace where `//d:dep` failed, so its consumer `//d:c` was skipped.
async fn skipped_consumer() -> anyhow::Result<Workspace> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"
target(name = "dep", driver = "bash", out = "o.txt", run = "exit 3", cache = False)
target(name = "c", driver = "bash", out = "c.txt", deps = [":dep"], run = "cp $SRC c.txt")
"#,
    );
    fail(&ws.engine, "//d:c").await?;
    ws.engine.failure_slots().writes_drained().await;
    Ok(ws)
}

/// A skipped target keeps no record, so `inspect failure` answers `null` for
/// it. Its culprit has a record.
#[tokio::test]
async fn inspect_failure_of_skipped_target_is_null() -> anyhow::Result<()> {
    let ws = skipped_consumer().await?;
    assert_eq!(view(&ws.engine, "//d:c")?, None);
    let culprit = view(&ws.engine, "//d:dep")?.expect("the culprit's record");
    assert_eq!(culprit.addr.as_deref(), Some("//d:dep"));
    Ok(())
}

/// In text, the answer for a skipped target is an error. It says that a skipped
/// target has no record, and points at the run's `--json`. With `--json` the
/// answer is `null`, and the exit code is 0.
#[tokio::test]
async fn inspect_failure_of_skipped_target_text_points_at_json() -> anyhow::Result<()> {
    use heph::commands::inspect::failure::{no_record_message, print_to};
    let ws = skipped_consumer().await?;
    let addr = parse_addr("//d:c")?;
    let v = inspect_view(&ws.engine, &addr)?;
    assert_eq!(v, None);

    let mut buf = Vec::new();
    let text = output::JsonArgs::<FailureView>::default();
    let err = print_to(&text, &addr, v.as_ref(), &mut buf, output::Style::Compact)
        .expect_err("text mode errors on no record");
    let msg = format!("{err:#}");
    assert_eq!(msg, no_record_message(&addr));
    assert!(
        msg.contains("skipped targets keep no record") && msg.contains("--json"),
        "{msg}"
    );
    assert!(buf.is_empty(), "nothing on stdout: {buf:?}");

    let json = output::JsonArgs::<FailureView>::try_parse_from(["--json"])?;
    print_to(&json, &addr, v.as_ref(), &mut buf, output::Style::Compact)?;
    assert_eq!(String::from_utf8(buf)?.trim(), "null");
    Ok(())
}

/// An `in_place` target wrote its fixes back while failing. The view points at
/// the slot's `fixes.txt` as well as its log.
#[tokio::test]
async fn inspect_failure_keeps_slot_out_fixes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "fix",
        r#"
target(
    name = "upper",
    driver = "bash",
    deps = [file("src.txt")],
    out = "src.txt",
    codegen = "in_place",
    failure_out = "r/",
    run = "mkdir -p r; echo trace > r/t.txt; up=$(tr a-z A-Z < src.txt); printf '%s' \"$up\" > $OUT; echo upper-failed; exit 1",
)
"#,
    );
    ws.write_file("fix/src.txt", "fixme");
    fail(&ws.engine, "//fix:upper").await?;
    ws.engine.failure_slots().writes_drained().await;
    let v = view(&ws.engine, "//fix:upper")?.expect("a recorded failure");
    let fixes = v.fixes.as_ref().expect("the fixes list");
    assert_eq!(fixes, &v.slot.join("fixes.txt"));
    assert!(
        std::fs::read_to_string(fixes)?.contains("fix/src.txt"),
        "{}",
        fixes.display()
    );
    assert!(
        v.log.as_ref().is_some_and(|l| l.starts_with(&v.slot)),
        "{v:?}"
    );
    let out = v.out.as_ref().expect("an out/");
    assert_eq!(std::fs::read_to_string(out.join("fix/r/t.txt"))?, "trace\n");
    Ok(())
}

/// A target's own slot (here a link failure) is gone after the fixed target
/// resolves and its run passes. That run is in a new engine, as the next
/// command's is. The same for a file's slot is in
/// [`inspect_failure_of_target_in_broken_file_returns_file_record`].
#[tokio::test]
async fn slot_cleared_after_fix_and_green_run() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", out = "o.txt", run = "echo ok > o.txt", deps = ["//d:missing"])"#,
    );
    fail(&ws.engine, "//d:t").await?;
    ws.engine.failure_slots().writes_drained().await;
    assert!(view(&ws.engine, "//d:t")?.is_some(), "a recorded failure");

    ws.write_build_file(
        "d",
        r#"target(name = "t", driver = "bash", out = "o.txt", run = "echo ok > o.txt")"#,
    );
    let engine = ws.reopen()?;
    Arc::clone(&engine)
        .result_addr(
            engine.new_state(),
            &parse_addr("//d:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    engine.failure_slots().writes_drained().await;
    assert_eq!(view(&engine, "//d:t")?, None);
    Ok(())
}

/// `heph query <addr>` on a target whose BUILD file does not evaluate records
/// the file as the request's culprit. That record is why `query` prints one
/// failure box and exits with 1. A target that is only missing records nothing.
/// The `query_on_broken_file_*` tests of bin-e2e cover the exit code and stdout.
#[tokio::test]
async fn query_records_the_broken_file_as_culprit() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("d", "target(name = \"t\"\nbroken(\n");
    ws.write_build_file("ok", r#"target(name = "t", driver = "bash", run = "true")"#);

    let rs = ws.engine.new_state();
    assert!(
        Arc::clone(&ws.engine)
            .record_file_culprit(rs.clone(), &parse_addr("//d:t")?)
            .await
    );
    let failures = rs.take_failures();
    assert_eq!(failures.len(), 1, "one culprit: {failures:?}");
    let f = failures.first().expect("one failure");
    assert_eq!(f.file.as_deref(), Some("d/BUILD"), "{f:?}");

    for addr in ["//ok:missing", "//ok:t"] {
        let rs = ws.engine.new_state();
        assert!(
            !Arc::clone(&ws.engine)
                .record_file_culprit(rs.clone(), &parse_addr(addr)?)
                .await,
            "{addr}"
        );
        assert!(rs.take_failures().is_empty(), "{addr}");
    }
    Ok(())
}

#[tokio::test]
async fn inspect_failure_finds_the_slot() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ctl = tempfile::tempdir()?;
    let c = ctl.path().display();
    // Fails while `<ctl>/fail` exists, and leaves a trace under `r/`. Passes
    // when that file is gone. The file is outside the workspace, so it is in no
    // hash.
    ws.write_build_file(
        "p",
        &format!(
            r#"target(name = "t", driver = "bash", out = "o.txt", cache = False,
       failure_out = "r/",
       run = "mkdir -p r; echo trace > r/t.txt; if [ -f {c}/fail ]; then echo boom; exit 3; fi; echo ok > o.txt")"#
        ),
    );
    // A credential producer that fails, and the consumer that runs it.
    ws.write_build_file(
        "auth",
        r#"
target(name = "fetch", driver = "bash", out = {"credential": "cred.json"}, cache = False,
       failure_out = "r/",
       run = ["mkdir -p r", "echo trace > r/t.txt", "echo producer-marker", "exit 4"])
target(name = "t", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {"env": {"T": "${token}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );

    // Never failed: no slot, nothing to report.
    assert_eq!(view(&ws.engine, "//p:t")?, None);

    // A failing run: the slot, its log and its `out/`, every path absolute
    // and inside the slot; no write-back, so no fixes.
    std::fs::write(ctl.path().join("fail"), "")?;
    fail(&ws.engine, "//p:t").await?;
    let v = view(&ws.engine, "//p:t")?.expect("a recorded failure");
    assert_eq!(v.addr.as_deref(), Some("//p:t"));
    assert!(v.slot.is_absolute(), "{}", v.slot.display());
    assert_eq!(
        v.slot,
        std::path::absolute(ws.engine.failure_slots().slot_dir(&parse_addr("//p:t")?))?
    );
    assert!(v.hashin.as_deref().is_some_and(|h| !h.is_empty()));
    assert!(v.failed_at.is_some_and(|t| t > 0));
    let log = v.log.as_ref().expect("a log");
    assert!(log.starts_with(&v.slot));
    assert!(std::fs::read_to_string(log)?.contains("boom"));
    let out = v.out.as_ref().expect("an out/");
    assert!(out.starts_with(&v.slot));
    assert_eq!(std::fs::read_to_string(out.join("p/r/t.txt"))?, "trace\n");
    assert_eq!(v.fixes, None);
    // The `--json` shape: every key present, an absent part `null`.
    let json = serde_json::to_value(&v)?;
    let keys: Vec<&str> = json
        .as_object()
        .expect("an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys.len(),
        26,
        "addr, file, slot, stage, message, location, hints, causes, truncated, \
         message_is_end, message_without_end, boundary, credential_walk, \
         client_unreachable, network, plugin_feature_absent, credential_refresh, hashin, \
         failed_at, log, log_lines, log_replaced, out, not_kept, fixes, \
         fixes_not_written: {json}"
    );
    assert_eq!(json["stage"], "run", "{json}");
    // The message of a plain exit says only how the process ended, and the typed
    // field says so.
    assert_eq!(json["message_is_end"], true, "{json}");
    assert!(json["message_without_end"].is_null(), "{json}");
    assert_eq!(json["file"], serde_json::Value::Null, "{json}");
    // A run that reached its command was refused by no route check.
    assert!(json["client_unreachable"].is_null(), "{json}");
    assert!(json["fixes"].is_null(), "{json}");
    assert!(json["not_kept"].is_null(), "{json}");
    assert!(json["fixes_not_written"].is_null(), "{json}");

    // A passing run clears the slot.
    std::fs::remove_file(ctl.path().join("fail"))?;
    ws.run("//p:t").await?;
    assert_eq!(view(&ws.engine, "//p:t")?, None);

    // A credential producer's failure keeps no log, because its output is secret
    // material. Its `failure_out` is kept, because the author declared it.
    fail(&ws.engine, "//app:a").await?;
    let v = view(&ws.engine, "//auth:fetch")?.expect("a recorded failure");
    assert_eq!(v.log, None, "a material target keeps no log");
    let out = v.out.as_ref().expect("an out/");
    assert_eq!(
        std::fs::read_to_string(out.join("auth/r/t.txt"))?,
        "trace\n"
    );
    Ok(())
}
