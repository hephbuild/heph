//! heph's side of a connection to a plugin: what heph does for a plugin that it
//! loaded. It also has the types that a plugin and heph's engine share: a
//! plugin's parts ([`parts`]) and the hosts that run plugins ([`host`]). Code
//! that implements either does not need the engine.
//!
//! Some of the state here belongs to the process, which must have only one copy
//! of this crate. The engine fills the table of secrets that are cut from plugin
//! log lines ([`logs`]), and the code that forwards a plugin's lines reads it. A
//! second copy of the table would stay empty, and credentials would be printed
//! (`tests/root/plugin_log_table_gate.rs`).

pub mod adapter;
mod artifact;
pub mod assets;
mod attached;
#[cfg(feature = "test-support")]
pub mod built;
mod call;
pub mod components;
mod config;
pub mod connection;
mod errors;
mod hold;
pub mod host;
mod kinds;
pub mod load;
mod loaded_parts;
pub mod local_tree;
pub mod logs;
pub mod parts;
pub mod processes;
pub mod requires;
mod run;
