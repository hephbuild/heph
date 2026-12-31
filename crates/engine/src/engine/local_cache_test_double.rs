//! Shared `LocalCache` test double.
//!
//! `ForwardingCache` forwards every call to a wrapped `inner` cache, with
//! optional hooks on the calls that tests observe or make fail.
//!
//! If a test needs to watch another call, add an `on_*` hook here, not another
//! struct. Each copy of the forwarding code must forward every method of the
//! trait. A copy that misses a new method with a default body still compiles, and
//! then fails in an unrelated test:
//! https://github.com/hephbuild/heph/pull/252

use crate::engine::local_cache::{
    EntryWriter, Existence, LocalCache, SizedReader, StampedEntry, TargetStream,
};
use hmodel::htaddr::Addr;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

type ReaderHook = Box<dyn Fn(&Addr, &str, &str) + Send + Sync>;
type ExistsHook = Box<dyn Fn(&Addr, &str, &str) + Send + Sync>;
type ListTargetEntriesHook = Box<dyn Fn(&Addr) + Send + Sync>;
type ListEntryNamesHook = Box<dyn Fn(&Addr, &str) + Send + Sync>;
type WriterHook = Arc<dyn Fn(&Addr, &str, &str) + Send + Sync>;
type EntryPredicate = Box<dyn Fn(&Addr, &str, &str) -> bool + Send + Sync>;
type ListTargetsItemHook = Arc<dyn Fn(&str) + Send + Sync>;
type DeleteHook = Box<dyn Fn(&Addr, &str, &str) + Send + Sync>;

pub(crate) struct ForwardingCache {
    inner: Arc<dyn LocalCache>,
    on_reader: ReaderHook,
    on_stamped: ReaderHook,
    on_exists: ExistsHook,
    on_delete: DeleteHook,
    on_list_target_entries: ListTargetEntriesHook,
    on_list_entry_names: ListEntryNamesHook,
    on_list_targets_item: Option<ListTargetsItemHook>,
    on_writer: WriterHook,
    on_writer_done: Option<WriterHook>,
    fails_delete: EntryPredicate,
    loses_write: EntryPredicate,
}

impl ForwardingCache {
    pub(crate) fn new(inner: Arc<dyn LocalCache>) -> Self {
        Self {
            inner,
            on_reader: Box::new(|_, _, _| {}),
            on_stamped: Box::new(|_, _, _| {}),
            on_exists: Box::new(|_, _, _| {}),
            on_delete: Box::new(|_, _, _| {}),
            on_list_target_entries: Box::new(|_| {}),
            on_list_entry_names: Box::new(|_, _| {}),
            on_list_targets_item: None,
            on_writer: Arc::new(|_, _, _| {}),
            on_writer_done: None,
            fails_delete: Box::new(|_, _, _| false),
            loses_write: Box::new(|_, _, _| false),
        }
    }

    /// Fail every `delete` `f` picks, deleting nothing.
    pub(crate) fn fails_delete(
        mut self,
        f: impl Fn(&Addr, &str, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.fails_delete = Box::new(f);
        self
    }

    /// Lose every write `f` picks: it commits without an error and stores
    /// nothing, like one in a batch the sqlite writer thread failed to commit.
    pub(crate) fn loses_write(
        mut self,
        f: impl Fn(&Addr, &str, &str) -> bool + Send + Sync + 'static,
    ) -> Self {
        self.loses_write = Box::new(f);
        self
    }

    /// Run `f` before every `reader` call, then forward regardless of what it
    /// does.
    pub(crate) fn on_reader(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_reader = Box::new(f);
        self
    }

    /// Run `f` after every `read_stamped`, before its caller sees what it read.
    pub(crate) fn on_stamped(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_stamped = Box::new(f);
        self
    }

    /// Run `f` before every `exists` call, then forward regardless of what it
    /// does.
    pub(crate) fn on_exists(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_exists = Box::new(f);
        self
    }

    /// Run `f` before every `delete` call, then forward regardless of what it
    /// does.
    pub(crate) fn on_delete(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_delete = Box::new(f);
        self
    }

    /// Run `f` before every `list_target_entries` call, then forward
    /// regardless of what it does.
    pub(crate) fn on_list_target_entries(
        mut self,
        f: impl Fn(&Addr) + Send + Sync + 'static,
    ) -> Self {
        self.on_list_target_entries = Box::new(f);
        self
    }

    /// Run `f` before every `list_entry_names` call, then forward regardless
    /// of what it does.
    pub(crate) fn on_list_entry_names(
        mut self,
        f: impl Fn(&Addr, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_list_entry_names = Box::new(f);
        self
    }

    /// Run `f` as each target key is *pulled* from the `list_targets` iterator,
    /// not when the iterator is handed out.
    ///
    /// So a test can check that a consumer does its work while it enumerates, and
    /// does not read the whole list first. A hook that fired once, at
    /// `list_targets` time, could not tell the two apart.
    pub(crate) fn on_list_targets_item(mut self, f: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.on_list_targets_item = Some(Arc::new(f));
        self
    }

    /// Run `f` when a `writer` is opened, then forward regardless of what it
    /// does.
    pub(crate) fn on_writer(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_writer = Arc::new(f);
        self
    }

    /// Run `f` when a writer handed out by `writer` is committed or dropped
    /// uncommitted, so when that write has *completed*. An ordering test can then
    /// assert "B opened only after A finished", which is stronger than "after A
    /// opened". The hook also fires when a write is abandoned on an error path,
    /// after the inner writer has discarded it.
    pub(crate) fn on_writer_done(
        mut self,
        f: impl Fn(&Addr, &str, &str) + Send + Sync + 'static,
    ) -> Self {
        self.on_writer_done = Some(Arc::new(f));
        self
    }

    /// `inner`, wrapped to fire `on_writer_done` if one is set.
    fn on_done(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        inner: Box<dyn EntryWriter>,
    ) -> Box<dyn EntryWriter> {
        match &self.on_writer_done {
            Some(done) => {
                let done = Arc::clone(done);
                let (addr, hashin, name) = (addr.clone(), hashin.to_string(), name.to_string());
                Box::new(DoneWriter {
                    inner: Some(inner),
                    done: Some(Box::new(move || done(&addr, &hashin, &name))),
                })
            }
            None => inner,
        }
    }
}

/// Forwards writes, and fires the `on_writer_done` hook exactly once: on commit,
/// or on drop for an abandoned write. The inner writer is committed or discarded
/// *before* the hook runs, so a hook that probes the cache sees the final state
/// of the write.
struct DoneWriter {
    inner: Option<Box<dyn EntryWriter>>,
    done: Option<Box<dyn FnOnce() + Send>>,
}

impl io::Write for DoneWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self.inner.as_mut() {
            Some(w) => w.write(buf),
            None => Err(io::Error::other("writer already finalized")),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self.inner.as_mut() {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

impl EntryWriter for DoneWriter {
    fn commit(mut self: Box<Self>) -> anyhow::Result<()> {
        let res = match self.inner.take() {
            Some(w) => w.commit(),
            None => Ok(()),
        };
        if let Some(done) = self.done.take() {
            done();
        }
        res
    }
}

impl Drop for DoneWriter {
    fn drop(&mut self) {
        // Discard the inner writer before the hook runs, as the type's doc says.
        drop(self.inner.take());
        if let Some(done) = self.done.take() {
            done();
        }
    }
}

/// See [`ForwardingCache::loses_write`].
struct LostWriter;

impl io::Write for LostWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl EntryWriter for LostWriter {
    fn commit(self: Box<Self>) -> anyhow::Result<()> {
        Ok(())
    }
}

impl LocalCache for ForwardingCache {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<SizedReader> {
        (self.on_reader)(addr, hashin, name);
        self.inner.reader(addr, hashin, name)
    }

    fn writer(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> anyhow::Result<Box<dyn EntryWriter>> {
        (self.on_writer)(addr, hashin, name);
        if (self.loses_write)(addr, hashin, name) {
            return Ok(self.on_done(addr, hashin, name, Box::new(LostWriter)));
        }
        let inner = self.inner.writer(addr, hashin, name)?;
        Ok(self.on_done(addr, hashin, name, inner))
    }

    fn writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        written_at: Option<i64>,
    ) -> anyhow::Result<Box<dyn EntryWriter>> {
        (self.on_writer)(addr, hashin, name);
        if (self.loses_write)(addr, hashin, name) {
            return Ok(self.on_done(addr, hashin, name, Box::new(LostWriter)));
        }
        let inner = self.inner.writer_at(addr, hashin, name, written_at)?;
        Ok(self.on_done(addr, hashin, name, inner))
    }

    fn read_stamped(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> anyhow::Result<Option<StampedEntry>> {
        (self.on_reader)(addr, hashin, name);
        let read = self.inner.read_stamped(addr, hashin, name);
        (self.on_stamped)(addr, hashin, name);
        read
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
        (self.on_exists)(addr, hashin, name);
        self.inner.exists(addr, hashin, name)
    }

    fn exists_durable(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
        (self.on_exists)(addr, hashin, name);
        self.inner.exists_durable(addr, hashin, name)
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<Existence> {
        self.inner.existence(addr, hashin, name)
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
        self.inner.exists_committed(addr, hashin, name)
    }

    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<Option<u64>> {
        self.inner.stored_size(addr, hashin, name)
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<()> {
        (self.on_delete)(addr, hashin, name);
        anyhow::ensure!(
            !(self.fails_delete)(addr, hashin, name),
            "injected: cannot delete {name}"
        );
        self.inner.delete(addr, hashin, name)
    }

    fn queue_delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> anyhow::Result<()> {
        for name in names {
            (self.on_delete)(addr, hashin, name);
            anyhow::ensure!(
                !(self.fails_delete)(addr, hashin, name),
                "injected: cannot delete {name}"
            );
        }
        self.inner.queue_delete_all(addr, hashin, names)
    }

    fn list_targets(&self) -> anyhow::Result<TargetStream> {
        let inner = self.inner.list_targets()?;
        let Some(hook) = self.on_list_targets_item.as_ref().map(Arc::clone) else {
            return Ok(inner);
        };
        // `inspect` is lazy: the hook fires per `next()`, and the inner stream
        // stays as lazy as it is.
        Ok(Box::new(inner.inspect(move |item| {
            if let Ok(key) = item {
                hook(key);
            }
        })))
    }

    fn list_target_entries(&self, addr: &Addr) -> anyhow::Result<Vec<String>> {
        (self.on_list_target_entries)(addr);
        self.inner.list_target_entries(addr)
    }

    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> anyhow::Result<Vec<String>> {
        (self.on_list_entry_names)(addr, hashin);
        self.inner.list_entry_names(addr, hashin)
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> anyhow::Result<Option<Box<dyn hcore::hartifactcontent::ReadSeek + Send>>> {
        self.inner.seekable_reader(addr, hashin, name)
    }

    fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<PathBuf> {
        self.inner.file_path(addr, hashin, name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Config, Engine};
    use hmodel::htpkg::PkgBuf;
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn addr() -> Addr {
        Addr::new(PkgBuf::from("pkg"), "t".to_string(), BTreeMap::new())
    }

    fn real_cache(dir: &std::path::Path) -> Arc<dyn LocalCache> {
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir)
        })
        .expect("engine");
        engine.local_cache.clone()
    }

    // Each hook fires only for its own call. If `on_exists` fired on a `reader`
    // call, every test that sets one hook would silently count wrong.
    #[test]
    fn unset_hooks_are_silent_and_set_hooks_fire_only_their_own_call() {
        let dir = tempfile::tempdir().expect("tempdir");
        let a = addr();

        let reader_calls = Arc::new(AtomicUsize::new(0));
        let exists_calls = Arc::new(AtomicUsize::new(0));

        let cache = ForwardingCache::new(real_cache(dir.path()))
            .on_reader({
                let c = Arc::clone(&reader_calls);
                move |_, _, _| {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            })
            .on_exists({
                let c = Arc::clone(&exists_calls);
                move |_, _, _| {
                    c.fetch_add(1, Ordering::SeqCst);
                }
            });
        // `on_list_target_entries` deliberately left unset.

        let mut w = cache.writer(&a, "h", "out").expect("writer");
        w.write_all(b"data").expect("write");
        w.commit().expect("commit");

        assert_eq!(
            reader_calls.load(Ordering::SeqCst),
            0,
            "writer must not fire the reader hook"
        );
        assert_eq!(
            exists_calls.load(Ordering::SeqCst),
            0,
            "writer must not fire the exists hook"
        );

        assert!(cache.exists(&a, "h", "out").expect("exists"));
        assert_eq!(
            exists_calls.load(Ordering::SeqCst),
            1,
            "exists hook must fire on exists"
        );
        assert_eq!(
            reader_calls.load(Ordering::SeqCst),
            0,
            "exists must not fire the reader hook"
        );

        let sized = cache.reader(&a, "h", "out").expect("reader");
        drop(sized);
        assert_eq!(
            reader_calls.load(Ordering::SeqCst),
            1,
            "reader hook must fire on reader"
        );
        assert_eq!(
            exists_calls.load(Ordering::SeqCst),
            1,
            "reader must not re-fire the exists hook"
        );

        // With its hook unset, the call must still forward.
        let entries = cache.list_target_entries(&a).expect("list_target_entries");
        assert_eq!(
            entries,
            vec!["h".to_string()],
            "call still forwards with no hook installed"
        );
    }
}
