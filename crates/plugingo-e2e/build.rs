//! Links libfuse weakly on macOS. The `build.rs` of the workspace root explains this
//! in full.
//!
//! The test binaries of this crate link `fuser`, and so libfuse, through `heph` and
//! its default feature `fuse-sandbox`. Without the flag, a test binary needs
//! `/usr/local/lib/libfuse.2.dylib` and aborts at launch on a machine without
//! macFUSE, such as a CI runner. With the flag, the library may be absent. heph uses
//! its symbols only after the runtime check `support_check`.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
