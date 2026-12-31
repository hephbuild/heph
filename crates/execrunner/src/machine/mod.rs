//! The certificate authorities that this machine adds to the public ones, for
//! the commands heph starts on it.
//!
//! A target starts from an empty environment, so a tool in it does not learn of
//! the CA that a corporate network signs with. heph finds the CAs added to the
//! machine ([`store`], and the files that heph's own environment names), merges
//! them with the public ones into one file ([`bundle`]), and points the
//! variables that tools read at it ([`settings`]).
//!
//! Three rules hold everywhere in here:
//!
//! - **Nothing reaches a cache key**: not a CA, a path, or whether there is one.
//! - **heph never sets the variables on itself**, except for [`inherit`], which
//!   puts back what another heph replaced. `pass_env` would hash them.
//! - **A machine with nothing to add sees no change**, and a failure to find the
//!   CAs is a warning, never the failure of a target.

pub mod attempts;
pub mod bundle;
pub mod certs;
pub(crate) mod handoff;
pub mod inherit;
mod runner_json;
pub mod settings;
pub mod store;
pub mod table;

/// heph's own environment, or the part of it that matters.
pub type OwnEnv = std::collections::BTreeMap<std::ffi::OsString, std::ffi::OsString>;
