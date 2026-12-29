//! Weak-link libfuse on macOS into the tests, which mount a sandbox: see `crates/sandboxfuse/build.rs`.
//! They start on machines without macFUSE too.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg-tests=-weak-lfuse");
    }
}
