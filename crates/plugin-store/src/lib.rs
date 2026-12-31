//! The plugin asset store. It holds each asset variant that is fetched by url
//! once, under a key made from its [`Variant`]. An entry does not change once
//! it is ready.
//!
//! - [`Variant::key`] names an entry. The key holds `(encoding, executable,
//!   checksum)` and the unpack version of each decoder that the encoding runs.
//!   It never holds the url or the asset's name, so the same bytes are stored
//!   once.
//! - [`Store::ensure`] builds an entry from a [`Source`] under the key's
//!   exclusive flock. The steps are, in this order: the download through the
//!   process-wide [`DownloadGate`], the checksum before any decoding,
//!   [`archive::decode`], read-only modes, `<key>.files`, then `.ready`. It
//!   returns a [`HeldAsset`], whose shared flock keeps [`Store::gc`] and
//!   [`Store::force`] from removing the entry.
//! - [`LocalDigests`] caches the digests of `local` asset files, and checks
//!   each against the file's stat.
//!
//! Everything is synchronous: start-up assets are fetched on rayon workers,
//! which have no tokio runtime. The caller passes the store root; nothing
//! here reads `$HOME`.

mod files;
mod key;
mod local_digests;
mod source;
mod store;

pub use archive::decode::{Decoder, Encoding};
pub use archive::{DecodedFile, LimitExceeded, Limits, NodeKind, TreeViolation, check_tree};
pub use files::{FILE_TOKEN, FILES_HEADER};
pub use key::{
    Checksum, GZIP_UNPACK_VERSION, StoreKey, TAR_UNPACK_VERSION, Variant, ZIP_UNPACK_VERSION,
    ZSTD_UNPACK_VERSION, unpack_version,
};
pub use local_digests::{LocalDigest, LocalDigests};
pub use source::{
    DOWNLOAD_BACKOFF, DownloadGate, FileSource, MAX_CONCURRENT_DOWNLOADS, Source, Watch, download,
};
pub use store::{
    ChecksumMismatch, Clock, DownloadTooLarge, GC_UNUSED_AFTER, HeldAsset, Holder, MAX_ASSET_BYTES,
    MAX_ASSET_ENTRIES, Removal, STORE_LAYOUT_VERSION, Skipped, Store, StoreLimits, TOUCH_AFTER,
};
