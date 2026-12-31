//! The interactive failure report (`ReportContext`) over real failures: an
//! engine runs targets that keep `failure_out` files, write `in_place` fixes,
//! are killed, time out or are abandoned, and the test reads the block each
//! one gets. The pure rendering rules are unit tests in
//! `src/commands/errors/report.rs`. These tests apply them to a real failure
//! slot, a real list of fixes and a real sandbox.
#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::codegen_in_place::{FIXERS, fixer_workspace};
use crate::common::Workspace;
use heph::commands::errors::ReportContext;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// Resolve `addr`, which must fail, and render the report its request
/// would print. `took_down`, `was_cancelled` and the home all come from the
/// request, as in `finalize`.
async fn run_report(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    run_report_with(engine, addr, &ResultOptions::default()).await
}

/// [`run_report`] under `opts`.
async fn run_report_with(
    engine: &Arc<Engine>,
    addr: &str,
    opts: &ResultOptions,
) -> anyhow::Result<String> {
    let rs = engine.new_state();
    let res = Arc::clone(engine)
        .result_addr(rs.clone(), &parse_addr(addr)?, OutputMatcher::All, opts)
        .await;
    assert!(res.is_err(), "{addr} must fail");
    let failures = rs.take_failures_with_logs().await;
    let home = rs.heph_home();
    Ok(ReportContext::gather(
        &failures,
        |a| rs.was_cancelled(a),
        home.as_deref(),
        rs.log_tail_lines(),
    )
    .with_workspace(rs.workspace_root().as_deref())
    .with_width(WIDTH)
    .render(false))
}

/// The width every report here wraps at, whatever terminal ran the test.
const WIDTH: usize = 200;

/// The line of `report` whose row is `label` (`  label …`), or a panic
/// naming the report.
fn row<'a>(report: &'a str, label: &str) -> &'a str {
    report
        .lines()
        .find(|l| l.trim_start().starts_with(label))
        .unwrap_or_else(|| panic!("no {label:?} row:\n{report}"))
}

/// The lines listed under the row `label` (indented past it), trimmed.
fn listed<'a>(report: &'a str, label: &str) -> Vec<&'a str> {
    report
        .lines()
        .skip_while(|l| !l.trim_start().starts_with(label))
        .skip(1)
        .take_while(|l| l.starts_with("    "))
        .map(str::trim)
        .collect()
}

/// No line names the slot, its fixes list or a sandbox the report did not
/// keep: the only way into heph's home is a `heph` command.
fn names_no_home_path(engine: &Engine, addr: &str, report: &str) {
    let slot = engine
        .failure_slots()
        .slot_dir(&parse_addr(addr).expect("addr"));
    for needle in [
        "fixes.txt".to_owned(),
        slot.display().to_string(),
        engine.home.display().to_string(),
        "sandbox".to_owned(),
    ] {
        assert!(!report.contains(&needle), "{needle:?} in:\n{report}");
    }
}

/// The block ends with its log, named by `heph log <addr>`.
fn ends_with_log(report: &str, addr: &str) {
    let last = report.lines().last().unwrap_or_default();
    assert_eq!(last, format!("  log: heph log {addr}"), "{report}");
}

/// The pointer follows what `heph log` would find, not a path on disk. A
/// failure whose only log is a remote hit's still ends with
/// `heph log <addr>`: that log is in the engine's index, is not fetched and
/// has no path. A failure with no log at all says "none kept". The report and
/// the CI box both do this, and the other lines of the box do not change.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_report_points_at_any_log_the_engine_holds() -> anyhow::Result<()> {
    use crate::common::{build_engine, run_drain};
    use heph::commands::errors::FailedTargets;
    use heph::engine::error::TargetFailure;

    let remote = tempfile::tempdir()?;
    let uri = format!("file://{}", remote.path().display());
    let (producer, reader) = (tempfile::tempdir()?, tempfile::tempdir()?);
    let body = r#"target(name = "t", driver = "bash", out = "t.txt", run = "echo a log line; echo hi > t.txt")"#;
    for ws in [&producer, &reader] {
        crate::log_api::write_build(ws.path(), body)?;
    }
    run_drain(&build_engine(producer.path(), &uri), "//p:t").await;
    let engine = build_engine(reader.path(), &uri);
    run_drain(&engine, "//p:t").await;

    let rs = engine.new_state();
    for addr in ["//p:t", "//p:never"] {
        let a = parse_addr(addr)?;
        let failure = TargetFailure::new(a.clone());
        // The record the engine makes from a run that failed. Only a failure
        // in or after the run gets a `log:` row, even for "none kept".
        let mut record = failure.record.as_ref().clone();
        record.diagnostic.message = "boom".to_owned();
        record.failed_in = hcore::events::FailedIn::Exec;
        rs.record_failure(a, Arc::new(failure.with_record(Arc::new(record))));
    }
    let failures = rs.take_failures_with_logs().await;
    let readable: Vec<_> = failures
        .iter()
        .map(|f| (f.addr.format(), f.log_readable))
        .collect();
    assert_eq!(
        readable,
        vec![
            ("//p:t".to_owned(), Some(true)),
            ("//p:never".to_owned(), Some(false))
        ]
    );

    let report = ReportContext::gather(&failures, |_| false, None, rs.log_tail_lines())
        .with_width(WIDTH)
        .render(false);
    assert!(
        report.contains("\n✗ //p:t\n  boom\n  log: heph log //p:t\n"),
        "{report}"
    );
    assert!(
        report.contains("\n✗ //p:never\n  boom\n  log: none kept\n"),
        "{report}"
    );

    let mut boxes = Vec::new();
    drop(FailedTargets::reported(
        failures,
        None,
        &std::collections::HashSet::new(),
        &mut boxes,
        false,
    ));
    let boxes = String::from_utf8(boxes)?;
    assert!(
        boxes.starts_with("✗ //p:t\n  boom\n  log: heph log //p:t\n"),
        "{boxes}"
    );
    assert!(
        boxes.ends_with("\n✗ //p:never\n  boom\n  log: none kept\n"),
        "{boxes}"
    );
    Ok(())
}

/// A run that failed and wrote nothing keeps no log. Its record has no `log`,
/// no `log_readable` and no reference to a log, because nothing asked whether
/// one is readable. Neither the report nor the CI box has a row about a log:
/// no `(no output)`, `full log:` or `log:` (not even `log: none kept`), and
/// no `heph log`.
#[tokio::test]
async fn a_run_that_wrote_nothing_has_no_log_rows() -> anyhow::Result<()> {
    use heph::commands::errors::FailedTargets;

    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", run = "exit 3", cache = False)"#,
    );
    let rs = ws.engine.new_state();
    let res = Arc::clone(&ws.engine)
        .result_addr(
            rs.clone(),
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "//p:t must fail");
    let failures = rs.take_failures_with_logs().await;
    let [f] = failures.as_slice() else {
        panic!("one failure: {failures:?}");
    };
    assert!(f.log.is_none(), "{f:?}");
    assert_eq!(f.log_readable, None, "{f:?}");
    assert!(f.record.log.is_none(), "{f:?}");

    let report = ReportContext::gather(&failures, |_| false, None, rs.log_tail_lines())
        .with_width(WIDTH)
        .render(false);
    let mut boxes = Vec::new();
    drop(FailedTargets::reported(
        failures,
        None,
        &std::collections::HashSet::new(),
        &mut boxes,
        false,
    ));
    let boxes = String::from_utf8(boxes)?;
    for text in [&report, &boxes] {
        assert!(text.contains("✗ //p:t · exit status 3\n"), "{text}");
        for label in ["(no output)", "full log:", "log:"] {
            assert!(
                !text.lines().any(|l| l.trim_start().starts_with(label)),
                "a {label:?} row\n{text}"
            );
        }
        assert!(!text.contains("heph log"), "{text}");
    }
    Ok(())
}

/// The block of a failed `in_place` target with `failure_out` names the fixes
/// written. Its restore command quotes a path with a space and a non-ASCII
/// path. It groups the kept files, with `heph inspect failure`. It ends with
/// `heph log`, and no line points into heph's home.
#[tokio::test]
async fn failure_report_failure_outputs() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "web",
        r#"
target(
    name = "lint",
    driver = "bash",
    deps = [file("a b.txt"), file("é.txt")],
    out = ["a b.txt", "é.txt"],
    codegen = "in_place",
    failure_out = ["report/*.txt", "summary.txt"],
    run = "for f in 'a b.txt' 'é.txt'; do up=$(tr a-z A-Z < \"$f\"); printf '%s' \"$up\" > \"$f\"; done; mkdir -p report; printf 1 > report/1.txt; printf 2 > report/2.txt; printf s > summary.txt; echo lint-marker; exit 1",
)
"#,
    );
    ws.write_file("web/a b.txt", "a");
    ws.write_file("web/é.txt", "e");

    let addr = "//web:lint";
    let report = run_report(&ws.engine, addr).await?;
    // The source of every recorded failure is the memoizer's shared wrapper.
    // The report must find the exit status through it.
    assert!(
        report.starts_with(&format!("\n✗ {addr} · exit status 1\n")),
        "{report}"
    );
    assert!(report.contains(" │ lint-marker\n"), "{report}");
    assert!(
        row(&report, "fixes written,").contains("target still failed (re-run to verify"),
        "{report}"
    );
    assert_eq!(
        listed(&report, "fixes written,"),
        ["web/a b.txt", "web/é.txt"],
        "{report}"
    );
    let restore = listed(&report, "restore with");
    assert!(
        matches!(restore.as_slice(), [git] if git
            .ends_with("--literal-pathspecs checkout -- 'web/a b.txt' 'web/é.txt'")),
        "{report}"
    );
    // Grouped from the package, not the workspace: `report/`, not `web/`.
    assert!(
        row(&report, "outputs:").ends_with(&format!(
            "report/ (2 files), summary.txt · heph inspect failure {addr}"
        )),
        "{report}"
    );
    ends_with_log(&report, addr);
    names_no_home_path(&ws.engine, addr, &report);
    Ok(())
}

/// An `in_place` target in `fix/` that uppercases `n` files and fails.
fn n_fixes_build_file(n: usize) -> String {
    let files: Vec<String> = (1..=n).map(|i| format!("f{i:02}.txt")).collect();
    let quoted = |f: &String| format!("{f:?}");
    format!(
        r#"
target(
    name = "upper",
    driver = "bash",
    deps = [{deps}],
    out = [{outs}],
    codegen = "in_place",
    run = "for f in {list}; do up=$(tr a-z A-Z < $f); printf '%s' \"$up\" > $f; done; echo fixed; exit 1",
)
"#,
        deps = files
            .iter()
            .map(|f| format!("file({})", quoted(f)))
            .collect::<Vec<_>>()
            .join(", "),
        outs = files.iter().map(quoted).collect::<Vec<_>>().join(", "),
        list = files.join(" "),
    )
}

/// A workspace whose `//fix:upper` writes `n` fixes and fails.
fn n_fixes(n: usize) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file("fix", &n_fixes_build_file(n));
    for i in 1..=n {
        ws.write_file(&format!("fix/f{i:02}.txt"), "x");
    }
    ws
}

/// Up to ten fixes are all named, and restored by name. With eleven, the last
/// is `+1 more`, and the restore uses the list that `heph inspect failure`
/// names. A target with no `failure_out` has no `outputs:` row.
#[tokio::test]
async fn failure_report_fix_counts() -> anyhow::Result<()> {
    let addr = "//fix:upper";

    let ws = n_fixes(10);
    let report = run_report(&ws.engine, addr).await?;
    let all: Vec<String> = (1..=10).map(|i| format!("fix/f{i:02}.txt")).collect();
    assert_eq!(listed(&report, "fixes written,"), all, "{report}");
    let restore = listed(&report, "restore with");
    assert!(
        matches!(restore.as_slice(), [git] if git
            .ends_with(&format!("checkout -- {}", all.join(" ")))),
        "{report}"
    );
    assert!(!report.contains("outputs:"), "{report}");
    ends_with_log(&report, addr);
    names_no_home_path(&ws.engine, addr, &report);

    let ws = n_fixes(11);
    let report = run_report(&ws.engine, addr).await?;
    let mut shown = all.clone();
    shown.push(format!("+1 more (full list: heph inspect failure {addr})"));
    assert_eq!(listed(&report, "fixes written,"), shown, "{report}");
    assert!(!report.contains("fix/f11.txt"), "{report}");
    let restore = listed(&report, "restore with");
    assert!(
        matches!(restore.as_slice(), [git] if git.ends_with(&format!(
            "--literal-pathspecs checkout \
             --pathspec-from-file=<the fixes file heph inspect failure {addr} names>"
        ))),
        "{report}"
    );
    assert!(!report.contains("outputs:"), "{report}");
    ends_with_log(&report, addr);
    names_no_home_path(&ws.engine, addr, &report);
    Ok(())
}

/// `//fix:upper`: uppercases `fix/src.txt` in place, then runs `tail`.
fn in_place_then(tail: &str) -> String {
    format!(
        r#"
target(
    name = "upper",
    driver = "bash",
    deps = [file("src.txt")],
    out = "src.txt",
    codegen = "in_place",
    failure_out = "report.txt",
    run = "up=$(tr a-z A-Z < src.txt); printf '%s' \"$up\" > $OUT; printf r > report.txt; echo fixed; {tail}",
)
"#
    )
}

/// A run killed by signal 9 wrote no fixes, and says why.
#[tokio::test]
async fn failure_report_killed_by_signal() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("fix", &in_place_then("kill -9 $$"));
    ws.write_file("fix/src.txt", "hello");

    let addr = "//fix:upper";
    let report = run_report(&ws.engine, addr).await?;
    assert!(
        row(&report, "fixes not written:")
            .ends_with("fixes not written: killed by signal 9; nothing was written, re-run"),
        "{report}"
    );
    assert!(!report.contains("restore with"), "{report}");
    // A signal still keeps `failure_out`.
    assert!(
        row(&report, "outputs:").ends_with(&format!("report.txt · heph inspect failure {addr}")),
        "{report}"
    );
    ends_with_log(&report, addr);
    names_no_home_path(&ws.engine, addr, &report);
    Ok(())
}

/// The run succeeds, then a later step fails, through the real bash driver:
/// the run streams, exits 0 and never writes its declared `out`. The process
/// ran and the log is the run's, so the failure is `AfterRun`, not
/// `BeforeRun`. It is not told in one line: it gets a box, which points at
/// the log and does not repeat it. The same test under a PTY is bin-e2e
/// `streamed_then_missing_output_box_without_log`.
#[tokio::test]
async fn streamed_then_missing_output_box_without_log() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", cache = False, out = "never.txt", run = "echo streamed-line")"#,
    );
    let wrapper: heph::engine::InteractiveWrapper =
        Arc::new(move |inner: heph::engine::InteractiveInner| {
            Box::pin(async move {
                let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
                inner(None, Some(&mut out), Some(&mut err), None).await?;
                Ok(heph::engine::TerminalUse { streamed: true })
            })
        });
    let opts = ResultOptions {
        interactive: Some(wrapper),
        ..ResultOptions::default()
    };
    let rs = ws.engine.new_state();
    let res = Arc::clone(&ws.engine)
        .result_addr(
            Arc::clone(&rs),
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &opts,
        )
        .await;
    assert!(res.is_err(), "the declared output is never written");
    let failures = rs.take_failures_with_logs().await;
    let [failure] = failures.as_slice() else {
        panic!("one failure: {failures:?}");
    };
    let rec = &failure.record;
    let msg = &rec.diagnostic.message;
    assert!(msg.contains("never.txt"), "the missing output: {msg}");
    assert_eq!(rec.failed_in, hcore::events::FailedIn::AfterRun, "{msg}");
    assert!(rec.streamed, "{msg}");
    assert!(
        !rec.told_streamed(),
        "a failure past the run gets its box: {msg}"
    );

    let report = ReportContext::gather(&failures, |_| false, None, rs.log_tail_lines())
        .with_width(WIDTH)
        .render(false);
    assert!(report.contains("✗ //p:t"), "{report}");
    assert!(
        report.contains("(output not shown here: 1 line · heph log //p:t)"),
        "{report}"
    );
    assert!(!report.contains("streamed-line"), "{report}");
    ends_with_log(&report, "//p:t");
    Ok(())
}

/// Options whose wrapper gives the run a terminal. Its output streams, as it
/// does for a target that is the only one selected.
fn streaming() -> ResultOptions {
    streaming_told().0
}

/// [`streaming`], whose wrapper also renders the streamed line from the
/// `RunEnd` of its run, as `terminal_tap::finish_run` does. The returned slot
/// holds that line: what the terminal shows before the report.
fn streaming_told() -> (ResultOptions, Arc<std::sync::Mutex<String>>) {
    let told = Arc::new(std::sync::Mutex::new(String::new()));
    let slot = Arc::clone(&told);
    let wrapper: heph::engine::InteractiveWrapper =
        Arc::new(move |inner: heph::engine::InteractiveInner| {
            let slot = Arc::clone(&slot);
            Box::pin(async move {
                let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
                let end = inner(None, Some(&mut out), Some(&mut err), None).await?;
                if let Some(rec) = end.exec_failure.as_deref() {
                    let line = heph::tui::failure_report::streamed_exec_line(
                        rec,
                        &heph::tui::failure_report::RenderCtx::default(),
                    );
                    let mut told = slot
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    told.push_str(&line);
                    told.push('\n');
                }
                Ok(heph::engine::TerminalUse { streamed: true })
            })
        });
    let opts = ResultOptions {
        interactive: Some(wrapper),
        ..ResultOptions::default()
    };
    (opts, told)
}

/// The streamed line `streaming_told` rendered, then the report: all the
/// terminal says of `addr`'s failure.
async fn told_then_report(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<(String, String)> {
    let (opts, told) = streaming_told();
    let report = run_report_with(engine, addr, &opts).await?;
    let told = told
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    Ok((told, report))
}

/// The streamed line is one line, about the exec failure only. What failed
/// after the exit is told once, by its own lines in the report.
fn told_once(addr: &str, told: &str) {
    assert_eq!(
        told,
        format!("✗ {addr} · exit status 1 · heph log {addr}\n"),
        "the streamed line tells the exit, nothing after it"
    );
}

/// The report of a streamed failure has no box. The streamed line already
/// told the exec failure, so the report holds only the lines that name what
/// happened after the exit.
fn no_box(report: &str) {
    assert!(!report.contains('│'), "no box:\n{report}");
    assert!(
        !report.contains("exit status 1"),
        "the exec failure is not told again:\n{report}"
    );
}

/// A streamed `in_place` run that wrote fixes and exited 1. Its streamed line
/// (`✗ //fix:upper · exit status 1 · heph log`) is printed before the
/// write-back, so it cannot name the fixes. A separate line names them, with
/// the restore command, and the failure gets no box.
#[tokio::test]
async fn streamed_in_place_fixes_get_their_line() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("fix", &in_place_then("exit 1"));
    ws.write_file("fix/src.txt", "hello");

    let addr = "//fix:upper";
    let report = run_report_with(&ws.engine, addr, &streaming()).await?;
    no_box(&report);
    assert_eq!(
        listed(&report, &format!("✗ {addr} · fixes written,")),
        ["fix/src.txt"],
        "{report}"
    );
    let restore = listed(&report, "restore with");
    assert!(
        matches!(restore.as_slice(), [git] if git.ends_with("checkout -- fix/src.txt")),
        "{report}"
    );
    assert!(
        !report.contains("fixed"),
        "the streamed output is not repeated:\n{report}"
    );
    Ok(())
}

/// A streamed run whose `failure_out` could not be kept, because the tar's
/// directory is a file the run wrote. A separate line says why, and the
/// failure gets no box.
#[tokio::test]
async fn streamed_failure_out_not_kept_gets_its_line() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let blocker = ws
        .engine
        .home
        .join("sandbox/rep/__target_rep/heph-collect-artifacts");
    ws.write_build_file(
        "rep",
        &format!(
            r#"
target(
    name = "rep",
    driver = "bash",
    failure_out = "report.txt",
    run = "printf r > report.txt; echo streamed-out; printf x > {}; exit 1",
)
"#,
            blocker.display()
        ),
    );

    let addr = "//rep:rep";
    let (told, report) = told_then_report(&ws.engine, addr).await?;
    told_once(addr, &told);
    no_box(&report);
    let line = report
        .lines()
        .find(|l| l.starts_with(&format!("✗ {addr} · failure_out not kept: ")))
        .unwrap_or_else(|| panic!("no failure_out line:\n{report}"));
    assert!(line.contains("create output tar"), "names why: {line}");
    assert!(
        report.contains(&format!(
            "\n  this run's failure_out is lost; its log: heph log {addr}\n"
        )),
        "{report}"
    );
    assert_eq!(
        format!("{told}{report}")
            .matches("create output tar")
            .count(),
        1,
        "told once:\n{told}{report}"
    );
    assert!(!report.contains("streamed-out"), "{report}");
    Ok(())
}

/// A streamed `in_place` run whose source changed while it ran. The guard's
/// refusal joins the error after the streamed line is printed, so a separate
/// line says why nothing was written. The failure gets no box.
#[tokio::test]
async fn streamed_in_place_moved_source_gets_its_line() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let src = ws.dir.path().join("fix/src.txt");
    ws.write_build_file(
        "fix",
        &in_place_then(&format!(
            "printf 'edited by someone else' > {}; exit 1",
            src.display()
        )),
    );
    ws.write_file("fix/src.txt", "hello");

    let addr = "//fix:upper";
    let report = run_report_with(&ws.engine, addr, &streaming()).await?;
    assert_eq!(std::fs::read_to_string(&src)?, "edited by someone else");
    no_box(&report);
    assert!(
        report.contains(&format!(
            "✗ {addr} · fixes not written: an in_place source changed while the target ran; \
             nothing was written, re-run\n"
        )),
        "{report}"
    );
    assert!(report.contains("fix/src.txt"), "names the source: {report}");
    assert!(!report.contains("restore with"), "{report}");
    Ok(())
}

/// A streamed `in_place` run whose write-back itself fails, because the
/// source's directory is read-only. The streamed line is printed before the
/// write, so a separate line says that nothing was written, with the write's
/// error. The failure gets no box.
#[tokio::test]
async fn streamed_in_place_failed_write_gets_its_line() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let ws = Workspace::new();
    ws.write_build_file("fix", &in_place_then("exit 1"));
    ws.write_file("fix/src.txt", "hello");
    let dir = ws.dir.path().join("fix");
    let src = dir.join("src.txt");
    // A read-only directory refuses the write only to a non-root user: run
    // as root, the write succeeds and this test fails on "nothing written".
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444))?;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555))?;

    let addr = "//fix:upper";
    let report = run_report_with(&ws.engine, addr, &streaming()).await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
    std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644))?;
    let report = report?;
    assert_eq!(std::fs::read_to_string(&src)?, "hello", "nothing written");
    no_box(&report);
    // The write's error is on the line itself, with no "the error says why"
    // and no second "fixes not written".
    let head = format!("✗ {addr} · fixes not written: the write failed: ");
    let line = row(&report, &head);
    assert!(line.len() > head.len(), "the write's error: {report}");
    assert!(!report.contains("the error says why"), "{report}");
    assert!(!report.contains("in_place fixes not written"), "{report}");
    assert!(!report.contains("restore with"), "{report}");
    assert!(
        !report.contains("fixed"),
        "the streamed output is not repeated:\n{report}"
    );
    Ok(())
}

/// A streamed `in_place` run whose managed layer could neither collect its
/// fixes nor keep its `failure_out`, because the tars' directory is a file
/// the run wrote. A separate line says why for each, and the failure gets no
/// box. For this, the driver's typed context must reach the record, not only
/// its text.
#[tokio::test]
async fn streamed_in_place_collect_failure_gets_its_lines() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let blocker = ws
        .engine
        .home
        .join("sandbox/fix/__target_upper/heph-collect-artifacts");
    ws.write_build_file(
        "fix",
        &in_place_then(&format!("printf x > {}; exit 1", blocker.display())),
    );
    ws.write_file("fix/src.txt", "hello");

    let addr = "//fix:upper";
    let (told, report) = told_then_report(&ws.engine, addr).await?;
    assert_eq!(
        std::fs::read_to_string(ws.dir.path().join("fix/src.txt"))?,
        "hello",
        "nothing written"
    );
    told_once(addr, &told);
    no_box(&report);
    // Once for the error of the collect, and once for the error of the keep.
    assert_eq!(
        format!("{told}{report}")
            .matches("create output tar")
            .count(),
        2,
        "told once each:\n{told}{report}"
    );
    assert!(
        row(
            &report,
            &format!("✗ {addr} · fixes not written: the write failed: ")
        )
        .contains("create output tar"),
        "the collect's error: {report}"
    );
    assert!(!report.contains("in_place fixes not written"), "{report}");
    let line = row(&report, &format!("✗ {addr} · failure_out not kept: "));
    assert!(line.contains("create output tar"), "names why: {line}");
    assert!(!report.contains("restore with"), "{report}");
    Ok(())
}

/// A streamed run that kept its `failure_out` matches says so after its
/// streamed line, which is printed before they are kept. The line has the
/// label `kept:`, then the same text as the box: what was kept, and the
/// command that lists it. There is no box, and the exec failure is not told
/// again.
#[tokio::test]
async fn streamed_failure_out_kept_gets_its_line() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "a",
        r#"
target(
    name = "fo",
    driver = "bash",
    failure_out = "report/",
    run = "mkdir -p report; printf r > report/r.txt; echo streamed-out; exit 1",
)
"#,
    );

    let addr = "//a:fo";
    let (told, report) = told_then_report(&ws.engine, addr).await?;
    told_once(addr, &told);
    no_box(&report);
    assert_eq!(
        report.trim_start_matches('\n'),
        format!("✗ {addr} · kept: report/ (1 file) · heph inspect failure {addr}\n"),
    );
    Ok(())
}

/// Under `--keep-failed-sandboxes`, a line after the streamed one names the
/// kept sandbox as the box does: the sandbox's path, then `(kept)`. There is
/// no box.
#[tokio::test]
async fn streamed_kept_sandbox_gets_its_line() -> anyhow::Result<()> {
    let ws = Workspace::keeping_failed_sandboxes();
    ws.write_build_file(
        "a",
        r#"target(name = "root_fail", driver = "bash", cache = False, run = "echo streamed-out; exit 1")"#,
    );

    let addr = "//a:root_fail";
    let (told, report) = told_then_report(&ws.engine, addr).await?;
    told_once(addr, &told);
    no_box(&report);
    let sandbox = ws.engine.home.join("sandbox/a/__target_root_fail");
    assert!(sandbox.is_dir(), "the kept sandbox is on disk: {sandbox:?}");
    assert_eq!(
        report.trim_start_matches('\n'),
        format!("✗ {addr} · sandbox: {} (kept)\n", sandbox.display()),
    );
    Ok(())
}

/// A failure before the run, through the real bash driver: the driver refuses
/// an option, so the parse fails, under a wrapper that would stream the run.
/// The process never ran, so the record is `BeforeRun` and not streamed. The
/// box is the full one: it has the refusal, no pointer and no `log:` row. The
/// same test under a PTY is bin-e2e `streamed_target_bad_option_full_box`.
#[tokio::test]
async fn streamed_target_bad_option_full_box() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "bash", cache = False, timeout = "banana", run = "echo never-ran")"#,
    );
    let wrapper: heph::engine::InteractiveWrapper =
        Arc::new(move |inner: heph::engine::InteractiveInner| {
            Box::pin(async move {
                let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
                inner(None, Some(&mut out), Some(&mut err), None).await?;
                Ok(heph::engine::TerminalUse { streamed: true })
            })
        });
    let opts = ResultOptions {
        interactive: Some(wrapper),
        ..ResultOptions::default()
    };
    let rs = ws.engine.new_state();
    let res = Arc::clone(&ws.engine)
        .result_addr(
            Arc::clone(&rs),
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &opts,
        )
        .await;
    assert!(res.is_err(), "the bad option is refused");
    let failures = rs.take_failures_with_logs().await;
    let [failure] = failures.as_slice() else {
        panic!("one failure: {failures:?}");
    };
    let rec = &failure.record;
    let msg = &rec.diagnostic.message;
    assert_eq!(rec.failed_in, hcore::events::FailedIn::BeforeRun, "{msg}");
    assert!(!rec.streamed, "nothing ran, so nothing streamed: {msg}");

    let report = ReportContext::gather(&failures, |_| false, None, rs.log_tail_lines())
        .with_width(WIDTH)
        .render(false);
    let mut lines = report.lines().skip_while(|l| l.is_empty());
    assert_eq!(lines.next(), Some("✗ //p:t"), "{report}");
    assert!(
        lines
            .next()
            .is_some_and(|l| l.contains("\"banana\" is not a duration")),
        "{report}"
    );
    for needle in ["output not shown here", "never-ran", "log:"] {
        assert!(!report.contains(needle), "{needle:?} in:\n{report}");
    }
    Ok(())
}

/// `--keep-failed-sandboxes` adds one `sandbox: <path> (kept)` row, and it
/// is the only line naming a sandbox, or anything else in heph's home.
#[tokio::test]
async fn failure_report_kept_sandbox() -> anyhow::Result<()> {
    let ws = Workspace::keeping_failed_sandboxes();
    ws.write_build_file("fix", &in_place_then("exit 1"));
    ws.write_file("fix/src.txt", "hello");

    let addr = "//fix:upper";
    let report = run_report(&ws.engine, addr).await?;
    let is_sandbox_row = |l: &str| l.trim_start().starts_with("sandbox:");
    let kept: Vec<&str> = report.lines().filter(|l| is_sandbox_row(l)).collect();
    let [kept] = kept.as_slice() else {
        panic!("one sandbox row:\n{report}");
    };
    let path = kept
        .trim_start()
        .strip_prefix("sandbox:")
        .and_then(|p| p.strip_suffix(" (kept)"))
        .map(str::trim)
        .unwrap_or_else(|| panic!("a kept sandbox row: {kept:?}"));
    assert!(
        std::path::Path::new(path).is_dir(),
        "the kept sandbox is on disk: {path}"
    );
    let rest: String = report
        .lines()
        .filter(|l| !is_sandbox_row(l))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        row(&report, "outputs:").contains("heph inspect failure"),
        "{report}"
    );
    ends_with_log(&report, addr);
    names_no_home_path(&ws.engine, addr, &rest);
    Ok(())
}

/// A run abandoned after its timeout's grace says so, and that its sandbox
/// was left behind, without naming it.
#[tokio::test]
async fn failure_report_abandoned_timeout_leaves_sandbox() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let run = crate::run_timeout::Abandoned::run(root.path(), false).await?;
    let report = ReportContext::gather(
        std::slice::from_ref(&run.failure),
        |_| false,
        Some(&run.engine.home),
        heph::engine::Engine::DEFAULT_LOG_TAIL_LINES,
    )
    .with_width(WIDTH)
    .render(false);
    run.drain().await;
    assert!(
        report.starts_with("\n✗ //p:deaf · timed out after 1s (its timeout)\n"),
        "{report}"
    );
    assert!(
        row(&report, "abandoned:").contains("heph stopped waiting for it"),
        "{report}"
    );
    assert_eq!(
        row(&report, "sandbox:"),
        "  sandbox: left (run abandoned after timeout)",
        "{report}"
    );
    assert!(!report.contains("(kept)"), "{report}");
    for needle in [run.engine.home.display().to_string(), "fixes.txt".into()] {
        assert!(!report.contains(&needle), "{needle:?} in:\n{report}");
    }
    Ok(())
}

/// The two ways heph's own work after an exit fails here, for the `Fixer`s of
/// `codegen_in_place`. In `blocked`, neither the fixes nor the `failure_out`
/// can be collected from the sandbox. In `read_only`, the fixes cannot be
/// written, because the source and its directory are read-only. Root can still
/// write there, so these tests fail when root runs them.
const AFTER_EXIT: [&str; 2] = ["blocked", "read_only"];

/// `text`, of the package `p` and without the names of the tars that could
/// not be made in the sandbox: each has the run's key and a random part.
fn after_exit_text(text: &str, package: &str) -> String {
    const DIR: &str = "heph-collect-artifacts/";
    let text = text.replace(package, "p");
    let mut parts = text.split(DIR);
    let first = parts.next().unwrap_or_default().to_owned();
    parts.fold(first, |text, part| {
        let (_, rest) = part.split_once(".tar").unwrap_or(("", part));
        text + DIR + rest
    })
}

fn after_exit_workspace() -> anyhow::Result<htestkit::Workspace> {
    use std::os::unix::fs::PermissionsExt;
    let ws = fixer_workspace(&AFTER_EXIT)?;
    for fixer in FIXERS {
        let package = ws.dir.path().join(format!("read_only_{fixer}"));
        let mode = std::fs::Permissions::from_mode;
        std::fs::set_permissions(package.join("src.txt"), mode(0o444))?;
        std::fs::set_permissions(package, mode(0o555))?;
    }
    Ok(ws)
}

/// When heph itself fails after the exit, the report is the same for a loaded
/// plugin's driver as for a builtin one. The lines after the streamed one are
/// the same, the streamed line leaves them out, and neither gets a box.
#[tokio::test]
async fn a_loaded_drivers_after_exit_lines_read_as_a_builtins() -> anyhow::Result<()> {
    let ws = after_exit_workspace()?;
    for case in AFTER_EXIT {
        let mut told = Vec::new();
        for fixer in FIXERS {
            let package = format!("{case}_{fixer}");
            let addr = format!("//{package}:fix");
            let (line, report) = told_then_report(&ws.engine, &addr).await?;
            told_once(&addr, &line);
            no_box(&report);
            assert!(
                !report.contains("in_place fixes not written"),
                "told once, by its own line:\n{report}"
            );
            told.push(after_exit_text(&report, &package));
        }
        let [builtin, loaded] = told.as_slice() else {
            panic!("two runs");
        };
        assert_eq!(builtin, loaded, "{case}: told as after a builtin's");
        let why = if case == "blocked" {
            "create output tar"
        } else {
            "Permission denied"
        };
        let line = row(loaded, "✗ //p:fix · fixes not written: the write failed: ");
        assert!(line.contains(why), "{loaded}");
        if case == "blocked" {
            let line = row(loaded, "✗ //p:fix · failure_out not kept: ");
            assert!(line.contains(why), "{loaded}");
        } else {
            assert!(!loaded.contains("failure_out not kept"), "{loaded}");
        }
    }
    Ok(())
}

/// What failed after the exit reaches `--json` typed, from the record. A
/// `failure_out` that could not be kept is `failure.not_kept`, with the frames
/// of its error chain. A failed write-back is `failure.fixes_not_written`,
/// with the name of its cause and the frames of its error.
/// `inspect failure --json` says the same, and the result is the same for a
/// loaded plugin's driver as for a builtin one.
#[tokio::test]
async fn after_exit_facts_are_typed_in_json() -> anyhow::Result<()> {
    use serde_json::{Value, json};
    let ws = after_exit_workspace()?;
    let dir = "<heph home>/sandbox/p/__target_fix/heph-collect-artifacts";
    let no_tar = json!([
        format!("create output tar in \"{dir}\""),
        format!("Not a directory (os error 20) at path \"{dir}/\""),
    ]);
    let no_write = json!([
        "write codegen file \"p/src.txt\"",
        "Permission denied (os error 13)",
    ]);
    for (case, not_kept, detail) in [
        ("blocked", no_tar.clone(), no_tar),
        ("read_only", Value::Null, no_write),
    ] {
        let not_written = json!({"cause": "write_failed", "detail": detail});
        for fixer in FIXERS {
            let package = format!("{case}_{fixer}");
            let addr = format!("//{package}:fix");
            let plain = |json: &Value| -> anyhow::Result<Value> {
                let text = after_exit_text(&json.to_string(), &package);
                Ok(serde_json::from_str(&text)?)
            };
            let run = crate::run_json::run_json(
                &ws.engine,
                &heph::htmatcher::Matcher::Addr(parse_addr(&addr)?),
                &["--json"],
                None,
            )
            .await;
            assert!(run.res.is_err(), "{addr} must fail");
            let failure = plain(&run.entry(&addr)["failure"])?;
            assert_eq!(failure["not_kept"], not_kept, "{failure}");
            assert_eq!(failure["fixes_not_written"], not_written, "{failure}");
            let view =
                heph::commands::inspect::failure::inspect_view(&ws.engine, &parse_addr(&addr)?)?
                    .expect("a recorded failure");
            let view = plain(&serde_json::to_value(&view)?)?;
            assert_eq!(view["not_kept"], not_kept, "{view}");
            assert_eq!(view["fixes_not_written"], not_written, "{view}");
        }
    }
    Ok(())
}

/// A driver that parses as bash and whose run fails with its own diagnostic.
/// Under it are frames whose text has several lines: a multi-line context and
/// an aggregate (`2 errors:\n  [0] …`).
struct MultiLineCauses {
    bash: heph::pluginexec::Driver,
}

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for MultiLineCauses {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "causes".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        heph::engine::driver_managed::ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        heph::engine::driver_managed::ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        _req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        let members =
            hcore::hmemoizer::MultiError(vec![anyhow::anyhow!("a"), anyhow::anyhow!("b\nc")]);
        Err(anyhow::Error::new(members)
            .context("reading cfg.json:\n  line 3")
            .context(hcore::diagnostic::Diagnostic::new(
                hcore::diagnostic::Stage::Run,
                "plugin `p`: host callback failed",
            )))
    }
}

/// Each cause is one line wherever the record is shown, even if the text of
/// its frame has several lines. That is one `- ` row in the box, in both
/// modes, and one line in the streamed form.
#[tokio::test]
async fn a_multi_line_cause_is_one_row() -> anyhow::Result<()> {
    use heph::tui::failure_report::{RenderCtx, RenderMode, render_box, streamed_exec_line};
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(MultiLineCauses {
            bash: heph::pluginexec::Driver::new_bash().with_host_path(),
        }))
        .build()?;
    ws.write_build_file(
        "p",
        r#"target(name = "t", driver = "causes", run = "exit 1")"#,
    );
    let rs = ws.engine.new_state();
    let res = Arc::clone(&ws.engine)
        .result_addr(
            rs.clone(),
            &parse_addr("//p:t")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "//p:t must fail");
    let failures = rs.take_failures_with_logs().await;
    let [failure] = failures.as_slice() else {
        panic!("one failure: {failures:?}");
    };
    let rec = &failure.record;
    let rows = ["- reading cfg.json: line 3", "- 2 errors: [0] a [1] b c"];
    for mode in [RenderMode::Line, RenderMode::Report] {
        let ctx = RenderCtx {
            mode,
            ..RenderCtx::default()
        };
        let shown = render_box(rec, &ctx);
        let causes: Vec<&str> = shown
            .lines()
            .map(str::trim)
            .filter(|l| l.starts_with("- "))
            .collect();
        assert_eq!(causes, rows, "{mode:?}:\n{shown}");
        assert!(
            !shown
                .lines()
                .map(str::trim)
                .any(|l| l.starts_with('[') || l == "c"),
            "no row is a cause's second line:\n{shown}"
        );
    }
    let line = streamed_exec_line(rec, &RenderCtx::default());
    assert!(
        line.contains(&format!("\n  {}", rows.join("\n  "))),
        "{line}"
    );
    assert!(
        !line
            .lines()
            .map(str::trim)
            .any(|l| l.starts_with('[') || l == "c"),
        "{line}"
    );
    Ok(())
}

/// A BUILD file that fails outside starlark (here, a plugin function that does
/// not exist) is located at the file alone. The box's header names the file,
/// and its message says that the file did not evaluate. The cause is the
/// error's own frame, with its path relative to the workspace. No `at` row
/// repeats the file that the header names.
#[tokio::test]
async fn a_non_starlark_eval_failure_shows_its_cause_relative() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("p", "heph.nope.x()\n");
    let report = run_report(&ws.engine, "//p:t").await?;
    let lines: Vec<&str> = report
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    assert_eq!(
        lines.first().copied(),
        Some("✗ p/BUILD"),
        "the header names the file:\n{report}"
    );
    assert!(lines.contains(&"evaluation failed"), "{report}");
    let causes: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| l.starts_with("- "))
        .collect();
    let [cause] = causes.as_slice() else {
        panic!("one cause row:\n{report}");
    };
    assert!(cause.starts_with("- p/BUILD:1:"), "{report}");
    assert!(
        cause.contains("heph.nope.x: no plugin named \"nope\""),
        "{report}"
    );
    let root = htestkit::root(&ws).display().to_string();
    assert!(!report.contains(&root), "no absolute path:\n{report}");
    assert!(
        !lines.iter().any(|l| l.starts_with("at ")),
        "no `at` row:\n{report}"
    );
    Ok(())
}
