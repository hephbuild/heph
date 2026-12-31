//! Size-spilling durable cache.
//!
//! Composes two backends:
//! - a **primary** ([`LocalCacheSQLite`]) holding manifests and small/medium
//!   blobs inline in the single `cache.db`, and
//! - a **blob** store ([`LocalCacheFS`]) holding large blobs as plain files.
//!
//! Routing on write (the writer holds no buffer of its own, see [`SpillWriter`]):
//! - A manifest ([`MANIFESTS`](crate::engine::local_cache::MANIFESTS)) *always*
//!   goes to the primary, whatever its size. GC finds revisions by their manifest
//!   in the primary, so the primary must have all of them.
//! - Any other blob streams to the primary first. When its running size crosses
//!   `spill_threshold`, the prefix that the primary writer has staged is taken
//!   back uncommitted ([`SqliteCacheWriter::into_staged`]) and copied into the FS
//!   blob store. All further bytes stream there, and the prefix never lands in
//!   sqlite.
//!
//! Most artifacts are below the threshold and stay in sqlite: indexed access,
//! atomic, mem-cacheable, and written without a copy. Large artifacts go to the
//! filesystem, which has the better throughput, and do not grow the DB or its WAL.
//!
//! Routing on read, exists and delete: a given `(addr, hashin, name)` lives in
//! exactly one backend. Reads try the primary first, which has the manifests and
//! the small blobs, and ask the FS store on `NotFoundError`. Deletes go to both,
//! and do nothing where the blob is absent, so GC need not know where a blob
//! landed.
//!
//! ## GC integration
//!
//! `Engine::gc_entry` lists a revision's entries
//! ([`list_entry_names`](LocalCacheSpill::list_entry_names), over both
//! backends), then calls [`LocalCache::delete_all`] for its blobs, then for its
//! manifests. [`delete`](LocalCacheSpill::delete) and
//! [`delete_all`](LocalCacheSpill::delete_all) remove from both backends, and
//! the FS backend removes revision and target dirs that become empty. So GC
//! frees the large blobs of a trimmed or orphaned revision as it frees its
//! sqlite blobs. [`list_target_entries`](LocalCacheSpill::list_target_entries)
//! covers both backends too. [`list_targets`](LocalCacheSpill::list_targets)
//! asks the primary alone, because a directory name does not give an address
//! back. Large blobs of a target with no row at all stay until its next write.
//!
//! ## Rewritten keys
//!
//! This version never writes a blob name twice with other bytes (see
//! `cache_codec::Generation`), but an older heph's names are rewritten in
//! place, by an older heph or a pull from a remote. Such a rewrite can change
//! size class, so every write drops the other backend's copy of its key.

use crate::engine::local_cache::{
    EntryWriter, Existence, LocalCache, NotFoundError, SizedReader, StampedEntry, TargetStream,
    is_manifest_name, read_unstamped,
};
use crate::engine::local_cache_fs::LocalCacheFS;
use crate::engine::local_cache_sqlite::{LocalCacheSQLite, SqliteCacheWriter};
use anyhow::{Context, Result};
use hcore::hartifactcontent;
use hmodel::htaddr::Addr;
use std::io::{self, Write as _};
use std::sync::Arc;

pub struct LocalCacheSpill {
    /// Manifests + small/medium blobs. Sqlite by type, not any `LocalCache`:
    /// a spill takes back what its writer staged, which only sqlite's does.
    primary: Arc<LocalCacheSQLite>,
    /// Large blobs, as plain files.
    blobs: Arc<LocalCacheFS>,
    /// Blobs strictly larger than this spill to `blobs`; at-or-below stay in
    /// `primary`. The manifest ignores this and always lands in `primary`.
    spill_threshold: usize,
}

impl LocalCacheSpill {
    pub fn new(
        primary: Arc<LocalCacheSQLite>,
        blobs: Arc<LocalCacheFS>,
        spill_threshold: usize,
    ) -> Self {
        Self {
            primary,
            blobs,
            spill_threshold,
        }
    }

    /// True for the manifest blob, which must always live in the primary.
    fn is_manifest(name: &str) -> bool {
        is_manifest_name(name)
    }
}

/// Add to `out` what `more` has and it lacks. `more` is what the FS store
/// lists: few names, and mostly none, so a linear search is enough.
fn union(out: &mut Vec<String>, more: Vec<String>) {
    for name in more {
        if !out.contains(&name) {
            out.push(name);
        }
    }
}

impl LocalCache for LocalCacheSpill {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
        match self.primary.reader(addr, hashin, name) {
            Err(e) if e.is::<NotFoundError>() => self.blobs.reader(addr, hashin, name),
            other => other,
        }
    }

    /// Asks the primary alone: a spilled blob is not small.
    fn read_now(&self, addr: &Addr, hashin: &str, name: &str) -> Option<Arc<[u8]>> {
        self.primary.read_now(addr, hashin, name)
    }

    fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
        // GC finds revisions by their manifest in the primary, so it always goes there.
        if Self::is_manifest(name) {
            return self.primary.writer(addr, hashin, name);
        }
        // Drop any stale FS copy before writing, so that this key ends up in
        // exactly one backend, which every read path relies on. `spill` drops the
        // primary's copy when a blob is promoted. This is the other direction: a
        // key that spilled before and is rewritten *under* the threshold, for
        // example after the user raised `cache.spillThresholdBytes`. With a copy
        // in both, `reader` returns the primary's bytes while the FS store still
        // has the old ones. The cost is one `stat` per blob write, and an unlink
        // only when there is a stale copy.
        if self.blobs.file_path(addr, hashin, name).is_some() {
            self.blobs
                .delete(addr, hashin, name)
                .with_context(|| format!("drop stale spilled blob for {addr} {name}"))?;
        }
        // Open the primary writer first, so that small blobs, the common case,
        // go to their final place with no buffer and no copy. The first byte past
        // the threshold promotes the blob to the FS store.
        let primary_writer = self
            .primary
            .entry_writer(addr, hashin, name)
            .with_context(|| format!("open primary cache writer for {addr} {name}"))?;
        Ok(Box::new(SpillWriter {
            primary: self.primary.clone(),
            blobs: self.blobs.clone(),
            addr: addr.clone(),
            hashin: hashin.to_string(),
            name: name.to_string(),
            threshold: self.spill_threshold,
            size: 0,
            primary_writer: Some(primary_writer),
            blob_writer: None,
        }))
    }

    /// Adopt only what would have spilled anyway.
    ///
    /// The primary is sqlite and has no file to rename into, so an adoption can
    /// only land in the FS store. A *small* artifact adopted there would be in
    /// another backend than the same artifact packed from memory. So size
    /// decides, with the threshold and the comparison that [`SpillWriter`] uses.
    fn adopt_file(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        src: &std::path::Path,
    ) -> Result<bool> {
        // GC finds revisions by their manifest in the primary.
        if Self::is_manifest(name) {
            return Ok(false);
        }
        let size = std::fs::metadata(src)
            .with_context(|| format!("stat {src:?} for adoption into {addr} {name}"))?
            .len();
        if size <= self.spill_threshold as u64 {
            return Ok(false);
        }
        if !self.blobs.adopt_file(addr, hashin, name, src)? {
            return Ok(false);
        }
        // The FS store has the key, so drop any copy in the primary: a key lives
        // in exactly one backend. The probe runs only for a large artifact. It
        // finds nothing for a fresh revision, which is the normal case.
        if self
            .primary
            .exists_committed(addr, hashin, name)
            .with_context(|| format!("probe primary for superseded blob {addr} {name}"))?
        {
            self.primary
                .delete(addr, hashin, name)
                .with_context(|| format!("drop stale primary blob for {addr} {name}"))?;
        }
        Ok(true)
    }

    /// A manifest, the only entry a write time is read for, goes to the
    /// primary with `written_at`; any other blob is written as
    /// [`writer`](Self::writer) would.
    fn writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        written_at: Option<i64>,
    ) -> Result<Box<dyn EntryWriter>> {
        if Self::is_manifest(name) {
            return Ok(self
                .primary
                .entry_writer_at(addr, hashin, name, written_at)?);
        }
        self.writer(addr, hashin, name)
    }

    /// A manifest from the primary, where every manifest and its write time
    /// live; any other blob with no write time.
    fn read_stamped(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<StampedEntry>> {
        if Self::is_manifest(name) {
            return self.primary.read_stamped(addr, hashin, name);
        }
        read_unstamped(self, addr, hashin, name)
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        Ok(self.primary.exists(addr, hashin, name)? || self.blobs.exists(addr, hashin, name)?)
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
        // When the primary reports a queued write, neither backend has a committed
        // answer yet, so that is the answer. Otherwise ask both. `blobs` commits
        // inline and never queues.
        match self.primary.existence(addr, hashin, name)? {
            queued @ Existence::Queued(_) => Ok(queued),
            Existence::Committed(true) => Ok(Existence::Committed(true)),
            Existence::Committed(false) => self.blobs.existence(addr, hashin, name),
        }
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        // Like `exists`: a blob lives in exactly one backend and the caller does
        // not know which, so both are asked. Neither call waits on a queue.
        Ok(self.primary.exists_committed(addr, hashin, name)?
            || self.blobs.exists_committed(addr, hashin, name)?)
    }

    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<u64>> {
        match self.primary.stored_size(addr, hashin, name)? {
            Some(size) => Ok(Some(size)),
            None => self.blobs.stored_size(addr, hashin, name),
        }
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
        // A blob lives in exactly one backend, and the caller (GC) does not know
        // which. A delete does nothing where the blob is absent. The FS delete also
        // removes revision and target dirs that become empty.
        //
        // The second delete runs even when the first fails, here and in the two
        // methods below. On a full disk sqlite cannot commit, and unlinking the
        // large blobs frees the space it needs.
        let primary = self.primary.delete(addr, hashin, name);
        let blobs = self.blobs.delete(addr, hashin, name);
        primary.and(blobs)
    }

    fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        // Both backends, as `delete` does; the primary in one batch.
        let primary = self.primary.delete_all(addr, hashin, names);
        let blobs = self.blobs.delete_all(addr, hashin, names);
        primary.and(blobs)
    }

    /// The primary queues its delete. The FS store has no queue, so its files
    /// are unlinked here.
    fn queue_delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        let primary = self.primary.queue_delete_all(addr, hashin, names);
        let blobs = self.blobs.delete_all(addr, hashin, names);
        primary.and(blobs)
    }

    fn list_targets(&self) -> Result<TargetStream> {
        // Manifests live in the primary, so its index covers every revision.
        self.primary.list_targets()
    }

    /// Both backends: a write cut short before its manifest can leave large
    /// blobs in the FS store and no row in the primary.
    fn list_target_entries(&self, addr: &Addr) -> Result<Vec<String>> {
        let mut out = self.primary.list_target_entries(addr)?;
        union(&mut out, self.blobs.list_target_entries(addr)?);
        Ok(out)
    }

    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
        let mut out = self.primary.list_entry_names(addr, hashin)?;
        union(&mut out, self.blobs.list_entry_names(addr, hashin)?);
        Ok(out)
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        match self.primary.seekable_reader(addr, hashin, name) {
            Err(e) if e.is::<NotFoundError>() => self.blobs.seekable_reader(addr, hashin, name),
            other => other,
        }
    }

    /// Only spilled blobs have a file: the primary keeps its blobs in sqlite rows.
    /// The FS store is asked first, and answers `Some` only for a path that
    /// exists. For a blob under the threshold, so for nearly every artifact, that
    /// one `stat` is the whole cost.
    ///
    /// **Then the primary must not hold the key too.** [`reader`](Self::reader)
    /// tries the primary *first*. If both backends hold the key, the two methods
    /// would give different bytes for it, and the caller would silently open the
    /// wrong blob.
    ///
    /// [`writer`](Self::writer) never creates that state, but an older heph could,
    /// when the user changed `spillThresholdBytes`. Such a cache can keep a
    /// superseded FS blob for as long as the revision lives, because GC removes
    /// only trimmed or orphaned revisions. This check makes reads correct on those
    /// caches without a migration.
    ///
    /// The sqlite query runs *only* when an FS blob exists, so only for a large
    /// artifact. Asking the primary first would cost a query on every call.
    fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<std::path::PathBuf> {
        let path = self.blobs.file_path(addr, hashin, name)?;
        match self.primary.exists_committed(addr, hashin, name) {
            // Only the FS store holds it: the ordinary spilled blob.
            Ok(false) => Some(path),
            // Both hold it. `reader` serves the primary, so the FS copy may hold
            // other bytes and must not be offered.
            Ok(true) => {
                tracing::debug!(
                    %addr, hashin, name,
                    "cache key in both spill backends; superseded blob left for the next write"
                );
                None
            }
            // It may not be the only copy, so decline.
            Err(e) => {
                tracing::debug!(%addr, hashin, name, error = %e, "probe primary for spilled blob");
                None
            }
        }
    }
}

/// Streams a blob to the primary, and promotes it to the FS store when its
/// running size crosses `threshold`. It holds no buffer of its own: the bytes
/// are in the backend writer that is open. A small blob reaches sqlite without a
/// copy. For a blob that crosses the threshold, the prefix that the primary
/// writer staged, and never committed, is copied once into a new FS writer.
struct SpillWriter {
    primary: Arc<LocalCacheSQLite>,
    blobs: Arc<LocalCacheFS>,
    addr: Addr,
    hashin: String,
    name: String,
    threshold: usize,
    /// Bytes written so far, used only to detect the threshold crossing.
    size: usize,
    /// Open until the blob spills; `None` afterwards.
    primary_writer: Option<Box<SqliteCacheWriter>>,
    /// `Some` once spilled; further writes stream directly into it.
    blob_writer: Option<Box<dyn EntryWriter>>,
}

impl SpillWriter {
    /// Promote the blob from the primary to the FS store: take the prefix the
    /// primary writer staged, copy it into a fresh FS writer, and retain the FS
    /// writer for the remaining bytes.
    fn spill(&mut self) -> io::Result<()> {
        // The prefix never reaches the primary: its writer hands its staging
        // back uncommitted, so there is no write, read-back or delete of it, and
        // no moment where a reader could take the prefix for the whole blob.
        let mut pw = self
            .primary_writer
            .take()
            .expect("spill called without an open primary writer");
        pw.flush()?;
        let mut prefix = pw.into_staged().map_err(io::Error::other)?;

        let mut blob_writer = self
            .blobs
            .writer(&self.addr, &self.hashin, &self.name)
            .map_err(io::Error::other)?;
        io::copy(&mut prefix, &mut blob_writer)?;
        drop(prefix);

        // The blob goes to the FS store, so drop any copy that an earlier write
        // of this key left in the primary: a key lives in exactly one backend.
        // `exists`, not `exists_committed`, because it waits for a queued write of
        // the key, which would otherwise land after this check. A fresh revision,
        // the normal case, has nothing there and queues no delete.
        if self
            .primary
            .exists(&self.addr, &self.hashin, &self.name)
            .map_err(io::Error::other)?
        {
            self.primary
                .delete(&self.addr, &self.hashin, &self.name)
                .map_err(io::Error::other)?;
        }

        self.blob_writer = Some(blob_writer);
        htelemetry::telemetry::record_cache_spill();
        Ok(())
    }
}

impl io::Write for SpillWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        // Already spilled: stream straight to the FS writer.
        if let Some(w) = self.blob_writer.as_mut() {
            let n = w.write(data)?;
            self.size += n;
            return Ok(n);
        }

        let w = self
            .primary_writer
            .as_mut()
            .expect("primary writer missing before spill");
        let n = w.write(data)?;
        self.size += n;
        if self.size > self.threshold {
            self.spill()?;
        }
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        match (self.blob_writer.as_mut(), self.primary_writer.as_mut()) {
            (Some(w), _) => w.flush(),
            (None, Some(w)) => w.flush(),
            (None, None) => Ok(()),
        }
    }
}

impl EntryWriter for SpillWriter {
    fn commit(mut self: Box<Self>) -> Result<()> {
        // The open backend writer owns the bytes, and committing it makes the blob
        // durable. Nothing is staged in `self`. When it is dropped without a
        // commit, that writer discards its staging, so an abandoned blob lands in
        // neither backend.
        let (w, backend): (Box<dyn EntryWriter>, _) =
            match (self.blob_writer.take(), self.primary_writer.take()) {
                (Some(w), _) => (w, "spilled"),
                (None, Some(w)) => (w, "primary"),
                // A successful `spill` leaves exactly one backend writer open, and
                // `commit` consumes `self`. Only a commit after a failed `spill`
                // gets here.
                (None, None) => anyhow::bail!(
                    "spill writer for {} {} has no open backend writer to commit",
                    self.addr,
                    self.name
                ),
            };
        w.commit()
            .with_context(|| format!("commit {backend} blob {} for {}", self.name, self.addr))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::local_cache::{MANIFEST_V2, MANIFESTS};
    use crate::engine::local_cache_sqlite::{DEFAULT_MAX_CONCURRENT_PIPES, LocalCacheSQLite};
    use std::io::{Read, Write};
    use tempfile::tempdir;

    fn addr() -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        )
    }

    /// A spill cache over a real sqlite primary and FS blob store. Returns the two
    /// backends as well, so that a test can check *where* a blob landed.
    fn spill(
        dir: &std::path::Path,
        threshold: usize,
    ) -> (LocalCacheSpill, Arc<LocalCacheSQLite>, Arc<LocalCacheFS>) {
        let sqlite = Arc::new(
            LocalCacheSQLite::with_pipe_limit(
                dir.join("cache.db"),
                16 * 1024,
                DEFAULT_MAX_CONCURRENT_PIPES,
            )
            .expect("sqlite"),
        );
        let fs = Arc::new(LocalCacheFS::new(dir.join("blobs")).expect("fs"));
        (
            LocalCacheSpill::new(sqlite.clone(), fs.clone(), threshold),
            sqlite,
            fs,
        )
    }

    fn write(cache: &dyn LocalCache, a: &Addr, name: &str, data: &[u8]) {
        let mut w = cache.writer(a, "h", name).expect("writer");
        w.write_all(data).expect("write");
        w.commit().expect("commit");
    }

    fn read(cache: &dyn LocalCache, a: &Addr, name: &str) -> Vec<u8> {
        let mut out = Vec::new();
        cache
            .reader(a, "h", name)
            .expect("reader")
            .reader
            .read_to_end(&mut out)
            .expect("read");
        out
    }

    /// A revision's entries are listed from both backends, once each, and queued
    /// writes are included. The temp file of a killed writer is not an entry. A
    /// revision with only large blobs is found.
    #[test]
    fn lists_the_entries_of_both_backends() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 16);
        let a = addr();
        assert_eq!(
            cache.list_entry_names(&a, "h").expect("empty"),
            Vec::<String>::new()
        );

        write(&cache, &a, "large", &[7; 64]);
        assert_eq!(cache.list_target_entries(&a).expect("fs only"), ["h"]);
        assert!(sqlite.list_target_entries(&a).expect("sqlite").is_empty());

        write(&cache, &a, "small", b"s");
        write(&cache, &a, MANIFEST_V2, b"m");
        // In both, as an interrupted size-class change leaves it.
        write(sqlite.as_ref(), &a, "large", b"l");
        let blob = fs.file_path(&a, "h", "large").expect("on disk");
        std::fs::write(blob.with_file_name(".0a.tmp"), b"cut short").expect("temp");

        let mut names = cache.list_entry_names(&a, "h").expect("list");
        names.sort();
        assert_eq!(names, ["large", MANIFEST_V2, "small"]);
        assert_eq!(cache.list_target_entries(&a).expect("both"), ["h"]);
        assert_eq!(
            cache.list_entry_names(&a, "other").expect("other"),
            Vec::<String>::new()
        );
    }

    /// Small blobs land in the primary (sqlite); large blobs land in the FS blob
    /// store. Both read back identically through the spill, regardless of route.
    #[test]
    fn routes_small_to_primary_large_to_fs() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        let small = vec![1u8; 32]; // <= threshold
        let large = vec![2u8; 256]; // > threshold
        write(&cache, &a, "small", &small);
        write(&cache, &a, "large", &large);

        // Routing: each blob lives in exactly one backend.
        assert!(sqlite.exists(&a, "h", "small").expect("ex"));
        assert!(!fs.exists(&a, "h", "small").expect("ex"));
        assert!(fs.exists(&a, "h", "large").expect("ex"));
        assert!(!sqlite.exists(&a, "h", "large").expect("ex"));

        // Round-trip through the spill is correct for both.
        assert_eq!(read(&cache, &a, "small"), small);
        assert_eq!(read(&cache, &a, "large"), large);
        assert!(cache.exists(&a, "h", "small").expect("ex"));
        assert!(cache.exists(&a, "h", "large").expect("ex"));
    }

    /// Adoption routes as `writer` does, on the same threshold. The FS store takes
    /// a file large enough to spill, and the file is gone from where it was. A
    /// small one is declined, so the caller copies it into sqlite. The backend of a
    /// blob must not depend on how it was written.
    #[test]
    fn adopt_routes_on_the_same_threshold_as_writer() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        let small_src = dir.path().join("small.tar");
        let large_src = dir.path().join("large.tar");
        std::fs::write(&small_src, vec![1u8; 32]).expect("write small");
        std::fs::write(&large_src, vec![2u8; 256]).expect("write large");

        // Under the threshold: declined, and the file is left for the caller.
        assert!(
            !cache
                .adopt_file(&a, "h", "small", &small_src)
                .expect("adopt small"),
            "a blob that belongs in sqlite must not be adopted onto the fs"
        );
        assert!(small_src.exists(), "a declined adoption leaves the source");

        // Over it: taken, into the same backend `writer` would have spilled to.
        assert!(
            cache
                .adopt_file(&a, "h", "large", &large_src)
                .expect("adopt large"),
            "a blob over the threshold is the fs store's to take"
        );
        assert!(!large_src.exists(), "an adopted file is moved, not copied");
        assert!(fs.exists(&a, "h", "large").expect("ex"));
        assert!(!sqlite.exists(&a, "h", "large").expect("ex"));
        assert_eq!(read(&cache, &a, "large"), vec![2u8; 256]);
    }

    /// A rewrite by adoption leaves the key in exactly one backend. Without this,
    /// the earlier copy stays in the primary, and `reader`, which asks the primary
    /// first, serves the old bytes.
    #[test]
    fn adopt_drops_a_superseded_primary_copy() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        // An earlier, smaller build of the key landed in sqlite.
        write(&cache, &a, "blob", &[9u8; 16]);
        assert!(sqlite.exists(&a, "h", "blob").expect("ex"));

        let src = dir.path().join("blob.tar");
        std::fs::write(&src, vec![7u8; 256]).expect("write");
        assert!(cache.adopt_file(&a, "h", "blob", &src).expect("adopt"));

        assert!(fs.exists(&a, "h", "blob").expect("ex"));
        assert!(
            !sqlite.exists(&a, "h", "blob").expect("ex"),
            "the superseded primary copy must be dropped"
        );
        assert_eq!(read(&cache, &a, "blob"), vec![7u8; 256]);
        assert!(cache.file_path(&a, "h", "blob").is_some());
    }

    /// GC finds revisions by their manifest in the primary, so a manifest of any
    /// size is never adopted into the FS store.
    #[test]
    fn adopt_never_takes_the_manifest() {
        let dir = tempdir().expect("tempdir");
        let (cache, _sqlite, _fs) = spill(dir.path(), 64);
        let a = addr();

        let src = dir.path().join("manifest.bin");
        std::fs::write(&src, vec![3u8; 256]).expect("write");

        assert!(
            !cache.adopt_file(&a, "h", MANIFEST_V2, &src).expect("adopt"),
            "the manifest must stay in the primary whatever its size"
        );
        assert!(src.exists());
    }

    /// A spilled blob is a file and has a path. A blob in the primary is a sqlite
    /// row and has none. A path for the second would be an error for the
    /// consumer: it opens what it gets and never falls back to the stream.
    #[test]
    fn file_path_answers_for_spilled_blobs_only() {
        let dir = tempdir().expect("tempdir");
        let (cache, _sqlite, _fs) = spill(dir.path(), 64);
        let a = addr();

        let large = vec![2u8; 256];
        write(&cache, &a, "small", &[1u8; 32]);
        write(&cache, &a, "large", &large);

        assert!(
            cache.file_path(&a, "h", "small").is_none(),
            "sqlite-resident blob has no file"
        );
        let path = cache
            .file_path(&a, "h", "large")
            .expect("spilled blob is a real file");
        assert_eq!(std::fs::read(&path).expect("read"), large);

        // The manifest always stays in the primary, however big.
        write(&cache, &a, MANIFEST_V2, &[9u8; 256]);
        assert!(
            cache.file_path(&a, "h", MANIFEST_V2).is_none(),
            "manifest never spills, so it never has a path"
        );
    }

    /// A cache that *already* holds a superseded spilled blob must not give out its
    /// path.
    ///
    /// `writer` never creates this state, but an older heph could leave it, and GC
    /// does not repair a revision that is still in use. The test writes to both
    /// backends directly to get the same state.
    ///
    /// `reader` asks the primary first, so the primary has the answer. `file_path`
    /// must decline, or a caller silently opens the stale copy.
    #[test]
    fn file_path_declines_when_the_primary_also_holds_the_key() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        // Both hold the key: a superseded blob on disk, the live row in sqlite.
        write(&*fs, &a, "out", &[9u8; 256]);
        write(&*sqlite, &a, "out", &[4u8; 32]);
        assert!(fs.exists(&a, "h", "out").expect("ex"));
        assert!(sqlite.exists(&a, "h", "out").expect("ex"));

        assert_eq!(
            read(&cache, &a, "out"),
            vec![4u8; 32],
            "reader resolves primary-first"
        );
        assert!(
            cache.file_path(&a, "h", "out").is_none(),
            "direct open must not disagree with reader"
        );
    }

    /// A rewrite that lands under the threshold must delete the earlier spilled
    /// copy. The user reaches this by lowering `cache.spillThresholdBytes` and
    /// raising it again. Without the delete, both backends hold the key with
    /// *different bytes*: `reader` serves the new blob, and the FS store keeps the
    /// old one.
    #[test]
    fn a_rewrite_below_the_threshold_drops_the_stale_spilled_copy() {
        let dir = tempdir().expect("tempdir");
        let a = addr();

        // Threshold 64: the 256-byte blob spills to the FS store.
        let (low, _sqlite, fs) = spill(dir.path(), 64);
        write(&low, &a, "out", &[1u8; 256]);
        assert!(
            fs.exists(&a, "h", "out").expect("ex"),
            "precondition: spilled"
        );

        // Threshold raised: the same key is rewritten and stays in sqlite.
        let (high, sqlite2, fs2) = spill(dir.path(), 4096);
        write(&high, &a, "out", &[2u8; 256]);

        assert!(
            sqlite2.exists(&a, "h", "out").expect("ex"),
            "the rewrite belongs in the primary now"
        );
        assert!(
            !fs2.exists(&a, "h", "out").expect("ex"),
            "the stale spilled copy must be gone, not shadowed"
        );
        // The two read routes must not disagree.
        assert_eq!(read(&high, &a, "out"), vec![2u8; 256]);
        assert!(
            high.file_path(&a, "h", "out").is_none(),
            "file_path must not hand out the superseded blob"
        );
    }

    /// The opposite of the test above. A key in the primary, rewritten above a
    /// lowered threshold, spills. The primary's copy must go, or `reader`, which
    /// asks the primary first, would serve the stale bytes.
    #[test]
    fn a_rewrite_above_the_threshold_drops_the_stale_primary_copy() {
        let dir = tempdir().expect("tempdir");
        let a = addr();

        // Threshold 4096: the 256-byte blob stays in sqlite.
        let (high, sqlite, _fs) = spill(dir.path(), 4096);
        write(&high, &a, "out", &[1u8; 256]);
        assert!(
            sqlite.exists(&a, "h", "out").expect("ex"),
            "precondition: in the primary"
        );

        // Threshold lowered: the same key is rewritten and spills.
        let (low, sqlite2, fs2) = spill(dir.path(), 64);
        write(&low, &a, "out", &[2u8; 256]);

        assert!(
            fs2.exists(&a, "h", "out").expect("ex"),
            "the rewrite belongs in the FS store now"
        );
        assert!(
            !sqlite2.exists(&a, "h", "out").expect("ex"),
            "the stale primary copy must be gone, not shadowing the spilled one"
        );
        assert_eq!(read(&low, &a, "out"), vec![2u8; 256]);
        assert!(
            low.file_path(&a, "h", "out").is_some(),
            "the spilled blob is the key's only copy"
        );
    }

    /// A blob written across many small chunks that *cumulatively* exceed the
    /// threshold must spill: the running size decides, not the size of one write.
    #[test]
    fn spills_on_cumulative_size_across_chunks() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 100);
        let a = addr();

        let mut w = cache.writer(&a, "h", "blob").expect("writer");
        for _ in 0..20 {
            w.write_all(&[7u8; 10]).expect("chunk"); // 200 bytes total
        }
        w.commit().expect("commit");

        assert!(
            fs.exists(&a, "h", "blob").expect("ex"),
            "should have spilled"
        );
        assert!(!sqlite.exists(&a, "h", "blob").expect("ex"));
        assert_eq!(read(&cache, &a, "blob"), vec![7u8; 200]);
    }

    /// The manifest lands in the primary even when it exceeds the spill threshold,
    /// because GC finds revisions by their manifest there.
    #[test]
    fn manifest_always_in_primary_even_when_large() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 16);
        let a = addr();

        let big_manifest = vec![9u8; 1024]; // far over threshold
        // Both names: a revision an older heph also wrote has a v1 manifest,
        // and GC enumerates it through the primary as well.
        for name in MANIFESTS {
            write(&cache, &a, name, &big_manifest);

            assert!(sqlite.exists(&a, "h", name).expect("ex"), "{name}");
            assert!(!fs.exists(&a, "h", name).expect("ex"), "{name}");
            assert_eq!(read(&cache, &a, name), big_manifest, "{name}");
        }
    }

    /// `delete` removes a blob from whichever backend holds it, so GC, which does
    /// not know the backend, frees spilled blobs too.
    #[test]
    fn delete_reclaims_from_both_backends() {
        let dir = tempdir().expect("tempdir");
        let (cache, _sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        write(&cache, &a, "small", &[1u8; 16]);
        write(&cache, &a, "large", &[2u8; 256]);

        cache.delete(&a, "h", "small").expect("del small");
        cache.delete(&a, "h", "large").expect("del large");

        assert!(!cache.exists(&a, "h", "small").expect("ex"));
        assert!(!cache.exists(&a, "h", "large").expect("ex"));
        // FS revision dir pruned once its last blob is gone.
        assert!(!fs.exists(&a, "h", "large").expect("ex"));
    }

    /// A primary that cannot commit a delete, as on a full disk, does not keep
    /// the large blobs: unlinking them is what frees the space. The failure is
    /// still reported.
    #[test]
    fn a_failing_primary_does_not_keep_the_large_blobs() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();
        for name in ["batched", "single"] {
            write(&cache, &a, name, &[2u8; 256]);
            // A row of the same name, for the primary to fail on.
            write(sqlite.as_ref(), &a, name, &[1u8; 16]);
            assert!(sqlite.exists(&a, "h", name).expect("ex"), "barrier");
            assert!(fs.exists(&a, "h", name).expect("ex"));
        }
        rusqlite::Connection::open(dir.path().join("cache.db"))
            .expect("open")
            .execute_batch(
                "CREATE TRIGGER stuck BEFORE DELETE ON artifacts \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger");

        assert!(cache.delete_all(&a, "h", &["batched"]).is_err());
        assert!(cache.delete(&a, "h", "single").is_err());
        for name in ["batched", "single"] {
            assert!(!fs.exists(&a, "h", name).expect("ex"), "{name}");
            assert!(sqlite.exists(&a, "h", name).expect("ex"), "{name}");
        }
    }

    /// `delete_all` reaches both backends the same way, in one call each.
    #[test]
    fn delete_all_reclaims_from_both_backends() {
        let dir = tempdir().expect("tempdir");
        let (cache, sqlite, fs) = spill(dir.path(), 64);
        let a = addr();

        write(&cache, &a, "small", &[1u8; 16]);
        write(&cache, &a, "large", &[2u8; 256]);
        write(&cache, &a, "kept", &[3u8; 16]);

        cache
            .delete_all(&a, "h", &["small", "large"])
            .expect("delete_all");

        assert!(!sqlite.exists(&a, "h", "small").expect("ex"));
        assert!(!fs.exists(&a, "h", "large").expect("ex"));
        assert!(cache.exists(&a, "h", "kept").expect("ex"));
    }
}
