//! The certificate authorities that this machine adds to the public ones, for
//! the commands heph starts on it.
//!
//! A target starts from an empty environment, so a tool in it does not learn of
//! the CA that a corporate network signs with. heph finds the CAs added to the
//! machine ([`store`], and the file that `SSL_CERT_FILE` names in heph's own
//! environment) and merges them with the public ones into one file ([`bundle`]).
//! Each run gets the path of that file ([`settings`]), and its driver tells the
//! tools.
//!
//! Three rules hold for all of this module:
//!
//! - **Nothing reaches a cache key**: no CA, no path, and not whether the machine
//!   has CAs to add.
//! - **heph never sets these variables on itself**, because `pass_env` would hash
//!   them. Only [`inherit`] changes them, to put back what another heph replaced.
//! - **A machine with nothing to add sees no change.** A failure to find the CAs
//!   is a warning and fails no target.

pub mod attempts;
pub mod bundle;
pub mod certs;
pub(crate) mod handoff;
pub mod inherit;
mod runner_json;
pub mod settings;
pub mod store;
pub mod table;
#[cfg(any(test, target_os = "macos"))]
mod trust_settings;
pub mod variables;

/// The environment of heph itself, or the part of it that matters here.
pub type OwnEnv = std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>;
