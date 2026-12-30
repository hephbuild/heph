//! [`plugin_abi::session`] on the toy protocol, over the native link within one process.

use plugin_abi::session;

#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/pb.rs"]
mod pb;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/wire.rs"]
mod wire;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/features.rs"]
mod features;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/codec.rs"]
mod checks;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/ops.rs"]
mod ops;
#[allow(warnings, clippy::all, clippy::restriction, reason = "generated")]
#[rustfmt::skip]
#[path = "toy/generated/reshapes.rs"]
mod reshapes;
#[path = "session/calls.rs"]
mod calls;
#[path = "session/cancel.rs"]
mod cancel;
#[path = "session/components.rs"]
mod components;
#[path = "session/converters.rs"]
mod converters;
#[path = "session/create.rs"]
mod create;
#[path = "toy/error_message.rs"]
mod error_message;
#[path = "session/guest.rs"]
mod guest;
#[path = "session/handshake.rs"]
mod handshake;
#[path = "session/limits.rs"]
mod limits;
#[path = "session/numbers.rs"]
mod numbers;
#[path = "session/one_way.rs"]
mod one_way;
#[path = "session/references.rs"]
mod references;
#[path = "session/refusals.rs"]
mod refusals;
#[path = "toy/revs/mod.rs"]
mod revs;
#[path = "session/setup.rs"]
mod setup;
#[path = "session/stop_message.rs"]
mod stop_message;
