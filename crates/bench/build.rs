//! Weak-link libfuse on macOS (see the workspace-root `build.rs` for the full
//! rationale). This crate's `heph-bench` binary transitively links `fuser` →
//! libfuse through its `heph` dependency (default `fuse-sandbox` feature).
//! Without the flag it would hard-link `/usr/local/lib/libfuse.2.dylib` and
//! abort at launch on machines without macFUSE. Those include CI runners and
//! the `perfbench` job's release-fetched dist. The flag makes the dylib an
//! optional weak load. heph reaches libfuse symbols only after its runtime
//! `support_check` passes.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
