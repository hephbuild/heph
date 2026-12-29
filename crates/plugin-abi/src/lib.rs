//! What crosses between heph and a plugin, for both sides of the connection.
//!
//! [`protocol`] is the messages and ops generated from `proto/protocol`, and
//! [`capi`] the C layer that carries them between a process and a library it
//! loads. [`agree`] settles what the two sides speak, [`session`] calls and
//! serves ops over a [`link`], and [`convert`] turns heph's own types into
//! the messages of the protocol's newest number and back.
//!
//! Plugin authors do not use this crate; they use the SDK (`plugin-sdk`),
//! which sits on top of it.

#![cfg_attr(
    not(feature = "in-tree"),
    allow(
        clippy::unneeded_wildcard_pattern,
        unreachable_patterns,
        reason = "`take_apart!` adds a `..`, and a match an arm for a variant that an author's build doesn't know"
    )
)]

// The generated code names this crate from outside, so that a test can compile it too.
extern crate self as plugin_abi;

pub mod ability;
#[cfg(doctest)]
mod ability_refusals_tests;
pub mod agree;
pub mod capi;
pub mod chain;
pub mod codec;
pub mod convert;
pub mod feature;
pub mod ledger;
pub mod limits;
pub mod link;
pub mod op;
pub mod positions;
pub mod protocol;
pub mod records;
pub mod reshape;
#[cfg(doctest)]
mod reshape_refusals_tests;
pub mod secret;
pub mod session;
pub mod vectors;
