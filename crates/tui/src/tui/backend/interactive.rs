use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ansi_to_tui::IntoText;
use anyhow::Context;
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;
use ratatui::backend::{Backend, ClearType};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::prelude::Widget;
use ratatui::text::{Line, Text};
use ratatui::widgets::{Paragraph, Wrap};
use ratatui::{Terminal, TerminalOptions, Viewport};
use tokio::sync::mpsc;

use super::bell::{BEL, Bell, Ring};
use super::notify::Notify;
use super::select::{Action, Selection};
use crate::tui::app::{App, AppContext, Control, Decide, MouseInput, ScreenKey, TUIAppView};
use crate::tui::dashboard::WHEEL_ROWS;
use crate::tui::log_sink::{LogSink, REPLAY_FLUSH_TIMEOUT, ReplayMark, Replayed, SinkLine};
use crate::tui::session::recorder::ViewTap;
use crate::tui::session::{SessionSlot, TappedReceiver};
use crate::tui::stderr_backend::StderrBackend;
use crate::tui::stop_arm::{self, CtrlC};
use hcore::events::now_unix_ms;
use hcore::shutdown::ShutdownTrigger;

const SPINNER_FRAMES: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const TICK: Duration = Duration::from_millis(80);
// The most time the log drain of one tick may take, so a burst of lines does
// not delay the redraw. No line is lost: the same `rx` persists across ticks,
// so the next tick prints what is left. Well under `TICK`, to leave time for
// the redraw.
const LOG_DRAIN_TICK_BUDGET: Duration = Duration::from_millis(20);

type StderrTerminal = Terminal<StderrBackend>;

/// Whether heph has the terminal on its alternate screen. Each switch stores it
/// with `Release`. The hard abort's restore closure
/// ([`record_raw_mode_restore`]) reads it with `Acquire`: that closure runs on
/// the thread that calls `_exit`, which cannot know otherwise that the screen
/// is up.
static ALT_SCREEN_UP: AtomicBool = AtomicBool::new(false);

/// CSI ?1049l: go back to the main screen, and put the cursor where `?1049h`
/// saved it. The hard abort writes these bytes with `libc::write`.
const LEAVE_ALT_SCREEN: &[u8] = b"\x1b[?1049l";

/// Whether heph has the mouse captured, with the orderings of
/// [`ALT_SCREEN_UP`]. It is set before the capture is written and cleared after
/// the capture is turned off. So a race with the hard abort costs at most one
/// extra "off", and never leaves a capture on.
static MOUSE_UP: AtomicBool = AtomicBool::new(false);

/// Report button presses, and motion while a button is down (1002), in SGR
/// encoding (1006). A drag selects with that motion (see [`super::select`]).
/// crossterm's `EnableMouseCapture` is not used because it also turns on
/// any-motion reporting (1003): one event for every cell the pointer crosses,
/// even with no button down.
///
/// Then turn alternate scroll (1007) off. A terminal with it on turns the wheel
/// into ↑/↓ on the alternate screen, which would move the selection instead of
/// scrolling the view. Most terminals send wheel reports once 1000 is on, but
/// some let 1007 win.
///
/// Nothing turns 1007 on again at leave. Only a query (DECRQM) can tell whether
/// it was on, and the input stream is live by then. Mode 1007 acts only on the
/// alternate screen, so the main screen is not affected. The cost falls on a
/// later full-screen program without mouse reporting (`less`): in a terminal
/// that had 1007 on, the wheel does not scroll it.
///
/// 1000 goes first: a terminal that knows it but not 1002 still reports
/// clicks and the wheel. One that knows both takes the last one set.
const MOUSE_ON: &[u8] = b"\x1b[?1000h\x1b[?1002h\x1b[?1006h\x1b[?1007l";
/// Every capture mode off; also what the hard abort writes.
const MOUSE_OFF: &[u8] = b"\x1b[?1002l\x1b[?1000l\x1b[?1006l";

/// Whether the full screens capture the mouse: yes, unless `HEPH_NO_MOUSE`
/// is set to anything but `0` or nothing. There is no config key for it, on
/// purpose.
fn mouse_wanted() -> bool {
    std::env::var_os("HEPH_NO_MOUSE").is_none_or(|v| v.is_empty() || v == "0")
}

fn write_stderr(bytes: &[u8]) -> io::Result<()> {
    let mut e = io::stderr().lock();
    e.write_all(bytes)?;
    e.flush()
}

/// A full screen while it is up: the alternate screen, and a full-screen
/// terminal drawing on it.
///
/// It is the restore guard: dropping it leaves the alternate screen. So every
/// way out of [`run`] that drops its locals gives the user the main screen and
/// its scrollback as they were: `q`, the end of the run, `?`, and the
/// `resume_unwind` of an app panic. The hard abort is the one exit that runs no
/// destructors. It reads [`ALT_SCREEN_UP`] instead.
///
/// The panic hook never touches the alternate screen, because it also fires for
/// a panic that is caught, while the screen stays up.
///
/// The inline terminal is kept, untouched, while this is up: rebuilding it
/// costs a cursor query, which must not run while the input stream is live.
struct FullScreen {
    terminal: StderrTerminal,
    /// The terminal was resized since the last draw: the next one repaints
    /// every cell, not only the ones that changed. See [`FullScreen::draw`].
    resized: bool,
    /// The mouse's selection. While the left button is held, the frame of the
    /// press is drawn in place of the view's (see [`super::select`]).
    select: Selection,
    /// Whether the approval view was up at the press. If the screen changed
    /// before the release, the click is dropped: it must not be matched
    /// against a hit map the user never saw.
    press_approval: bool,
    /// When a motion report last drew the selection. Motion reports draw at
    /// most every [`SELECT_REPAINT`]; the tick draws what they skip.
    painted: Instant,
    /// The note a copy leaves on the hint row, and when it was made.
    notice: Option<(String, Instant)>,
}

/// The least time between two draws of a selection from motion reports: a
/// burst of them over a slow link draws once, not once per report.
const SELECT_REPAINT: Duration = Duration::from_millis(16);
/// How long a copy's note stays on the hint row.
const NOTICE_FOR: Duration = Duration::from_millis(1500);
/// The hint row while a press is held.
const SELECTING_HINT: &str = " selecting · release to copy · any key cancels";

impl FullScreen {
    /// Switch to the alternate screen, and capture the mouse on it when
    /// `mouse`. A full-screen viewport asks the terminal nothing (its size
    /// is an ioctl), so this sends no query.
    fn enter(mouse: bool) -> anyhow::Result<Self> {
        let terminal = Terminal::with_options(
            StderrBackend::new(io::stderr()),
            TerminalOptions {
                viewport: Viewport::Fullscreen,
            },
        )
        .context("building the full-screen terminal")?;
        // Each flag is set before its write. A hard abort in between then
        // undoes a mode that may not be on yet, but never misses one that is.
        ALT_SCREEN_UP.store(true, Ordering::Release);
        // Built before the write, so the `?` below drops it and restores the
        // screen.
        let screen = Self {
            terminal,
            resized: false,
            select: Selection::default(),
            press_approval: false,
            painted: Instant::now(),
            notice: None,
        };
        crossterm::execute!(io::stderr(), EnterAlternateScreen)
            .context("entering the alternate screen")?;
        if mouse {
            MOUSE_UP.store(true, Ordering::Release);
            write_stderr(MOUSE_ON).context("capturing the mouse")?;
        }
        Ok(screen)
    }

    /// Draw a frame. After a resize every cell is written, not only the
    /// ones that changed since the last draw.
    ///
    /// ratatui repaints in full only when the size it reads as it draws
    /// differs from the size of its last draw. Two resizes inside one tick
    /// can end at that same size (a window shrunk and grown back, a zoom
    /// toggled), so ratatui sees no resize. But the terminal reflowed its
    /// screen at the size in between: it cut rows and pushed the top off. A
    /// diff draw would never repair that. `resize` to the current size clears
    /// the screen and resets what ratatui thinks is on it. Unlike `clear`, it
    /// sends no cursor query, which must not race the input stream.
    ///
    /// `lines` makes the view's frame for the area. While a press is held it
    /// is not called: the frozen frame is drawn instead, with the selection
    /// on it. A resize ends the drag, since the frozen frame does not fit the
    /// new size; so does [`select::IDLE`](super::select::IDLE) with no mouse
    /// report. A pointer held past a pane's edge scrolls the pane one step
    /// here, since a still pointer sends no report.
    fn draw(
        &mut self,
        now: Instant,
        lines: impl FnOnce(Rect) -> Vec<Line<'static>>,
    ) -> io::Result<()> {
        if std::mem::take(&mut self.resized) {
            self.select.cancel();
            let size = self.terminal.size()?;
            self.terminal.resize(size.into())?;
        }
        self.select.expire(now);
        self.select.tick(now);
        if self
            .notice
            .as_ref()
            .is_some_and(|(_, at)| now.saturating_duration_since(*at) >= NOTICE_FOR)
        {
            self.notice = None;
        }
        let notice = self.notice.as_ref().map(|(text, _)| text.as_str());
        let held = self.select.held();
        let mut misfit = false;
        self.terminal.draw(|fr| {
            let area = fr.area();
            match held {
                Some(d) if d.fits(area) => {
                    d.paint(fr.buffer_mut());
                    hint_row(fr.buffer_mut(), SELECTING_HINT);
                }
                _ => {
                    misfit = held.is_some();
                    fr.render_widget(Paragraph::new(Text::from(lines(area))), area);
                    if let Some(text) = notice {
                        hint_row(fr.buffer_mut(), text);
                    }
                }
            }
        })?;
        if misfit {
            self.select.cancel();
        }
        Ok(())
    }

    /// Handle a left press: draw the view's frame now and return it. The
    /// caller freezes it, so a drag that follows selects from what is on
    /// screen.
    fn freeze(&mut self, lines: impl FnOnce(Rect) -> Vec<Line<'static>>) -> io::Result<Buffer> {
        self.select.cancel();
        if std::mem::take(&mut self.resized) {
            let size = self.terminal.size()?;
            self.terminal.resize(size.into())?;
        }
        let done = self.terminal.draw(|fr| {
            let area = fr.area();
            fr.render_widget(Paragraph::new(Text::from(lines(area))), area);
        })?;
        Ok(done.buffer.clone())
    }

    /// Draw the held selection now instead of on the next tick, at most every
    /// [`SELECT_REPAINT`]. This draws only the frozen frame, never the view's.
    /// A selection that does not fit the screen ends and draws nothing, and
    /// the next tick draws the view. A failed draw is only logged, because the
    /// next tick draws again.
    fn repaint_selection(&mut self, now: Instant) {
        if let Err(e) = self.try_repaint_selection(now) {
            tracing::debug!(error = %e, "drawing the selection");
        }
    }

    fn try_repaint_selection(&mut self, now: Instant) -> io::Result<()> {
        if now.saturating_duration_since(self.painted) < SELECT_REPAINT {
            return Ok(());
        }
        let area = Rect::from((Position::ORIGIN, self.terminal.size()?));
        if self.resized || !self.select.held().is_some_and(|d| d.fits(area)) {
            self.select.cancel();
            return Ok(());
        }
        self.painted = now;
        self.draw(now, |_| Vec::new())
    }

    /// End the drag, if any, without copying. A key does this.
    fn cancel_selection(&mut self) {
        self.select.cancel();
    }
}

/// Write `text` over the frame's last row, the hint row: a selection's own
/// hints, or the note a copy leaves.
fn hint_row(buf: &mut Buffer, text: &str) {
    let area = buf.area;
    let Some(y) = area.bottom().checked_sub(1).filter(|&y| y >= area.top()) else {
        return;
    };
    for x in area.left()..area.right() {
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.reset();
        }
    }
    buf.set_stringn(
        area.left(),
        y,
        text,
        usize::from(area.width),
        ratatui::style::Style::default().fg(ratatui::style::Color::DarkGray),
    );
}

impl Drop for FullScreen {
    fn drop(&mut self) {
        // Turn the mouse off, then leave the screen. Both are written even if
        // they were never turned on, which is harmless. Each flag is cleared
        // after its write, so a hard abort that races this drop writes at most
        // a second "off", and never exits with either mode on.
        drop(write_stderr(MOUSE_OFF));
        MOUSE_UP.store(false, Ordering::Release);
        drop(crossterm::execute!(io::stderr(), LeaveAlternateScreen));
        ALT_SCREEN_UP.store(false, Ordering::Release);
        // When a panic unwinds [`run`] on this thread, the hook printed it on
        // the screen just left. Print it again where the user sees it.
        if std::thread::panicking()
            && let Some(text) = crate::tui::panic::take_for_current_thread()
        {
            print_panic_report(&text);
        }
    }
}

/// What a panic that unwinds [`run`] must undo besides the alternate screen:
/// raw mode, the hidden cursor, and the sink, which holds heph's lines for a
/// terminal that nothing draws.
///
/// The panic hook must not do this, because it also fires for a panic that is
/// caught (a tokio task's). A live dashboard would then read its keys
/// line-buffered. Only an unwind acts here. Every other exit tears the terminal
/// down in order at the end of [`run`], and the hard abort uses the restore
/// closure of `hcore::shutdown`.
struct UnwindRestore {
    sink: LogSink,
}

impl Drop for UnwindRestore {
    fn drop(&mut self) {
        if std::thread::panicking() {
            drop(disable_raw_mode());
            drop(crossterm::execute!(io::stderr(), crossterm::cursor::Show));
            self.sink.switch_to_direct();
        }
    }
}

/// Print a panic's report on the main screen, from the cursor position that
/// leaving the alternate screen restored. What is below it is stale, so it is
/// cleared. Raw mode may still be on, so every line ends in an explicit
/// carriage return.
fn print_panic_report(text: &str) {
    let mut out = String::with_capacity(text.len() + 16);
    out.push_str("\r\x1b[J");
    for line in text.lines() {
        out.push_str(line);
        out.push_str("\r\n");
    }
    let mut stderr = io::stderr().lock();
    drop(stderr.write_all(out.as_bytes()));
    drop(stderr.flush());
}

/// `HEPH_DEBUG_TUI_LOG=<file>`: while `<file>` exists, a thread writes one
/// numbered heph line every 40 ms. The lines are in turn an `INFO`, a `DEBUG`
/// under the `heph_debug_tui_log` target, and a diagnostic.
///
/// It is for the PTY test in `tui_pty.rs` of `crates/bin-e2e`: lines written
/// under a full screen must print once each, in order, on return. That test
/// runs the shipped binary, so the variable works there too. Unset, it costs
/// one environment read.
struct DebugLog {
    stop: std::sync::Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl DebugLog {
    fn from_env(sink: &LogSink) -> Option<Self> {
        let file = std::path::PathBuf::from(std::env::var_os("HEPH_DEBUG_TUI_LOG")?);
        tracing::warn!(
            var = "HEPH_DEBUG_TUI_LOG",
            "a test-only knob is set: this run writes test lines; unset it"
        );
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let thread = std::thread::Builder::new()
            .name("heph-debug-tui-log".into())
            .spawn({
                let (stop, sink) = (std::sync::Arc::clone(&stop), sink.clone());
                move || {
                    let mut n = 0u64;
                    while !stop.load(Ordering::Acquire) {
                        if file.exists() {
                            n += 1;
                            match n % 3 {
                                0 => sink
                                    .write_diagnostic(&format!("heph-debug-log {n} diagnostic\n")),
                                1 => tracing::info!("heph-debug-log {n} info"),
                                _ => tracing::debug!(
                                    target: "heph_debug_tui_log",
                                    "heph-debug-log {n} debug"
                                ),
                            }
                        }
                        std::thread::sleep(Duration::from_millis(40));
                    }
                }
            })
            .ok()?;
        Some(Self { stop, thread })
    }

    fn stop(self) {
        self.stop.store(true, Ordering::Release);
        drop(self.thread.join());
    }
}

/// `HEPH_DEBUG_TUI_PANIC`: make the run panic once it ends, for the PTY tests
/// that check that the terminal is restored after a panic (`tui_pty.rs` of
/// `crates/bin-e2e`). Those tests run the shipped binary, so the variable works
/// there too. Unset, it costs one environment read per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DebugPanic {
    /// The app task panics a second after it returns: the `resume_unwind`
    /// path.
    App,
    /// The backend panics once the finished run has been held under the
    /// dashboard for half a second: the unwind path.
    Backend,
    /// A separate task panics once, as the first full screen goes up, and
    /// tokio catches it. The run goes on, so the screen and raw mode must stay.
    Caught,
}

impl DebugPanic {
    fn from_env() -> Option<Self> {
        let knob = match std::env::var_os("HEPH_DEBUG_TUI_PANIC")?.to_str()? {
            "app" => Self::App,
            "backend" => Self::Backend,
            "caught" => Self::Caught,
            _ => return None,
        };
        tracing::warn!(
            var = "HEPH_DEBUG_TUI_PANIC",
            ?knob,
            "a test-only knob is set: this run panics on purpose; unset it"
        );
        Some(knob)
    }

    #[expect(clippy::panic, reason = "a deliberate panic is the knob's whole job")]
    fn fire(self) -> ! {
        panic!("HEPH_DEBUG_TUI_PANIC={self:?}: a deliberate panic")
    }
}

pub async fn run<A: App + 'static>(
    app: A,
    sink: LogSink,
    shutdown: ShutdownTrigger,
    slot: Option<&SessionSlot>,
    dashboard: bool,
) -> anyhow::Result<A::Output> {
    // Declared outside the loop, so its aggregated state survives a pause and
    // its resume. Only the terminal is rebuilt.
    let mut view = app.tui_view();
    if dashboard {
        // Pinned before the first frame, so the first tick enters the full
        // screen before anything is drawn in the inline viewport.
        view.pin_dashboard();
    }
    // This backend prints no session start line, because the TUI owns the
    // terminal. `heph session list` shows the session.
    let session_tap = slot
        .and_then(|s| s.open(view.session_header(), true))
        .map(|s| s.tap);
    // After `open`, so the process's own session is never named as a holder.
    let holders = super::lock_holders(&app, slot);
    view.name_lock_holders(holders.clone());
    // The view's row count depends on the terminal height. It is read before the
    // viewport is built, so the first frame has the right size, and resize
    // events keep it current.
    let mut term_height = crossterm::terminal::size()
        .map(|(_, h)| h)
        .unwrap_or(24)
        .max(1);
    // Computed again, and the viewport rebuilt, when the terminal is resized.
    let mut rows = view.rows(term_height);
    let mut rx = sink.switch_to_buffered();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel();
    // The build events. The sender goes to the app through `AppContext`, and
    // into its request state. This loop keeps the receiver.
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let mut view_tap = session_tap.clone().map(|tap| ViewTap::new(tap, &view));
    let mut build_events: Option<TappedReceiver> =
        Some(TappedReceiver::new(event_rx, session_tap, holders));

    record_raw_mode_restore();
    enable_raw_mode().context("enabling raw mode")?;
    // Declared before the full screen's guard, so it drops after it: the
    // alternate screen is left first, in raw mode, as on every other exit.
    let _unwind = UnwindRestore { sink: sink.clone() };
    // `StderrBackend` sends the cursor query to stderr. crossterm always sends
    // it to stdout, so `cmd | wc -l` would get the `\x1b[6n` bytes in its pipe
    // and count wrong.
    let mut terminal = Terminal::with_options(
        StderrBackend::new(io::stderr()),
        TerminalOptions {
            viewport: Viewport::Inline(rows),
        },
    )
    .context("building inline terminal")?;
    terminal.autoresize()?;
    // The dashboard's screen while it is up. Dropping it restores the terminal.
    let mut full: Option<FullScreen> = None;
    let mouse = mouse_wanted();
    let mut replay = Replay::default();

    let mut events: Option<EventStream> = Some(EventStream::new());
    let suppression = shutdown.suppression();

    // Shared with the app's request state: the engine counts its background
    // sandbox cleanups here. The loop renders until the app has finished and
    // this counter is zero. So the run visibly stays up during the cleanups,
    // and the process does not end while the cleaner thread removes a
    // directory.
    let bg_pending = hcore::pending::Pending::new_counter();
    let ctx = AppContext::with_control(
        sink.clone(),
        control_tx,
        Some(event_tx),
        std::sync::Arc::clone(&bg_pending),
    );
    // The app runs on its own task, so its heavy sync work (`block_in_place` for
    // filesystem scans, Starlark evaluation) does not block this task's ticker.
    // Another worker polls this task, and the spinner keeps moving.
    let debug_panic = DebugPanic::from_env();
    let mut caught_fired = false;
    let debug_log = DebugLog::from_env(&sink);
    let mut app_handle = tokio::spawn(async move {
        let out = app.run(ctx).await;
        if debug_panic == Some(DebugPanic::App) {
            // The panic must come while a full screen is up. This is long
            // enough for the resume after the named target to put the
            // dashboard back.
            tokio::time::sleep(Duration::from_secs(1)).await;
            DebugPanic::App.fire();
        }
        out
    });

    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut spinner_idx: usize = 0;
    let mut bell = Bell::default();
    // Read once: the terminal does not change under a run.
    let notify = Notify::from_env(|k| std::env::var_os(k));
    let mut paused = false;
    // A resume received but not yet carried out. Rebuilding the viewport costs a
    // cursor query, one terminal round-trip, so the resume waits for the next
    // tick. A pause that comes first cancels it, and a run that ends first exits
    // still paused. The usual case is the pause that prints a run's results at
    // the very end: its resume would only build a box to tear it down again.
    let mut resume_pending = false;
    // Set by `Control::StayPaused`: no resume is carried out from then on.
    let mut stay_paused = false;
    let mut cols = terminal_cols(&terminal);
    // Set when a resize event arrives, and handled at the next tick. A burst of
    // resizes then costs at most one re-anchor per tick, not one blocking cursor
    // query per event.
    let mut needs_resize = false;

    // The app's result once its future resolves. The loop does not end there:
    // the TUI stays up and renders until the background cleanups are done too.
    let mut end: RunEnd<anyhow::Result<A::Output>> = RunEnd::new();
    let result: anyhow::Result<A::Output> = loop {
        // Exit once the app has finished and no background work is left, unless
        // a full screen holds the run. A stop under way (a ctrl-c that stopped,
        // or a signal: INT, TERM, HUP) is never held: it ends the run on any
        // screen.
        if let Some(r) = end.exit(bg_drained(&bg_pending), shutdown.fired(), &view) {
            break r;
        }
        tokio::select! {
            res = &mut app_handle, if !end.app_finished() => {
                let stopped = shutdown.fired();
                let res = match res {
                    Ok(inner) => inner,
                    Err(join_err) if join_err.is_panic() => {
                        let payload = join_err.into_panic();
                        // The hook printed this panic on the full screen, if
                        // one is up. Leave that screen, then print the panic
                        // again on the main screen.
                        if full.take().is_some() {
                            print_panic_report(&crate::tui::panic::take_for_payload(&*payload));
                        }
                        std::panic::resume_unwind(payload)
                    }
                    Err(join_err) => Err(anyhow::Error::new(join_err).context("app task")),
                };
                end.app_done(res, now_unix_ms(), stopped, &mut view);
            }
            ctrl = control_rx.recv() => {
                match ctrl {
                    Some(Control::Pause(ack, kind)) => {
                        // Leaving raw mode turns the terminal's ISIG on again, so
                        // from here until the resume a Ctrl-C is a real SIGINT,
                        // not a key event. Ignore it only when the pause gives
                        // the keyboard to something else (`--shell`): a Ctrl-C in
                        // that session is not a request to cancel the build.
                        //
                        // In a plain pause (a diagnostic, a stdout flush, a
                        // target running with the terminal attached) the press is
                        // for heph. The event stream is dropped below, so nothing
                        // reads keys, and the SIGINT is the only way to stop.
                        // Without it, `heph run //pkg:target` has no working
                        // Ctrl-C while that target runs, and no abort on the
                        // second press.
                        //
                        // Set even when already paused: this cancels a resume
                        // still pending, and this pause may own the input where
                        // the last one did not.
                        suppression.set(kind.owns_input());
                        resume_pending = false;
                        if !paused {
                            // Leave the alternate screen first, with raw mode
                            // still on, so the target gets the main screen. The
                            // view still has its dashboard up, so the next tick
                            // after the resume puts it back. The lines that the
                            // dashboard kept off the terminal are printed
                            // before the target writes anything.
                            if full.take().is_some() {
                                replay.start(&sink);
                            }
                            replay.finish(&mut terminal, cols).await;
                            // Drop the `EventStream` before `clear()`. `clear()`
                            // sends a cursor query (`get_cursor_position`) and
                            // reads the reply through crossterm's single global
                            // reader. A live `EventStream` holds that reader, so
                            // the query would deadlock (see `stderr_backend.rs`).
                            // The resume builds a new stream.
                            events = None;
                            // No time budget here, unlike on a tick. The resume
                            // gets a new channel from `LogSink::switch_to_buffered`
                            // and drops this `rx`, so a line left in it would be
                            // lost.
                            drain_logs_to_terminal(&mut terminal, &mut rx, cols, None, replay.through);
                            // Not `terminal.clear()`, which puts the cursor back
                            // at the bottom of the box. What is written during the
                            // pause must start at the top of the box. Otherwise
                            // the cleared rows stay as a blank gap, because the
                            // resume anchors the box below that output.
                            collapse_inline_viewport(&mut terminal);
                            drop(terminal.show_cursor());
                            drop(disable_raw_mode());
                            flip_sink_to_direct_draining_the_gap(&sink, &mut rx, replay.through);
                            paused = true;
                        }
                        if ack.send(()).is_err() {
                            // The receiver is gone, so nothing waits for the ack.
                        }
                    }
                    Some(Control::Resume) if paused => {
                        // The next tick rebuilds the terminal (see
                        // `resume_pending`), but a Ctrl-C counts for heph again
                        // from here. In a run that stays paused, the resume of a
                        // later pause (a diagnostic printed after the tool)
                        // leaves the TUI down.
                        resume_pending = !stay_paused;
                        suppression.set(false);
                    }
                    Some(Control::Resume) => {}
                    Some(Control::StayPaused) => {
                        // The terminal is handed over until the process exits
                        // (`OwnedPauseGuard::keep_until_exit`). Nothing reads
                        // the keyboard again, so no key could leave a held
                        // screen. The run ends as if `q` had been pressed.
                        stay_paused = true;
                        resume_pending = false;
                        end.quit = true;
                    }
                    None => {}
                }
            }
            maybe_evt = async {
                match events.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            }, if !paused => {
                if let Some(Ok(ev)) = &maybe_evt
                    && stop_arm::disarms(ev)
                {
                    view.disarm_stop();
                }
                // A key ends a drag without copying: the key acts on the
                // view, which the frozen frame would otherwise hide.
                if let Some(Ok(Event::Key(_))) = &maybe_evt
                    && let Some(f) = full.as_mut()
                {
                    f.cancel_selection();
                }
                match maybe_evt {
                    Some(Ok(ev)) if stop_arm::is_ctrl_c(&ev) => {
                        // On a full screen the first press only arms the stop.
                        // The view decides which press this is (see
                        // `stop_arm`).
                        let finished = end.app_finished();
                        if view.ctrl_c(now_unix_ms(), finished, shutdown.fired()) == CtrlC::Stop {
                            shutdown.trigger();
                            // Also quits a viewport held open after the run finished.
                            end.quit = true;
                        }
                    }
                    // Outside the main view, `q` returns to it, like Esc. On the
                    // main view it quits a held (finished) viewport. During a
                    // search it is query text, taken by an arm below.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char('q'),
                        kind: KeyEventKind::Press,
                        ..
                    }))) if !view.is_searching() => end.quit_key(&mut view),
                    // `y`/`n`/`Y`/`N` decide only in the approval view, so a
                    // `y` typed for something else never approves, and `n`
                    // keeps its search meaning elsewhere. While that view is
                    // up, these arms come before the ones below.
                    Some(Ok(Event::Key(key)))
                        if decision_key(&key, view.in_approval_view()).is_some() =>
                    {
                        if let Some(decide) = decision_key(&key, true) {
                            view.approval_decide(decide, now_unix_ms());
                        }
                    }
                    // ←/→ switch notices; Enter decides nothing there.
                    Some(Ok(Event::Key(KeyEvent {
                        code: code @ (KeyCode::Left | KeyCode::Right),
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.in_approval_view() => view.tab(code == KeyCode::Right),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Enter,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.in_approval_view() => {}
                    // Enter on the inline prompt row, and `v` on any full
                    // screen, open the oldest pending request.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Enter,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if !view.full_screen() && !view.is_searching() => {
                        let _opened = view.approval_open();
                    }
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char('v'),
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.full_screen() && !view.is_searching() => {
                        let _opened = view.approval_open();
                    }
                    // While the `/` filter captures input, printable keys, Backspace
                    // and Enter edit the query instead of firing the shortcuts
                    // below. These arms must precede the char shortcuts.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char(c),
                        modifiers,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.is_searching() && !modifiers.contains(KeyModifiers::CONTROL) => {
                        view.search_input(c)
                    }
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Backspace,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.is_searching() => view.search_backspace(),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Enter,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.is_searching() => view.search_confirm(),
                    // Enter / `l` on a full screen's row: open that target.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Enter,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.full_screen() => view.open_selected(false),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char('l'),
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.full_screen() => view.open_selected(true),
                    // A full screen's own keys (the target Log tab's).
                    Some(Ok(Event::Key(KeyEvent {
                        code,
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.full_screen() && screen_key(code).is_some() => {
                        if let Some(key) = screen_key(code) {
                            view.screen_key(key);
                        }
                    }
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Up,
                        kind: KeyEventKind::Press,
                        ..
                    }))) => view.scroll(-1),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Down,
                        kind: KeyEventKind::Press,
                        ..
                    }))) => view.scroll(1),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Tab,
                        kind: KeyEventKind::Press,
                        ..
                    }))) => view.tab(true),
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::BackTab,
                        kind: KeyEventKind::Press,
                        ..
                    }))) => view.tab(false),
                    // `m` narrows the dashboard to the matched targets, and
                    // back. The inline rows have no scope to toggle.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char('m'),
                        kind: KeyEventKind::Press,
                        ..
                    }))) if view.full_screen() => view.toggle_scope(),
                    // `/` opens the addr filter on the Done/Failed tabs (no-op on
                    // the live view). While searching it is captured as input above.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Char('/'),
                        kind: KeyEventKind::Press,
                        ..
                    }))) => view.search_start(),
                    // Esc clears the filter, confirmed or still being typed. With
                    // no filter it returns to the main view.
                    Some(Ok(Event::Key(KeyEvent {
                        code: KeyCode::Esc,
                        kind: KeyEventKind::Press,
                        ..
                    }))) => {
                        if view.has_active_filter() {
                            view.search_cancel();
                        } else {
                            view.back_to_main();
                        }
                    }
                    // The mouse is captured only while a full screen is up. A
                    // report still in flight when that screen closes arrives
                    // here with no full screen, and is dropped.
                    Some(Ok(Event::Mouse(m))) => {
                        if let Some(f) = full.as_mut() {
                            on_mouse(f, &mut view, m);
                        }
                    }
                    Some(Ok(Event::Resize(w, h))) => {
                        // Only record the size. The tick arm below re-anchors
                        // the terminal, because that sends a cursor query, which
                        // must not race the `EventStream`.
                        cols = w.max(1);
                        term_height = h.max(1);
                        needs_resize = true;
                        if let Some(f) = full.as_mut() {
                            f.resized = true;
                            // Cancel here, not at the next draw. A release before
                            // that draw would copy, or scroll the view, from rows
                            // laid out at the old size.
                            f.cancel_selection();
                        }
                    }
                    _ => {}
                }
            }
            // Runs while paused too: a paused run (an entrypoint, `--shell`) must
            // keep recording its session. `apply` never draws, so this writes
            // nothing to the terminal that was handed over.
            maybe_build_evt = async {
                match build_events.as_mut() {
                    // An event only updates the view. The ticker redraws it.
                    Some(r) => r.recv(|e| view.apply(e)).await,
                    None => std::future::pending().await,
                }
            } => {
                if maybe_build_evt.is_none() {
                    // The request finished and dropped the sender: stop polling.
                    build_events = None;
                }
            }
            // The app is done and only background work delays the exit: wake on
            // the last decrement instead of the next `TICK`.
            () = exit_drain_wake(end.app_finished(), &bg_pending) => {}
            _ = ticker.tick() => {
                // The ticker must run while paused too, although a paused tick
                // draws nothing: the terminal belongs to the interactive child.
                // The tick is the one wake of this loop that cannot be lost.
                //
                // While paused there is no event stream. The other wakes, from
                // the control channel and the app's `JoinHandle`, come from the
                // app task. By the end of a target that task has usually gone
                // through `block_in_place` (the macOS drain path of pluginexec)
                // and lost its runtime core. Its wakes then use tokio's
                // cross-thread wake (`mio::Waker`, a kqueue `EVFILT_USER`),
                // which macOS can drop (see `hproc::proc_exec` and
                // `docs/RCA_MACOS_WAKER.md`). With no ticker, one dropped wake for
                // `Control::Resume` parks this loop forever: the frame is
                // frozen, the engine is idle, and the process never exits.
                //
                // A timer expiry is a kernel timeout on the parked driver, not
                // an `EVFILT_USER` trigger. Each tick re-enters the loop, and
                // the next `select!` polls the control channel again, so it
                // sees a message whose wake was dropped.
                //
                // The session tap comes before the paused `continue`: a label
                // set while the terminal is handed over ("Invoking …") still
                // belongs to the run.
                if let Some(t) = view_tap.as_mut() {
                    t.observe(&view);
                }
                if paused {
                    if !resume_pending {
                        continue;
                    }
                    drop(enable_raw_mode());
                    // What was written during the pause moved the cursor by an
                    // unknown amount, so ratatui's state (`viewport_area`,
                    // `last_known_cursor_pos`, both buffers) is stale. A new
                    // terminal queries the cursor and puts the viewport below
                    // that output instead of over it.
                    //
                    // The view may have changed shape while paused (an
                    // approval prompt came or went), so ask for its row count
                    // again.
                    let resumed_rows = view.rows(term_height);
                    if let Ok(new_term) = Terminal::with_options(
                        StderrBackend::new(io::stderr()),
                        TerminalOptions {
                            viewport: Viewport::Inline(resumed_rows),
                        },
                    ) {
                        terminal = new_term;
                        rows = resumed_rows;
                    }
                    events = Some(EventStream::new());
                    rx = sink.switch_to_buffered();
                    cols = terminal_cols(&terminal);
                    paused = false;
                    resume_pending = false;
                }
                // Before the full-screen check below, because this can close the
                // approval view: its flash ends, or its request left the queue.
                view.advance(now_unix_ms());
                // A request that joined the run's approval queue rings the
                // bell. The first ring comes with a desktop notification that
                // names the request. A paused tick never gets here, because the
                // terminal is the child's then: a request queued during the
                // pause rings on resume. The bytes are written between two
                // frames, never inside one.
                let alert = view.take_approval_bell();
                let out = match bell.tick(alert.is_some(), Instant::now()) {
                    Ring::Quiet => None,
                    Ring::First => alert.map(|a| {
                        let mut out = notify.sequence(&a);
                        out.extend_from_slice(BEL);
                        out
                    }),
                    Ring::Second => Some(BEL.to_vec()),
                };
                if let Some(out) = out {
                    let mut err = io::stderr().lock();
                    drop(err.write_all(&out).and_then(|()| err.flush()));
                }
                // The view opened or closed its full screen.
                if view.full_screen() != full.is_some() {
                    if full.take().is_some() {
                        // Back on the main screen, as the terminal saved it.
                        // The full screen's terminal showed the cursor when it
                        // was dropped, but the inline rows keep it hidden.
                        drop(terminal.hide_cursor());
                        replay.start(&sink);
                    } else if !replay.pending() {
                        // While the last replay still runs, a full screen waits
                        // for it, so that the mark below starts after its lines.
                        //
                        // Every line queued so far is printed before the screen
                        // opens. Each later line is dropped as it arrives, and
                        // the replay prints it on return.
                        let (queued, mark) = sink.replay_mark(&mut rx);
                        for line in queued.iter().filter(|l| l.seq > replay.through) {
                            print_log_bytes(&mut terminal, &line.bytes, cols);
                        }
                        match FullScreen::enter(mouse) {
                            Ok(f) => {
                                full = Some(f);
                                replay.mark = Some(mark);
                            }
                            Err(e) => {
                                tracing::debug!(error = %e, "full screen unavailable");
                                view.back_to_main();
                            }
                        }
                    }
                }
                spinner_idx = (spinner_idx + 1) % SPINNER_FRAMES.len();
                let frame = SPINNER_FRAMES.get(spinner_idx).copied().unwrap_or("");
                if let Some(f) = full.as_mut() {
                    // heph's lines are neither printed nor kept while a full
                    // screen is up. The sink numbered and recorded each one as
                    // it was sent, and the replay reads them back on return.
                    while rx.try_recv().is_ok() {}
                    // After a resize while the full screen is up,
                    // `needs_resize` stays set, so the inline rows are
                    // re-anchored when they are back. The full-screen terminal
                    // reads its size with an ioctl as it draws, and repaints
                    // every cell after a resize.
                    let now = now_unix_ms();
                    drop(f.draw(Instant::now(), |area| {
                        view.render_full(now, area.width, area.height)
                    }));
                    // Panic only after the held dashboard has been up for a
                    // while, so that a test sees it first.
                    if debug_panic == Some(DebugPanic::Backend)
                        && end.held
                        && end.at.is_some_and(|at| now.saturating_sub(at) >= 500)
                    {
                        DebugPanic::Backend.fire();
                    }
                    if debug_panic == Some(DebugPanic::Caught) && !caught_fired {
                        caught_fired = true;
                        // The handle is dropped: nobody resumes the panic.
                        drop(tokio::spawn(async { DebugPanic::Caught.fire() }));
                    }
                    continue;
                }
                // The view changed shape (a prompt came or went). Re-anchor as
                // for a resize, which drops the event stream during the cursor
                // query.
                if view.rows(term_height) != rows {
                    needs_resize = true;
                }
                if needs_resize {
                    // Re-anchor the inline viewport at the new size before drawing.
                    // This drops the `EventStream` and builds a new one with no
                    // `.await` in between, so nothing races the cursor query
                    // (see `stderr_backend.rs`).
                    reanchor_after_resize(&mut terminal, &mut events, &mut cols, &mut rows, |h| {
                        view.rows(h)
                    });
                    needs_resize = false;
                }
                // The drain has a time budget. Only a pause and its resume replace
                // `rx`, so the next tick prints what this one leaves, and no line
                // is lost. While a replay runs, live lines wait and print after
                // it.
                if replay.ready() {
                    replay.finish(&mut terminal, cols).await;
                }
                if !replay.pending() {
                    drain_logs_to_terminal(
                        &mut terminal,
                        &mut rx,
                        cols,
                        Some(LOG_DRAIN_TICK_BUDGET),
                        replay.through,
                    );
                }
                let lines = view.render(frame, now_unix_ms(), cols, rows);
                drop(terminal.draw(|f| {
                    let area = f.area();
                    f.render_widget(Paragraph::new(Text::from(lines)), area);
                }));
            }
        }
    };

    // The run can finish while the TUI is paused (a target holding the terminal,
    // a `BufferedStdout` flush, the pause that prints the results), with a resume
    // pending or not. The pause already did this teardown: it drained `rx`,
    // collapsed the box, showed the cursor, left raw mode and switched the sink
    // to direct writes. The cursor is just below what the target wrote, which is
    // where the summary belongs.
    //
    // So no terminal is rebuilt here. That would cost a cursor query at exit:
    // one terminal round-trip on every `heph r //pkg:target`, or the 2s timeout
    // on a terminal that never answers.
    //
    // Go back to the main screen first (a pause already left the full screen),
    // so the teardown and the summary below are in the scrollback.
    if let Some(d) = debug_log {
        d.stop();
    }
    if full.take().is_some() {
        drop(terminal.hide_cursor());
        replay.start(&sink);
    }
    if !paused {
        // First the lines that the full screen kept off the terminal, then the
        // lines after them.
        replay.finish(&mut terminal, cols).await;
        // Print the lines still queued into the scrollback above the viewport.
        // This must go through the terminal (`insert_before`), which wraps to the
        // viewport width and skips blank lines. `drain_logs_to_stderr` below
        // writes raw bytes, so a blank line left for it is a stray newline after
        // the box.
        drain_logs_to_terminal(&mut terminal, &mut rx, cols, None, replay.through);
        // Collapse the viewport to its origin, so the final summary starts where
        // the box started, not below it.
        collapse_inline_viewport(&mut terminal);
        {
            let backend = terminal.backend_mut();
            drop(backend.show_cursor());
            drop(Backend::flush(backend));
        }
        drop(disable_raw_mode());
    }
    hcore::shutdown::clear_terminal_restore();
    sink.switch_to_direct();
    drain_logs_to_stderr(&mut rx, replay.through);

    // Build events sent just before the app returned may still be in the channel
    // when the loop ends. Apply them, so the final summary covers every event.
    if let Some(r) = build_events.as_mut() {
        r.drain(|e| view.apply(e));
    }

    // Print the final summary to stderr, where the inline viewport was. Its time
    // is the instant the app ended, the same at which the clocks on screen
    // stopped. It is recorded as `Finished`, so a viewer prints the same line and
    // knows that what follows was printed below it.
    let at = end.at.unwrap_or_else(now_unix_ms);
    if end.stopped {
        view.set_stopped();
    }
    view.set_finished(at);
    if let Some(t) = view_tap.as_mut() {
        t.finished(&view, at);
    }
    view.last_render();

    result
}

/// Handle a captured mouse event on the full screen `f`.
///
/// A left press freezes the frame, and a drag selects on it. The drag scrolls
/// the pane it started in when the wheel turns or the pointer is held past the
/// pane's edge. The release copies the selection and says so on the hint row. A
/// release without a drag is a click. A wheel step that does not belong to a
/// drag ends any drag and scrolls the view. Other buttons and modified presses
/// do nothing.
fn on_mouse(f: &mut FullScreen, view: &mut impl TUIAppView, m: MouseEvent) {
    let (col, row) = (m.column, m.row);
    let at = Position::new(col, row);
    let now = Instant::now();
    match m.kind {
        // After esc or `q`, the full screen stays up until the next tick, but
        // the view has no frame of it to freeze.
        MouseEventKind::Down(MouseButton::Left) if m.modifiers.is_empty() && view.full_screen() => {
            let ms = now_unix_ms();
            match f.freeze(|area| view.render_full(ms, area.width, area.height)) {
                Ok(frozen) => {
                    let doc = view.selection_doc(at);
                    f.select.press(frozen, doc, at, now);
                    f.press_approval = view.in_approval_view();
                }
                Err(e) => tracing::debug!(error = %e, "freezing the frame for a selection"),
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if f.select.motion(at, now) == Action::Repaint {
                f.repaint_selection(now);
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let released = f.select.release(at);
            // A click or a scroll must match what the user saw at the press,
            // so drop it when the screen changed since then.
            let same_screen = view.in_approval_view() == f.press_approval;
            if let Some(top) = released.scrolled.filter(|_| same_screen) {
                view.selection_scrolled(top);
            }
            match released.action {
                Action::Click(p) if same_screen => {
                    view.mouse(MouseInput::Click { col: p.x, row: p.y });
                }
                Action::Copy(text) => {
                    let sent = capped(&text);
                    match copy_to_clipboard(sent) {
                        Ok(()) => f.notice = Some((copy_note(sent, &text), now)),
                        Err(e) => tracing::debug!(error = %e, "copying the selection"),
                    }
                }
                Action::Click(_) | Action::Repaint | Action::Nothing => {}
            }
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            let down = m.kind == MouseEventKind::ScrollDown;
            let rows = if down { WHEEL_ROWS } else { -WHEEL_ROWS };
            match f.select.wheel(rows, now) {
                Some(Action::Repaint) => f.repaint_selection(now),
                Some(_) => {}
                None => view.mouse(MouseInput::Wheel { col, row, down }),
            }
        }
        _ => {}
    }
}

/// The most text one copy sends, in bytes: about 87 KB as base64 in the OSC 52.
/// Some terminals silently drop a much larger one, and the note would still say
/// "copied". A longer copy is cut, and the note says so.
const COPY_CAP: usize = 64 * 1024;

/// `text` cut to [`COPY_CAP`] bytes, on a character boundary.
fn capped(text: &str) -> &str {
    text.get(..text.floor_char_boundary(COPY_CAP))
        .unwrap_or(text)
}

/// The hint-row note for a copy that sent `sent` of the selected `text`.
fn copy_note(sent: &str, text: &str) -> String {
    let n = sent.chars().count();
    let what = if sent.len() < text.len() {
        format!("the first {n} of {} chars", text.chars().count())
    } else {
        format!("{n} char{}", if n == 1 { "" } else { "s" })
    };
    format!(
        " copied {what} (OSC 52) · not on your clipboard? HEPH_NO_MOUSE=1 gives the terminal its own selection"
    )
}

/// Put `text` on the system clipboard through the terminal, with an OSC 52
/// ("set the clipboard selection to this base64"). A terminal may ignore it, and
/// so may a multiplexer that is not set to pass it on (tmux's default for
/// `set-clipboard`). heph cannot tell: that takes a query, which would race the
/// input stream.
fn copy_to_clipboard(text: &str) -> io::Result<()> {
    crossterm::execute!(
        io::stderr(),
        crossterm::clipboard::CopyToClipboard::to_clipboard_from(text)
    )
}

/// The decision `key` asks for: `y`/`n`/`Y`/`N` pressed (without ctrl)
/// while the approval view is up. Anywhere else no key decides, so `n`
/// still goes to the next match of a log search.
pub(crate) fn decision_key(key: &KeyEvent, in_approval_view: bool) -> Option<Decide> {
    if !in_approval_view
        || key.kind != KeyEventKind::Press
        || key.modifiers.contains(KeyModifiers::CONTROL)
    {
        return None;
    }
    match key.code {
        KeyCode::Char(c) => Decide::of(c),
        _ => None,
    }
}

/// The full-screen key `code` stands for, if any.
pub(crate) fn screen_key(code: KeyCode) -> Option<ScreenKey> {
    Some(match code {
        KeyCode::Char('f') => ScreenKey::Follow,
        KeyCode::Char('g') | KeyCode::Home => ScreenKey::Top,
        KeyCode::Char('G') | KeyCode::End => ScreenKey::Bottom,
        KeyCode::Char('w') => ScreenKey::Wrap,
        KeyCode::Char('n') => ScreenKey::Next,
        KeyCode::Char('N') => ScreenKey::Prev,
        KeyCode::PageUp => ScreenKey::PageUp,
        KeyCode::PageDown => ScreenKey::PageDown,
        _ => return None,
    })
}

/// Whether no background work is left to delay the exit.
fn bg_drained(bg_pending: &hcore::pending::Pending) -> bool {
    bg_pending.load(std::sync::atomic::Ordering::Acquire) == 0
}

/// Resolves when the last background work ends, if the app has finished and work
/// is left. Otherwise it never resolves. So a held viewport (the count is
/// already zero, and it waits for `q`) does not spin the loop, and the loop does
/// not wake each time the count reaches zero while the app runs.
async fn exit_drain_wake(app_done: bool, bg_pending: &hcore::pending::Pending) {
    if app_done && !bg_drained(bg_pending) {
        bg_pending.wait_drained().await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// The run's end, as the loop sees it: the app's result once its future
/// resolved, and whether the finished run is held on screen.
struct RunEnd<R> {
    /// The app's result, from the moment its future resolved until the
    /// loop leaves with it.
    result: Option<R>,
    /// When the app's future resolved: the instant the run ended.
    at: Option<u64>,
    /// Whether a stop (a ctrl-c that stopped, or a signal: INT, TERM, HUP) had
    /// reached the run when the app ended. The final line then says "stopped".
    /// Read at that instant, so the ctrl-c that quits a held, finished run
    /// does not count.
    stopped: bool,
    /// Set once the finished run is held open on a full screen. The viewport
    /// then renders until the user quits it.
    held: bool,
    /// Set by `q` / Ctrl-C to break out of a held viewport.
    quit: bool,
}

impl<R> RunEnd<R> {
    fn new() -> Self {
        Self {
            result: None,
            at: None,
            stopped: false,
            held: false,
            quit: false,
        }
    }

    /// The app's future resolved at `at` with `result`. The run is over, even if
    /// background work (sandbox removal, cache uploads) goes on. So the view
    /// shows the end at once: the dashboard's title says how the run ended, and
    /// every clock on screen stops at `at`.
    fn app_done(&mut self, result: R, at: u64, stopped: bool, view: &mut impl TUIAppView) {
        if stopped {
            view.set_stopped();
        }
        view.set_finished(at);
        self.result = Some(result);
        self.at = Some(at);
        self.stopped = stopped;
    }

    /// `q`, outside a search.
    fn quit_key(&mut self, view: &mut impl TUIAppView) {
        if self.holds(view) {
            // The run ended while a dashboard was open: `q` leaves from any
            // screen, once the background work is done.
            self.quit = true;
        } else if view.is_on_main_view() || view.quits_from_any_screen() {
            if !self.app_finished() {
                view.quit_while_running();
            }
            // In a viewer, `q` detaches. It leaves even when the feed has
            // already seen the session end, which would otherwise hold it.
            if view.quits_from_any_screen() {
                self.quit = true;
            }
        } else {
            view.back_to_main();
        }
    }

    /// Whether the app has finished, and its result is still here.
    fn app_finished(&self) -> bool {
        self.result.is_some()
    }

    /// Whether the finished run is held on screen, or will be once the
    /// background work is done. `q` then leaves from any screen.
    fn holds(&self, view: &impl TUIAppView) -> bool {
        self.held || (self.app_finished() && view.hold_after_finish())
    }

    /// The app's result, when the loop must leave with it: the background work
    /// is done (`drained`) and the run is not held on screen. A run that ended
    /// on a full screen is held until the user quits, a stop is under way
    /// (`stopping`), or the user closes the dashboard.
    fn exit(&mut self, drained: bool, stopping: bool, view: &impl TUIAppView) -> Option<R> {
        if !drained || self.result.is_none() {
            return None;
        }
        if self.held {
            if self.quit || stopping || !view.hold_after_finish() {
                return self.result.take();
            }
            return None;
        }
        if view.hold_after_finish() && !stopping && !self.quit {
            self.held = true;
            return None;
        }
        self.result.take()
    }
}

/// Capture stderr's `termios` before raw mode changes it, and register a
/// restore closure with `hcore::shutdown`. The closure is the only thing that
/// runs when the second Ctrl-C ends the run through the hard abort of
/// `bootstrap` (`_exit`, which skips destructors).
///
/// It restores cooked mode and shows the cursor with direct syscalls only,
/// never with crossterm. crossterm has a mutex for raw mode, which another
/// thread could hold during the abort.
///
/// When `tcgetattr` fails (stderr is redirected, not a tty), nothing is
/// registered. The hard abort of such a run then writes no escape bytes into
/// the redirected output.
fn record_raw_mode_restore() {
    let fd = io::stderr().as_raw_fd();
    let mut termios = std::mem::MaybeUninit::<libc::termios>::uninit();
    // SAFETY: `fd` is stderr's descriptor, valid for the process lifetime;
    // `termios.as_mut_ptr()` points at valid, correctly-sized storage for
    // `tcgetattr` to write into.
    let rc = unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) };
    if rc != 0 {
        return;
    }
    // SAFETY: `tcgetattr` returned success above, so `termios` is initialized.
    let termios = unsafe { termios.assume_init() };
    hcore::shutdown::set_terminal_restore(move || {
        // Nothing else may write to the terminal from here to `_exit`. The
        // render loop draws on its own thread until then, and a frame flushed
        // after the bytes below would hide the cursor again, or draw the
        // dashboard over the main screen. Every frame goes through
        // `io::Stderr`, so this takes its lock and never releases it. A frame
        // being written finishes first. The writes below are `libc::write`s,
        // which do not take the lock. This runs in a task, not in a signal
        // handler, so it may allocate.
        let _held: &'static mut io::StderrLock<'static> = Box::leak(Box::new(io::stderr().lock()));
        // First undo the dashboard's mouse capture and alternate screen:
        // `_exit` runs no destructor, so [`FullScreen`] is never dropped. A
        // capture left on would turn every click in the user's shell into
        // escape codes. Leaving the screen restores the main screen and its
        // scrollback before the notice below.
        if MOUSE_UP.load(Ordering::Acquire) {
            // SAFETY: as for the notice below, the pointer is valid for exactly
            // its own length, and a short write is ignored.
            unsafe {
                libc::write(fd, MOUSE_OFF.as_ptr().cast(), MOUSE_OFF.len());
            }
        }
        if ALT_SCREEN_UP.load(Ordering::Acquire) {
            // SAFETY: as for the notice below, the pointer is valid for exactly
            // its own length, and a short write is ignored.
            unsafe {
                libc::write(fd, LEAVE_ALT_SCREEN.as_ptr().cast(), LEAVE_ALT_SCREEN.len());
            }
        }
        // SAFETY: `fd` was a valid, open tty when captured above; `tcsetattr`
        // on an already-closed fd fails harmlessly (EBADF), not UB.
        unsafe {
            libc::tcsetattr(fd, libc::TCSANOW, &termios);
        }
        // Show the cursor, then print a notice on its own line. A `tracing`
        // event would never appear: the log sink prints on the next render
        // tick, and the hard abort does not get that far. Without this write
        // nothing tells the user that heph aborted instead of finishing.
        let notice = b"\r\n\x1b[?25hheph: aborted (second Ctrl-C)\r\n";
        // SAFETY: `notice` is a valid pointer for exactly its own length. The
        // return value is ignored on purpose: this runs right before `_exit`,
        // so nothing can be done about a short write.
        unsafe {
            libc::write(fd, notice.as_ptr().cast(), notice.len());
        }
    });
}

fn terminal_cols(terminal: &StderrTerminal) -> u16 {
    terminal.size().map(|r| r.width).unwrap_or(80).max(1)
}

/// Re-anchor an inline viewport to the backend's current size. `autoresize()`
/// runs `compute_inline_size` again, which sends a cursor query through the
/// backend. This is generic and does not handle the `EventStream`, so a test can
/// run it on a `TestBackend`.
fn reanchor_terminal<B: ratatui::backend::Backend>(terminal: &mut Terminal<B>) {
    drop(terminal.autoresize());
}

/// Re-anchor the inline viewport after a terminal resize, with the row count
/// that `rows_for_height` gives for the new height.
///
/// `autoresize` sends a cursor query, and so does building the terminal again
/// for a new row count. The reply comes through crossterm's shared reader, which
/// the `EventStream` holds, so the stream must not exist during the query (see
/// `stderr_backend.rs`). There must be no `.await` between the two writes to
/// `events`.
fn reanchor_after_resize(
    terminal: &mut StderrTerminal,
    events: &mut Option<EventStream>,
    cols: &mut u16,
    rows: &mut u16,
    rows_for_height: impl Fn(u16) -> u16,
) {
    *events = None;
    reanchor_inline(terminal, rows, rows_for_height, |desired, _collapsed| {
        Terminal::with_options(
            StderrBackend::new(io::stderr()),
            TerminalOptions {
                viewport: Viewport::Inline(desired),
            },
        )
        .ok()
    });
    *events = Some(EventStream::new());
    // Use the backend size that ratatui re-anchored to.
    *cols = terminal_cols(terminal);
}

/// Re-anchor the inline viewport to the backend's current size.
/// `rows_for_height` must be the view's own rule for its row count, the one that
/// sized the viewport at startup. This is generic over the backend and over how
/// a new terminal is built, so a test can run it on a `TestBackend`.
/// `reanchor_after_resize` adds the handling of the `EventStream`.
///
/// A resize leaves no stale cells only if two things happen, in this order:
///
/// 1. `reanchor_terminal` (`autoresize`) runs. ratatui computes the inline origin
///    again, erases the viewport and resets the back buffer, so the next `draw`
///    repaints everything. Without it, `draw` compares with cells laid out at the
///    old width, and the old end of every row stays on screen.
/// 2. If the row count changed, the old viewport is collapsed, and only then is
///    the terminal rebuilt with the new height. `autoresize` puts the cursor back
///    at the bottom of the live box, and a new terminal anchors its viewport at
///    the cursor. Without the collapse, the box moves down on every resize and
///    leaves a blank gap above it. The collapse puts the cursor at the box's
///    origin, so the new viewport uses the same rows. The rebuild after a pause
///    needs the collapse for the same reason.
fn reanchor_inline<B: Backend>(
    terminal: &mut Terminal<B>,
    rows: &mut u16,
    rows_for_height: impl Fn(u16) -> u16,
    rebuild: impl FnOnce(u16, &mut Terminal<B>) -> Option<Terminal<B>>,
) {
    reanchor_terminal(terminal);
    let term_height = terminal.size().map(|r| r.height).unwrap_or(24).max(1);
    let desired = rows_for_height(term_height);
    if desired == *rows {
        return;
    }
    collapse_inline_viewport(terminal);
    if let Some(new_term) = rebuild(desired, terminal) {
        *terminal = new_term;
        *rows = desired;
    }
}

/// Collapse the inline viewport: erase the box and leave the cursor at the
/// viewport's origin (top-left). Used at pause, at exit, and before a resize
/// rebuilds the terminal. What is written next (the output of the pause, the
/// final summary, or the re-anchored box) then starts where the box started, not
/// below it.
///
/// Unlike [`ratatui::Terminal::clear`], this sends no cursor query, which could
/// race crossterm's reader. It also does not put the cursor back at the bottom
/// of the box. That would leave the cleared rows as a blank gap: the output of a
/// pause would start at the bottom of the box, and the resume would anchor the
/// box one viewport height lower.
///
/// The empty `draw` erases the box. `Frame::area().y` is ratatui's own inline
/// anchor.
fn collapse_inline_viewport<B: Backend>(terminal: &mut Terminal<B>) {
    let mut anchor_row: u16 = 0;
    drop(terminal.draw(|f| anchor_row = f.area().y));
    let backend = terminal.backend_mut();
    drop(backend.set_cursor_position(Position {
        x: 0,
        y: anchor_row,
    }));
    drop(backend.clear_region(ClearType::AfterCursor));
}

/// Print the queued log lines into the terminal's scrollback. `budget` limits
/// how long one call may take:
///
/// - `None` prints every queued line. A pause and the exit need this, because
///   `rx` is replaced or dropped afterwards, and a line left in it is lost.
/// - `Some(d)` stops once `d` has passed and leaves the rest in `rx`. This is
///   safe only on a tick, where a later call drains the same `rx`.
///
/// The budget is checked between messages: a message taken off the channel is
/// always printed in full.
///
/// A line numbered at most `through` is dropped: a replay printed it already.
fn drain_logs_to_terminal<B: Backend>(
    terminal: &mut Terminal<B>,
    rx: &mut mpsc::UnboundedReceiver<SinkLine>,
    cols: u16,
    budget: Option<Duration>,
    through: u64,
) {
    let deadline = budget.map(|d| Instant::now() + d);
    while let Ok(SinkLine { seq, bytes }) = rx.try_recv() {
        if seq > through {
            print_log_bytes(terminal, &bytes, cols);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
    }
}

/// Print one of heph's lines into the scrollback above the inline viewport,
/// wrapped to `cols`. Blank lines are skipped.
fn print_log_bytes<B: Backend>(terminal: &mut Terminal<B>, bytes: &[u8], cols: u16) {
    let cols = cols.max(1);
    let text = bytes
        .into_text()
        .unwrap_or_else(|_| Text::raw(String::from_utf8_lossy(bytes).into_owned()));
    for line in text.lines {
        let width = u16::try_from(line.width()).unwrap_or(u16::MAX);
        if width == 0 {
            continue;
        }
        let rows = rows_needed(width, cols);
        drop(terminal.insert_before(rows, move |buf: &mut Buffer| {
            let area = buf.area;
            Paragraph::new(line)
                .wrap(Wrap { trim: false })
                .render(area, buf);
        }));
    }
}

fn rows_needed(width: u16, cols: u16) -> u16 {
    let cols = cols.max(1);
    if width == 0 {
        return 1;
    }
    let rows = u32::from(width).div_ceil(u32::from(cols));
    u16::try_from(rows).unwrap_or(u16::MAX).max(1)
}

/// Like [`drain_logs_to_terminal`], but writes the raw bytes to stderr.
fn drain_logs_to_stderr(rx: &mut mpsc::UnboundedReceiver<SinkLine>, through: u64) {
    let mut stderr = io::stderr().lock();
    while let Ok(SinkLine { seq, bytes }) = rx.try_recv() {
        if seq > through {
            drop(stderr.write_all(&bytes));
        }
    }
}

/// Switch `sink` to direct writes without losing a queued line.
///
/// A line written after the pause drained `rx` and before this switch still goes
/// into `rx`. It must be printed here: `LogSink::switch_to_buffered` makes a new
/// channel on the next resume, so a line left in the old one is lost.
///
/// `switch_to_direct` is a happens-before boundary: once it returns, no writer
/// can reach `rx`. So a drain right after it gets every such line. The exit
/// drains twice in the same way.
fn flip_sink_to_direct_draining_the_gap(
    sink: &LogSink,
    rx: &mut mpsc::UnboundedReceiver<SinkLine>,
    through: u64,
) {
    sink.switch_to_direct();
    drain_logs_to_stderr(rx, through);
}

/// Prints heph's lines that a full screen kept off the terminal, once that
/// screen closes. While a screen is up, the backend holds only `mark`, never a
/// line's text. The lines are read back from the session's `events.ndjson`.
#[derive(Default)]
struct Replay {
    /// The point in heph's lines at which the open full screen took the
    /// terminal.
    mark: Option<ReplayMark>,
    /// The replay of the screen closed last. It does not run on the render
    /// task, because it waits for the recorder's flush and reads the file.
    running: Option<tokio::task::JoinHandle<(Vec<Vec<u8>>, Replayed)>>,
    /// The number of the last line that a replay covered. A live line with this
    /// number or a lower one is dropped, because the replay had it.
    through: u64,
}

impl Replay {
    /// Start to replay what the screen just closed kept off the terminal.
    fn start(&mut self, sink: &LogSink) {
        if let Some(mark) = self.mark.take() {
            let sink = sink.clone();
            self.running = Some(tokio::task::spawn_blocking(move || {
                let mut lines = Vec::new();
                let replayed = sink.replay(mark, REPLAY_FLUSH_TIMEOUT, |bytes| {
                    lines.push(bytes.to_vec())
                });
                (lines, replayed)
            }));
        }
    }

    /// Whether a replay has lines still to print. Until they are printed, live
    /// lines wait and no full screen opens.
    fn pending(&self) -> bool {
        self.running.is_some()
    }

    fn ready(&self) -> bool {
        self.running.as_ref().is_some_and(|h| h.is_finished())
    }

    /// Wait for the running replay, if any, and print its lines.
    async fn finish<B: Backend>(&mut self, terminal: &mut Terminal<B>, cols: u16) {
        let Some(handle) = self.running.take() else {
            return;
        };
        match handle.await {
            Ok((lines, replayed)) => {
                for bytes in &lines {
                    print_log_bytes(terminal, bytes, cols);
                }
                self.through = self.through.max(replayed.through);
            }
            Err(e) if e.is_panic() => std::panic::resume_unwind(e.into_panic()),
            Err(e) => tracing::debug!(error = %e, "log replay task"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        COPY_CAP, IntoText, RunEnd, TICK, bg_drained, capped, copy_note, exit_drain_wake,
        rows_needed,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    #[test]
    fn a_copy_under_the_cap_is_sent_whole() {
        let text = "a".repeat(COPY_CAP);
        assert_eq!(capped(&text), text);
        assert!(copy_note(capped(&text), &text).starts_with(" copied 65536 chars (OSC 52)"));
        assert!(copy_note("x", "x").starts_with(" copied 1 char (OSC 52)"));
        assert_eq!(capped(""), "");
    }

    #[test]
    fn a_copy_over_the_cap_is_cut_on_a_char_and_says_so() {
        // 3-byte chars: the cap falls inside one, so the cut lands before it.
        let text = "漢".repeat(COPY_CAP / 3 + 10);
        let sent = capped(&text);
        assert_eq!(sent.len(), COPY_CAP / 3 * 3);
        assert!(text.starts_with(sent));
        let note = copy_note(sent, &text);
        assert!(
            note.starts_with(&format!(
                " copied the first {} of {} chars (OSC 52)",
                COPY_CAP / 3,
                COPY_CAP / 3 + 10
            )),
            "{note}"
        );
    }

    /// The render ticker must fire while the app does sync work between awaits
    /// (`block_in_place` for a filesystem walk or a Starlark evaluation). If the
    /// app and the renderer share one task, that work stops the ticker. So the
    /// app is `tokio::spawn`ed, and another worker polls the renderer.
    ///
    /// This has the structure of `interactive::run` (spawn the app, drive a
    /// ticker beside it) without a real terminal.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn renderer_ticks_while_app_blocks_in_place() {
        const BLOCK_MS: u64 = 400;
        let app = tokio::spawn(async {
            tokio::task::block_in_place(|| std::thread::sleep(Duration::from_millis(BLOCK_MS)));
        });
        tokio::pin!(app);

        let ticks = Arc::new(AtomicUsize::new(0));
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                res = &mut app => { res.expect("app task"); break; }
                _ = interval.tick() => { ticks.fetch_add(1, Ordering::SeqCst); }
            }
        }

        // 400 ms at TICK=80 ms gives about 5 ticks. At least 3 leaves room for
        // scheduler jitter, and is clearly more than the 0 or 1 of a ticker that
        // the app blocks.
        let observed = ticks.load(Ordering::SeqCst);
        assert!(
            observed >= 3,
            "renderer must keep ticking while app is in block_in_place; got {observed} ticks during {BLOCK_MS} ms"
        );
    }

    /// The ticker must run while the TUI is paused. Without it, a run on macOS
    /// can hang after its last target: the frame stays as it was before the
    /// pause, and the process never exits. In `bin-e2e`,
    /// `tui_renders_the_run_and_restores_the_terminal` then hangs on darwin.
    ///
    /// During a pause there is no event stream, so without the ticker only the
    /// control channel and the app's `JoinHandle` can wake the loop. Those wakes
    /// come from the app task, which has usually lost its runtime core in
    /// `block_in_place` (the macOS drain path of pluginexec). They then use
    /// tokio's cross-thread wake, a kqueue `EVFILT_USER`, which macOS can drop
    /// (see `hproc::proc_exec`, `hcore::blocking`). The ticker's wake is a kernel
    /// timeout, which is not dropped, and each tick polls the control channel
    /// again.
    ///
    /// A test cannot force tokio to drop a wake, and `run` needs a real
    /// terminal. So this is a loop of the same shape. The dropped wake is an
    /// atomic set from a plain OS thread, which causes no wake, beside a control
    /// arm that never wakes. If the tick arm had an `if !paused` guard, nothing
    /// would wake this loop, and it would hang until the timeout.
    ///
    /// This does not prove that the tick arm of `run` has no such guard. Only
    /// review checks that line.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paused_loop_keeps_ticking_so_a_wakeless_resume_is_still_observed() {
        use std::sync::atomic::AtomicBool;

        // Stands for a queued resume whose wake was dropped: a poll sees it, but
        // setting it wakes nothing.
        let resume_queued = Arc::new(AtomicBool::new(false));
        {
            let resume_queued = Arc::clone(&resume_queued);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                resume_queued.store(true, Ordering::Release);
            });
        }

        let mut paused = true;
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let outcome = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    // The control channel whose wake never arrives.
                    () = std::future::pending::<()>() => {}
                    _ = interval.tick() => {
                        // As in `run`, the tick arm has no pause guard. While
                        // paused it only re-enters the loop, and so the next
                        // poll sees the queued resume.
                        if paused && resume_queued.load(Ordering::Acquire) {
                            paused = false;
                        }
                        if !paused {
                            break;
                        }
                    }
                }
            }
        })
        .await;

        assert!(
            outcome.is_ok(),
            "a paused loop whose ticker is gated off has no wake source left \
             once a cross-thread wake is dropped; the tick must stay armed \
             while paused"
        );
    }

    /// A paused run keeps recording its session. An entrypoint or `--shell`
    /// holds the terminal for the whole of its run, and `heph session attach`
    /// must keep seeing what it builds during that time.
    ///
    /// `run` needs a real terminal, so two tests cover this. This one drives the
    /// real recording path (`Session`, its tap, `TappedReceiver`) in a loop with
    /// the shape of `run`'s. It takes a `Control::Pause` first, and then every
    /// build event sent must reach `events.ndjson`. The other,
    /// `run_does_not_gate_the_build_event_arm_on_pause`, checks that `run`'s own
    /// arm has no pause guard, which this loop would not notice.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_paused_loop_still_records_build_events() {
        use crate::tui::app::{Control, PauseFor};
        use crate::tui::session::{
            HeaderKind, HolderNames, RecordReader, Session, SessionHeader, SessionRecord,
            SessionRoot, SessionStart, TappedReceiver, files,
        };
        use hcore::events::{BuildEvent, BuildEventKind};
        use tokio::sync::{mpsc, oneshot};

        const SENT: usize = 5;
        let root = tempfile::tempdir().expect("tempdir");
        let session = Session::open(
            &SessionRoot::new(root.path()),
            SessionStart {
                header: SessionHeader {
                    kind: HeaderKind::Build,
                    label: "run //a:shell".into(),
                },
                ..SessionStart::default()
            },
        )
        .expect("open");
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        let mut build_events =
            TappedReceiver::new(event_rx, Some(session.tap()), HolderNames::default());
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();

        // The app: pause the TUI, and only once the pause is acknowledged emit
        // the events, so every one of them arrives while paused.
        let app = tokio::spawn(async move {
            let (ack, acked) = oneshot::channel();
            control_tx
                .send(Control::Pause(ack, PauseFor::Input))
                .expect("pause");
            acked.await.expect("ack");
            for i in 0..SENT {
                let addr = format!("//a:t{i}");
                event_tx
                    .send(BuildEvent {
                        fetch: None,
                        at_unix_ms: 1,
                        kind: BuildEventKind::ResultStart { addr },
                    })
                    .expect("send");
            }
            // Dropping both senders ends the loop below.
        });

        let mut paused = false;
        let mut folded_while_paused = 0;
        let mut control_open = true;
        let looped = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    ctrl = control_rx.recv(), if control_open => match ctrl {
                        Some(Control::Pause(ack, _)) => {
                            paused = true;
                            ack.send(()).expect("ack");
                        }
                        Some(Control::Resume) => paused = false,
                        Some(Control::StayPaused) => {}
                        None => control_open = false,
                    },
                    // As in `run`: no pause guard on this arm.
                    got = build_events.recv(|_| {
                        if paused {
                            folded_while_paused += 1;
                        }
                    }) => if got.is_none() {
                        break;
                    },
                }
            }
        })
        .await;
        assert!(looped.is_ok(), "the paused loop never drained the events");
        app.await.expect("app");
        drop(build_events);
        session.finish(Some(0), false);

        assert_eq!(folded_while_paused, SENT, "every event folded while paused");
        let file = std::fs::File::open(session.dir().join(files::EVENTS)).expect("events");
        let mut reader = RecordReader::new(file);
        let recorded = std::iter::from_fn(|| reader.next_record().expect("read"))
            .filter(|r: &SessionRecord| r.build_event().is_some())
            .count();
        assert_eq!(
            recorded, SENT,
            "every build event emitted while the TUI was paused is recorded"
        );
    }

    /// `run`'s build-event arm must not be guarded on `paused`: with the guard,
    /// a paused run (an entrypoint, `--shell`) stops recording its session for
    /// as long as it holds the terminal. `run` needs a real terminal, so this
    /// reads its source. `a_paused_loop_still_records_build_events` proves that
    /// a loop without the guard records.
    #[test]
    fn run_does_not_gate_the_build_event_arm_on_pause() {
        let src = include_str!("interactive.rs");
        let (_, arm) = src
            .split_once("maybe_build_evt = async {")
            .expect("run's build-event arm");
        let (head, _) = arm.split_once("=> {").expect("the arm's body");
        assert!(
            !head.contains("paused"),
            "run's build-event arm is gated on `paused`, so a paused run stops \
             recording its session:\n{head}"
        );
    }

    /// The loop must not end when the app future resolves: it renders until the
    /// shared counter of background cleanups is zero. This test uses the same
    /// `bg_drained` and `exit_drain_wake` as `run`, without a real terminal.
    ///
    /// The loop must also end on the decrement itself, not on the next `TICK`.
    /// Under paused time it returns at exactly 120 ms, when the counter gets to
    /// zero. A loop that waits for the ticker would return at 160 ms.
    #[tokio::test(start_paused = true)]
    async fn loop_stays_open_until_bg_pending_drains() {
        const DRAIN_AT: Duration = Duration::from_millis(120);
        // App finishes immediately, but leaves 1 unit of background work that a
        // separate task clears after a delay.
        let bg_pending = hcore::pending::Pending::new_counter();
        bg_pending.fetch_add(1, Ordering::AcqRel);
        let app = tokio::spawn(async { 7u8 });
        tokio::pin!(app);

        let started = tokio::time::Instant::now();
        let drainer = {
            let bg = Arc::clone(&bg_pending);
            tokio::spawn(async move {
                tokio::time::sleep(DRAIN_AT).await;
                bg.fetch_sub(1, Ordering::AcqRel);
            })
        };

        let mut app_result: Option<u8> = None;
        let mut ticks_after_app = 0usize;
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let result = loop {
            if let Some(r) = app_result.take() {
                if bg_drained(&bg_pending) {
                    break r;
                }
                app_result = Some(r);
            }
            tokio::select! {
                res = &mut app, if app_result.is_none() => {
                    app_result = Some(res.expect("app task"));
                }
                () = exit_drain_wake(app_result.is_some(), &bg_pending) => {}
                _ = interval.tick() => {
                    if app_result.is_some() {
                        ticks_after_app += 1;
                    }
                }
            }
        };

        drainer.await.expect("drainer");
        assert_eq!(result, 7, "must return the app's value");
        assert!(
            ticks_after_app >= 1,
            "loop must keep rendering after the app finished while bg work drains; got {ticks_after_app} ticks"
        );
        assert_eq!(
            started.elapsed(),
            DRAIN_AT,
            "the loop must exit on the drain, not on the next tick"
        );
    }

    /// `exit_drain_wake` must not resolve while the app runs, even with work
    /// left. It must not resolve when the count is already zero either, or a
    /// held viewport would spin.
    #[tokio::test(start_paused = true)]
    async fn drain_arm_only_resolves_after_the_app_with_work_outstanding() {
        let silent = Duration::from_secs(5);
        let bg = hcore::pending::Pending::new_counter();

        // Count zero, app done (a held viewport): must not resolve.
        assert!(
            tokio::time::timeout(silent, exit_drain_wake(true, &bg))
                .await
                .is_err(),
            "a zero count with the app done must not wake the loop"
        );

        bg.fetch_add(1, Ordering::AcqRel);
        // App still running: the count at zero must not wake the loop.
        let running = exit_drain_wake(false, &bg);
        tokio::pin!(running);
        assert!(
            tokio::time::timeout(silent, running.as_mut())
                .await
                .is_err(),
            "the arm must stay silent while the app runs"
        );

        // App done, work left: resolves exactly at the decrement.
        let started = tokio::time::Instant::now();
        let drainer = {
            let bg = Arc::clone(&bg);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(30)).await;
                bg.fetch_sub(1, Ordering::AcqRel);
            })
        };
        exit_drain_wake(true, &bg).await;
        assert_eq!(started.elapsed(), Duration::from_millis(30));
        drainer.await.expect("drainer");
    }

    /// A copy of the held-viewport logic of `interactive::run`. When the app
    /// finishes while the user is not on the main view (`hold_after_finish ==
    /// true`), the loop must render until the user quits (`q` or Ctrl-C). It must
    /// never exit on its own.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn held_viewport_waits_for_explicit_quit() {
        let app = tokio::spawn(async { 7u8 });
        tokio::pin!(app);

        let mut app_result: Option<u8> = None;
        let mut held = false;
        let mut quit = false;
        // The user is not on the main view when the app finishes.
        let hold_after_finish = true;
        let mut ticks_after_finish = 0usize;
        let mut interval = tokio::time::interval(TICK);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let result = loop {
            if let Some(r) = app_result.take() {
                // This loop has no background work to wait for.
                if held {
                    if quit {
                        break r;
                    }
                    app_result = Some(r);
                } else if hold_after_finish {
                    held = true;
                    app_result = Some(r);
                } else {
                    break r;
                }
            }
            tokio::select! {
                res = &mut app, if app_result.is_none() => {
                    app_result = Some(res.expect("app task"));
                }
                _ = interval.tick() => {
                    if held {
                        ticks_after_finish += 1;
                        // After a few held frames, the user presses `q`.
                        if ticks_after_finish == 3 {
                            quit = true;
                        }
                    }
                }
            }
        };

        assert_eq!(result, 7, "must return the app's value");
        assert!(
            ticks_after_finish >= 3,
            "held viewport must keep rendering until explicit quit; got {ticks_after_finish}"
        );
    }

    /// The run ends when the app does, not when its background work (sandbox
    /// removal, cache uploads) is done. From that instant the dashboard's title
    /// says how the run ended, and every clock on screen stops, the inline one
    /// included. Otherwise a run whose targets are all done keeps counting, with
    /// no result shown, until its sandboxes are removed.
    #[test]
    fn the_run_ends_on_screen_when_the_app_does_not_when_background_work_drains() {
        use crate::tui::app::TUIAppView;
        use crate::tui::progress::TuiProgressView;
        use crate::tui::progress::test_events::{T0, at, end, exec, start};

        for (error, verdict) in [(None, "✓ done"), (Some("exit 3"), "✗ 1 failed")] {
            let mut view = TuiProgressView::new("Running //p:t");
            view.apply(&at(0, start("//p:t")));
            view.apply(&at(0, exec("//p:t")));
            view.apply(&at(2_000, end("//p:t", error, None)));
            view.open_dashboard();
            let title =
                |v: &mut TuiProgressView, now: u64| v.render_full(now, 100, 14)[0].to_string();
            let line = |v: &TuiProgressView, now: u64| v.render("⠋", now, 100, 1)[0].to_string();

            let mut run = RunEnd::new();
            run.app_done((), T0 + 2_000, false, &mut view);
            // Background work is left: the loop stays up.
            assert_eq!(run.exit(false, false, &view), None);
            let shown = title(&mut view, T0 + 7_000);
            assert!(shown.contains(verdict), "no {verdict:?} in {shown:?}");
            assert!(shown.contains(" 2s "), "clock not frozen at 2s: {shown:?}");
            assert_eq!(
                title(&mut view, T0 + 60_000),
                shown,
                "the clock kept counting"
            );
            assert_eq!(
                line(&view, T0 + 7_000),
                line(&view, T0 + 60_000),
                "the line's clock kept counting"
            );
            // The run is over, so a `q` pressed here quits it, although
            // background work is left.
            assert!(run.holds(&view));

            // Background work done: held on the same dashboard until `q`.
            assert_eq!(run.exit(true, false, &view), None);
            assert_eq!(title(&mut view, T0 + 90_000), shown);
            run.quit = true;
            assert_eq!(run.exit(true, false, &view), Some(()));
        }
    }

    /// `heph session attach`: a viewer that saw its session end stays up on the
    /// dashboard, where a run's own view would leave. It leaves on `q` or on a
    /// Ctrl-C (the stop under way). A viewer that detached leaves at once,
    /// although it is on the dashboard too.
    #[test]
    fn an_attached_view_holds_its_ended_session_until_quit() {
        use crate::tui::app::TUIAppView;
        use crate::tui::progress::TuiProgressView;
        use crate::tui::session::{EndKind, SessionEnd, SessionFeed, SessionId};

        let viewer = |feed: &SessionFeed| {
            TuiProgressView::new("run").attached(SessionId::new(1, 7), feed.clone(), || {})
        };
        let end = SessionEnd {
            kind: EndKind::Exited(Some(3)),
            at_ms: 1_000,
        };

        // Detached: the follow never saw the end.
        let feed = SessionFeed::default();
        let mut view = viewer(&feed);
        let mut run = RunEnd::new();
        run.app_done(3, 2_000, false, &mut view);
        assert!(view.full_screen(), "a viewer is the dashboard");
        assert_eq!(run.exit(true, false, &view), Some(3), "a detach leaves");

        for quit_by_stop in [false, true] {
            let feed = SessionFeed::default();
            let mut view = viewer(&feed);
            feed.set_ended(end);
            let mut run = RunEnd::new();
            run.app_done(3, 2_000, false, &mut view);
            assert!(run.holds(&view), "q leaves from here");
            for _ in 0..3 {
                assert_eq!(run.exit(true, false, &view), None, "held");
            }
            if quit_by_stop {
                assert_eq!(run.exit(true, true, &view), Some(3), "ctrl-c leaves");
            } else {
                run.quit = true;
                assert_eq!(run.exit(true, false, &view), Some(3), "q leaves");
            }
        }
    }

    /// A viewer can get a `q` when its session has already ended but its own app
    /// has not finished reading it (an attach to a finished session, on a slow
    /// machine). It must detach and leave at once. Otherwise the detach ends the
    /// app, the feed has seen the end, and the viewer shows "ended · q to quit"
    /// and waits for a second `q`.
    #[test]
    fn a_viewer_quit_before_its_app_finishes_leaves_although_it_saw_the_end() {
        use crate::tui::progress::TuiProgressView;
        use crate::tui::session::{EndKind, SessionEnd, SessionFeed, SessionId};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let feed = SessionFeed::default();
        let detached = Arc::new(AtomicBool::new(false));
        let mut view = TuiProgressView::new("run").attached(SessionId::new(1, 7), feed.clone(), {
            let detached = Arc::clone(&detached);
            move || detached.store(true, Ordering::Relaxed)
        });
        feed.set_ended(SessionEnd {
            kind: EndKind::Exited(Some(0)),
            at_ms: 1_000,
        });
        let mut run = RunEnd::new();
        run.quit_key(&mut view);
        assert!(detached.load(Ordering::Relaxed), "q detaches the viewer");
        run.app_done(0, 2_000, false, &mut view);
        assert_eq!(run.exit(true, false, &view), Some(0), "the one q leaves");
    }

    /// After `reanchor_terminal`, the inline viewport has the new backend size,
    /// and the next frame is laid out at the new width. If a resize only updated
    /// the width, the next `draw()` would send its cursor query while crossterm's
    /// `EventStream` reads /dev/tty. The box would then be garbled or keep the
    /// old width.
    ///
    /// That race needs a PTY and controlled timing, so this test does not
    /// reproduce it. The cursor of a `TestBackend` is deterministic, so
    /// `compute_inline_size` runs without a tty.
    #[test]
    fn resize_reanchors_inline_viewport_and_reflows() {
        use super::reanchor_terminal;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::buffer::Buffer;
        use ratatui::layout::Position;
        use ratatui::text::Text;
        use ratatui::widgets::Paragraph;
        use ratatui::{TerminalOptions, Viewport};

        fn row_string(buf: &Buffer, y: u16) -> String {
            (buf.area.left()..buf.area.right())
                .filter_map(|x| buf.cell(Position::new(x, y)))
                .map(|c| c.symbol())
                .collect()
        }

        fn draw_view(terminal: &mut Terminal<TestBackend>) {
            let cols = terminal.size().expect("size").width;
            let lines = box_lines(cols, MIN_ROWS);
            terminal
                .draw(|f| {
                    f.render_widget(Paragraph::new(Text::from(lines)), f.area());
                })
                .expect("draw");
        }

        let mut terminal = Terminal::with_options(
            TestBackend::new(80, 24),
            TerminalOptions {
                viewport: Viewport::Inline(MIN_ROWS),
            },
        )
        .expect("terminal");

        draw_view(&mut terminal);

        // Shrink the terminal, then re-anchor, which `run` does while there is no
        // `EventStream`. The new width is wide enough for the idle header: a
        // header that overflows has no closing corner to look for.
        terminal.backend_mut().resize(56, 24);
        reanchor_terminal(&mut terminal);
        draw_view(&mut terminal);

        let buf = terminal.backend().buffer();
        assert_eq!(buf.area.width, 56, "viewport width should track resize");

        // The box has the new width: its right corners are in the last column of
        // the header and footer rows.
        let last_col = buf.area.right() - 1;
        let header_y = (buf.area.top()..buf.area.bottom())
            .find(|&y| row_string(buf, y).trim_start().starts_with('╭'))
            .expect("header row");
        let footer_y = (buf.area.top()..buf.area.bottom())
            .find(|&y| row_string(buf, y).trim_start().starts_with('╰'))
            .expect("footer row");
        assert_eq!(
            buf.cell(Position::new(last_col, header_y))
                .map(|c| c.symbol()),
            Some("╮"),
            "header should close at the new last column: {:?}",
            row_string(buf, header_y)
        );
        assert_eq!(
            buf.cell(Position::new(last_col, footer_y))
                .map(|c| c.symbol()),
            Some("╯"),
            "footer should close at the new last column: {:?}",
            row_string(buf, footer_y)
        );
    }

    /// The fewest rows [`box_lines`] draws a box in: top, one body row, bottom,
    /// and a row under it.
    const MIN_ROWS: u16 = 4;

    /// A view's rows for a terminal height, for the re-anchor tests: a third of
    /// the terminal, at least [`MIN_ROWS`], so 24 and 60 rows differ.
    fn rows_for_height(term_height: u16) -> u16 {
        (term_height / 3).max(MIN_ROWS)
    }

    /// A `cols` × `rows` box: `╭─…─╮`, `│ … │` rows, `╰─…─╯`. It stands for an
    /// inline view taller than one row. Every row is painted, and the right edge
    /// is in the last column.
    fn box_lines(cols: u16, rows: u16) -> Vec<ratatui::text::Line<'static>> {
        let inner = usize::from(cols.saturating_sub(2));
        let edge = |l: char, fill: char, r: char| {
            let mut s = String::with_capacity((inner + 2) * 3);
            s.push(l);
            s.extend(std::iter::repeat_n(fill, inner));
            s.push(r);
            ratatui::text::Line::from(s)
        };
        (0..rows)
            .map(|i| match i {
                0 => edge('╭', '─', '╮'),
                i if i + 1 == rows => edge('╰', '─', '╯'),
                _ => edge('│', ' ', '│'),
            })
            .collect()
    }

    /// The rows with at least one non-blank cell. These tests draw only the box,
    /// so these are the rows of the box and of anything it left behind.
    fn painted_rows(buf: &ratatui::buffer::Buffer) -> Vec<u16> {
        (buf.area.top()..buf.area.bottom())
            .filter(|&y| {
                (buf.area.left()..buf.area.right()).any(|x| !buf[(x, y)].symbol().trim().is_empty())
            })
            .collect()
    }

    /// An inline terminal anchored at `origin_row` with a box already drawn in
    /// it: the state of a live run when SIGWINCH arrives.
    fn live_inline_terminal(
        width: u16,
        height: u16,
        origin_row: u16,
        rows: u16,
    ) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        use ratatui::backend::{Backend, TestBackend};
        use ratatui::layout::Position;
        use ratatui::text::Text;
        use ratatui::widgets::Paragraph;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut backend = TestBackend::new(width, height);
        // Not row 0: there, a cursor sent home would also pass the check that the
        // cursor is at the viewport's origin.
        backend
            .set_cursor_position(Position::new(0, origin_row))
            .expect("park cursor");
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(rows),
            },
        )
        .expect("terminal");

        let lines = box_lines(width, rows);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(Text::from(lines)), f.area()))
            .expect("draw");
        terminal
    }

    /// A resize that changes the row count rebuilds the inline terminal, and
    /// `Terminal::with_options` anchors the new viewport at the cursor.
    /// `autoresize` leaves the cursor at the bottom of the live box, so the
    /// viewport must be collapsed first, which puts the cursor at the box's
    /// origin. Without that, each resize moves the box down by its own height.
    ///
    /// The test compares the origin of the rebuilt box with the origin before the
    /// rebuild. It cannot look for leftover glyphs: `autoresize` has already
    /// erased the old rows, so a missing collapse leaves only a blank gap. Here
    /// the origin would go from 5 to 12 in one resize.
    #[test]
    fn resize_rebuild_anchors_at_the_old_origin_not_the_live_cursor() {
        use super::reanchor_inline;
        use ratatui::Terminal;
        use ratatui::backend::{Backend, TestBackend};
        use ratatui::layout::Position;
        use ratatui::text::Text;
        use ratatui::widgets::Paragraph;
        use ratatui::{TerminalOptions, Viewport};

        const WIDTH: u16 = 80;
        const ORIGIN: u16 = 5;

        let mut rows = rows_for_height(24);
        let mut terminal = live_inline_terminal(WIDTH, 24, ORIGIN, rows);

        let box_before: Vec<u16> = painted_rows(terminal.backend().buffer());
        assert!(
            box_before.first().is_some_and(|&y| y >= ORIGIN),
            "precondition: the box is anchored below row 0, got {box_before:?}"
        );
        // The draw left the cursor at the last cell it wrote, inside the box and
        // not at its origin. A rebuild without the collapse would anchor there.
        assert_ne!(
            terminal
                .backend_mut()
                .get_cursor_position()
                .expect("cursor"),
            Position::new(0, terminal.get_frame().area().y),
            "precondition: a live box leaves the cursor away from the viewport origin"
        );

        // Grow the terminal to a height with another row count, so that it is
        // rebuilt. The width stays the same: when it shrinks, ratatui clears
        // everything, which would hide a wrong anchor.
        let new_height = 60;
        let expected_rows = rows_for_height(new_height);
        assert_ne!(
            expected_rows, rows,
            "test must exercise the row-count-changed rebuild branch"
        );
        terminal.backend_mut().resize(WIDTH, new_height);

        // The rebuilt viewport must have this origin.
        let origin_before = terminal.get_frame().area().y;
        reanchor_inline(
            &mut terminal,
            &mut rows,
            rows_for_height,
            |desired, collapsed| {
                // Keep the same backend. `run` also builds the new terminal on the
                // same stderr, so it does not get a blank screen.
                Terminal::with_options(
                    collapsed.backend().clone(),
                    TerminalOptions {
                        viewport: Viewport::Inline(desired),
                    },
                )
                .ok()
            },
        );
        assert_eq!(rows, expected_rows, "viewport adopts the new row count");
        assert_eq!(
            terminal.get_frame().area().y,
            origin_before,
            "the rebuilt viewport must reuse the old box's rows; anchoring on the \
             live cursor walks it down the screen instead"
        );

        let lines = box_lines(WIDTH, rows);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(Text::from(lines)), f.area()))
            .expect("redraw");
        assert_eq!(
            painted_rows(terminal.backend().buffer()),
            (origin_before..origin_before + rows).collect::<Vec<_>>(),
            "exactly one box, starting where the old one did"
        );
    }

    /// The common resize changes only the width. The row count is the same, so the
    /// terminal must not be rebuilt: `autoresize` alone re-anchors and resets the
    /// back buffer, and the box gets the new width in place.
    #[test]
    fn width_only_resize_reflows_without_rebuilding() {
        use super::reanchor_inline;
        use ratatui::backend::Backend;
        use ratatui::text::Text;
        use ratatui::widgets::Paragraph;

        let start_rows = rows_for_height(24);
        let mut rows = start_rows;
        let mut terminal = live_inline_terminal(80, 24, 5, rows);
        // The same height gives the same row count.
        terminal.backend_mut().resize(50, 24);

        let mut rebuilds = 0;
        reanchor_inline(
            &mut terminal,
            &mut rows,
            rows_for_height,
            |_desired, _collapsed| {
                rebuilds += 1;
                None
            },
        );
        assert_eq!(rebuilds, 0, "no row-count change, no rebuild");
        assert_eq!(rows, start_rows);

        let lines = box_lines(50, rows);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(Text::from(lines)), f.area()))
            .expect("redraw");
        let origin = terminal.get_frame().area().y;
        assert_eq!(
            painted_rows(terminal.backend().buffer()),
            (origin..origin + rows).collect::<Vec<_>>(),
            "the reflowed box is the only thing on screen — no stale wide-row tails"
        );
    }

    /// `Terminal::with_options` queries the cursor and can fail on a terminal that
    /// never answers. The old viewport is already collapsed by then, so the old
    /// terminal, which is kept, must still repaint and not stay blank.
    #[test]
    fn failed_rebuild_keeps_the_old_terminal_usable() {
        use super::reanchor_inline;
        use ratatui::backend::Backend;
        use ratatui::text::Text;
        use ratatui::widgets::Paragraph;

        const WIDTH: u16 = 80;
        let start_rows = rows_for_height(24);
        let mut rows = start_rows;
        let mut terminal = live_inline_terminal(WIDTH, 24, 5, rows);
        terminal.backend_mut().resize(WIDTH, 60);
        assert_ne!(rows_for_height(60), rows, "must hit the rebuild branch");

        let origin_before = terminal.get_frame().area().y;
        reanchor_inline(
            &mut terminal,
            &mut rows,
            rows_for_height,
            |_desired, _collapsed| None,
        );
        assert_eq!(rows, start_rows, "row count only moves on a success");
        assert_eq!(
            terminal.get_frame().area().y,
            origin_before,
            "a failed rebuild leaves the viewport where the collapse parked it"
        );

        let lines = box_lines(WIDTH, rows);
        terminal
            .draw(|f| f.render_widget(Paragraph::new(Text::from(lines)), f.area()))
            .expect("redraw");
        let origin = terminal.get_frame().area().y;
        assert_eq!(
            painted_rows(terminal.backend().buffer()),
            (origin..origin + rows).collect::<Vec<_>>(),
            "the collapsed viewport repaints in full after a failed rebuild"
        );
    }

    #[test]
    fn rows_needed_handles_boundaries() {
        assert_eq!(rows_needed(0, 80), 1);
        assert_eq!(rows_needed(1, 80), 1);
        assert_eq!(rows_needed(80, 80), 1);
        assert_eq!(rows_needed(81, 80), 2);
        assert_eq!(rows_needed(160, 80), 2);
        assert_eq!(rows_needed(161, 80), 3);
    }

    #[test]
    fn rows_needed_handles_zero_cols() {
        // cols clamped to 1
        assert_eq!(rows_needed(5, 0), 5);
    }

    #[test]
    fn ansi_escapes_do_not_inflate_width() {
        let bytes = b"\x1b[31mfoo\x1b[0m".to_vec();
        let text = bytes.into_text().expect("parse ansi");
        let total: usize = text.lines.iter().map(|l| l.width()).sum();
        assert_eq!(total, 3, "width should count visible chars only");
    }

    /// A drain with a budget that stops early must leave the other messages in
    /// `rx` for the next call, never drop them. Only the tick may use a budget,
    /// because it drains the same `rx` again (see `drain_logs_to_terminal`).
    #[test]
    fn tick_budget_defers_excess_messages_instead_of_dropping_them() {
        use super::{SinkLine, drain_logs_to_terminal};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::{TerminalOptions, Viewport};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SinkLine>();
        let mut terminal = Terminal::with_options(
            TestBackend::new(80, 24),
            TerminalOptions {
                viewport: Viewport::Inline(5),
            },
        )
        .expect("terminal");

        for i in 0..3 {
            tx.send(SinkLine {
                seq: i + 1,
                bytes: format!("line {i}\n").into_bytes(),
            })
            .expect("send");
        }

        // With a zero budget, the deadline is the instant before the loop. It is
        // checked only after a message is printed, so the first check always
        // stops the drain. This call prints exactly one message.
        drain_logs_to_terminal(&mut terminal, &mut rx, 80, Some(Duration::ZERO), 0);

        let mut remaining = Vec::new();
        while let Ok(line) = rx.try_recv() {
            remaining.push(line.bytes);
        }
        assert_eq!(
            remaining,
            vec![b"line 1\n".to_vec(), b"line 2\n".to_vec()],
            "a budgeted drain must leave the rest of the burst queued for the \
             next tick, not discard it — the tick path reuses the same `rx`, so \
             nothing is lost, only deferred"
        );
    }

    /// A burst that takes more than one drain with a budget must be printed in
    /// full after enough ticks. Each call below stands for one tick on the same
    /// `rx`. With its zero budget it prints exactly one message, as in the test
    /// above.
    #[test]
    fn tick_budget_converges_across_multiple_ticks_without_losing_or_reordering() {
        use super::{SinkLine, drain_logs_to_terminal};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::{TerminalOptions, Viewport};

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SinkLine>();
        let mut terminal = Terminal::with_options(
            TestBackend::new(80, 24),
            TerminalOptions {
                viewport: Viewport::Inline(5),
            },
        )
        .expect("terminal");

        let messages: Vec<Vec<u8>> = (0..5).map(|i| format!("line {i}\n").into_bytes()).collect();
        for (seq, m) in (1..).zip(&messages) {
            tx.send(SinkLine {
                seq,
                bytes: m.clone(),
            })
            .expect("send");
        }

        // One call with a zero budget per message, each like one render tick.
        for _ in 0..messages.len() {
            drain_logs_to_terminal(&mut terminal, &mut rx, 80, Some(Duration::ZERO), 0);
        }

        assert!(
            rx.try_recv().is_err(),
            "a burst spanning multiple ticks must fully drain once enough \
             budgeted calls have run — deferral must converge, not stall"
        );
        // `drain_logs_to_terminal` prints each message that it takes off `rx`
        // here, since all are numbered above `through` (0). So an empty `rx`
        // means that every message was printed exactly once.
    }

    /// A line written after the pause drained `rx`, but before the sink switches
    /// to direct writes, still goes into `rx`. It must be printed before the
    /// resume: `LogSink::switch_to_buffered` then makes a new channel, and a line
    /// left in the old one is lost.
    ///
    /// This uses the real `LogSink` and `MakeLogSink`, and the real
    /// `flip_sink_to_direct_draining_the_gap` that the `Control::Pause` arm of
    /// `interactive::run` calls. The rest of the pause and the resume needs a
    /// real terminal, so it is not covered here.
    #[test]
    fn pause_gap_message_is_drained_not_orphaned_before_resume_can_replace_rx() {
        use super::{drain_logs_to_terminal, flip_sink_to_direct_draining_the_gap};
        use crate::tui::log_sink::{LogSink, MakeLogSink};
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::{TerminalOptions, Viewport};
        use std::io::Write;
        use tracing_subscriber::fmt::MakeWriter;

        let sink = LogSink::new_direct_with(Default::default());
        let mut rx = sink.switch_to_buffered();
        let mut writer = MakeLogSink::new(sink.clone()).make_writer();

        let mut terminal = Terminal::with_options(
            TestBackend::new(80, 24),
            TerminalOptions {
                viewport: Viewport::Inline(5),
            },
        )
        .expect("terminal");

        // An ordinary log line, drained as the pause does before it collapses the
        // viewport.
        writer.write_all(b"before pause\n").expect("write");
        drain_logs_to_terminal(&mut terminal, &mut rx, 80, None, 0);
        assert!(
            rx.try_recv().is_err(),
            "precondition: the steady-state drain leaves nothing behind"
        );

        // The race: another writer writes a line between that drain and the switch
        // to direct writes.
        writer.write_all(b"during the gap\n").expect("write");

        flip_sink_to_direct_draining_the_gap(&sink, &mut rx, 0);

        assert!(
            rx.try_recv().is_err(),
            "a message written in the pause/switch_to_direct gap must be drained \
             before resume can replace the channel — `LogSink::switch_to_buffered` \
             mints a fresh one on resume, orphaning whatever is left in the old \
             `rx` for good, not deferring it"
        );
    }
}
