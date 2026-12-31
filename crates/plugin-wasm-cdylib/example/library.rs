//! The plugin's library, built a second time for `tests/wasm.rs`. For a crate's tests, cargo builds the
//! examples but not the crate's own `cdylib`.
//!
//! This is a proof of concept. It may change or be removed.

#[path = "../src/module.rs"]
pub mod module;
#[path = "../src/plugin.rs"]
pub mod plugin;

plugin_sdk::export!(plugin::DEF);
