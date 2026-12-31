//! The interactive TUI, driven through a real PTY.
//!
//! The interactive renderer engages only when stderr is a terminal. A linked
//! test has no controlling terminal, so it always takes the CI line backend and
//! never executes this code. These tests check what only a terminal can show:
//! the TUI builds its viewport, renders the run to actual cells, and hands the
//! terminal back on exit.
//!
//! The line is a ratatui *inline* viewport: it draws in place below the prompt
//! and clears itself on exit. Its signals are a cursor-position query, which the
//! terminal must answer, and the pair of sequences that hide and show the
//! cursor. The dashboard (`tab`) is a full screen on the alternate screen. The
//! tests from [`Step`] on drive it as a person would: wait for a screen, type,
//! resize, and read the vt100 cells left behind.
//!
//! The most important check is that the terminal is restored. A TUI that exits
//! with the cursor hidden and the viewport painted breaks the user's shell, and
//! every test without a PTY still passes.

mod common;

// `DSR_CURSOR` is the cursor-position query. Only the interactive backend
// issues one, so it shows that the TUI engaged. The harness answers every
// query: see `common::take_dsr_queries`.
use common::{DSR_CURSOR, Dist};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// CSI ?25l / ?25h — hide and show the cursor, around the TUI's lifetime.
const CURSOR_HIDE: &[u8] = b"\x1b[?25l";
const CURSOR_SHOW: &[u8] = b"\x1b[?25h";

/// How long a test waits. A test spawns a release binary that builds a target on
/// a shared CI runner, so the limit is long enough for a slow runner, and short
/// enough that a hang fails the job.
const DEADLINE: Duration = Duration::from_secs(180);

/// The sleep is in a *dependency*, not in the target the command names.
///
/// A run that names one target hands that target the terminal, and **pauses the
/// TUI for as long as the target runs**. With the sleep in the named target, the
/// TUI is on screen only during discovery, BUILD evaluation and hashing. A fast
/// runner finishes those before the first 80 ms frame tick, so the run draws no
/// frame and the test fails.
///
/// A dependency never inherits the terminal (`ResultOptions::default()`). While
/// `//pkg:slow` runs, the TUI stays up and draws frames for a full second.
const BUILD: &str = concat!(
    "target(name = \"slow\", driver = \"bash\", run = \"sleep 1\", cache = False)\n",
    "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False,",
    " deps = {\"slow\": [\"//pkg:slow\"]})\n",
);

#[test]
fn tui_renders_the_run_and_restores_the_terminal() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", BUILD).expect("write BUILD");

    let session = run_in_pty(&dist, ws.root(), &["run", "//pkg:ok"]);

    assert!(
        session.status_success,
        "run failed under a tty\n{}",
        session.report()
    );
    assert!(
        contains(&session.raw, DSR_CURSOR),
        "interactive TUI never engaged with a tty attached\n{}",
        session.report()
    );
    // Check the vt100-rendered screens, not the raw bytes: only they show that
    // the viewport put the run into actual cells. The line is up for as long as
    // the dependency runs, so some read ends on a frame that has it.
    // The done count is the one segment of the line that is up for the whole
    // run. The label shows only while the matcher streams.
    assert!(
        session.rendered.contains("/ 1 done"),
        "the line never appeared in the rendered output\n{}",
        session.report()
    );

    // The last thing the TUI does with the cursor is show it again. After a
    // crash or a missing teardown the cursor stays hidden, and the user types
    // at an invisible prompt.
    let hid = last_index(&session.raw, CURSOR_HIDE);
    let shown = last_index(&session.raw, CURSOR_SHOW);
    assert!(
        hid.is_some(),
        "TUI never hid the cursor\n{}",
        session.report()
    );
    assert!(
        shown > hid,
        "exited with the cursor still hidden\n{}",
        session.report()
    );
}

/// `--json-out` sends the document to a file and leaves the terminal as it is
/// without it: the TUI engages, draws the line, hands the cursor back, and the
/// file holds the run's records. `--json` turns the TUI off (stdout is the
/// document's), so only a terminal can tell the two flags apart.
#[test]
fn json_out_keeps_the_tui_and_fills_the_file() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", BUILD).expect("write BUILD");
    let doc = ws.home().join("doc.json");
    let doc_s = doc.to_str().expect("utf-8 path");

    let session = run_in_pty(&dist, ws.root(), &["run", "//pkg:ok", "--json-out", doc_s]);

    assert!(session.status_success, "{}", session.report());
    assert!(
        contains(&session.raw, DSR_CURSOR),
        "--json-out turned the TUI off\n{}",
        session.report()
    );
    assert!(
        session.rendered.contains("/ 1 done"),
        "the line never appeared under --json-out\n{}",
        session.report()
    );
    assert!(
        !contains(&session.raw, b"\"outcome\""),
        "the document reached the terminal\n{}",
        session.report()
    );
    assert_cursor_restored(&session);

    let text = std::fs::read_to_string(&doc).expect("read the --json-out file");
    let v: serde_json::Value =
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{e}: {text:?}"));
    let addrs: Vec<&str> = v
        .as_array()
        .unwrap_or_else(|| panic!("not a list: {text}"))
        .iter()
        .filter_map(|r| r["addr"].as_str())
        .collect();
    assert_eq!(addrs, ["//pkg:ok"], "{text}");
}

/// `heph auth status` probes credentials, and a probe under a `runner` builds
/// that runner. So it runs under the same TUI as `run`. Under a terminal that
/// TUI must engage and must hand the cursor back. It must not hide the table,
/// which is printed to the terminal in a pause after the probes.
#[test]
fn auth_status_prints_its_table_and_restores_the_terminal() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"target(name = "ok", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf 'v'"])],
       present = {"env": {"OK": "${value}"}})"#,
    )
    .expect("write BUILD");

    let session = run_in_pty(&dist, ws.root(), &["auth", "status", "//auth/..."]);

    assert!(session.status_success, "{}", session.report());
    assert!(
        contains(&session.raw, DSR_CURSOR),
        "auth status never engaged the TUI with a tty attached\n{}",
        session.report()
    );
    assert!(
        session.rendered.contains("//auth:ok") && session.rendered.contains("exec(sh)"),
        "the status table never reached the terminal\n{}",
        session.report()
    );
    assert_cursor_restored(&session);
}

/// `heph auth login` hands the terminal to each vendor sign-in command and takes
/// it back afterwards. With two stale credentials the TUI goes down, comes back
/// up between them, and goes down again. A resume can hang when it rebuilds the
/// crossterm `EventStream`, and then the child here never exits.
#[test]
fn auth_login_lends_the_terminal_to_each_sign_in_and_restores_it() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "auth/BUILD",
        r#"
target(name = "a", driver = "auth.credential",
       sources = [heph.auth.exec(["heph-e2e-no-such-tool"],
                                 login = [["sh", "-c", "echo e2e-login-a"]])],
       present = {"env": {"A": "${value}"}})
target(name = "b", driver = "auth.credential",
       sources = [heph.auth.exec(["heph-e2e-no-such-tool"],
                                 login = [["sh", "-c", "echo e2e-login-b"]])],
       present = {"env": {"B": "${value}"}})
"#,
    )
    .expect("write BUILD");

    let session = run_in_pty(&dist, ws.root(), &["auth", "login"]);

    assert!(session.status_success, "{}", session.report());
    assert!(
        contains(&session.raw, DSR_CURSOR),
        "auth login never engaged the TUI with a tty attached\n{}",
        session.report()
    );
    for marker in ["e2e-login-a", "e2e-login-b"] {
        assert!(
            session.rendered.contains(marker),
            "the sign-in command's output ({marker}) never reached the terminal\n{}",
            session.report()
        );
    }
    assert_cursor_restored(&session);
}

/// The last thing the TUI does with the cursor is show it again. After a crash
/// or a missing teardown the cursor stays hidden.
fn assert_cursor_restored(session: &Session) {
    let hid = last_index(&session.raw, CURSOR_HIDE);
    let shown = last_index(&session.raw, CURSOR_SHOW);
    assert!(
        hid.is_some(),
        "TUI never hid the cursor\n{}",
        session.report()
    );
    assert!(
        shown > hid,
        "exited with the cursor still hidden\n{}",
        session.report()
    );
}

/// A run prints its results in a last pause, and nothing is drawn after it, so
/// the resume that follows must not rebuild the viewport. A rebuild sends a
/// cursor query, and the run is over before a slow terminal (a remote machine)
/// answers it. The user's shell then receives the reply as `^[[35;1R`. On any
/// terminal, the exit waits one round trip for a viewport nobody sees.
#[test]
fn no_cursor_query_after_the_results_are_printed() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"out\", driver = \"bash\", run = \"echo e2e-final-output > out.txt\", \
         out = \"out.txt\", cache = False)\n",
    )
    .expect("write BUILD");

    let session = run_in_pty(&dist, ws.root(), &["run", "--cat-out", "//pkg:out"]);

    assert!(
        session.status_success,
        "run failed under a tty\n{}",
        session.report()
    );
    let printed = last_index(&session.raw, b"e2e-final-output")
        .unwrap_or_else(|| panic!("--cat-out never printed the output\n{}", session.report()));
    assert!(
        contains(&session.raw, DSR_CURSOR),
        "interactive TUI never engaged with a tty attached\n{}",
        session.report()
    );
    let after = session.raw.get(printed..).unwrap_or_default();
    assert!(
        !contains(after, DSR_CURSOR),
        "queried the cursor after printing the results\n{}",
        session.report()
    );
}

/// With `--no-tui` the interactive renderer must stay off even though stderr
/// *is* a terminal. Users need the flag when they pipe through a tool that
/// allocates a tty. Without a terminal the flag changes nothing, so only a PTY
/// test can check it.
#[test]
fn no_tui_flag_wins_over_an_attached_terminal() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        "target(name = \"ok\", driver = \"bash\", run = \"echo e2e-ok\", cache = False)\n",
    )
    .expect("write BUILD");

    let session = run_in_pty(&dist, ws.root(), &["run", "--no-tui", "//pkg:ok"]);

    assert!(session.status_success, "{}", session.report());
    assert!(
        !contains(&session.raw, DSR_CURSOR),
        "--no-tui still built the inline viewport\n{}",
        session.report()
    );
    assert!(
        !contains(&session.raw, CURSOR_HIDE),
        "--no-tui still took the cursor\n{}",
        session.report()
    );
}

/// With stdout piped into a reader, the interactive renderer must stay off even
/// though stderr is a terminal. The reader prints to that same terminal. If the
/// TUI holds it in raw mode, each match of `heph q //p | grep x` starts at the
/// column where the last one ended, mixed with the TUI's redraws. The matches
/// must still come through, and stderr falls back to the line backend.
#[test]
fn stdout_into_a_pipe_keeps_the_tui_off() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", BUILD).expect("write BUILD");

    let session = run_in_pty_piped(&dist, ws.root(), &["q", "all", "//pkg"]);

    assert!(session.status_success, "{}", session.report());
    assert!(
        !contains(&session.raw, DSR_CURSOR),
        "a piped stdout still built the inline viewport\n{}",
        session.report()
    );
    assert!(
        !contains(&session.raw, CURSOR_HIDE),
        "a piped stdout still took the cursor\n{}",
        session.report()
    );
    // In cooked mode the reader's newlines come back as CRLF, so each address
    // starts at the first column.
    assert!(
        contains(&session.raw, b"//pkg:ok\r\n") && contains(&session.raw, b"//pkg:slow\r\n"),
        "the matches did not reach the terminal as whole lines\n{}",
        session.report()
    );
}

/// The named target prints a line, then sleeps far longer than the test waits. So
/// if the run ends, the Ctrl-C ended it. With `cache = False` a second run is
/// not a cache hit.
const SLEEPS_FOREVER: &str = concat!(
    "target(name = \"slow\", driver = \"bash\", cache = False,",
    " run = [\"echo e2e-running\", \"sleep 600\"])\n",
);

/// Ctrl-C must cancel a run whose *named* target holds the terminal.
///
/// A run that names a single target hands it the terminal, which pauses the TUI
/// for as long as the target runs. The TUI's key handler cannot see the press
/// then, because a pause drops the event stream. The only signal is the SIGINT
/// that the kernel sends from the cooked-mode terminal. If the pause suppresses
/// it, neither Ctrl-C nor the abort on a second press does anything. Only a
/// pause that hands over the *keyboard* (`--shell`, `PauseFor::Input`)
/// suppresses it, and `shell_pty.rs` tests that.
///
/// The test needs a PTY for two reasons. The interactive backend engages only
/// on a tty, and a Ctrl-C is a SIGINT only when it comes from a controlling
/// terminal with a foreground process group.
#[test]
fn ctrl_c_cancels_a_run_whose_target_holds_the_terminal() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", SLEEPS_FOREVER).expect("write BUILD");

    // 90s is long enough for a release binary to reach the target on a cold,
    // busy runner. It is short enough that an ignored Ctrl-C fails the test
    // before the 600s sleep ends.
    let session = run_in_pty_typing(
        &dist,
        ws.root(),
        &["run", "//pkg:slow"],
        Some(Interact {
            marker: "e2e-running".to_string(),
            send: vec![0x03],
        }),
        Duration::from_secs(90),
    );

    // Without this the test passes on a run that dies before it executes the
    // target, when no Ctrl-C was sent.
    assert!(
        session.sent_input,
        "the target never reached its sleep, so no ctrl-c was ever sent\n{}",
        session.report()
    );
    assert!(
        !session.status_success,
        "a cancelled run reported success\n{}",
        session.report()
    );

    // A cancelled run must restore the terminal too: the TUI resumes from the
    // pause before it exits, and must still show the cursor again.
    let hid = last_index(&session.raw, CURSOR_HIDE);
    let shown = last_index(&session.raw, CURSOR_SHOW);
    assert!(
        hid.is_some(),
        "TUI never hid the cursor\n{}",
        session.report()
    );
    assert!(
        shown > hid,
        "cancelled run exited with the cursor still hidden\n{}",
        session.report()
    );
}

/// What a test does at the terminal, one step at a time.
enum Step<'a> {
    /// Block until the screen as it is now passes the check, named for the
    /// failure message.
    Until(&'a str, fn(&vt100::Screen) -> bool),
    /// Type these bytes.
    Keys(&'a [u8]),
    /// Resize the window, as a terminal emulator does.
    Resize(u16, u16),
    /// Let a few frame ticks pass after a resize. Otherwise a check can pass on
    /// the old screen, before the TUI has drawn the new one.
    Settle,
    /// Open the gate the build's dependency waits on: the build may finish.
    OpenGate,
    /// Block until the gate's target runs and ignores a stop. Before that, a
    /// stop kills it (or it never spawns) and the run ends at once.
    GateHeld,
    /// Keep the rows on screen now, under this name.
    Snapshot(&'a str),
    /// Anything else the test does between two steps.
    Do(&'a (dyn Fn() + Sync)),
}

const TAB: &[u8] = b"\t";
const ESC: &[u8] = b"\x1b";
const CTRL_C: &[u8] = b"\x03";
/// The dashboard's hint row starts with this, live or finished, at any width
/// these tests use; nothing on the line says it.
const DASHBOARD_HINT: &str = "↑/↓ select";
/// The hint row once the run has finished under the dashboard.
const FINISHED_HINT: &str = "q or esc leave";
/// What the named target prints, on the main screen, while the TUI is paused
/// for it.
const TARGET_OUT: &str = "tty-target-out";

/// A build that waits for the test.
///
/// - `//pkg:gate` loops until its file exists. It ignores the INT and TERM that a
///   stop sends, so the hard abort has something to abort. It creates
///   [`gate_held`] once it ignores them.
/// - `//pkg:ok`, the named target, holds the terminal for a second. So every run
///   here also pauses the TUI for a target and resumes it.
/// - `//pkg:bad` fails once the gate is open.
fn gated_build(gate: &std::path::Path) -> String {
    format!(
        concat!(
            "target(name = \"gate\", driver = \"bash\", cache = False,",
            " run = [\"trap '' INT TERM\", \": > {held}\",",
            " \"while [ ! -e {gate} ]; do sleep 0.1; done\"])\n",
            "target(name = \"ok\", driver = \"bash\", cache = False,",
            " run = [\"echo {out}\", \"sleep 1\"], deps = {{\"gate\": [\"//pkg:gate\"]}})\n",
            "target(name = \"bad\", driver = \"bash\", cache = False,",
            " run = [\"exit 3\"], deps = {{\"gate\": [\"//pkg:gate\"]}})\n",
        ),
        gate = gate.display(),
        held = gate_held(gate).display(),
        out = TARGET_OUT,
    )
}

/// The file `//pkg:gate` creates once it ignores INT and TERM, beside `gate`.
fn gate_held(gate: &std::path::Path) -> std::path::PathBuf {
    gate.with_file_name("gate-held")
}

/// A terminal with a gated build in it.
struct Gated {
    pty: common::pty::Pty,
    gate: std::path::PathBuf,
    ws: common::Workspace,
}

impl Gated {
    /// `prelude` runs in the shell first (output above the line), then
    /// `heph run //pkg:ok` replaces it.
    fn start(prelude: &str, env: &[(&str, &str)]) -> Self {
        Self::start_run(prelude, env, "//pkg:ok")
    }

    /// [`Self::start`], running `heph run <run_args>` (shell words) instead.
    fn start_run(prelude: &str, env: &[(&str, &str)], run_args: &str) -> Self {
        Self::start_build(gated_build, prelude, env, run_args)
    }

    /// [`Self::start_run`] with `build(gate)` as `pkg/BUILD`.
    fn start_build(
        build: fn(&std::path::Path) -> String,
        prelude: &str,
        env: &[(&str, &str)],
        run_args: &str,
    ) -> Self {
        Self::start_cmd(build, prelude, env, &format!("run {run_args}"))
    }

    /// [`Self::start_build`], running `heph <args>` (shell words): a command
    /// other than `run`.
    fn start_cmd(
        build: fn(&std::path::Path) -> String,
        prelude: &str,
        env: &[(&str, &str)],
        args: &str,
    ) -> Self {
        let dist = Dist::locate();
        let ws = common::Workspace::new().expect("workspace");
        let gate = ws.root().join("gate-open");
        ws.write("pkg/BUILD", &build(&gate)).expect("write BUILD");
        let script = format!("{prelude}exec \"$HEPH\" {args}");
        let pty = common::pty::Pty::script_at_cursor(&dist, ws.root(), &script, env);
        Self { pty, gate, ws }
    }

    /// Play `steps`; the snapshots they took, by name.
    fn play<'a>(&self, steps: &[Step<'a>]) -> Vec<(&'a str, Vec<String>)> {
        let mut snapshots = Vec::new();
        for step in steps {
            match step {
                Step::Until(what, ok) => self.pty.wait_screen(what, DEADLINE, ok),
                Step::Keys(bytes) => self.pty.send(bytes),
                Step::Resize(rows, cols) => self.pty.resize(*rows, *cols),
                Step::Settle => std::thread::sleep(Duration::from_millis(400)),
                Step::OpenGate => std::fs::write(&self.gate, b"").expect("open the gate"),
                Step::GateHeld => {
                    let held = gate_held(&self.gate);
                    let started = Instant::now();
                    while !held.exists() {
                        assert!(
                            started.elapsed() < DEADLINE,
                            "//pkg:gate never ignored the stop within {DEADLINE:?}\n{}",
                            self.pty.seen()
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                Step::Snapshot(name) => snapshots.push((*name, self.pty.rows())),
                Step::Do(f) => f(),
            }
        }
        snapshots
    }

    /// Wait for heph to exit, then make sure the gate's loop ends too: a run
    /// that died before opening it leaves the dependency running.
    fn exit(&mut self) -> common::pty::Ended {
        let ended = self.pty.wait_exit(DEADLINE);
        drop(std::fs::write(&self.gate, b""));
        ended
    }
}

fn rows_of(s: &vt100::Screen) -> impl Iterator<Item = String> + '_ {
    common::pty::screen_rows(s)
}

fn count_rows(s: &vt100::Screen, needle: &str) -> usize {
    rows_of(s).filter(|r| r.contains(needle)).count()
}

/// The line is up: the main screen, with its done count.
fn on_line(s: &vt100::Screen) -> bool {
    !s.alternate_screen() && count_rows(s, " done") > 0
}

/// The line is up exactly once, and no dashboard row was left behind.
fn on_line_once(s: &vt100::Screen) -> bool {
    !s.alternate_screen() && count_rows(s, " done") == 1 && count_rows(s, DASHBOARD_HINT) == 0
}

fn on_dashboard(s: &vt100::Screen) -> bool {
    s.alternate_screen() && count_rows(s, DASHBOARD_HINT) == 1
}

/// The dashboard fills the current window: its title is the first row, its hint
/// row is the last, and there is one of it.
///
/// The check needs both ends, because on a resize the terminal reflows before heph
/// draws anything. When the window shrinks with the cursor on the bottom row,
/// xterm (and vt100 from 0.18) keeps the bottom rows and pushes the top ones off.
/// So the hint row of the old frame is on the new last row without a repaint.
/// Only a full repaint puts the title back on top, from its first
/// column: ` Running //pkg:ok   1s · 0 / 1 done`. A diff draw over the reflowed
/// frame writes the clock and the count, but not the unchanged words before
/// them.
fn dashboard_fits(s: &vt100::Screen) -> bool {
    let mut rows = rows_of(s);
    let first = rows.next().unwrap_or_default();
    let last = rows.last().unwrap_or_default();
    let title = first.contains(" done") && first.starts_with(' ') && !first.starts_with("  ");
    on_dashboard(s) && title && last.contains(DASHBOARD_HINT)
}

fn on_finished_dashboard(s: &vt100::Screen) -> bool {
    s.alternate_screen() && count_rows(s, FINISHED_HINT) == 1
}

/// Paused for the named target: the main screen, with what it printed.
fn paused_for_target(s: &vt100::Screen) -> bool {
    !s.alternate_screen() && count_rows(s, TARGET_OUT) > 0
}

/// The mouse is captured the way the full screens capture it: presses,
/// releases and motion with a button down (`?1002h`, for drag-to-copy),
/// SGR-encoded (`?1006h`).
fn mouse_captured(s: &vt100::Screen) -> bool {
    s.mouse_protocol_mode() == vt100::MouseProtocolMode::ButtonMotion
        && s.mouse_protocol_encoding() == vt100::MouseProtocolEncoding::Sgr
}

fn no_mouse(s: &vt100::Screen) -> bool {
    s.mouse_protocol_mode() == vt100::MouseProtocolMode::None
}

/// The dashboard is up and has the mouse.
fn dashboard_captured(s: &vt100::Screen) -> bool {
    on_dashboard(s) && mouse_captured(s)
}

/// Once heph is gone: the main screen, a visible cursor, no mouse mode, and
/// none of the dashboard drawn into the scrollback.
fn assert_restored(pty: &common::pty::Pty, case: &str) {
    let screen = pty.screen();
    pty.with_screen(|s| {
        assert!(
            !s.alternate_screen(),
            "{case}: left on the alternate screen\n{screen}"
        );
        assert!(!s.hide_cursor(), "{case}: cursor left hidden\n{screen}");
        assert_eq!(
            s.mouse_protocol_mode(),
            vt100::MouseProtocolMode::None,
            "{case}: mouse capture left on\n{screen}"
        );
        assert_eq!(
            count_rows(s, DASHBOARD_HINT),
            0,
            "{case}: the dashboard was drawn into the scrollback\n{screen}"
        );
    });
}

/// `tab` puts the dashboard on the alternate screen and `esc` takes it off,
/// and the main screen comes back cell for cell: what was printed above the
/// line, and the line on the same row.
///
/// The switch must use `?1049h` (save the cursor and switch) and `?1049l`
/// (switch back and restore it), while an inline viewport owns the bottom of the
/// main screen. When the line comes back on its own row, the inline viewport
/// still knows where it is after the switch. vt100 implements xterm's 1049. This
/// test does not cover tmux or the macOS Terminal.
#[test]
fn tab_opens_and_esc_restores_scrollback() {
    let mut g = Gated::start("printf 'scrollback-%s\\n' 1 2 3 4 5; ", &[]);
    let shots = g.play(&[
        Step::Until("the line", on_line),
        Step::Snapshot("before"),
        Step::Keys(TAB),
        Step::Until("the dashboard", on_dashboard),
        Step::Keys(ESC),
        Step::Until("the line, once", on_line_once),
        Step::Snapshot("after"),
        Step::OpenGate,
    ]);
    let ended = g.exit();
    assert_eq!(ended, common::pty::Ended::Code(0), "{}", g.pty.seen());
    assert_restored(&g.pty, "esc then build end");

    let [(_, before), (_, after)] = shots.as_slice() else {
        panic!("two snapshots");
    };
    let report = format!(
        "--- before ---\n{}\n--- after ---\n{}",
        before.join("\n"),
        after.join("\n")
    );
    // Above the line is the prelude, where the shell printed it. If its last row
    // is there, the line is below it and not over it.
    let above = before
        .iter()
        .position(|r| r.contains("scrollback-5"))
        .unwrap_or_else(|| panic!("the prelude is not on screen\n{report}"));
    assert_eq!(
        before.get(..=above),
        after.get(..=above),
        "the main screen above the line changed across the dashboard\n{report}"
    );
    let line_row = |rows: &[String]| rows.iter().position(|r| r.contains(" done"));
    assert_eq!(
        line_row(before),
        line_row(after),
        "the line came back on another row\n{report}"
    );

    // The cells do not show which sequence made the switch, so check the bytes.
    let out = g.pty.output();
    assert!(
        contains(&out, b"\x1b[?1049h"),
        "never entered with ?1049h\n{report}"
    );
    assert!(
        contains(&out, b"\x1b[?1049l"),
        "never left with ?1049l\n{report}"
    );
}

/// The numbers of heph's debug-knob lines on screen, top to bottom.
fn debug_log_numbers(rows: &[String]) -> Vec<u64> {
    rows.iter()
        .filter_map(|r| {
            let rest = r.split("heph-debug-log ").nth(1)?;
            rest.split_whitespace().next()?.parse().ok()
        })
        .collect()
}

/// Block until heph has written `count` debug-knob lines after this call. The
/// dashboard hides them, so they are counted in the `events.ndjson` of the one
/// session under `sessions`.
///
/// A line is counted by the time in its record. heph writes the file with a
/// delay, so a line that is new in the file can be older than this call.
fn wait_debug_log_lines(pty: &common::pty::Pty, sessions: &std::path::Path, count: usize) {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a clock past 1970")
        .as_millis();
    let dirs: Vec<_> = std::fs::read_dir(sessions)
        .expect("the sessions dir")
        .map(|e| e.expect("a session").path())
        .collect();
    assert_eq!(dirs.len(), 1, "one session is expected: {dirs:?}");
    let started = Instant::now();
    loop {
        let written = dirs
            .iter()
            .flat_map(|dir| common::session::records(dir))
            .filter(|r| {
                r.pointer("/session/msg")
                    .and_then(|m| m.as_str())
                    .is_some_and(|m| m.contains("heph-debug-log "))
                    && r.get("at_unix_ms")
                        .and_then(|at| at.as_u64())
                        .is_some_and(|at| u128::from(at) > since)
            })
            .count();
        if written >= count {
            return;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "heph wrote {written} of {count} lines within {DEADLINE:?}\n{}",
            pty.seen()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The log lines that heph writes while the dashboard is up are printed on
/// return, once each and in order, and none is lost around `tab` or `esc`.
///
/// A thread writes a line every 40 ms, from before `tab` until after `esc`: in
/// turn an `INFO`, a `DEBUG` that `HEPH_LOG` lets through (as `-v` does) and a
/// diagnostic. The backend drops them while the dashboard is up, so they can
/// come only from the replay of `events.ndjson`. The same holds with
/// `HEPH_NO_SESSION=1`, whose session directory is private.
///
/// This test does not cover an `events.ndjson` past its cap, because the binary
/// has no option for a small cap. A unit test of `LogSink::replay` does.
#[test]
fn logs_while_dashboard_open_flush_in_order() {
    /// How many lines heph writes while the dashboard is up.
    const UNDER_DASHBOARD: usize = 10;
    let run = |name: &str, no_session: bool| {
        let logs = tempfile::tempdir().expect("tempdir");
        let on = logs.path().join("emit");
        let on_str = on.to_str().expect("utf-8 path").to_owned();
        let mut env = vec![
            ("HEPH_DEBUG_TUI_LOG", on_str.as_str()),
            (
                "HEPH_LOG",
                "info,fuser=error,object_store=warn,heph_debug_tui_log=debug",
            ),
        ];
        if no_session {
            env.push(("HEPH_NO_SESSION", "1"));
        }
        let mut g = Gated::start("", &env);
        let start = || std::fs::write(&on, b"").expect("start the lines");
        let stop = || std::fs::remove_file(&on).expect("stop the lines");
        let mut shots = g.play(&[
            Step::Until("the line", on_line),
            // Room for every line the run prints, so the screen holds them all.
            Step::Resize(100, 140),
            Step::Settle,
            Step::Until("one line at 100x140", on_line_once),
            Step::Do(&start),
            Step::Settle,
            Step::Snapshot("before tab"),
            Step::Keys(TAB),
            Step::Until("the dashboard", on_dashboard),
        ]);
        let sessions = if no_session {
            common::session::private_sessions_dir(g.pty.home())
        } else {
            common::session::sessions_dir(g.pty.home())
        };
        wait_debug_log_lines(&g.pty, &sessions, UNDER_DASHBOARD);
        shots.extend(g.play(&[
            Step::Keys(ESC),
            Step::Until("the line, once", on_line_once),
            Step::Settle,
            Step::Do(&stop),
            Step::Settle,
            Step::Snapshot("stopped"),
            Step::OpenGate,
        ]));
        let ended = g.exit();
        assert_eq!(
            ended,
            common::pty::Ended::Code(0),
            "{name}: exit\n{}",
            g.pty.seen()
        );
        let [(_, before), (_, stopped)] = shots.as_slice() else {
            panic!("two snapshots");
        };
        let screen = g.pty.screen();
        let before_tab = debug_log_numbers(before).last().copied().unwrap_or(0);
        let printed = debug_log_numbers(stopped);
        let last = printed.last().copied().unwrap_or(0);
        assert_eq!(
            printed,
            (1..=last).collect::<Vec<_>>(),
            "{name}: heph's lines are not each printed once, in order\n{}",
            stopped.join("\n")
        );
        // A heph that prints nothing more after `tab` passes the check above.
        assert!(
            last >= before_tab + UNDER_DASHBOARD as u64,
            "{name}: lines written while the dashboard was up are missing \
             ({before_tab} before tab, {last} in all)\n{screen}"
        );
        for kind in ["info", "debug", "diagnostic"] {
            assert!(
                stopped
                    .iter()
                    .any(|r| r.contains("heph-debug-log") && r.trim_end().ends_with(kind)),
                "{name}: no {kind} line\n{screen}"
            );
        }
        // Once heph is gone, no line is added and none is printed again.
        let rows: Vec<String> = screen.lines().map(str::to_owned).collect();
        assert_eq!(
            debug_log_numbers(&rows),
            printed,
            "{name}: lines changed after the run\n{screen}"
        );
        assert_restored(&g.pty, name);
    };
    let failed: Vec<&str> = std::thread::scope(|s| {
        let handles = [("session", false), ("HEPH_NO_SESSION=1", true)]
            .map(|(name, no_session)| (name, s.spawn(move || run(name, no_session))));
        handles
            .into_iter()
            .filter_map(|(name, h)| h.join().is_err().then_some(name))
            .collect()
    });
    assert!(failed.is_empty(), "lines lost or repeated with: {failed:?}");
}

/// When the build ends with the dashboard up, the dashboard stays and says how
/// to leave. `q` then exits 0 and prints the summary. Before that, the dashboard
/// leaves while the named target has the terminal, and comes back.
#[test]
fn finish_while_dashboard_open_holds() {
    let mut g = Gated::start("", &[]);
    g.play(&[
        Step::Until("the line", on_line),
        Step::Keys(TAB),
        Step::Until("the dashboard", on_dashboard),
        Step::OpenGate,
        Step::Until("the main screen, for the target", paused_for_target),
        Step::Until("the finished dashboard", on_finished_dashboard),
    ]);
    // Held: still up, and heph still running, well after the build ended.
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        common::alive(g.pty.pid()),
        "heph exited under the dashboard"
    );
    assert!(
        g.pty.alternate_screen(),
        "the dashboard closed on its own\n{}",
        g.pty.screen()
    );

    g.pty.send(b"q");
    let ended = g.exit();
    assert_eq!(ended, common::pty::Ended::Code(0), "{}", g.pty.seen());
    assert_restored(&g.pty, "q after finish");
    let screen = g.pty.screen();
    assert!(screen.contains("1 / 1 done"), "no summary\n{screen}");
    assert!(
        screen.contains(TARGET_OUT),
        "the target's output did not stay on the main screen\n{screen}"
    );
}

/// The hint row while one ctrl-c has armed the stop on a full screen
/// (`tui::stop_arm::ARMED_PROMPT`; this crate links no workspace crate).
const ARMED_PROMPT: &str = "ctrl-c again to stop the build";
const DOWN: &[u8] = b"\x1b[B";

/// A full screen whose hint row asks for the second press.
fn armed(s: &vt100::Screen) -> bool {
    s.alternate_screen() && count_rows(s, ARMED_PROMPT) == 1
}

/// The finished line, held by `--dashboard` until q.
fn on_held_line(s: &vt100::Screen) -> bool {
    on_line_once(s) && count_rows(s, "q to quit") == 1
}

/// Runs each case on its own terminal, all at once, and returns their results in
/// order. It names every failing case, not only the first. The panic message of
/// each is printed above.
fn each_case<C: Sync, R: Send>(cases: &[C], name: fn(&C) -> &str, run: fn(&C) -> R) -> Vec<R> {
    let results: Vec<Result<R, &str>> = std::thread::scope(|s| {
        let handles: Vec<_> = cases
            .iter()
            .map(|case| (name(case), s.spawn(move || run(case))))
            .collect();
        handles
            .into_iter()
            // The panic's message was printed as it happened.
            .map(|(name, h)| h.join().map_err(|_panic| name))
            .collect()
    });
    let failed: Vec<&str> = results
        .iter()
        .filter_map(|r| r.as_ref().err().copied())
        .collect();
    assert!(failed.is_empty(), "failed: {failed:?}");
    results.into_iter().filter_map(Result::ok).collect()
}

/// Ctrl-c on a full screen takes two presses. The first only arms the stop: the
/// hint row asks for the second, and the build keeps running. A second press
/// within 3 s stops the build, with the same exit code as one press on the line.
/// Another key, or 3 s without one, disarms the stop.
///
/// A finished build leaves on one press. `kill -INT` stops at once on either
/// screen. The terminal is restored every time.
///
/// Under `session attach` one press detaches and the owner keeps building:
/// `sessions_pty::attach_detaches_without_stopping` tests that.
#[test]
fn ctrl_c_twice_on_full_screens() {
    struct Case {
        name: &'static str,
        /// Played first; heph must still be running after them.
        steps: &'static [Step<'static>],
        /// Then a SIGINT to heph's pid.
        interrupt: bool,
        /// Then these, to the end.
        rest: &'static [Step<'static>],
        /// Whether the build was stopped (else it finished: code 0).
        stops: bool,
    }
    const OPEN: Step<'static> = Step::Keys(TAB);
    const STOPPED: &[Step<'static>] = &[Step::Settle, Step::Settle, Step::OpenGate];
    const FINISH: &[Step<'static>] = &[
        Step::OpenGate,
        Step::Until("the finished dashboard", on_finished_dashboard),
        Step::Keys(b"q"),
    ];
    let cases = [
        Case {
            name: "dashboard: the first press arms, the second stops",
            steps: &[
                Step::Until("the line", on_line),
                OPEN,
                Step::Until("the dashboard", on_dashboard),
                Step::Keys(CTRL_C),
                Step::Until("the prompt", armed),
                Step::Settle,
                Step::Until("the prompt, still", armed),
            ],
            interrupt: false,
            rest: &[
                Step::Keys(CTRL_C),
                Step::Settle,
                Step::Settle,
                Step::OpenGate,
            ],
            stops: true,
        },
        Case {
            name: "line: one press stops",
            steps: &[Step::Until("the line", on_line)],
            interrupt: false,
            rest: &[
                Step::Keys(CTRL_C),
                Step::Settle,
                Step::Settle,
                Step::OpenGate,
            ],
            stops: true,
        },
        Case {
            name: "another key disarms",
            steps: &[
                Step::Until("the line", on_line),
                OPEN,
                Step::Until("the dashboard", on_dashboard),
                Step::Keys(CTRL_C),
                Step::Until("the prompt", armed),
                Step::Keys(DOWN),
                Step::Until("the prompt gone", on_dashboard),
                Step::Keys(CTRL_C),
                Step::Until("the prompt again", armed),
            ],
            interrupt: false,
            rest: FINISH,
            stops: false,
        },
        Case {
            name: "the window lapses",
            steps: &[
                Step::Until("the line", on_line),
                OPEN,
                Step::Until("the dashboard", on_dashboard),
                Step::Keys(CTRL_C),
                Step::Until("the prompt", armed),
                Step::Until("the prompt gone after 3 s", on_dashboard),
                Step::Keys(CTRL_C),
                Step::Until("the prompt again", armed),
            ],
            interrupt: false,
            rest: FINISH,
            stops: false,
        },
        Case {
            name: "finished: one press leaves",
            steps: &[
                Step::Until("the line", on_line),
                OPEN,
                Step::Until("the dashboard", on_dashboard),
                Step::OpenGate,
                Step::Until("the finished dashboard", on_finished_dashboard),
            ],
            interrupt: false,
            rest: &[Step::Keys(CTRL_C)],
            stops: false,
        },
        Case {
            name: "kill -INT on the dashboard",
            steps: &[
                Step::Until("the line", on_line),
                OPEN,
                Step::Until("the dashboard", on_dashboard),
            ],
            interrupt: true,
            rest: STOPPED,
            stops: true,
        },
        Case {
            name: "kill -INT on the line",
            steps: &[Step::Until("the line", on_line)],
            interrupt: true,
            rest: STOPPED,
            stops: true,
        },
    ];
    let run = |case: &Case| -> Option<u32> {
        let mut g = Gated::start("", &[]);
        g.play(case.steps);
        assert!(
            common::alive(g.pty.pid()),
            "{}: heph exited before the stop\n{}",
            case.name,
            g.pty.seen()
        );
        if case.interrupt {
            common::signal(g.pty.pid(), libc::SIGINT);
        }
        g.play(case.rest);
        let ended = g.exit();
        assert_restored(&g.pty, case.name);
        let common::pty::Ended::Code(code) = ended else {
            panic!("{}: {ended:?}\n{}", case.name, g.pty.seen());
        };
        if case.stops {
            assert_ne!(
                code,
                0,
                "{}: the build was not stopped\n{}",
                case.name,
                g.pty.seen()
            );
            // The final line says that the build was stopped, by a key or by a
            // signal. It says so even for a stop before the targets are matched,
            // when no counts follow. No summary may look like an ordinary
            // `✗ <clock>` failure.
            let seen = g.pty.seen();
            assert!(
                seen.contains("✗ stopped · "),
                "{}: the final line does not say stopped\n{seen}",
                case.name
            );
            assert!(
                !seen.lines().any(|l| l
                    .strip_prefix("✗ ")
                    .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))),
                "{}: a summary without \"stopped\"\n{seen}",
                case.name
            );
            Some(code)
        } else {
            assert_eq!(code, 0, "{}: exit status\n{}", case.name, g.pty.seen());
            // The ctrl-c that quits a held, finished run stops nothing.
            let seen = g.pty.seen();
            assert!(
                !seen.contains("✗ stopped"),
                "{}: a finished run says stopped\n{seen}",
                case.name
            );
            None
        }
    };
    let codes: Vec<(&str, u32)> = each_case(&cases, |c| c.name, run)
        .into_iter()
        .zip(&cases)
        .filter_map(|(code, case)| Some((case.name, code?)))
        .collect();
    assert!(
        codes.windows(2).all(|w| w[0].1 == w[1].1),
        "every stop ends with the same code: {codes:?}"
    );
}

/// A Ctrl-C key that stops a TUI run exits 130, as a cancel does with no
/// terminal, and the terminal is restored.
#[test]
fn cancel_exits_130_tui() {
    let mut g = Gated::start("", &[]);
    g.play(&[
        Step::Until("the line", on_line),
        Step::Keys(CTRL_C),
        Step::Settle,
        Step::Settle,
        Step::OpenGate,
    ]);
    let ended = g.exit();
    assert_restored(&g.pty, "ctrl-c");
    assert!(
        matches!(ended, common::pty::Ended::Code(130)),
        "a cancel: {ended:?}\n{}",
        g.pty.seen()
    );
}

/// The exec runner of the test cdylib, as heph names it when it waits for it.
const GATED_RUNNER: &str = "runners=gated";

/// heph says that it waits for [`GATED_RUNNER`], on the main screen.
fn waits_for_the_runner(s: &vt100::Screen) -> bool {
    !s.alternate_screen()
        && rows_of(s).any(|r| r.contains("waiting for exec runners") && r.contains(GATED_RUNNER))
}

/// A plugin's exec runner that takes long to shut down delays heph's exit, and
/// nothing else. The terminal is restored before the wait, and one line says
/// what heph waits for. One ctrl-c ends the wait. The exit code is the build's
/// either way. No target names the runner: loading its plugin is enough.
#[test]
fn a_slow_runner_shutdown_is_waited_for_after_the_terminal_is_back() {
    struct Case {
        name: &'static str,
        target: &'static str,
        /// What happens to the build.
        build: &'static [Step<'static>],
        /// Ctrl-c during the wait, instead of letting the runner go.
        abort: bool,
        code: u32,
    }
    let cases = [
        Case {
            name: "a build that passes",
            target: "//pkg:ok",
            build: &[Step::OpenGate],
            abort: false,
            code: 0,
        },
        Case {
            name: "a build that fails",
            target: "//pkg:bad",
            build: &[Step::OpenGate],
            abort: false,
            code: 1,
        },
        Case {
            name: "a cancelled build",
            target: "//pkg:ok",
            build: &[
                Step::GateHeld,
                Step::Keys(CTRL_C),
                Step::Settle,
                Step::OpenGate,
            ],
            abort: false,
            code: 130,
        },
        Case {
            name: "a ctrl-c during the wait",
            target: "//pkg:ok",
            build: &[Step::OpenGate],
            abort: true,
            code: 0,
        },
    ];
    let run = |case: &Case| {
        let dist = Dist::locate();
        let ws = common::Workspace::new().expect("workspace");
        let dylib = dist.test_plugin("entrypoint");
        let sum = common::sha256_file(&dylib).expect("hash the test cdylib");
        let manifest = ws.root().join("test-entrypoint-plugin.json");
        common::write_manifest(&manifest, "entrypoint_test", &dylib, Some(&sum))
            .expect("write manifest");
        let plugins = format!("{}  - path: {}\n", common::BASE_CONFIG, manifest.display());
        ws.config(&plugins).expect("write config");
        let gate = ws.root().join("gate-open");
        ws.write("pkg/BUILD", &gated_build(&gate))
            .expect("write BUILD");
        let runner_gate = ws.root().join("runner-gate-open");
        let pty = common::pty::Pty::script_at_cursor(
            &dist,
            ws.root(),
            &format!("exec \"$HEPH\" run {}", case.target),
            &[(
                "HEPH_TEST_PLUGIN_SHUTDOWN_GATE",
                &runner_gate.to_string_lossy(),
            )],
        );
        let mut g = Gated { pty, gate, ws };
        g.play(&[Step::Until("the line", on_line)]);
        g.play(case.build);

        g.play(&[Step::Until("what heph waits for", waits_for_the_runner)]);
        // heph still runs, and the terminal is the shell's again.
        assert_restored(&g.pty, case.name);
        assert!(
            g.pty.termios().is_cooked(),
            "{}: left raw\n{}",
            case.name,
            g.pty.screen()
        );

        let started = Instant::now();
        if case.abort {
            // A restored terminal turns ctrl-c into a signal, not a key.
            g.play(&[Step::Keys(CTRL_C)]);
        } else {
            std::fs::write(&runner_gate, b"").expect("let the runner go");
        }
        assert_eq!(
            g.exit(),
            common::pty::Ended::Code(case.code),
            "{}\n{}",
            case.name,
            g.pty.seen()
        );
        // The engine gives its runners 10 seconds, one of which is over.
        assert!(
            started.elapsed() < Duration::from_secs(7),
            "{}: heph waited for the limit",
            case.name
        );
        assert_eq!(
            g.pty.with_screen(|s| count_rows(s, "did not shut down")),
            0,
            "{}\n{}",
            case.name,
            g.pty.screen()
        );
    };
    each_case(&cases, |c| c.name, run);
}

/// With `--dashboard` the alternate screen is up on the first frame. The
/// finished build holds until q, then exits with the build's code. It holds on
/// the dashboard, and also on the line that Esc goes back to, during the run or
/// after its end.
#[test]
fn dashboard_flag_opens_and_holds() {
    struct Case {
        name: &'static str,
        target: &'static str,
        /// From the first frame to the held screen.
        steps: &'static [Step<'static>],
        /// The held screen.
        held: fn(&vt100::Screen) -> bool,
    }
    let cases = [
        Case {
            name: "held on the dashboard",
            target: "//pkg:ok",
            steps: &[
                Step::OpenGate,
                Step::Until("the main screen, for the target", paused_for_target),
            ],
            held: on_finished_dashboard,
        },
        Case {
            name: "esc mid-run: held on the line",
            target: "//pkg:ok",
            steps: &[
                Step::Keys(ESC),
                Step::Until("the line", on_line_once),
                Step::OpenGate,
            ],
            held: on_held_line,
        },
        Case {
            name: "esc after the end: held on the line",
            target: "//pkg:ok",
            steps: &[
                Step::OpenGate,
                Step::Until("the finished dashboard", on_finished_dashboard),
                Step::Keys(ESC),
            ],
            held: on_held_line,
        },
        Case {
            name: "a failed build, held on the dashboard",
            target: "//pkg:bad",
            steps: &[Step::OpenGate],
            held: on_finished_dashboard,
        },
    ];
    let run = |case: &Case| {
        let mut g = Gated::start_run("", &[], &format!("-D {}", case.target));
        g.play(&[Step::Until("the dashboard", on_dashboard)]);
        g.play(case.steps);
        g.pty.wait_screen("the held screen", DEADLINE, case.held);
        // Held: still up, and heph still running, well after the build ended.
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            common::alive(g.pty.pid()),
            "{}: heph exited without q\n{}",
            case.name,
            g.pty.seen()
        );
        assert!(
            g.pty.with_screen(case.held),
            "{}: the held screen went\n{}",
            case.name,
            g.pty.screen()
        );
        g.pty.send(b"q");
        let ended = g.exit();
        assert_restored(&g.pty, case.name);
        // The first frame was the dashboard's: the alternate screen went up
        // before anything drew a done count.
        let out = g.pty.output();
        let alt = first_index(&out, b"\x1b[?1049h");
        let done = first_index(&out, b" done");
        assert!(
            matches!((alt, done), (Some(a), Some(d)) if a < d),
            "{}: a done count was drawn before the dashboard went up\n{}",
            case.name,
            g.pty.seen()
        );
        (case.target, ended)
    };
    let ended = each_case(&cases, |c| c.name, run);
    // The hold does not change the exit code: the same build without a terminal
    // or -D exits with the same one.
    let dist = Dist::locate();
    for (target, code) in ended {
        let ws = common::Workspace::new().expect("workspace");
        let gate = ws.root().join("gate-open");
        ws.write("pkg/BUILD", &gated_build(&gate))
            .expect("write BUILD");
        std::fs::write(&gate, b"").expect("open the gate");
        let out = ws.run(&dist, &["run", target]).expect("plain run");
        let plain = out.status.code().expect("an exit code");
        assert_eq!(
            code,
            common::pty::Ended::Code(u32::try_from(plain).expect("a code")),
            "{target}: held exit differs from the build's\n{}",
            common::describe(&out)
        );
    }
}

/// `-D` on a command other than `run` that builds (`inspect outputs`) shows the
/// same dashboard from the first frame. It holds after the build until q, and
/// the exit code is the command's own.
#[test]
fn dashboard_flag_on_a_non_run_command() {
    let mut g = Gated::start_cmd(gated_build, "", &[], "inspect outputs -D //pkg:gate");
    g.play(&[
        Step::Until("the dashboard", on_dashboard),
        Step::OpenGate,
        Step::Until("the finished dashboard", on_finished_dashboard),
    ]);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        common::alive(g.pty.pid()),
        "heph exited without q\n{}",
        g.pty.seen()
    );
    assert!(
        g.pty.with_screen(on_finished_dashboard),
        "the held dashboard went\n{}",
        g.pty.screen()
    );
    g.pty.send(b"q");
    let ended = g.exit();
    assert_restored(&g.pty, "inspect outputs -D");
    assert_eq!(ended, common::pty::Ended::Code(0), "{}", g.pty.seen());
    let out = g.pty.output();
    let alt = first_index(&out, b"\x1b[?1049h");
    let done = first_index(&out, b" done");
    assert!(
        matches!((alt, done), (Some(a), Some(d)) if a < d),
        "a done count was drawn before the dashboard went up\n{}",
        g.pty.seen()
    );
}

/// `-D` without a terminal prints one warning, then the same plain output as
/// without `-D`. It does not wait for q, and the exit code is the build's. This
/// holds for `run` and for another command.
#[test]
fn dashboard_flag_without_tty() {
    const WARNING: &str = "--dashboard needs an interactive terminal";
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write(
        "pkg/BUILD",
        concat!(
            "target(name = \"ok\", driver = \"bash\", run = \"echo plain-ok\", cache = False)\n",
            "target(name = \"bad\", driver = \"bash\", run = \"exit 3\", cache = False)\n",
        ),
    )
    .expect("write BUILD");
    for (cmd, target) in [
        (&["run"][..], "//pkg:ok"),
        (&["run"], "//pkg:bad"),
        (&["inspect", "outputs"], "//pkg:ok"),
        (&["inspect", "outputs"], "//pkg:bad"),
    ] {
        // Both streams are pipes and stdin is /dev/null, so a wait for q would
        // hang until the run deadline kills it.
        let argv = |flag: &[&'static str]| -> Vec<&str> {
            cmd.iter().chain(flag).copied().chain([target]).collect()
        };
        let target = format!("{cmd:?} {target}");
        let plain = ws.run(&dist, &argv(&[])).expect("plain run");
        let flagged = ws.run(&dist, &argv(&["-D"])).expect("-D run");
        assert_eq!(
            flagged.status.code(),
            plain.status.code(),
            "{target}: exit code\n{}",
            common::describe(&flagged)
        );
        let stderr = String::from_utf8_lossy(&flagged.stderr);
        assert_eq!(
            stderr.matches(WARNING).count(),
            1,
            "{target}: the warning, once\n{stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&plain.stderr).contains(WARNING),
            "{target}: warned without -D"
        );
        assert_eq!(flagged.stdout, plain.stdout, "{target}: stdout");
    }
    // With stderr a terminal and stdout a pipe there is no TUI either, so the
    // warning is printed and the alternate screen is not used.
    let session = run_in_pty_piped(&dist, ws.root(), &["run", "-D", "//pkg:ok"]);
    assert!(session.status_success, "{}", session.report());
    assert!(
        !contains(&session.raw, b"\x1b[?1049h"),
        "a piped stdout still opened the dashboard\n{}",
        session.report()
    );
    assert_eq!(
        String::from_utf8_lossy(&session.raw)
            .matches(WARNING)
            .count(),
        1,
        "the warning, once\n{}",
        session.report()
    );
}

/// After a shrink or a grow, on the line and on the dashboard, each redraw fills
/// the window once, with nothing left from the old size. This includes a shrink
/// and a grow back within one tick. The size is then the one heph last drew at,
/// but the terminal has reflowed the screen in between.
#[test]
fn resize_in_each_mode() {
    let mut g = Gated::start("", &[]);
    g.play(&[
        Step::Until("the line", on_line),
        Step::Resize(20, 80),
        Step::Settle,
        Step::Until("one line at 20x80", on_line_once),
        Step::Resize(40, 140),
        Step::Settle,
        Step::Until("one line at 40x140", on_line_once),
        Step::Keys(TAB),
        Step::Until("the dashboard", on_dashboard),
        Step::Resize(20, 80),
        Step::Until("the dashboard filling 20x80", dashboard_fits),
        Step::Resize(40, 140),
        Step::Until("the dashboard filling 40x140", dashboard_fits),
        Step::Resize(20, 80),
        Step::Resize(40, 140),
        Step::Until(
            "the dashboard filling 40x140 after a round trip",
            dashboard_fits,
        ),
        Step::Resize(24, 100),
        Step::Keys(ESC),
        Step::Settle,
        Step::Until("one line at 24x100, after the dashboard", on_line_once),
        Step::OpenGate,
    ]);
    let ended = g.exit();
    assert_eq!(ended, common::pty::Ended::Code(0), "{}", g.pty.seen());
    assert_restored(&g.pty, "after resizes");
}

/// Every way out of a run with the dashboard up restores the terminal: the main
/// screen, a visible cursor, no mouse mode, and no dashboard in the scrollback.
#[test]
fn terminal_restored_on_every_exit() {
    struct Case {
        name: &'static str,
        env: &'static [(&'static str, &'static str)],
        steps: &'static [Step<'static>],
        /// The exit status, when the case fixes one.
        code: Option<u32>,
        /// What must be on the main screen once heph is gone.
        shows: &'static [&'static str],
    }
    // Each case captures the mouse first. Otherwise "no mouse mode" after the
    // exit does not show that the exit released it.
    const OPEN: &[Step<'static>] = &[
        Step::Until("the line", on_line),
        Step::Keys(TAB),
        Step::Until("the dashboard, mouse captured", dashboard_captured),
    ];
    let cases = [
        Case {
            name: "q",
            env: &[],
            steps: &[
                Step::OpenGate,
                Step::Until("the finished dashboard", on_finished_dashboard),
                Step::Keys(b"q"),
            ],
            code: Some(0),
            shows: &["1 / 1 done"],
        },
        Case {
            name: "esc after the build ends",
            env: &[],
            steps: &[
                Step::OpenGate,
                Step::Until("the finished dashboard", on_finished_dashboard),
                Step::Keys(ESC),
            ],
            code: Some(0),
            shows: &["1 / 1 done"],
        },
        Case {
            name: "the build's end, back on the line",
            env: &[],
            steps: &[
                Step::Keys(ESC),
                Step::Until("the line", on_line_once),
                Step::OpenGate,
            ],
            code: Some(0),
            shows: &["1 / 1 done"],
        },
        Case {
            name: "pause for the target and resume",
            env: &[],
            steps: &[
                Step::OpenGate,
                Step::Until("the main screen, for the target", paused_for_target),
                Step::Until("the dashboard back", on_finished_dashboard),
                Step::Keys(b"q"),
            ],
            code: Some(0),
            shows: &[TARGET_OUT],
        },
        Case {
            name: "ctrl-c",
            env: &[],
            // On a full screen the first press only arms the stop. The gate
            // ignores the stop, so the stop finishes once the gate opens.
            steps: &[Step::Keys(CTRL_C), Step::Keys(CTRL_C), Step::OpenGate],
            code: None,
            shows: &[],
        },
        Case {
            name: "hard abort (ctrl-c past the stop)",
            env: &[],
            // The presses arm, stop, and abort: after the stop, one press is
            // enough. They come only once the gate ignores the stop. An
            // earlier stop ends the run, and the third press finds nothing
            // to abort.
            steps: &[
                Step::GateHeld,
                Step::Keys(CTRL_C),
                Step::Keys(CTRL_C),
                Step::Settle,
                Step::Keys(CTRL_C),
            ],
            code: Some(130),
            shows: &["aborted (second Ctrl-C)"],
        },
        Case {
            name: "a panic caught elsewhere",
            env: &[("HEPH_DEBUG_TUI_PANIC", "caught")],
            // The panic comes as the dashboard goes up, and it is caught. The
            // screen stays, and in raw mode: Esc is read as one key, without
            // a newline after it.
            steps: &[
                Step::Settle,
                Step::Until("the dashboard, still up", on_dashboard),
                Step::Keys(ESC),
                Step::Until("the line, by a key read in raw mode", on_line_once),
                Step::OpenGate,
            ],
            code: Some(0),
            shows: &["1 / 1 done"],
        },
        Case {
            name: "a panic in the app task",
            env: &[("HEPH_DEBUG_TUI_PANIC", "app")],
            // The panic comes a second after the build, when the dashboard is
            // up again. In the pause for the target it would prove nothing,
            // because the hook prints on the main screen there anyway.
            steps: &[
                Step::OpenGate,
                Step::Until("the main screen, for the target", paused_for_target),
                Step::Until("the dashboard back", on_dashboard),
            ],
            code: Some(101),
            shows: &["HEPH_DEBUG_TUI_PANIC=App: a deliberate panic"],
        },
        Case {
            name: "a panic in the backend",
            env: &[("HEPH_DEBUG_TUI_PANIC", "backend")],
            steps: &[
                Step::OpenGate,
                Step::Until("the main screen, for the target", paused_for_target),
                Step::Until("the finished dashboard", on_finished_dashboard),
            ],
            code: Some(101),
            shows: &["HEPH_DEBUG_TUI_PANIC=Backend: a deliberate panic"],
        },
    ];
    let run = |case: &Case| {
        let mut g = Gated::start("", case.env);
        g.play(OPEN);
        g.play(case.steps);
        let ended = g.exit();
        if let Some(code) = case.code {
            assert_eq!(
                ended,
                common::pty::Ended::Code(code),
                "{}: exit status\n{}",
                case.name,
                g.pty.seen()
            );
        }
        assert_restored(&g.pty, case.name);
        let screen = g.pty.screen();
        for text in case.shows {
            assert_eq!(
                screen.matches(text).count(),
                1,
                "{}: {text:?} not on the main screen once\n{screen}",
                case.name
            );
        }
    };
    // Each case runs on its own terminal, all at once. Every failing case is
    // named, not only the first. The panic message of each is printed above.
    let failed: Vec<&str> = std::thread::scope(|s| {
        let handles: Vec<_> = cases
            .iter()
            .map(|case| (case.name, s.spawn(move || run(case))))
            .collect();
        handles
            .into_iter()
            .filter_map(|(name, h)| h.join().is_err().then_some(name))
            .collect()
    });
    assert!(
        failed.is_empty(),
        "the terminal was not restored after: {failed:?}"
    );
}

/// Where `needle` starts on screen, as a cell (row, col): a wide glyph before
/// it counts as the two columns it takes.
fn find_cell(s: &vt100::Screen, needle: &str) -> Option<(u16, u16)> {
    let (rows, cols) = s.size();
    let (rows, cols) = (rows.get(), cols.get());
    (0..rows).find_map(|row| {
        let mut text = String::new();
        let mut cols_at = Vec::new();
        for col in 0..cols {
            let Some(cell) = s.cell(row, col) else {
                continue;
            };
            if cell.is_wide_continuation() {
                continue;
            }
            cols_at.push((text.len(), col));
            text.push_str(match cell.contents() {
                "" => " ",
                c => c,
            });
        }
        let at = text.find(needle)?;
        let col = cols_at.iter().find(|(byte, _)| *byte == at)?.1;
        Some((row, col))
    })
}

/// The cell's text, or "" off screen.
fn cell_text(s: &vt100::Screen, row: u16, col: u16) -> String {
    s.cell(row, col)
        .map(|c| c.contents().to_owned())
        .unwrap_or_default()
}

/// The dashboard tab whose label is clicked, and its label's text there.
const CLICKED_TAB: &str = "Done";

/// Click the dashboard tab labelled [`CLICKED_TAB`] and wait for the rule under
/// the tab row to mark it active. The click is the bytes that a terminal sends
/// (SGR press, then release), so the shipped binary's own input parser reads it.
fn click_tab(pty: &common::pty::Pty, case: &str) {
    let found = pty.with_screen(|s| find_cell(s, CLICKED_TAB));
    assert!(
        found.is_some(),
        "{case}: no {CLICKED_TAB:?} tab on the dashboard\n{}",
        pty.screen()
    );
    let (row, col) = found.expect("asserted above");
    let rule = row + 1;
    let marked = |s: &vt100::Screen| cell_text(s, rule, col + 1) == "━";
    assert!(
        !pty.with_screen(marked),
        "{case}: {CLICKED_TAB:?} already active before the click\n{}",
        pty.screen()
    );
    // SGR is 1-based; click inside the label, not on its first cell.
    let (x, y) = (col + 2, row + 1);
    pty.send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    pty.wait_screen(
        &format!("{case}: the rule under {CLICKED_TAB:?} after the click"),
        DEADLINE,
        marked,
    );
}

/// [`CLICKED_TAB`] as base64, the way an OSC 52 carries it.
const CLICKED_TAB_BASE64: &str = "RG9uZQ==";

/// Drag (SGR press, motion with the button down, release) across the
/// [`CLICKED_TAB`] label, twice.
///
/// A key ends the first drag: the highlight goes and the release copies nothing.
/// The second drag copies. The label is highlighted while the button is down.
/// The release puts exactly its text on the clipboard with an OSC 52, and the
/// hint row says so. The drag is not a click: the tab is still not active, which
/// [`click_tab`] checks.
fn drag_copy_tab(pty: &common::pty::Pty, case: &str) {
    let found = pty.with_screen(|s| find_cell(s, CLICKED_TAB));
    assert!(
        found.is_some(),
        "{case}: no {CLICKED_TAB:?} tab on the dashboard\n{}",
        pty.screen()
    );
    let (row, col) = found.expect("asserted above");
    let last = col + u16::try_from(CLICKED_TAB.len()).expect("a short label") - 1;
    // SGR is 1-based; button 32 is the left button moving.
    let (x0, x1, y) = (col + 1, last + 1, row + 1);
    let highlighted =
        |s: &vt100::Screen| (col..=last).all(|c| s.cell(row, c).is_some_and(vt100::Cell::inverse));
    let plain = |s: &vt100::Screen| {
        (col..=last).all(|c| s.cell(row, c).is_some_and(|cell| !cell.inverse()))
    };
    let press_and_drag = format!("\x1b[<0;{x0};{y}M\x1b[<32;{x1};{y}M");
    // A key (↑ moves the list's selection) ends the drag.
    pty.send(press_and_drag.as_bytes());
    pty.wait_screen(
        &format!("{case}: highlighted, to cancel"),
        DEADLINE,
        highlighted,
    );
    pty.send(b"\x1b[A");
    pty.wait_screen(
        &format!("{case}: the highlight gone after a key"),
        DEADLINE,
        plain,
    );
    // The release of the ended drag neither clicks nor copies.
    pty.send(format!("\x1b[<0;{x1};{y}m").as_bytes());
    pty.send(press_and_drag.as_bytes());
    pty.wait_screen(
        &format!("{case}: {CLICKED_TAB:?} highlighted while dragged over"),
        DEADLINE,
        highlighted,
    );
    assert!(
        !contains(&pty.output(), b"\x1b]52;"),
        "{case}: a drag a key ended was copied"
    );
    let osc = format!("\x1b]52;c;{CLICKED_TAB_BASE64}\x1b\\");
    assert!(
        !contains(&pty.output(), osc.as_bytes()),
        "{case}: copied before the release"
    );
    pty.send(format!("\x1b[<0;{x1};{y}m").as_bytes());
    let deadline = Instant::now() + DEADLINE;
    while !contains(&pty.output(), osc.as_bytes()) {
        assert!(
            Instant::now() < deadline,
            "{case}: no OSC 52 carrying {CLICKED_TAB:?} after the release\n{}",
            pty.screen()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    pty.wait_screen(
        &format!("{case}: the highlight gone and the copy noted after the release"),
        DEADLINE,
        |s| plain(s) && s.contents().contains("copied 4 chars (OSC 52)"),
    );
}

/// The line, with the mouse released.
fn line_without_mouse(s: &vt100::Screen) -> bool {
    on_line_once(s) && no_mouse(s)
}

/// The line has come up, before any full screen: no mouse yet.
fn line_up_without_mouse(s: &vt100::Screen) -> bool {
    on_line(s) && no_mouse(s)
}

/// The dashboard up without the mouse (`HEPH_NO_MOUSE`).
fn dashboard_without_mouse(s: &vt100::Screen) -> bool {
    on_dashboard(s) && no_mouse(s)
}

/// Paused for the named target, with the mouse released: a target that holds
/// the terminal gets it without heph's mouse reports.
fn paused_without_mouse(s: &vt100::Screen) -> bool {
    paused_for_target(s) && no_mouse(s)
}

fn finished_dashboard_captured(s: &vt100::Screen) -> bool {
    on_finished_dashboard(s) && mouse_captured(s)
}

/// The mouse is captured only while a full screen is up.
///
/// It is on after Tab: button events, with motion while a button is down, in the
/// SGR encoding. It is off on the line, after esc, while a target holds the
/// terminal, after ctrl-c and once heph is gone. heph never asks for tracking of
/// all motion (`?1003h`). `HEPH_NO_MOUSE=1` keeps the mouse off throughout.
///
/// A drag over a tab label copies its text and does not click it. A click on it,
/// as a terminal encodes it, makes that tab active.
#[test]
fn mouse_capture_only_on_full_screens() {
    struct Case {
        name: &'static str,
        env: &'static [(&'static str, &'static str)],
        /// Played after the line is up, with the mouse not yet captured.
        steps: &'static [Step<'static>],
        /// Then a click on a tab label, when set.
        click: bool,
        /// Then these, to the end.
        rest: &'static [Step<'static>],
        /// Whether the mouse may ever be captured.
        mouse: bool,
    }
    const OPEN: &[Step<'static>] = &[
        Step::Keys(TAB),
        Step::Until("the dashboard, mouse captured", dashboard_captured),
    ];
    let cases = [
        Case {
            name: "tab, a click, esc",
            env: &[],
            steps: OPEN,
            click: true,
            rest: &[
                Step::Keys(ESC),
                Step::Until("the line, mouse released", line_without_mouse),
                Step::OpenGate,
            ],
            mouse: true,
        },
        Case {
            name: "a target holds the terminal",
            env: &[],
            steps: OPEN,
            click: false,
            rest: &[
                Step::OpenGate,
                Step::Until("the target, mouse released", paused_without_mouse),
                Step::Until(
                    "the finished dashboard, mouse captured again",
                    finished_dashboard_captured,
                ),
                Step::Keys(b"q"),
            ],
            mouse: true,
        },
        Case {
            name: "ctrl-c on the dashboard",
            env: &[],
            steps: OPEN,
            click: false,
            rest: &[Step::Keys(CTRL_C), Step::Keys(CTRL_C), Step::OpenGate],
            mouse: true,
        },
        Case {
            name: "HEPH_NO_MOUSE=1",
            env: &[("HEPH_NO_MOUSE", "1")],
            steps: &[
                Step::Keys(TAB),
                Step::Until("the dashboard", on_dashboard),
                Step::Settle,
                Step::Until("the dashboard, mouse not captured", dashboard_without_mouse),
                Step::Keys(ESC),
                Step::Until("the line", line_without_mouse),
            ],
            click: false,
            rest: &[Step::OpenGate],
            mouse: false,
        },
    ];
    each_case(
        &cases,
        |c| c.name,
        |case| {
            let mut g = Gated::start("", case.env);
            g.play(&[Step::Until(
                "the line, mouse not captured",
                line_up_without_mouse,
            )]);
            g.play(case.steps);
            if case.click {
                drag_copy_tab(&g.pty, case.name);
                click_tab(&g.pty, case.name);
            }
            g.play(case.rest);
            g.exit();
            assert_restored(&g.pty, case.name);
            let out = g.pty.output();
            assert!(
                !contains(&out, b"\x1b[?1003h"),
                "{}: any-motion tracking was asked for",
                case.name
            );
            assert_eq!(
                contains(&out, b"\x1b[?1002h"),
                case.mouse,
                "{}: whether the mouse was ever captured",
                case.name
            );
            // The capture also turns alternate scroll off, so no terminal
            // turns the wheel into ↑/↓ on the full screen.
            assert_eq!(
                contains(&out, b"\x1b[?1007l"),
                case.mouse,
                "{}: whether alternate scroll was turned off",
                case.name
            );
        },
    );
}

/// `//pkg:chatty` prints [`CHATTY_LINES`] numbered lines and waits on the
/// gate. Sixty targets wait on it, so the list is taller than the window. The Log
/// is longer than its pane.
fn scrolling_build(gate: &std::path::Path) -> String {
    let mut b = format!(
        concat!(
            "target(name = \"chatty\", driver = \"bash\", cache = False, run = [\"trap '' INT TERM\",",
            " \"i=1; while [ $i -le {n} ]; do echo scroll-line-$i; i=$((i+1)); done\",",
            " \"while [ ! -e {gate} ]; do sleep 0.1; done\"])\n",
        ),
        n = CHATTY_LINES,
        gate = gate.display(),
    );
    let mut deps = String::new();
    for i in 0..60 {
        b.push_str(&format!(
            "target(name = \"f{i:02}\", driver = \"bash\", cache = False, run = \"true\", deps = {{\"c\": \":chatty\"}})\n"
        ));
        deps.push_str(&format!("\"f{i:02}\": \":f{i:02}\", "));
    }
    b.push_str(&format!(
        "target(name = \"sum\", driver = \"bash\", cache = False, run = \"true\", deps = {{{deps}}})\n"
    ));
    b
}

const CHATTY_LINES: u32 = 200;

/// The list's `first–last of total` range, while the dashboard is up.
fn list_range(s: &vt100::Screen) -> Option<(usize, usize)> {
    rows_of(s).find_map(|r| {
        let (before, after) = r.split_once('–')?;
        let first = before
            .rsplit(|c: char| !c.is_ascii_digit())
            .next()?
            .parse()
            .ok()?;
        let (last, _) = after.split_once(" of ")?;
        Some((first, last.trim().parse().ok()?))
    })
}

/// The address on the list's selected (`▸`) row.
fn selected_addr(s: &vt100::Screen) -> Option<String> {
    rows_of(s)
        .find(|r| r.trim_start().starts_with('▸'))
        .and_then(|r| {
            r.split_whitespace()
                .find(|w| w.starts_with("//"))
                .map(str::to_owned)
        })
}

/// Whether a row ends with chatty's line `n` (not a longer number).
fn shows_line(s: &vt100::Screen, n: u32) -> bool {
    let line = format!("scroll-line-{n}");
    rows_of(s).any(|r| r.trim_end().ends_with(&line))
}

/// One wheel step (SGR button 64 up, 65 down) over cell `(row, col)`.
fn wheel_at(pty: &common::pty::Pty, row: u16, col: u16, down: bool) {
    let button = if down { 65 } else { 64 };
    let (x, y) = (col + 1, row + 1);
    pty.send(format!("\x1b[<{button};{x};{y}M").as_bytes());
}

/// The wheel, as a terminal encodes it, scrolls what is under it. On the list it
/// moves the window, and the selection stays on its row while that row is on
/// screen. On the Log tab, up scrolls back and stops following.
#[test]
fn wheel_scrolls_the_view() {
    let mut g = Gated::start_build(scrolling_build, "", &[], "//pkg:sum");
    g.play(&[
        Step::Until("the line", on_line),
        Step::Keys(TAB),
        Step::Until("the dashboard, mouse captured", dashboard_captured),
        // The dashboard lists every target, not only the one matched, so
        // the list is taller than the window.
        Step::Until("a list taller than the window", |s| {
            rows_of(s).any(|r| r.contains(" of ") && r.trim_end().ends_with(" ↓"))
        }),
    ]);
    // Select a row in the middle of the window. One click selects it, and a
    // second one would open it.
    let pick = g
        .pty
        .with_screen(|s| {
            rows_of(s)
                .filter_map(|r| {
                    r.split_whitespace()
                        .find(|w| w.starts_with("//pkg:f"))
                        .map(str::to_owned)
                })
                .nth(10)
        })
        .unwrap_or_else(|| panic!("ten fillers on the list\n{}", g.pty.screen()));
    let pick = pick.as_str();
    let (row, col) = g
        .pty
        .with_screen(|s| find_cell(s, pick))
        .expect("on screen");
    let (x, y) = (col + 3, row + 1);
    g.pty
        .send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    g.pty
        .wait_screen(&format!("{pick} selected"), DEADLINE, |s| {
            selected_addr(s).as_deref() == Some(pick)
        });
    let before = g.pty.with_screen(list_range).expect("a range");
    wheel_at(&g.pty, row, col, true);
    g.pty.wait_screen("the list scrolled down", DEADLINE, |s| {
        list_range(s).is_some_and(|r| r.0 > before.0)
    });
    assert_eq!(
        g.pty.with_screen(selected_addr).as_deref(),
        Some(pick),
        "the wheel moved the selection off a row still on screen\n{}",
        g.pty.screen()
    );
    wheel_at(&g.pty, row, col, false);
    g.pty.wait_screen("the list scrolled back", DEADLINE, |s| {
        list_range(s) == Some(before)
    });

    // With chatty selected, `l` opens its Log, which follows the end.
    let chatty = "//pkg:chatty";
    let (row, col) = g
        .pty
        .with_screen(|s| find_cell(s, chatty))
        .expect("chatty on the list");
    let (x, y) = (col + 3, row + 1);
    g.pty
        .send(format!("\x1b[<0;{x};{y}M\x1b[<0;{x};{y}m").as_bytes());
    g.pty.wait_screen("chatty selected", DEADLINE, |s| {
        selected_addr(s).as_deref() == Some(chatty)
    });
    g.pty.send(b"l");
    // Wait for `● following`, which only the Log pane shows. The list's LAST
    // LINE column also ends with the last line. A wheel step sent while the
    // list is still up reaches the pane before it has read anything.
    g.pty.wait_screen("the Log at its end", DEADLINE, |s| {
        rows_of(s).any(|r| r.contains("● following")) && shows_line(s, CHATTY_LINES)
    });
    let first = g
        .pty
        .with_screen(|s| (1..=CHATTY_LINES).find(|&n| shows_line(s, n)))
        .expect("a line in view");
    wheel_at(&g.pty, 20, 20, false);
    g.pty.wait_screen("the Log three lines up", DEADLINE, |s| {
        !shows_line(s, CHATTY_LINES) && shows_line(s, first - 3)
    });
    wheel_at(&g.pty, 20, 20, true);
    g.pty.wait_screen("the Log back down", DEADLINE, |s| {
        shows_line(s, CHATTY_LINES)
    });

    g.play(&[Step::Keys(CTRL_C), Step::Keys(CTRL_C), Step::OpenGate]);
    g.exit();
    assert_restored(&g.pty, "wheel");
}

const ENTER: &[u8] = b"\r";
/// What the line says while Y stands: Y approves every later request too.
const AUTO_APPROVING: &str = "auto-approving (Y)";
/// What the line says while N stands: N rejects every later request too.
const AUTO_REJECTING: &str = "auto-rejecting (N)";

/// Three approval-gated dependencies of `//pkg:sum`, the run's named target.
/// The notice of `//pkg:one` is ready at once and carries control bytes (a
/// colour, a bell, a screen clear). The notice of `//pkg:two` takes a second
/// more, so the two queue in that order. `//pkg:three` asks only once the gate
/// is open.
fn approval_build(gate: &std::path::Path) -> String {
    format!(
        concat!(
            "target(name = \"gate\", driver = \"bash\", cache = False,",
            " run = [\"trap '' INT TERM\", \"while [ ! -e {gate} ]; do sleep 0.1; done\"])\n",
            "target(name = \"plan_ctl\", driver = \"bash\", cache = False, out = \"plan.txt\",",
            " run = \"printf 'deploy \\\\033[31mALERT\\\\033[0m bell\\\\007 \\\\033[2J end\\\\n' > $OUT\")\n",
            "target(name = \"plan\", driver = \"bash\", cache = False, out = \"plan.txt\",",
            " deps = {{\"after\": \":plan_ctl\"}},",
            " run = [\"sleep 1\", \"echo 'push api:prod' > $OUT\"])\n",
            "target(name = \"one\", driver = \"bash\", cache = False, run = \"true\",",
            " deps = {{\"plan\": \":plan_ctl\"}},",
            " approval = {{\"required\": True, \"notice\": [\"plan\"]}})\n",
            "target(name = \"two\", driver = \"bash\", cache = False, run = \"true\",",
            " deps = {{\"plan\": \":plan\"}},",
            " approval = {{\"required\": True, \"notice\": [\"plan\"]}})\n",
            "target(name = \"three\", driver = \"bash\", cache = False, run = \"true\",",
            " deps = {{\"plan\": \":plan\", \"gate\": \":gate\"}},",
            " approval = {{\"required\": True, \"notice\": [\"plan\"]}})\n",
            "target(name = \"sum\", driver = \"bash\", cache = False, run = [\"echo {out}\"],",
            " deps = {{\"one\": \":one\", \"two\": \":two\", \"three\": \":three\"}})\n",
        ),
        gate = gate.display(),
        out = TARGET_OUT,
    )
}

/// The approval view's notice-tab row (`◂ esc  ✦ //x  │  plan   1 of 2
/// pending`), while the view is up.
fn approval_tabs(s: &vt100::Screen) -> Option<String> {
    if !s.alternate_screen() {
        return None;
    }
    rows_of(s).find(|r| r.contains("◂ esc"))
}

/// The view shows `addr`'s request, with `status` on the right of its tab
/// row: `1 of 2 pending`, or the decision just taken.
fn viewing(s: &vt100::Screen, addr: &str, status: &str) -> bool {
    approval_tabs(s).is_some_and(|r| r.contains(&format!("{addr} ")) && r.contains(status))
}

/// The decision keys' hint is drawn yellow: the lockout is over.
fn decision_armed(s: &vt100::Screen) -> bool {
    approval_tabs(s).is_some()
        && find_cell(s, "y approve")
            .and_then(|(row, col)| s.cell(row, col))
            .is_some_and(|c| c.fgcolor() == vt100::Color::Idx(3))
}

/// The line's prompt row names `addr`, the oldest pending request.
fn prompted_for(s: &vt100::Screen, addr: &str, pending: &str) -> bool {
    !s.alternate_screen()
        && rows_of(s).any(|r| r.contains(&format!("approval required: {addr}{pending}")))
}

/// The line, saying Y stands.
fn line_auto_approving(s: &vt100::Screen) -> bool {
    on_line(s) && count_rows(s, AUTO_APPROVING) == 1
}

/// The dashboard, its list led by both requests' `✦` rows.
fn dashboard_with_requests(s: &vt100::Screen) -> bool {
    on_dashboard(s) && count_rows(s, "awaits approval") == 2
}

/// The rows of the run's scrollback that record a decision, once heph has
/// exited. Only the run's own log prints them.
fn decision_lines(pty: &common::pty::Pty) -> Vec<String> {
    pty.rows()
        .into_iter()
        .filter(|r| r.contains("approved //pkg:") || r.contains("rejected //pkg:"))
        .collect()
}

/// Type `key` every 20 ms for `for_ms`.
fn hold_key(pty: &common::pty::Pty, key: &[u8], for_ms: u64) {
    let started = Instant::now();
    while started.elapsed() < Duration::from_millis(for_ms) {
        pty.send(key);
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// The approval view decides the request it shows, and returns to the screen
/// that opened it.
///
/// - y, once the lockout is over, approves the request on screen. The tab row
///   shows the decision briefly, then the next request with its own lockout.
/// - Y approves that request, and the one that arrives later. The view closes,
///   and the line and the dashboard's title row say `auto-approving (Y)` while
///   the build runs.
/// - Each decision is one scrollback line. It names the notices that were read,
///   and says `notices not read` for the ones that Y decided.
/// - The control bytes of a notice reach the screen as text, never as a colour.
#[test]
fn approval_view_decides_and_returns() {
    struct Case {
        name: &'static str,
        /// From the line's prompt to the view.
        open: &'static [Step<'static>],
        /// The screen that opened the view, once it has closed: Y stands.
        origin: fn(&vt100::Screen) -> bool,
        /// From there back to the line.
        back: &'static [Step<'static>],
    }
    let cases = [
        Case {
            name: "from the line",
            open: &[Step::Keys(ENTER)],
            origin: line_auto_approving,
            back: &[],
        },
        Case {
            name: "from the dashboard",
            open: &[
                Step::Keys(TAB),
                Step::Until("the dashboard, with the requests", dashboard_with_requests),
                Step::Keys(b"v"),
            ],
            // The dashboard's title row says that Y stands.
            origin: |s| on_dashboard(s) && count_rows(s, AUTO_APPROVING) == 1,
            back: &[
                Step::Keys(ESC),
                Step::Until("the line, Y standing", line_auto_approving),
            ],
        },
    ];
    let run = |case: &Case| {
        let mut g = Gated::start_build(approval_build, "", &[], "//pkg:sum");
        g.pty
            .wait_screen("two requests on the line", DEADLINE, |s| {
                prompted_for(s, "//pkg:one", " · 2 pending")
            });
        g.play(case.open);
        g.pty.wait_screen("the view, on the oldest", DEADLINE, |s| {
            viewing(s, "//pkg:one", "1 of 2 pending")
        });
        g.pty
            .wait_screen("the decision keys, armed", DEADLINE, decision_armed);
        // The notice is on screen as text: its escape draws no colour, and
        // its bell and screen clear leave the row whole.
        g.pty.with_screen(|s| {
            let (row, col) = find_cell(s, "ALERT").expect("the notice's text on screen");
            let row_text = rows_of(s).nth(usize::from(row)).unwrap_or_default();
            assert!(
                row_text.contains("deploy") && row_text.contains("end"),
                "{}: the notice's row was cut: {row_text:?}",
                case.name
            );
            let fg = s.cell(row, col).map(vt100::Cell::fgcolor);
            assert_ne!(
                fg,
                Some(vt100::Color::Idx(1)),
                "{}: the notice's escape coloured it",
                case.name
            );
        });
        g.pty.send(b"y");
        g.pty.wait_screen("the decision, flashed", DEADLINE, |s| {
            viewing(s, "//pkg:one", "✓ approved //pkg:one")
        });
        g.pty.wait_screen("the next request", DEADLINE, |s| {
            viewing(s, "//pkg:two", "1 of 1 pending")
        });
        g.pty
            .wait_screen("its decision keys, armed", DEADLINE, decision_armed);
        g.pty.send(b"Y");
        g.pty.wait_screen("Y, flashed", DEADLINE, |s| {
            viewing(s, "//pkg:two", "✓ approved //pkg:two")
        });
        // No request is left, so the view closes to the screen that opened
        // it, which says that Y stands.
        g.pty
            .wait_screen("the screen that opened it", DEADLINE, case.origin);
        g.play(case.back);
        assert!(
            g.pty
                .with_screen(|s| count_rows(s, "approval required") == 0),
            "{}: a prompt row with nothing pending\n{}",
            case.name,
            g.pty.screen()
        );
        // The third asks after Y, so it is approved as it arrives, without a
        // prompt.
        g.play(&[Step::OpenGate]);
        let ended = g.exit();
        assert_eq!(
            ended,
            common::pty::Ended::Code(0),
            "{}: the build failed\n{}",
            case.name,
            g.pty.seen()
        );
        assert!(
            !g.pty.seen().contains("approval required: //pkg:three"),
            "{}: //pkg:three prompted under Y\n{}",
            case.name,
            g.pty.seen()
        );
        assert_restored(&g.pty, case.name);
        let lines = decision_lines(&g.pty);
        let expect: [(&str, &[&str]); 3] = [
            (
                "✓ approved //pkg:one · by key (y) after ",
                &[" · read plan"],
            ),
            (
                "✓ approved //pkg:two · by standing approval (Y) after ",
                &[" · notices not read"],
            ),
            (
                "✓ approved //pkg:three · by standing approval (Y) after ",
                &[" · notices not read"],
            ),
        ];
        assert_eq!(
            lines.len(),
            expect.len(),
            "{}: one line per decision: {lines:?}",
            case.name
        );
        for (head, tails) in expect {
            let line = lines
                .iter()
                .find(|l| l.contains(head))
                .unwrap_or_else(|| panic!("{}: no `{head}` line in {lines:?}", case.name));
            for tail in tails {
                assert!(
                    line.ends_with(tail),
                    "{}: `{line}` does not end `{tail}`",
                    case.name
                );
            }
        }
    };
    each_case(&cases, |c| c.name, run);
}

/// A decision key that is held down decides nothing. A stream of Y, then of N,
/// as the view opens on two pending requests leaves both pending. A stream of y
/// right after a decision leaves the next request pending. The presses are
/// dropped, not queued until the lockout ends.
///
/// Esc leaves the request pending and the build waiting for it. N then rejects
/// it, and the build fails with a report that names the rejection.
#[test]
fn held_keys_decide_nothing() {
    let mut g = Gated::start_build(approval_build, "", &[], "//pkg:sum");
    g.pty
        .wait_screen("two requests on the line", DEADLINE, |s| {
            prompted_for(s, "//pkg:one", " · 2 pending")
        });
    // The presses run from before the first frame of the view to 0.25 s after
    // it. The 0.5 s lockout starts at that frame, so all of them are inside it.
    // The other 0.25 s is for a loaded runner that reads the presses late.
    g.pty.send(ENTER);
    hold_key(&g.pty, b"Y", 125);
    hold_key(&g.pty, b"N", 125);
    g.pty.wait_screen("the view, armed", DEADLINE, |s| {
        viewing(s, "//pkg:one", "1 of 2 pending") && decision_armed(s)
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        g.pty
            .with_screen(|s| viewing(s, "//pkg:one", "1 of 2 pending")),
        "held Y/N decided something\n{}",
        g.pty.screen()
    );
    // Decide one request, then hold y while the tab row shows the decision. The
    // next request has its own lockout, and no press before its end decides it.
    g.pty.send(b"y");
    g.pty.wait_screen("the decision, flashed", DEADLINE, |s| {
        viewing(s, "//pkg:one", "✓ approved //pkg:one")
    });
    hold_key(&g.pty, b"y", 400);
    g.pty.wait_screen("the next request, armed", DEADLINE, |s| {
        viewing(s, "//pkg:two", "1 of 1 pending") && decision_armed(s)
    });
    std::thread::sleep(Duration::from_millis(400));
    assert!(
        g.pty
            .with_screen(|s| viewing(s, "//pkg:two", "1 of 1 pending")),
        "a held y was queued for the next request\n{}",
        g.pty.screen()
    );
    // Esc goes back to the line. The request is still pending, and the build
    // waits.
    g.pty.send(ESC);
    g.pty
        .wait_screen("the line, still prompting", DEADLINE, |s| {
            prompted_for(s, "//pkg:two", " · enter to review")
        });
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        common::alive(g.pty.pid())
            && g.pty
                .with_screen(|s| prompted_for(s, "//pkg:two", " · enter to review")),
        "the build stopped waiting after esc\n{}",
        g.pty.screen()
    );
    // N rejects it, and stands for later requests. The build fails on it, its
    // report names the rejection, and the exit code is a failure's.
    g.pty.send(ENTER);
    g.pty.wait_screen("the view, armed", DEADLINE, |s| {
        viewing(s, "//pkg:two", "1 of 1 pending") && decision_armed(s)
    });
    g.pty.send(b"N");
    g.pty.wait_screen("the line, N standing", DEADLINE, |s| {
        on_line(s) && count_rows(s, AUTO_REJECTING) == 1
    });
    g.play(&[Step::OpenGate]);
    let ended = g.exit();
    let common::pty::Ended::Code(code) = ended else {
        panic!("held keys: {ended:?}\n{}", g.pty.seen());
    };
    assert!(
        code != 0 && code != 130,
        "a rejection must fail the build, neither pass nor abort it: {code}\n{}",
        g.pty.seen()
    );
    assert!(
        g.pty.seen().contains("approval denied for //pkg:two"),
        "the report does not name the rejection\n{}",
        g.pty.seen()
    );
    assert_restored(&g.pty, "held keys");
    // Only the single presses decided: y approved //pkg:one, which a held N
    // would have rejected. N rejected //pkg:two, and also //pkg:three if it
    // asked before the build stopped.
    let lines = decision_lines(&g.pty);
    let approved: Vec<&String> = lines.iter().filter(|l| l.contains("✓ approved")).collect();
    assert_eq!(approved.len(), 1, "a held key approved: {lines:?}");
    assert!(
        approved[0].contains("✓ approved //pkg:one · by key (y)"),
        "y decided other than what it was pressed for: {lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("✗ rejected //pkg:two · by standing rejection (N)")),
        "no rejection line for //pkg:two: {lines:?}"
    );
}

/// Longer than the gap between a request's two rings.
const BELL_SETTLE: Duration = Duration::from_millis(600);

/// `heph session attach <arg>` on a terminal of its own, with the run's
/// `HOME`, drawing its first frame.
fn attach(g: &Gated, home: &str, arg: &str) -> common::pty::Pty {
    let pty = common::pty::Pty::spawn(
        &Dist::locate(),
        g.ws.root(),
        &["session", "attach", arg],
        &[("HOME", home)],
    );
    common::wait_until("the attached TUI to engage", DEADLINE, || {
        pty.dsr_queries() > 0
    });
    pty
}

/// A viewer's terminal neither rang nor got a notification.
fn assert_silent(pty: &common::pty::Pty, who: &str) {
    assert_eq!(
        (pty.bells(), pty.notifications()),
        (0, Vec::<String>::new()),
        "{who} alerted\n{}",
        pty.seen()
    );
}

/// What the run's terminal is told for `//pkg:one`, then `//pkg:two`.
const NOTIFIED: [&str; 2] = [
    "heph: approval required: //pkg:one",
    "heph: approval required: //pkg:two · 2 pending",
];

/// Each request that joins the run's approval queue rings the run's terminal
/// twice. The first ring comes with a desktop notification that names the
/// request. It is an OSC 9 here, because the harness's terminal is not kitty,
/// Ghostty or WezTerm.
///
/// Nothing else rings: not a request that is still pending, not a notice with a
/// bell byte as it is read, and not a request that a standing Y decides. A
/// terminal that is attached to the running session shows the prompt but neither
/// rings nor notifies. The same holds for one that replays the session after its
/// end.
#[test]
fn approval_requests_ring_only_the_run_terminal() {
    // One HOME for the run and its viewers: where sessions are recorded.
    let home_dir = tempfile::tempdir().expect("home");
    let home = home_dir.path().to_str().expect("utf-8 home").to_owned();
    let mut g = Gated::start_build(approval_build, "", &[("HOME", &home)], "//pkg:sum");
    g.pty.wait_screen("//pkg:one alone", DEADLINE, |s| {
        prompted_for(s, "//pkg:one", " · enter to review")
    });
    common::wait_until("//pkg:one's two rings", DEADLINE, || g.pty.bells() >= 2);
    g.pty.wait_screen("//pkg:two behind it", DEADLINE, |s| {
        prompted_for(s, "//pkg:one", " · 2 pending")
    });
    common::wait_until("//pkg:two's two rings", DEADLINE, || g.pty.bells() >= 4);
    std::thread::sleep(BELL_SETTLE);
    assert_eq!(g.pty.bells(), 4, "two rings per request\n{}", g.pty.seen());
    assert_eq!(g.pty.notifications(), NOTIFIED, "one per request");

    // The shell replaced itself with heph (`exec`), so the PTY's child is the
    // run.
    let mut live = attach(&g, &home, &g.pty.pid().to_string());
    // The viewer is the dashboard. The request is a row there, and the viewer
    // cannot decide it.
    live.wait_screen("the viewer's approval row", DEADLINE, |s| {
        s.alternate_screen()
            && rows_of(s).any(|r| r.contains("//pkg:one") && r.contains("awaits approval"))
            && rows_of(s).any(|r| r.contains("v review approval") && r.contains("q detach"))
    });
    std::thread::sleep(BELL_SETTLE);
    assert_silent(&live, "the viewer");

    // The notice of //pkg:one carries a bell byte: on screen, it is text.
    g.pty.send(ENTER);
    g.pty.wait_screen("the view, armed", DEADLINE, |s| {
        viewing(s, "//pkg:one", "1 of 2 pending") && decision_armed(s)
    });
    g.pty.send(b"Y");
    g.pty
        .wait_screen("the line, Y standing", DEADLINE, line_auto_approving);
    // The third asks after Y, so it is approved as it arrives and never queued.
    g.play(&[Step::OpenGate]);
    assert_eq!(g.exit(), common::pty::Ended::Code(0), "{}", g.pty.seen());
    assert_eq!(
        g.pty.bells(),
        4,
        "rang after the second request\n{}",
        g.pty.seen()
    );
    assert_eq!(g.pty.notifications(), NOTIFIED, "notified again");

    live.send(b"q");
    assert_eq!(
        live.wait_exit(DEADLINE),
        common::pty::Ended::Code(0),
        "{}",
        live.seen()
    );
    assert_silent(&live, "the viewer");

    let ids: Vec<String> = std::fs::read_dir(common::session::sessions_dir(home.as_ref()))
        .expect("the sessions dir")
        .map(|e| {
            e.expect("a session")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let [id] = ids.as_slice() else {
        panic!("one session recorded: {ids:?}");
    };
    let mut replay = attach(&g, &home, id);
    replay.wait_for(&format!("session {id}"), DEADLINE);
    std::thread::sleep(BELL_SETTLE);
    replay.send(b"q");
    replay.wait_exit(DEADLINE);
    assert_silent(&replay, "the replay");
}

struct Session {
    status_success: bool,
    /// Whether the [`Interact`] marker was seen, and so the keystroke sent. It
    /// tells a run that ignored Ctrl-C from a run that ended before one was
    /// sent.
    sent_input: bool,
    /// Every byte the child wrote to the pty.
    raw: Vec<u8>,
    /// The screens as rendered after each read, one after the other. So an
    /// assertion sees text that was painted into cells at some point, not text
    /// that only passed through as bytes.
    rendered: String,
}

impl Session {
    fn report(&self) -> String {
        format!(
            "--- rendered screens ---\n{}\n--- raw (lossy) ---\n{}",
            self.rendered,
            String::from_utf8_lossy(&self.raw)
        )
    }
}

fn run_in_pty(dist: &Dist, cwd: &std::path::Path, args: &[&str]) -> Session {
    run_in_pty_typing(dist, cwd, args, None, DEADLINE)
}

/// Input for the running child: once `marker` shows up in its output, `send` is
/// written to the pty, one time. With a marker instead of a sleep, the keystroke
/// comes when the run has reached the state under test.
struct Interact {
    marker: String,
    send: Vec<u8>,
}

/// `run_in_pty`, plus the ability to type at the child and its own deadline.
///
/// The reader thread writes the keystroke. It already owns the pty writer, to
/// answer the TUI's cursor queries, and `take_writer` gives out only one.
fn run_in_pty_typing(
    dist: &Dist,
    cwd: &std::path::Path,
    args: &[&str],
    interact: Option<Interact>,
    deadline: Duration,
) -> Session {
    let home = tempfile::tempdir().expect("home tempdir");
    let mut cmd = CommandBuilder::new(dist.heph());
    for arg in args {
        cmd.arg(arg);
    }
    drive_pty(cmd, cwd, home.path(), interact, deadline)
}

/// `heph <args> | cat`, run in a pty. heph's stderr is the terminal, and its
/// stdout is a pipe into a reader that prints to that same terminal, as in
/// `heph q //p | grep x`.
fn run_in_pty_piped(dist: &Dist, cwd: &std::path::Path, args: &[&str]) -> Session {
    let home = tempfile::tempdir().expect("home tempdir");
    let mut cmd = CommandBuilder::new("sh");
    cmd.arg("-c");
    cmd.arg("\"$0\" \"$@\" | cat");
    cmd.arg(dist.heph());
    for arg in args {
        cmd.arg(arg);
    }
    drive_pty(cmd, cwd, home.path(), None, DEADLINE)
}

fn drive_pty(
    mut cmd: CommandBuilder,
    cwd: &std::path::Path,
    home: &std::path::Path,
    interact: Option<Interact>,
    deadline: Duration,
) -> Session {
    const ROWS: u16 = 40;
    const COLS: u16 = 140;

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: ROWS,
            cols: COLS,
            pixel_width: 0,
            pixel_height: 0,
        })
        .expect("open pty");

    cmd.cwd(cwd);
    cmd.env("HOME", home);
    cmd.env("HEPH_CWD", cwd);
    cmd.env("HEPH_NO_SELF_UPDATE", "1");
    cmd.env("HEPH_DISABLE_TELEMETRY", "1");
    cmd.env("RUST_BACKTRACE", "1");
    // crossterm needs a terminfo-resolvable TERM; the CI runner's inherited
    // value may be `dumb` or unset.
    cmd.env("TERM", "xterm-256color");

    let mut child = pair.slave.spawn_command(cmd).expect("spawn under pty");
    // Drop the slave handle so the reader sees EOF once the child exits.
    // Otherwise this process keeps the write end open.
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().expect("clone pty reader");
    let mut writer = pair.master.take_writer().expect("take pty writer");
    let captured = Arc::new(Mutex::new((Vec::<u8>::new(), String::new())));
    let sink = Arc::clone(&captured);
    let sent_input = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sent_flag = Arc::clone(&sent_input);
    let pump = std::thread::spawn(move || {
        let mut parser = common::pty::parser(ROWS, COLS);
        let mut buf = [0u8; 8192];
        // A pty is a pipe, not a terminal: nothing on this end answers queries.
        // The TUI asks where the cursor is (DSR) when it sets up its inline
        // viewport, and blocks until the terminal replies. So a harness that only
        // reads would deadlock the child. `tail` carries bytes from one read to
        // the next, because a query can be split between two (see
        // `take_dsr_queries`).
        let mut tail = Vec::<u8>::new();
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(chunk) = buf.get(..n) else { break };
                    parser.process(chunk);

                    tail.extend_from_slice(chunk);
                    for _ in 0..common::take_dsr_queries(&mut tail) {
                        if writer.write_all(common::DSR_REPLY).is_err() || writer.flush().is_err() {
                            break;
                        }
                    }

                    let screen = parser.screen().contents();
                    let mut guard = sink.lock().expect("capture lock");
                    guard.0.extend_from_slice(chunk);
                    guard.1.push_str(&screen);
                    guard.1.push('\n');

                    // Search everything captured so far, not only this chunk,
                    // because two reads can split the marker.
                    if let Some(it) = interact.as_ref()
                        && !sent_flag.load(std::sync::atomic::Ordering::Relaxed)
                        && contains(&guard.0, it.marker.as_bytes())
                    {
                        sent_flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        drop(writer.write_all(&it.send).and_then(|()| writer.flush()));
                    }
                }
            }
        }
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait().expect("wait on pty child") {
            Some(status) => break Some(status),
            None => {
                if started.elapsed() > deadline {
                    child.kill().expect("kill timed-out pty child");
                    break None;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };

    // The child is gone. Dropping the master closes the read end, so the pump
    // thread finishes and every byte it captured is visible here.
    drop(pair.master);
    assert!(pump.join().is_ok(), "pty reader thread panicked");

    let exited = status.is_some();
    let guard = captured.lock().expect("capture lock");
    let session = Session {
        status_success: status.is_some_and(|s| s.success()),
        sent_input: sent_input.load(std::sync::atomic::Ordering::Relaxed),
        raw: guard.0.clone(),
        rendered: guard.1.clone(),
    };
    assert!(
        exited,
        "child did not exit within {deadline:?}{}\n{}",
        if session.sent_input {
            " — the input this test typed was delivered and ignored"
        } else {
            ""
        },
        session.report()
    );
    session
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn last_index(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).rposition(|w| w == needle)
}

fn first_index(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// How many rows [`long_notice_build`]'s notice has.
const NOTICE_ROWS: u32 = 100;

/// `//pkg:one` needs an approval. Its notice has [`NOTICE_ROWS`] rows, `row1`,
/// `row2`, …, so it is taller than the screen.
fn long_notice_build(_gate: &std::path::Path) -> String {
    format!(
        concat!(
            "target(name = \"plan\", driver = \"bash\", cache = False, out = \"plan.txt\",",
            " run = \"for ((i = 1; i <= {n}; i++)); do echo row$i; done > $OUT\")\n",
            "target(name = \"one\", driver = \"bash\", cache = False, run = \"true\",",
            " deps = {{\"plan\": \":plan\"}},",
            " approval = {{\"required\": True, \"notice\": [\"plan\"]}})\n",
        ),
        n = NOTICE_ROWS,
    )
}

/// `bytes` in standard base64, padded: what an OSC 52 carries.
fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let byte = |i: usize| u32::from(chunk.get(i).copied().unwrap_or(0));
        let n = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for i in 0..4 {
            let sextet = (n >> (18 - 6 * i)) & 63;
            let c = if i <= chunk.len() {
                ALPHABET.get(sextet as usize).copied().unwrap_or(b'=')
            } else {
                b'='
            };
            out.push(char::from(c));
        }
    }
    out
}

/// A drag in the approval view's notice scrolls it, and copies also the rows that
/// scrolled off screen.
///
/// The drag starts on the first row. Two steps of the wheel with the button held
/// scroll the notice six rows, and the selection still starts at `row1`. The
/// pointer on the hint row, past the notice's bottom, scrolls it on to its end.
/// The release copies every row, from `row1` to the last, though they never fit
/// on one screen. The notice stays where the drag left it.
#[test]
fn a_drag_scrolls_the_approval_notice_and_copies_all_it_spans() {
    let mut g = Gated::start_build(long_notice_build, "", &[], "//pkg:one");
    g.pty.wait_screen("the request on the line", DEADLINE, |s| {
        prompted_for(s, "//pkg:one", "")
    });
    g.pty.send(ENTER);
    g.pty.wait_screen("the notice in the view", DEADLINE, |s| {
        approval_tabs(s).is_some() && find_cell(s, "row1").is_some()
    });
    let (top, col) = g
        .pty
        .with_screen(|s| find_cell(s, "row1"))
        .expect("waited for above");
    let row_at = |s: &vt100::Screen, row: u16| rows_of(s).nth(usize::from(row)).unwrap_or_default();
    let inverse_at =
        |s: &vt100::Screen, row: u16| s.cell(row, col).is_some_and(vt100::Cell::inverse);
    // SGR is 1-based. Button 0 is pressed (M) and released (m), 32 is the left
    // button moving, and 65 is a wheel step down.
    let (x, y) = (col + 1, top + 1);
    g.pty
        .send(format!("\x1b[<0;{x};{y}M\x1b[<32;{};{y}M", x + 3).as_bytes());
    g.pty
        .send(format!("\x1b[<65;{x};{y}M\x1b[<65;{x};{y}M").as_bytes());
    g.pty.wait_screen(
        "the notice scrolled six rows under the held button, selected",
        DEADLINE,
        |s| row_at(s, top).trim() == "row7" && inverse_at(s, top),
    );
    let osc_start = b"\x1b]52;";
    assert!(
        !contains(&g.pty.output(), osc_start),
        "copied before the release"
    );
    // The hint row: two rows past the notice's bottom.
    let hint_y = common::pty::ROWS;
    g.pty.send(format!("\x1b[<32;{x};{hint_y}M").as_bytes());
    let last = format!("row{NOTICE_ROWS}");
    g.pty.wait_screen(
        "the notice scrolled to its end with the pointer held past it",
        DEADLINE,
        |s| {
            find_cell(s, &last)
                .is_some_and(|(row, c)| s.cell(row, c).is_some_and(vt100::Cell::inverse))
        },
    );
    g.pty.send(format!("\x1b[<0;{x};{hint_y}m").as_bytes());
    let text = (1..=NOTICE_ROWS)
        .map(|i| format!("row{i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let osc = format!("\x1b]52;c;{}\x1b\\", base64(text.as_bytes()));
    let deadline = Instant::now() + DEADLINE;
    while !contains(&g.pty.output(), osc.as_bytes()) {
        assert!(
            Instant::now() < deadline,
            "no OSC 52 carrying row1 to {last} after the release; copied: {:?}\n{}",
            first_index(&g.pty.output(), osc_start).map(|i| {
                String::from_utf8_lossy(g.pty.output().get(i..).unwrap_or_default())
                    .chars()
                    .take(80)
                    .collect::<String>()
            }),
            g.pty.screen()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    // The notice stays at its end: its last row is on the last line, nothing is
    // highlighted, and the hint row says that text was copied.
    let shown = u32::from(common::pty::ROWS) - 6;
    let first_shown = format!("row{}", NOTICE_ROWS - shown + 1);
    g.pty.wait_screen(
        "the notice left at its end, the copy noted",
        DEADLINE,
        |s| {
            row_at(s, top).trim() == first_shown
                && !inverse_at(s, top)
                && s.contents()
                    .contains(&format!("copied {} chars", text.chars().count()))
        },
    );
    g.pty.send(b"y");
    let ended = g.exit();
    assert_eq!(
        ended,
        common::pty::Ended::Code(0),
        "the build failed\n{}",
        g.pty.seen()
    );
    assert_restored(&g.pty, "drag in the notice");
}

// --- Failure boxes: streamed or not, and what a tail does to the terminal ---
//
// If some of a failed target's bytes reached a terminal, its box has the pointer
// `(output not shown here: N lines · heph log //t)`. Otherwise the box has the
// tail of the output. Only a PTY can tell the two apart: a linked test has no
// terminal, so nothing it runs ever streams.

/// What the tty matrix runs. `//pkg:t` prints to stdout and fails. `//pkg:top`
/// fails because its dependency `//pkg:dep` fails. `//pkg:empty` prints nothing
/// and fails.
const TTY_BUILD: &str = concat!(
    "target(name = \"t\", driver = \"bash\", cache = False,",
    " run = [\"echo tty-target-line\", \"exit 1\"])\n",
    "target(name = \"s\", driver = \"bash\", cache = False,",
    " run = [\"echo run-stderr-line >&2\", \"exit 1\"])\n",
    "target(name = \"dep\", driver = \"bash\", cache = False,",
    " run = [\"echo tty-dep-line\", \"exit 1\"])\n",
    "target(name = \"top\", driver = \"bash\", cache = False,",
    " run = [\"echo tty-top-ran\"], deps = {\"dep\": [\"//pkg:dep\"]})\n",
    "target(name = \"empty\", driver = \"bash\", cache = False, run = [\"exit 1\"])\n",
    "target(name = \"nonl\", driver = \"bash\", cache = False,",
    " run = [\"printf nonl-tail\", \"exit 1\"])\n",
);

/// One script run to its end on its own terminal, over its own workspace.
/// `$OUT` names a directory for the script's redirections, outside the
/// workspace so nothing it writes can reach a target's inputs.
struct Boxed {
    pty: common::pty::Pty,
    ended: common::pty::Ended,
    files: tempfile::TempDir,
    ws: common::Workspace,
}

/// Run `script` (bash, `$HEPH` the binary) over a workspace whose `pkg/BUILD`
/// is `build`. The terminal answers cursor queries with the real position of its
/// cursor. So the inline viewport is below what was printed before it, as on a
/// real terminal, and not over it.
fn boxed(build: &str, script: &str) -> Boxed {
    boxed_while(|_| build.to_owned(), script, |_, _| {})
}

/// [`boxed`], where `build` gets the path of `$OUT`. `during` runs against the
/// terminal and `$OUT` while the script is still running.
fn boxed_while(
    build: impl FnOnce(&std::path::Path) -> String,
    script: &str,
    during: impl FnOnce(&mut common::pty::Pty, &std::path::Path),
) -> Boxed {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    let files = tempfile::tempdir().expect("files tempdir");
    ws.write("pkg/BUILD", &build(files.path()))
        .expect("write BUILD");
    let out = files.path().to_string_lossy().into_owned();
    // The workspace's HOME, so a later `ws.run` sees what this run left.
    let home = ws.home().to_string_lossy().into_owned();
    let mut pty = common::pty::Pty::script_at_cursor(
        &dist,
        ws.root(),
        script,
        &[("OUT", &out), ("HOME", &home)],
    );
    during(&mut pty, files.path());
    let ended = pty.wait_exit(DEADLINE);
    Boxed {
        pty,
        ended,
        files,
        ws,
    }
}

impl Boxed {
    /// A file the script redirected into `$OUT`, lossily decoded; "" if it
    /// never wrote one.
    fn file(&self, name: &str) -> String {
        std::fs::read(self.files.path().join(name))
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default()
    }

    /// The screen as heph left it, row by row.
    fn rows(&self) -> Vec<String> {
        self.pty.rows()
    }

    fn report(&self) -> String {
        let files: String = std::fs::read_dir(self.files.path())
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                format!("--- $OUT/{name} ---\n{}\n", self.file(&name))
            })
            .collect();
        format!(
            "ended: {:?}\n--- screen now ---\n{}\n--- every screen ---\n{}\n{files}",
            self.ended,
            self.pty.screen(),
            self.pty.seen()
        )
    }

    /// The run failed, as each of these fixtures must.
    fn assert_failed(&self) {
        assert!(
            matches!(self.ended, common::pty::Ended::Code(c) if c != 0),
            "the run was meant to fail\n{}",
            self.report()
        );
    }

    /// Whether the interactive TUI engaged: only its inline viewport asks the
    /// terminal where the cursor is.
    fn tui_engaged(&self) -> bool {
        self.pty.dsr_queries() > 0
    }
}

/// Some line of `text` is a box row showing `line` from a log tail.
fn has_tail_row(text: &str, line: &str) -> bool {
    count_tail_rows(text, line) > 0
}

/// How a box row showing `line` from a log tail ends.
fn tail_row(line: &str) -> String {
    format!("│ {line}")
}

/// How many lines of `text` are box rows showing `line` from a log tail.
fn count_tail_rows(text: &str, line: &str) -> usize {
    let row = tail_row(line);
    text.lines().filter(|l| l.contains(&row)).count()
}

/// `//pkg:t` as in [`TTY_BUILD`], and `//pkg:wait`, which runs until the
/// test creates `$OUT/open` ([`open_live_gate`]). Both are selected by
/// `-e '//pkg/...'` (an address selects one target). The run cannot end while
/// `//pkg:wait` runs. So whatever reaches the terminal before the gate opens was
/// printed during the run.
fn live_build(out: &std::path::Path) -> String {
    format!(
        concat!(
            "target(name = \"t\", driver = \"bash\", cache = False,",
            " run = [\"echo tty-target-line\", \"exit 1\"])\n",
            "target(name = \"wait\", driver = \"bash\", cache = False,",
            " run = [\"while [ ! -e {gate} ]; do sleep 0.1; done\"])\n",
        ),
        gate = out.join("open").display()
    )
}

/// Let `//pkg:wait` finish, so the run can end.
fn open_live_gate(out: &std::path::Path) {
    std::fs::write(out.join("open"), "").expect("open the gate");
}

/// Block until the file at `path` contains `needle`, or fail after
/// [`DEADLINE`].
fn wait_file_has(path: &std::path::Path, needle: &str) {
    let started = Instant::now();
    loop {
        let text = std::fs::read(path)
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default();
        if text.contains(needle) {
            return;
        }
        assert!(
            started.elapsed() < DEADLINE,
            "{} never had {needle:?} within {DEADLINE:?}\n{text}",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Some row is `line` and nothing else: the target's own bytes, as it wrote
/// them, outside any box.
fn has_bare_row(rows: &[String], line: &str) -> bool {
    rows.iter().any(|r| r == line)
}

/// A streamed target whose process failed shows its raw line as the target wrote
/// it, then one line `✗ //t · exit status 1 · heph log //t`. It has no box: no
/// tail and no pointer.
fn assert_streamed(b: &Boxed, addr: &str, line: &str) {
    let rows = b.rows();
    let told = format!("✗ {addr} · exit status 1 · heph log {addr}");
    assert!(
        rows.iter().any(|r| r.trim_end() == told),
        "{addr} streamed and its process failed, so it gets one line\n{}",
        b.report()
    );
    assert!(
        !b.pty.seen().contains("output not shown here"),
        "{addr} was told in its one line, yet it got a box\n{}",
        b.report()
    );
    assert!(
        has_bare_row(&rows, line),
        "{addr}'s own line should be on the terminal, outside the box\n{}",
        b.report()
    );
    assert!(
        !has_tail_row(&b.pty.seen(), line),
        "{addr} streamed, so its tail is not repeated in the box\n{}",
        b.report()
    );
}

/// The box of a target that did not stream: its tail, and no pointer.
fn assert_not_streamed(b: &Boxed, report: &str, addr: &str, line: &str) {
    assert!(
        has_tail_row(report, line),
        "{addr} did not stream, so its box shows its tail\n{}",
        b.report()
    );
    assert!(
        !report.contains("output not shown here"),
        "{addr} did not stream, yet its box points elsewhere\n{}",
        b.report()
    );
}

/// No pointer is in anything that reached the terminal. A check of only the final
/// screen would miss a box that scrolled off.
fn assert_no_pointer_ever(b: &Boxed) {
    assert!(
        !b.pty.seen().contains("output not shown here"),
        "a pointer reached the terminal\n{}",
        b.report()
    );
}

/// Under the TUI a requested target gets the terminal, so what it writes to
/// stderr is already on screen. When its process fails, the report is one line
/// that names `heph log`, and there is no box at the end.
#[test]
fn streamed_exec_failure_one_line_with_log_pointer() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:s"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert_streamed(&b, "//pkg:s", "run-stderr-line");
}

/// A streamed `in_place` run writes fixes and exits 1. The line for the failure
/// is printed when the process exits, before the write-back. So the fixes get a
/// line of their own below it, and the failure has no box. The terminal is
/// restored after.
#[test]
fn streamed_in_place_fixes_line_follows_the_streamed_line() {
    let build = concat!(
        "target(name = \"fix\", driver = \"bash\", cache = False,",
        " out = \"src.txt\", codegen = \"in_place\",",
        " run = [\"echo fixing-line >&2\", \"printf FIXED > $OUT\", \"exit 1\"])\n",
    );
    let b = boxed(build, r#""$HEPH" run //pkg:fix"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert_streamed(&b, "//pkg:fix", "fixing-line");
    let rows = b.rows();
    let at = |what: &dyn Fn(&str) -> bool| rows.iter().position(|r| what(r.trim_end()));
    let told = at(&|r| r == "✗ //pkg:fix · exit status 1 · heph log //pkg:fix");
    let fixes = at(&|r| r.starts_with("✗ //pkg:fix · fixes written,"));
    let (Some(told), Some(fixes)) = (told, fixes) else {
        panic!("a streamed line and a fixes line\n{}", b.report());
    };
    assert!(
        told < fixes,
        "the fixes line follows the streamed line\n{}",
        b.report()
    );
    assert!(
        rows[fixes..].iter().any(|r| r.trim() == "pkg/src.txt"),
        "the fixes line names what it wrote\n{}",
        b.report()
    );
    assert!(
        !rows.iter().any(|r| r.contains('│')),
        "no box\n{}",
        b.report()
    );
    assert_eq!(
        std::fs::read_to_string(b.ws.root().join("pkg/src.txt"))
            .ok()
            .as_deref(),
        Some("FIXED"),
        "the fixes were written back\n{}",
        b.report()
    );
    assert_restored(&b.pty, "streamed in_place fixes");
}

/// With stderr redirected, no output of the same target reaches a terminal. So
/// the box, which is in the redirected file, has its tail.
#[test]
fn redirected_output_box_has_tail() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:s 2> "$OUT/err""#);
    b.assert_failed();
    assert_not_streamed(&b, &b.file("err"), "//pkg:s", "run-stderr-line");
    assert!(
        !b.pty.seen().contains("run-stderr-line"),
        "nothing of the target's should have reached the terminal\n{}",
        b.report()
    );
}

/// Under the TUI, with stdout and stderr both a terminal, a requested target
/// streams.
#[test]
fn tty_tui_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:t"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert_streamed(&b, "//pkg:t", "tty-target-line");
}

/// In the line backend a requested target does not stream, although stdout and
/// stderr are a terminal. Only the TUI's pause and `--raw` give a target the
/// terminal. `--no-tui` picks the line backend; `TERM` does not.
///
/// The box reaches the terminal when `//pkg:t` fails, not at the end of the run.
/// `//pkg:wait`, requested beside it, holds the run open until the box is on
/// screen, so a box printed only at the end fails the test. The end of the run
/// does not print the box again.
#[test]
fn tty_no_tui_not_streamed() {
    let b = boxed_while(
        live_build,
        r#""$HEPH" run --no-tui -e '//pkg/...' --dangerously-allow-all"#,
        |pty, out| {
            pty.wait_for(&tail_row("tty-target-line"), DEADLINE);
            open_live_gate(out);
        },
    );
    b.assert_failed();
    assert!(!b.tui_engaged(), "--no-tui engaged the TUI\n{}", b.report());
    let seen = b.pty.seen();
    assert_not_streamed(&b, &seen, "//pkg:t", "tty-target-line");
    let rows = b.rows();
    assert!(
        !has_bare_row(&rows, "tty-target-line"),
        "the line backend lent the target the terminal\n{}",
        b.report()
    );
    assert_eq!(
        count_tail_rows(&rows.join("\n"), "tty-target-line"),
        1,
        "the box went out once, as it failed\n{}",
        b.report()
    );
}

/// With `heph run //t > file` and stderr a terminal, the target prints to stdout,
/// which is the file. So none of its output reaches the terminal, although the
/// TUI runs there.
#[test]
fn tty_stdout_redirected_not_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:t > "$OUT/out""#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows().join("\n");
    assert_not_streamed(&b, &rows, "//pkg:t", "tty-target-line");
    assert_no_pointer_ever(&b);
    assert!(
        b.file("out").lines().any(|l| l == "tty-target-line"),
        "the target's stdout should have gone to the file\n{}",
        b.report()
    );
}

/// With stdout a terminal and stderr redirected, a requested target does not
/// stream. The TUI is off when stderr is not a terminal, and without the TUI the
/// CLI does not give the target its stdout. So none of the target's bytes reach
/// the PTY, and the box in the stderr file has the tail.
///
/// The box is written to stderr when `//pkg:t` fails, while `//pkg:wait` still
/// holds the run open, and only then.
#[test]
fn tty_stderr_redirected_not_streamed() {
    let b = boxed_while(
        live_build,
        r#""$HEPH" run -e '//pkg/...' --dangerously-allow-all 2> "$OUT/err""#,
        |_, out| {
            wait_file_has(&out.join("err"), &tail_row("tty-target-line"));
            open_live_gate(out);
        },
    );
    b.assert_failed();
    assert!(
        !b.tui_engaged(),
        "the TUI engaged without a tty stderr\n{}",
        b.report()
    );
    let err = b.file("err");
    assert_not_streamed(&b, &err, "//pkg:t", "tty-target-line");
    assert_eq!(
        count_tail_rows(&err, "tty-target-line"),
        1,
        "the box went out once, as it failed\n{}",
        b.report()
    );
    assert!(
        !b.pty.seen().contains("tty-target-line"),
        "nothing of the target's should have reached the terminal\n{}",
        b.report()
    );
}

/// With both redirected the target does not stream, and its tail is in the stderr
/// file.
#[test]
fn tty_both_redirected_not_streamed() {
    let b = boxed(
        TTY_BUILD,
        r#""$HEPH" run //pkg:t > "$OUT/out" 2> "$OUT/err""#,
    );
    b.assert_failed();
    assert_not_streamed(&b, &b.file("err"), "//pkg:t", "tty-target-line");
}

/// With `--raw` on a terminal the target's bytes go straight to the terminal, so
/// it streams.
#[test]
fn tty_raw_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run --raw //pkg:t"#);
    b.assert_failed();
    assert_streamed(&b, "//pkg:t", "tty-target-line");
}

/// A dependency that was not requested never gets the terminal. So when it fails,
/// its tail is in its box.
#[test]
fn tty_failing_dependency_not_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:top"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows().join("\n");
    assert_not_streamed(&b, &rows, "//pkg:dep", "tty-dep-line");
    assert_no_pointer_ever(&b);
    assert!(
        !has_bare_row(&b.rows(), "tty-dep-line"),
        "a dependency's output reached the terminal raw\n{}",
        b.report()
    );
}

/// A requested target that prints nothing keeps no log. So its box has no row
/// about one: no `(no output)`, no `full log:`, no `log:`.
#[test]
fn tty_printed_nothing() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:empty"#);
    b.assert_failed();
    let rows = b.rows();
    assert!(
        rows.iter().any(|r| r.contains("✗ //pkg:empty")),
        "no box for the target\n{}",
        b.report()
    );
    for row in ["(no output)", "full log:", "log:"] {
        assert!(
            !rows.iter().any(|r| r.trim_start().starts_with(row)),
            "a target that printed nothing has no {row:?} row\n{}",
            b.report()
        );
    }
    assert!(
        !rows.iter().any(|r| r.contains("heph log //pkg:empty")),
        "nothing points at a log with nothing in it\n{}",
        b.report()
    );
}

/// A requested target streams its line, exits 0, and never writes the `out` it
/// declared. Its process did not fail, so there is no `✗ … · heph log` line. It
/// gets its box, with the pointer in place of the tail it already printed. The
/// in-process form is `crates/e2e`
/// `failure_report::streamed_then_missing_output_box_without_log`.
#[test]
fn streamed_then_missing_output_box_without_log() {
    let build = concat!(
        "target(name = \"noout\", driver = \"bash\", cache = False,",
        " out = \"never.txt\", run = [\"echo noout-line\"])\n",
    );
    let b = boxed(build, r#""$HEPH" run //pkg:noout"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows();
    assert!(
        has_bare_row(&rows, "noout-line"),
        "the target's own line should be on the terminal\n{}",
        b.report()
    );
    assert!(
        !rows.iter().any(|r| r.starts_with("✗ //pkg:noout · exit")),
        "the process went fine, yet it was told as a failed exit\n{}",
        b.report()
    );
    let seen = b.pty.seen();
    assert!(
        rows.iter().any(|r| r.trim_end() == "✗ //pkg:noout"),
        "a failure past the run gets its box\n{}",
        b.report()
    );
    assert!(
        seen.contains("never.txt"),
        "the box names the missing output\n{}",
        b.report()
    );
    assert!(
        seen.contains("(output not shown here: 1 line · heph log //pkg:noout)"),
        "the box points at the log it does not repeat\n{}",
        b.report()
    );
    assert!(
        !has_tail_row(&seen, "noout-line"),
        "the streamed line is repeated in the box\n{}",
        b.report()
    );
}

/// A requested target whose option the driver refuses never runs, so none of its
/// output reaches the terminal. It gets the full box with the refusal. There is
/// no pointer, no `✗ … · heph log` line, and no `log:` row, because it has no
/// log. The in-process form is `crates/e2e`
/// `failure_report::streamed_target_bad_option_full_box`.
#[test]
fn streamed_target_bad_option_full_box() {
    let build = concat!(
        "target(name = \"badopt\", driver = \"bash\", cache = False,",
        // A run would print `badopt-42`. The BUILD line that the box quotes
        // does not have that text, so only a run can put it on the screen.
        " timeout = \"banana\", run = [\"echo badopt-$((6 * 7))\"])\n",
    );
    let b = boxed(build, r#""$HEPH" run //pkg:badopt"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows();
    let seen = b.pty.seen();
    let header = rows
        .iter()
        .position(|r| r.trim_end() == "✗ //pkg:badopt")
        .unwrap_or_else(|| panic!("no box for //pkg:badopt\n{}", b.report()));
    assert!(
        rows.get(header + 1)
            .is_some_and(|r| r.contains("\"banana\" is not a duration")),
        "the box's next row is the refusal\n{}",
        b.report()
    );
    assert!(
        !seen.contains("badopt-42"),
        "a target that never ran printed\n{}",
        b.report()
    );
    assert_no_pointer_ever(&b);
    assert!(
        !rows.iter().any(|r| r.trim_start().starts_with("log:")),
        "a failure before the run has no log row\n{}",
        b.report()
    );
}

/// A target that depends on itself fails, and the TUI never draws it as a
/// success. No screen has a `✓`, the end line counts it as failed, the box names
/// the cycle, and heph exits 1. The in-process form is `crates/e2e`
/// `run_json::self_cycle_counts_as_failed`.
#[test]
fn self_cycle_never_drawn_green() {
    let build = concat!(
        "target(name = \"cyc\", driver = \"bash\", cache = False,",
        " run = [\"echo cyc\"], deps = {\"a\": [\"//pkg:cyc\"]})\n",
    );
    let b = boxed(build, r#""$HEPH" run //pkg:cyc"#);
    assert_eq!(
        b.ended,
        common::pty::Ended::Code(1),
        "a cycle exits 1\n{}",
        b.report()
    );
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let seen = b.pty.seen();
    assert!(
        !seen.contains('✓'),
        "a cycle was drawn green\n{}",
        b.report()
    );
    let rows = b.rows();
    assert!(
        rows.iter()
            .any(|r| r.starts_with("✗ ") && r.contains("1 failed (1 root)")),
        "the end line counts the cycle failed\n{}",
        b.report()
    );
    assert!(
        seen.contains("cyclic dependency detected: //pkg:cyc → //pkg:cyc"),
        "the box names the cycle\n{}",
        b.report()
    );
}

/// A build that goes on past a failure. `//pkg:bad` fails at once and leaves a
/// marker beside the gate. `//pkg:gate` holds the run open until the test opens
/// it.
fn mid_run_failure_build(gate: &std::path::Path) -> String {
    format!(
        concat!(
            "target(name = \"bad\", driver = \"bash\", cache = False,",
            " run = [\"touch {marker}\", \"exit 3\"])\n",
            "target(name = \"gate\", driver = \"bash\", cache = False,",
            " run = [\"while [ ! -e {gate} ]; do sleep 0.1; done\"])\n",
        ),
        gate = gate.display(),
        marker = gate.with_file_name("bad-ran").display(),
    )
}

/// While the run goes on past a failure, the TUI draws no failure rows for it: no
/// box and no `✗` line. Only the status line may name the target. Once the run
/// ends, the failure is reported and the end line counts it.
///
/// The test checks the count only at the end. The count moves when the requested
/// target ends, which with keep-going is late but always right.
#[test]
fn tui_no_failure_rows_mid_run_count_right_at_end() {
    // An expression selects the two targets. A second positional after an
    // address is a package matcher, which `heph run` refuses.
    let mut g = Gated::start_build(
        mid_run_failure_build,
        "",
        &[],
        "-e '//pkg:bad || //pkg:gate'",
    );
    let marker = g.gate.with_file_name("bad-ran");
    let started = Instant::now();
    while !marker.exists() {
        assert!(
            started.elapsed() < DEADLINE,
            "//pkg:bad never ran\n{}",
            g.pty.seen()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    g.pty
        .wait_screen("the status line is up", DEADLINE, on_line);
    // Leave time for more frames: a row drawn for the failure would be in one.
    std::thread::sleep(Duration::from_millis(1500));
    let mid_run = g.pty.seen();
    let stray: Vec<&str> = mid_run
        .lines()
        .filter(|r| r.contains("//pkg:bad") && !r.contains(" done"))
        .collect();
    assert!(
        stray.is_empty(),
        "failure rows were drawn while the run went on: {stray:?}\n{mid_run}"
    );
    std::fs::write(&g.gate, b"").expect("open the gate");
    let ended = g.exit();
    let rows = g.pty.rows();
    assert_eq!(
        ended,
        common::pty::Ended::Code(1),
        "a failed run exits 1\n{}",
        g.pty.seen()
    );
    assert!(
        rows.iter().any(|r| r.starts_with("✗ //pkg:bad")),
        "the failure is reported once the run ends\n{}",
        g.pty.seen()
    );
    assert!(
        rows.iter()
            .any(|r| r.starts_with("✗ ") && r.contains("1 failed (1 root)")),
        "the end line counts the failure\n{}",
        g.pty.seen()
    );
}

/// A message wider than the terminal wraps inside the box and is not cut at its
/// edge. So its end, which has the cause, is on screen. heph wraps it, not the
/// terminal: the row with the end has the box's continuation indent. The
/// in-process form is `report_wraps_instead_of_cutting`
/// (`src/commands/errors/report.rs`).
#[test]
fn tui_error_row_wraps_cause_visible() {
    let words: Vec<String> = (0..40).map(|i| format!("wordy{i:02}")).collect();
    let build = format!(
        "fail(\"{} the-cause-at-the-end\")\n\
         target(name = \"t\", driver = \"bash\", run = [\"echo\"])\n",
        words.join(" ")
    );
    assert!(
        build.len() > 2 * usize::from(common::pty::COLS),
        "the message must be wider than the terminal"
    );
    let b = boxed(&build, r#""$HEPH" run //pkg:t"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows();
    let first = rows
        .iter()
        .position(|r| r.starts_with("  fail: wordy00"))
        .unwrap_or_else(|| panic!("no message row\n{}", b.report()));
    let end = rows
        .iter()
        .skip(first)
        .position(|r| r.contains("the-cause-at-the-end"))
        .map(|i| i + first)
        .unwrap_or_else(|| panic!("the cause was cut\n{}", b.report()));
    assert!(end > first, "the message did not wrap\n{}", b.report());
    for row in rows.iter().take(end + 1).skip(first + 1) {
        assert!(
            row.starts_with("    wordy"),
            "a message row wrapped by the terminal, not by heph: {row:?}\n{}",
            b.report()
        );
    }
    assert!(
        !rows
            .iter()
            .take(end + 1)
            .skip(first)
            .any(|r| r.ends_with('…')),
        "a message row was cut\n{}",
        b.report()
    );
}

/// The status line's clock: the first `Ns` or `N.NNNs` before ` · `, in
/// milliseconds, on the row that has the line's `done` count.
fn status_clock_ms(rows: &[String]) -> Option<(u128, String)> {
    rows.iter().find(|r| r.contains(" done ·")).and_then(|r| {
        let (head, _) = r.split_once("s ·")?;
        let secs: f64 = head.rsplit(' ').next()?.parse().ok()?;
        let ms = Duration::try_from_secs_f64(secs).ok()?.as_millis();
        Some((ms, r.clone()))
    })
}

/// How long [`tui_clock_ticks_during_slow_get`]'s evaluation aims to take:
/// three times the second its clock must show.
const SLOW_EVAL: Duration = Duration::from_secs(3);

/// A BUILD file that spins `n` times while it evaluates, then defines `t`.
fn spin_build(n: u64) -> String {
    format!(
        "def slow():\n    x = 0\n    for i in range({n}):\n        x += i\n    return x\n\n\
         slow()\ntarget(name = \"t\", driver = \"bash\", cache = False, run = [\"echo ran\"])\n"
    )
}

/// How many spins of [`spin_build`] take [`SLOW_EVAL`] on this machine. It scales
/// the time of a run that evaluates `PROBE` spins, less the time of a run that
/// evaluates none. The result has a lower and an upper limit. So a noisy probe
/// makes the test neither too short to prove anything nor minutes long.
fn calibrated_spins(dist: &Dist, ws: &common::Workspace) -> u64 {
    const PROBE: u64 = 5_000_000;
    // 40M spins take seconds in a release build, and the lower limit is half of
    // that. The upper limit keeps a bad probe within DEADLINE.
    const SPINS: std::ops::RangeInclusive<u128> = 20_000_000..=400_000_000;
    let timed = |pkg: &str, n: u64| {
        ws.write(format!("{pkg}/BUILD"), &spin_build(n))
            .expect("write BUILD");
        let started = Instant::now();
        let out = ws
            .run(dist, &["run", &format!("//{pkg}:t")])
            .expect("calibration run");
        assert!(out.status.success(), "calibration run: {out:?}");
        started.elapsed()
    };
    let none = timed("cal0", 0);
    let probe = timed("cal1", PROBE);
    let spent = probe.saturating_sub(none).as_nanos();
    let spins = (SLOW_EVAL.as_nanos() * u128::from(PROBE))
        .checked_div(spent)
        .unwrap_or(u128::MAX)
        .clamp(*SPINS.start(), *SPINS.end());
    let spins = u64::try_from(spins).expect("within SPINS");
    eprintln!("calibration: none {none:?}, {PROBE} spins {probe:?} → {spins} spins");
    spins
}

/// The clock ticks while the BUILD file of the requested target is still
/// evaluating, before any target event.
///
/// `run` of one address first asks whether it is an entrypoint. The request's
/// `RequestConfig` event comes before that lookup, so the clock counts from the
/// start of the request, not from the first target event. The time on the end
/// line covers the evaluation too. The in-process form is `tui`
/// `elapsed_ticks_from_request_config`.
///
/// The BUILD file loops for about [`SLOW_EVAL`]. [`calibrated_spins`] measures
/// the loop's length first, so the test does not depend on the speed of the
/// runner. A BUILD file cannot wait on a gate: `heph.fs.glob` sees the tree as it
/// was when the request started, and `load` refuses anything but a file or a
/// directory.
#[test]
fn tui_clock_ticks_during_slow_get() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    let spins = calibrated_spins(&dist, &ws);
    ws.write("pkg/BUILD", &spin_build(spins))
        .expect("write BUILD");
    let home = ws.home().to_string_lossy().into_owned();
    let started = Instant::now();
    let mut pty = common::pty::Pty::script_at_cursor(
        &dist,
        ws.root(),
        r#""$HEPH" run //pkg:t"#,
        &[("HOME", &home)],
    );
    pty.wait_screen("the clock past 0s before anything ran", DEADLINE, |s| {
        let rows: Vec<String> = common::pty::screen_rows(s).collect();
        status_clock_ms(&rows).is_some_and(|(ms, row)| ms >= 1000 && row.contains(" 0 done"))
    });
    let ended = pty.wait_exit(DEADLINE);
    let wall = started.elapsed();
    assert_eq!(
        ended,
        common::pty::Ended::Code(0),
        "--- screen ---\n{}",
        pty.screen()
    );
    let rows = pty.rows();
    let (ms, row) = status_clock_ms(&rows)
        .unwrap_or_else(|| panic!("no end line\n--- screen ---\n{}", pty.screen()));
    assert!(row.starts_with('✓'), "{row}");
    // The clock showed a second, so the end line must show at least that. A
    // clock that counts from the first target event shows a few milliseconds.
    assert!(
        ms >= 1000 && ms <= wall.as_millis(),
        "the end line's time ({ms}ms) does not cover the evaluation (wall {wall:?}): {row}"
    );
}

/// A requested target whose last byte on the terminal is not a line break leaves
/// the line open. The CLI ends that line. Otherwise heph's summary starts on the
/// same line, and the TUI that comes back paints over the target's last line.
#[test]
fn missing_trailing_newline_summary_on_own_line() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:nonl"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let rows = b.rows();
    assert!(
        has_bare_row(&rows, "nonl-tail"),
        "the target's unterminated line should stand alone on its row\n{}",
        b.report()
    );
    assert!(
        !rows
            .iter()
            .any(|r| r.contains("nonl-tail") && r != "nonl-tail"),
        "something was written onto the target's unterminated line\n{}",
        b.report()
    );
    assert!(
        rows.iter().any(|r| r.starts_with("✗ //pkg:nonl")),
        "the summary's header should start its own row\n{}",
        b.report()
    );
}

/// The BUILD file of each `teardown_tail_*` test: a failing dependency that prints
/// `printf`, a `printf` format inside a Starlark string.
fn teardown_build(printf: &str) -> String {
    format!(
        concat!(
            "target(name = \"dep\", driver = \"bash\", cache = False,",
            " run = [\"printf '{printf}'\", \"exit 1\"])\n",
            "target(name = \"top\", driver = \"bash\", cache = False,",
            " run = [\"echo td-top-ran\"], deps = {{\"dep\": [\"//pkg:dep\"]}})\n",
        ),
        printf = printf,
    )
}

/// Printed before heph starts: a screen the tail clears loses it.
const PRE_RUN: &str = "pre-run-marker";

/// A failing dependency prints `printf` under the TUI. A dependency does not
/// stream, so its tail is in its box. The box must show it as `shown`, and the
/// terminal must be restored, whatever the bytes are.
fn teardown_tail(printf: &str, shown: &str) -> Boxed {
    let b = boxed(
        &teardown_build(printf),
        &format!(r#"echo {PRE_RUN}; "$HEPH" run //pkg:top"#),
    );
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert!(
        b.rows().iter().any(|r| r.contains(&format!("│ {shown}"))),
        "the dependency's tail should be in its box as {shown:?}\n{}",
        b.report()
    );
    assert!(b.pty.cursor_visible(), "cursor left hidden\n{}", b.report());
    assert!(
        !b.pty.alternate_screen(),
        "left on the alternate screen\n{}",
        b.report()
    );
    b
}

/// `\x1b[?25l` in a tail is shown, not obeyed: the cursor is visible after.
#[test]
fn teardown_tail_cursor_hide() {
    teardown_tail(r"td-cursor\\033[?25l-end\\n", r"td-cursor\x1b[?25l-end");
}

/// `\x1b[?1049h` in a tail does not leave the terminal on the alternate
/// screen.
#[test]
fn teardown_tail_alt_screen() {
    teardown_tail(r"td-alt\\033[?1049h-end\\n", r"td-alt\x1b[?1049h-end");
}

/// `\x1b[2J` in a tail does not clear the screen: what was printed before
/// heph started is still there.
#[test]
fn teardown_tail_clear() {
    let b = teardown_tail(r"td-clear\\033[2J-end\\n", r"td-clear\x1b[2J-end");
    assert!(
        has_bare_row(&b.rows(), PRE_RUN),
        "the screen was cleared\n{}",
        b.report()
    );
}

/// SGR in a tail keeps its colour on a terminal (the target's own escape,
/// not one heph adds) and is shown escaped when stderr is a file.
#[test]
fn teardown_tail_sgr() {
    let b = boxed(
        &teardown_build(r"td-\\033[31mred\\033[0m-end\\n"),
        r#""$HEPH" run //pkg:top; "$HEPH" run --no-tui //pkg:top 2> "$OUT/err""#,
    );
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    let colours = b.pty.with_screen(|s| {
        find_cell(s, "td-red-end").map(|(row, col)| {
            let fg = |c: u16| s.cell(row, col + c).map(vt100::Cell::fgcolor);
            (fg(3), fg(7))
        })
    });
    assert_eq!(
        colours,
        Some((Some(vt100::Color::Idx(1)), Some(vt100::Color::Default))),
        "`red` in the target's red, `-end` after its reset\n{}",
        b.report()
    );
    assert!(
        !b.pty.seen().contains(r"\x1b[31m"),
        "the SGR was shown escaped on a terminal\n{}",
        b.report()
    );
    let err = b.file("err");
    assert!(
        has_tail_row(&err, r"td-\x1b[31mred\x1b[0m-end"),
        "in a file the SGR is shown escaped\n{}",
        b.report()
    );
    assert!(
        !err.contains('\x1b'),
        "an escape byte reached the redirected stderr\n{}",
        b.report()
    );
}

/// `\r` progress rewrites in a tail are shown escaped, so every frame of it
/// stays readable.
#[test]
fn teardown_tail_cr() {
    teardown_tail(r"td-10%%\\r20%%-end\\n", r"td-10%\r20%-end");
}

/// Invalid UTF-8 in a tail is shown as U+FFFD.
///
/// vt100 never draws a U+FFFD: its `print` gives the character to the
/// `unhandled_char` callback and writes no cell (vt100 0.18, `perform.rs`). So
/// the cells read `td-badutf8-end` whatever heph wrote. They prove that the rest
/// of the line reached the box. The bytes that heph wrote to the terminal prove
/// that the U+FFFD did.
#[test]
fn teardown_tail_invalid_utf8() {
    let b = teardown_tail(r"td-bad\\377utf8-end\\n", "td-badutf8-end");
    let want = "td-bad\u{FFFD}utf8-end".as_bytes();
    assert!(
        b.pty.output().windows(want.len()).any(|w| w == want),
        "heph should have written the tail's invalid byte as U+FFFD\n{}",
        b.report()
    );
}

/// A target has one cache key, whether its output streams to the PTY or is
/// redirected. The cache hit proves it: the second run gives the same value in
/// its output, which a fresh run would change.
///
/// The comparison of `hashin` proves little, because both `inspect` calls have
/// the same stdio and run nothing. `streamed` cannot reach a hash: it exists only
/// after the run, and nothing that hashes or stores takes it.
#[test]
fn streamed_and_redirected_same_hashin() {
    let build = concat!(
        "target(name = \"e9\", driver = \"bash\", out = \"out.txt\",",
        " run = [\"echo e9-ran >&2\", \"echo $RANDOM$RANDOM$RANDOM > out.txt\"])\n",
    );
    let b = boxed(
        build,
        concat!(
            "set -e\n",
            r#""$HEPH" run --cat-out //pkg:e9 > "$OUT/c1""#,
            "\n",
            r#""$HEPH" inspect hashin --json //pkg:e9 > "$OUT/h1" 2>/dev/null"#,
            "\n",
            r#""$HEPH" run --cat-out //pkg:e9 > "$OUT/c2" 2> "$OUT/e2""#,
            "\n",
            r#""$HEPH" inspect hashin --json //pkg:e9 > "$OUT/h2" 2>/dev/null"#,
            "\n",
        ),
    );
    assert_eq!(b.ended, common::pty::Ended::Code(0), "{}", b.report());
    assert!(
        b.pty.seen().lines().any(|l| l == "e9-ran"),
        "the first run's output should have streamed to the terminal\n{}",
        b.report()
    );
    let (c1, c2) = (b.file("c1"), b.file("c2"));
    assert!(!c1.trim().is_empty(), "no output printed\n{}", b.report());
    assert_eq!(
        c1,
        c2,
        "the redirected run was not a cache hit\n{}",
        b.report()
    );
    let hashin = |name: &str| -> String {
        let v: serde_json::Value = serde_json::from_str(&b.file(name))
            .unwrap_or_else(|e| panic!("{name} is not JSON: {e}\n{}", b.report()));
        v["hashin"].as_str().unwrap_or_default().to_owned()
    };
    let (h1, h2) = (hashin("h1"), hashin("h2"));
    assert!(!h1.is_empty(), "no hashin\n{}", b.report());
    assert_eq!(h1, h2, "streaming changed the cache key\n{}", b.report());
}

/// A requested target that succeeds is in no failure report. So what it wrote to
/// stderr is in its log, and in the report of neither the TUI nor the line
/// backend.
#[test]
fn success_stderr_in_neither_report_but_in_log() {
    let build = concat!(
        "target(name = \"u13_tui\", driver = \"bash\", out = \"out.txt\",",
        " run = [\"echo u13-stderr-tui >&2\", \"echo ok > out.txt\"])\n",
        "target(name = \"u13_plain\", driver = \"bash\", out = \"out.txt\",",
        " run = [\"echo u13-stderr-plain >&2\", \"echo ok > out.txt\"])\n",
    );
    let b = boxed(build, r#""$HEPH" run //pkg:u13_tui"#);
    assert_eq!(b.ended, common::pty::Ended::Code(0), "{}", b.report());
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert!(
        !has_tail_row(&b.pty.seen(), "u13-stderr-tui"),
        "a success's stderr was reported in a box under the TUI\n{}",
        b.report()
    );

    let dist = Dist::locate();
    let plain =
        b.ws.run(&dist, &["run", "//pkg:u13_plain"])
            .expect("heph run //pkg:u13_plain");
    assert!(plain.status.success(), "{}", common::describe(&plain));
    for stream in [&plain.stdout, &plain.stderr] {
        assert!(
            !String::from_utf8_lossy(stream).contains("u13-stderr-plain"),
            "a success's stderr reached the line backend's output\n{}",
            common::describe(&plain)
        );
    }

    for (addr, line) in [
        ("//pkg:u13_tui", "u13-stderr-tui"),
        ("//pkg:u13_plain", "u13-stderr-plain"),
    ] {
        let log = b.ws.run(&dist, &["log", addr]).expect("heph log");
        assert!(log.status.success(), "{addr}: {}", common::describe(&log));
        assert!(
            String::from_utf8_lossy(&log.stdout)
                .lines()
                .any(|l| l == line),
            "{addr}'s log should have its stderr\n{}",
            common::describe(&log)
        );
    }
}
