//! The CA file that the environment of heph names ([`own_file`]), and the CAs of the
//! operating system ([`store`]).
//!
//! The commands that heph starts and heph's own HTTP clients (`client`) both use
//! this crate, so that they trust the same CAs.

use certs::{CertSet, read_source_or_skip};
use std::ffi::OsString;
use std::path::PathBuf;
use table::MAIN_CA_VAR;

pub mod certs;
#[cfg(feature = "client")]
pub mod client;
pub mod store;
pub mod table;
#[cfg(any(test, target_os = "macos"))]
mod trust_settings;

/// The file that [`MAIN_CA_VAR`] names in `env`, heph's own environment, and the
/// certificates in it. `None` if the variable is empty or not set. A file that heph
/// cannot read gives a warning and no certificates.
pub fn own_file(env: impl Fn(&str) -> Option<OsString>) -> Option<(PathBuf, CertSet)> {
    let path = PathBuf::from(env(MAIN_CA_VAR).filter(|v| !v.is_empty())?);
    let cas = read_source_or_skip(MAIN_CA_VAR, &path);
    Some((path, cas.into_iter().collect()))
}
