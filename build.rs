//! Weak-link libfuse on macOS so the binary launches without macFUSE installed.
//!
//! With the default `fuse-sandbox` feature, `fuser` links libfuse on macOS
//! (there is no pure-Rust mount path there). A normal link makes
//! `/usr/local/lib/libfuse.2.dylib` a hard dependency. If it is missing, dyld
//! aborts the process at launch, before any config or `support_check` runs.
//! `-weak-lfuse` makes it an `LC_LOAD_WEAK_DYLIB`: dyld accepts that the dylib
//! is absent and binds its symbols to null. heph calls those symbols only after
//! the runtime `support_check`, which requires macFUSE, so it never calls a
//! null.
//!
//! Linux FUSE is pure Rust with no libfuse link, so nothing is emitted there.
//!
//! This script also detects whether the build keeps frame pointers, for
//! `--pprof-cpu` (see [`frame_pointers`]).
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    // Only this feature links libfuse.
    let fuse = std::env::var_os("CARGO_FEATURE_FUSE_SANDBOX").is_some();
    if macos && fuse {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
    frame_pointers();
}

/// Set `cfg(heph_frame_pointers)` when this build asks rustc to keep a frame
/// record in every function.
///
/// `--pprof-cpu` walks that chain from its `SIGPROF` handler (`src/pprof_dump.rs`
/// explains why it cannot use the unwinder). Without frame pointers the walk does
/// not crash. It reads whatever the register holds and reports a wrong stack that
/// looks plausible, and no later code can tell the difference. Only the build
/// script can see the flags, so it detects this here, and `pprof_dump::start`
/// refuses to profile without the cfg.
///
/// `.cargo/config.toml` sets the flag for every build in this workspace. An
/// explicit `RUSTFLAGS` in the environment *replaces* that config (cargo does not
/// merge them), and this function must catch that case. The refusal is at runtime
/// and not at build time, because an unrelated `RUSTFLAGS=-Ctarget-cpu=native`
/// must still build heph.
fn frame_pointers() {
    println!("cargo::rustc-check-cfg=cfg(heph_frame_pointers)");
    println!("cargo::rerun-if-env-changed=CARGO_ENCODED_RUSTFLAGS");
    println!("cargo::rerun-if-env-changed=RUSTFLAGS");
    // aarch64-apple-darwin keeps the frame record whatever the flag, because the
    // platform ABI reserves x29 for it. So the cfg is right there even when a
    // build overrides RUSTFLAGS.
    let apple_arm = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos")
        && std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() == Ok("aarch64");
    let flags = std::env::var("CARGO_ENCODED_RUSTFLAGS").unwrap_or_default();
    if apple_arm || forces_frame_pointers(&flags) {
        println!("cargo::rustc-cfg=heph_frame_pointers");
    }
}

/// Whether `flags` (the `\u{1f}`-separated `CARGO_ENCODED_RUSTFLAGS`) turn
/// `force-frame-pointers` on.
///
/// The option reaches rustc as `-Cforce-frame-pointers=yes`, as a bare
/// `-Cforce-frame-pointers` (which means on), as `--codegen force-frame-pointers`
/// in two tokens, or with `=no`, which turns it off. The last one wins, so a
/// later `=no` overrides an earlier `=yes`.
fn forces_frame_pointers(flags: &str) -> bool {
    let mut on = false;
    let mut tokens = flags.split('\u{1f}').filter(|t| !t.is_empty()).peekable();
    while let Some(token) = tokens.next() {
        // `-C opt` and `--codegen opt` put the option in the *next* token.
        let opt = match token {
            "-C" | "--codegen" => match tokens.next() {
                Some(next) => next,
                None => break,
            },
            _ => token
                .strip_prefix("-C")
                .or_else(|| token.strip_prefix("--codegen="))
                .unwrap_or(""),
        };
        let Some(value) = opt.strip_prefix("force-frame-pointers") else {
            continue;
        };
        on = matches!(value, "" | "=yes" | "=y" | "=on" | "=true");
    }
    on
}
