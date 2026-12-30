//! What a person reads while a plugin's asset downloads: the dashboard's row,
//! the status line, the target's timeline and the CI log.

use hcore::events::{BuildEvent, BuildEventKind, DownloadOutcome};

use super::test_events::{T0, at, end, exec, fold, start};
use super::tests::ci_view_log;
use super::{BuildState, TuiProgressView};
use crate::tui::app::TUIAppView;
use crate::tui::dashboard::{LastLines, ListInputs, ListState, Tab, list_lines};

const MIB: u64 = 1 << 20;

fn begin(id: u64, plugin: &str, asset: &str) -> BuildEventKind {
    BuildEventKind::PluginAssetDownloadStart {
        id,
        plugin: plugin.into(),
        asset: asset.into(),
    }
}

fn got(id: u64, mib: u64, total_mib: Option<u64>) -> BuildEventKind {
    BuildEventKind::PluginAssetDownloadProgress {
        id,
        bytes: mib * MIB,
        total_bytes: total_mib.map(|n| n * MIB),
    }
}

fn retry(id: u64) -> BuildEventKind {
    BuildEventKind::PluginAssetDownloadRetry {
        id,
        attempt: 1,
        wait_ms: 1_000,
        reason: "HTTP 503".into(),
    }
}

fn finish(id: u64, outcome: DownloadOutcome) -> BuildEventKind {
    BuildEventKind::PluginAssetDownloadEnd {
        id,
        outcome,
        bytes: 40 * MIB,
        error: (outcome == DownloadOutcome::Failed).then(|| "HTTP 404".into()),
    }
}

fn wait(addr: &str, id: u64) -> BuildEventKind {
    BuildEventKind::PluginAssetWaitStart {
        addr: addr.into(),
        id,
    }
}

fn wait_end(addr: &str, id: u64) -> BuildEventKind {
    BuildEventKind::PluginAssetWaitEnd {
        addr: addr.into(),
        id,
    }
}

/// `kinds`, 100 ms apart.
fn events(kinds: Vec<BuildEventKind>) -> Vec<BuildEvent> {
    (0..)
        .step_by(100)
        .zip(kinds)
        .map(|(t, k)| at(t, k))
        .collect()
}

/// `//a:x` waits for `go sdk`, then `more`.
fn waiting(more: Vec<BuildEventKind>) -> Vec<BuildEvent> {
    let mut kinds = vec![start("//a:x"), begin(7, "go", "sdk"), wait("//a:x", 7)];
    kinds.extend(more);
    events(kinds)
}

/// `addr`'s row of the dashboard's list at `T0 + now`, `cols` wide.
fn row_at(s: &BuildState, addr: &str, now: u64, cols: u16) -> Option<String> {
    let inp = ListInputs {
        model: s.dashboard(),
        waits: s,
        lines: &LastLines::default(),
        now_ms: T0 + now,
    };
    let mut st = ListState::default();
    st.set_tab(Tab::Pending);
    list_lines(&inp, &mut st, cols, 20)
        .iter()
        .map(|l| l.to_string().trim().to_owned())
        .find(|l| l.contains(addr))
}

/// [`row_at`] 5s, 100 wide, one space between the columns.
fn row(events: &[BuildEvent], addr: &str) -> String {
    let row = row_at(&fold(events), addr, 5_200, 100).expect("a pending row");
    row.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The status line at `T0 + now`, `cols` wide.
fn status(events: &[BuildEvent], now: u64, cols: u16) -> String {
    let mut v = TuiProgressView::new("L");
    for e in events {
        v.apply(e);
    }
    let lines = v.render("⠋", T0 + now, cols, 24);
    lines.last().expect("the line").to_string()
}

/// [`status`] at 5.2s, 140 wide.
fn line(events: &[BuildEvent]) -> String {
    status(events, 5_200, 140)
}

fn assert_shows(line: &str, want: &str) {
    assert!(line.contains(want), "want {want:?} in {line:?}");
}

/// The waiting target's row and the status line say what is downloaded and how
/// far: with the size known, with it unknown, and while a retry waits.
#[test]
fn the_row_and_the_status_line_say_how_far_the_download_is() {
    let retry_text = "downloading go sdk: attempt 1 failed (HTTP 503), retrying";
    for (more, row_words, spot) in [
        (
            vec![got(7, 12, Some(40))],
            "downloading 5s 12.0/40.0 MiB of go sdk",
            "downloading 12.0/40.0 MiB of go sdk",
        ),
        (
            vec![got(7, 12, None)],
            "downloading 5s 12.0 MiB of go sdk",
            "downloading 12.0 MiB of go sdk",
        ),
        (
            vec![got(7, 12, Some(40)), retry(7)],
            "downloading 5s go sdk: attempt 1 failed (HTTP 503), retrying",
            retry_text,
        ),
        // The next try's first progress ends the wait.
        (
            vec![retry(7), got(7, 0, None)],
            "downloading 5s 0 B of go sdk",
            "downloading 0 B of go sdk",
        ),
    ] {
        let events = waiting(more);
        // The first row is the selected one.
        assert_eq!(row(&events, "//a:x"), format!("▸ ⧗ //a:x {row_words}"));
        assert_shows(&line(&events), &format!("⧗ //a:x {spot}"));
    }
}

/// Bytes under a megabyte keep their own unit beside the total's.
#[test]
fn bytes_in_another_unit_than_the_total_say_both() {
    let more = vec![BuildEventKind::PluginAssetDownloadProgress {
        id: 7,
        bytes: 512 << 10,
        total_bytes: Some(40 * MIB),
    }];
    assert_shows(
        &row(&waiting(more), "//a:x"),
        "512.0 KiB/40.0 MiB of go sdk",
    );
}

/// A download of less than a second is not worth the status line; the row says
/// it at once.
#[test]
fn a_short_download_does_not_take_the_status_line() {
    let events = waiting(vec![got(7, 12, Some(40))]);
    let short = status(&events, 900, 140);
    assert!(!short.contains("downloading"), "{short}");
    assert!(row_at(&fold(&events), "//a:x", 900, 100).is_some_and(|r| r.contains("downloading")));
}

/// Two targets on one download: both rows say so, and one that stops waiting
/// leaves the other's alone.
#[test]
fn two_targets_on_one_download() {
    let mut kinds = vec![
        start("//a:x"),
        start("//a:y"),
        begin(7, "go", "sdk"),
        wait("//a:x", 7),
        wait("//a:y", 7),
        got(7, 12, Some(40)),
    ];
    let both = events(kinds.clone());
    for addr in ["//a:x", "//a:y"] {
        assert_shows(&row(&both, addr), "downloading");
        assert_shows(&row(&both, addr), "12.0/40.0 MiB of go sdk");
    }
    assert_shows(&line(&both), "⧗ //a:x downloading");

    kinds.push(wait_end("//a:x", 7));
    let one = events(kinds.clone());
    assert!(!row(&one, "//a:x").contains("downloading"));
    assert_shows(&row(&one, "//a:y"), "12.0/40.0 MiB of go sdk");
    assert_shows(&line(&one), "⧗ //a:y downloading");

    kinds.push(finish(7, DownloadOutcome::Done));
    let none = events(kinds);
    assert!(!row(&none, "//a:y").contains("downloading"));
    assert!(!line(&none).contains("downloading"));
}

/// One target on two downloads: the row says the first one and counts the
/// other, and it waits until both ended.
#[test]
fn one_target_on_two_downloads() {
    let mut events = waiting(vec![
        begin(8, "py", "wheels"),
        wait("//a:x", 8),
        got(7, 12, Some(40)),
    ]);
    assert_shows(&row(&events, "//a:x"), "12.0/40.0 MiB of go sdk (+1 more)");
    events.push(at(600, retry(7)));
    assert_shows(
        &row(&events, "//a:x"),
        "go sdk (+1 more): attempt 1 failed (HTTP 503), retrying",
    );
    events.push(at(700, finish(7, DownloadOutcome::Done)));
    events.push(at(800, got(8, 3, None)));
    assert_shows(&row(&events, "//a:x"), "3.0 MiB of py wheels");
    assert!(!row(&events, "//a:x").contains("more"));
    assert_shows(&line(&events), "⧗ //a:x downloading 3.0 MiB of py wheels");
    events.push(at(900, finish(8, DownloadOutcome::Done)));
    assert!(!row(&events, "//a:x").contains("downloading"));
}

/// The download's end and the wait's come in either order, and with any
/// outcome: the target no longer waits, its bar ends at the first of them, and
/// nothing is held.
#[test]
fn whichever_end_comes_first_ends_the_wait() {
    use DownloadOutcome::{Cancelled, Done, Failed, Unknown};
    for outcome in [Done, Failed, Cancelled, Unknown] {
        for download_first in [true, false] {
            let mut ends = [finish(7, outcome), wait_end("//a:x", 7)];
            if !download_first {
                ends.reverse();
            }
            let case = format!("{outcome:?}, download first: {download_first}");
            let [first, second] = ends;
            let mut events = waiting(vec![got(7, 12, Some(40)), first]);
            let bar = |events: &[BuildEvent]| -> Vec<(&'static str, u64, bool)> {
                let s = fold(events);
                let m = s.dashboard();
                // 0 is the one target.
                m.phases(0, T0 + 5_200)
                    .iter()
                    .map(|p| (p.label, p.ms, p.open))
                    .collect()
            };
            assert!(!row(&events, "//a:x").contains("downloading"), "{case}");
            assert_eq!(bar(&events), [("asset wait", 200, false)], "{case}");
            events.push(at(900, second));
            assert!(!row(&events, "//a:x").contains("downloading"), "{case}");
            assert!(!line(&events).contains("downloading"), "{case}");
            assert_eq!(bar(&events), [("asset wait", 200, false)], "{case}");
            assert!(fold(&events).dashboard().downloads().is_empty(), "{case}");
            // The target runs on as any other.
            events.push(at(1_000, exec("//a:x")));
            let s = fold(&events);
            assert_eq!(row_at(&s, "//a:x", 5_200, 100), None, "{case}");
            events.push(at(2_000, end("//a:x", None, None)));
            assert!(!line(&events).contains("//a:x"), "{case}");
        }
    }
}

/// A download that no target waits for has no row: the status line names it,
/// also while a target runs, and lets go of it at its end.
#[test]
fn a_download_nobody_waits_for_takes_the_status_line() {
    let mut events = events(vec![
        start("//a:x"),
        exec("//a:x"),
        begin(7, "go", "sdk"),
        got(7, 12, Some(40)),
    ]);
    assert_shows(&line(&events), "⧗ go sdk downloading 12.0/40.0 MiB");
    events.push(at(500, retry(7)));
    assert_shows(
        &line(&events),
        "⧗ go sdk downloading: attempt 1 failed (HTTP 503), retrying",
    );
    events.push(at(600, finish(7, DownloadOutcome::Done)));
    assert!(!line(&events).contains("go sdk"), "{}", line(&events));
    assert!(fold(&events).dashboard().downloads().is_empty());
}

/// Long names are cut before the bytes are, in the row and on the status line,
/// with and without a waiting target. A control byte in a name is dropped.
#[test]
fn long_names_leave_the_bytes_visible() {
    let plugin = "a_plugin_with_a_rather_long_name\u{1b}[31m";
    let asset = "toolchain-for-aarch64-unknown-linux-gnu-with-everything";
    let addr = "//some/package:a_target";
    let kinds = |waits: bool| {
        let mut kinds = vec![start(addr), begin(7, plugin, asset)];
        if waits {
            kinds.push(wait(addr, 7));
        }
        kinds.push(got(7, 120, Some(400)));
        events(kinds)
    };
    let bytes = "120.0/400.0 MiB";
    let s = fold(&kinds(true));
    for cols in [80, 100, 120] {
        let row = row_at(&s, ":a_target", 5_200, cols).expect("a row");
        assert_shows(&row, bytes);
        assert!(row.chars().count() <= usize::from(cols), "{row}");
    }
    for cols in [100, 120, 200] {
        for waits in [true, false] {
            let line = status(&kinds(waits), 5_200, cols);
            assert_shows(&line, bytes);
            assert!(line.chars().count() <= usize::from(cols), "{line}");
            assert!(!line.contains('\u{1b}'), "{line:?}");
        }
    }
}

/// The CI log says that a try of a download failed, and nothing of its start
/// or its progress.
#[test]
fn the_ci_log_says_only_the_retries_of_a_download() {
    let mut kinds = vec![start("//a:x"), begin(7, "go", "sdk"), wait("//a:x", 7)];
    kinds.extend((0..40).map(|n| got(7, n, Some(40))));
    kinds.push(retry(7));
    kinds.extend((0..=40).map(|n| got(7, n, Some(40))));
    kinds.push(finish(7, DownloadOutcome::Done));
    kinds.push(wait_end("//a:x", 7));
    let log = ci_view_log(&events(kinds));
    assert_eq!(
        log.trim(),
        "WARN downloading go sdk: attempt 1 failed (HTTP 503), retrying in 1s"
    );
}

/// A failed download has a line of its own only when no target waited for it:
/// a waiting target's failure says the whole error. A cancelled one has none.
#[test]
fn the_ci_log_says_a_failure_no_target_reports() {
    use DownloadOutcome::{Cancelled, Failed};
    let log = |waits: bool, outcome| {
        let mut kinds = vec![start("//a:x"), begin(7, "go", "sdk")];
        if waits {
            // It stopped waiting before the download's end.
            kinds.extend([wait("//a:x", 7), wait_end("//a:x", 7)]);
        }
        kinds.push(finish(7, outcome));
        ci_view_log(&events(kinds))
    };
    let failed = "WARN downloading go sdk failed: HTTP 404";
    assert_shows(&log(false, Failed), failed);
    for (waits, outcome) in [(true, Failed), (true, Cancelled), (false, Cancelled)] {
        assert_eq!(log(waits, outcome).trim(), "");
    }
}

/// A target that runs and waits at once is not counted as running unblocked,
/// and one that waits for two downloads is listed as waiting once.
#[test]
fn the_snapshot_lists_a_waiting_target_once() {
    let mut s = fold(&waiting(vec![
        exec("//a:x"),
        begin(8, "py", "wheels"),
        wait("//a:x", 8),
    ]));
    let snap = s.snapshot();
    assert_eq!(snap.waiting, ["//a:x"]);
    assert_eq!(snap.counts.running_unblocked, Some(0));
    let assets: Vec<&str> = snap
        .download_waits
        .iter()
        .map(|w| w.asset.as_str())
        .collect();
    assert_eq!(assets, ["sdk", "wheels"]);
    assert_eq!(s.snapshot_capped(1).download_waits.len(), 1);
    s.apply(&at(900, finish(7, DownloadOutcome::Done)));
    s.apply(&at(900, finish(8, DownloadOutcome::Done)));
    let snap = s.snapshot();
    assert!(snap.waiting.is_empty() && snap.download_waits.is_empty());
    assert_eq!(snap.counts.running_unblocked, Some(1));
}
