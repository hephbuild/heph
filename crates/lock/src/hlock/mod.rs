//! Keyed lock primitives with in-memory and filesystem backends.
//!
//! There are four lock traits: [`Lock`], [`RWLock`], [`TLock`] and [`TRWLock`].
//! Each has an async acquire that waits and returns `Result<Guard>`, and a
//! `try_*` that does not wait and returns `Result<Option<Guard>>`. The backends
//! are [`mem`] (in-process, tokio) and [`flock`] (cross-process, `flock(2)`).
//! [`TBridge`] combines an outer [`Lock`] and an inner [`RWLock`] into a
//! transformable lock with atomic upgrade and downgrade. The keyed wrappers map
//! a key to a lock instance, which they create on first use and remove when
//! nothing holds it.

pub mod bridge;
mod cancel;
pub mod flock;
pub mod keyed;
pub mod mem;
pub mod traits;

#[cfg(test)]
mod tests;

pub use bridge::{TBridge, TBridgeReadGuard, TBridgeUpgradableGuard, TBridgeWriteGuard, mem_tlock};
pub use flock::{FLock, FRWLock, FReadGuard, FWriteGuard};
pub use keyed::{KeyedGuard, KeyedHandle, KeyedLock, KeyedRWLock, KeyedTLock, KeyedTRWLock};
pub use mem::{MemGuard, MemLock, MemRWLock, MemReadGuard, MemWriteGuard};
pub use traits::{
    Ctoken, Lock, RWLock, TLock, TRWLock, TReadGuard, TUpgradableReadGuard, TWriteGuard,
};
