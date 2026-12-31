/// Pause the TUI for the duration of a block, then resume on drop.
///
/// Accepts any value with an async `.pause()` that returns a guard
/// (`AppContext`, `Pauser`). The guard is held until the block exits,
/// so prints, stdin reads and subprocess I/O inside the block see a
/// clean terminal. The block's trailing expression is the macro's
/// value.
///
/// It expands to an `.await`, so call it in an `async` context.
///
/// ```ignore
/// let n = paused!(ctx, {
///     println!("hello");
///     42
/// });
/// ```
#[macro_export]
macro_rules! tui_paused {
    ($pauser:expr, $body:block) => {{
        let _guard = $pauser.pause().await;
        $body
    }};
}

pub use tui_paused as paused;
