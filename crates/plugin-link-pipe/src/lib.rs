//! The plugin protocol over a pair of byte streams: heph's end and a plugin's,
//! with nothing shared but the bytes.
//!
//! [`connect`] opens heph's end, [`serve`] is the plugin's. What runs over them
//! is [`plugin_abi::link`], the same as over the native link.

pub mod frame;
mod link;

pub use link::{Ended, Running, connect, serve};
