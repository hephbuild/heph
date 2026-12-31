//! In-process shutdown signal, shared by the SIGINT listener (engine/bin) and the
//! TUI's Ctrl+C handler. It is in this low crate so that the TUI can hold a
//! `ShutdownTrigger` without a dependency on the bin's bootstrap module.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{Notify, mpsc};

/// Producer-side handle for the in-process shutdown signal. Both the SIGINT
/// listener and the TUI's Ctrl+C key handler call `trigger()` on this; a single
/// consumer drives the shutdown state machine from the paired receiver.
///
/// While `SuppressionHandle::set(true)` is in effect, `trigger()` silently drops
/// every press, also the second one, which would otherwise abort. Use it only
/// while the user types into a program that heph hosts (`heph run --shell`):
/// the keystrokes then belong to that session. In any other case Ctrl-C would do
/// nothing at all. A TUI that has released the terminal leaves it in cooked
/// mode, where the kernel's SIGINT is the only producer.
#[derive(Clone)]
pub struct ShutdownTrigger {
    tx: mpsc::UnboundedSender<()>,
    suppressed: Arc<AtomicBool>,
    /// Set by the first press that is not dropped: heph is stopping.
    fired: Arc<AtomicBool>,
    /// The flag that an accepted press sets, unless a tool that had the terminal
    /// has exited or the command is over ([`ShutdownTrigger::recording`]).
    cancel: Option<(&'static AtomicBool, &'static CommandOver)>,
}

impl ShutdownTrigger {
    /// Create a trigger and its paired receiver (the single consumer).
    pub fn new() -> (Self, mpsc::UnboundedReceiver<()>) {
        Self::with_cancel(None)
    }

    /// [`ShutdownTrigger::new`] for a trigger whose presses cancel the command.
    ///
    /// An accepted press sets `cancel`, unless a tool that heph gave the
    /// terminal to has exited ([`is_after_tool`]) or the command is `over`.
    /// The flag is set when the press is accepted, not when the consumer reads
    /// it. So a press from before the tool got the terminal cancels, even if
    /// the consumer reads it only after the tool exited.
    ///
    /// If a press means something else (a detach), use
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

    /// Whether a press from any producer (a key or a SIGINT) was sent to the
    /// consumer. heph is then stopping, and the full screens of the TUI do not
    /// ask for a second press.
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

/// While held, heph is *transparent*: a program that it gave the terminal to (an
/// entrypoint) owns every signal, and heph acts on none of them. The shutdown
/// trigger drops every press. The diagnostic handlers (`SIGQUIT` dump, `SIGUSR1`
/// per-thread backtraces, `SIGUSR2` profile dump) do nothing. A press that the
/// trigger accepted before the guard was taken still cancels, because the
/// program did not exist then.
///
/// Guards are counted, and heph is transparent while any guard is alive. So two
/// invocations in one process never end each other's transparency.
///
/// Take the guard right before the fork of the program: until then, Ctrl-C
/// cancels as on any run. When the program exits, give the guard to
/// [`tool_exited`]. After that heph acts on signals again, but they do not
/// change its exit status.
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

/// Set once a program that heph gave the terminal to has exited.
static AFTER_TOOL: AtomicBool = AtomicBool::new(false);

/// The program that heph gave the terminal to has exited: end this invocation's
/// transparency (`guard`). heph then only finishes its own work (uploads,
/// cleanup) and always exits with the status of the program.
///
/// Once no other program has a guard, heph acts on signals again: Ctrl-C, TERM
/// and HUP cancel the rest of that work, so heph exits soon. Such a late signal
/// prints nothing and never changes the exit status: no cancellation box, no
/// 130, no hard abort. Read with [`is_after_tool`].
pub fn tool_exited(guard: TransparencyGuard) {
    AFTER_TOOL.store(true, Ordering::Release);
    drop(guard);
}

/// Whether a program that heph gave the terminal to has exited
/// ([`tool_exited`]). One atomic load, so it is safe to call from a signal
/// handler.
pub fn is_after_tool() -> bool {
    AFTER_TOOL.load(Ordering::Acquire)
}

/// Whether a command has returned. From then on the exit status is fixed and a
/// press cancels nothing: it can only end what heph still waits for.
///
/// It is never unset, so it is a parameter and not a global of this module.
/// Each test has its own, whatever ran before in the same process.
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

    /// Report a press that came after the command was over.
    pub fn press(&self) {
        self.pressed.notify_one();
    }

    /// Resolves at such a press, also at one that came before this call.
    pub async fn pressed(&self) {
        self.pressed.notified().await;
    }
}

type RestoreFn = Arc<dyn Fn() + Send + Sync>;

/// Closure that puts the terminal back into cooked mode, registered by the
/// active raw-mode session (the TUI). A run without a terminal registers none.
///
/// The second Ctrl-C exits with `_exit`, which runs no destructors, so only this
/// closure can restore the terminal then. It must not call crossterm: the
/// interrupted code may already hold crossterm's raw-mode mutex.
static TERMINAL_RESTORE: Mutex<Option<RestoreFn>> = Mutex::new(None);

/// Register the closure the hard-abort path calls to restore the terminal.
/// Call it once raw mode is entered. The closure must already hold the state
/// that it restores (e.g. the `termios` from before raw mode).
pub fn set_terminal_restore(f: impl Fn() + Send + Sync + 'static) {
    *TERMINAL_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
}

/// Register a closure for the hard-abort path while one raw-mode session runs
/// inside another (a tool's PTY while the TUI has released the terminal).
/// Dropping the returned scope puts back the closure registered before.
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

/// Forget the registered closure. Call it once the session has ended normally,
/// so that an abort in a later, non-interactive run does not restore old state.
pub fn clear_terminal_restore() {
    *TERMINAL_RESTORE.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// Call the registered restore closure, if any. Without a raw-mode session it
/// does nothing, so it is always safe to call right before a hard `_exit`.
///
/// It clones the `Arc` and drops the lock before it calls `f()`. A `Mutex` is not
/// reentrant, so a closure that used `TERMINAL_RESTORE` itself would otherwise
/// deadlock this thread.
pub fn restore_terminal() {
    let f = TERMINAL_RESTORE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if let Some(f) = f {
        f();
    }
}

/// Call this right before the process runs its exit handlers. If they take
/// longer than a second, it says what the process waits for.
///
/// The library of each plugin has an exit handler. It waits up to 10 seconds for
/// the `Drop`s that the author's code has begun. Only the library knows about
/// them, so the message names no plugin. A separate thread logs the message,
/// because the thread that ends the process is inside those handlers.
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

    // TERMINAL_RESTORE is global to the process, so tests that run at the same
    // time would replace each other's registration.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Two holders never end each other's transparency, and a press while either
    /// is held is dropped. With a single bool, the first invocation to finish
    /// would clear it for the second.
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

    /// A tool that exits ends only its own transparency: a press is still
    /// dropped while the tool of another invocation runs. Once none runs,
    /// presses reach heph again, and heph knows that a tool has exited.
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

    /// A press that a recording trigger accepted before the tool got the
    /// terminal cancels, even if the consumer reads it only after the tool
    /// exited. A press after the exit does not cancel. `main` exits 130 when
    /// the flag is set (`exit_code_for`).
    #[test]
    fn a_press_before_the_handover_cancels_when_read_after_the_exit() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        static CANCEL: AtomicBool = AtomicBool::new(false);
        static OVER: CommandOver = CommandOver::new();
        AFTER_TOOL.store(false, Ordering::Release);

        let (trigger, mut rx) = ShutdownTrigger::recording(&CANCEL, &OVER);
        trigger.trigger();
        // The tool gets the terminal and exits (`ToolExited`'s hook) before
        // the consumer runs.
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

    /// A press cancels the trigger's own command. Once that command is over, a
    /// press reaches the consumer but cancels nothing.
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

    /// While a scope is alive, the abort runs the closure of the scope. After
    /// that, the abort runs the closure of the TUI again.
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
        // A non-interactive run registers no closure. The call must then return
        // without a panic, and there is nothing else to observe.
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

        // The hard-abort path calls this once, but a second call must not panic.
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
