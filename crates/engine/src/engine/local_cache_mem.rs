use crate::engine::cache_codec::LocalName;
use crate::engine::local_cache::{
    EntryWriter, Existence, LocalCache, SizedReader, StampedEntry, TargetStream,
};
use anyhow::{Context, Result};
use hcore::hartifactcontent;
use hmodel::htaddr::Addr;
use quick_cache::sync::Cache;
use quick_cache::{Equivalent, Weighter};
use std::io;
use std::sync::Arc;

/// An entry's key: the target, its input hash and the blob name. Built only to
/// insert; lookups use [`KeyRef`].
type Key = (Addr, String, String);

/// A borrowed [`Key`], so a lookup allocates nothing. It must hash exactly as
/// the tuple does, which the derive gives: the fields in order, and `&str`
/// hashes as `String`. `Addr` compares by its interned pointer, so equality is
/// equality of the address's parts.
#[derive(Hash)]
struct KeyRef<'a>(&'a Addr, &'a str, &'a str);

impl Equivalent<Key> for KeyRef<'_> {
    fn equivalent(&self, key: &Key) -> bool {
        *self.0 == key.0 && self.1 == key.1 && self.2 == key.2
    }
}

#[derive(Clone)]
struct ByteWeighter;

impl Weighter<Key, Arc<[u8]>> for ByteWeighter {
    fn weight(&self, _key: &Key, val: &Arc<[u8]>) -> u64 {
        val.len() as u64
    }
}

pub struct LocalCacheMem {
    inner: Arc<dyn LocalCache>,
    cache: Cache<Key, Arc<[u8]>, ByteWeighter>,
    per_entry_bytes: usize,
}

impl LocalCacheMem {
    pub fn new(inner: Arc<dyn LocalCache>, per_entry_bytes: usize, capacity_bytes: u64) -> Self {
        // Rough item-slot estimate; quick_cache uses it to size internal shards.
        let est_items = (capacity_bytes / per_entry_bytes.max(1) as u64).max(16) as usize;
        Self {
            inner,
            cache: Cache::with_weighter(est_items, capacity_bytes, ByteWeighter),
            per_entry_bytes,
        }
    }

    /// The resident entry for a key, without bumping its recency: a presence or
    /// size check is not a use.
    fn resident(&self, addr: &Addr, hashin: &str, name: &str) -> Option<Arc<[u8]>> {
        self.cache.peek(&KeyRef(addr, hashin, name))
    }

    /// Make `buf` the key's resident entry; the one place a [`Key`] is built.
    fn insert(&self, addr: &Addr, hashin: &str, name: &str, buf: Arc<[u8]>) {
        self.cache
            .insert((addr.clone(), hashin.to_string(), name.to_string()), buf);
    }
}

/// Only an entry whose name stands for its bytes forever is kept
/// ([`LocalName::is_identity`]). Another process can replace a manifest, or a
/// blob under an older heph's name, and nothing tells this tier: a resident
/// copy would go on answering for what the durable tier no longer holds. Those
/// are always read from the inner backend.
impl LocalCache for LocalCacheMem {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
        // Never resident: what inserts, here and in `read_now`, asks the same.
        if !LocalName::parse(name).is_identity() {
            return self.inner.reader(addr, hashin, name);
        }
        // Hit: skip the inner backend entirely.
        if let Some(buf) = self.cache.get(&KeyRef(addr, hashin, name)) {
            let size = buf.len() as u64;
            return Ok(SizedReader {
                size,
                reader: Box::new(io::Cursor::new(buf.clone())),
                bytes: Some(buf),
            });
        }

        // Miss: ask inner. Size is reported up front by the trait contract.
        let sized = self.inner.reader(addr, hashin, name)?;

        // Too big to cache: pass straight through, no buffering.
        if sized.size > self.per_entry_bytes as u64 {
            return Ok(sized);
        }

        // Fast path: inner already produced an in-memory buffer (e.g. SQLite
        // inline-read path). Cache the Arc directly, no drain.
        if let Some(arc) = sized.bytes.clone() {
            self.insert(addr, hashin, name, arc);
            return Ok(sized);
        }

        // Streaming path: drain into Arc<[u8]>, populate cache, hand back a Cursor.
        let size_usize = sized.size as usize;
        let mut buf: Vec<u8> = Vec::with_capacity(size_usize);
        let mut rdr = sized.reader;
        io::copy(&mut rdr, &mut buf).with_context(|| format!("draining {name} into mem cache"))?;
        let arc: Arc<[u8]> = Arc::from(buf);
        self.insert(addr, hashin, name, arc.clone());
        Ok(SizedReader {
            size: arc.len() as u64,
            reader: Box::new(io::Cursor::new(arc.clone())),
            bytes: Some(arc),
        })
    }

    fn read_now(&self, addr: &Addr, hashin: &str, name: &str) -> Option<Arc<[u8]>> {
        if let Some(buf) = self.cache.get(&KeyRef(addr, hashin, name)) {
            return Some(buf);
        }
        let buf = self.inner.read_now(addr, hashin, name)?;
        if LocalName::parse(name).is_identity() && buf.len() <= self.per_entry_bytes {
            self.insert(addr, hashin, name, buf.clone());
        }
        Some(buf)
    }

    fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
        // Invalidate before forwarding, at open rather than at commit. A reader
        // arriving after this point misses the mem cache and falls through to the
        // inner backend, which is responsible for its own read-after-write
        // ordering (e.g. LocalCacheSQLite's PendingTracker).
        self.cache.remove(&KeyRef(addr, hashin, name));
        self.inner.writer(addr, hashin, name)
    }

    /// [`writer`](Self::writer)'s invalidation, then the inner tier's.
    fn writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        written_at: Option<i64>,
    ) -> Result<Box<dyn EntryWriter>> {
        self.cache.remove(&KeyRef(addr, hashin, name));
        self.inner.writer_at(addr, hashin, name, written_at)
    }

    /// Never answered from memory, nor does it fill it: the write time lives
    /// with the inner tier, and this tier's copy may be of another write.
    fn read_stamped(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<StampedEntry>> {
        self.inner.read_stamped(addr, hashin, name)
    }

    /// Forwarded, so the tier below can still take the file — but only after the
    /// same invalidation `writer` does, and at the same point: before the new
    /// bytes land, so a reader arriving mid-adopt misses here and falls through
    /// to the inner backend rather than being served the superseded copy. A
    /// declined adoption evicted an entry the `writer` call right behind it would
    /// have evicted anyway.
    fn adopt_file(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        src: &std::path::Path,
    ) -> Result<bool> {
        self.cache.remove(&KeyRef(addr, hashin, name));
        self.inner.adopt_file(addr, hashin, name, src)
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        if self.resident(addr, hashin, name).is_some() {
            return Ok(true);
        }
        self.inner.exists(addr, hashin, name)
    }

    fn exists_durable(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        self.inner.exists_durable(addr, hashin, name)
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
        // Must mirror `exists`, not just delegate. A resident entry is readable
        // from this tier alone, and the durable row behind it can disappear
        // without this process's `writer`/`delete` seeing it — another `heph`
        // GC'ing the shared sqlite DB. Delegating blind would then answer absent
        // for a key `exists` (and `reader`) still serve, and
        // `artifacts_from_manifest` would silently degrade a hit to a rebuild.
        if self.resident(addr, hashin, name).is_some() {
            return Ok(Existence::Committed(true));
        }
        self.inner.existence(addr, hashin, name)
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        // Mirrors `exists`/`existence`, peek included: a resident entry is
        // served by `reader` from this tier alone, so it is committed as far as
        // any caller is concerned, whatever the durable backend's queue says.
        if self.resident(addr, hashin, name).is_some() {
            return Ok(true);
        }
        self.inner.exists_committed(addr, hashin, name)
    }

    /// Forwarded rather than defaulted: the default's `reader` would drain a
    /// large blob into this tier only to measure it. A resident entry holds the
    /// stored bytes verbatim, so its length answers without the inner backend.
    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<u64>> {
        if let Some(buf) = self.resident(addr, hashin, name) {
            return Ok(Some(buf.len() as u64));
        }
        self.inner.stored_size(addr, hashin, name)
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
        self.cache.remove(&KeyRef(addr, hashin, name));
        self.inner.delete(addr, hashin, name)
    }

    fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        for name in names {
            self.cache.remove(&KeyRef(addr, hashin, name));
        }
        self.inner.delete_all(addr, hashin, names)
    }

    fn queue_delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        for name in names {
            self.cache.remove(&KeyRef(addr, hashin, name));
        }
        self.inner.queue_delete_all(addr, hashin, names)
    }

    fn list_targets(&self) -> Result<TargetStream> {
        // Enumeration is authoritative at the durable backend; the mem layer
        // only fronts reads, so delegate.
        self.inner.list_targets()
    }

    fn list_target_entries(&self, addr: &Addr) -> Result<Vec<String>> {
        self.inner.list_target_entries(addr)
    }

    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
        self.inner.list_entry_names(addr, hashin)
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        // Cache hit: serve a Cursor over the cached Arc<[u8]>. Read+Seek+Send.
        if let Some(buf) = self.cache.get(&KeyRef(addr, hashin, name)) {
            return Ok(Some(Box::new(io::Cursor::new(buf))));
        }
        // Miss: delegate. Inner cache (SQLite) returns a connection-bound
        // blob; FS cache returns a File. We don't populate the mem cache
        // here — FUSE reads are random-access and may target only a
        // fraction of the artifact, so draining the whole blob would waste
        // memory. The next `reader()` call will populate the cache for
        // streaming consumers.
        self.inner.seekable_reader(addr, hashin, name)
    }

    /// Delegated unconditionally, unlike every other read path here: this tier
    /// only *fronts* reads — `writer` forwards to the durable backend — so a
    /// resident entry is a copy of a durable one, never the only copy. Residency
    /// therefore cannot answer "is there a file?", and delegating is not an
    /// optimization to skip but the only way to get the answer.
    ///
    /// It is not free. Under the production stack `inner` is [`LocalCacheSpill`],
    /// which goes straight to the FS blob store, so this costs one `stat` that
    /// misses for anything under the spill threshold — i.e. for every entry this
    /// tier can hold. Paid on the seam hand-off path only, and worth it against
    /// naming a file that is not there.
    ///
    /// The two tiers are disjoint *while* `per_entry_bytes` ≤ the spill
    /// threshold (16 KiB vs 8 MiB by default) — both user-tunable, with nothing
    /// enforcing the ordering. Above that an entry is both mem-resident and an FS
    /// file, and `reader` (the mem copy) and `file_path` (the file) become two
    /// sources for one key.
    ///
    /// [`LocalCacheSpill`]: crate::engine::local_cache_spill::LocalCacheSpill
    fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<std::path::PathBuf> {
        self.inner.file_path(addr, hashin, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::local_cache::NotFoundError;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// In-memory LocalCache backing used to instrument call counts.
    /// Internals are wrapped in Arcs so writer closures can capture them
    /// without needing back-references to the outer cache.
    /// The double's own key, by formatted address like the durable backends.
    type StoreKey = (String, String, String);

    #[derive(Default, Clone)]
    struct CountingCache {
        store: Arc<Mutex<HashMap<StoreKey, Vec<u8>>>>,
        reader_calls: Arc<AtomicUsize>,
        writer_calls: Arc<AtomicUsize>,
        delete_calls: Arc<AtomicUsize>,
        delete_all_calls: Arc<AtomicUsize>,
        exists_calls: Arc<AtomicUsize>,
    }

    impl CountingCache {
        fn key(addr: &Addr, hashin: &str, name: &str) -> StoreKey {
            (addr.format(), hashin.to_string(), name.to_string())
        }
    }

    struct VecWriter {
        store: Arc<Mutex<HashMap<StoreKey, Vec<u8>>>>,
        key: StoreKey,
        buf: Vec<u8>,
    }

    impl io::Write for VecWriter {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl EntryWriter for VecWriter {
        fn commit(mut self: Box<Self>) -> Result<()> {
            self.store
                .lock()
                .insert(self.key.clone(), std::mem::take(&mut self.buf));
            Ok(())
        }
    }

    /// A name this tier keeps.
    const K: &str = "v3.g0123456789abcdef.out_k.tar.zst";
    /// Another.
    const K2: &str = "v3.g0123456789abcdef.out_k2.tar.zst";

    impl LocalCache for CountingCache {
        fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
            let addr = addr.format();
            let g = self.store.lock();
            let names = g.keys().filter(|k| k.0 == addr && k.1 == hashin);
            Ok(names.map(|k| k.2.clone()).collect())
        }
        fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
            self.reader_calls.fetch_add(1, Ordering::Relaxed);
            let key = CountingCache::key(addr, hashin, name);
            let g = self.store.lock();
            match g.get(&key) {
                None => Err(anyhow::anyhow!(NotFoundError)),
                Some(v) => {
                    let size = v.len() as u64;
                    Ok(SizedReader {
                        size,
                        reader: Box::new(io::Cursor::new(v.clone())),
                        bytes: None,
                    })
                }
            }
        }

        fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
            self.writer_calls.fetch_add(1, Ordering::Relaxed);
            let key = CountingCache::key(addr, hashin, name);
            Ok(Box::new(VecWriter {
                store: self.store.clone(),
                key,
                buf: Vec::new(),
            }))
        }

        fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
            self.exists_calls.fetch_add(1, Ordering::Relaxed);
            let key = CountingCache::key(addr, hashin, name);
            Ok(self.store.lock().contains_key(&key))
        }

        // In-memory map, committed the instant the writer drops.
        fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
            Ok(Existence::Committed(self.exists(addr, hashin, name)?))
        }

        fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
            // Commits inline, so the committed answer is just `exists`. Counted
            // the same way, so a probe through either name is visible.
            self.exists(addr, hashin, name)
        }

        fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
            self.delete_calls.fetch_add(1, Ordering::Relaxed);
            let key = CountingCache::key(addr, hashin, name);
            self.store.lock().remove(&key);
            Ok(())
        }

        fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
            self.delete_all_calls.fetch_add(1, Ordering::Relaxed);
            for name in names {
                self.store
                    .lock()
                    .remove(&CountingCache::key(addr, hashin, name));
            }
            Ok(())
        }

        fn seekable_reader(
            &self,
            addr: &Addr,
            hashin: &str,
            name: &str,
        ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
            let key = CountingCache::key(addr, hashin, name);
            let g = self.store.lock();
            match g.get(&key) {
                None => Err(anyhow::anyhow!(NotFoundError)),
                Some(v) => Ok(Some(Box::new(io::Cursor::new(v.clone())))),
            }
        }
    }

    fn make_addr() -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "tgt".to_string(),
            Default::default(),
        )
    }

    fn drain(mut r: Box<dyn io::Read>) -> Vec<u8> {
        let mut out = Vec::new();
        r.read_to_end(&mut out).expect("read");
        out
    }

    fn write_blob(cache: &dyn LocalCache, addr: &Addr, name: &str, data: &[u8]) {
        let mut w = cache.writer(addr, "h1", name).expect("writer");
        w.write_all(data).expect("write");
        w.commit().expect("commit");
    }

    /// This tier sits at the top of the cacheable stack, so a method left to the
    /// trait default here is that method switched off for every cached artifact
    /// in the product. It only *fronts* reads — writes go straight through — so
    /// whether a durable file exists is the durable backend's question, and
    /// residency must not change the answer.
    #[test]
    fn file_path_delegates_to_the_durable_backend() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inner = Arc::new(
            crate::engine::local_cache_fs::LocalCacheFS::new(dir.path().join("blobs")).expect("fs"),
        );
        let dec = LocalCacheMem::new(inner, 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"blob bytes");
        // Read once so the entry is mem-resident; the answer must not change.
        assert_eq!(
            drain(dec.reader(&addr, "h1", K).expect("read").reader),
            b"blob bytes"
        );

        let path = dec
            .file_path(&addr, "h1", K)
            .expect("durable backend has a file for this blob");
        assert_eq!(std::fs::read(&path).expect("read"), b"blob bytes");
    }

    /// An adopted blob arrives without passing through `writer`, so this tier's
    /// invalidation has to hang off `adopt_file` too. Miss it and a key that was
    /// read once keeps serving the bytes it had before the rewrite, from memory,
    /// for the life of the process.
    #[test]
    fn adopt_invalidates_the_resident_entry() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inner = Arc::new(
            crate::engine::local_cache_fs::LocalCacheFS::new(dir.path().join("blobs")).expect("fs"),
        );
        let dec = LocalCacheMem::new(inner, 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"before");
        // Read it in, so the stale bytes are resident and would shadow.
        assert_eq!(
            drain(dec.reader(&addr, "h1", K).expect("read").reader),
            b"before"
        );

        let src = dir.path().join("after.tar");
        std::fs::write(&src, b"after").expect("write src");
        assert!(
            dec.adopt_file(&addr, "h1", K, &src).expect("adopt"),
            "the fs backend below takes the file"
        );

        assert_eq!(
            drain(dec.reader(&addr, "h1", K).expect("read").reader),
            b"after"
        );
    }

    #[test]
    fn hit_skips_inner_after_first_read() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"hello");

        // First read: miss → inner called once.
        let r = dec.reader(&addr, "h1", K).expect("first read");
        assert_eq!(r.size, 5);
        assert_eq!(drain(r.reader), b"hello");
        assert_eq!(inner.reader_calls.load(Ordering::Relaxed), 1);

        // Second read: hit → inner not called again.
        let r = dec.reader(&addr, "h1", K).expect("second read");
        assert_eq!(drain(r.reader), b"hello");
        assert_eq!(inner.reader_calls.load(Ordering::Relaxed), 1);
    }

    /// The key holds the `Addr` and lookups borrow one, so an address built
    /// again from the same parts (a separate `Addr::new`, as each request does)
    /// must find the entry: equal by interning, and hashing the same as the
    /// stored key. A different address or hashin must not.
    #[test]
    fn a_rebuilt_addr_hits_the_entry_another_wrote() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        write_blob(&dec, &make_addr(), K, b"hello");
        drain(dec.reader(&make_addr(), "h1", K).expect("fill").reader);
        assert_eq!(inner.reader_calls.load(Ordering::Relaxed), 1);

        let again = make_addr();
        let r = dec.reader(&again, "h1", K).expect("hit");
        assert_eq!(drain(r.reader), b"hello");
        assert_eq!(
            inner.reader_calls.load(Ordering::Relaxed),
            1,
            "a rebuilt, equal addr must hit the mem tier"
        );
        assert_eq!(dec.stored_size(&again, "h1", K).expect("size"), Some(5));
        assert!(dec.resident(&again, "h1", K).is_some());

        let other = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "other".to_string(),
            Default::default(),
        );
        assert!(dec.resident(&other, "h1", K).is_none());
        assert!(dec.resident(&again, "h2", K).is_none());
        assert!(dec.resident(&again, "h1", K2).is_none());
    }

    #[test]
    fn miss_too_big_does_not_populate() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 8, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"0123456789"); // 10 bytes > 8

        let _ = drain(dec.reader(&addr, "h1", K).expect("first read").reader);
        let _ = drain(dec.reader(&addr, "h1", K).expect("second read").reader);

        // Both reads fall through to inner — no caching.
        assert_eq!(inner.reader_calls.load(Ordering::Relaxed), 2);
    }

    // FUSE sandbox path needs random-access reads; LocalCacheMem must
    // expose seekable_reader for both cache hits (Cursor over the cached
    // Arc<[u8]>) and misses (passthrough to inner). Regression: if it
    // defaults to None, the bridge can't mount and `fuse: on` errors with
    // "no seekable reader" even when the underlying backend supports it.
    #[test]
    fn seekable_reader_serves_cache_hit() {
        use std::io::{Read, Seek, SeekFrom};
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"0123456789");
        // Prime the mem cache with a regular read.
        let _ = drain(dec.reader(&addr, "h1", K).expect("first read").reader);
        let inner_before = inner.reader_calls.load(Ordering::Relaxed);

        let mut sk = dec
            .seekable_reader(&addr, "h1", K)
            .expect("ok")
            .expect("some");
        sk.seek(SeekFrom::Start(4)).expect("seek");
        let mut buf = [0u8; 3];
        sk.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"456");
        // Hit: inner not consulted.
        assert_eq!(inner.reader_calls.load(Ordering::Relaxed), inner_before);
    }

    #[test]
    fn seekable_reader_delegates_on_miss() {
        use std::io::{Read, Seek, SeekFrom};
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"abcdef");
        // No prior reader() call — cache cold.
        let mut sk = dec
            .seekable_reader(&addr, "h1", K)
            .expect("ok")
            .expect("some");
        sk.seek(SeekFrom::Start(3)).expect("seek");
        let mut buf = [0u8; 3];
        sk.read_exact(&mut buf).expect("read");
        assert_eq!(&buf, b"def");
    }

    #[test]
    fn writer_invalidates_cache() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"A");
        let r = dec.reader(&addr, "h1", K).expect("rA");
        assert_eq!(drain(r.reader), b"A"); // populates

        // Overwrite — must invalidate.
        write_blob(&dec, &addr, K, b"BB");

        let r = dec.reader(&addr, "h1", K).expect("rB");
        assert_eq!(drain(r.reader), b"BB");
    }

    /// Through the tiers as an engine stacks them: one that answered with the trait's default would
    /// make a thread for each small artifact that a plugin reads.
    #[test]
    fn every_tier_gives_a_small_entry_now() {
        use crate::engine::local_cache_fs::LocalCacheFS;
        use crate::engine::local_cache_spill::LocalCacheSpill;
        use crate::engine::local_cache_sqlite::LocalCacheSQLite;
        use crate::engine::local_cache_tmp::LocalCacheTmp;

        let dir = tempfile::tempdir().expect("tempdir");
        let sqlite = LocalCacheSQLite::with_pipe_limit(dir.path().join("cache.db"), 1024, 4);
        let fs = LocalCacheFS::new(dir.path().join("blobs")).expect("fs");
        let sqlite = Arc::new(sqlite.expect("sqlite"));
        let spill = Arc::new(LocalCacheSpill::new(sqlite, Arc::new(fs), 128 * 1024));
        let mem = Arc::new(LocalCacheMem::new(spill.clone(), 1024, 1024 * 1024));
        let tmp = LocalCacheTmp::new(mem.clone(), 100, 1024 * 1024);
        let addr = make_addr();
        for (at, name, len, now, stays) in [
            ("in the tmp tier", K, 100, true, false),
            ("in sqlite", K, 1024, true, true),
            ("in sqlite, replaceable", "out_k.tar", 1024, true, false),
            ("streamed out of sqlite", K, 1025, false, false),
            ("in a file", K, 200 * 1024, false, false),
        ] {
            let data = vec![7; len];
            write_blob(&tmp, &addr, name, &data);
            if len > 100 {
                // Its write has landed, and a connection is open.
                assert!(spill.reader(&addr, "h1", name).is_ok(), "{at}");
            }
            let read = tmp.read_now(&addr, "h1", name);
            assert_eq!(read.is_some(), now, "{at}");
            assert!(read.is_none_or(|read| *read == *data), "{at}");
            assert_eq!(mem.resident(&addr, "h1", name).is_some(), stays, "{at}");
        }
    }

    /// An entry another process can replace is read from the durable tier every
    /// time: this tier would never hear of the replacement.
    #[test]
    fn a_replaceable_name_is_never_resident() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();
        for name in [
            "out_k.tar",
            "out_k.tar.zst",
            "v3.out_k.tar.zst",
            crate::engine::local_cache::MANIFEST_CURRENT,
        ] {
            write_blob(&dec, &addr, name, b"old");
            assert_eq!(
                drain(dec.reader(&addr, "h1", name).expect("old").reader),
                b"old"
            );
            // Another process: behind this tier's back.
            write_blob(inner.as_ref(), &addr, name, b"new");
            assert_eq!(
                drain(dec.reader(&addr, "h1", name).expect("new").reader),
                b"new",
                "{name}"
            );
            inner.delete(&addr, "h1", name).expect("delete");
            assert!(!dec.exists(&addr, "h1", name).expect("exists"), "{name}");
        }
    }

    /// Inner that always returns a pre-built `Arc<[u8]>` via `bytes: Some(...)`.
    /// Models the `LocalCacheSQLite` inline-read path.
    struct BytesInner {
        arc: Arc<[u8]>,
    }

    impl LocalCache for BytesInner {
        fn reader(&self, _addr: &Addr, _hashin: &str, _name: &str) -> Result<SizedReader> {
            Ok(SizedReader {
                size: self.arc.len() as u64,
                reader: Box::new(io::Cursor::new(self.arc.clone())),
                bytes: Some(self.arc.clone()),
            })
        }
        fn writer(&self, _: &Addr, _: &str, _: &str) -> Result<Box<dyn EntryWriter>> {
            unreachable!()
        }
        fn exists(&self, _: &Addr, _: &str, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn existence(&self, _: &Addr, _: &str, _: &str) -> Result<Existence> {
            Ok(Existence::Committed(true))
        }
        fn exists_committed(&self, _: &Addr, _: &str, _: &str) -> Result<bool> {
            Ok(true)
        }
        fn delete(&self, _: &Addr, _: &str, _: &str) -> Result<()> {
            Ok(())
        }
        fn list_entry_names(&self, _: &Addr, _: &str) -> Result<Vec<String>> {
            unreachable!()
        }
    }

    #[test]
    fn fast_path_reuses_inner_bytes_arc() {
        let arc: Arc<[u8]> = Arc::from(b"payload".as_slice());
        let inner = Arc::new(BytesInner { arc: arc.clone() });
        let dec = LocalCacheMem::new(inner, 1024, 64 * 1024);
        let addr = make_addr();

        // First read: miss path with bytes=Some → cache the inner Arc directly.
        let first = dec.reader(&addr, "h1", K).expect("first read");
        let b1 = first.bytes.expect("bytes set by inner");
        assert!(Arc::ptr_eq(&b1, &arc), "miss path must reuse the inner Arc");

        // Second read: hit → same Arc.
        let second = dec.reader(&addr, "h1", K).expect("second read");
        let b2 = second.bytes.expect("bytes set on hit");
        assert!(Arc::ptr_eq(&b2, &arc), "hit path must return cached Arc");
    }

    #[test]
    fn exists_short_circuits_on_cache_hit() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"v");

        // Populate the cache.
        let _ = drain(dec.reader(&addr, "h1", K).expect("r").reader);

        // exists must answer from the cache; inner.exists is not invoked.
        let before = inner.exists_calls.load(Ordering::Relaxed);
        assert!(dec.exists(&addr, "h1", K).expect("exists"));
        assert_eq!(inner.exists_calls.load(Ordering::Relaxed), before);
    }

    /// **The mem tier must never answer `exists` for a key it has just written.**
    ///
    /// `exists` short-circuits on a resident entry, which is only safe because
    /// `writer` *invalidates* the key instead of populating it — so the sole way
    /// an entry becomes resident is through `reader`, which has already waited on
    /// the inner backend's write queue. Populating the cache from `writer` with
    /// the bytes it already holds is an obvious optimization, and it would quietly
    /// turn `exists` into a non-barrier: `Engine::try_trim_after_write` would stop
    /// being ordered against its own write, `cache.history` would go unenforced,
    /// and every test of the trim itself would stay green.
    ///
    /// This is that invariant, pinned where it lives.
    #[test]
    fn exists_delegates_after_a_write_with_no_intervening_read() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        // A read first, to make the key resident and prove the short-circuit is
        // otherwise live (see `exists_short_circuits_on_cache_hit`).
        write_blob(&dec, &addr, K, b"v");
        let _ = drain(dec.reader(&addr, "h1", K).expect("r").reader);

        // Now rewrite it, with no read in between.
        write_blob(&dec, &addr, K, b"v2");

        let before = inner.exists_calls.load(Ordering::Relaxed);
        assert!(dec.exists(&addr, "h1", K).expect("exists"));
        assert_eq!(
            inner.exists_calls.load(Ordering::Relaxed),
            before + 1,
            "the write invalidated the entry, so `exists` must reach the inner \
             backend — that call is what makes it a write barrier"
        );
    }

    #[test]
    fn delete_invalidates_cache() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        write_blob(&dec, &addr, K, b"x");
        let _ = drain(dec.reader(&addr, "h1", K).expect("r").reader); // populate
        dec.delete(&addr, "h1", K).expect("delete");

        assert!(!dec.exists(&addr, "h1", K).expect("exists"));
        match dec.reader(&addr, "h1", K) {
            Ok(_) => panic!("expected NotFoundError after delete"),
            Err(e) => assert!(e.is::<NotFoundError>(), "{e:#}"),
        }
    }

    /// `delete_all` evicts every named entry from this tier and hands the
    /// batch to the backend as one call, not as one `delete` per name.
    #[test]
    fn delete_all_invalidates_and_forwards_the_batch() {
        let inner = Arc::new(CountingCache::default());
        let dec = LocalCacheMem::new(inner.clone(), 1024, 64 * 1024);
        let addr = make_addr();

        for name in [K, K2] {
            write_blob(&dec, &addr, name, b"x");
            let _ = drain(dec.reader(&addr, "h1", name).expect("r").reader); // populate
        }
        dec.delete_all(&addr, "h1", &[K, K2]).expect("delete_all");

        assert_eq!(inner.delete_all_calls.load(Ordering::Relaxed), 1);
        assert_eq!(inner.delete_calls.load(Ordering::Relaxed), 0);
        for name in [K, K2] {
            match dec.reader(&addr, "h1", name) {
                Ok(_) => panic!("{name}: expected NotFoundError after delete_all"),
                Err(e) => assert!(e.is::<NotFoundError>(), "{e:#}"),
            }
        }
    }
}
