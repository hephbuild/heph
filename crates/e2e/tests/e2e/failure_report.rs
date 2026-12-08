//! The interactive failure report (`ReportContext`) over real failures: an
//! engine runs targets that keep `failure_out` files, write `in_place` fixes,
//! are killed, time out or are abandoned, and the test reads the block each
//! one gets. The pure rendering rules are unit tests in
//! `src/commands/errors/report.rs`; this is what a real failure slot, fixes
//! list and sandbox fate make of them.
#![expect(
    clippy::panic,
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::commands::errors::ReportContext;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::sync::Arc;

/// Resolve `addr`, which must fail, and render the report its request
/// would print: `took_down`, `was_cancelled` and the home all from the
/// request, as `finalize` gathers them.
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

/// The pointer follows what `heph log` would find, not a path on disk: a
/// failure whose only log is a remote hit's (in the engine's index, not
/// fetched, no path anywhere) still ends with `heph log <addr>`, and one
/// with no log at all says "none kept" — in the report and in the CI box
/// alike, the box's other lines unchanged.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failure_report_points_at_any_log_the_engine_holds() -> anyhow::Result<()> {
    use crate::common::{build_engine, run_drain};
    use heph::commands::errors::FailedTargets;
    use heph::engine::error::TargetFailure;

    let remote = hcore::fsutil::tempdir()?;
    let uri = format!("file://{}", remote.path().display());
    let (producer, reader) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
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
        // The record the engine compacts from a run that failed: only a
        // failure in or after the run has a log to name, or none of.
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

/// RUN-19: a run that failed having written nothing keeps no log, so its
/// record has none (`log`, `log_readable` and the record's reference all
/// absent: nobody asked whether one is readable) and neither the report nor
/// the CI box has a row about one: no `(no output)`, no `full log:`, no
/// `log:` (not even `log: none kept`), nowhere `heph log`.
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

/// A failed `in_place` target with `failure_out`: the block names the fixes
/// written, a restore command quoting a path with a space and a non-ASCII
/// one, and the kept files grouped with `heph inspect failure`; it ends with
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
    // The exit status read through the memoizer's shared wrapper, which
    // every recorded failure's source is.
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

/// Ten fixes are all named, and restored by name; an eleventh is `+1 more`,
/// and the restore goes through the list `heph inspect failure` names. A
/// target with no `failure_out` has no `outputs:` row.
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

/// U6, D6.1c "execution went fine, then a later step failed", through the
/// real bash driver: a run that streamed, exited 0 and never wrote its
/// declared `out`. The failure is past the run (`AfterRun`, not
/// `BeforeRun`: the process ran, and its log is the run's), so it is not
/// told in a one-liner and its box points at the log instead of repeating
/// it. The PTY form is bin-e2e `streamed_then_missing_output_box_without_log`.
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

/// Options whose wrapper lends the run a terminal: its output streams, as
/// the sole selected target's does.
fn streaming() -> ResultOptions {
    streaming_told().0
}

/// [`streaming`], whose wrapper also renders the streamed line from the
/// `RunEnd` its run returned, as `terminal_tap::finish_run` does, into the
/// returned slot: what the terminal was told before the report.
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

/// CQ B1: the streamed line is the exec failure's alone, one line: what
/// failed after the exit is told once, by the report's lines of its own.
fn told_once(addr: &str, told: &str) {
    assert_eq!(
        told,
        format!("✗ {addr} · exit status 1 · heph log {addr}\n"),
        "the streamed line tells the exit, nothing after it"
    );
}

/// The report of a streamed failure has no box (U43): the streamed line
/// told the exec failure, so the report holds only the lines naming what
/// failed after the exit.
fn no_box(report: &str) {
    assert!(!report.contains('│'), "no box:\n{report}");
    assert!(
        !report.contains("exit status 1"),
        "the exec failure is not told again:\n{report}"
    );
}

/// U43: a streamed `in_place` run that wrote fixes and exited 1. Its
/// streamed line (`✗ //fix:upper · exit status 1 · heph log`) was told
/// before the write-back, so it cannot name the fixes: a line of their own
/// names them, with the restore, and the failure gets no box.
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

/// U43: a streamed run whose `failure_out` could not be kept (the tar's
/// directory is a file the run wrote) is told in a line of its own, naming
/// why, and gets no box.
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

/// U43: a streamed `in_place` run whose source moved while it ran. The
/// guard's refusal joins the error after the streamed line was told, so a
/// line of its own says why nothing was written, and the failure gets no
/// box.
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

/// U43: a streamed `in_place` run whose write-back itself fails (here the
/// source's directory is read-only). The streamed line was told before the
/// write, so a line of its own says nothing was written, with the write's
/// error under it, and the failure gets no box.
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
    // The write's error on the line itself, with no "the error says why"
    // and no second "fixes not written" (PV).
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

/// U43: a streamed `in_place` run whose managed layer could not collect
/// its fixes, nor keep its `failure_out` (the tars' directory is a file the
/// run wrote). Each is told in a line of its own, naming why, and the
/// failure gets no box: the driver's typed context, not only its text,
/// reaches the record.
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
    // Once for each fact: the collect's error, the keep's.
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

/// RUN-20: a streamed run that kept its `failure_out` matches says so after
/// its streamed line, which was told before they were kept: what it kept
/// and the command that lists it, the box's text under the old TUI's
/// `kept:`. No box, and nothing of the exec failure again.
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

/// RUN-25: under `--keep-failed-sandboxes`, a streamed run's kept sandbox
/// is named after its streamed line, as the box names it: the sandbox's
/// path, then `(kept)`. No box.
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

/// U6, D6.1c "failed before it ran", through the real bash driver: an
/// option the driver refuses fails the parse, under a wrapper that would
/// have streamed. The process never ran, so the record is `BeforeRun`, not
/// streamed, and the box is the full one: the refusal, no pointer and no
/// `log:` row. The PTY form is bin-e2e `streamed_target_bad_option_full_box`.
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
    let root = hcore::fsutil::tempdir()?;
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

/// A driver that parses as bash and whose run fails as a process that
/// exited 1, joining what failed after the exit, as a
/// driver's own managed layer does inside its run: why its fixes were not
/// written and, for `both_*`, why its `failure_out` was not kept. Which
/// kind of fixes fact follows the target's name: `both_*` a failed write,
/// `unknown_*` one of a kind this build does not know (a newer plugin's).
struct JoinsAfterExit {
    bash: heph::pluginexec::Driver,
    name: &'static str,
}

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for JoinsAfterExit {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: self.name.to_string(),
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
    /// A process that exited 1, without spawning one: the bash driver reads
    /// its def in process only, and a def crosses the seam as bytes.
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        use hplugin::error::{FailureOutNotKept, FixesNotWrittenWhy, ProcessFailed};
        let both = req.request.target.addr.name.starts_with("both");
        let exited = anyhow::Error::new(ProcessFailed::new(
            "exit status: 1",
            Some(hcore::process::Exit::Code(1)),
        ));
        // The keep's error a chain of two frames, so each crosses the seam
        // as a frame of its own.
        Err(if both {
            exited
                .context(FixesNotWrittenWhy::WriteFailed(vec![
                    "quota exceeded".into(),
                ]))
                .context(FailureOutNotKept(vec!["pack".into(), "disk full".into()]))
        } else {
            exited.context(FixesNotWrittenWhy::Unknown(vec!["quota exceeded".into()]))
        })
    }
}

/// U43, item 2 of review round 3: a cdylib driver's after-exit failure
/// reads as a builtin's. [`JoinsAfterExit`] runs in process (`local`) and
/// behind the stabby seam a cdylib's driver crosses (`seam`); each streamed
/// failure's lines after its streamed line are the same, its streamed line
/// leaves them out, and neither gets a box. A fixes fact of a kind this
/// build does not know gets the generic row on both, never the
/// write-failed one.
#[tokio::test]
async fn a_cdylib_drivers_after_exit_lines_read_as_a_builtins() -> anyhow::Result<()> {
    let ws = joins_after_exit_workspace()?;
    for case in ["both", "unknown"] {
        let mut told = Vec::new();
        for driver in ["local", "seam"] {
            let addr = format!("//p:{case}_{driver}");
            let (line, report) = told_then_report(&ws.engine, &addr).await?;
            // The seam's line carries the plugin's message under the exit,
            // as every cdylib's does: the host shows it unchanged. What
            // failed after the exit is not in it.
            let exit = format!("✗ {addr} · exit status 1 · heph log {addr}\n");
            if driver == "local" {
                told_once(&addr, &line);
            } else {
                assert!(line.starts_with(&exit), "{line}");
            }
            for after in ["quota exceeded", "disk full", "not written", "not kept"] {
                assert!(!line.contains(after), "told once, by its own line:\n{line}");
            }
            no_box(&report);
            assert!(
                !report.contains("in_place fixes not written"),
                "told once, by its own line:\n{report}"
            );
            told.push(report.replace(&addr, "//p:t"));
        }
        let [local, seam] = told.as_slice() else {
            panic!("two runs");
        };
        assert_eq!(local, seam, "{case}: the seam tells it as in process");
        if case == "both" {
            assert!(
                local.contains("✗ //p:t · fixes not written: the write failed: quota exceeded\n"),
                "{local}"
            );
            assert!(
                local.contains("✗ //p:t · failure_out not kept: pack: disk full\n"),
                "{local}"
            );
        } else {
            assert!(
                !local.contains("the write failed: quota exceeded"),
                "no guess at a known kind:\n{local}"
            );
            assert!(local.contains("\n  quota exceeded\n"), "{local}");
            assert!(!local.contains("failure_out not kept"), "{local}");
        }
    }
    Ok(())
}

/// What failed after the exit reaches `--json` typed, from the record: a
/// `failure_out` keep that failed is `failure.not_kept`, its error chain's
/// frames, the write-back's failure `failure.fixes_not_written` with its
/// cause's name and its error's frames, and a cause this build does not
/// know reads `unknown`.
/// `inspect failure --json` says the same, and a cdylib's driver (`seam`)
/// reads as a builtin's.
#[tokio::test]
async fn after_exit_facts_are_typed_in_json() -> anyhow::Result<()> {
    let ws = joins_after_exit_workspace()?;
    for (case, not_kept, not_written) in [
        (
            "both",
            serde_json::json!(["pack", "disk full"]),
            serde_json::json!({"cause": "write_failed", "detail": ["quota exceeded"]}),
        ),
        (
            "unknown",
            serde_json::Value::Null,
            serde_json::json!({"cause": "unknown", "detail": ["quota exceeded"]}),
        ),
    ] {
        for driver in ["local", "seam"] {
            let addr = format!("//p:{case}_{driver}");
            let run = crate::run_json::run_json(
                &ws.engine,
                &heph::htmatcher::Matcher::Addr(parse_addr(&addr)?),
                &["--json"],
                None,
            )
            .await;
            assert!(run.res.is_err(), "{addr} must fail");
            let entry = run.entry(&addr);
            assert_eq!(entry["failure"]["not_kept"], not_kept, "{entry}");
            assert_eq!(
                entry["failure"]["fixes_not_written"], not_written,
                "{entry}"
            );
            let view =
                heph::commands::inspect::failure::inspect_view(&ws.engine, &parse_addr(&addr)?)?
                    .expect("a recorded failure");
            let json = serde_json::to_value(&view)?;
            assert_eq!(json["not_kept"], not_kept, "{json}");
            assert_eq!(json["fixes_not_written"], not_written, "{json}");
        }
    }
    Ok(())
}

/// A workspace with [`JoinsAfterExit`] in process (`local`) and behind the
/// stabby seam (`seam`), and a `both_*` and an `unknown_*` target on each.
fn joins_after_exit_workspace() -> anyhow::Result<htestkit::Workspace> {
    let joins = |name| JoinsAfterExit {
        bash: heph::pluginexec::Driver::new_bash().with_host_path(),
        name,
    };
    let seam = hplugin_stabby::load_stable::StableRemoteManagedDriver::new(
        hplugin_sdk::stabby::make_dyn_managed_driver(Arc::new(joins("seam"))),
        "seam",
    )?
    .with_plugin("seamplug");
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(joins("local")))
        .with_managed_driver(Box::new(seam))
        .build()?;
    // An `in_place` run that writes none of its outputs: nothing to write
    // back, so the fixes fact is the driver's alone. The `run` is for
    // `parse`; the driver's run spawns nothing.
    let mut build = String::new();
    for case in ["both", "unknown"] {
        for driver in ["local", "seam"] {
            build.push_str(&format!(
                r#"
target(
    name = "{case}_{driver}",
    driver = "{driver}",
    out = "gen.txt",
    codegen = "in_place",
    run = "exit 1",
)
"#
            ));
        }
    }
    ws.write_build_file("p", &build);
    Ok(ws)
}

/// A driver that parses as bash and whose run fails under its own
/// diagnostic, over frames whose text spans lines: a multi-line context
/// and an aggregate (`2 errors:\n  [0] …`).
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

/// Each cause is one line wherever the record is shown: one `- ` row each
/// in the box, in both modes, and on the streamed line, whatever lines its
/// frame's text spans.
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

/// R6-3: a BUILD file that fails outside starlark (a plugin function that
/// does not exist) is located at the file alone. The box's header names the
/// file, its message says the file did not evaluate, the error's own frame
/// is the cause, with its path relative to the workspace, and no `at` row
/// repeats the file the header names.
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
