//! [`LocalCacheTmp`]: a mem-only [`LocalCache`] for `tmp`/uncacheable revisions.
//!
//! Uncacheable targets (and `--shell` runs) copy their outputs into a cache, so
//! that the artifacts outlive the sandbox. They use a unique `{hashin}_{nanos}`
//! key that no other run reads. In the durable SQLite cache, each such entry
//! would cost a WAL `INSERT` and a commit: about 10% of the CPU of a run where
//! everything else is cached.
//!
//! This store keeps each such entry in an in-memory map instead, within two
//! limits from the `tmp_cache` config:
//! - `per_entry_bytes`: an entry larger than this spills to the durable cache.
//! - `capacity_bytes`: an entry that would take the in-memory total over this
//!   spills to the durable cache. Nothing is evicted to make room.
//!
//! Reads of a spilled entry go to the durable cache, so a reader never misses.
//! An admitted entry is never evicted, unlike in the
//! [`LocalCacheMem`](super::local_cache_mem::LocalCacheMem) tier. It must stay
//! readable until the parent target that consumes it runs, which can be much
//! later in the same request. The map lives as long as the process. Tmp keys are
//! unique per run, so each run of an uncacheable target adds a revision, within
//! the capacity budget.

use crate::engine::local_cache::{EntryWriter, Existence, LocalCache, SizedReader, TargetStream};
use anyhow::{Context, Result};
use hcore::hartifactcontent;
use hmodel::htaddr::Addr;
use parking_lot::RwLock;
use rustc_hash::FxHashMap;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

type Key = (String, String, String);

/// The entry map and its byte total. The cache shares it with every open writer,
/// so that a writer can admit its entry on commit.
struct Store {
    map: RwLock<FxHashMap<Key, Arc<[u8]>>>,
    /// Bytes currently held in `map`. Reserved before insert, released on delete.
    used: AtomicU64,
    /// Per-entry size cap; larger entries spill to durable.
    per_entry_bytes: usize,
    /// Total in-memory budget; entries that would exceed it spill to durable.
    capacity_bytes: u64,
}

impl Store {
    /// Reserve `len` bytes against the capacity budget. Returns `true` (and
    /// reserves) if there was room, `false` if the caller must spill to durable.
    fn try_reserve(&self, len: u64) -> bool {
        let mut cur = self.used.load(Ordering::Relaxed);
        loop {
            if cur + len > self.capacity_bytes {
                return false;
            }
            match self.used.compare_exchange_weak(
                cur,
                cur + len,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }
}

pub struct LocalCacheTmp {
    /// Takes the entries over a limit, and answers for every entry not in memory.
    durable: Arc<dyn LocalCache>,
    store: Arc<Store>,
}

impl LocalCacheTmp {
    /// `per_entry_bytes` / `capacity_bytes` come from `tmp_cache` config
    /// (defaults 1 MiB / 64 MiB). Entries over either limit spill to `durable`.
    pub fn new(durable: Arc<dyn LocalCache>, per_entry_bytes: usize, capacity_bytes: u64) -> Self {
        Self {
            durable,
            store: Arc::new(Store {
                map: RwLock::new(FxHashMap::default()),
                used: AtomicU64::new(0),
                per_entry_bytes,
                capacity_bytes,
            }),
        }
    }

    fn key(addr: &Addr, hashin: &str, name: &str) -> Key {
        (addr.format(), hashin.to_string(), name.to_string())
    }

    /// The entries of a revision held in memory.
    fn resident_names(&self, addr_key: &str, hashin: &str) -> Vec<String> {
        self.store
            .map
            .read()
            .keys()
            .filter(|(a, h, _)| a == addr_key && h == hashin)
            .map(|(_, _, n)| n.clone())
            .collect()
    }

    /// Spill every entry of revision `(addr, hashin)` that this tier holds in
    /// memory to the durable cache, as for an entry over a limit. The manifest
    /// goes last, once the rest has landed, so a reader that finds it finds the
    /// rest. A revision with nothing in memory (it spilled already, or it is
    /// not a tmp revision) is left alone. Each entry stays readable during the
    /// spill and after an error: none leaves the map before all have landed.
    ///
    /// Callers hold `addr`'s gateway when [`is_resident`](Self::is_resident).
    /// Parks the thread on the cache's write queue: call it from a blocking job.
    ///
    /// The approval gate calls this on a notice input, so that another process
    /// can read it ([`crate::engine::approval`]). The key is unchanged, so the
    /// spilled revision is never a cache hit. Like any spilled tmp revision, it
    /// stays until `heph gc` trims the target or `heph clean` drops it.
    /// Returns how many entries moved.
    pub(crate) fn persist_revision(&self, addr: &Addr, hashin: &str) -> Result<usize> {
        let addr_key = addr.format();
        let names = self.resident_names(&addr_key, hashin);
        // A reader takes a manifest to mean that the revision is complete.
        let (manifests, blobs): (Vec<&String>, Vec<&String>) = names
            .iter()
            .partition(|n| crate::engine::local_cache::is_manifest_name(n));
        for batch in [blobs, manifests] {
            for name in &batch {
                let key = Self::key(addr, hashin, name);
                let Some(buf) = self.store.map.read().get(&key).cloned() else {
                    continue;
                };
                spill(&self.durable, addr, hashin, name, &buf)?;
            }
            // After the batch, so that its entries share the writer's
            // transactions. `commit` only queues, and a failed write is
            // reported nowhere else.
            for name in &batch {
                anyhow::ensure!(
                    self.durable
                        .exists(addr, hashin, name)
                        .with_context(|| format!("waiting for {name} of {addr} to be stored"))?,
                    "the local cache did not store {name} of {addr}: its write failed \
                     (is the disk full?)"
                );
            }
        }
        let mut map = self.store.map.write();
        for name in &names {
            if let Some(v) = map.remove(&Self::key(addr, hashin, name)) {
                self.store.used.fetch_sub(v.len() as u64, Ordering::Relaxed);
            }
        }
        Ok(names.len())
    }

    /// Whether any entry of revision `(addr, hashin)` is held in memory.
    pub(crate) fn is_resident(&self, addr: &Addr, hashin: &str) -> bool {
        !self.resident_names(&addr.format(), hashin).is_empty()
    }
}

/// Write `bytes` as entry `(addr, hashin, name)` of `durable`. Used for an entry
/// over the capacity at commit, and by [`LocalCacheTmp::persist_revision`].
fn spill(
    durable: &Arc<dyn LocalCache>,
    addr: &Addr,
    hashin: &str,
    name: &str,
    bytes: &[u8],
) -> Result<()> {
    let mut w = durable
        .writer(addr, hashin, name)
        .with_context(|| format!("open durable writer for tmp cache entry {name}"))?;
    w.write_all(bytes)
        .with_context(|| format!("spill tmp cache entry {name} to durable"))?;
    w.commit()
        .with_context(|| format!("commit spilled tmp cache entry {name}"))
}

impl LocalCache for LocalCacheTmp {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
        let key = Self::key(addr, hashin, name);
        if let Some(buf) = self.store.map.read().get(&key).cloned() {
            return Ok(SizedReader {
                size: buf.len() as u64,
                reader: Box::new(io::Cursor::new(buf.clone())),
                bytes: Some(buf),
            });
        }
        // A spilled entry is in the durable cache.
        self.durable.reader(addr, hashin, name)
    }

    fn read_now(&self, addr: &Addr, hashin: &str, name: &str) -> Option<Arc<[u8]>> {
        let key = Self::key(addr, hashin, name);
        let resident = self.store.map.read().get(&key).cloned();
        resident.or_else(|| self.durable.read_now(addr, hashin, name))
    }

    fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
        let key = Self::key(addr, hashin, name);
        // Drop any stale value before the write lands. Tmp keys are unique, so
        // there is one only if the same key is written twice.
        if let Some(v) = self.store.map.write().remove(&key) {
            self.store.used.fetch_sub(v.len() as u64, Ordering::Relaxed);
        }
        Ok(Box::new(TmpWriter {
            key,
            addr: addr.clone(),
            hashin: hashin.to_string(),
            name: name.to_string(),
            buf: Vec::new(),
            spilled: None,
            durable: Arc::clone(&self.durable),
            store: Arc::clone(&self.store),
        }))
    }

    /// Always declines, so an uncacheable revision is copied. This tier keeps its
    /// entries in memory, and a file must be read to get there, which is the copy
    /// that adoption avoids. Forwarding the entries big enough to spill to
    /// `durable` would work. But the decision to admit or spill would then be in
    /// two places, here and in [`TmpWriter`], and the two could come to differ.
    fn adopt_file(
        &self,
        _addr: &Addr,
        _hashin: &str,
        _name: &str,
        _src: &std::path::Path,
    ) -> Result<bool> {
        Ok(false)
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        let key = Self::key(addr, hashin, name);
        if self.store.map.read().contains_key(&key) {
            return Ok(true);
        }
        self.durable.exists(addr, hashin, name)
    }

    fn exists_durable(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        self.durable.exists_durable(addr, hashin, name)
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
        let key = Self::key(addr, hashin, name);
        // An admitted entry is committed when `TmpWriter` inserts it. It has no
        // write queue.
        if self.store.map.read().contains_key(&key) {
            return Ok(Existence::Committed(true));
        }
        // A spilled entry goes through the durable cache's write queue.
        self.durable.existence(addr, hashin, name)
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        let key = Self::key(addr, hashin, name);
        // Like `exists`. This map has no eviction, unlike the mem tier, so an
        // admitted entry stays readable from here until it is deleted or persisted.
        if self.store.map.read().contains_key(&key) {
            return Ok(true);
        }
        self.durable.exists_committed(addr, hashin, name)
    }

    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<u64>> {
        let key = Self::key(addr, hashin, name);
        if let Some(buf) = self.store.map.read().get(&key) {
            return Ok(Some(buf.len() as u64));
        }
        self.durable.stored_size(addr, hashin, name)
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
        let key = Self::key(addr, hashin, name);
        if let Some(v) = self.store.map.write().remove(&key) {
            self.store.used.fetch_sub(v.len() as u64, Ordering::Relaxed);
        }
        self.durable.delete(addr, hashin, name)
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        let key = Self::key(addr, hashin, name);
        if let Some(buf) = self.store.map.read().get(&key).cloned() {
            return Ok(Some(Box::new(io::Cursor::new(buf))));
        }
        self.durable.seekable_reader(addr, hashin, name)
    }

    fn list_targets(&self) -> Result<TargetStream> {
        // GC must not see the entries in memory: it collects only the revisions
        // of the durable cache.
        self.durable.list_targets()
    }

    fn list_target_entries(&self, addr: &Addr) -> Result<Vec<String>> {
        self.durable.list_target_entries(addr)
    }

    /// What is held in memory, then what spilled: an entry is in one of them.
    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
        let mut names = self.resident_names(&addr.format(), hashin);
        names.extend(self.durable.list_entry_names(addr, hashin)?);
        Ok(names)
    }

    /// An admitted entry lives only in `map` and has no file, so the answer is
    /// `None`. The durable cache answers for a spilled one. Checking the map first
    /// saves a `stat` on a path that cannot exist.
    ///
    /// **The path can become invalid.** The contract of [`Content::file_path`]
    /// says that the path stays valid while the artifact is alive, because the
    /// artifact holds a cache read guard. That does not hold here: `build_eresult`
    /// attaches no `GuardedArtifact` for an uncacheable target (`guard: None`), so
    /// *no lock is held on the addr* of a spilled tmp entry. GC lists its
    /// revision, so a concurrent `heph gc` can delete the blob while a consumer
    /// has the path. The consumer then gets `ENOENT`, an error and not wrong
    /// bytes. `reader` has the same limit. Do not write a consumer that holds a
    /// tmp path across an await and relies on the guard.
    ///
    /// [`Content::file_path`]: hcore::hartifactcontent::Content::file_path
    fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<std::path::PathBuf> {
        let key = Self::key(addr, hashin, name);
        if self.store.map.read().contains_key(&key) {
            return None;
        }
        self.durable.file_path(addr, hashin, name)
    }
}

/// Writer that buffers in memory and publishes on commit. It spills to the
/// durable cache when the stream exceeds the per-entry cap, or (on commit) when
/// admitting the buffered entry would exceed the capacity budget. When it is
/// dropped without a commit, the buffer is discarded, and the durable writer of a
/// spilled stream discards its bytes too. So an abandoned write never lands.
struct TmpWriter {
    key: Key,
    addr: Addr,
    hashin: String,
    name: String,
    buf: Vec<u8>,
    spilled: Option<Box<dyn EntryWriter>>,
    durable: Arc<dyn LocalCache>,
    store: Arc<Store>,
}

impl TmpWriter {
    /// Open the durable writer and flush the buffered bytes into it.
    fn begin_spill(&mut self) -> io::Result<&mut Box<dyn EntryWriter>> {
        let mut w = self
            .durable
            .writer(&self.addr, &self.hashin, &self.name)
            .map_err(io::Error::other)?;
        w.write_all(&self.buf)?;
        self.buf = Vec::new();
        Ok(self.spilled.insert(w))
    }
}

impl io::Write for TmpWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        if let Some(w) = self.spilled.as_mut() {
            return w.write(data);
        }
        if self.buf.len() + data.len() > self.store.per_entry_bytes {
            // Crossed the per-entry cap mid-stream: spill what we have and
            // forward this chunk to the durable writer.
            let w = self.begin_spill()?;
            return w.write(data);
        }
        self.buf.extend_from_slice(data);
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self.spilled.as_mut() {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

impl EntryWriter for TmpWriter {
    fn commit(mut self: Box<Self>) -> Result<()> {
        // The durable writer has all the bytes of a spilled stream, so committing
        // it commits the entry.
        if let Some(w) = self.spilled.take() {
            return w
                .commit()
                .with_context(|| format!("commit spilled tmp cache entry {}", self.name));
        }
        let len = self.buf.len() as u64;
        if self.store.try_reserve(len) {
            let arc: Arc<[u8]> = Arc::from(std::mem::take(&mut self.buf));
            self.store.map.write().insert(self.key.clone(), arc);
            return Ok(());
        }
        // Over the capacity budget: spill to durable instead of mem.
        spill(
            &self.durable,
            &self.addr,
            &self.hashin,
            &self.name,
            &self.buf,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::local_cache::NotFoundError;
    use std::io::{Read, Write};

    /// A durable backend that records every write, so that a test can check
    /// whether a tmp write reached durable storage.
    #[derive(Default)]
    struct RecordingCache {
        store: Arc<RwLock<FxHashMap<Key, Arc<[u8]>>>>,
        /// Counts `file_path` delegations, so a test can assert the tmp tier
        /// answered from its own map instead of asking.
        file_path_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct RecordingWriter {
        key: Key,
        buf: Vec<u8>,
        store: Arc<RwLock<FxHashMap<Key, Arc<[u8]>>>>,
    }
    impl io::Write for RecordingWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(data);
            Ok(data.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    impl EntryWriter for RecordingWriter {
        fn commit(mut self: Box<Self>) -> Result<()> {
            self.store
                .write()
                .insert(self.key.clone(), Arc::from(std::mem::take(&mut self.buf)));
            Ok(())
        }
    }

    impl LocalCache for RecordingCache {
        fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
            let key = (addr.format(), hashin.to_string(), name.to_string());
            match self.store.read().get(&key).cloned() {
                Some(buf) => Ok(SizedReader {
                    size: buf.len() as u64,
                    reader: Box::new(io::Cursor::new(buf.clone())),
                    bytes: Some(buf),
                }),
                None => Err(anyhow::anyhow!(NotFoundError)),
            }
        }
        fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
            Ok(Box::new(RecordingWriter {
                key: (addr.format(), hashin.to_string(), name.to_string()),
                buf: Vec::new(),
                store: Arc::clone(&self.store),
            }))
        }
        fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
            let key = (addr.format(), hashin.to_string(), name.to_string());
            Ok(self.store.read().contains_key(&key))
        }
        // A commit writes to the map at once, so there is no queue.
        fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
            Ok(Existence::Committed(self.exists(addr, hashin, name)?))
        }
        fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
            // Commits inline: nothing to distinguish from `exists`.
            self.exists(addr, hashin, name)
        }
        fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
            let key = (addr.format(), hashin.to_string(), name.to_string());
            self.store.write().remove(&key);
            Ok(())
        }
        fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
            let addr = addr.format();
            let g = self.store.read();
            let names = g.keys().filter(|k| k.0 == addr && k.1 == hashin);
            Ok(names.map(|k| k.2.clone()).collect())
        }
        /// Answers a path for *any* key, also one it does not hold, unlike a real
        /// backend. If the tmp tier delegated for an entry in memory, a test would
        /// see `Some`.
        fn file_path(&self, _a: &Addr, _h: &str, name: &str) -> Option<std::path::PathBuf> {
            self.file_path_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Some(std::path::PathBuf::from("/durable").join(name))
        }
    }

    fn addr() -> Addr {
        hmodel::htaddr::parse_addr("//pkg:t").expect("addr")
    }

    fn write_all(cache: &dyn LocalCache, a: &Addr, h: &str, n: &str, bytes: &[u8]) {
        let mut w = cache.writer(a, h, n).expect("writer");
        w.write_all(bytes).expect("write");
        w.commit().expect("commit");
    }

    fn read_all(cache: &dyn LocalCache, a: &Addr, h: &str, n: &str) -> Vec<u8> {
        let sized = cache.reader(a, h, n).expect("reader");
        let mut out = Vec::new();
        sized
            .reader
            .take(sized.size)
            .read_to_end(&mut out)
            .expect("read");
        out
    }

    fn durable_has(durable: &RecordingCache, a: &Addr, h: &str, n: &str) -> bool {
        durable
            .store
            .read()
            .contains_key(&(a.format(), h.to_string(), n.to_string()))
    }

    /// A durable write can be lost without an error, as in a batch that the sqlite
    /// writer failed to commit. The persist then fails. Every entry is still served
    /// from memory, no manifest names a blob that is not there, and trying again
    /// stores the whole revision.
    #[test]
    fn a_revision_whose_write_is_lost_stays_in_memory() {
        use crate::engine::local_cache::MANIFEST_CURRENT;
        use crate::engine::local_cache_test_double::ForwardingCache;
        use std::sync::atomic::AtomicBool;

        let entries = [
            ("a", b"aaa".as_slice()),
            ("b", b"bbb"),
            (MANIFEST_CURRENT, b"names a and b"),
        ];
        for lost in ["b", MANIFEST_CURRENT] {
            let durable = Arc::new(RecordingCache::default());
            let losing = Arc::new(AtomicBool::new(true));
            let lossy = ForwardingCache::new(durable.clone() as Arc<dyn LocalCache>).loses_write({
                let losing = Arc::clone(&losing);
                move |_, _, name| name == lost && losing.load(Ordering::SeqCst)
            });
            let tmp = LocalCacheTmp::new(Arc::new(lossy), 1024, 1024 * 1024);
            let a = addr();
            for (name, bytes) in entries {
                write_all(&tmp, &a, "h_1", name, bytes);
            }

            let e = tmp.persist_revision(&a, "h_1").expect_err("a lost write");
            assert!(format!("{e:#}").contains("did not store"), "{e:#}");
            assert_eq!(
                tmp.resident_names(&a.format(), "h_1").len(),
                entries.len(),
                "an entry left memory, {lost} lost"
            );
            for (name, bytes) in entries {
                assert_eq!(read_all(&tmp, &a, "h_1", name), bytes, "{lost} lost");
            }
            assert!(!durable_has(&durable, &a, "h_1", MANIFEST_CURRENT));

            losing.store(false, Ordering::SeqCst);
            let moved = tmp.persist_revision(&a, "h_1").expect("tried again");
            assert_eq!(moved, entries.len());
            assert!(!tmp.is_resident(&a, "h_1"));
            for (name, bytes) in entries {
                assert_eq!(read_all(&*durable, &a, "h_1", name), bytes);
            }
        }
    }

    #[test]
    fn small_entry_stays_in_mem_and_skips_durable() {
        let durable = Arc::new(RecordingCache::default());
        // per-entry 1 KiB, capacity 1 MiB
        let tmp = LocalCacheTmp::new(durable.clone(), 1024, 1024 * 1024);
        let a = addr();

        write_all(&tmp, &a, "h_1", "out", b"hello");

        assert_eq!(read_all(&tmp, &a, "h_1", "out"), b"hello");
        assert!(tmp.exists(&a, "h_1", "out").unwrap());
        assert!(durable.store.read().is_empty());
    }

    /// An admitted entry lives only in the map and has no file, so its answer is
    /// `None`. A spilled one is an ordinary durable blob and must give the durable
    /// backend's path. Without this, a consumer never opens an artifact of an
    /// uncacheable target directly, however large it is.
    ///
    /// The durable double answers `Some` for *every* key, also for one it does not
    /// hold. A real backend has no file for an entry in memory either, so with one
    /// the first assertion would pass even if this tier always delegated.
    #[test]
    fn file_path_answers_only_for_spilled_entries() {
        let durable = Arc::new(RecordingCache::default());
        let calls = Arc::clone(&durable.file_path_calls);
        // per-entry cap of 8 bytes: the short entry stays in mem, the 64-byte
        // one spills.
        let tmp = LocalCacheTmp::new(durable, 8, 1024 * 1024);
        let a = addr();

        write_all(&tmp, &a, "h_m", "out", b"hi");
        assert!(
            tmp.file_path(&a, "h_m", "out").is_none(),
            "mem-resident tmp entry has no file on disk, whatever durable would say"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "a resident entry must be answered locally, not delegated"
        );

        let big = vec![7u8; 64];
        write_all(&tmp, &a, "h_s", "out", &big);
        assert_eq!(
            tmp.file_path(&a, "h_s", "out"),
            Some(std::path::PathBuf::from("/durable/out")),
            "a spilled entry must expose the durable backend's path"
        );
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 1);
    }

    #[test]
    fn oversized_entry_spills_to_durable() {
        let durable = Arc::new(RecordingCache::default());
        let tmp = LocalCacheTmp::new(durable.clone(), 8, 1024 * 1024);
        let a = addr();

        let big = vec![7u8; 64];
        write_all(&tmp, &a, "h_2", "out", &big);

        let key = (a.format(), "h_2".to_string(), "out".to_string());
        assert!(!tmp.store.map.read().contains_key(&key));
        assert!(durable_has(&durable, &a, "h_2", "out"));
        assert_eq!(read_all(&tmp, &a, "h_2", "out"), big);
    }

    #[test]
    fn over_capacity_entry_spills_to_durable() {
        let durable = Arc::new(RecordingCache::default());
        // per-entry generous, but total budget only 16 bytes.
        let tmp = LocalCacheTmp::new(durable.clone(), 1024, 16);
        let a = addr();

        // The first 10-byte entry fits the 16-byte budget and stays in memory.
        write_all(&tmp, &a, "h_a", "out", &[1u8; 10]);
        assert!(
            tmp.store
                .map
                .read()
                .contains_key(&(a.format(), "h_a".into(), "out".into()))
        );
        assert!(!durable_has(&durable, &a, "h_a", "out"));

        // The second would exceed it and spills to durable.
        write_all(&tmp, &a, "h_b", "out", &[2u8; 10]);
        assert!(
            !tmp.store
                .map
                .read()
                .contains_key(&(a.format(), "h_b".into(), "out".into()))
        );
        assert!(durable_has(&durable, &a, "h_b", "out"));
        // Both still readable.
        assert_eq!(read_all(&tmp, &a, "h_a", "out"), [1u8; 10]);
        assert_eq!(read_all(&tmp, &a, "h_b", "out"), [2u8; 10]);
    }

    #[test]
    fn delete_frees_budget() {
        let durable = Arc::new(RecordingCache::default());
        let tmp = LocalCacheTmp::new(durable.clone(), 1024, 16);
        let a = addr();

        write_all(&tmp, &a, "h_a", "out", &[1u8; 10]);
        assert!(tmp.exists(&a, "h_a", "out").unwrap());

        // Deleting frees the 10 bytes back to the budget.
        tmp.delete(&a, "h_a", "out").unwrap();
        assert!(!tmp.exists(&a, "h_a", "out").unwrap());

        // So a new 10-byte entry fits in memory.
        write_all(&tmp, &a, "h_c", "out", &[3u8; 10]);
        assert!(
            tmp.store
                .map
                .read()
                .contains_key(&(a.format(), "h_c".into(), "out".into()))
        );
        assert!(!durable_has(&durable, &a, "h_c", "out"));
    }
}
