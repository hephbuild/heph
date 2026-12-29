//! The frozen C layer of the plugin protocol: `include/heph_plugin.h`, whose
//! rules are in `include/heph_plugin.rules.md`.
//!
//! [`raw`] holds the header's declarations and nothing else. The rest is the
//! native link's half of [`link`](crate::link): every `unsafe` block that turns a
//! C handle into something the layers above can use without one. Start at
//! [`Entry`].

pub mod raw;

mod connect;
mod msg;
mod port;
mod tables;
mod waker;

pub use connect::{Entry, accept};
pub use msg::ForeignMsg;
pub use port::ForeignFuture;
pub use tables::{PortFn, PortFns};

#[cfg(test)]
mod growth_tests;
#[cfg(test)]
mod header_tests;
#[cfg(test)]
mod tests;
