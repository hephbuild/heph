//! A plugin the tests load.
mod shared;
plugin_abi::export_plugin!(shared::Fixture<1>);
/// See `tests::fixtures`.
#[unsafe(no_mangle)]
pub static FIXTURE_STAMP: u64 = shared::STAMP;
