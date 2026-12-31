//! Weak-link libfuse on macOS (see the workspace-root `build.rs` for the full
//! rationale). This crate's test binaries transitively link `fuser` → libfuse
//! through its `heph` dependency (default `fuse-sandbox` feature). Without the
//! flag they would hard-link `/usr/local/lib/libfuse.2.dylib` and abort at
//! launch on machines without macFUSE, CI runners included. The flag makes the
//! dylib an optional weak load. heph calls libfuse only after its runtime
//! `support_check` passes.
//!
//! The flag is only for the tests. `tls-client` does not link `fuser`, whose
//! build script says where libfuse is.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg-tests=-weak-lfuse");
    }
}
