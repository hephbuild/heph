//! FUSE-backed sandbox overlay.
//!
//! On systems with FUSE support the sandbox bridge mounts an in-memory
//! union filesystem at each unpack root instead of copying input artifacts
//! to disk. Read layers are served straight from the seekable tar bytes via
//! a pre-built `TarIndex`; writes land in an on-disk upper directory
//! (copy-on-write).
//!
//! The module is callable from all platforms; on non-Linux or with the
//! `fuse-sandbox` feature disabled, `support_check` returns `Unavailable`
//! and `Mount::mount` returns an error, so the bridge falls back to the
//! existing copy path.
#![cfg_attr(
    test,
    expect(
        clippy::assertions_on_constants,
        reason = "restriction/style lints scoped to production code; tests are exempt"
    )
)]

mod support;

pub use support::{FuseSupport, support_check};

/// Read chunk for a layer whose source is a compressed cache blob: the
/// blob's seekable zstd frame size, so a chunk decodes exactly one frame.
pub const COMPRESSED_READ_CHUNK: usize = 1 << 20;

/// How long the kernel may keep an entry or attribute the mount replied with:
/// after a removal it can show a deleted file for up to this long. The engine
/// waits at least this long between a retried attempt's sandbox reclaim and
/// the next attempt's run (engine-retry D8). Defined here, beside the stub,
/// so a build without FUSE support reads the same value.
pub const ENTRY_TTL: std::time::Duration = std::time::Duration::from_secs(1);

#[cfg(all(unix, feature = "fuse-sandbox"))]
mod chunk_cache;

#[cfg(all(unix, feature = "fuse-sandbox"))]
mod imp;

#[cfg(all(unix, feature = "fuse-sandbox"))]
pub use imp::{Layer, LayerOpener, LayeredFs, Mount, SlotGuard};

#[cfg(not(all(unix, feature = "fuse-sandbox")))]
mod stub;

#[cfg(not(all(unix, feature = "fuse-sandbox")))]
pub use stub::{Layer, LayerOpener, LayeredFs, Mount, SlotGuard};
