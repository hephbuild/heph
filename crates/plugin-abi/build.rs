//! Refuses to build the plugin interface over generated code that is missing or out of date, with
//! one line that says to run `gen`. It generates nothing itself: that takes `buf`, and a build of
//! `tools/protogen` in every build of this crate.

#[expect(dead_code, reason = "only the generator writes a stamp")]
#[path = "../../tools/protogen/src/stamp.rs"]
mod stamp;

use std::path::Path;

fn main() {
    // Without a path of its own, any file of the crate would run this again.
    println!("cargo::rerun-if-changed=build.rs");
    // Cargo runs a build script in its crate's directory.
    let root = Path::new("../..");
    for path in stamp::SOURCES.iter().chain(&stamp::GENERATED) {
        println!("cargo::rerun-if-changed=../../{path}");
    }
    if let Err(what) = stamp::check(root) {
        println!("cargo::error={what}");
    }
}
