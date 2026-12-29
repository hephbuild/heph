//! What heph does for a loaded plugin.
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
mod errors;
mod function;
mod hold;
mod hook;
mod kinds;
pub mod load;
pub mod logs;
mod presenter;
pub mod processes;
pub mod provider;
pub mod requires;
mod run;
mod runner;
mod source;
