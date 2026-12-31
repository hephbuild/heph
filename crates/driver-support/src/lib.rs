//! The managed-driver contract shared by the exec-family plugins (exec/go/nix):
//! the `ManagedDriver` trait, its request/response shapes, the OS-copy sandbox
//! runner (`ManagedDriverOs`), and the shared output/source-map helpers. This
//! crate must not depend on FUSE, so that a plugin that only implements
//! `ManagedDriver` does not link `fuser`/libfuse. The FUSE backend and the
//! `ManagedDriverBridge` that picks OS or FUSE live in
//! `heph-driver-bridge`, which the engine wires via `Engine::new_managed_driver`.

#![cfg_attr(
    not(feature = "in-tree"),
    allow(
        unreachable_patterns,
        reason = "an arm for a variant that an author's build doesn't know, where a crate below has `in-tree`"
    )
)]

pub mod credential;
pub mod credential_client;
pub mod driver_managed;
pub mod driver_managed_os;
pub mod failure_out;
mod output_glob;
pub mod redact;
pub mod run_log;
pub mod scratch;
pub mod stage;
pub mod stop;
