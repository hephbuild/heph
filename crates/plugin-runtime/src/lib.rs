//! heph's side of a connection to a plugin: what heph does for one that it
//! loaded, and what a plugin and heph's engine know of each other, which is a
//! plugin's parts ([`parts`]) and the hosts that run plugins ([`host`]). The
//! engine is not needed to write either.
//!
//! Some of its state is the process's and may exist once only: the table of
//! secrets cut from plugin log lines ([`logs`]) is filled by the engine and read
//! by whatever forwards a plugin's lines. A second copy would stay empty and
//! print credentials (`tests/root/plugin_log_table_gate.rs`).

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
