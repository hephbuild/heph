//! Weak-link libfuse on macOS (the workspace-root `build.rs` explains it in
//! full). This crate's test binaries link `fuser`, and so libfuse, through the
//! `heph` dependency (default `fuse-sandbox` feature). Without the flag they
//! would hard-link `/usr/local/lib/libfuse.2.dylib` and abort at launch on
//! machines without macFUSE, CI runners included. The flag makes the dylib an
//! optional weak load. libfuse symbols are called only after heph's runtime
//! `support_check` passes.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
