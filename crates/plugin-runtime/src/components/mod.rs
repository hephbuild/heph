//! The components of a loaded plugin, with one file for each kind. Each file makes a component on the
//! other side of the connection look like one of heph's own, so that the engine can't tell the two
//! apart.

pub(crate) mod backend;
pub(crate) mod driver;
pub(crate) mod function;
pub(crate) mod hook;
pub mod host;
pub(crate) mod presenter;
pub mod provider;
pub(crate) mod runner;
pub(crate) mod source;
