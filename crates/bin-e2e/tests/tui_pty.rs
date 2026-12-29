//! The interactive TUI, driven through a real PTY.
//!
//! The interactive renderer engages only when stderr is a terminal, so a linked
//! test — which has no controlling terminal — always takes the CI line backend
//! and never executes a single line of this code. What is tested here is what
//! only a terminal can show: that the TUI builds its viewport, renders the run
//! to actual cells, and hands the terminal back on exit.
//!
//! The line is a ratatui *inline* viewport — it draws in place below the
//! prompt and clears itself on exit — so its signals are the inline handshake
//! (a cursor-position query the terminal must answer) and the cursor hide/show
//! pair. The dashboard (`tab`) is a full screen on the alternate screen, and
//! the tests from [`Step`] on drive it as a person would: wait for a screen,
//! type, resize, and read the vt100 cells left behind.
//!
//! Terminal restore is the one that matters most in practice. A TUI that exits
//! leaving the cursor hidden and the viewport painted leaves the user's shell a
//! mess, and every non-PTY test in the repo passes while it does.

mod common;

// `DSR_CURSOR` is the cursor-position query. Only the interactive backend ever
// issues one, which makes it the marker for "the TUI engaged"; answering every
// occurrence is the harness's job — see `common::take_dsr_queries`.
use common::{DSR_CURSOR, Dist};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// CSI ?25l / ?25h — hide and show the cursor, around the TUI's lifetime.
const CURSOR_HIDE: &[u8] = b"\x1b[?25l";
const CURSOR_SHOW: &[u8] = b"\x1b[?25h";

/// Generous: this spawns a release binary that builds a target, on a shared CI
/// runner. Long enough never to be the flake, short enough to fail the job
/// rather than hang it.
const DEADLINE: Duration = Duration::from_secs(180);

/// The sleep is in a *dependency*, not in the target the command names, and
/// that is the whole trick.
///
/// A run that names one target hands that target the terminal: the engine wraps
/// its execution in the interactive wrapper, which **pauses the TUI for the
/// target's entire runtime** so the target owns the terminal. So the box is only
/// on screen before execution starts — and with the sleep in the named target
/// itself, that window was "however long discovery, BUILD evaluation and hashing
/// take", against an 80 ms frame tick. On a warm, fast runner that window closed
/// before the first tick and the run drew *zero* frames: the terminal received a
/// viewport, an immediate collapse, the target's own `e2e-ok`, and the final
/// summary, with nothing rendered in between. That is the flake this shape
/// removes, and it read as "the target never appeared" because the box carrying
/// its name was never painted at all.
///
/// Dependencies never inherit the terminal (`ResultOptions::default()`), so
/// while `//pkg:slow` runs the TUI stays up and ticking — a guaranteed second of
/// frames, all of them carrying the run's label in the box footer.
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
    // The vt100-rendered screens, not the raw bytes: this is the assertion the
    // file exists for — that the viewport put the run into actual cells — and
    // with the box up for the dependency's whole runtime there are frames enough
    // to catch it at a read boundary. (It was weakened to a raw-byte scan when
    // the box was only up for a race-length window; the fix for that was the
    // window, not the assertion.)
    // The line: its done count, the one segment that is up for the whole run
    // (the label shows only while the matcher streams).
    assert!(
        session.rendered.contains("/ 1 done"),
        "the line never appeared in the rendered output\n{}",
        session.report()
    );

    // Handed the terminal back: the last thing the TUI does with the cursor is
    // show it again. A crash or a missing teardown leaves the final hide
    // unmatched and the user typing blind into an invisible prompt.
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
/// that runner — so it runs under the same TUI as `run`. Under a terminal that
/// TUI must engage, must not swallow the table (it is printed in a pause, onto
/// the terminal, after the probes), and must hand the cursor back.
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
/// it back afterwards. Two stale credentials, so the TUI goes down, comes back
/// up between them, and goes down again: a resume that wedged (the crossterm
/// `EventStream` rebuild has, before) shows here as a child that never exits.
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

/// The last thing the TUI does with the cursor is show it again. A crash or a
/// missing teardown leaves the final hide unmatched and the user typing blind.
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
/// the resume that follows must not rebuild the viewport. Rebuilding costs a
/// cursor query, and the run is over before a slow terminal (a remote box)
/// answers it. That reply then reached the user's shell as `^[[35;1R`, and on
/// any terminal the exit waited one round-trip for a box nobody saw.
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
/// *is* a terminal — the escape hatch for users piping through a tool that
/// allocates a tty, and the only configuration in which the flag can be
/// observed to do anything at all.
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
/// though stderr is a terminal. The reader prints to that same terminal while
/// the TUI holds it raw, so `heph q //p | grep x` printed its matches as a
/// staircase with the TUI's redraws interleaved into them. The matches must
/// still come through, and stderr falls back to the line backend.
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
    // Cooked mode: the reader's newlines come back as CRLF, so each address
    // starts its own line rather than where the last one ended.
    assert!(
        contains(&session.raw, b"//pkg:ok\r\n") && contains(&session.raw, b"//pkg:slow\r\n"),
        "the matches did not reach the terminal as whole lines\n{}",
        session.report()
    );
}

/// The named target announces itself, then sleeps far longer than the test can
/// wait — so "the run ended" can only mean the Ctrl-C ended it. `cache = False`
/// keeps a second run from short-circuiting to a cache hit.
const SLEEPS_FOREVER: &str = concat!(
    "target(name = \"slow\", driver = \"bash\", cache = False,",
    " run = [\"echo e2e-running\", \"sleep 600\"])\n",
);

/// Ctrl-C must cancel a run whose *named* target holds the terminal.
///
/// Naming a single target hands it the terminal, which pauses the TUI for that
/// target's entire runtime (see the `BUILD` const at the top of this file, which
/// leans on the same behaviour for the opposite reason). That pause used to suppress the
/// shutdown trigger wholesale, and the two producers fail in opposite
/// directions: the TUI's key handler cannot see the press (the event stream is
/// dropped while paused) and the kernel SIGINT — which the cooked-mode terminal
/// does deliver — was thrown away by the suppression. So Ctrl-C was inert for
/// the whole run, and so was the second-press abort behind it. Suppression is
/// now scoped to a pause that hands the *keyboard* over (`--shell`,
/// `PauseFor::Input`), and `shell_pty.rs` owns that side.
///
/// PTY-only by construction, twice over: the interactive backend engages only
/// on a tty, and a Ctrl-C is only a SIGINT when it comes from a controlling
/// terminal with a foreground process group. A linked test has neither, so it
/// would pass on the broken code without executing any of it.
#[test]
fn ctrl_c_cancels_a_run_whose_target_holds_the_terminal() {
    let dist = Dist::locate();
    let ws = common::Workspace::new().expect("workspace");
    ws.write("pkg/BUILD", SLEEPS_FOREVER).expect("write BUILD");

    // 90s: long enough for a release binary to reach the target on a cold, busy
    // runner, short enough that an ignored Ctrl-C fails the job rather than
    // sitting on it for the full 600s sleep.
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

    // Without this the test could pass on a run that died before it ever
    // executed the target — no Ctrl-C sent, nothing about cancellation proved.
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

    // Cancelling is not licence to wreck the terminal: the TUI resumes out of
    // the pause on its way out, and must still hand the cursor back.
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
    /// Let a few frame ticks pass: after a resize, so that a check that the
    /// stale screen already passes is made against a redrawn one.
    Settle,
    /// Open the gate the build's dependency waits on: the build may finish.
    OpenGate,
    /// Block until the gate's target is running and ignoring a stop: before
    /// that, a stop kills it (or it never spawns) and the run ends at once.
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

/// A build that waits for the test: `//pkg:gate` loops until its file exists
/// (ignoring the INT and TERM a stop sends, so the hard abort has something to
/// abort; it creates [`gate_held`] once it ignores them), and `//pkg:ok`, the
/// named target, holds the terminal for a second — so every run here also
/// pauses the TUI for a target and resumes it. `//pkg:bad` fails, once the
/// gate is open.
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

/// The dashboard fills the window it has now: its title is the first row,
/// its hint row the last, and there is one of it.
///
/// Both ends, because the terminal reflows on a resize before heph draws
/// anything: shrinking with the cursor on the bottom row keeps the bottom
/// rows and pushes the top ones off (xterm, and vt100 from 0.18), so the old
/// frame's hint row lands on the new last row by itself. Only heph's own
/// repaint puts the title back on top: ` Running //pkg:ok   1s · 0 / 1 done`,
/// from its first column. A diff draw over the wreck writes the clock and the
/// count but not the unchanged words before them.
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
/// It is also the Q11 proof, as far as an emulator goes: the sequence pair is
/// `?1049h`/`?1049l` (save the cursor and switch; switch back and restore it),
/// sent while an inline viewport owns the bottom of the main screen. The line
/// coming back on its own row is what says the inline viewport's idea of where
/// it is survived the switch. vt100 implements xterm's 1049; tmux and the
/// macOS Terminal are not emulated here.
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
    // Above the line: the prelude, where the shell printed it. Its last row
    // being found at all says the line anchored below it, not over it.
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

    // Q11: the sequences the switch used. Bytes, not cells, because the
    // question is which sequence it was.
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

/// I3 on the screen: heph's lines written while the dashboard is up — an
/// `INFO`, a `DEBUG` let through by `HEPH_LOG` (the `-v` case) and a
/// diagnostic, in turn, from a thread writing one every 40 ms from before
/// `tab` until after `esc` — are printed on return, once each and in order,
/// with none lost around either key. The backend drops them while the screen
/// is up, so the only way back is the replay from `events.ndjson`. The same
/// with `HEPH_NO_SESSION=1`, whose session directory is private.
///
/// Not covered here: `events.ndjson` past its cap (the binary has no knob
/// for a small cap; `LogSink::replay` past the cap is a unit test).
#[test]
fn logs_while_dashboard_open_flush_in_order() {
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
        let shots = g.play(&[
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
            Step::Settle,
            Step::Settle,
            Step::Keys(ESC),
            Step::Until("the line, once", on_line_once),
            Step::Settle,
            Step::Do(&stop),
            Step::Settle,
            Step::Snapshot("stopped"),
            Step::OpenGate,
        ]);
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
        // The dashboard was up for two settles: lines were written under it.
        assert!(
            last >= before_tab + 10,
            "{name}: too few lines written while the dashboard was up \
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
        // Once heph is gone, nothing more and nothing again.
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

/// The build ends with the dashboard up: it stays, saying how to leave, until
/// `q` — which exits 0 and prints the summary. On the way, the named target
/// took the terminal: the dashboard left for it and came back.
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

/// Each case on its own terminal, all at once, so a failing case is named
/// (its panic message is printed above) rather than only the first. The
/// result of each, by name.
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

/// Ctrl-c on a full screen takes two presses: the first only arms the stop
/// (the hint row asks for the second, and the build keeps running), the
/// second within 3 s stops it with the exit code one press on the line
/// gives. Another key, or the window lapsing, disarms; a finished build
/// leaves on one press; `kill -INT` stops at once on either screen. The
/// terminal is restored every time.
///
/// Attached (`session attach`), one press detaches and the owner keeps
/// building: `sessions_pty::attach_detaches_without_stopping`.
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
            // The final line says why the build ended short, whichever
            // producer (key or signal) stopped it, even one that lands
            // before the targets were matched (no counts follow then); no
            // summary may read as an ordinary `✗ <clock>` failure.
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
/// terminal (error-reporting I6, RUN-22), and the terminal is restored.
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

/// A plugin's exec runner that takes long to shut down holds up heph's exit,
/// and nothing else: the terminal is back by then, one line says what heph
/// waits for, the exit code stays the build's, and a second ctrl-c still ends
/// it. No target names the runner: loading its plugin is enough.
#[test]
fn a_slow_runner_shutdown_is_waited_for_after_the_terminal_is_back() {
    struct Case {
        name: &'static str,
        target: &'static str,
        /// What happens to the build.
        build: &'static [Step<'static>],
        /// Ctrl-c twice during the wait, instead of letting the runner go.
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
            name: "a second ctrl-c during the wait",
            target: "//pkg:ok",
            build: &[Step::OpenGate],
            abort: true,
            code: 130,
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
            // A terminal that is back sends a signal for each, not a key.
            g.play(&[
                Step::Keys(CTRL_C),
                Step::Until("the first press", |s| count_rows(s, "ctrl-c received") > 0),
                Step::Keys(CTRL_C),
            ]);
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

/// `--dashboard`: the alternate screen is up on the first frame, and the
/// finished build holds until q — on the dashboard, and on the line Esc
/// steps back to (mid-run or after the end) — then exits with the build's
/// code.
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
    // The build's code, however long it was held: what the same build exits
    // with, without a terminal or -D.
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

/// `-D` on a command other than `run` that builds (`inspect outputs`): the
/// same dashboard from the first frame, held after the build until q, and the
/// command's own exit code.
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

/// `-D` without a terminal: one warning, then the plain output it would have
/// shown anyway, no wait for q, and the build's own exit code — on `run` and
/// on a command other than `run`.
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
        // Both streams piped; stdin is /dev/null, so a wait for q would hang
        // until the run deadline kills it.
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
    // Stderr a terminal, stdout a pipe: still no TUI, so still the warning,
    // and no alternate screen.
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

/// Shrink and grow on the line and on the dashboard: each redraw fills the
/// window it has, once, with nothing left over from the old size — a shrink
/// and a grow back inside one tick included, which ends at the size heph last
/// drew at, on a screen the terminal reflowed in between.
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

/// Every way out of a run with the dashboard up hands the terminal back: the
/// main screen, a visible cursor, no mouse mode, and no dashboard in the
/// scrollback.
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
    // The mouse is captured before any way out is taken, so that "no mouse
    // mode" afterwards says the exit released it.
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
            // Two presses on a full screen: the first only arms. The gate
            // ignores the stop; opening it lets the stop finish.
            steps: &[Step::Keys(CTRL_C), Step::Keys(CTRL_C), Step::OpenGate],
            code: None,
            shows: &[],
        },
        Case {
            name: "hard abort (ctrl-c past the stop)",
            env: &[],
            // Arm, stop, then one press past the stop: it goes direct. Only
            // once the gate ignores the stop: a stop that comes first ends
            // the run, and the third press finds nothing to abort.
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
            // The panic lands as the dashboard goes up and is caught; the
            // screen stays, and Esc is read as one key (raw mode), not held
            // for a newline.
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
            // The panic lands a second after the build: under the dashboard
            // again, not in the pause for the target (where the hook's own
            // print is already on the main screen and proves nothing).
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
    // Each case on its own terminal, all at once; every failing case is
    // named (its panic message is printed above), not only the first.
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

/// Click (SGR press, then release) the dashboard tab labelled [`CLICKED_TAB`]
/// and wait for the rule under the tab row to mark it active: the bytes a
/// terminal sends, read by the shipped binary's own input parser.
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
/// [`CLICKED_TAB`] label. First one a key ends: the highlight goes and the
/// release copies nothing. Then one that copies: the label is highlighted
/// while the button is down, the release puts exactly its text on the
/// clipboard with an OSC 52 and says so on the hint row, and the drag is no
/// click (the tab is still not active; [`click_tab`] checks).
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
    // Its release, with nothing held: no click, no copy.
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

/// The mouse is captured only while a full screen is up: on after Tab
/// (button events with motion while a button is down, SGR), off on the line,
/// after esc, while a target holds the terminal, after ctrl-c and once heph
/// is gone. Any-motion tracking (`?1003h`) is never asked for.
/// `HEPH_NO_MOUSE=1` keeps it off throughout. A drag over a tab label copies
/// its text and does not click it; a click on it, as a terminal encodes it,
/// makes that tab active.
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
            // Alternate scroll off with the capture, so no terminal turns
            // the wheel into ↑/↓ on the full screen.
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
/// gate; sixty targets wait on it, so the list is taller than the window and
/// the Log longer than its pane.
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

/// The wheel, as a terminal encodes it, scrolls what is under it: on the
/// list it moves the window and leaves the selection on its row while that
/// row stays on screen; on the Log tab, up scrolls back and stops following.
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
    // Select a row in the middle of the window: one click selects it (a
    // second would open it).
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

    // The Log: chatty selected, `l` opens it there, following its end.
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
    // The Log pane itself, following: the list's LAST LINE column also
    // ends with the last line, and a wheel step sent while the list is
    // still up lands on the pane before it has read anything.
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
/// What the line says while Y stands.
const AUTO_APPROVING: &str = "auto-approving (Y)";
/// The line's words while N stands.
const AUTO_REJECTING: &str = "auto-rejecting (N)";

/// Three approval-gated dependencies of `//pkg:sum`, the run's named target.
/// `//pkg:one`'s notice is ready at once and carries control bytes (a colour,
/// a bell, a screen clear); `//pkg:two`'s takes a second from then, so the two
/// queue in that order; `//pkg:three` asks only once the gate is open.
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

/// The run's scrollback once heph has exited: the rows that record a
/// decision, which only the run's own log prints.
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

/// The approval view decides what it shows and returns to where it was
/// opened. y, once the lockout is over, approves the request on screen; the
/// tab row flashes the decision, then the next request shows with its own
/// lockout; Y approves it, and the one that arrives after; the view closes
/// to the screen that opened it, and the line (and the dashboard's title
/// row) say `auto-approving (Y)` while the build runs. Each decision is one
/// scrollback line, read notices named, `notices not read` for those Y
/// decided. A notice's control bytes reach the screen as text, never as a
/// colour.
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
            // Its title row says so.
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
        // The notice is on screen as text: its escape drew no colour, and
        // its bell and screen clear left the row whole.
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
        // Nothing left: back where it was opened, saying Y stands.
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
        // The third asks after Y: approved as it arrives, no prompt.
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

/// Decision keys held down decide nothing: a stream of Y, then of N, as the
/// view opens on two pending requests leaves both pending, and so does a
/// stream of y right after a decision — the presses are dropped, not queued
/// for when the lockout ends. Esc leaves the request pending and the build
/// waiting for it; N then rejects it, and the build fails with a report
/// naming the rejection.
#[test]
fn held_keys_decide_nothing() {
    let mut g = Gated::start_build(approval_build, "", &[], "//pkg:sum");
    g.pty
        .wait_screen("two requests on the line", DEADLINE, |s| {
            prompted_for(s, "//pkg:one", " · 2 pending")
        });
    // From before the first frame of the view to 0.25 s after: all of it
    // inside the 0.5 s lockout, which starts at that frame. The 0.25 s left
    // over is for a loaded runner reading the presses late.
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
    // A decision, then y held through its flash: the next request keeps
    // its own lockout, and nothing pressed before it ends decides it.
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
    // Esc: back on the line, the request still pending, the build waiting.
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
    // Reject it for real with N, which stands: the build fails on it, its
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
    // The keys that were meant, nothing held: y approved //pkg:one (a held N
    // deciding it would have rejected it), N rejected //pkg:two, and
    // //pkg:three too if it asked before the build stopped.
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

/// Each request that joins the run's approval queue rings the run's
/// terminal twice, the first ring with a desktop notification naming it
/// (OSC 9 here: the harness's terminal is no kitty, Ghostty or WezTerm);
/// one still pending alerts no more, a notice carrying a bell byte rings
/// nothing as it is read, nor does a request a standing Y decides. A
/// terminal attached to the session while it runs shows the prompt and
/// neither rings nor notifies, and neither does one replaying it once it
/// is over.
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

    // `exec` made the shell heph: the PTY's child is the run.
    let mut live = attach(&g, &home, &g.pty.pid().to_string());
    // The viewer is the dashboard: the request is a row, reviewed read-only.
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
    // The third asks after Y: approved as it arrives, never queued.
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
    /// Whether the [`Interact`] marker was ever seen, and so the keystroke sent.
    /// Distinguishes "the run ignored Ctrl-C" from "the run never got far
    /// enough to be sent one".
    sent_input: bool,
    /// Every byte the child wrote to the pty.
    raw: Vec<u8>,
    /// Concatenation of the screen as rendered after each read — so an
    /// assertion sees text that was actually painted into cells at some point,
    /// not text that merely passed through as bytes.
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

/// Type something at the running child: once `marker` shows up in its output,
/// `send` goes down the pty, once. The marker is what makes it a synchronisation
/// point rather than a sleep — the keystroke lands when the run has actually
/// reached the state under test.
struct Interact {
    marker: String,
    send: Vec<u8>,
}

/// `run_in_pty`, plus the ability to type at the child and its own deadline.
///
/// The keystroke is written from the reader thread, which already owns the pty
/// writer (it answers the TUI's cursor queries there) — a second handle would
/// have to be split off `take_writer`, which hands out exactly one.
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

/// `heph <args> | cat`, run in a pty: heph's stderr is the terminal and its
/// stdout a pipe into a reader that prints to that same terminal — the shape of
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
    // Drop the slave handle so the reader sees EOF once the child exits;
    // otherwise this process keeps the write end open forever.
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
        // The TUI asks where the cursor is (DSR) while setting up its inline
        // viewport and blocks until the terminal replies, so a harness that only
        // reads deadlocks the child. `tail` carries bytes across reads in case a
        // request straddles a chunk boundary — see `take_dsr_queries`, which owns
        // that rule and the boundary case it used to get wrong.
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

                    // Marker matched against everything captured so far, not just
                    // this chunk: a read boundary can land in the middle of it.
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

    // The child is gone; dropping the master closes the read end so the pump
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

/// `//pkg:one`, approval-gated, its notice [`NOTICE_ROWS`] rows `row1`,
/// `row2`, …: taller than the screen.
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

/// A drag in the approval view's notice scrolls it and copies what scrolled
/// off screen. Pressed on its first row, the wheel turned twice under the
/// held button scrolls it six rows, the selection kept from `row1`; the
/// pointer held on the hint row, past the notice's bottom, scrolls it on to
/// its end. The release copies every row, `row1` to the last, though most
/// were never on screen with the button down; the notice stays where the
/// drag left it.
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
    // SGR is 1-based: button 0 pressed (M) and released (m), 32 the left
    // button moving, 65 a wheel step down.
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
    // Left at its end: the last row on the notice's last line, nothing
    // highlighted, the copy noted.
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
// The error-reporting spec's rule (E1): a failed target's box carries the
// pointer `(output not shown here: N lines · heph log //t)` instead of its tail
// exactly when some of the target's bytes reached a terminal, and its tail
// otherwise. Only a PTY can tell the two apart: a linked test has no terminal,
// so nothing it runs ever streams.

/// What the tty matrix runs: `//pkg:t` prints to stdout and fails, `//pkg:top`
/// fails because its dependency `//pkg:dep` did, and `//pkg:empty` fails
/// having printed nothing.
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
/// is `build`. The terminal answers cursor queries with where its cursor is,
/// so the inline viewport anchors below what was printed before it rather
/// than over it, as on a real terminal.
fn boxed(build: &str, script: &str) -> Boxed {
    boxed_while(|_| build.to_owned(), script, |_, _| {})
}

/// [`boxed`], the BUILD file written from `$OUT`'s path, and `during` run
/// against the terminal and `$OUT` while the script is still running.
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
/// `-e '//pkg/...'` (an address selects one target). While `//pkg:wait` runs, the
/// run cannot end, so whatever reaches the terminal before the gate opens
/// was printed while the run was still going.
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

/// A streamed target whose process failed (D6.1c): its raw line as the
/// target wrote it, then its one line `✗ //t · exit status 1 · heph log //t`,
/// and no box anywhere, neither its tail nor the pointer.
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

/// No pointer anywhere in what reached the terminal, not only on the final
/// screen, where a box that scrolled off would make the check vacuous.
fn assert_no_pointer_ever(b: &Boxed) {
    assert!(
        !b.pty.seen().contains("output not shown here"),
        "a pointer reached the terminal\n{}",
        b.report()
    );
}

/// RUN-STDERR, U6: a requested target writing to stderr under the TUI has the
/// terminal lent to it, so what it printed is already on screen; its process
/// failing gets one line pointing at `heph log`, and no box at the end.
#[test]
fn streamed_exec_failure_one_line_with_log_pointer() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:s"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert_streamed(&b, "//pkg:s", "run-stderr-line");
}

/// U43: a streamed `in_place` run that wrote fixes and exited 1. Its
/// streamed line was told as its process exited, before the write-back, so
/// the fixes get a line of their own below it, and the failure no box. The
/// terminal is restored after.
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

/// RUN-STDERR: the same target with stderr redirected reaches no terminal,
/// so the box, in the redirected file, carries its tail.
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

/// TTY row "stdout and stderr a TTY, requested target, TUI": streamed.
#[test]
fn tty_tui_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run //pkg:t"#);
    b.assert_failed();
    assert!(b.tui_engaged(), "the TUI never engaged\n{}", b.report());
    assert_streamed(&b, "//pkg:t", "tty-target-line");
}

/// TTY row "the same in the line backend": not streamed.
///
/// Corrects the spec row "the same in the line backend (`TERM=dumb`) →
/// streamed". That row assumed the line backend lends the terminal to the
/// requested target; it does not (only the TUI's pause and `--raw` do, and
/// PR 5 makes no stdio change), so none of the target's bytes reach the PTY
/// and by the spec's own rule it did not stream. `TERM` does not pick the
/// backend; `--no-tui` does.
///
/// U35: not streamed, but the box reaches the terminal as `//pkg:t` fails,
/// not at the end of the run. `//pkg:wait`, requested beside it, holds the
/// run open until the box is on screen, so a box printed only at the end
/// never shows up in time. The end of the run does not print it again.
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

/// TTY row "`heph run //t > file`, stderr a TTY": the target prints to
/// stdout, which is the file, so nothing of it reached the terminal although
/// the TUI ran there.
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

/// TTY row "stdout a TTY, stderr redirected": not streamed.
///
/// Corrects the spec row "stdout a TTY, stderr redirected → streamed". With
/// stderr not a terminal the TUI is off, and without it the CLI has no
/// wrapper to lend the target its stdout (PR 5 makes no stdio change), so
/// none of the target's bytes reach the PTY: by the spec's own rule it did
/// not stream, and the box in the stderr file carries the tail.
///
/// U35: the box is written to stderr as `//pkg:t` fails, while
/// `//pkg:wait` still holds the run open, and only then.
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

/// TTY row "both redirected": not streamed, the tail in the stderr file.
#[test]
fn tty_both_redirected_not_streamed() {
    let b = boxed(
        TTY_BUILD,
        r#""$HEPH" run //pkg:t > "$OUT/out" 2> "$OUT/err""#,
    );
    b.assert_failed();
    assert_not_streamed(&b, &b.file("err"), "//pkg:t", "tty-target-line");
}

/// TTY row "`--raw` on a TTY": the target's bytes go straight to the
/// terminal, so it streamed.
#[test]
fn tty_raw_streamed() {
    let b = boxed(TTY_BUILD, r#""$HEPH" run --raw //pkg:t"#);
    b.assert_failed();
    assert_streamed(&b, "//pkg:t", "tty-target-line");
}

/// TTY row "a failing dependency, not requested": a dependency never gets
/// the terminal, so its tail is in its box.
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

/// TTY row "requested target that printed nothing": its box has no row
/// about a log, since it kept none (RUN-19): no `(no output)`, no
/// `full log:`, no `log:`.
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

/// U6, D6.1c "execution went fine, then a later step failed": a requested
/// target streams its line, exits 0, and never writes the `out` it declared.
/// Its process did not fail, so there is no one-liner; it gets its box, with
/// the pointer in place of the tail it already printed. The in-process form
/// is `crates/e2e` `failure_report::streamed_then_missing_output_box_without_log`.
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

/// U6, D6.1c "failed before it ran": a requested target whose option the
/// driver refuses never runs, so nothing of it reached the terminal and it
/// gets the full box: the refusal, no pointer, no one-liner and no `log:`
/// row (it never had a log). In-process: `crates/e2e`
/// `failure_report::streamed_target_bad_option_full_box`.
#[test]
fn streamed_target_bad_option_full_box() {
    let build = concat!(
        "target(name = \"badopt\", driver = \"bash\", cache = False,",
        // The run would print `badopt-42`, text the BUILD line the box
        // quotes does not hold: only a run can put it on the screen.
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

/// GRAPH-07: a target that depends on itself fails, and the TUI never draws
/// it green: no `✓` on any screen, the end line counts it failed, the box
/// names the cycle, and heph exits 1. In-process: `crates/e2e`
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

/// U6/U21's build: `//pkg:bad` fails at once and leaves a marker beside the
/// gate as it does; `//pkg:gate` holds the run open until the test opens it.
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

/// U6, U21 (STAGE-19 as kept): while the run goes on past a failure, the TUI
/// draws no failure rows (no box, no one-liner) for it; the status line,
/// which carries the spotlight (U24), is the only row that may name it. Once
/// the run ends, the failure is reported and the end line counts it. The count
/// is checked at the end only: U21 keeps it moving when the requested target
/// ends, which under keep-going is late but always right.
#[test]
fn tui_no_failure_rows_mid_run_count_right_at_end() {
    // Two targets are selected by an expression: a second positional after
    // an address is a package matcher, which `heph run` refuses (R18).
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
    // Frames for the failure's end: a row drawn for it would be in one.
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

/// EVAL-02 / CLI-14 / STAGE-22: a message wider than the terminal wraps
/// inside the box instead of being cut at its edge, so its end, where the
/// cause sits, is on screen. heph wraps it, not the terminal: the row that
/// holds the end carries the box's continuation indent. In-process:
/// `report_wraps_instead_of_cutting` (`src/commands/errors/report.rs`).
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

/// How many spins of [`spin_build`] take [`SLOW_EVAL`] here: the wall time
/// of a run evaluating `PROBE` spins less that of a run evaluating none,
/// scaled. Bounded both ways, so a noisy probe neither makes the test
/// vacuous nor runs it for minutes.
fn calibrated_spins(dist: &Dist, ws: &common::Workspace) -> u64 {
    const PROBE: u64 = 5_000_000;
    // The floor is half the fixed loop this test had before (40M, seconds
    // in a release build); the ceiling keeps a bad probe within DEADLINE.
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

/// STAGE-18: the clock ticks while the requested target's BUILD file is
/// still evaluating, before any target event. `run` of one address asks
/// whether it is an entrypoint first; the request's `RequestConfig` now
/// comes before that lookup, so the clock counts from the request's start,
/// not from the first target event, and the end line's time covers the
/// evaluation too. In-process: `tui` `elapsed_ticks_from_request_config`.
///
/// The BUILD file loops for about [`SLOW_EVAL`] on this machine: the loop's
/// length is calibrated first ([`calibrated_spins`]), so the test does not
/// depend on how fast the runner is (FQ-4). A BUILD file cannot wait on a
/// gate: `heph.fs.glob` sees the tree as it was when the request started,
/// and `load` refuses anything but a file or a directory.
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
    // The run took at least the second the clock showed, so the end line
    // must too: before, it counted from the first target event and said
    // a few milliseconds.
    assert!(
        ms >= 1000 && ms <= wall.as_millis(),
        "the end line's time ({ms}ms) does not cover the evaluation (wall {wall:?}): {row}"
    );
}

/// D6.3: a requested target whose last byte on the terminal is not a line
/// break leaves the line open. The CLI ends it, so heph's summary starts on
/// its own line and the TUI coming back does not paint over the target's
/// last line.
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

/// The bytes a failing dependency prints in each `teardown_tail_<row>` case,
/// as a `printf` format inside a Starlark string, and how its box shows them.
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

/// A failing dependency prints `printf` (so its tail is in its box, not
/// streamed raw) under the TUI; the box must show it as `shown`, and the
/// terminal must be handed back whole whatever the bytes were.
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
/// vt100 never draws a U+FFFD it is sent: its `print` hands the character
/// to the `unhandled_char` callback instead of a cell (vt100 0.18
/// `perform.rs`), so the cells read `td-badutf8-end` whatever heph wrote.
/// The cells prove the rest of the line reached the box; the bytes heph
/// wrote to the terminal prove the U+FFFD did.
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

/// E9: a target whose output streamed to the PTY and the same target run
/// redirected have one cache key. The proof is the cache hit: the second
/// run's output carries a value only a fresh run would change. The `hashin`
/// comparison is a smoke check only: both `inspect` calls run with the same
/// stdio and run nothing. That `streamed` reaches no hash is structural
/// (it exists only after the run, and nothing that hashes or stores takes
/// it); this test proves the wiring half.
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

/// U13: a requested target that succeeds is in no failure report, so what it
/// wrote to stderr is in neither the TUI's report nor the line backend's; it
/// is in its log.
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
