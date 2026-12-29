//! heph's side of a connection to a plugin: what heph does for one that it
//! loaded, and what a plugin and heph's engine know of each other, which is a
//! plugin's parts ([`parts`]) and the hosts that run plugins ([`host`]). The
//! engine is not needed to write either.
//!
//! Some of its state is the process's and may exist once only: the table of
//! secrets cut from plugin log lines ([`logs`]) is filled by the engine and read
//! by whatever forwards a plugin's lines. A second copy would stay empty and
//! print credentials (`tests/root/plugin_log_table_gate.rs`).

mod artifact;
pub mod assets;
mod attached;
mod backend;
mod call;
mod config;
pub mod connection;
mod driver;
mod function;
mod hold;
mod hook;
pub mod host;
mod kinds;
pub mod load;
pub mod logs;
pub mod parts;
mod presenter;
pub mod processes;
pub mod provider;
pub mod requires;
mod run;
mod runner;
mod source;
