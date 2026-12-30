//! In-process shutdown signal shared by the SIGINT listener (engine/bin) and the
//! TUI's Ctrl+C handler. Lives here (the lowest crate) so the TUI can hold a
//! `ShutdownTrigger` without depending on the bin's bootstrap module.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};

/// Producer-side handle for the in-process shutdown signal. Both the SIGINT
/// listener and the TUI's Ctrl+C key handler call `trigger()` on this; a single
/// consumer drives the shutdown state machine from the paired receiver.
///
/// While `SuppressionHandle::set(true)` is in effect, `trigger()` silently drops
/// presses — every press, including the second one that would otherwise abort.
/// It is therefore for one situation only: the user is typing at something heph
/// is hosting (`heph run --shell`) and the keystrokes are that session's, not
/// heph's. Anything broader is a Ctrl-C that does nothing at all, since a TUI
/// that has stepped aside is in cooked mode and the kernel SIGINT is then the
/// only producer left.
#[derive(Clone)]
pub struct ShutdownTrigger {
    tx: mpsc::UnboundedSender<()>,
    suppressed: Arc<AtomicBool>,
    /// Set by the first press that got through: a stop is under way.
    fired: Arc<AtomicBool>,
    /// Set by every press that got through before a tool heph handed the
    /// terminal to exited, and before the command was over
    /// ([`ShutdownTrigger::recording`]).
    cancel: Option<(&'static AtomicBool, &'static CommandOver)>,
}

impl ShutdownTrigger {
    /// Create a trigger and its paired receiver (the single consumer).
    pub fn new() -> (Self, mpsc::UnboundedReceiver<()>) {
        Self::with_cancel(None)
    }

    /// [`ShutdownTrigger::new`] for a trigger whose presses cancel the
    /// command: each press it accepts while no tool heph handed the terminal
    /// to has exited ([`is_after_tool`]) sets `cancel`, when it is accepted,
    /// not when the consumer reads it. A press accepted before an
    /// entrypoint's handover is heph's, a cancel, even when the consumer
    /// only gets to it after the tool exited (R27 would take it as late).
    /// A press once the command is `over` does not set it.
    /// A trigger whose press means something else (a detach) is a plain
    /// [`ShutdownTrigger::new`].
    pub fn recording(
        cancel: &'static AtomicBool,
        over: &'static CommandOver,
    ) -> (Self, mpsc::UnboundedReceiver<()>) {
        Self::with_cancel(Some((cancel, over)))
    }

    fn with_cancel(
        cancel: Option<(&'static AtomicBool, &'static CommandOver)>,
    ) -> (Self, mpsc::UnboundedReceiver<()>) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            Self {
                tx,
                suppressed: Arc::new(AtomicBool::new(false)),
                fired: Arc::new(AtomicBool::new(false)),
                cancel,
            },
            rx,
        )
    }

    pub fn trigger(&self) {
        if self.suppressed.load(Ordering::Acquire) || is_transparent() {
            return;
        }
        if let Some((cancel, over)) = self.cancel
            && !is_after_tool()
            && !over.is_set()
        {
            cancel.store(true, Ordering::Release);
        }
        self.fired.store(true, Ordering::Release);
        _ = self.tx.send(());
    }

    /// Whether a press has got through to the consumer, from any producer (a
    /// key or a SIGINT): a stop is under way, and the TUI's two-press guard
    /// on its full screens no longer arms.
    pub fn fired(&self) -> bool {
        self.fired.load(Ordering::Acquire)
    }

    pub fn suppression(&self) -> SuppressionHandle {
        SuppressionHandle {
            flag: Arc::clone(&self.suppressed),
        }
    }
}

#[derive(Clone)]
pub struct SuppressionHandle {
    flag: Arc<AtomicBool>,
}

impl SuppressionHandle {
    pub fn set(&self, suppressed: bool) {
        self.flag.store(suppressed, Ordering::Release);
    }
}

/// How many [`TransparencyGuard`]s are alive in this process.
static TRANSPARENT: AtomicUsize = AtomicUsize::new(0);

/// While held, heph is *transparent*: a program it handed the terminal to (an
/// entrypoint, E8/N4a) owns every signal, and heph acts on none of them. The
/// shutdown trigger drops every press (one it accepted before the hold was
/// taken still cancels: it was pressed before the program existed), and the
/// diagnostic handlers (`SIGQUIT` dump, `SIGUSR1`
/// per-thread backtraces, `SIGUSR2` profile dump) do nothing.
///
/// Refcounted, so two invocations in one process never end each other's
/// transparency: it lasts while any guard is alive. Taken right before the
/// program is forked — before that, Ctrl-C cancels as on any run — and
/// handed back to [`tool_exited`] once the program exits, after which a
/// signal is heph's again but changes nothing about how heph exits (R27).
#[derive(Debug)]
#[must_use = "transparency ends when the guard drops"]
pub struct TransparencyGuard(());

/// Become transparent until the returned guard drops (see
/// [`TransparencyGuard`]).
pub fn hold_transparent() -> TransparencyGuard {
    TRANSPARENT.fetch_add(1, Ordering::AcqRel);
    TransparencyGuard(())
}

/// Whether any [`TransparencyGuard`] is alive. One atomic load, so it is safe
/// to call from a signal handler.
pub fn is_transparent() -> bool {
    TRANSPARENT.load(Ordering::Acquire) > 0
}

impl Drop for TransparencyGuard {
    fn drop(&mut self) {
        TRANSPARENT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Set once a program heph handed the terminal to has exited (R27).
static AFTER_TOOL: AtomicBool = AtomicBool::new(false);

/// The program heph handed the terminal to has exited: end this invocation's
/// transparency (`guard`), and from now on, once no other program holds it,
/// heph is finishing up on the program's behalf — uploads, cleanup — and
/// exits with the program's status whatever happens.
///
/// Signals are heph's again (R27): Ctrl-C, TERM and HUP cancel what is
/// left, so heph exits promptly. Only one thing of R9 survives: such a late
/// signal prints nothing and never changes the exit status (no cancellation
/// box, no 130, no hard abort). Read with [`is_after_tool`].
pub fn tool_exited(guard: TransparencyGuard) {
    AFTER_TOOL.store(true, Ordering::Release);
    drop(guard);
}

/// Whether a program heph handed the terminal to has exited
/// ([`tool_exited`]). One atomic load: signal-handler safe.
pub fn is_after_tool() -> bool {
    AFTER_TOOL.load(Ordering::Acquire)
}

/// Whether a command has returned. From then on how heph exits is settled, and
/// a press cancels nothing: all it can do is end what heph still waits for.
///
/// Never unset, so it is handed to whoever asks rather than being a global of
/// this module: each test has its own, whatever ran before it in its process.
#[derive(Debug, Default)]
pub struct CommandOver {
    over: AtomicBool,
    pressed: Notify,
}

impl CommandOver {
    pub const fn new() -> Self {
        Self {
            over: AtomicBool::new(false),
            pressed: Notify::const_new(),
        }
    }

    /// The command has returned.
    pub fn set(&self) {
        self.over.store(true, Ordering::Release);
    }

    pub fn is_set(&self) -> bool {
        self.over.load(Ordering::Acquire)
    }

    /// A press came once the command was over.
    pub fn press(&self) {
        self.pressed.notify_one();
    }

    /// Resolves at such a press, also at one that came before this was asked.
    pub async fn pressed(&self) {
        self.pressed.notified().await;
    }
}

type RestoreFn = Arc<dyn Fn() + Send + Sync>;

/// Closure that puts the terminal back into cooked mode, registered by
/// whichever raw-mode session (the TUI) is currently active. The second
/// Ctrl-C hard-exits via `_exit`, which runs no destructors — the
/// registered closure is the only thing that still runs on that path, so it
/// must be self-contained: no crossterm (whose own raw-mode mutex it may
/// already be holding), no writes when nothing was ever recorded (a
/// redirected/non-tty run never registers one).
static TERMINAL_RESTORE: Mutex<Option<RestoreFn>> = Mutex::new(None);

/// Register the closure the hard-abort path calls to restore the terminal.
/// Call once raw mode is entered, with a closure that already captured
/// whatever state (e.g. the pre-raw-mode `termios`) it needs to restore.
pub fn set_terminal_restore(f: impl Fn() + Send + Sync + 'static) {
    *TERMINAL_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
}

/// Register a closure for the time a raw-mode session sits inside another one
/// (a tool's PTY while the TUI has stepped aside), for the hard-abort path.
/// Dropping the returned scope puts back whatever was registered before.
#[must_use = "dropping the scope ends the registration"]
pub fn scoped_terminal_restore(f: impl Fn() + Send + Sync + 'static) -> TerminalRestoreScope {
    let previous = TERMINAL_RESTORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .replace(Arc::new(f));
    TerminalRestoreScope { previous }
}

/// See [`scoped_terminal_restore`].
pub struct TerminalRestoreScope {
    previous: Option<RestoreFn>,
}

impl std::fmt::Debug for TerminalRestoreScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TerminalRestoreScope")
            .finish_non_exhaustive()
    }
}

impl Drop for TerminalRestoreScope {
    fn drop(&mut self) {
        *TERMINAL_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) = self.previous.take();
    }
}

/// Forget the registered closure — call once the session has torn itself
/// down normally, so a later abort in some other (non-interactive) run
/// doesn't fire a stale restore.
pub fn clear_terminal_restore() {
    *TERMINAL_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Invoke the registered restore closure, if any. A no-op when no raw-mode
/// session is active — safe to call unconditionally right before a hard
/// `_exit`.
///
/// Clones the `Arc` and drops the lock before calling `f()`: `Mutex` is
/// non-reentrant, so invoking the closure while still holding the guard
/// would deadlock this same thread if `f` ever touched `TERMINAL_RESTORE`
/// itself (e.g. a future closure that re-arms the restore after running).
pub fn restore_terminal() {
    let f = TERMINAL_RESTORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(f) = f {
        f();
    }
}

/// The process is about to run its exit handlers: say what it waits for if they
/// take longer than a second.
///
/// Each plugin's library has one, which waits up to 10 seconds for the `Drop`s
/// its author's code has begun. Only the library knows of them, so the line
/// names no plugin. A thread of its own says it: the one that ends the process
/// is inside those handlers. It ends with the process.
pub fn say_if_exit_waits() {
    let named = std::thread::Builder::new().name("heph-exit-notice".to_owned());
    let started = named.spawn(|| {
        std::thread::sleep(std::time::Duration::from_secs(1));
        tracing::info!("waiting for plugins to finish, up to 10s each; press Ctrl-C to exit now");
    });
    if let Err(error) = started {
        tracing::debug!(%error, "no thread to say what the exit waits for");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    // Serialized: TERMINAL_RESTORE is a process-global static, so concurrent
    // test runs on the same binary would stomp each other's registration.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Two holders never end each other's transparency, and a press while
    /// either is held is dropped — the case a single bool got wrong: the
    /// first invocation to finish cleared it under the second.
    #[test]
    fn transparency_is_refcounted_and_drops_presses() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (trigger, mut rx) = ShutdownTrigger::new();
        assert!(!is_transparent());

        let first = hold_transparent();
        let second = hold_transparent();
        drop(first);
        assert!(is_transparent(), "the second holder still holds");
        trigger.trigger();
        assert!(rx.try_recv().is_err(), "a press while held is dropped");

        drop(second);
        assert!(!is_transparent());
        trigger.trigger();
        assert!(rx.try_recv().is_ok(), "presses count again once released");
    }

    /// R27: one tool exiting ends only its own transparency — a press is
    /// still dropped while another invocation's tool runs — and once none
    /// runs, presses reach heph again, which now knows a tool has exited.
    #[test]
    fn tool_exited_ends_only_its_own_transparency() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (trigger, mut rx) = ShutdownTrigger::new();
        let first = hold_transparent();
        let second = hold_transparent();
        tool_exited(first);
        assert!(is_after_tool());
        assert!(is_transparent(), "the other tool still runs");
        trigger.trigger();
        assert!(rx.try_recv().is_err(), "its press is the tool's");
        tool_exited(second);
        assert!(!is_transparent());
        trigger.trigger();
        assert!(rx.try_recv().is_ok(), "heph's again once no tool runs");
    }

    /// A press a recording trigger accepted before the handover is a cancel
    /// even when its consumer reads it only after the tool exited, when it
    /// would be taken as late (R27); a press after the exit is none. `main`
    /// exits 130 on the flag (`exit_code_for`).
    #[test]
    fn a_press_before_the_handover_cancels_when_read_after_the_exit() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static CANCEL: AtomicBool = AtomicBool::new(false);
        static OVER: CommandOver = CommandOver::new();
        AFTER_TOOL.store(false, Ordering::Release);

        let (trigger, mut rx) = ShutdownTrigger::recording(&CANCEL, &OVER);
        trigger.trigger();
        // The handover, and the tool's exit (`ToolExited`'s hook), before
        // the consumer ran.
        tool_exited(hold_transparent());
        assert!(rx.try_recv().is_ok(), "the press reaches the consumer");
        assert!(is_after_tool(), "which would read it as late");
        assert!(CANCEL.load(Ordering::Acquire), "the press is a cancel");

        CANCEL.store(false, Ordering::Release);
        trigger.trigger();
        assert!(rx.try_recv().is_ok());
        assert!(!CANCEL.load(Ordering::Acquire), "a press after the exit");
        AFTER_TOOL.store(false, Ordering::Release);
    }

    /// A press cancels the trigger's own command, and once that is over it
    /// reaches the consumer but cancels nothing.
    #[test]
    fn a_press_once_the_command_is_over_cancels_nothing() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static CANCEL: AtomicBool = AtomicBool::new(false);
        static OVER: CommandOver = CommandOver::new();
        AFTER_TOOL.store(false, Ordering::Release);

        let (trigger, mut rx) = ShutdownTrigger::recording(&CANCEL, &OVER);
        trigger.trigger();
        assert!(rx.try_recv().is_ok());
        assert!(CANCEL.swap(false, Ordering::AcqRel), "a command that runs");

        OVER.set();
        trigger.trigger();
        assert!(rx.try_recv().is_ok(), "the press reaches the consumer");
        assert!(!CANCEL.load(Ordering::Acquire), "one that is over");
    }

    /// While a scope holds it, the abort runs its closure. Afterwards the TUI's
    /// is back for the abort.
    #[test]
    fn scoped_restore_puts_the_previous_back() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let counter = || {
            let calls = Arc::new(AtomicUsize::new(0));
            let bump = Arc::clone(&calls);
            (calls, move || {
                bump.fetch_add(1, Ordering::SeqCst);
            })
        };
        let (tui, tui_restore) = counter();
        let (session, session_restore) = counter();

        set_terminal_restore(tui_restore);

        let scope = scoped_terminal_restore(session_restore);
        restore_terminal();
        assert_eq!(session.load(Ordering::SeqCst), 1, "the abort");
        assert_eq!(tui.load(Ordering::SeqCst), 0, "shadowed by the scope");

        drop(scope);
        restore_terminal();
        assert_eq!(tui.load(Ordering::SeqCst), 1, "the TUI's is back");
        assert_eq!(session.load(Ordering::SeqCst), 1, "the scope is over");
        clear_terminal_restore();
    }

    #[test]
    fn restore_terminal_is_noop_when_nothing_registered() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_terminal_restore();
        // Must not panic and must not call anything — there is nothing to
        // observe here beyond "returns", which is the point: a
        // non-interactive run that never registered a closure pays nothing.
        restore_terminal();
    }

    #[test]
    fn restore_terminal_invokes_registered_closure() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = Arc::clone(&calls);
        set_terminal_restore(move || {
            calls_clone.fetch_add(1, Ordering::SeqCst);
        });

        restore_terminal();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Idempotent: the hard-abort path only ever calls this once, but a
        // second call (e.g. a future caller) must not panic or double-free.
        restore_terminal();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        clear_terminal_restore();
        restore_terminal();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "cleared closure must not fire"
        );
    }
}
