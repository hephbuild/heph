//! Weak-link libfuse on macOS (`crates/sandboxfuse/build.rs` has the details).
//! This crate links `fuser`, and so libfuse, through `sandboxfuse` when its
//! `fuse-sandbox` feature is on. The feature is on by default in the `heph`
//! binary, and `cargo test --all` turns it on for the whole workspace.
//!
//! `rustc-link-arg` does NOT propagate from the build script of a dependency to
//! the binaries of a dependent. So every crate that produces a binary and links
//! fuser must emit `-weak-lfuse` itself. Without it, the test binary hard-links
//! `/usr/local/lib/libfuse.2.dylib`, and dyld aborts at launch on hosts without
//! macFUSE, such as the CI runners.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
