//! Weak-link libfuse on macOS (see `crates/sandboxfuse/build.rs` for the full
//! rationale). This crate transitively links `fuser` → libfuse through
//! `sandboxfuse` (the `fuse-sandbox` feature, default-on at the `heph` bin and
//! unified across the workspace by `cargo test --all`). `rustc-link-arg` does
//! not propagate from a dependency's build script to a dependent's binaries, so
//! this crate emits `-weak-lfuse` for its own final link. Without the flag its
//! test binary hard-links `/usr/local/lib/libfuse.2.dylib`, and dyld aborts at
//! launch on hosts without macFUSE, which include CI runners.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
