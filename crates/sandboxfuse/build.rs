//! Weak-link libfuse on macOS so binaries launch without macFUSE installed.
//!
//! With the default `fuse-sandbox` feature, `fuser` links libfuse on macOS
//! (there is no pure-Rust mount path there). A normal link makes
//! `/usr/local/lib/libfuse.2.dylib` a hard dependency: if it is missing, dyld
//! aborts the whole process at launch, before any config or `support_check`
//! runs. `-weak-lfuse` turns it into an `LC_LOAD_WEAK_DYLIB`: dyld accepts
//! that the dylib is absent and binds its symbols to null. Those symbols are
//! only called after `support_check` has found macFUSE, so a null is never
//! dereferenced.
//!
//! This script adds the flag for the crate's own test binary. Any other crate
//! needs no `build.rs` for it: the linker wrapper `ld64.heph` (`devenv.nix`)
//! adds the flag to every link that has `-lfuse`.
//!
//! On Linux `fuser` is pure Rust and links no libfuse, so nothing is emitted.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    let fuse = std::env::var_os("CARGO_FEATURE_FUSE_SANDBOX").is_some();
    if macos && fuse {
        println!("cargo::rustc-link-arg=-weak-lfuse");
    }
}
