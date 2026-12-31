//! The store's entries: building one under its key's exclusive lock,
//! holding one under a shared lock, and removing unheld ones.
//!
//! Layout, under the root the caller passes (`~/.heph/plugins/store`):
//!
//! ```text
//! v<STORE_LAYOUT_VERSION>/
//!   sha256-<key>/           the asset, read-only: a file asset's one file is `@file`
//!   sha256-<key>.files      its file list (see `files`)
//!   sha256-<key>.ready      written last: the entry is whole
//!   sha256-<key>.lock       the key's flock: exclusive to build or remove, shared to hold
//!   sha256-<key>.staging/   the download and the decode, only while building
//! ```
//!
//! The protocol is the same as the stage store's in `driver-support`
//! (`stage.rs`), but synchronous:
//!
//! - `.ready` is written last and removed first.
//! - A hold takes the shared lock, then checks `.ready` and the directory again.
//! - A removal takes the exclusive lock without waiting, and skips a held key.
//!
//! There is no tokio here, because some callers are rayon workers with no
//! runtime. Every wait is a `try_*` retried with backoff, polling `cancelled`.
//!
//! `.ready` must be true after a power cut too, because nothing checks the
//! content of an entry again. So everything it stands for is flushed before it
//! is written. Its removal is flushed before the rest of the entry is removed.
//! `.ready` itself is not flushed when written: losing it only costs a rebuild.
//! Using an entry flushes nothing.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use anyhow::Context as _;
use archive::decode::DecodeOptions;
use archive::{Decoded, DecodedFile, Limits};
use hlock::hlock::{FLock, FRWLock, FReadGuard, RWLock as _};
use hplugin::error::CancelledError;
use sha2::Digest as _;

use crate::files::{self, FILE_TOKEN};
use crate::key::{Checksum, StoreKey, Variant};
use crate::source::{DownloadGate, Source};

/// The version of the on-disk layout, a path component (`v1/`). A change to
/// the layout (`.ready`, `.files`, modes) starts a new directory and changes
/// no key.
pub const STORE_LAYOUT_VERSION: u32 = 1;

/// The most bytes one asset variant may download, and the most it may decode to.
pub const MAX_ASSET_BYTES: u64 = 2 << 30;

/// The most entries one archive asset may hold.
pub const MAX_ASSET_ENTRIES: u64 = 10_000;

/// An unreferenced entry is removed by `gc` once unused this long.
pub const GC_UNUSED_AFTER: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// A hold refreshes `.ready`'s mtime only when it is older than this, so a
/// warm run writes nothing.
pub const TOUCH_AFTER: Duration = Duration::from_secs(24 * 60 * 60);

/// How many times [`Store::ensure`] rebuilds an entry that vanished between
/// its build and its hold before giving up. Each round needs a removal to
/// land in a window of a few syscalls.
const HOLD_ATTEMPTS: usize = 8;

const READY: &str = ".ready";
const FILES: &str = ".files";
const LOCK: &str = ".lock";
const STAGING: &str = ".staging";

/// What one asset may cost: its download, and what it decodes to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreLimits {
    /// The most bytes a download may write; past it, it is cut off.
    pub download_bytes: u64,
    /// The decoder's entry and byte bounds.
    pub decode: Limits,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            download_bytes: MAX_ASSET_BYTES,
            decode: Limits {
                max_bytes: MAX_ASSET_BYTES,
                max_entries: MAX_ASSET_ENTRIES,
            },
        }
    }
}

/// The current time, injected so tests can age entries.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// How far a [`flush`] goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flush {
    /// To the disk. On macOS the disk may still hold it in its own cache.
    ToDisk,
    /// To the disk, and everything in the disk's cache is written too.
    WholeCache,
}

/// [`flush`], injected so tests see what is flushed when.
type Flusher = Arc<dyn Fn(&Path, Flush) -> std::io::Result<()> + Send + Sync>;

/// The asset variant's bytes did not hash to its pinned checksum. This is
/// checked before anything is decoded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChecksumMismatch {
    pub expected: Checksum,
    pub actual: Checksum,
}

impl std::fmt::Display for ChecksumMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "checksum mismatch: the manifest pins {}, the downloaded bytes are {}",
            self.expected, self.actual
        )
    }
}

impl std::error::Error for ChecksumMismatch {}

/// The download went past [`StoreLimits::download_bytes`] and was cut off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DownloadTooLarge {
    pub cap: u64,
}

impl std::fmt::Display for DownloadTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the download is larger than the {}-byte cap", self.cap)
    }
}

impl std::error::Error for DownloadTooLarge {}

/// Who holds a key a removal skipped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// A [`HeldAsset`] of this process.
    ThisProcess,
    /// A process building the entry: it holds the key exclusively and
    /// stamped its pid into the lock file (`None` when the stamp is missing).
    Builder { pid: Option<u32> },
    /// Another process's shared hold. A shared flock carries no owner the
    /// store can read on both platforms, so it is not named.
    OtherProcess,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ThisProcess => f.write_str("held by this process"),
            Self::Builder { pid: Some(pid) } => write!(f, "being built by process {pid}"),
            Self::Builder { pid: None } => f.write_str("being built by another process"),
            Self::OtherProcess => f.write_str("held by another heph process"),
        }
    }
}

/// An entry a removal left in place, and why.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Skipped {
    pub key: StoreKey,
    pub holder: Holder,
}

impl std::fmt::Display for Skipped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: skipped, {}", self.key, self.holder)
    }
}

/// What [`Store::gc`] or [`Store::force`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Removal {
    pub removed: Vec<StoreKey>,
    pub skipped: Vec<Skipped>,
}

/// The plugin asset store under one root. Cheap to clone.
#[derive(Clone)]
pub struct Store {
    layout: PathBuf,
    gate: Arc<DownloadGate>,
    clock: Clock,
    flusher: Flusher,
    limits: StoreLimits,
}

impl std::fmt::Debug for Store {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Store")
            .field("layout", &self.layout)
            .field("gate", &self.gate)
            .field("limits", &self.limits)
            .finish_non_exhaustive()
    }
}

impl Store {
    /// The store under `root` (`~/.heph/plugins/store`), with the process-wide
    /// download gate, the default [`StoreLimits`] and the system clock.
    /// Nothing is created until an asset is built.
    pub fn new(root: impl AsRef<Path>) -> Self {
        Self {
            layout: root.as_ref().join(format!("v{STORE_LAYOUT_VERSION}")),
            gate: DownloadGate::global(),
            clock: Arc::new(SystemTime::now),
            flusher: Arc::new(flush),
            limits: StoreLimits::default(),
        }
    }

    pub fn with_gate(mut self, gate: Arc<DownloadGate>) -> Self {
        self.gate = gate;
        self
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn with_limits(mut self, limits: StoreLimits) -> Self {
        self.limits = limits;
        self
    }

    /// `<root>/v<STORE_LAYOUT_VERSION>`.
    pub fn layout_dir(&self) -> &Path {
        &self.layout
    }

    /// Where `key`'s entry lives once built.
    pub fn entry_dir(&self, key: &StoreKey) -> PathBuf {
        self.layout.join(key.dir_name())
    }

    fn sidecar(&self, key: &StoreKey, suffix: &str) -> PathBuf {
        self.layout.join(format!("{}{suffix}", key.dir_name()))
    }

    /// Hold `variant`'s entry, building it from `source` first unless it is
    /// ready. Blocks the calling thread while it waits for another builder and
    /// while it downloads.
    ///
    /// The error chain holds [`CancelledError`] once `cancelled` is set, and
    /// [`ChecksumMismatch`], [`DownloadTooLarge`], [`archive::LimitExceeded`]
    /// or [`archive::TreeViolation`] for those failures. Every error reads
    /// `asset <source> (<encoding>): …`.
    pub fn ensure(
        &self,
        variant: &Variant,
        source: &dyn Source,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<HeldAsset> {
        self.ensure_inner(variant, source, cancelled)
            .with_context(|| format!("asset {} ({})", source.describe(), variant.encoding))
    }

    fn ensure_inner(
        &self,
        variant: &Variant,
        source: &dyn Source,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<HeldAsset> {
        let key = variant.key();
        std::fs::create_dir_all(&self.layout)
            .with_context(|| format!("create {}", self.layout.display()))?;
        for _ in 0..HOLD_ATTEMPTS {
            if let Some(held) = self.try_hold(variant, &key, cancelled)? {
                return Ok(held);
            }
            let lock = FRWLock::new(self.sidecar(&key, LOCK));
            // Another process that builds the entry then holds it shared, maybe
            // until that process ends. The exclusive lock may never be free, so
            // stop waiting for it once the entry is ready.
            let ready = self.sidecar(&key, READY);
            let build_or_hold = || match lock.try_write()? {
                Some(guard) => Ok(Some(Some(guard))),
                None => Ok(ready.exists().then_some(None)),
            };
            let Some(guard) = acquire(build_or_hold, cancelled)
                .with_context(|| format!("lock {key} to build it"))?
            else {
                continue;
            };
            stamp_pid(&guard);
            let built = self.build_locked(variant, &key, source, cancelled);
            drop(guard);
            built?;
        }
        anyhow::bail!(
            "{key} was removed {HOLD_ATTEMPTS} times between its build and its hold; \
             is something removing store entries in a loop?"
        )
    }

    /// Hold `variant`'s entry if it is ready; `None` when it is not, without
    /// building or fetching anything.
    pub fn hold(
        &self,
        variant: &Variant,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<Option<HeldAsset>> {
        let key = variant.key();
        self.try_hold(variant, &key, cancelled)
            .with_context(|| format!("hold {key}"))
    }

    /// Take the shared hold on `key`, then re-check under it that the entry
    /// is whole: `.ready`, the directory and a `.files` this heph reads.
    fn try_hold(
        &self,
        variant: &Variant,
        key: &StoreKey,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<Option<HeldAsset>> {
        if !self.sidecar(key, READY).exists() {
            return Ok(None);
        }
        let lock = FRWLock::new(self.sidecar(key, LOCK));
        let guard = acquire(|| lock.try_read(), cancelled)?;
        let Some(files) = self.read_ready(key) else {
            return Ok(None);
        };
        self.touch(key);
        let dir = self.entry_dir(key);
        register_hold(&dir);
        Ok(Some(HeldAsset {
            key: *key,
            is_archive: variant.encoding.is_archive(),
            dir,
            files,
            _guard: guard,
        }))
    }

    /// The entry's file list when it is whole, else `None`.
    fn read_ready(&self, key: &StoreKey) -> Option<Vec<DecodedFile>> {
        if !self.sidecar(key, READY).is_file() || !self.entry_dir(key).is_dir() {
            return None;
        }
        let text = std::fs::read_to_string(self.sidecar(key, FILES)).ok()?;
        files::parse(&text)
    }

    /// Refresh `.ready`'s mtime when it is over [`TOUCH_AFTER`] old.
    /// Best-effort: after a failure, `gc` may remove the entry too early.
    fn touch(&self, key: &StoreKey) {
        let ready = self.sidecar(key, READY);
        let now = (self.clock)();
        let stale = std::fs::metadata(&ready)
            .and_then(|m| m.modified())
            .is_ok_and(|m| now.duration_since(m).is_ok_and(|age| age > TOUCH_AFTER));
        if !stale {
            return;
        }
        let touched = std::fs::File::options()
            .write(true)
            .open(&ready)
            .and_then(|f| f.set_modified(now));
        if let Err(err) = touched {
            tracing::debug!(error = %err, path = %ready.display(), "refresh store entry's use time");
        }
    }

    /// Under `key`'s exclusive lock: re-check, sweep what a failed or crashed
    /// build left, build, and on failure sweep again so nothing is left.
    fn build_locked(
        &self,
        variant: &Variant,
        key: &StoreKey,
        source: &dyn Source,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        if self.read_ready(key).is_some() {
            return Ok(());
        }
        self.sweep(key)
            .with_context(|| format!("clear what an earlier build of {key} left"))?;
        let built = self.build(variant, key, source, cancelled);
        if built.is_err()
            && let Err(err) = self.sweep(key)
        {
            tracing::warn!(error = %format!("{err:#}"), %key, "clear a failed build");
        }
        built.map_err(|err| {
            if cancelled() && !err.chain().any(|c| c.is::<CancelledError>()) {
                err.context(CancelledError)
            } else {
                err
            }
        })
    }

    /// Download, verify, decode, seal, rename into place, flush, then publish.
    /// Runs only under the key's exclusive lock, with nothing of the key on
    /// disk.
    fn build(
        &self,
        variant: &Variant,
        key: &StoreKey,
        source: &dyn Source,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let staging = self.sidecar(key, STAGING);
        std::fs::create_dir(&staging).with_context(|| format!("create {}", staging.display()))?;
        let download = staging.join("download");
        let actual = self.download(source, &download, cancelled)?;
        if actual != variant.checksum {
            return Err(ChecksumMismatch {
                expected: variant.checksum,
                actual,
            }
            .into());
        }

        let tree = staging.join("tree");
        let opts = DecodeOptions {
            limits: self.limits.decode,
            executable: variant.executable,
        };
        let encoding = variant.encoding;
        let decoded = if encoding.is_archive() {
            archive::decode(&download, encoding, &tree, opts, cancelled)
        } else {
            std::fs::create_dir(&tree).with_context(|| format!("create {}", tree.display()))?;
            archive::decode(&download, encoding, &tree.join(FILE_TOKEN), opts, cancelled)
        }
        .with_context(|| format!("decode as {encoding}"))?;
        let files = match decoded {
            Decoded::Tree(files) => files,
            Decoded::File { sha256, .. } => vec![DecodedFile {
                relpath: FILE_TOKEN.to_owned(),
                sha256,
                executable: variant.executable,
            }],
        };
        std::fs::remove_file(&download)
            .with_context(|| format!("remove {}", download.display()))?;

        seal(&tree, &files)?;
        let entry = self.entry_dir(key);
        std::fs::rename(&tree, &entry)
            .with_context(|| format!("move {} into place", entry.display()))?;
        // After the rename: moving a directory to another parent needs write
        // permission on it (its `..` entry changes).
        set_mode(&entry, 0o555)?;
        let list = self.sidecar(key, FILES);
        std::fs::write(&list, files::render(&files))
            .with_context(|| format!("write {}", list.display()))?;
        std::fs::remove_dir(&staging).with_context(|| format!("remove {}", staging.display()))?;
        self.flush_entry(key, &files, cancelled)?;
        self.publish_ready(key)
    }

    /// Flush everything that `key`'s `.ready` stands for: each file with its
    /// mode, the directories that name the files, `.files`, and the layout
    /// directory that names the entry. Only the last flush empties the disk's
    /// cache, and it does so for all of them. On a Mac's SSD, 10,000 small files
    /// take 0.2 s this way, and 1 to 15 s with [`Flush::WholeCache`] for each.
    /// One library takes 10 ms.
    fn flush_entry(
        &self,
        key: &StoreKey,
        files: &[DecodedFile],
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let entry = self.entry_dir(key);
        let dirs = dirs_of(files);
        let inside = files
            .iter()
            .map(|f| Path::new(&f.relpath))
            .chain(dirs.iter().map(|(_, dir)| dir.as_path()));
        for path in inside {
            if cancelled() {
                return Err(CancelledError.into());
            }
            self.flush(&entry.join(path), Flush::ToDisk)?;
        }
        self.flush(&entry, Flush::ToDisk)?;
        self.flush(&self.sidecar(key, FILES), Flush::ToDisk)?;
        self.flush(&self.layout, Flush::WholeCache)
    }

    fn flush(&self, path: &Path, how: Flush) -> anyhow::Result<()> {
        (self.flusher)(path, how).with_context(|| format!("flush {} to disk", path.display()))
    }

    /// The one place a `.ready` is written: the end of a verified build.
    fn publish_ready(&self, key: &StoreKey) -> anyhow::Result<()> {
        let ready = self.sidecar(key, READY);
        std::fs::write(&ready, b"").with_context(|| format!("write {}", ready.display()))
    }

    /// Stream `source` into `dest` through the download gate, capped and
    /// hashed as it is written. Returns the digest of the written bytes.
    fn download(
        &self,
        source: &dyn Source,
        dest: &Path,
        cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<Checksum> {
        let _permit = self.gate.acquire(cancelled)?;
        let file = std::fs::File::options()
            .write(true)
            .create_new(true)
            .open(dest)
            .with_context(|| format!("create {}", dest.display()))?;
        let mut out = Capped {
            inner: std::io::BufWriter::new(file),
            cap: self.limits.download_bytes,
            written: 0,
            hasher: sha2::Sha256::new(),
            over_cap: false,
            stopped: false,
            cancelled,
        };
        let fetched = source.fetch(&mut out, cancelled);
        if out.over_cap {
            return Err(DownloadTooLarge {
                cap: self.limits.download_bytes,
            }
            .into());
        }
        if out.stopped || cancelled() {
            return Err(CancelledError.into());
        }
        fetched.context("download")?;
        out.inner
            .flush()
            .with_context(|| format!("write {}", dest.display()))?;
        Ok(Checksum::from_digest(out.hasher.finalize().into()))
    }

    /// Remove everything of `key`. `.ready` goes first, and its removal is
    /// flushed, so an interrupted sweep leaves an entry that is not ready,
    /// never a `.ready` for half a tree. Only under the key's exclusive lock.
    fn sweep(&self, key: &StoreKey) -> anyhow::Result<()> {
        for suffix in [READY, FILES] {
            let path = self.sidecar(key, suffix);
            match std::fs::remove_file(&path) {
                Ok(()) if suffix == READY => self.flush(&self.layout, Flush::WholeCache)?,
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(e).with_context(|| format!("remove {}", path.display()));
                }
            }
        }
        for dir in [self.entry_dir(key), self.sidecar(key, STAGING)] {
            match std::fs::symlink_metadata(&dir) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Ok(md) if !md.is_dir() => std::fs::remove_file(&dir)
                    .with_context(|| format!("remove {}", dir.display()))?,
                _ => hcore::fsutil::remove_dir_all(&dir)
                    .with_context(|| format!("remove {}", dir.display()))?,
            }
        }
        Ok(())
    }

    /// Every key with anything on disk, from the layout directory's names.
    fn listed_keys(&self) -> anyhow::Result<BTreeSet<StoreKey>> {
        let rd = match std::fs::read_dir(&self.layout) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
            Err(e) => {
                return Err(e).with_context(|| format!("list {}", self.layout.display()));
            }
        };
        let mut keys = BTreeSet::new();
        for ent in rd {
            let ent = ent.with_context(|| format!("list {}", self.layout.display()))?;
            let name = ent.file_name();
            let Some(name) = name.to_str() else { continue };
            let base = [READY, FILES, LOCK, STAGING]
                .iter()
                .find_map(|s| name.strip_suffix(s))
                .unwrap_or(name);
            if let Some(key) = StoreKey::from_dir_name(base) {
                keys.insert(key);
            }
        }
        Ok(keys)
    }

    fn exists(&self, key: &StoreKey) -> bool {
        [READY, FILES, LOCK, STAGING]
            .iter()
            .any(|s| self.sidecar(key, s).exists())
            || self.entry_dir(key).exists()
    }

    /// Remove two kinds of entry that `referenced` does not name: one unused for
    /// [`GC_UNUSED_AFTER`] before `now` (by its `.ready`'s mtime), and an
    /// incomplete one (no `.ready`) that nobody is building. A key that is held
    /// or being built is skipped and reported with its holder.
    pub fn gc(&self, referenced: &HashSet<StoreKey>, now: SystemTime) -> anyhow::Result<Removal> {
        let unused = |store: &Self, key: &StoreKey| {
            match std::fs::metadata(store.sidecar(key, READY)).and_then(|m| m.modified()) {
                Ok(used) => now
                    .duration_since(used)
                    .is_ok_and(|age| age > GC_UNUSED_AFTER),
                // No `.ready`: incomplete, never used, and nobody builds it
                // once the exclusive lock is ours.
                Err(_) => true,
            }
        };
        let mut report = Removal::default();
        for key in self.listed_keys()? {
            if referenced.contains(&key) || !unused(self, &key) {
                continue;
            }
            self.remove(&key, &mut report, unused)?;
        }
        Ok(report)
    }

    /// Remove `keys`' entries whatever their age (`resolve-plugins --force`). A
    /// key that is held or being built is skipped and reported with its holder.
    pub fn force(&self, keys: impl IntoIterator<Item = StoreKey>) -> anyhow::Result<Removal> {
        let mut report = Removal::default();
        for key in keys {
            if self.exists(&key) {
                self.remove(&key, &mut report, |_, _| true)?;
            }
        }
        Ok(report)
    }

    /// Remove `key` if its exclusive lock is free and `still` holds under it.
    fn remove(
        &self,
        key: &StoreKey,
        report: &mut Removal,
        still: impl Fn(&Self, &StoreKey) -> bool,
    ) -> anyhow::Result<()> {
        let lock = FRWLock::new(self.sidecar(key, LOCK));
        let guard = lock
            .try_write()
            .with_context(|| format!("lock {key} to remove it"))?;
        let Some(guard) = guard else {
            report.skipped.push(Skipped {
                key: *key,
                holder: self.holder(key),
            });
            return Ok(());
        };
        if still(self, key) {
            self.sweep(key)?;
            report.removed.push(*key);
        }
        // Releasing the exclusive lock unlinks the lock file.
        drop(guard);
        Ok(())
    }

    /// Who holds `key`, which a non-blocking exclusive lock just failed on.
    fn holder(&self, key: &StoreKey) -> Holder {
        if is_held_here(&self.entry_dir(key)) {
            return Holder::ThisProcess;
        }
        let lock = self.sidecar(key, LOCK);
        // A shared probe fails only against an exclusive holder: a builder.
        match FLock::is_path_held(&lock) {
            Ok(true) => Holder::Builder {
                pid: std::fs::read_to_string(&lock)
                    .ok()
                    .and_then(|s| s.trim().parse().ok()),
            },
            _ => Holder::OtherProcess,
        }
    }
}

/// A stored asset held for use. While this value lives, no `gc` or `force`
/// removes the asset. Holds one lock fd open.
#[derive(Debug)]
pub struct HeldAsset {
    key: StoreKey,
    is_archive: bool,
    dir: PathBuf,
    files: Vec<DecodedFile>,
    _guard: FReadGuard,
}

impl HeldAsset {
    pub fn key(&self) -> StoreKey {
        self.key
    }

    /// The entry's directory, read-only.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Whether the asset is an archive (a tree) rather than one file.
    pub fn is_archive(&self) -> bool {
        self.is_archive
    }

    /// `<key>.files`: every regular file with its digest and exec bit,
    /// sorted by relpath bytes. A file asset's one file is
    /// [`FILE_TOKEN`].
    pub fn files(&self) -> &[DecodedFile] {
        &self.files
    }

    /// The recorded file at `relpath`, matched byte for byte (never through
    /// the filesystem, which may fold case).
    pub fn file(&self, relpath: &str) -> Option<&DecodedFile> {
        self.files
            .binary_search_by(|f| f.relpath.as_bytes().cmp(relpath.as_bytes()))
            .ok()
            .and_then(|i| self.files.get(i))
    }

    /// Where a recorded file is on disk.
    pub fn path_of(&self, file: &DecodedFile) -> PathBuf {
        self.dir.join(&file.relpath)
    }
}

impl Drop for HeldAsset {
    fn drop(&mut self) {
        release_hold(&self.dir);
    }
}

/// The entries this process holds, by directory, with how many holds each.
fn holds() -> &'static Mutex<HashMap<PathBuf, usize>> {
    static HOLDS: OnceLock<Mutex<HashMap<PathBuf, usize>>> = OnceLock::new();
    HOLDS.get_or_init(Mutex::default)
}

fn register_hold(dir: &Path) {
    let mut held = holds().lock().unwrap_or_else(|e| e.into_inner());
    *held.entry(dir.to_path_buf()).or_default() += 1;
}

fn release_hold(dir: &Path) {
    let mut held = holds().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(n) = held.get_mut(dir) {
        *n = n.saturating_sub(1);
        if *n == 0 {
            held.remove(dir);
        }
    }
}

fn is_held_here(dir: &Path) -> bool {
    holds()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains_key(dir)
}

/// Stamp this process's pid into the held build lock, so a removal that
/// skips the key can name the builder. Best-effort.
fn stamp_pid(guard: &hlock::hlock::FWriteGuard) {
    if let Err(err) = guard.write_contents(format!("{}\n", std::process::id()).as_bytes()) {
        tracing::debug!(error = %err, "could not stamp pid into store lock file");
    }
}

/// Retry a non-blocking lock attempt with a 1 → 100 ms backoff until it
/// succeeds or `cancelled` is set.
fn acquire<G>(
    mut attempt: impl FnMut() -> anyhow::Result<Option<G>>,
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<G> {
    const MAX_BACKOFF: Duration = Duration::from_millis(100);
    let mut backoff = Duration::from_millis(1);
    loop {
        if let Some(guard) = attempt()? {
            return Ok(guard);
        }
        if cancelled() {
            return Err(CancelledError.into());
        }
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

/// Flush `path`, a file or a directory. Some filesystems have no such flush,
/// for example a network home, or have none for a directory. That is not an
/// error: the entry then has only the guarantees of the filesystem.
fn flush(path: &Path, how: Flush) -> std::io::Result<()> {
    use rustix::io::Errno;
    let file = std::fs::File::open(path)?;
    let flushed = match how {
        Flush::ToDisk => rustix::fs::fsync(&file).map_err(Into::into),
        // `F_FULLFSYNC` on macOS; on Linux an fsync empties the cache anyway.
        Flush::WholeCache => file.sync_all(),
    };
    match flushed {
        Err(err)
            if Errno::from_io_error(&err).is_some_and(|errno| {
                [Errno::INVAL, Errno::NOTSUP, Errno::OPNOTSUPP, Errno::NOTTY].contains(&errno)
            }) =>
        {
            tracing::debug!(error = %err, path = %path.display(), "no flush to disk here");
            Ok(())
        }
        flushed => flushed,
    }
}

/// Make a decoded tree read-only: files 0444 (0555 executable), every
/// directory below the root 0555, deepest first. The root is sealed after
/// its rename.
fn seal(tree: &Path, files: &[DecodedFile]) -> anyhow::Result<()> {
    for f in files {
        set_mode(
            &tree.join(&f.relpath),
            if f.executable { 0o555 } else { 0o444 },
        )?;
    }
    for (_, dir) in dirs_of(files).iter().rev() {
        set_mode(&tree.join(dir), 0o555)?;
    }
    Ok(())
}

/// Every directory below the root that holds `files`, with its depth.
fn dirs_of(files: &[DecodedFile]) -> BTreeSet<(usize, PathBuf)> {
    let mut dirs = BTreeSet::new();
    for f in files {
        let mut rel = Path::new(&f.relpath).parent();
        while let Some(dir) = rel.filter(|d| !d.as_os_str().is_empty()) {
            if !dirs.insert((dir.components().count(), dir.to_path_buf())) {
                break;
            }
            rel = dir.parent();
        }
    }
    dirs
}

fn set_mode(path: &Path, mode: u32) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .with_context(|| format!("chmod {mode:o} {}", path.display()))
}

/// The download's writer. It hashes what it writes, and refuses bytes past
/// `cap` and any write once `cancelled` is set.
struct Capped<'c, W> {
    inner: W,
    cap: u64,
    written: u64,
    hasher: sha2::Sha256,
    over_cap: bool,
    stopped: bool,
    cancelled: &'c (dyn Fn() -> bool + Sync),
}

impl<W: Write> Write for Capped<'_, W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if (self.cancelled)() {
            self.stopped = true;
            return Err(std::io::Error::other(CancelledError));
        }
        if self.written.saturating_add(buf.len() as u64) > self.cap {
            self.over_cap = true;
            return Err(std::io::Error::other(DownloadTooLarge { cap: self.cap }));
        }
        let n = self.inner.write(buf)?;
        self.hasher.update(buf.get(..n).unwrap_or(buf));
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
