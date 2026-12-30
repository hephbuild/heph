//! `plugin_abi::capi` as a later heph will have it: the sources of today, but for
//! the header's declarations and the tables this side hands across.

#[cfg(not(grown))]
#[path = "../../../../crates/plugin-abi/src/capi/raw.rs"]
pub mod raw;
#[cfg(grown)]
#[path = "raw_2.rs"]
pub mod raw;

#[path = "tables.rs"]
pub mod tables;

/// The tables of the first header, which `tables` copies.
#[cfg(not(grown))]
#[path = "../../../../crates/plugin-abi/src/capi/tables.rs"]
mod tables_1;

#[path = "../../../../crates/plugin-abi/src/capi/connect.rs"]
mod connect;
#[path = "../../../../crates/plugin-abi/src/capi/msg.rs"]
mod msg;
#[path = "../../../../crates/plugin-abi/src/capi/port.rs"]
mod port;
#[path = "../../../../crates/plugin-abi/src/capi/waker.rs"]
mod waker;

pub use connect::{Entry, accept};
pub use msg::ForeignMsg;
pub use port::ForeignFuture;
pub use tables::{PortFn, PortFns};
