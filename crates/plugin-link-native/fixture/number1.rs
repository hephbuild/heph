//! The plugin that `plugin-abi` tests protocol number 1 with, in a library.
#[path = "../../plugin-abi/tests/number1/plugin.rs"]
mod plugin;
mod stamp;

plugin_abi::export_plugin!(plugin::Fixture);

/// See `tests::fixtures`.
#[unsafe(no_mangle)]
pub static FIXTURE_STAMP: u64 =
    stamp::stamp(include_bytes!("../../plugin-abi/tests/number1/plugin.rs"));

/// How many objects and running calls there are in this library.
#[unsafe(no_mangle)]
pub extern "C" fn fixture_alive() -> u32 {
    plugin::alive()
}
