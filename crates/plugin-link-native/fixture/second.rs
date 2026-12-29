//! Another plugin, of the same source: every name in it is also in the first.
mod shared;
plugin_abi::export_plugin!(shared::Fixture<2>);
/// See `tests::fixtures`.
#[unsafe(no_mangle)]
pub static FIXTURE_STAMP: u64 = shared::STAMP;
