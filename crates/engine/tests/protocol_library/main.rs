//! See the module. It holds every test, and is named so that the pass with the feature runs them
//! (`tests/root/tst_script.rs`).

#[cfg(feature = "plugin-protocol")]
mod protocol_kinds_off;
#[cfg(feature = "plugin-protocol")]
mod protocol_load;
