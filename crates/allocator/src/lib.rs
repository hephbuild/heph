//! mimalloc, set up so that several copies can live in one process.
//!
//! The `heph` binary and every plugin cdylib link a copy each. [`install!`]
//! makes the crate it is written in allocate through its own. Two things about
//! mimalloc's defaults are wrong for that on macOS:
//!
//! - Copies share hard-coded thread-local slots and corrupt each other. The
//!   `MI_HAS_TLS_SLOT` setting in `.cargo/config.toml` gives each its own key.
//! - With a key, mimalloc deletes it when the process exits, and a thread that
//!   allocates after that gets null: Rust aborts, and heph's exit code is lost.
//!   Worker threads do run on during an exit. [`install!`] turns that cleanup
//!   off; the process is ending, so it frees nothing anyone needs.
//!
//! heph's own plugins use this; any other plugin picks its allocator freely (see
//! `plugin-sdk`'s crate docs).
//!
//! `docs/CONCURRENCY_MEASUREMENTS.md`, section 3, has the measurements.

pub use mimalloc::MiMalloc;

/// `mi_option_destroy_on_exit` in `mimalloc.h`, which the bindings do not name.
const DESTROY_ON_EXIT: libmimalloc_sys::mi_option_t = 22;

/// Make mimalloc skip its cleanup at process exit. For [`install!`].
#[doc(hidden)]
pub extern "C" fn skip_exit_cleanup() {
    // Above 1 means "the caller cleans up by hand", which heph never does.
    // SAFETY: stores two integers in a static table. Not thread safe, and the
    // loader runs this before the image's code can start a thread.
    unsafe { libmimalloc_sys::mi_option_set(DESTROY_ON_EXIT, 2) };
}

/// Make this binary or cdylib allocate through its own mimalloc.
#[macro_export]
macro_rules! install {
    () => {
        #[global_allocator]
        static GLOBAL: $crate::MiMalloc = $crate::MiMalloc;

        // SAFETY: the loader calls each pointer in this section once, before
        // `main` or before `dlopen` returns. The C convention lets the function
        // ignore the arguments it is passed, and it uses nothing of std.
        #[used]
        #[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
        #[cfg_attr(
            target_os = "macos",
            unsafe(link_section = "__DATA,__mod_init_func,mod_init_funcs")
        )]
        static SKIP_ALLOCATOR_EXIT_CLEANUP: extern "C" fn() = $crate::skip_exit_cleanup;
    };
}
