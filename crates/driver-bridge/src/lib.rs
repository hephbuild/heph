//! How the engine runs a managed driver. The `ManagedDriverBridge` creates a
//! sandbox (FUSE overlay or OS copy) and calls the inner `ManagedDriver`. The
//! FUSE backend is `ManagedDriverFuse`.
//!
//! This crate links `fuser`/libfuse. The `driver-support` crate, and so every
//! plugin that only *implements* `ManagedDriver`, does not. The engine creates
//! the bridge with `Engine::new_managed_driver`.
#![cfg_attr(
    test,
    expect(
        clippy::panic_in_result_fn,
        clippy::unimplemented,
        reason = "restriction lints scoped to production code; tests are exempt"
    )
)]

pub mod bridge;
pub mod driver_managed_fuse;
pub mod fuseconfig;
pub mod sandbox_paths;

pub use bridge::{FuseSlot, ManagedDriverBridge};
