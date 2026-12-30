//! Proof of concept, may change or go: the plugin's library again, for `tests/wasm.rs`. Cargo builds
//! an example for a crate's tests, and not the crate's own library.

#[path = "../src/module.rs"]
pub mod module;
#[path = "../src/plugin.rs"]
pub mod plugin;

plugin_sdk::export!(plugin::DEF);
