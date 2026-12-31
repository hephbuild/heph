//! The plugin protocol, as `tools/protogen` writes it from `proto/protocol`. `gen` runs it, and
//! `generated/` is in no commit; `build.rs` refuses one that is missing or out of date.
//!
//! - [`pb`] has the messages as the newest number has them. `wire` has the elements of every number,
//!   retired ones included, for a peer at an older number. `reshapes` converts between the two.
//!   `wire` and `reshapes` are private: nothing outside this crate can name a retired element
//!   (`tests/root/number_free_core_gate.rs`).
//! - [`features`] lists the features, and [`checks`] holds each message to them.
//! - [`ops`] has a module for each object: the handle that calls it, and the trait that serves it,
//!   both over the [`session`].
//!
//! Not generated are [`heph_hello`] and [`plugin_hello`], which say what each side offers and needs,
//! and [`PluginProtocol`], by which a session knows all of this.

#[cfg(test)]
mod converters_tests;
mod hello;
mod requires;
#[path = "../revs/mod.rs"]
mod revs;
mod schema;
pub use hello::{heph_hello, plugin_hello};
pub use requires::Requires;
pub use schema::PluginProtocol;

// The generated ops name it from beside them, so that a test can give them another protocol's.
use crate::session;

// `rustfmt::skip` and `allow` stand on each `mod` line because the files are not written by hand.
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/codec.rs"]
pub mod checks;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/features.rs"]
pub mod features;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/ops.rs"]
pub mod ops;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/pb.rs"]
pub mod pb;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/reshapes.rs"]
mod reshapes;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "generated/wire.rs"]
mod wire;
