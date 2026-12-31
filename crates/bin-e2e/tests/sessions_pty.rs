//! `heph session` on a real terminal: what only a PTY can show.
//!
//! `attach` runs the interactive TUI on another process's recording. Only a
//! terminal shows its drawing, its `q` and its terminal restore. A run also
//! pauses its TUI for a target that holds the terminal, and must keep recording
//! meanwhile. Only a run on a terminal does that.
//!
//! Every screen assertion reads `vt100` cells (`common::pty`).

mod common;

use common::pty::{Ended, Pty};
use common::session::{Bg, SHORT, list_entry, recorded, sessions_dir};
use common::{Dist, Workspace};
use std::time::{Duration, Instant};

/// Long enough for a release binary on a shared CI runner.
const DEADLINE: Duration = Duration::from_secs(120);

/// `slow` keeps a session live long enough to attach and detach; `hold` is a
/// single named target, so it gets the terminal and the TUI pauses for it.
const BUILD: &str = r#"
target(name = "slow", driver = "bash", run = "sleep 15", cache = False)
target(name = "hold", driver = "bash", run = 'echo hold-""started; sleep 6; echo hold-""done', cache = False)
"#;

fn workspace() -> Workspace {
    let ws = Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", BUILD).expect("write BUILD");
    ws
}

/// `attach` draws the session's progress view, `q` detaches with 0 and hands
/// the terminal back, and the session runs on.
#[test]
fn attach_renders_and_detaches() {
    let dist = Dist::locate();
    let ws = workspace();
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:slow"]);
    run.wait_executing("//pkg:slow");

    let home = ws.home().to_string_lossy().into_owned();
    // A shell holds the terminal around attach, so its settings can be read
    // after attach exits.
    let script = format!(
        r#"
echo "before-""attach"; read -r _
"$HEPH" session attach {}
echo "after-attach=$?="; read -r _
"#,
        run.id
    );
    let mut pty = Pty::script(&dist, ws.root(), &script, &[("HOME", &home)]);
    pty.wait_for("before-attach", SHORT);
    let before = pty.termios();
    assert!(before.is_cooked(), "{before:?}");
    pty.send(b"\n");
    pty.wait_for("//pkg:slow", SHORT);
    assert!(
        pty.dsr_queries() > 0,
        "the interactive TUI never engaged\n{}",
        pty.screen()
    );
    pty.send(b"q");
    pty.wait_for("after-attach=", SHORT);
    assert_eq!(pty.number_after("after-attach="), 0, "{}", pty.seen());
    assert_eq!(pty.termios(), before, "attach left the terminal changed");
    assert!(pty.cursor_visible(), "cursor left hidden\n{}", pty.screen());
    pty.send(b"\n");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(0), "{}", pty.seen());

    let entry = list_entry(&ws, &dist, &run.id);
    assert_eq!(
        entry["state"], "running",
        "detach ended the session: {entry}"
    );
    assert!(run.wait().success(), "{}", run.stderr());
}

/// The dashboard's hint row starts with this text. The one-line status never
/// shows it.
const DASHBOARD_HINT: &str = "↑/↓ select";

fn on_dashboard(s: &vt100::Screen) -> bool {
    s.alternate_screen() && common::pty::screen_rows(s).any(|r| r.contains(DASHBOARD_HINT))
}

/// `//pkg:gated` runs until `open` exists; `//pkg:fails` until `fail` does,
/// then fails.
fn gated_workspace() -> (Workspace, std::path::PathBuf, std::path::PathBuf) {
    let ws = Workspace::new().expect("workspace");
    let open = ws.root().join("gate-open");
    let fail = ws.root().join("gate-fail");
    let wait =
        |gate: &std::path::Path| format!("while [ ! -e {} ]; do sleep 0.1; done", gate.display());
    ws.write(
        "pkg/BUILD",
        &format!(
            concat!(
                "target(name = \"gated\", driver = \"bash\", cache = False, run = [\"{}\"])\n",
                "target(name = \"fails\", driver = \"bash\", cache = False, run = [\"{}\", \"exit 3\"])\n",
            ),
            wait(&open),
            wait(&fail),
        ),
    )
    .expect("write BUILD");
    (ws, open, fail)
}

/// Wait until the next attach in `pty` has started the interactive TUI. By then
/// `pty` has seen more cursor queries than `before`, the count from before the
/// attach.
fn wait_engaged(pty: &Pty, before: usize) {
    common::wait_until("the attached TUI to engage", SHORT, || {
        pty.dsr_queries() > before
    });
}

/// `attach` opens on the dashboard with no key pressed, and never stops the
/// build. `q` on the dashboard detaches with 0, and so does one ctrl-c. The
/// viewer owns no build, so it does not ask for the second ctrl-c that
/// `tui_pty::ctrl_c_twice_on_full_screens` tests. The run continues and succeeds.
///
/// When a failing build ends while the dashboard is open, the viewer stays open
/// with a notice that the session failed. `q` then exits with the build's code.
/// An `attach` to that session after its end does the same, and Esc does not
/// leave the dashboard for the one-line status.
#[test]
fn attach_detaches_without_stopping() {
    let dist = Dist::locate();
    let (ws, open, fail) = gated_workspace();
    let home = ws.home().to_string_lossy().into_owned();
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:gated"]);
    run.wait_executing("//pkg:gated");

    let script = format!(
        r#"
echo "before-""attach"; read -r _
"$HEPH" session attach {id}
echo "after-q=$?="; read -r _
"$HEPH" session attach {id}
echo "after-ctrl-c=$?="; read -r _
"#,
        id = run.id
    );
    let mut pty = Pty::script(&dist, ws.root(), &script, &[("HOME", &home)]);
    pty.wait_for("before-attach", SHORT);
    pty.send(b"\n");
    wait_engaged(&pty, 0);
    pty.wait_for("//pkg:gated", SHORT);
    pty.wait_screen("the attached dashboard", SHORT, on_dashboard);
    pty.send(b"q");
    pty.wait_for("after-q=", SHORT);
    assert_eq!(pty.number_after("after-q="), 0, "{}", pty.seen());
    assert!(
        !pty.alternate_screen(),
        "q left the dashboard up\n{}",
        pty.screen()
    );

    let queries = pty.dsr_queries();
    pty.send(b"\n");
    wait_engaged(&pty, queries);
    pty.wait_screen("the attached dashboard", SHORT, on_dashboard);
    pty.send(b"\x03");
    pty.wait_for("after-ctrl-c=", SHORT);
    assert_eq!(pty.number_after("after-ctrl-c="), 0, "{}", pty.seen());
    pty.send(b"\n");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(0), "{}", pty.seen());

    let entry = list_entry(&ws, &dist, &run.id);
    assert_eq!(
        entry["state"], "running",
        "a detach stopped the build: {entry}"
    );
    std::fs::write(&open, b"").expect("open the gate");
    assert!(run.wait().success(), "{}", run.stderr());

    // The first attach is on the dashboard when the failing build ends. The
    // second one starts after the session has ended. Both show how the session
    // ended, and wait for `q`.
    let mut run = Bg::spawn(&ws, &dist, &["run", "//pkg:fails"]);
    run.wait_executing("//pkg:fails");
    let script = format!(
        r#"
echo "before-""attach"; read -r _
"$HEPH" session attach {id}
echo "after-end=$?="; read -r _
"$HEPH" session attach {id}
echo "after-over=$?="; read -r _
"#,
        id = run.id
    );
    let failed = format!("✗ session {} failed", run.id);
    let mut pty = Pty::script(&dist, ws.root(), &script, &[("HOME", &home)]);
    pty.wait_for("before-attach", SHORT);
    let before = pty.termios();
    pty.send(b"\n");
    wait_engaged(&pty, 0);
    pty.wait_for("//pkg:fails", SHORT);
    pty.wait_screen("the attached dashboard", SHORT, on_dashboard);
    std::fs::write(&fail, b"").expect("open the failing gate");
    let status = run.wait();
    let code = status.code().expect("the run exited with a code");
    assert_ne!(code, 0, "the failing build succeeded\n{}", run.stderr());
    pty.wait_screen("the ended notice on the dashboard", SHORT, |s| {
        s.alternate_screen()
            && common::pty::screen_rows(s).any(|r| r.contains(&failed) && r.contains("q quit"))
    });
    // The notice stays: it is not only the last frame before an exit.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        !pty.seen().contains("after-end="),
        "attach exited at the session's end\n{}",
        pty.seen()
    );
    assert!(
        pty.alternate_screen(),
        "the dashboard went\n{}",
        pty.screen()
    );
    pty.send(b"q");
    pty.wait_for("after-end=", SHORT);
    assert_eq!(pty.number_after("after-end="), code, "{}", pty.seen());
    assert!(
        !pty.alternate_screen(),
        "the dashboard was left up\n{}",
        pty.screen()
    );
    assert_eq!(pty.termios(), before, "attach left the terminal changed");
    assert!(pty.cursor_visible(), "cursor left hidden\n{}", pty.screen());

    let queries = pty.dsr_queries();
    pty.send(b"\n");
    wait_engaged(&pty, queries);
    pty.wait_screen("the ended notice on the dashboard", SHORT, |s| {
        s.alternate_screen()
            && common::pty::screen_rows(s).any(|r| r.contains(&failed) && r.contains("q quit"))
    });
    // An ended session has no one-line status, so Esc stays on the dashboard.
    pty.send(b"\x1b");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        pty.alternate_screen() && pty.rows().iter().any(|r| r.contains(&failed)),
        "Esc left the dashboard of an ended session\n{}",
        pty.screen()
    );
    assert!(
        !pty.seen().contains("after-over="),
        "attach to an ended session exited on its own\n{}",
        pty.seen()
    );
    pty.send(b"q");
    pty.wait_for("after-over=", SHORT);
    assert_eq!(pty.number_after("after-over="), code, "{}", pty.seen());
    assert_eq!(pty.termios(), before, "attach left the terminal changed");
    assert!(pty.cursor_visible(), "cursor left hidden\n{}", pty.screen());
    pty.send(b"\n");
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(0), "{}", pty.seen());
}

/// While a target holds the terminal the TUI is paused, and the run still
/// records: the target's `ExecuteStart` reaches `events.ndjson` while it runs.
///
/// A single target sends nothing between its pause and its resume, so this test
/// sees only what was queued when the pause began. No test here covers a run that
/// builds other targets while it is paused.
#[test]
fn records_while_paused() {
    let dist = Dist::locate();
    let ws = workspace();
    let home = ws.home().to_string_lossy().into_owned();
    let mut pty = Pty::spawn(&dist, ws.root(), &["run", "//pkg:hold"], &[("HOME", &home)]);
    // The target prints this on the terminal, so the TUI is paused.
    pty.wait_for("hold-started", DEADLINE);

    let dirs: Vec<_> = std::fs::read_dir(sessions_dir(ws.home()))
        .expect("a sessions dir")
        .map(|e| e.expect("entry").path())
        .collect();
    let [dir] = dirs.as_slice() else {
        panic!("one session expected: {dirs:?}")
    };
    let started = Instant::now();
    while !recorded(dir, "ExecuteStart", "//pkg:hold") {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "nothing recorded while paused"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !pty.seen().contains("hold-done"),
        "the target finished before the check: it proves nothing\n{}",
        pty.seen()
    );
    assert_eq!(pty.wait_exit(DEADLINE), Ended::Code(0), "{}", pty.seen());
}
