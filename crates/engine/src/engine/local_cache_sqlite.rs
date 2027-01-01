use crate::engine::cache_db_space::{
    self, CompactReport, JOURNAL_SIZE_LIMIT_BYTES, MaintainKind, ReclaimPolicy, WRITER_BUSY_TIMEOUT,
};
use crate::engine::local_cache::{
    EntryWriter, Existence, LocalCache, NotFoundError, PendingWrite, SizedReader, StampedEntry,
    TargetStream,
};
use crate::engine::wall_clock::WallClock;
use anyhow::{Context, Result};
use hcore::hartifactcontent;
use hmodel::htaddr::Addr;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{Connection, OpenFlags};
use std::cell::Cell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::future::{Future, poll_fn};
use std::io::{self, Seek};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};
use std::task::{Poll, Waker};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use tempfile::SpooledTempFile;

const SPOOL_MEM_THRESHOLD: usize = 1024 * 1024;
pub const DEFAULT_MAX_CONCURRENT_PIPES: usize = 64;
const WRITE_BATCH_MAX: usize = 64;

/// How long `read_pool.get()` waits before giving up.
///
/// The timeout turns an exhausted pool into an error that can be diagnosed. It
/// does not prevent exhaustion, and neither does [`read_pool_headroom`]. It is
/// long because a short one would fail a build over a shortage that clears.
const READ_POOL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the schema check waits for its pooled read connection. See
/// [`LocalCacheSQLite::check_schema`].
const SCHEMA_CHECK_TIMEOUT: Duration = Duration::from_millis(500);

/// Read connections to keep beyond the streaming-read (pipe permit) budget, for
/// the callers that take one with **no** permit.
///
/// A streaming read holds its connection until the *consumer* drops the reader.
/// Without headroom, a burst of streaming reads can own every connection for an
/// unbounded time. `exists`, `list_targets`, `list_target_entries`,
/// `seekable_reader` and the SELECT phase of `reader` then block for up to
/// [`READ_POOL_TIMEOUT`], although most of them are a single indexed lookup.
///
/// The headroom does not guarantee a free connection. The callers without a
/// permit are tokio workers, `hcore::blocking` jobs, rayon, and on Linux one
/// FUSE session thread per core, which takes a connection per `read` and per
/// `copy_up`. If all of them peak at once, the pool can still be exhausted. Two
/// callers also hold a connection for long: the producer of `list_targets` for
/// a whole GC stream, and the `OwnedBlob` of `seekable_reader` for the lifetime
/// of the reader.
///
/// It is derived from the pipe budget (`2 * cfg.parallelism`), so it follows the
/// parallelism the *caller* asked for and not the size of the machine: `--jobs 4`
/// on 64 cores does not need a pool for 64 jobs. It is capped because every
/// connection has `cache_size = -64000` and `mmap_size = 256 MiB`.
fn read_pool_headroom(pipe_limit: usize) -> usize {
    pipe_limit.clamp(16, 64)
}

/// Cap on the bytes one write transaction moves.
///
/// The blob `io::copy` happens *inside* the transaction, so the bytes of a batch
/// decide how long the single writer thread is busy. Every reader of a key in the
/// batch, or of a key queued behind it, waits for that whole time on the condvar
/// of `PendingSlot`, which has no timeout. [`WRITE_BATCH_MAX`] alone does not
/// bound this: 64 jobs can be a few KiB or many MiB.
///
/// Whichever limit is reached first ends the batch. A single job larger than this
/// still goes alone, because one blob cannot be split across transactions.
const WRITE_BATCH_MAX_BYTES: i64 = 32 * 1024 * 1024;

type Key = (String, String, String);

/// Bounds the streaming reads open at once, each of which holds a pooled
/// connection until its reader drops. No pipe is involved, despite the name of
/// this type, of the permit and of `with_pipe_limit`.
struct PipeSemaphore {
    count: Mutex<usize>,
    condvar: Condvar,
}

impl PipeSemaphore {
    fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            count: Mutex::new(limit),
            condvar: Condvar::new(),
        })
    }

    /// Blocks the calling thread until a permit is available.
    ///
    /// **Contract:** callers must be on a thread that may block. That is a
    /// dedicated OS thread (the sqlite writer thread, a `hcore::blocking` job, a
    /// rayon worker), or a tokio worker that has handed off its core via
    /// `tokio::task::block_in_place`. Calling this directly from a tokio task
    /// parks the worker and can starve the runtime. So does
    /// `hproc::process_supervisor::block_or_inline`, which on Linux runs inline
    /// on the worker. The cache write path uses `hcore::blocking` instead.
    fn acquire(self: &Arc<Self>) -> PipePermit {
        let mut count = self.count.lock().expect("pipe semaphore mutex poisoned");
        while *count == 0 {
            count = self
                .condvar
                .wait(count)
                .expect("pipe semaphore condvar wait failed");
        }
        *count -= 1;
        PipePermit { sem: self.clone() }
    }
}

struct PipePermit {
    sem: Arc<PipeSemaphore>,
}

impl Drop for PipePermit {
    fn drop(&mut self) {
        let mut count = self
            .sem
            .count
            .lock()
            .expect("pipe semaphore mutex poisoned in drop");
        *count += 1;
        self.sem.condvar.notify_one();
    }
}

/// A streaming read and the permit it was opened under. Field order matters:
/// `inner` (and the pooled connection it holds) drops first, so a thread the
/// released permit wakes finds that connection back in the pool.
struct GuardedReader<R: io::Read> {
    inner: R,
    _permit: PipePermit,
}

impl<R: io::Read> io::Read for GuardedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// One queued command's completion signal, waitable from either side of the
/// async boundary.
///
/// GC and the FUSE reader wait on OS threads, which may park. The read path of
/// the engine is a tokio task, which must not. [`settle`](Self::settle) serves
/// both in one critical section.
struct PendingSlot {
    state: Mutex<SlotState>,
    cond: Condvar,
}

#[derive(Default)]
struct SlotState {
    done: bool,
    /// The command was given up on: its batch did not commit.
    lost: bool,
    /// Tasks awaiting this slot.
    ///
    /// Raw wakers and not a `tokio::sync::Notify` or `oneshot`, so the slot
    /// makes no assumption about the runtime that polls it.
    wakers: Vec<Waker>,
}

impl PendingSlot {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(SlotState::default()),
            cond: Condvar::new(),
        })
    }

    /// Park the calling thread until the command is settled, and say whether it
    /// landed. For OS-thread callers only; see [`PendingSlot`].
    fn wait(&self) -> bool {
        let mut state = self.state.lock().expect("pending slot mutex poisoned");
        while !state.done {
            state = self
                .cond
                .wait(state)
                .expect("pending slot condvar wait failed");
        }
        !state.lost
    }

    /// Suspend the calling *task* until the command lands, leaving its worker
    /// free to poll everything else.
    ///
    /// The sqlite writer thread, which is outside the runtime, issues the
    /// wake-up. No timer guards against a lost wake-up: none was seen in about
    /// 40M wakes (`docs/CONCURRENCY_MEASUREMENTS.md`).
    fn wait_async(self: &Arc<Self>) -> impl Future<Output = ()> + Send + 'static {
        let slot = self.clone();
        poll_fn(move |cx| {
            let mut state = slot.state.lock().expect("pending slot mutex poisoned");
            if state.done {
                return Poll::Ready(());
            }
            if !state.wakers.iter().any(|w| w.will_wake(cx.waker())) {
                state.wakers.push(cx.waker().clone());
            }
            drop(state);
            Poll::Pending
        })
    }

    /// Release every waiter; `landed` is whether the command's batch committed.
    fn settle(&self, landed: bool) {
        let wakers = {
            let mut state = self.state.lock().expect("pending slot mutex poisoned");
            state.done = true;
            state.lost = !landed;
            std::mem::take(&mut state.wakers)
        };
        self.cond.notify_all();
        // Woken with the lock released: a wake can poll the future inline, and
        // that poll takes this same mutex.
        for waker in wakers {
            waker.wake();
        }
    }
}

#[derive(Default)]
struct PendingTracker {
    /// For each key, the slot that will be the *last* to complete for that key.
    ///
    /// Upheld by [`register_and_send`](Self::register_and_send) holding this lock
    /// across the channel send, so map order is channel order and the writer
    /// thread's FIFO drain completes slots in registration order.
    map: Mutex<HashMap<Key, Arc<PendingSlot>>>,
}

impl PendingTracker {
    /// Register a completion slot for `key` and queue the command it belongs to,
    /// in one critical section.
    ///
    /// The lock spans the send because the slot a reader finds for a key must be
    /// the last one to complete for it. If the two steps were separate, two
    /// writers of one key could interleave as *A registers, B registers, B sends,
    /// A sends*. The map would then hold B's slot, which completes first, and the
    /// reader would wake and read bytes that A is about to overwrite. The send is
    /// a push onto an unbounded channel, so it keeps the critical section short.
    ///
    /// Registration happens here, at enqueue, and not when a writer is *opened*.
    /// A reader then waits only from enqueue to commit, which the writer thread
    /// bounds. Registering at open would add the caller's whole streaming write,
    /// which nothing bounds: the download and gunzip of a remote blob, or the tar
    /// and compress of a target.
    ///
    /// `None` when the writer thread is gone and nothing could be queued.
    fn register_and_send(
        &self,
        tx: &mpsc::Sender<WriterCmd>,
        key: Key,
        make: impl FnOnce(Key, Arc<PendingSlot>) -> WriterCmd,
    ) -> Option<Arc<PendingSlot>> {
        let slot = PendingSlot::new();
        let cmd = make(key.clone(), slot.clone());
        let mut m = self.map.lock().expect("pending tracker poisoned");
        let superseded = m.insert(key.clone(), slot.clone());
        if tx.send(cmd).is_ok() {
            return Some(slot);
        }
        // The send fails only when the receiver is gone, i.e. the writer thread
        // died, which also dropped every command still in the channel. Nothing
        // will complete this slot or the one it displaced. Clear the key and
        // complete the displaced slot here. Otherwise a reader that already found
        // it, on a thread or in a task, waits forever with no timeout. Our own
        // slot needs no completion: the insert and this rollback are one critical
        // section, so no reader saw it.
        m.remove(&key);
        drop(m);
        if let Some(previous) = superseded {
            previous.settle(false);
        }
        None
    }

    /// The in-flight slot for a key, for a caller that wants to await the commit
    /// rather than park on it. `None`, the common case, means a probe of this
    /// key will not block.
    fn pending(&self, addr: &str, hashin: &str, name: &str) -> Option<Arc<PendingSlot>> {
        let m = self.map.lock().expect("pending tracker poisoned");
        if m.is_empty() {
            return None;
        }
        Self::find(&m, addr, hashin, name)
    }

    fn wait_if_pending(&self, addr: &str, hashin: &str, name: &str) {
        let slot_opt = {
            let m = self.map.lock().expect("pending tracker poisoned");
            Self::find(&m, addr, hashin, name)
        };
        if let Some(slot) = slot_opt {
            slot.wait();
        }
    }

    /// [`wait_if_pending`](Self::wait_if_pending), for every key of a revision.
    fn wait_revision(&self, addr: &str, hashin: &str) {
        for slot in self.of_revision(addr, hashin) {
            slot.wait();
        }
    }

    /// The in-flight slot of every key of a revision.
    fn of_revision(&self, addr: &str, hashin: &str) -> Vec<Arc<PendingSlot>> {
        let m = self.map.lock().expect("pending tracker poisoned");
        m.iter()
            .filter(|(k, _)| k.0 == addr && k.1 == hashin)
            .map(|(_, slot)| Arc::clone(slot))
            .collect()
    }

    /// Every in-flight slot.
    fn all(&self) -> Vec<Arc<PendingSlot>> {
        let m = self.map.lock().expect("pending tracker poisoned");
        m.values().cloned().collect()
    }

    /// The map holds only in-flight writes and deletes, and is usually empty on
    /// the hot read path. A scan by reference is then cheaper than allocating an
    /// owned `Key` to call `get`.
    fn find(
        m: &HashMap<Key, Arc<PendingSlot>>,
        addr: &str,
        hashin: &str,
        name: &str,
    ) -> Option<Arc<PendingSlot>> {
        m.iter()
            .find(|(k, _)| k.0 == addr && k.1 == hashin && k.2 == name)
            .map(|(_, slot)| slot.clone())
    }

    fn settle(&self, key: &Key, slot: &Arc<PendingSlot>, landed: bool) {
        {
            let mut m = self.map.lock().expect("pending tracker poisoned");
            // Only remove if this slot is still the latest registered. Otherwise a newer
            // write has superseded ours and owns the map entry.
            if let Some(current) = m.get(key)
                && Arc::ptr_eq(current, slot)
            {
                m.remove(key);
            }
        }
        slot.settle(landed);
    }
}

struct WriteJob {
    key: Key,
    buf: SpooledTempFile,
    size: i64,
    /// `artifacts.written_at`: the cache clock at commit, or the stamp given
    /// to [`LocalCacheSQLite::entry_writer_at`] (`None` for a remote fill).
    written_at_ms: Option<i64>,
    slot: Arc<PendingSlot>,
}

struct DeleteJob {
    key: Key,
    slot: Arc<PendingSlot>,
}

/// A maintenance pass (see [`cache_db_space`]) for the writer thread. The thread
/// runs it on its own connection, which every cache write goes through, and sends
/// the outcome back on `reply`.
struct MaintainJob {
    kind: MaintainKind,
    /// Polled at every chunk boundary; false abandons the pass there.
    keep_going: Box<dyn Fn() -> bool + Send>,
    reply: mpsc::Sender<Result<CompactReport>>,
    /// Test hook, run on the writer thread after each chunk with the chunk's
    /// index, before the queued writes are drained.
    #[cfg(test)]
    on_chunk: Option<ChunkHook>,
}

#[cfg(test)]
type ChunkHook = Box<dyn FnMut(usize, &Connection) + Send>;

enum WriterCmd {
    Write(WriteJob),
    Delete(DeleteJob),
    /// Never part of a write batch: [`collect_batch`] sets it aside, and the
    /// writer runs it once the batch it interrupted has committed.
    Maintain(MaintainJob),
}

/// Test-only gate that stops the writer thread while a test observes the states
/// between enqueue and commit.
///
/// `Existence::Queued`, a superseded write and a queued delete exist only in that
/// window, which the writer thread closes in microseconds. A test that races it
/// is flaky and mostly asserts nothing. `crates/e2e` reaches the gate with the
/// `test-support` feature, through
/// [`Engine::hold_local_cache_writes`](crate::engine::Engine::hold_local_cache_writes).
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub(crate) struct WriterGate {
    closed: Mutex<bool>,
    cond: Condvar,
}

#[cfg(any(test, feature = "test-support"))]
impl WriterGate {
    /// Called by the writer thread before it drains each batch.
    fn wait_while_closed(&self) {
        let mut closed = self.closed.lock().expect("writer gate poisoned");
        while *closed {
            closed = self.cond.wait(closed).expect("writer gate wait failed");
        }
    }

    pub(crate) fn close(&self) {
        *self.closed.lock().expect("writer gate poisoned") = true;
    }

    pub(crate) fn open(&self) {
        *self.closed.lock().expect("writer gate poisoned") = false;
        self.cond.notify_all();
    }
}

/// The cache schema's version, stored in the database's `PRAGMA user_version`.
///
/// A database at this version (or newer) has the table below and its persistent
/// settings: WAL, and 8 KiB pages if it was created at this version. Opening it
/// therefore runs no DDL. Without the version, every command would run the whole
/// `CREATE … IF NOT EXISTS` batch at startup, on a read-write connection.
/// [`migrate_schema`] brings up a database below this version: a new file, or one
/// from an older heph (`0` if that heph wrote no version). It is idempotent, and
/// a lock serializes it across processes.
///
/// Bump it, and extend [`migrate_schema`], with any schema change. A bump does
/// not lock older binaries out. A heph that knows this value takes any newer
/// version as current and runs no DDL. A heph that wrote no version never reads
/// this value, and runs its own `IF NOT EXISTS` DDL on every open. It can create
/// the index again in a version 3 database. The index then stays, which costs
/// only space and insert time.
///
/// - 1: `artifacts (addr, hashin, name, data)`.
/// - 2: `artifacts.written_at`, nullable unix milliseconds: when this heph
///   wrote the entry, which is what `max_age_local` measures. An older heph's
///   inserts name their columns and leave it NULL. So does a remote fill.
/// - 3: no index on `(addr, hashin)`. The primary key starts with the same
///   columns, so its own index serves the same queries.
pub(crate) const SCHEMA_VERSION: i64 = 3;

/// The oldest schema version that this heph can use as it is: the first one with
/// every column that the reads and writes name. A handle from
/// [`LocalCacheSQLite::open_read_only`] cannot migrate. For a writing handle the
/// migration can fail, for example while another process holds the write lock.
/// Raise this value only when a read or a write needs a newer schema.
const READABLE_VERSION: i64 = 2;

const LIST_ADDRS_SQL: &str = "SELECT DISTINCT addr FROM artifacts";
const LIST_HASHINS_SQL: &str = "SELECT DISTINCT hashin FROM artifacts WHERE addr=?1";
const LIST_NAMES_SQL: &str = "SELECT name FROM artifacts WHERE addr=?1 AND hashin=?2";

/// The writer thread and the channel that feeds it, spawned on the first write.
struct Writer {
    tx: mpsc::Sender<WriterCmd>,
    handle: JoinHandle<()>,
    /// Set when the cache is dropped: the writer stops retrying a batch
    /// another process's lock keeps out (see [`commit_with_retry`]).
    closing: Arc<AtomicBool>,
}

/// The local SQLite cache.
///
/// Nothing is opened at construction. The schema is checked (and, if needed,
/// migrated) before the first connection of either kind. The pool opens read
/// connections as reads need them. The read-write connection and its writer
/// thread exist only once something is written. A command that writes nothing
/// therefore never pays for the close of a read-write connection, which
/// checkpoints the WAL and unlinks it.
pub struct LocalCacheSQLite {
    db_path: PathBuf,
    /// The outcome of this process's one schema check (and migration, if one
    /// was needed). A failure is kept as its rendered chain, and every later
    /// use returns it at once. Otherwise every read would run the check again,
    /// with its lock wait and its pool retries.
    schema: std::sync::OnceLock<Result<(), String>>,
    read_pool: r2d2::Pool<SqliteConnectionManager>,
    /// The writer, spawned by the first write. A failed spawn is kept like a
    /// failure of [`Self::schema`].
    writer: std::sync::OnceLock<Result<Writer, String>>,
    pending: Arc<PendingTracker>,
    pipe_sem: Arc<PipeSemaphore>,
    inline_threshold: usize,
    /// Set by [`Self::open_read_only`]: no schema migration, no writer.
    read_only: bool,
    /// What stamps `written_at`: the engine's clock ([`Self::with_clock`]), so
    /// an entry's age and the request's start are read off one clock.
    clock: Arc<WallClock>,
    #[cfg(any(test, feature = "test-support"))]
    gate: Arc<WriterGate>,
    /// Test overrides of the maintenance knobs, so a test neither waits out
    /// the reclaim interval nor fills a disk. See
    /// [`Self::set_maintenance_overrides`].
    #[cfg(any(test, feature = "test-support"))]
    overrides: Mutex<MaintenanceOverrides>,
}

/// See [`LocalCacheSQLite::set_maintenance_overrides`].
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default, Clone, Copy)]
pub struct MaintenanceOverrides {
    /// Replaces [`ReclaimPolicy::default`] for the end-of-request reclaim, and
    /// its chunk size for `heph tool gc`.
    pub policy: Option<ReclaimPolicy>,
    /// The free bytes every filesystem reports to the conversion space check.
    pub free_space: Option<u64>,
    /// Replaces `MIGRATE_LOCK_TIMEOUT` as `heph tool gc`'s wait for the
    /// migration lock before it skips a conversion.
    pub migrate_lock_timeout: Option<Duration>,
    /// Replaces [`WRITER_BUSY_TIMEOUT`] on the writer connection. Read when
    /// the writer is spawned, i.e. by the first write.
    pub busy_timeout: Option<Duration>,
    /// Replaces [`WRITE_BUSY_RETRY_TOTAL`]. Read when the writer is spawned.
    pub busy_retry_total: Option<Duration>,
}

/// The maintenance knobs in effect: the defaults, or a test's overrides.
#[derive(Debug, Clone, Copy)]
struct Knobs {
    policy: ReclaimPolicy,
    free_space: Option<u64>,
    migrate_lock_timeout: Duration,
    busy_timeout: Duration,
    busy_retry_total: Duration,
}

impl LocalCacheSQLite {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_maintenance_overrides(&self, o: MaintenanceOverrides) {
        *self.overrides.lock().expect("overrides poisoned") = o;
    }

    fn knobs(&self) -> Knobs {
        let k = Knobs {
            policy: ReclaimPolicy::default(),
            free_space: None,
            migrate_lock_timeout: hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT,
            busy_timeout: WRITER_BUSY_TIMEOUT,
            busy_retry_total: WRITE_BUSY_RETRY_TOTAL,
        };
        #[cfg(any(test, feature = "test-support"))]
        let k = {
            let o = *self.overrides.lock().expect("overrides poisoned");
            Knobs {
                policy: o.policy.unwrap_or(k.policy),
                free_space: o.free_space,
                migrate_lock_timeout: o.migrate_lock_timeout.unwrap_or(k.migrate_lock_timeout),
                busy_timeout: o.busy_timeout.unwrap_or(k.busy_timeout),
                busy_retry_total: o.busy_retry_total.unwrap_or(k.busy_retry_total),
            }
        };
        k
    }

    /// Hand `kind` to the writer thread and wait for its report. Parks the
    /// calling thread: callers are the bookkeeping lane and a blocking task.
    fn maintain(
        &self,
        kind: MaintainKind,
        keep_going: Box<dyn Fn() -> bool + Send>,
        #[cfg(test)] on_chunk: Option<ChunkHook>,
    ) -> Result<CompactReport> {
        let (reply, rx) = mpsc::channel();
        self.writer_tx()?
            .send(WriterCmd::Maintain(MaintainJob {
                kind,
                keep_going,
                reply,
                #[cfg(test)]
                on_chunk,
            }))
            .map_err(|_closed| anyhow::anyhow!("sqlite cache writer thread is gone"))?;
        rx.recv()
            .context("sqlite cache writer thread exited during maintenance")?
    }

    /// The end-of-request reclaim, after the `cache.history` trim: vacuum an
    /// `INCREMENTAL` database if [`ReclaimPolicy::due`], within its time
    /// budget. See [`cache_db_space`].
    pub(crate) fn reclaim_after_trim(&self) -> Result<CompactReport> {
        self.maintain(
            MaintainKind::AfterTrim(self.knobs().policy),
            Box::new(|| true),
            #[cfg(test)]
            None,
        )
    }

    /// `heph tool gc`'s pass: convert a `NONE` database if the disk has room,
    /// or vacuum an `INCREMENTAL` one completely. `keep_going` is polled
    /// between chunks of an incremental vacuum.
    ///
    /// A conversion runs under the schema migration lock: changing
    /// `auto_vacuum` is a change to the file's persistent settings, which is
    /// what that lock serializes, and it keeps two `heph tool gc` from both
    /// rewriting the file. A lock another process holds past the usual wait
    /// skips the conversion (and still vacuums, if the database is already
    /// `INCREMENTAL`) rather than failing the sweep.
    ///
    /// The lock is held for the whole pass. That includes the `VACUUM` of the
    /// conversion, which rewrites the file and holds its write lock throughout.
    /// Another heph process that uses this home waits meanwhile:
    ///
    /// - Its schema check waits on the migration lock, for up to
    ///   `MIGRATE_LOCK_TIMEOUT`, and only for a database it has to migrate.
    /// - Its cache writes wait on the write lock. Its writer retries for up to
    ///   [`WRITE_BUSY_RETRY_TOTAL`] in all, then drops the batches still kept
    ///   out.
    pub(crate) fn compact_for_gc(
        &self,
        keep_going: Box<dyn Fn() -> bool + Send>,
    ) -> Result<CompactReport> {
        self.ensure_schema()?;
        let knobs = self.knobs();
        let (lock, convert_blocked) =
            match hwalk::migrate_lock::lock_migration(&self.db_path, knobs.migrate_lock_timeout) {
                Ok(lock) => (Some(lock), None),
                Err(e) => {
                    let reason = format!("{e:#}");
                    tracing::warn!(error = %reason, "cache.db conversion skipped");
                    (None, Some(reason))
                }
            };
        let report = self.maintain(
            MaintainKind::Gc {
                convert_blocked,
                chunk_bytes: knobs.policy.chunk_bytes,
                free_space_override: knobs.free_space,
            },
            keep_going,
            #[cfg(test)]
            None,
        );
        drop(lock);
        report
    }

    /// Resolve once every write queued before the call has committed.
    ///
    /// For a caller about to leave the process without the teardown that
    /// otherwise drains the writer. An entrypoint invocation does this, and the
    /// deps it just built must be cached when the tool exits. Writes queued
    /// after the call are not waited for. Awaits; never parks a worker.
    pub(crate) async fn drain_queued_writes(&self) {
        for slot in self.pending.all() {
            slot.wait_async().await;
        }
    }

    /// [`drain_queued_writes`](Self::drain_queued_writes) for a blocking job:
    /// parks the thread.
    pub(crate) fn drain_queued_writes_blocking(&self) {
        for slot in self.pending.all() {
            slot.wait();
        }
    }

    /// Whether a write or a delete of an entry of `(addr, hashin)` is queued,
    /// so that reading the revision would wait for its commit.
    pub(crate) fn has_queued(&self, addr: &Addr, hashin: &str) -> bool {
        !self
            .pending
            .of_revision(&Self::key(addr), hashin)
            .is_empty()
    }

    /// Queue the delete of each of `names`, handing each one's slot to `queued`.
    fn queue_deletes(
        &self,
        addr: &Addr,
        hashin: &str,
        names: &[&str],
        mut queued: impl FnMut(Arc<PendingSlot>),
    ) -> Result<()> {
        // Without this, `writer_tx` would open the writer for nothing.
        if names.is_empty() {
            return Ok(());
        }
        let addr_key = Self::key(addr);
        let tx = self.writer_tx()?;
        // A name repeated in one call is queued once. A second registration
        // would replace the first slot in the tracker, and if the writer thread
        // dies, only the slot the tracker holds is released.
        let mut seen = HashSet::with_capacity(names.len());
        for &name in names {
            if !seen.insert(name) {
                continue;
            }
            let key = (addr_key.clone(), hashin.to_string(), name.to_string());
            let slot = self
                .pending
                .register_and_send(tx, key, |key, slot| {
                    WriterCmd::Delete(DeleteJob { key, slot })
                })
                .context("queueing a cache delete: sqlite writer thread is gone")?;
            queued(slot);
        }
        Ok(())
    }

    pub fn with_pipe_limit(
        db_path: PathBuf,
        inline_threshold: usize,
        pipe_limit: usize,
    ) -> Result<Self> {
        let pipe_limit = pipe_limit.max(DEFAULT_MAX_CONCURRENT_PIPES);
        Self::with_pool_config(
            db_path,
            inline_threshold,
            pipe_limit,
            read_pool_headroom(pipe_limit),
            READ_POOL_TIMEOUT,
        )
    }

    /// [`Self::with_pipe_limit`] with the pool settings given rather than derived.
    /// There is no [`DEFAULT_MAX_CONCURRENT_PIPES`] floor, so a test can use up
    /// the pipe budget without writing 64 blobs. With its own headroom and
    /// timeout, it can exhaust the pool in milliseconds instead of 30 seconds.
    fn with_pool_config(
        db_path: PathBuf,
        inline_threshold: usize,
        pipe_limit: usize,
        headroom: usize,
        read_pool_timeout: Duration,
    ) -> Result<Self> {
        Self::with_pool_config_and_connect_delay(
            db_path,
            inline_threshold,
            pipe_limit,
            headroom,
            read_pool_timeout,
            Duration::ZERO,
        )
    }

    /// [`Self::with_pool_config`] whose read connections each take at least
    /// `connect_delay` to open. It simulates a loaded machine, where the pool's
    /// helper thread is scheduled late.
    fn with_pool_config_and_connect_delay(
        db_path: PathBuf,
        inline_threshold: usize,
        pipe_limit: usize,
        headroom: usize,
        read_pool_timeout: Duration,
        connect_delay: Duration,
    ) -> Result<Self> {
        let read_pool_size = u32::try_from(pipe_limit.saturating_add(headroom))
            .unwrap_or(u32::MAX)
            .max(1);

        let manager = SqliteConnectionManager::file(&db_path)
            .with_flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
            .with_init(move |conn| {
                if !connect_delay.is_zero() {
                    std::thread::sleep(connect_delay);
                }
                conn.execute_batch(
                    "PRAGMA busy_timeout = 10000;
                     PRAGMA synchronous = NORMAL;
                     PRAGMA temp_store = MEMORY;
                     PRAGMA cache_size = -64000;
                     PRAGMA mmap_size = 268435456;",
                )
            });

        // Its helper thread exits with the pool; see `hsqlite`.
        let read_pool = hsqlite::pool_builder()
            .max_size(read_pool_size)
            // Zero, so building the pool opens nothing. The first read that needs
            // a connection opens it, after the schema check. A command that reads
            // nothing opens none.
            .min_idle(Some(0))
            // Once opened, a connection stays. With `min_idle` 0, the default
            // 10-minute idle timeout would close every idle connection, and the
            // next read would have to open one again. That open stalls for the
            // whole connection timeout if the db file has gone since (see
            // `check_schema`).
            .idle_timeout(None)
            // Set even if it equals r2d2's default: this bound turns a stall into
            // an error, and it must not move with that default.
            .connection_timeout(read_pool_timeout)
            // The default is `true`, which runs `manager.is_valid()` on every
            // checkout. That call is `execute_batch("")`, and free, only while the
            // `is-valid` feature of `r2d2_sqlite` is off. If an unrelated crate
            // turned the feature on, every checkout, and so every FUSE read, would
            // pay for a query.
            .test_on_check_out(false)
            .build(manager)
            .context("building sqlite read connection pool")?;

        Ok(Self {
            db_path,
            schema: std::sync::OnceLock::new(),
            read_pool,
            writer: std::sync::OnceLock::new(),
            pending: Arc::new(PendingTracker::default()),
            pipe_sem: PipeSemaphore::new(pipe_limit),
            inline_threshold,
            read_only: false,
            clock: Arc::default(),
            #[cfg(any(test, feature = "test-support"))]
            gate: Arc::new(WriterGate::default()),
            #[cfg(any(test, feature = "test-support"))]
            overrides: Mutex::new(MaintenanceOverrides::default()),
        })
    }

    /// A handle that only reads the database at `db_path`, for a process that
    /// is not building, such as an attached viewer that reads an approval notice
    /// back. It never creates, migrates or writes the database. A database that
    /// is missing or below [`READABLE_VERSION`] is unavailable, and every write
    /// errors.
    ///
    /// Every blob is read whole, inline. Such a reader reads a few small blobs
    /// and does not need the permits of the streaming path.
    pub(crate) fn open_read_only(db_path: PathBuf) -> Result<Self> {
        let mut cache = Self::with_pool_config(
            db_path,
            usize::MAX,
            1,
            read_pool_headroom(1),
            READ_POOL_TIMEOUT,
        )?;
        cache.read_only = true;
        Ok(cache)
    }

    /// Stamp `written_at` from `clock` rather than a clock of its own.
    pub(crate) fn with_clock(mut self, clock: Arc<WallClock>) -> Self {
        self.clock = clock;
        self
    }

    /// The gate of this cache's writer thread. See [`WriterGate`]. It belongs to
    /// the cache rather than the writer, so it can be closed before the first
    /// write spawns the writer thread.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn writer_gate(&self) -> Arc<WriterGate> {
        Arc::clone(&self.gate)
    }

    /// Make sure the schema is at [`SCHEMA_VERSION`] before any connection
    /// uses it. For a read-only handle, or when the migration fails,
    /// [`READABLE_VERSION`] is enough. It runs once per process. Every later call
    /// returns the same outcome at once, a failure included (see
    /// [`Self::schema`]).
    fn ensure_schema(&self) -> Result<()> {
        self.schema
            .get_or_init(|| self.check_schema().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("sqlite cache {:?} is unavailable: {e}", self.db_path))
    }

    /// The schema check behind [`Self::ensure_schema`].
    ///
    /// It reads `user_version` on a pooled read connection, which the first read
    /// needs anyway. Only a database below the current version is opened
    /// read-write, for [`migrate_schema`]. A missing file goes straight to the
    /// migration, because a read-only open of it would fail. So does a file the
    /// check cannot read: the read-write open of the migration then reports the
    /// real error. If another process is creating the database at this moment,
    /// the migration waits for it under the migration lock.
    ///
    /// The check waits [`SCHEMA_CHECK_TIMEOUT`] for its connection, not the
    /// timeout of the pool. Nothing else holds a connection yet, so a long wait
    /// means an open that fails, which r2d2 retries until the timeout. With the
    /// pool's timeout, each process would stall for 30 s on a database it cannot
    /// open.
    fn check_schema(&self) -> Result<()> {
        let version = self
            .db_path
            .exists()
            .then(|| self.read_pool.get_timeout(SCHEMA_CHECK_TIMEOUT).ok())
            .flatten()
            .and_then(|conn| {
                conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                    .ok()
            });
        let usable = version.is_some_and(|version| version >= READABLE_VERSION);
        if !usable && self.read_only {
            anyhow::bail!(
                "absent, unreadable, or below schema version {READABLE_VERSION}, \
                 and this handle only reads"
            );
        }
        if usable && !self.read_only && version < Some(SCHEMA_VERSION) {
            // The build can go on without this, so it waits only shortly.
            if let Err(err) = migrate_schema(&self.db_path, SCHEMA_CHECK_TIMEOUT) {
                tracing::warn!(
                    error = %format!("{err:#}"),
                    db = %self.db_path.display(),
                    "the cache database cannot be updated now; heph uses it as it is, and the \
                     next command tries again",
                );
            }
        }
        if !usable {
            migrate_schema(&self.db_path, hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT)?;
            // Leave one read connection idle in the pool, as the check above
            // does for a database that is already current. The db file can vanish
            // later: a cache dir removed mid-run, or a test's tempdir dropped
            // under a queued trim. A held connection keeps reading the unlinked
            // file. Without one, the next read has to open one, and r2d2 retries
            // that failing open for the pool's full 30 s timeout.
            //
            // This wait uses the timeout of the pool, not `SCHEMA_CHECK_TIMEOUT`.
            // The migration just opened this file, so an open that is still
            // pending here is slow, not failing. On a loaded CI runner the helper
            // thread can take longer than 500 ms to run it, and the shorter
            // timeout would then report the whole cache as unavailable.
            drop(
                self.read_pool
                    .get()
                    .with_context(|| format!("opening a read connection to {:?}", self.db_path))?,
            );
        }
        Ok(())
    }

    /// [`LocalCache::writer`], as its concrete type, so the spill cache can take
    /// the staged bytes back with [`SqliteCacheWriter::into_staged`].
    pub(crate) fn entry_writer(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Box<SqliteCacheWriter>> {
        self.open_entry_writer(addr, hashin, name, Stamp::Now(self.clock.clone()))
    }

    /// [`Self::entry_writer`] recording `written_at` rather than the clock at
    /// commit ([`LocalCache::writer_at`]). A copy passes the stamp of its source.
    /// A remote fill passes NULL, which `max_age_local` reads as expired.
    pub(crate) fn entry_writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        written_at: Option<i64>,
    ) -> Result<Box<SqliteCacheWriter>> {
        self.open_entry_writer(addr, hashin, name, Stamp::At(written_at))
    }

    fn open_entry_writer(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        stamp: Stamp,
    ) -> Result<Box<SqliteCacheWriter>> {
        // No pending registration here: the key becomes pending when the finished
        // spool is *queued*, in `SqliteCacheWriter::commit`. Registering at open
        // would make every reader of the key wait for the caller's whole
        // streaming write (see `PendingTracker::register_and_send`). It also means
        // that a writer dropped without commit leaves no reader waiting.
        Ok(Box::new(SqliteCacheWriter {
            writer_tx: self.writer_tx()?.clone(),
            pending: self.pending.clone(),
            key: Some((Self::key(addr), hashin.to_string(), name.to_string())),
            buf: Some(SpooledTempFile::new(SPOOL_MEM_THRESHOLD)),
            size: 0,
            stamp,
        }))
    }

    /// The committed entry's bytes and `written_at`. One statement is one read
    /// snapshot, so both are of the same write. `None` when absent.
    fn read_stamped_committed(
        &self,
        addr_key: &str,
        hashin: &str,
        name: &str,
    ) -> Result<Option<StampedEntry>> {
        let conn = self.read_conn()?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT data, written_at FROM artifacts WHERE addr=?1 AND hashin=?2 AND name=?3",
            )
            .context("preparing stamped sqlite cache read")?;
        match stmt.query_row(rusqlite::params![addr_key, hashin, name], |row| {
            Ok(StampedEntry {
                bytes: row.get(0)?,
                written_at: row.get(1)?,
            })
        }) {
            Ok(entry) => Ok(Some(entry)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {name} hashin={hashin} stamped")),
        }
    }

    /// `written_at` of the committed entry: unix milliseconds, `None` when the
    /// entry has none or is absent.
    #[cfg(test)]
    fn written_at(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<i64>> {
        Ok(self
            .read_stamped(addr, hashin, name)?
            .and_then(|entry| entry.written_at))
    }

    /// The writer channel, spawning the writer thread (and opening the
    /// read-write connection) on first use.
    fn writer_tx(&self) -> Result<&mpsc::Sender<WriterCmd>> {
        if self.read_only {
            anyhow::bail!("sqlite cache {:?} is opened read-only", self.db_path);
        }
        self.ensure_schema()?;
        self.writer
            .get_or_init(|| self.spawn_writer().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map(|w| &w.tx)
            .map_err(|e| anyhow::anyhow!("sqlite cache {:?} cannot be written: {e}", self.db_path))
    }

    fn spawn_writer(&self) -> Result<Writer> {
        let mut conn = Connection::open(&self.db_path)
            .with_context(|| format!("opening sqlite cache at {:?}", self.db_path))?;
        // Per-connection settings only; the persistent ones (journal mode,
        // auto-vacuum, page size) are the schema's, applied by `migrate_schema`.
        // `journal_size_limit` truncates the WAL back to that size whenever it
        // is reset, so a large batch or a vacuum does not leave it at its
        // high-water mark.
        conn.execute_batch(&format!(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -64000;
             PRAGMA mmap_size = 268435456;
             PRAGMA journal_size_limit = {JOURNAL_SIZE_LIMIT_BYTES};"
        ))
        .context("configuring sqlite cache write connection")?;
        let knobs = self.knobs();
        conn.busy_timeout(knobs.busy_timeout)
            .context("setting the sqlite cache writer busy timeout")?;
        let busy_retry_total = knobs.busy_retry_total;

        let (tx, rx) = mpsc::channel::<WriterCmd>();
        let pending = Arc::clone(&self.pending);
        let db_path = self.db_path.clone();
        let closing = Arc::new(AtomicBool::new(false));
        let thread_closing = Arc::clone(&closing);
        #[cfg(any(test, feature = "test-support"))]
        let gate = Arc::clone(&self.gate);
        let handle = std::thread::Builder::new()
            .name("heph-sqlite-writer".to_string())
            .spawn(move || {
                writer_loop(
                    &mut conn,
                    &WriterEnv {
                        rx: &rx,
                        pending: &pending,
                        db_path: &db_path,
                        closing: &thread_closing,
                        busy_retry_total,
                        busy_since: Cell::new(None),
                        #[cfg(any(test, feature = "test-support"))]
                        gate: &gate,
                    },
                )
            })
            .context("spawning sqlite writer thread")?;
        Ok(Writer {
            tx,
            handle,
            closing,
        })
    }

    fn key(addr: &Addr) -> String {
        addr.format()
    }

    /// A pooled read connection.
    ///
    /// A failure here is usually the connection timeout and rarely a broken
    /// sqlite, so the message names the pool rather than the query. The error of
    /// r2d2 is kept as the source: it tells "no connection became free" from
    /// "could not open a connection at all".
    fn read_conn(&self) -> Result<r2d2::PooledConnection<SqliteConnectionManager>> {
        self.ensure_schema()?;
        self.read_pool.get().with_context(|| {
            format!(
                "acquiring a sqlite read connection: pool of {} exhausted",
                self.read_pool.max_size(),
            )
        })
    }

    /// The presence of a key in the *committed* state, with no regard for the
    /// write queue. One indexed point lookup on a mmap'd read connection; it
    /// never blocks on the writer thread.
    fn exists_committed(&self, addr_key: &str, hashin: &str, name: &str) -> Result<bool> {
        let conn = self.read_conn()?;

        let mut stmt = conn
            .prepare_cached(
                "SELECT 1 FROM artifacts WHERE addr=?1 AND hashin=?2 AND name=?3 LIMIT 1",
            )
            .context("preparing exists lookup")?;
        match stmt.query_row(rusqlite::params![addr_key, hashin, name], |_| Ok(())) {
            Ok(()) => Ok(true),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(e).context("checking artifact existence in sqlite cache"),
        }
    }
}

impl Drop for LocalCacheSQLite {
    fn drop(&mut self) {
        // Nothing to do when nothing was ever written: no writer was spawned.
        if let Some(Ok(Writer {
            tx,
            handle,
            closing,
        })) = self.writer.take()
        {
            // A batch kept out by another process's write lock gets one more
            // attempt, not minutes of retries: the drop must not hang exit.
            closing.store(true, Ordering::Release);
            // Close the channel so the writer thread observes a Disconnected,
            // finishes its queue and exits cleanly.
            drop(tx);
            // The join fails only if the writer thread panicked, and there is
            // nothing useful to do about that here.
            drop(handle.join());
        }
    }
}

/// Bring the database at `db_path` up to [`SCHEMA_VERSION`], creating it (and
/// its directory) if needed.
///
/// Safe against other processes doing the same at the same moment. Migrators
/// serialize on an exclusive `flock` of `<db>-migrate.lock` (waiting at most
/// `wait` for it, and as long again for sqlite's own lock) and re-read the
/// version under it, so only the first one does any work. The `flock` is
/// necessary: switching a database to WAL takes sqlite's exclusive lock
/// *without* consulting the busy handler. If two processes created the same new
/// database without the `flock`, one could fail with "database is locked".
///
/// The DDL and the version stamp commit in one `BEGIN IMMEDIATE` transaction.
/// An older heph, which takes no `flock`, therefore finds all of the objects or
/// none.
fn migrate_schema(db_path: &std::path::Path, wait: Duration) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating sqlite cache dir {parent:?}"))?;
    }
    let _lock = hwalk::migrate_lock::lock_migration(db_path, wait)
        .context("serializing the sqlite cache schema migration")?;

    let mut conn = Connection::open(db_path)
        .with_context(|| format!("opening sqlite cache at {db_path:?}"))?;
    conn.busy_timeout(wait)
        .context("setting sqlite cache busy timeout")?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("reading sqlite cache schema version")?;
    if version >= SCHEMA_VERSION {
        // Another process migrated while this one waited for the lock.
        return Ok(());
    }
    // These pragmas cannot change inside a transaction, so they run outside it.
    // All persist in the file, and WAL must come last. The page size and
    // auto-vacuum only take effect while the header is not written yet, and
    // switching to WAL writes it. An older heph switched to WAL first, so its
    // databases (version 0) have the 4 KiB default and auto-vacuum NONE. On
    // those the page size is a silent no-op, which is harmless: it is a setting
    // of the file, which every sqlite reads.
    //
    // `auto_vacuum = INCREMENTAL` is set only on a database with no tables yet.
    // There it is free, and it lets the end-of-request reclaim return free pages
    // to the filesystem (`cache_db_space`). An existing NONE database stays NONE
    // on open: switching it takes a full `VACUUM`, which rewrites the whole file,
    // and no open may stall on that. `heph tool gc` does it when the disk has
    // room. The mode is stored in the header, so an older heph opens either kind.
    let fresh: bool = conn
        .query_row("SELECT count(*) = 0 FROM sqlite_master", [], |row| {
            row.get(0)
        })
        .context("reading sqlite cache schema")?;
    // Page size first: with `auto_vacuum` ahead of it, the page size stays at the
    // 4 KiB default.
    conn.execute_batch(if fresh {
        "PRAGMA page_size = 8192;
         PRAGMA auto_vacuum = INCREMENTAL;
         PRAGMA journal_mode = WAL;"
    } else {
        "PRAGMA page_size = 8192;
         PRAGMA journal_mode = WAL;"
    })
    .context("setting sqlite cache persistent pragmas")?;
    // One `BEGIN IMMEDIATE` for the DDL and the version stamp. `ALTER TABLE ADD
    // COLUMN` has no `IF NOT EXISTS`, so the step from version 1 to 2 asks
    // `table_info` inside the transaction. An older heph, which takes no migration
    // lock, may have created the table without the column, and a migrator that
    // lost a race finds the column there.
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .context("starting the sqlite cache schema migration")?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS artifacts (
             addr       TEXT NOT NULL,
             hashin     TEXT NOT NULL,
             name       TEXT NOT NULL,
             data       BLOB NOT NULL,
             written_at INTEGER,
             PRIMARY KEY (addr, hashin, name)
         );
         DROP INDEX IF EXISTS idx_artifacts_addr_hashin;",
    )
    .context("initialising sqlite cache schema")?;
    if !has_column(&tx, "artifacts", "written_at")? {
        tx.execute_batch("ALTER TABLE artifacts ADD COLUMN written_at INTEGER;")
            .context("adding written_at to the sqlite cache")?;
    }
    tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
        .context("stamping the sqlite cache schema version")?;
    tx.commit()
        .context("committing the sqlite cache schema migration")?;
    Ok(())
}

/// Whether `table` has a column named `column`.
fn has_column(conn: &Connection, table: &str, column: &str) -> Result<bool> {
    let mut stmt = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .with_context(|| format!("reading the columns of {table}"))?;
    let mut rows = stmt
        .query([])
        .with_context(|| format!("reading the columns of {table}"))?;
    while let Some(row) = rows
        .next()
        .with_context(|| format!("reading the columns of {table}"))?
    {
        if row.get_ref(1)?.as_str()? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Releases every slot still registered when the writer thread goes away, so that
/// a reader waiting on one falls through to the DB and observes NotFound.
///
/// Without this, a panic in [`writer_loop`] would leave the whole map registered.
/// A task awaiting a `PendingWrite` would then hang forever, with no timeout and
/// no error. Draining on unwind turns that hang into a cache miss.
struct DrainOnExit<'a>(&'a PendingTracker);

impl Drop for DrainOnExit<'_> {
    fn drop(&mut self) {
        let stranded: Vec<Arc<PendingSlot>> = {
            let mut m = self.0.map.lock().expect("pending tracker poisoned");
            m.drain().map(|(_, slot)| slot).collect()
        };
        if !stranded.is_empty() {
            tracing::error!(
                slots = stranded.len(),
                "sqlite cache writer thread exited with writes still queued; releasing waiters"
            );
        }
        for slot in stranded {
            slot.settle(false);
        }
    }
}

/// Bytes a command will move inside the transaction. A delete is one indexed
/// `DELETE` and moves none, so only [`WRITE_BATCH_MAX`] limits a batch of them.
fn write_bytes(cmd: &WriterCmd) -> i64 {
    match cmd {
        WriterCmd::Write(job) => job.size,
        WriterCmd::Delete(_) | WriterCmd::Maintain(_) => 0,
    }
}

/// Take `first` plus whatever is already queued, up to [`WRITE_BATCH_MAX`] jobs
/// or [`WRITE_BATCH_MAX_BYTES`] of blob data, whichever comes first. A
/// maintenance job is not a write: it ends the batch and goes onto `maintenance`,
/// and the writes queued after it wait for it.
fn collect_batch(
    first: WriterCmd,
    rx: &mpsc::Receiver<WriterCmd>,
    maintenance: &mut VecDeque<MaintainJob>,
) -> Vec<WriterCmd> {
    let mut batch = Vec::with_capacity(WRITE_BATCH_MAX);
    let mut batch_bytes = write_bytes(&first);
    batch.push(first);
    // The byte check is *before* the `try_recv`, so a first job that is already
    // over the cap goes alone.
    while batch.len() < WRITE_BATCH_MAX && batch_bytes < WRITE_BATCH_MAX_BYTES {
        match rx.try_recv() {
            Ok(WriterCmd::Maintain(job)) => {
                maintenance.push_back(job);
                break;
            }
            Ok(cmd) => {
                batch_bytes = batch_bytes.saturating_add(write_bytes(&cmd));
                batch.push(cmd);
            }
            Err(_) => break,
        }
    }
    batch
}

/// What the writer thread works with besides its connection.
struct WriterEnv<'a> {
    rx: &'a mpsc::Receiver<WriterCmd>,
    pending: &'a PendingTracker,
    db_path: &'a std::path::Path,
    /// See [`Writer::closing`].
    closing: &'a AtomicBool,
    /// [`WRITE_BUSY_RETRY_TOTAL`], or a test's override of it.
    busy_retry_total: Duration,
    /// When another process's lock first kept a batch out, since the last
    /// commit: the start of the writer-wide busy deadline (see
    /// [`commit_with_retry`]). `None` while batches commit.
    busy_since: Cell<Option<Instant>>,
    #[cfg(any(test, feature = "test-support"))]
    gate: &'a WriterGate,
}

fn writer_loop(conn: &mut Connection, env: &WriterEnv<'_>) {
    let _drain = DrainOnExit(env.pending);
    let mut maintenance: VecDeque<MaintainJob> = VecDeque::new();
    loop {
        let first = match maintenance.pop_front() {
            Some(job) => WriterCmd::Maintain(job),
            None => match env.rx.recv() {
                Ok(cmd) => cmd,
                Err(_) => return,
            },
        };

        #[cfg(any(test, feature = "test-support"))]
        env.gate.wait_while_closed();

        match first {
            WriterCmd::Maintain(job) => run_maintenance(conn, env, &mut maintenance, job),
            cmd => write_batch(conn, env, &mut maintenance, cmd),
        }
    }
}

/// How long the writer keeps retrying while another process's write lock
/// keeps its batches out (`SQLITE_BUSY` after the connection's busy timeout).
/// It is counted across batches, from the first refusal since the last commit.
///
/// It is long enough to outlast a `heph tool gc` in another process that converts
/// a large `cache.db`: its `VACUUM` holds the write lock for the whole rewrite.
/// It is bounded because the holder can be stuck, e.g. a suspended gc. That must
/// not block the writer, every reader of a queued key, and the exit of the
/// process forever.
pub(crate) const WRITE_BUSY_RETRY_TOTAL: Duration = Duration::from_secs(5 * 60);
/// The longest pause between two attempts of a kept-out batch.
const WRITE_BUSY_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Whether `e` is sqlite reporting another connection's lock.
///
/// `SQLITE_BUSY` only. Without shared-cache mode, which heph never enables,
/// `SQLITE_LOCKED` is a conflict inside this one connection, e.g. a statement
/// that still reads a table being dropped. No other process releases it, so
/// retrying would only use up the deadline.
fn is_busy(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<rusqlite::Error>())
        .any(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
}

/// [`process_batch`], retried while another process's write lock keeps it out.
/// It gives up once the lock has kept the writer out for
/// [`WriterEnv::busy_retry_total`], or when the cache is `closing`: a dropped
/// cache must not hang the exit of its owner.
///
/// The deadline belongs to the writer, not to the batch. It starts at the first
/// refusal since the last commit ([`WriterEnv::busy_since`]) and only a commit
/// resets it. Once it has passed, each later batch gets a single attempt, of one
/// busy timeout, until one commits. A lock that is never released therefore
/// costs the whole queue one deadline plus one busy timeout per batch.
///
/// A failed attempt rolled back, so the next one starts from nothing. Each
/// attempt waits for the busy timeout itself; the pause only spaces them. A batch
/// that is given up on is lost. That is normally a cache miss, but see the module
/// docs of `cache_db_space` for when it is not.
fn commit_with_retry(
    conn: &mut Connection,
    batch: &mut [WriterCmd],
    env: &WriterEnv<'_>,
) -> Result<()> {
    let mut pause = Duration::from_millis(50);
    let mut attempts: u32 = 0;
    loop {
        let err = match process_batch(conn, batch) {
            Ok(()) => {
                if let Some(since) = env.busy_since.take() {
                    tracing::info!(
                        attempts = attempts + 1,
                        kept_out = ?since.elapsed(),
                        "sqlite cache writer: batch committed after another process released the lock",
                    );
                }
                return Ok(());
            }
            Err(e) => e,
        };
        attempts = attempts.saturating_add(1);
        if !is_busy(&err) {
            return Err(err.context(format!("after {attempts} attempt(s)")));
        }
        let since = env.busy_since.get().unwrap_or_else(|| {
            tracing::warn!(
                error = %format!("{err:#}"),
                "sqlite cache writer: another process holds cache.db's write lock; retrying",
            );
            let now = Instant::now();
            env.busy_since.set(Some(now));
            now
        });
        let kept_out = since.elapsed();
        if kept_out >= env.busy_retry_total || env.closing.load(Ordering::Acquire) {
            return Err(err.context(format!(
                "after {attempts} attempt(s); the write lock has kept the writer out for {kept_out:?}"
            )));
        }
        std::thread::sleep(pause.min(env.busy_retry_total.saturating_sub(kept_out)));
        pause = pause.saturating_mul(2).min(WRITE_BUSY_BACKOFF_MAX);
    }
}

/// Commit `first` and the writes queued behind it as one batch.
fn write_batch(
    conn: &mut Connection,
    env: &WriterEnv<'_>,
    maintenance: &mut VecDeque<MaintainJob>,
    first: WriterCmd,
) {
    let pending = env.pending;
    let mut batch = collect_batch(first, env.rx, maintenance);

    // Its slots stay pending while it is retried: a reader of one of its keys
    // waits for the write rather than reading the key as absent.
    let committed = commit_with_retry(conn, &mut batch, env);
    if let Err(e) = &committed {
        tracing::error!(error = %format!("{e:#}"), "sqlite cache writer: batch failed");
    }

    // The pending slots are released even when the batch failed, or their readers
    // would hang. After a failed write a reader finds NotFound in the DB, which is
    // correct. A failed delete is an error to whoever waits for it.
    let landed = committed.is_ok();
    for cmd in &batch {
        match cmd {
            WriterCmd::Write(j) => pending.settle(&j.key, &j.slot, landed),
            WriterCmd::Delete(j) => pending.settle(&j.key, &j.slot, landed),
            WriterCmd::Maintain(_) => {}
        }
    }
}

/// Run one maintenance pass, committing the writes queued meanwhile between
/// its chunks, so a vacuum delays a cache write by at most one chunk. The
/// requester reports a failure, which never affects the write path.
fn run_maintenance(
    conn: &mut Connection,
    env: &WriterEnv<'_>,
    maintenance: &mut VecDeque<MaintainJob>,
    job: MaintainJob,
) {
    let MaintainJob {
        kind,
        keep_going,
        reply,
        #[cfg(test)]
        mut on_chunk,
    } = job;
    #[cfg(test)]
    let mut chunk = 0usize;
    let mut between = |conn: &mut Connection| -> bool {
        #[cfg(test)]
        {
            if let Some(hook) = on_chunk.as_mut() {
                hook(chunk, conn);
            }
            chunk += 1;
        }
        // Commit what queued up during the chunk. A closed channel means the
        // cache is being dropped: stop at this boundary.
        loop {
            match env.rx.try_recv() {
                Ok(WriterCmd::Maintain(job)) => maintenance.push_back(job),
                Ok(cmd) => {
                    #[cfg(any(test, feature = "test-support"))]
                    env.gate.wait_while_closed();
                    write_batch(conn, env, maintenance, cmd);
                }
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    };
    let res = cache_db_space::run(conn, env.db_path, &kind, &*keep_going, &mut between);
    if res.is_err() {
        // Whatever failed may have left a transaction open; the next write
        // batch must not start inside it.
        if !conn.is_autocommit() {
            drop(conn.execute_batch("ROLLBACK;"));
        }
    }
    // The requester may have given up waiting; the report then has no reader.
    drop(reply.send(res));
}

fn process_batch(conn: &mut Connection, batch: &mut [WriterCmd]) -> Result<()> {
    let tx = conn
        .transaction()
        .context("starting sqlite write transaction")?;

    for cmd in batch.iter_mut() {
        match cmd {
            WriterCmd::Write(job) => {
                tx.prepare_cached(
                    "INSERT OR REPLACE INTO artifacts (addr, hashin, name, data, written_at) \
                     VALUES (?1, ?2, ?3, zeroblob(?4), ?5)",
                )
                .and_then(|mut stmt| {
                    stmt.execute(rusqlite::params![
                        job.key.0,
                        job.key.1,
                        job.key.2,
                        job.size,
                        job.written_at_ms
                    ])
                })
                .with_context(|| {
                    format!(
                        "inserting artifact {addr}/{hashin}/{name}",
                        addr = job.key.0,
                        hashin = job.key.1,
                        name = job.key.2
                    )
                })?;
                let row_id = tx.last_insert_rowid();
                let mut blob = tx
                    .blob_open(rusqlite::MAIN_DB, "artifacts", "data", row_id, false)
                    .with_context(|| format!("opening blob for {}", job.key.2))?;
                job.buf
                    .seek(io::SeekFrom::Start(0))
                    .with_context(|| format!("rewinding spool for {}", job.key.2))?;
                io::copy(&mut job.buf, &mut blob)
                    .with_context(|| format!("writing blob for {}", job.key.2))?;
            }
            WriterCmd::Delete(job) => {
                tx.prepare_cached("DELETE FROM artifacts WHERE addr=?1 AND hashin=?2 AND name=?3")
                    .and_then(|mut stmt| {
                        stmt.execute(rusqlite::params![job.key.0, job.key.1, job.key.2])
                    })
                    .with_context(|| {
                        format!(
                            "deleting artifact {addr}/{hashin}/{name}",
                            addr = job.key.0,
                            hashin = job.key.1,
                            name = job.key.2
                        )
                    })?;
            }
            // `collect_batch` never puts one in a batch.
            WriterCmd::Maintain(_) => {}
        }
    }

    tx.commit().context("committing sqlite write transaction")?;
    Ok(())
}

impl LocalCache for LocalCacheSQLite {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
        let addr_key = Self::key(addr);
        self.pending.wait_if_pending(&addr_key, hashin, name);

        let conn = self.read_conn()?;
        let mut blob = open_blob(&conn, &addr_key, hashin, name)?;
        let blob_len = blob.len();

        if blob_len <= self.inline_threshold {
            let mut buf = Vec::with_capacity(blob_len);
            io::copy(&mut blob, &mut buf)
                .with_context(|| format!("reading small blob for {name}"))?;
            let arc: Arc<[u8]> = Arc::from(buf);
            return Ok(SizedReader {
                size: blob_len as u64,
                reader: Box::new(io::Cursor::new(arc.clone())),
                bytes: Some(arc),
            });
        }

        // Release the lookup's connection before acquiring the semaphore and
        // another connection. The key is then looked up again, because a rowid is
        // only valid inside the snapshot it was read in (see `open_blob`). If the
        // key is gone by then, that is a miss.
        drop(blob);
        drop(conn);

        // Semaphore acquired before pool, to bound the streaming reads (each
        // holding a pooled connection) to the permit budget.
        let permit = self.pipe_sem.acquire();
        let blob = OwnedBlob::new(self.read_conn()?, &addr_key, hashin, name)?;
        let size = blob.len() as u64;

        // The consumer reads the blob directly, and gets a read error as one. When
        // the reader drops, the connection goes back to the pool, and then the
        // permit is released.
        Ok(SizedReader {
            size,
            reader: Box::new(GuardedReader {
                inner: blob,
                _permit: permit,
            }),
            bytes: None,
        })
    }

    /// A blob that [`reader`](Self::reader) reads inline. `None` if there is no such blob,
    /// or if the read would have to wait: for the schema check, for the commit of a queued
    /// write of the key, or for a connection. Only an idle connection is taken, because the
    /// pool's helper thread opens new ones.
    fn read_now(&self, addr: &Addr, hashin: &str, name: &str) -> Option<Arc<[u8]>> {
        self.schema.get()?.as_ref().ok()?;
        let addr_key = Self::key(addr);
        if self.pending.pending(&addr_key, hashin, name).is_some() {
            return None;
        }
        let conn = self.read_pool.try_get()?;
        let mut blob = open_blob(&conn, &addr_key, hashin, name).ok()?;
        if blob.len() > self.inline_threshold {
            return None;
        }
        let mut buf = Vec::with_capacity(blob.len());
        io::copy(&mut blob, &mut buf).ok()?;
        Some(buf.into())
    }

    fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
        Ok(self.entry_writer(addr, hashin, name)?)
    }

    fn writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        written_at: Option<i64>,
    ) -> Result<Box<dyn EntryWriter>> {
        Ok(self.entry_writer_at(addr, hashin, name, written_at)?)
    }

    fn read_stamped(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<StampedEntry>> {
        let addr_key = Self::key(addr);
        self.pending.wait_if_pending(&addr_key, hashin, name);
        self.read_stamped_committed(&addr_key, hashin, name)
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        let addr_key = Self::key(addr);
        self.pending.wait_if_pending(&addr_key, hashin, name);
        self.exists_committed(&addr_key, hashin, name)
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
        // Report the queue rather than wait on it. Do not call `self.exists` here:
        // its `wait_if_pending` would park the thread on a slot registered after
        // the check below.
        //
        // A write queued between the check and the SELECT is not seen. "Absent" is
        // a correct answer then, because nothing orders this reader after that
        // write.
        let addr_key = Self::key(addr);
        if let Some(slot) = self.pending.pending(&addr_key, hashin, name) {
            return Ok(Existence::Queued(PendingWrite::new(slot.wait_async())));
        }
        Ok(Existence::Committed(
            self.exists_committed(&addr_key, hashin, name)?,
        ))
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        // The inherent method of the same name: one indexed point lookup, no
        // `wait_if_pending`.
        Self::exists_committed(self, &Self::key(addr), hashin, name)
    }

    /// One point lookup of `length(data)`. The default implementation opens a
    /// `reader`, which takes a streaming permit and a second connection for a
    /// large blob.
    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<u64>> {
        let addr_key = Self::key(addr);
        self.pending.wait_if_pending(&addr_key, hashin, name);
        let conn = self.read_conn()?;
        let mut stmt = conn
            .prepare_cached(
                "SELECT length(data) FROM artifacts WHERE addr=?1 AND hashin=?2 AND name=?3",
            )
            .context("preparing stored size lookup")?;
        match stmt.query_row(rusqlite::params![addr_key, hashin, name], |row| {
            row.get::<_, i64>(0)
        }) {
            Ok(len) => Ok(Some(u64::try_from(len).unwrap_or(0))),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e)
                .with_context(|| format!("looking up the stored size of {name} in sqlite cache")),
        }
    }

    fn list_targets(&self) -> Result<TargetStream> {
        // Stream distinct addrs over a channel. The producer holds one pooled
        // connection and a `SELECT DISTINCT addr` cursor on a dedicated thread.
        // The channel is bounded, so a slow consumer (GC locks and resolves each
        // target) slows the producer instead of buffering every target in memory.
        let conn = self.read_conn()?;
        let (tx, rx) = mpsc::sync_channel::<Result<String>>(256);
        // Dedicated thread (not rayon) so a saturated rayon pool can't starve
        // this long-lived producer and deadlock the consumer on `recv`.
        std::thread::Builder::new()
            .name("heph-gc-list-targets".to_string())
            .spawn(move || {
                let mut stmt = match conn.prepare(LIST_ADDRS_SQL) {
                    Ok(s) => s,
                    Err(e) => {
                        drop(tx.send(Err(anyhow::Error::from(e).context("prepare list_targets"))));
                        return;
                    }
                };
                match stmt.query_map([], |row| row.get::<_, String>(0)) {
                    Ok(rows) => {
                        for row in rows {
                            let item = row.context("read target addr row");
                            if tx.send(item).is_err() {
                                break; // consumer dropped
                            }
                        }
                    }
                    Err(e) => {
                        drop(tx.send(Err(anyhow::Error::from(e).context("query list_targets"))));
                    }
                }
            })
            .context("spawning gc list-targets thread")?;
        Ok(Box::new(rx.into_iter()))
    }

    fn list_target_entries(&self, addr: &Addr) -> Result<Vec<String>> {
        let key = Self::key(addr);
        let conn = self.read_conn()?;
        let mut stmt = conn
            .prepare_cached(LIST_HASHINS_SQL)
            .context("preparing list_target_entries query")?;
        let rows = stmt
            .query_map([&key], |row| row.get::<_, String>(0))
            .with_context(|| format!("listing entries for {addr}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("collecting entries for {addr}"))
    }

    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
        let key = Self::key(addr);
        self.pending.wait_revision(&key, hashin);
        let conn = self.read_conn()?;
        let mut stmt = conn
            .prepare_cached(LIST_NAMES_SQL)
            .context("preparing list_entry_names query")?;
        let rows = stmt
            .query_map([key.as_str(), hashin], |row| row.get::<_, String>(0))
            .with_context(|| format!("listing the entry names of {addr} {hashin}"))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("collecting the entry names of {addr} {hashin}"))
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
        let key = (Self::key(addr), hashin.to_string(), name.to_string());
        let slot = self
            .pending
            .register_and_send(self.writer_tx()?, key, |key, slot| {
                WriterCmd::Delete(DeleteJob { key, slot })
            })
            .context("queueing a cache delete: sqlite writer thread is gone")?;
        // A delete must have landed before the caller continues, because GC counts
        // the bytes it freed. So this waits, and `delete` parks its thread by
        // contract: its callers (`gc_entry`, `SpillWriter::spill`) must be on the
        // blocking pool or a dedicated OS thread, never on a runtime worker.
        anyhow::ensure!(
            slot.wait(),
            "the cache could not commit the delete of {name}"
        );
        Ok(())
    }

    /// Queue every delete, then wait on them all. The writer thread drains
    /// them into one batch, so a revision costs one commit instead of one per
    /// artifact. An error when any did not commit. Parks the thread, like
    /// [`delete`](Self::delete).
    fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        let mut slots = Vec::with_capacity(names.len());
        let queued = self.queue_deletes(addr, hashin, names, |slot| slots.push(slot));
        // Waited on even when a later send failed, so whatever was queued has
        // settled before the caller sees the error.
        let lost = slots.iter().filter(|slot| !slot.wait()).count();
        queued?;
        anyhow::ensure!(
            lost == 0,
            "the cache could not commit {lost} of {} deletes",
            slots.len()
        );
        Ok(())
    }

    fn queue_delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        self.queue_deletes(addr, hashin, names, |_| {})
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        let addr_key = Self::key(addr);
        self.pending.wait_if_pending(&addr_key, hashin, name);

        Ok(Some(Box::new(OwnedBlob::new(
            self.read_conn()?,
            &addr_key,
            hashin,
            name,
        )?)))
    }
}

/// Look up a key's row and open its blob, both in one read snapshot.
/// [`NotFoundError`] when the key has no row.
///
/// A rowid names a row only inside the snapshot it was read in. In a later
/// transaction the same rowid can belong to another key, and the blob would be a
/// wrong cache hit. This happens in two ways:
///
/// - Another process deletes the row, and inserts a different key that reuses
///   the rowid.
/// - A `VACUUM` renumbers the rows, because `artifacts` has no `INTEGER PRIMARY
///   KEY`.
///
/// So the lookup's cursor is kept open, its statement unreset, until the blob
/// is open. The read transaction of a connection, and with it its snapshot in
/// WAL mode, lasts while any of its statements is active. The lookup and the open
/// therefore see one snapshot. Once open, the blob is that active statement, and
/// every read through it sees the same snapshot until it is dropped.
fn open_blob<'c>(
    conn: &'c Connection,
    addr_key: &str,
    hashin: &str,
    name: &str,
) -> Result<rusqlite::blob::Blob<'c>> {
    let mut stmt = conn
        .prepare_cached("SELECT rowid FROM artifacts WHERE addr=?1 AND hashin=?2 AND name=?3")
        .context("preparing sqlite cache lookup")?;
    let lookup_failed = || format!("looking up {name} hashin={hashin} in sqlite cache");
    let mut rows = stmt
        .query(rusqlite::params![addr_key, hashin, name])
        .with_context(lookup_failed)?;
    // Not stepped again: a step to the end of the result would end the
    // statement, and the read transaction with it, before the blob opens.
    let row_id: i64 = match rows.next().with_context(lookup_failed)? {
        Some(row) => row.get(0).with_context(lookup_failed)?,
        None => return Err(anyhow::anyhow!(NotFoundError)),
    };
    #[cfg(test)]
    after_rowid_lookup(row_id);
    let blob = conn
        .blob_open(rusqlite::MAIN_DB, "artifacts", "data", row_id, true)
        .with_context(|| format!("opening blob for {name} hashin={hashin}"))?;
    // Only now: the open blob holds the read transaction from here on.
    drop(rows);
    Ok(blob)
}

#[cfg(test)]
type RowidHook = Box<dyn FnOnce(i64)>;

#[cfg(test)]
thread_local! {
    /// Test hook, run on the reading thread between a read's rowid lookup and
    /// its blob open, with the rowid. Taken by its first run.
    static AFTER_ROWID_LOOKUP: std::cell::RefCell<Option<RowidHook>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn after_rowid_lookup(row_id: i64) {
    if let Some(hook) = AFTER_ROWID_LOOKUP.with_borrow_mut(Option::take) {
        hook(row_id);
    }
}

/// Owns both a pooled sqlite connection and a `Blob` opened against it.
///
/// `rusqlite::blob::Blob<'conn>` borrows its connection, and we extend that
/// borrow to `'static` to store the two together. Two things make it sound, and
/// **both** are required:
///
/// 1. *Drop order*: `blob` is declared before `_conn`, and Rust drops fields in
///    declaration order, so the blob is finalized while its connection is alive.
/// 2. *A stable address*: the connection is behind a `Box`, so the
///    `&Connection` the blob captured stays valid when this struct is moved.
///
/// Do **not** optimize the `Box` away. [`r2d2::PooledConnection`] stores its
/// `Connection` inline. Without the `Box`, the borrow would be taken from a local
/// that is then *moved* into the returned struct, and moved again by every
/// `Box::new` and return after it. The blob would point at a dead stack slot, and
/// reads would go through a dangling pointer. The symptom is that the `RefCell`
/// of the connection looks already mutably borrowed: `Blob::read` panics, then
/// the drop of this struct panics too, which aborts the whole process. With the
/// `Box`, the address that the blob captured outlives the moves.
struct OwnedBlob {
    blob: rusqlite::blob::Blob<'static>,
    /// Boxed for a stable address; see the type doc. Never dereferenced here:
    /// it keeps the connection alive and in place for `blob`.
    _conn: Box<r2d2::PooledConnection<SqliteConnectionManager>>,
}

// SAFETY: rusqlite::Connection is Send. The blob holds a raw sqlite3
// statement pointer whose ownership transfers with the connection. Both
// fields are Send-compatible; the borrow we extended to 'static is local
// to this struct and never observed externally.
unsafe impl Send for OwnedBlob {}

impl OwnedBlob {
    /// Open the key's blob on `conn` through [`open_blob`]: [`NotFoundError`]
    /// when the key has no row.
    fn new(
        conn: r2d2::PooledConnection<SqliteConnectionManager>,
        addr_key: &str,
        hashin: &str,
        name: &str,
    ) -> Result<Self> {
        // Box BEFORE borrowing: the blob captures an address that must survive
        // this struct being moved out of `new`. See the type doc.
        let conn = Box::new(conn);
        let conn_ref: &Connection = &conn;
        let blob = open_blob(conn_ref, addr_key, hashin, name)?;
        // SAFETY: `blob` borrows the `Connection` inside the heap allocation
        // `conn` owns, which this struct keeps alive and never moves (moving the
        // `Box` moves the pointer, not the pointee). Field order drops `blob`
        // first, so the borrow never outlives the connection.
        let blob_static: rusqlite::blob::Blob<'static> = unsafe { std::mem::transmute(blob) };
        Ok(Self {
            blob: blob_static,
            _conn: conn,
        })
    }

    /// The blob's size, in the snapshot it was opened in.
    fn len(&self) -> usize {
        self.blob.len()
    }
}

impl io::Read for OwnedBlob {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.blob.read(buf)
    }
}

impl io::Seek for OwnedBlob {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.blob.seek(pos)
    }
}

pub(crate) struct SqliteCacheWriter {
    writer_tx: mpsc::Sender<WriterCmd>,
    pending: Arc<PendingTracker>,
    key: Option<Key>,
    buf: Option<SpooledTempFile>,
    size: usize,
    /// What `written_at` records.
    stamp: Stamp,
}

/// What a [`SqliteCacheWriter`] records as the entry's `written_at`.
enum Stamp {
    /// The clock, read at commit: an entry this heph just built.
    Now(Arc<WallClock>),
    /// A given write time, or NULL: a copy keeps its source's, a remote fill
    /// has none ([`LocalCache::writer_at`]).
    At(Option<i64>),
}

impl io::Write for SqliteCacheWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self
            .buf
            .as_mut()
            .expect("writer buffer missing")
            .write(buf)?;
        self.size += n;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.buf.as_mut().expect("writer buffer missing").flush()
    }
}

impl EntryWriter for SqliteCacheWriter {
    fn commit(mut self: Box<Self>) -> Result<()> {
        let (Some(key), Some(buf)) = (self.key.take(), self.buf.take()) else {
            // `commit` consumes the writer, so the fields can only be gone if a
            // previous commit already took them.
            anyhow::bail!("sqlite cache writer already committed");
        };

        let size = i64::try_from(self.size).with_context(|| {
            format!(
                "sqlite cache write of {}/{}/{} is too large to address ({} bytes)",
                key.0, key.1, key.2, self.size
            )
        })?;

        // Stamped at enqueue, not at the batch commit. The entry is complete
        // here, and it must not look younger because another process's lock
        // delayed the batch.
        let written_at_ms = match &self.stamp {
            Stamp::Now(clock) => Some(clock.now_ms()),
            Stamp::At(at) => *at,
        };
        // The key becomes pending here, at enqueue, and not at open (see
        // `PendingTracker::register_and_send`). From this point `exists` and
        // `reader` wait for the writer thread's batch commit rather than answering
        // from stale committed state.
        self.pending
            .register_and_send(&self.writer_tx, key, move |key, slot| {
                WriterCmd::Write(WriteJob {
                    key,
                    buf,
                    size,
                    written_at_ms,
                    slot,
                })
            })
            // `register_and_send` rolled the registration back, so readers go to
            // the DB and find NotFound instead of waiting forever.
            .context("queueing a cache write: sqlite writer thread is gone")?;
        Ok(())
    }
}

impl SqliteCacheWriter {
    /// Abandon the entry, as a drop would, but hand back the bytes written so
    /// far, rewound to the first one. Nothing reaches the cache.
    ///
    /// The spill cache uses this to move a staged prefix to its FS store without
    /// writing it to sqlite first. Nothing is queued or registered before
    /// `commit`, so no reader of the key waits on it.
    pub(crate) fn into_staged(mut self) -> Result<SpooledTempFile> {
        let (Some(key), Some(mut buf)) = (self.key.take(), self.buf.take()) else {
            anyhow::bail!("sqlite cache writer already committed");
        };
        buf.seek(io::SeekFrom::Start(0))
            .with_context(|| format!("rewinding spool for {}", key.2))?;
        Ok(buf)
    }
}

impl Drop for SqliteCacheWriter {
    fn drop(&mut self) {
        // Dropped without commit: discard the spool. The key is registered only at
        // enqueue, in `commit`, so no reader is waiting for it.
        let (Some(key), Some(buf)) = (self.key.take(), self.buf.take()) else {
            return;
        };
        drop(buf);
        tracing::debug!(
            addr = key.0,
            hashin = key.1,
            name = key.2,
            "uncommitted sqlite cache write discarded"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use tempfile::tempdir;

    fn open(path: &std::path::Path) -> Result<LocalCacheSQLite> {
        LocalCacheSQLite::with_pipe_limit(path.to_path_buf(), 1024, 4)
    }

    fn put(cache: &LocalCacheSQLite, addr: &Addr, name: &str, data: &[u8]) -> Result<()> {
        let mut w = cache.writer(addr, "h", name)?;
        w.write_all(data)?;
        w.commit()
    }

    fn user_version(path: &std::path::Path) -> Result<i64> {
        Ok(Connection::open(path)?.query_row("PRAGMA user_version", [], |r| r.get(0))?)
    }

    fn has_index(path: &std::path::Path) -> Result<bool> {
        Ok(Connection::open(path)?.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = 'idx_artifacts_addr_hashin'",
            [],
            |r| r.get::<_, i64>(0),
        )? == 1)
    }

    /// Construction opens nothing, and a cache that is only read never opens the
    /// read-write connection or spawns the writer thread.
    #[test]
    fn nothing_opens_until_used_and_reads_never_spawn_the_writer() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("sub").join("cache.db");
        {
            let cache = open(&path)?;
            assert!(!path.exists(), "construction must not create the database");
            put(&cache, &make_addr("pkg", "t"), "a", b"x")?;
        }
        let cache = open(&path)?;
        assert!(cache.exists(&make_addr("pkg", "t"), "h", "a")?);
        assert!(!cache.exists(&make_addr("pkg", "t"), "h", "b")?);
        assert!(
            cache.writer.get().is_none(),
            "a read-only use must not spawn the writer"
        );
        Ok(())
    }

    /// A read-only handle reads what a writer committed, and never creates,
    /// migrates or writes the database: a missing one stays missing.
    #[test]
    fn a_read_only_handle_reads_and_never_writes() -> Result<()> {
        let dir = tempdir()?;
        let missing = dir.path().join("none").join("cache.db");
        let ro = LocalCacheSQLite::open_read_only(missing.clone())?;
        let addr = make_addr("pkg", "t");
        assert!(ro.reader(&addr, "h", "a").is_err());
        assert!(ro.writer(&addr, "h", "a").is_err());
        assert!(!missing.exists(), "a read-only handle created the database");

        let path = dir.path().join("cache.db");
        put(&open(&path)?, &addr, "a", b"bytes")?;
        let ro = LocalCacheSQLite::open_read_only(path)?;
        let mut read = Vec::new();
        ro.reader(&addr, "h", "a")?.reader.read_to_end(&mut read)?;
        assert_eq!(read, b"bytes");
        assert!(
            ro.writer(&addr, "h", "b").is_err(),
            "a read-only handle wrote"
        );
        assert!(ro.writer.get().is_none(), "nor spawned the writer");
        Ok(())
    }

    /// The read connection left idle after a migration may be slow to open,
    /// because a loaded machine schedules the pool's one helper thread late. That
    /// is not a failure. With the 500 ms wait of the schema check, a busy CI
    /// runner reports the cache unavailable (`timed out waiting for connection`).
    #[test]
    fn a_slow_read_open_after_migration_does_not_fail_the_cache() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pool_config_and_connect_delay(
            dir.path().join("cache.db"),
            1024,
            4,
            read_pool_headroom(4),
            READ_POOL_TIMEOUT,
            SCHEMA_CHECK_TIMEOUT * 3,
        )?;
        assert!(!cache.exists(&make_addr("pkg", "t"), "h", "a")?);
        Ok(())
    }

    #[test]
    fn a_fresh_database_is_stamped_with_the_schema_version() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        assert!(!cache.exists(&make_addr("pkg", "t"), "h", "a")?);
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert!(!has_index(&path)?);
        Ok(())
    }

    /// At the current version the DDL is skipped: an index it would drop stays.
    /// Below that version the DDL runs and the version is stamped.
    #[test]
    fn ddl_runs_only_when_the_schema_version_is_behind() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        put(&open(&path)?, &addr, "a", b"x")?;

        // Current version, index created by hand: a reopen must not notice.
        Connection::open(&path)?
            .execute_batch("CREATE INDEX idx_artifacts_addr_hashin ON artifacts (addr, hashin);")?;
        let cache = open(&path)?;
        assert!(cache.exists(&addr, "h", "a")?);
        put(&cache, &addr, "b", b"y")?;
        drop(cache);
        assert!(
            has_index(&path)?,
            "DDL must be skipped at the current version"
        );

        // An older database (version 0): the DDL is applied and the version set.
        Connection::open(&path)?.execute_batch("PRAGMA user_version = 0;")?;
        let cache = open(&path)?;
        assert!(cache.exists(&addr, "h", "b")?, "migration keeps the data");
        drop(cache);
        assert!(!has_index(&path)?, "DDL must run on an older database");
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        Ok(())
    }

    /// Takes the database at `path` back to schema version 2, as the heph that
    /// wrote that version leaves it.
    fn to_version_2(path: &std::path::Path) -> Result<()> {
        Connection::open(path)?.execute_batch(
            "CREATE INDEX idx_artifacts_addr_hashin ON artifacts (addr, hashin);
             PRAGMA user_version = 2;",
        )?;
        Ok(())
    }

    /// Version 2 to 3 drops the index and keeps every row and its write time.
    #[test]
    fn a_version_2_database_loses_the_index_and_keeps_its_rows() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        let cache = open(&path)?;
        put(&cache, &addr, "a", b"bytes")?;
        let written_at = cache.written_at(&addr, "h", "a")?;
        assert!(written_at.is_some());
        drop(cache);
        to_version_2(&path)?;

        let cache = open(&path)?;
        let entry = cache.read_stamped(&addr, "h", "a")?.expect("the row");
        assert_eq!(entry.bytes, b"bytes");
        assert_eq!(entry.written_at, written_at);
        assert!(!has_index(&path)?);
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        Ok(())
    }

    /// A read-only handle cannot migrate, so it reads a version 2 database as
    /// it is. A version 1 database has no `written_at` and is refused.
    #[test]
    fn a_read_only_handle_reads_a_version_2_database_and_leaves_it() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        put(&open(&path)?, &addr, "a", b"bytes")?;
        to_version_2(&path)?;

        let ro = LocalCacheSQLite::open_read_only(path.clone())?;
        let entry = ro.read_stamped(&addr, "h", "a")?.expect("the row");
        assert_eq!(entry.bytes, b"bytes");
        assert!(has_index(&path)?);
        assert_eq!(user_version(&path)?, 2);

        let old = dir.path().join("old.db");
        none_db(&old, &addr)?;
        let ro = LocalCacheSQLite::open_read_only(old.clone())?;
        let err = ro.reader(&addr, "h", "keep").map(drop).unwrap_err();
        assert!(
            format!("{err:#}").contains("below schema version 2"),
            "{err:#}"
        );
        assert_eq!(user_version(&old)?, 1);
        Ok(())
    }

    /// Another process can hold the write lock for long, as a `VACUUM` does. This
    /// heph can use a version 2 database as it is, so it must not lose its cache
    /// over a migration that has to wait. The next open migrates.
    #[test]
    fn a_version_2_database_that_cannot_be_migrated_now_is_used_as_it_is() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        put(&open(&path)?, &addr, "a", b"bytes")?;
        to_version_2(&path)?;

        let other = Connection::open(&path)?;
        other.execute_batch("BEGIN IMMEDIATE;")?;
        let cache = open(&path)?;
        let entry = cache.read_stamped(&addr, "h", "a")?.expect("the row");
        assert_eq!(entry.bytes, b"bytes");
        assert_eq!(user_version(&path)?, 2);
        other.execute_batch("ROLLBACK;")?;

        put(&cache, &addr, "b", b"more")?;
        drop(cache);
        assert_eq!(user_version(&path)?, 2, "one handle tries once");

        let cache = open(&path)?;
        let entry = cache.read_stamped(&addr, "h", "b")?.expect("the row");
        assert_eq!(entry.bytes, b"more");
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert!(!has_index(&path)?);
        Ok(())
    }

    /// Below version 2 a column is missing, so a failed migration is an error.
    /// A view in the table's place makes the migration fail.
    #[test]
    fn a_version_1_database_that_cannot_be_migrated_is_unavailable() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        Connection::open(&path)?
            .execute_batch("CREATE VIEW artifacts AS SELECT 1 AS addr; PRAGMA user_version = 1;")?;
        let err = open(&path)?
            .exists(&make_addr("pkg", "t"), "h", "a")
            .unwrap_err();
        assert!(format!("{err:#}").contains("is unavailable"), "{err:#}");
        assert_eq!(user_version(&path)?, 1);
        Ok(())
    }

    /// The listing queries search or scan the primary key's index, never the
    /// table: a scan of the table reads every blob's pages.
    #[test]
    fn listing_queries_use_the_primary_key_index() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        put(&open(&path)?, &make_addr("pkg", "t"), "a", b"x")?;
        let conn = Connection::open(&path)?;
        for (sql, step) in [
            (LIST_ADDRS_SQL, "SCAN"),
            (LIST_HASHINS_SQL, "SEARCH"),
            (LIST_NAMES_SQL, "SEARCH"),
        ] {
            let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?;
            let params = vec![""; stmt.parameter_count()];
            let plan = stmt
                .query_map(rusqlite::params_from_iter(params), |r| {
                    r.get::<_, String>(3)
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert_eq!(plan.len(), 1, "{sql}: {plan:?}");
            assert!(
                plan.iter().all(|p| p.starts_with(step)
                    && p.contains("USING COVERING INDEX sqlite_autoindex_artifacts_1")),
                "{sql}: {plan:?}"
            );
        }
        Ok(())
    }

    /// Several caches open the same new database at the same instant, as
    /// concurrent heph processes on a new home do. All succeed, and every write
    /// lands.
    #[test]
    fn concurrent_first_opens_of_a_fresh_database_all_succeed() -> Result<()> {
        const N: usize = 8;
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let barrier = Arc::new(std::sync::Barrier::new(N));
        let threads: Vec<_> = (0..N)
            .map(|i| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || -> Result<()> {
                    let cache = open(&path)?;
                    let addr = make_addr("pkg", &format!("t{i}"));
                    barrier.wait();
                    // Half start with a read, half with a write.
                    if i % 2 == 0 {
                        assert!(!cache.exists(&addr, "h", "a")?);
                    }
                    put(&cache, &addr, "a", b"x")?;
                    assert!(cache.exists(&addr, "h", "a")?);
                    Ok(())
                })
            })
            .collect();
        for t in threads {
            t.join().expect("thread")?;
        }
        let cache = open(&path)?;
        for i in 0..N {
            assert!(cache.exists(&make_addr("pkg", &format!("t{i}")), "h", "a")?);
        }
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        Ok(())
    }

    fn pragma<T: rusqlite::types::FromSql>(path: &std::path::Path, name: &str) -> Result<T> {
        Ok(Connection::open(path)?.query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))?)
    }

    /// The persistent pragmas take effect on a fresh database only if they are set
    /// before the switch to WAL, which writes the header. With WAL first, the page
    /// size silently stays at 4096 and auto-vacuum stays off.
    #[test]
    fn a_fresh_database_gets_its_persistent_pragmas() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        assert!(!open(&path)?.exists(&make_addr("pkg", "t"), "h", "a")?);
        assert_eq!(pragma::<i64>(&path, "page_size")?, 8192);
        assert_eq!(pragma::<String>(&path, "journal_mode")?, "wal");
        assert_eq!(
            pragma::<i64>(&path, "auto_vacuum")?,
            2,
            "auto_vacuum INCREMENTAL"
        );
        Ok(())
    }

    /// Asserts that a use of a broken cache fails with an error naming the db, long
    /// before the waits of the migration lock and of the pool end. Also asserts
    /// that the failure is latched: a second use returns the same error at once,
    /// without running the check again.
    fn assert_fails_promptly_naming(cache: &LocalCacheSQLite, path: &std::path::Path) {
        let addr = make_addr("pkg", "t");
        let start = std::time::Instant::now();
        let err = cache.exists(&addr, "h", "a").expect_err("must fail");
        let took = start.elapsed();
        let msg = format!("{err:#}");
        assert!(msg.contains(&format!("{path:?}")), "{msg}");
        assert!(took < Duration::from_secs(3), "took {took:?}: {msg}");

        let start = std::time::Instant::now();
        let again = format!("{:#}", cache.exists(&addr, "h", "a").expect_err("latched"));
        assert!(start.elapsed() < Duration::from_millis(100), "not latched");
        assert_eq!(again, msg);
        let Err(err) = cache.writer(&addr, "h", "a") else {
            panic!("a write must fail the same way")
        };
        assert_eq!(format!("{err:#}"), msg);
    }

    /// The cache dir can vanish after first use: a concurrent clean, or a test's
    /// tempdir dropped while a deferred trim is still queued. The first use leaves
    /// a read connection in the pool, on a fresh database as on an existing one,
    /// and that connection keeps answering. Without it, the next read has to open
    /// the vanished file, and r2d2 retries that for its whole 30 s timeout.
    #[test]
    fn reads_stay_prompt_after_the_cache_dir_vanishes() -> Result<()> {
        for existing in [false, true] {
            let dir = tempdir()?;
            let path = dir.path().join("cache.db");
            let addr = make_addr("pkg", "t");
            if existing {
                put(&open(&path)?, &addr, "a", b"x")?;
            }
            let cache = open(&path)?;
            put(&cache, &addr, "b", b"y")?;
            drop(dir);
            assert!(!path.exists());
            let start = std::time::Instant::now();
            let res = cache.exists(&addr, "h", "b");
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "existing={existing}: took {:?} ({res:?})",
                start.elapsed()
            );
            assert!(res?, "existing={existing}: the held connection still reads");
        }
        Ok(())
    }

    /// A cache file that is not a database.
    #[test]
    fn a_corrupt_database_fails_promptly_naming_it() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        std::fs::write(&path, b"definitely not a sqlite database\n".repeat(64))?;
        assert_fails_promptly_naming(&open(&path)?, &path);
        Ok(())
    }

    /// A cache dir this process cannot write, with no database in it yet.
    #[test]
    fn an_unwritable_cache_dir_fails_promptly_naming_it() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir()?;
        let ro = dir.path().join("ro");
        std::fs::create_dir(&ro)?;
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555))?;
        if std::fs::write(ro.join("probe"), b"").is_ok() {
            eprintln!("skipping: the read-only dir is writable here (running as root?)");
            return Ok(());
        }
        let path = ro.join("cache.db");
        assert_fails_promptly_naming(&open(&path)?, &path);
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// A database this process cannot open at all. r2d2 retries a failing open
    /// until its timeout, so with the pool's 30 s the schema check would stall
    /// for that long.
    #[test]
    fn an_unopenable_database_fails_promptly_naming_it() -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        put(&open(&path)?, &make_addr("pkg", "t"), "a", b"x")?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000))?;
        if std::fs::File::open(&path).is_ok() {
            eprintln!("skipping: a mode-000 file is readable here (running as root?)");
            return Ok(());
        }
        let cache = open(&path)?;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            assert_fails_promptly_naming(&cache, &path);
        }));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        if let Err(panic) = res {
            std::panic::resume_unwind(panic);
        }
        Ok(())
    }

    /// The batch that a heph which knows no `user_version` runs on every open,
    /// verbatim.
    const PRE_VERSIONING_DDL: &str = "PRAGMA journal_mode = WAL;
                 PRAGMA busy_timeout = 10000;
                 PRAGMA synchronous = NORMAL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA temp_store = MEMORY;
                 PRAGMA auto_vacuum = INCREMENTAL;
                 PRAGMA page_size = 8192;
                 PRAGMA cache_size = -64000;
                 PRAGMA mmap_size = 268435456;
                 CREATE TABLE IF NOT EXISTS artifacts (
                     addr   TEXT NOT NULL,
                     hashin TEXT NOT NULL,
                     name   TEXT NOT NULL,
                     data   BLOB NOT NULL,
                     PRIMARY KEY (addr, hashin, name)
                 );
                 CREATE INDEX IF NOT EXISTS idx_artifacts_addr_hashin ON artifacts (addr, hashin);";

    /// A user can downgrade heph and come back. A current database that the older
    /// binary opened in between keeps its version, settings and rows. The next
    /// open migrates nothing and never takes the migration lock.
    #[test]
    fn a_database_reopened_by_the_previous_binary_is_still_current() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        put(&open(&path)?, &addr, "a", b"payload")?;

        Connection::open(&path)?.execute_batch(PRE_VERSIONING_DDL)?;
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert_eq!(pragma::<i64>(&path, "page_size")?, 8192);
        assert_eq!(
            pragma::<i64>(&path, "auto_vacuum")?,
            2,
            "the previous binary keeps a new database INCREMENTAL"
        );

        let lock = hwalk::migrate_lock::migrate_lock_path(&path);
        std::fs::remove_file(&lock)?;
        let cache = open(&path)?;
        assert!(cache.exists(&addr, "h", "a")?, "row intact");
        let mut data = Vec::new();
        cache
            .reader(&addr, "h", "a")?
            .reader
            .read_to_end(&mut data)?;
        assert_eq!(data, b"payload");
        drop(cache);
        assert!(!lock.exists(), "a current database must not be migrated");
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        Ok(())
    }

    /// A write command of a declared size. The spool is empty, because
    /// `collect_batch` only reads `size`.
    fn write_cmd(name: &str, size: i64) -> WriterCmd {
        WriterCmd::Write(WriteJob {
            key: ("//pkg:t".to_string(), "h".to_string(), name.to_string()),
            buf: SpooledTempFile::new(SPOOL_MEM_THRESHOLD),
            size,
            written_at_ms: None,
            slot: PendingSlot::new(),
        })
    }

    /// The blob `io::copy` runs *inside* the write transaction, so the bytes of a
    /// batch decide how long its readers, and those of the keys queued behind it,
    /// wait. A limit of 64 jobs alone does not bound that.
    #[test]
    fn a_write_batch_is_bounded_by_bytes_as_well_as_count() {
        let (tx, rx) = mpsc::channel();
        // Twenty jobs at a tenth of the cap each. That is far fewer than
        // `WRITE_BATCH_MAX`, so only the byte cap can stop this batch.
        const JOBS: usize = 20;
        let each = WRITE_BATCH_MAX_BYTES / 10;
        for i in 0..JOBS {
            tx.send(write_cmd(&format!("blob{i}"), each)).expect("send");
        }

        let first = rx.recv().expect("first");
        let batch = collect_batch(first, &rx, &mut VecDeque::new());

        assert!(
            batch.len() < JOBS,
            "the byte cap must end the batch early, took all {} jobs",
            batch.len()
        );
        let bytes: i64 = batch.iter().map(write_bytes).sum();
        assert!(
            bytes <= WRITE_BATCH_MAX_BYTES + each,
            "a batch may only overshoot by its last job, took {bytes} bytes"
        );
    }

    /// One blob cannot be split across transactions, so a job over the cap goes
    /// alone.
    #[test]
    fn an_oversized_write_is_batched_alone() {
        let (tx, rx) = mpsc::channel();
        tx.send(write_cmd("huge", WRITE_BATCH_MAX_BYTES * 4))
            .expect("send");
        tx.send(write_cmd("small", 1)).expect("send");

        let first = rx.recv().expect("first");
        let batch = collect_batch(first, &rx, &mut VecDeque::new());

        assert_eq!(
            batch.len(),
            1,
            "an already-over-cap job must not drag another into its transaction"
        );
    }

    /// A delete is one indexed `DELETE` and moves no bytes, so the byte cap must
    /// not limit a batch of them.
    #[test]
    fn deletes_do_not_count_against_the_byte_cap() {
        let (tx, rx) = mpsc::channel();
        for i in 0..WRITE_BATCH_MAX {
            tx.send(WriterCmd::Delete(DeleteJob {
                key: ("//pkg:t".to_string(), "h".to_string(), format!("blob{i}")),
                slot: PendingSlot::new(),
            }))
            .expect("send");
        }

        let first = rx.recv().expect("first");
        let batch = collect_batch(first, &rx, &mut VecDeque::new());

        assert_eq!(
            batch.len(),
            WRITE_BATCH_MAX,
            "deletes should still batch up to the count bound"
        );
    }

    fn make_addr(pkg: &str, name: &str) -> hmodel::htaddr::Addr {
        hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from(pkg),
            name.to_string(),
            Default::default(),
        )
    }

    /// `delete_all` queues every delete before it waits on any, so the writer
    /// drains them as one batch. With the writer held, all of them are in flight
    /// at once; one `delete` at a time would show only the first. A name given
    /// twice does no harm, and everything named is gone after.
    #[test]
    fn delete_all_queues_every_delete_before_waiting() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(open(&dir.path().join("cache.db"))?);
        let addr = make_addr("pkg", "delete_all");
        for name in ["a", "b", "c", "keep"] {
            put(&cache, &addr, name, b"bytes")?;
        }
        // The last write queued, so once it has landed no write is pending. An
        // earlier one would let `keep` still be in flight when the gate closes,
        // and be counted below with the deletes.
        assert!(cache.exists(&addr, "h", "keep")?, "barrier");

        cache.gate.close();
        let deleting = std::thread::spawn({
            let (cache, addr) = (Arc::clone(&cache), addr.clone());
            move || cache.delete_all(&addr, "h", &["a", "b", "a", "c"])
        });
        let deadline = Instant::now() + Duration::from_secs(30);
        while cache.pending.map.lock().expect("pending").len() < 3 {
            assert!(
                Instant::now() < deadline,
                "the deletes were not all queued before the first wait"
            );
            std::thread::yield_now();
        }
        // Collected before the assert, so that a failure does not panic with the
        // tracker locked. The poisoned lock would panic the writer thread, then
        // its `DrainOnExit`, and abort the whole test process.
        let mut queued: Vec<String> = cache
            .pending
            .map
            .lock()
            .expect("pending")
            .keys()
            .map(|(_, _, name)| name.clone())
            .collect();
        queued.sort();
        assert_eq!(
            queued,
            ["a", "b", "c"],
            "exactly the named blobs are being deleted"
        );
        cache.gate.open();
        deleting.join().expect("delete_all thread")?;

        for name in ["a", "b", "c"] {
            assert!(!cache.exists(&addr, "h", name)?, "{name} survived");
        }
        assert!(cache.exists(&addr, "h", "keep")?, "an unnamed blob is kept");
        Ok(())
    }

    /// A batch that does not commit, as on a full disk, deleted nothing. Whoever
    /// waited for its deletes must get an error, or it counts bytes that are still
    /// on disk as freed.
    #[test]
    fn deletes_whose_batch_fails_are_errors() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        let addr = make_addr("pkg", "undeletable");
        put(&cache, &addr, "stuck", b"bytes")?;
        assert!(cache.exists(&addr, "h", "stuck")?, "barrier");
        Connection::open(&path)?.execute_batch(
            "CREATE TRIGGER stuck BEFORE DELETE ON artifacts \
             BEGIN SELECT RAISE(ABORT, 'injected'); END;",
        )?;

        assert!(cache.delete_all(&addr, "h", &["stuck"]).is_err());
        assert!(cache.delete(&addr, "h", "stuck").is_err());
        assert!(cache.exists(&addr, "h", "stuck")?, "nothing was deleted");
        Ok(())
    }

    /// Blobs whose streaming reads are held open, each with a pooled connection.
    ///
    /// Small, because the tests below need the permit budget full, not large.
    const HELD_PIPES: usize = 2;

    /// Writes `HELD_PIPES` blobs above the inline threshold and returns undrained
    /// readers for all of them. Every pipe permit and its pooled connection stays
    /// taken until the readers drop.
    fn saturate_pipes(cache: &LocalCacheSQLite, addr: &Addr) -> Result<Vec<SizedReader>> {
        let payload = vec![7u8; 4 * 1024 * 1024];
        for i in 0..HELD_PIPES {
            let mut w = cache.writer(addr, "h", &format!("blob{i}"))?;
            w.write_all(&payload)?;
            w.commit()?;
        }
        (0..HELD_PIPES)
            .map(|i| cache.reader(addr, "h", &format!("blob{i}")))
            .collect()
    }

    /// Runs `f` on another thread and fails if it has not answered within 5s.
    ///
    /// The deadline is long because a loaded CI machine can slow even an unblocked
    /// lookup. 5s still tells it from a wait for the full timeout of the pool.
    fn answers_promptly<T: Send + 'static>(
        what: &str,
        f: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || drop(tx.send(f())));
        rx.recv_timeout(Duration::from_secs(5))
            .unwrap_or_else(|_| panic!("{what} must not queue behind a saturated pool"))
    }

    /// Streaming reads hold a pooled connection for the *consumer's* whole drain.
    /// In a pool of exactly the pipe budget, a few undrained readers would own
    /// every connection. The callers without a pipe permit would then block for
    /// `READ_POOL_TIMEOUT`: `exists` here, but also `list_targets`,
    /// `list_target_entries` and `seekable_reader`.
    #[test]
    fn undrained_streaming_reads_do_not_starve_an_indexed_lookup() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pool_config(
            dir.path().join("cache.db"),
            // Everything takes the pipe path, nothing is served inline.
            0,
            HELD_PIPES,
            read_pool_headroom(HELD_PIPES),
            READ_POOL_TIMEOUT,
        )?);

        let addr = make_addr("pkg", "t");
        let _held = saturate_pipes(&cache, &addr)?;

        let found = answers_promptly(
            "exists",
            enclose::enclose!((cache, addr) move || cache.exists(&addr, "h", "blob0")),
        )?;
        assert!(found, "the blob was written, so exists must report it");

        Ok(())
    }

    /// `read_now` gives up on each thing that `reader` waits for, and has the
    /// blob once nothing is in the way.
    #[test]
    fn read_now_waits_for_nothing() -> Result<()> {
        let dir = tempdir()?;
        // One permit, and one connection for everything.
        let path = || dir.path().join("cache.db");
        let open = || LocalCacheSQLite::with_pool_config(path(), 1024, 1, 0, READ_POOL_TIMEOUT);
        let addr = make_addr("pkg", "t");
        let before = open()?;
        put(&before, &addr, "long", &[3; 1025])?;
        put(&before, &addr, "blob", b"old")?;
        assert!(before.exists(&addr, "h", "blob")?, "barrier");
        drop(before);

        let cache = open()?;
        let now = |name| cache.read_now(&addr, "h", name);
        assert_eq!(now("blob"), None, "nobody has checked the schema");
        assert!(cache.exists(&addr, "h", "blob")?);
        assert_eq!(now("blob").as_deref(), Some(&b"old"[..]));
        assert_eq!(now("long"), None, "it needs a permit");
        assert_eq!(now("gone"), None);

        cache.gate.close();
        put(&cache, &addr, "blob", b"new")?;
        let queued = now("blob");
        cache.gate.open();
        assert_eq!(queued, None, "its write is queued");
        assert!(cache.exists(&addr, "h", "blob")?, "barrier");
        assert_eq!(now("blob").as_deref(), Some(&b"new"[..]));

        let held = cache.reader(&addr, "h", "long")?;
        assert_eq!(now("blob"), None, "no connection is free");
        drop(held);
        assert_eq!(now("blob").as_deref(), Some(&b"new"[..]));
        Ok(())
    }

    /// The producer thread of `list_targets` keeps a pooled connection and an open
    /// cursor for the whole GC stream, and blocks in `send` on a bounded channel.
    /// A consumer that stops pulling therefore holds that connection indefinitely.
    /// The headroom has to cover such a caller as well as a burst of streaming
    /// reads.
    #[test]
    fn an_undrained_target_stream_does_not_starve_an_indexed_lookup() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pool_config(
            dir.path().join("cache.db"),
            0,
            HELD_PIPES,
            read_pool_headroom(HELD_PIPES),
            READ_POOL_TIMEOUT,
        )?);

        let addr = make_addr("pkg", "t");
        let _held = saturate_pipes(&cache, &addr)?;
        // Started and never pulled from: the producer keeps its connection.
        let _stream = cache.list_targets()?;

        let found = answers_promptly(
            "exists",
            enclose::enclose!((cache, addr) move || cache.exists(&addr, "h", "blob0")),
        )?;
        assert!(found, "the blob was written, so exists must report it");

        Ok(())
    }

    /// The headroom is no guarantee: if every caller without a permit peaks at once,
    /// the pool can still run out. The wait is then bounded, and the error says that
    /// the pool was exhausted rather than blaming the last query.
    #[test]
    fn an_exhausted_pool_fails_with_a_bounded_diagnosable_error() -> Result<()> {
        let dir = tempdir()?;
        // One pipe, no headroom: a single undrained reader owns the whole pool.
        let cache = LocalCacheSQLite::with_pool_config(
            dir.path().join("cache.db"),
            0,
            1,
            0,
            Duration::from_millis(200),
        )?;

        let addr = make_addr("pkg", "t");
        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(&vec![7u8; 4 * 1024 * 1024])?;
        w.commit()?;
        let _held = cache.reader(&addr, "h", "blob")?;

        let err = cache
            .exists(&addr, "h", "blob")
            .expect_err("an exhausted pool must fail, not hang");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("pool of 1 exhausted"),
            "the error must name the pool, got: {msg}"
        );

        Ok(())
    }

    #[test]
    fn test_local_cache_sqlite() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;

        let addr = make_addr("test_pkg", "test_target");
        let hashin = "abc123hash";
        let name = "output.txt";

        assert!(!cache.exists(&addr, hashin, name)?);

        let mut writer = cache.writer(&addr, hashin, name)?;
        writer.write_all(b"hello sqlite cache")?;
        writer.commit()?;

        assert!(cache.exists(&addr, hashin, name)?);

        let sized = cache.reader(&addr, hashin, name)?;
        assert_eq!(sized.size, b"hello sqlite cache".len() as u64);
        let mut reader = sized.reader;
        let mut content = String::new();
        reader.read_to_string(&mut content)?;
        assert_eq!(content, "hello sqlite cache");

        cache.delete(&addr, hashin, name)?;
        assert!(!cache.exists(&addr, hashin, name)?);

        Ok(())
    }

    /// A key becomes pending when its finished spool is *queued*, not when a
    /// writer is opened for it. Registering at open would make every reader of the
    /// key wait for the caller's whole streaming write, which nothing bounds.
    ///
    /// Probed on a helper thread, so a regression fails on the timeout instead of
    /// hanging on a condvar that has none.
    #[test]
    fn an_open_writer_does_not_make_the_key_pending() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?);
        let addr = make_addr("pkg", "streaming");

        // Open and half-write, holding the writer the way a slow download does.
        let mut writer = cache.writer(&addr, "h", "blob")?;
        writer.write_all(b"first half")?;

        let (tx, rx) = mpsc::channel();
        std::thread::spawn({
            let (cache, addr) = (cache.clone(), addr.clone());
            move || {
                drop(tx.send(cache.exists(&addr, "h", "blob")));
            }
        });

        let found = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("exists must not wait on a writer that is still being written to")?;
        assert!(
            !found,
            "an unfinished write has no committed bytes, so the key is absent"
        );

        // Once committed (queued), a reader waits for the write and sees it.
        writer.commit()?;
        assert!(cache.exists(&addr, "h", "blob")?);
        Ok(())
    }

    /// `into_staged` hands back every byte written, from the first, and leaves
    /// nothing behind: no row, and no pending write a reader would wait on. The
    /// blob is over the spool's memory threshold so the file-backed spool's
    /// rewind is covered too.
    #[test]
    fn into_staged_returns_the_bytes_and_leaves_no_row() -> Result<()> {
        let dir = tempdir()?;
        let cache = open(&dir.path().join("cache.db"))?;
        let addr = make_addr("pkg", "staged");
        let data: Vec<u8> = (0..SPOOL_MEM_THRESHOLD * 2)
            .map(|i| (i % 251) as u8)
            .collect();

        let mut writer = cache.entry_writer(&addr, "h", "blob")?;
        writer.write_all(&data)?;
        let mut staged = Vec::new();
        writer.into_staged()?.read_to_end(&mut staged)?;
        assert!(staged == data, "staged bytes differ from what was written");

        assert!(
            matches!(
                cache.existence(&addr, "h", "blob")?,
                Existence::Committed(false)
            ),
            "a writer taken back with into_staged must queue nothing"
        );
        assert!(!cache.exists(&addr, "h", "blob")?);
        Ok(())
    }

    /// The slot a reader finds for a key must be the *last* one to complete for it,
    /// which holds only while map order matches channel order. `register_and_send`
    /// ensures that by holding the map lock across the send. If the two steps were
    /// separate, two writers of one key could interleave and leave the map with
    /// the slot that completes first. A reader would then wake and read bytes that
    /// the other write is about to overwrite.
    #[test]
    fn the_mapped_slot_belongs_to_the_last_queued_write() {
        let tracker = PendingTracker::default();
        // Receiver held here, so nothing drains and both commands stay queued.
        let (tx, rx) = mpsc::channel();
        let key: Key = ("//pkg:t".to_string(), "h".to_string(), "blob".to_string());

        let first = tracker
            .register_and_send(&tx, key.clone(), |key, slot| {
                WriterCmd::Write(WriteJob {
                    key,
                    buf: SpooledTempFile::new(SPOOL_MEM_THRESHOLD),
                    size: 1,
                    written_at_ms: None,
                    slot,
                })
            })
            .expect("first send");
        let second = tracker
            .register_and_send(&tx, key.clone(), |key, slot| {
                WriterCmd::Write(WriteJob {
                    key,
                    buf: SpooledTempFile::new(SPOOL_MEM_THRESHOLD),
                    size: 2,
                    written_at_ms: None,
                    slot,
                })
            })
            .expect("second send");

        let queued: Vec<WriterCmd> = rx.try_iter().collect();
        assert_eq!(queued.len(), 2);
        let slot_of = |cmd: &WriterCmd| match cmd {
            WriterCmd::Write(j) => j.slot.clone(),
            WriterCmd::Delete(j) => j.slot.clone(),
            WriterCmd::Maintain(_) => panic!("no maintenance was queued"),
        };
        assert!(
            Arc::ptr_eq(&slot_of(&queued[0]), &first) && Arc::ptr_eq(&slot_of(&queued[1]), &second),
            "the channel must carry the slots in registration order"
        );

        let mapped = {
            let m = tracker.map.lock().expect("tracker");
            PendingTracker::find(&m, &key.0, &key.1, &key.2).expect("key must be pending")
        };
        assert!(
            Arc::ptr_eq(&mapped, &second),
            "the map must point at the slot the writer thread completes last"
        );
    }

    /// A failed send must leave nothing registered: the command was never queued,
    /// so no slot for it will ever be completed and a reader that found one would
    /// wait forever.
    #[test]
    fn a_rejected_send_registers_nothing() {
        let tracker = PendingTracker::default();
        let (tx, rx) = mpsc::channel::<WriterCmd>();
        drop(rx);
        let key: Key = ("//pkg:t".to_string(), "h".to_string(), "blob".to_string());

        let sent = tracker.register_and_send(&tx, key.clone(), |key, slot| {
            WriterCmd::Delete(DeleteJob { key, slot })
        });

        assert!(sent.is_none(), "a closed channel must report the failure");
        let m = tracker.map.lock().expect("tracker");
        assert!(
            PendingTracker::find(&m, &key.0, &key.1, &key.2).is_none(),
            "a write that was never queued must not leave the key pending"
        );
    }

    /// A task waiting on a queued write must leave its worker free for everything
    /// else.
    ///
    /// The waiter must be `tokio::spawn`ed, not awaited inline.
    /// `#[tokio::test(flavor = "multi_thread")]` drives the test body on the
    /// *calling* thread via `block_on`. An inline wait would leave the worker free,
    /// and the test would pass even with `PendingSlot::wait`, which parks the
    /// thread. Spawned, a waiter that parks occupies the single worker: the ticker
    /// never advances, the completer never fires, and the timeout fails the test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn awaiting_a_slot_leaves_the_worker_polling() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let slot = PendingSlot::new();
        let ticks = Arc::new(AtomicUsize::new(0));

        let waiter = tokio::spawn({
            let slot = slot.clone();
            async move { slot.wait_async().await }
        });
        let ticker = tokio::spawn({
            let ticks = ticks.clone();
            async move {
                for _ in 0..10 {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    ticks.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
        // Plays the sqlite writer thread: completes the slot from outside the
        // runtime, and only once the ticks show that the runtime kept running. The
        // spin is bounded, so a failing run ends instead of using a core for the
        // rest of the test binary's life.
        let completer = std::thread::spawn({
            let (slot, ticks) = (slot.clone(), ticks.clone());
            move || {
                for _ in 0..2_000 {
                    if ticks.load(Ordering::SeqCst) >= 3 {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                slot.settle(true);
            }
        });

        tokio::time::timeout(std::time::Duration::from_secs(5), waiter)
            .await
            .expect("a spawned waiter must not park the runtime's only worker")
            .expect("waiter task");

        assert!(
            ticks.load(Ordering::SeqCst) >= 3,
            "the runtime must have kept polling while the slot was pending"
        );
        ticker.await.expect("ticker");
        completer.join().expect("completer");
    }

    /// A slot completed before the first poll must resolve at once. Otherwise a late
    /// waiter would wait for a wake-up that already happened.
    #[tokio::test]
    async fn a_slot_completed_before_the_first_poll_resolves_at_once() {
        let slot = PendingSlot::new();
        slot.settle(true);
        tokio::time::timeout(std::time::Duration::from_secs(5), slot.wait_async())
            .await
            .expect("a slot completed before the first poll must resolve at once");
    }

    /// `settle` must wake every task that awaits the slot. A test with one waiter
    /// would also pass if it woke only one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_task_awaiting_a_slot_is_woken() {
        let slot = PendingSlot::new();
        let waiters: Vec<_> = (0..4)
            .map(|_| {
                let slot = slot.clone();
                tokio::spawn(async move { slot.wait_async().await })
            })
            .collect();

        // Give them a chance to register before the completion lands.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        slot.settle(true);

        for w in waiters {
            tokio::time::timeout(std::time::Duration::from_secs(5), w)
                .await
                .expect("every waiter on a completed slot must be woken")
                .expect("waiter task");
        }
    }

    fn queued_write(cache: &LocalCacheSQLite, addr: &Addr, name: &str, bytes: &[u8]) {
        let mut w = cache.writer(addr, "h", name).expect("writer");
        w.write_all(bytes).expect("write");
        w.commit().expect("commit");
    }

    fn committed(e: Existence) -> bool {
        match e {
            Existence::Committed(found) => found,
            Existence::Queued(_) => panic!("expected a committed answer, got a queued one"),
        }
    }

    fn queued(e: Existence) -> PendingWrite {
        match e {
            Existence::Queued(p) => p,
            Existence::Committed(found) => {
                panic!("expected a queued answer, got Committed({found})")
            }
        }
    }

    /// `existence` is the probe of the engine's read path. It does not wait on the
    /// write queue, so it must not wait [`READ_POOL_TIMEOUT`] for a connection
    /// either. `undrained_streaming_reads_do_not_starve_an_indexed_lookup` is the
    /// same test for `exists`.
    #[test]
    fn undrained_streaming_reads_do_not_starve_existence() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pool_config(
            dir.path().join("cache.db"),
            0,
            HELD_PIPES,
            read_pool_headroom(HELD_PIPES),
            READ_POOL_TIMEOUT,
        )?);

        let addr = make_addr("pkg", "t");
        let _held = saturate_pipes(&cache, &addr)?;

        let found = answers_promptly(
            "existence",
            enclose::enclose!((cache, addr) move || cache
                .existence(&addr, "h", "blob0")
                .map(committed)),
        )?;
        assert!(found, "the blob was written, so existence must report it");

        Ok(())
    }

    #[test]
    fn existence_matches_exists_when_nothing_is_queued() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "settled");

        assert!(!committed(cache.existence(&addr, "h", "blob")?));
        queued_write(&cache, &addr, "blob", b"bytes");
        assert!(cache.exists(&addr, "h", "blob")?); // barrier: commit has landed
        assert!(committed(cache.existence(&addr, "h", "blob")?));
        Ok(())
    }

    /// Overwrite a few KiB of stack below the current frame.
    ///
    /// For the test below: if the blob points at a popped frame, this corrupts it
    /// on every platform and in every run. `black_box` keeps the writes from being
    /// optimized out.
    #[inline(never)]
    fn clobber_stack() {
        let mut scratch = [0xAAu8; 8192];
        std::hint::black_box(&mut scratch);
    }

    /// A seekable blob reader must survive being returned, boxed and moved.
    ///
    /// `OwnedBlob` extends the blob's borrow of its connection to `'static`. That
    /// is only sound while the `Connection` the blob captured does not move.
    /// `PooledConnection` stores it inline, so a borrow taken *before* the
    /// connection moves into the struct leaves the blob pointing at a dead stack
    /// slot. Building the reader still succeeds; only the reads after it go through
    /// the dangling pointer.
    ///
    /// This reads the way `TarIndex::build` does, with seeks between short reads,
    /// far past the first buffer, after the move. It checks the bytes, because a
    /// read from a reused stack slot can be corrupt without a panic.
    #[test]
    fn a_seekable_blob_reads_correctly_after_the_reader_is_moved() -> Result<()> {
        use std::io::Seek;

        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "seekable");

        // The bytes depend on the position, so a wrong offset or a garbage read
        // cannot match by accident.
        let payload: Vec<u8> = (0..64_000u32).map(|i| (i % 251) as u8).collect();
        queued_write(&cache, &addr, "blob", &payload);
        assert!(cache.exists(&addr, "h", "blob")?); // barrier

        // Returned boxed from `seekable_reader`, then moved again into this local.
        let mut reader = cache
            .seekable_reader(&addr, "h", "blob")?
            .expect("sqlite serves a seekable reader");

        // Overwrite the stack region `OwnedBlob::new` and its callers used, as
        // later calls would. If the blob captured an address in a popped frame, the
        // failure then always happens here, and not as an abort in later code on
        // one platform.
        clobber_stack();

        let mut whole = Vec::new();
        reader.read_to_end(&mut whole)?;
        assert_eq!(whole, payload, "sequential read must match");

        // Seek back and re-read at several offsets, the way a tar header scan
        // walks an archive.
        for off in [0u64, 511, 1024, 40_000, 63_000] {
            reader.seek(std::io::SeekFrom::Start(off))?;
            let mut chunk = [0u8; 512];
            let n = reader.read(&mut chunk)?;
            let start = off as usize;
            assert_eq!(
                &chunk[..n],
                &payload[start..start + n],
                "read at offset {off} must match"
            );
        }
        Ok(())
    }

    /// A queued write has no settled answer, so `existence` reports the queue. Once
    /// the gate opens, the awaited answer is the write that landed.
    #[tokio::test]
    async fn existence_of_a_queued_write_is_queued_then_present() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "queued");

        cache.gate.close();
        queued_write(&cache, &addr, "blob", b"bytes");

        let pending = queued(cache.existence(&addr, "h", "blob")?);
        cache.gate.open();
        tokio::time::timeout(std::time::Duration::from_secs(5), pending)
            .await
            .expect("the queued write must land");

        assert!(
            committed(cache.existence(&addr, "h", "blob")?),
            "after the queue drains the key is present"
        );
        Ok(())
    }

    /// `exists` waits on this key's in-flight write (`wait_if_pending`).
    /// `list_target_entries` is a plain `SELECT DISTINCT hashin` and does not. So a
    /// revision whose every write is still queued is missing from an enumeration,
    /// but a probe finds it.
    ///
    /// `Engine::try_trim_after_write` depends on this. It counts with
    /// `list_target_entries`, corrects that count with `existence`, and calls
    /// `exists` before the enumeration that chooses what to delete. Its own tests
    /// use a double that *models* the difference. Only this test proves that the
    /// backend has it: without `wait_if_pending` in `exists`, it fails.
    ///
    /// Every observation is *captured* while the gate is shut and asserted only
    /// after it reopens. A panic with the gate closed would leave the writer thread
    /// parked in it, and `LocalCacheSQLite::drop` joins that thread. A failure would
    /// then hang the test process.
    #[tokio::test]
    async fn a_queued_revision_is_invisible_to_list_target_entries_and_awaited_by_exists()
    -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?);
        let addr = make_addr("pkg", "trimmed");

        cache.gate.close();
        queued_write(&cache, &addr, "manifest-v1.borsh", b"manifest");

        let listed_while_queued = cache.list_target_entries(&addr)?;
        // The probe that does not block reports the queued write.
        let existence_while_queued = cache.existence(&addr, "h", "manifest-v1.borsh")?;

        // `exists` must *block* until the write lands. It runs on another thread,
        // because this one has to open the gate.
        let probe = std::thread::spawn({
            let (cache, addr) = (cache.clone(), addr.clone());
            move || cache.exists(&addr, "h", "manifest-v1.borsh")
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let probe_parked = !probe.is_finished();

        cache.gate.open();

        assert!(
            listed_while_queued.is_empty(),
            "an enumeration does not wait on the write queue — this is the \
             undercount that makes a post-write trim skip a target that is over \
             budget, and it is silent"
        );
        assert!(
            probe_parked,
            "`exists` must park on the queued write, not answer from the \
             committed state — that wait is the barrier"
        );
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            queued(existence_while_queued),
        )
        .await
        .expect("the queued write must land");
        assert!(
            probe.join().expect("probe thread")?,
            "present once it lands"
        );
        assert_eq!(
            cache.list_target_entries(&addr)?,
            vec!["h".to_string()],
            "and only then does the enumeration see it"
        );
        Ok(())
    }

    /// The trim corrects its count only for a revision that the enumeration misses.
    /// `cache_locally` writes artifacts before the manifest on one FIFO writer, so a
    /// revision whose blob has committed is already in the enumeration while its
    /// manifest is queued. That is the common case on a warm run, and it must cost
    /// no probe.
    #[tokio::test]
    async fn a_revision_with_one_committed_blob_is_listed_while_its_manifest_is_queued()
    -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "partial");

        queued_write(&cache, &addr, "out.tar", b"bytes");
        assert!(cache.exists(&addr, "h", "out.tar")?); // barrier: the blob landed

        cache.gate.close();
        queued_write(&cache, &addr, "manifest-v1.borsh", b"manifest");

        // Captured, not asserted, while the gate is shut; see the test above.
        let listed = cache.list_target_entries(&addr)?;
        cache.gate.open();

        assert_eq!(
            listed,
            vec!["h".to_string()],
            "the hashin is listed on the strength of the committed blob alone"
        );
        Ok(())
    }

    /// "Queued" does not mean "present": `delete` registers a slot too, so a key that
    /// GC is deleting reports `Queued` and then resolves to *absent*.
    #[tokio::test]
    async fn existence_of_a_queued_delete_is_queued_then_absent() -> Result<()> {
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?);
        let addr = make_addr("pkg", "doomed");

        queued_write(&cache, &addr, "blob", b"bytes");
        assert!(cache.exists(&addr, "h", "blob")?); // barrier

        cache.gate.close();
        // `delete` parks until its commit lands, so it has to run off this thread
        // while the gate is shut.
        let deleter = std::thread::spawn({
            let (cache, addr) = (cache.clone(), addr.clone());
            move || cache.delete(&addr, "h", "blob")
        });
        // Let the delete reach the queue before probing.
        while cache
            .pending
            .pending(&LocalCacheSQLite::key(&addr), "h", "blob")
            .is_none()
        {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }

        let pending = queued(cache.existence(&addr, "h", "blob")?);
        cache.gate.open();
        tokio::time::timeout(std::time::Duration::from_secs(5), pending)
            .await
            .expect("the queued delete must land");
        deleter.join().expect("deleter thread").expect("delete");

        assert!(
            !committed(cache.existence(&addr, "h", "blob")?),
            "a queued delete resolves to absent, not present"
        );
        Ok(())
    }

    /// Two writers on one key are opened in one order and queued in the *reverse*
    /// order. The reader must observe the bytes enqueued last.
    ///
    /// Registering when a writer opens would map the key to the slot of the writer
    /// *opened* last, `second` here, which the writer thread completes first. The
    /// reader would wake early and read "second" just before "first" overwrites it.
    #[test]
    fn two_queued_writes_to_one_key_read_back_the_last_enqueued() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "superseded");

        cache.gate.close();
        let mut first = cache.writer(&addr, "h", "blob")?;
        first.write_all(b"first")?;
        let mut second = cache.writer(&addr, "h", "blob")?;
        second.write_all(b"second")?;

        // Committed in reverse of the open order, so last-opened != last-enqueued.
        second.commit()?;
        first.commit()?;
        cache.gate.open();

        let mut got = String::new();
        cache
            .reader(&addr, "h", "blob")?
            .reader
            .read_to_string(&mut got)?;
        assert_eq!(
            got, "first",
            "the read must observe the last write enqueued"
        );
        Ok(())
    }

    /// With a leaked map entry, `existence` would report `Queued` forever, and
    /// `exists_local` would go through all its retries on every probe of that key for
    /// the rest of the process.
    #[test]
    fn the_pending_map_drains_once_every_write_commits() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "drains");

        cache.gate.close();
        for i in 0..32 {
            queued_write(&cache, &addr, &format!("blob{i}"), b"bytes");
        }
        // Same key twice, so a superseded entry is in the mix.
        queued_write(&cache, &addr, "blob0", b"again");
        cache.gate.open();

        // Barrier on the last key written; FIFO means everything before it landed.
        assert!(cache.exists(&addr, "h", "blob0")?);
        assert!(
            cache.pending.map.lock().expect("tracker").is_empty(),
            "every committed write must remove its registration"
        );
        Ok(())
    }

    /// A waiter that goes away mid-wait leaves its `Waker` in the slot until
    /// `settle` drains it. Waking a dropped task must be a harmless no-op, and it
    /// must not consume the completion that the surviving waiter needs.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_one_awaiter_does_not_strand_the_others() {
        let slot = PendingSlot::new();
        let doomed = tokio::spawn({
            let slot = slot.clone();
            async move { slot.wait_async().await }
        });
        let survivor = tokio::spawn({
            let slot = slot.clone();
            async move { slot.wait_async().await }
        });

        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        doomed.abort();
        slot.settle(true);

        tokio::time::timeout(std::time::Duration::from_secs(5), survivor)
            .await
            .expect("an aborted sibling must not strand the surviving waiter")
            .expect("survivor task");
    }

    #[test]
    fn test_seekable_reader_pread_in_middle() -> Result<()> {
        use io::{Read, Seek, SeekFrom};
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;

        let addr = make_addr("pkg", "t");
        let payload: Vec<u8> = (0..1024u16).map(|i| (i & 0xff) as u8).collect();
        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(&payload)?;
        w.commit()?;

        let mut r = cache
            .seekable_reader(&addr, "h", "blob")?
            .expect("sqlite must support seekable_reader");
        r.seek(SeekFrom::Start(100))?;
        let mut buf = vec![0u8; 50];
        r.read_exact(&mut buf)?;
        assert_eq!(buf, payload[100..150]);

        r.seek(SeekFrom::Start(0))?;
        let mut head = vec![0u8; 4];
        r.read_exact(&mut head)?;
        assert_eq!(head, payload[..4]);
        Ok(())
    }

    #[test]
    fn test_seekable_reader_missing_returns_not_found() {
        let dir = tempdir().expect("tempdir");
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )
        .expect("cache");
        let addr = make_addr("pkg", "t");
        let err = match cache.seekable_reader(&addr, "missing", "blob") {
            Ok(_) => panic!("must error"),
            Err(e) => e,
        };
        assert!(err.is::<NotFoundError>(), "{err:#}");
    }

    /// Arm [`AFTER_ROWID_LOOKUP`] to replace the looked-up row with `other`'s, at
    /// the same rowid. A delete by another process, then an insert that reuses the
    /// rowid, has the same effect.
    fn reuse_the_rowid_after_lookup(path: &std::path::Path, other: &Addr, bytes: &[u8]) {
        let path = path.to_path_buf();
        let other = LocalCacheSQLite::key(other);
        let bytes = bytes.to_vec();
        AFTER_ROWID_LOOKUP.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move |row_id| {
                let conn = Connection::open(&path).expect("open a second connection");
                conn.busy_timeout(Duration::from_secs(10))
                    .expect("busy timeout");
                // `other` too, because an earlier swap may have left it.
                conn.execute(
                    "DELETE FROM artifacts WHERE rowid = ?1 OR addr = ?2",
                    rusqlite::params![row_id, other],
                )
                .expect("delete the looked-up row");
                conn.execute(
                    "INSERT INTO artifacts (rowid, addr, hashin, name, data)
                     VALUES (?1, ?2, 'h', 'blob', ?3)",
                    rusqlite::params![row_id, other, bytes],
                )
                .expect("insert another key at the same rowid");
            }));
        });
    }

    /// A row can be replaced between a read's rowid lookup and its blob open, by a
    /// delete and then an insert that reuses the rowid. The read then serves the
    /// key's bytes from the lookup's snapshot, or misses. Serving the other key's
    /// bytes would be a wrong cache hit. Covers the inline, streaming and seekable
    /// paths.
    #[test]
    fn a_rowid_reused_between_lookup_and_open_is_never_served_as_this_key() -> Result<()> {
        let mut wrong = Vec::new();
        let mut outcome = |read: Result<Vec<u8>>, mine: &[u8], theirs: &[u8], path: &str| match read
        {
            Ok(bytes) if bytes == theirs => wrong.push(format!("{path}: another key's bytes")),
            Ok(bytes) if bytes != mine => wrong.push(format!("{path}: neither key's bytes")),
            Ok(_) => {}
            Err(e) if e.is::<NotFoundError>() => {}
            Err(e) => wrong.push(format!("{path}: {e:#}")),
        };

        for (path_name, inline_threshold) in [("inline", 1024 * 1024), ("pipe", 0)] {
            let dir = tempdir()?;
            let path = dir.path().join("cache.db");
            let cache = LocalCacheSQLite::with_pipe_limit(
                path.clone(),
                inline_threshold,
                DEFAULT_MAX_CONCURRENT_PIPES,
            )?;
            let mine = make_addr("pkg", "mine");
            let theirs = make_addr("pkg", "theirs");
            let (my_bytes, their_bytes) = (vec![0xaa; 4096], vec![0xbb; 4096]);
            queued_write(&cache, &mine, "blob", &my_bytes);
            assert!(cache.exists(&mine, "h", "blob")?, "barrier");

            reuse_the_rowid_after_lookup(&path, &theirs, &their_bytes);
            let read = cache.reader(&mine, "h", "blob").and_then(|mut r| {
                let mut bytes = Vec::new();
                r.reader.read_to_end(&mut bytes)?;
                Ok(bytes)
            });
            outcome(read, &my_bytes, &their_bytes, path_name);

            // Seekable, against the same database, with `mine` back under a
            // fresh rowid.
            queued_write(&cache, &mine, "blob", &my_bytes);
            assert!(cache.exists(&mine, "h", "blob")?, "barrier");
            reuse_the_rowid_after_lookup(&path, &theirs, &their_bytes);
            let read = cache.seekable_reader(&mine, "h", "blob").and_then(|r| {
                let mut bytes = Vec::new();
                r.expect("sqlite serves a seekable reader")
                    .read_to_end(&mut bytes)?;
                Ok(bytes)
            });
            outcome(read, &my_bytes, &their_bytes, "seekable");
        }
        assert!(wrong.is_empty(), "{wrong:#?}");
        Ok(())
    }

    /// A streaming read whose key is deleted part way through either errors or
    /// delivers the whole blob. If a read error became an early EOF, the consumer
    /// would take a truncated blob for the artifact.
    #[test]
    fn a_delete_mid_stream_never_reads_short() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            0,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "t");
        let data: Vec<u8> = (0..512 * 1024usize).map(|i| (i % 251) as u8).collect();
        put(&cache, &addr, "blob", &data)?;

        let mut r = cache.reader(&addr, "h", "blob")?.reader;
        let mut head = vec![0u8; 4096];
        r.read_exact(&mut head)?;
        // `delete` waits for its batch to commit.
        cache.delete(&addr, "h", "blob")?;
        assert!(!cache.exists(&addr, "h", "blob")?, "precondition: deleted");

        let mut rest = Vec::new();
        if r.read_to_end(&mut rest).is_ok() {
            head.extend_from_slice(&rest);
            assert!(
                head == data,
                "a read that succeeds must deliver every byte: got {} of {}",
                head.len(),
                data.len()
            );
        }
        Ok(())
    }

    /// `open_blob` depends on this: the lookup's cursor stays open until the blob
    /// opens, so both see one snapshot. A row that another connection replaces in
    /// between, at the same rowid, is invisible to the blob *and* to every other
    /// statement on the connection while the blob is open. It is visible once the
    /// blob is dropped.
    #[test]
    fn a_blob_opened_under_the_lookup_cursor_reads_the_lookups_snapshot() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        let (mine, theirs) = (make_addr("pkg", "mine"), make_addr("pkg", "theirs"));
        put(&cache, &mine, "blob", b"my bytes")?;
        assert!(cache.exists(&mine, "h", "blob")?, "barrier");
        let count_theirs = |conn: &Connection| -> Result<i64> {
            Ok(conn.query_row(
                "SELECT count(*) FROM artifacts WHERE addr = ?1",
                [LocalCacheSQLite::key(&theirs)],
                |r| r.get(0),
            )?)
        };

        let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        reuse_the_rowid_after_lookup(&path, &theirs, b"their bytes");
        let mut blob = open_blob(&conn, &LocalCacheSQLite::key(&mine), "h", "blob")?;
        assert_eq!(
            count_theirs(&Connection::open(&path)?)?,
            1,
            "the swap committed"
        );
        assert_eq!(count_theirs(&conn)?, 0, "the blob's snapshot predates it");
        let mut bytes = Vec::new();
        blob.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"my bytes");
        drop(blob);
        assert_eq!(count_theirs(&conn)?, 1, "the snapshot ends with the blob");
        Ok(())
    }

    /// A `heph tool gc` conversion (a full `VACUUM` of a NONE database) of a
    /// table with rowid gaps keeps every rowid naming the key it named.
    #[test]
    fn converting_a_none_database_keeps_every_rowid_to_key_mapping() -> Result<()> {
        type Mapping = Vec<(i64, String, String, String)>;
        fn mapping(path: &std::path::Path) -> Result<Mapping> {
            let conn = Connection::open(path)?;
            let mut stmt =
                conn.prepare("SELECT rowid, addr, hashin, name FROM artifacts ORDER BY rowid")?;
            let rows = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Mapping>>()?;
            Ok(rows)
        }

        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "gaps");
        none_db(&path, &addr)?;
        {
            let conn = Connection::open(&path)?;
            for i in 0..30u8 {
                conn.execute(
                    "INSERT INTO artifacts (addr, hashin, name, data) VALUES (?1, 'h', ?2, ?3)",
                    rusqlite::params![LocalCacheSQLite::key(&addr), format!("n{i}"), vec![i; 4096]],
                )?;
            }
            conn.execute("DELETE FROM artifacts WHERE rowid % 3 = 0", [])?;
        }
        let before = mapping(&path)?;
        assert!(
            before.windows(2).any(|w| w[1].0 - w[0].0 > 1),
            "the table has rowid gaps: {before:?}"
        );

        let cache = open(&path)?;
        cache.set_maintenance_overrides(MaintenanceOverrides {
            free_space: Some(u64::MAX),
            ..MaintenanceOverrides::default()
        });
        let report = cache.compact_for_gc(Box::new(|| true))?;
        assert!(
            matches!(report.action, CompactAction::Converted { .. }),
            "{report:?}"
        );
        assert_eq!(pragma::<i64>(&path, "auto_vacuum")?, 2, "INCREMENTAL");
        assert_eq!(mapping(&path)?, before);
        Ok(())
    }

    #[test]
    fn test_local_cache_sqlite_concurrent_readers() -> Result<()> {
        use std::sync::Arc;

        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?);

        let addr = make_addr("test_pkg", "concurrent");
        let hashin = "hashcon";
        let name = "data.bin";

        let mut writer = cache.writer(&addr, hashin, name)?;
        writer.write_all(b"concurrent read data")?;
        writer.commit()?;

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let c = cache.clone();
                let a = addr.clone();
                std::thread::spawn(move || {
                    let mut reader = c.reader(&a, hashin, name).expect("reader").reader;
                    let mut buf = String::new();
                    reader.read_to_string(&mut buf).expect("read");
                    assert_eq!(buf, "concurrent read data")
                })
            })
            .collect();

        for h in handles {
            h.join().expect("thread panicked");
        }

        Ok(())
    }

    #[test]
    fn test_list_targets_and_entries() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let a = make_addr("pkg", "t");
        let b = make_addr("pkg", "u");
        for (addr, h) in [(&a, "h1"), (&a, "h2"), (&b, "h9")] {
            let mut w = cache.writer(addr, h, "out.tar")?;
            w.write_all(b"x")?;
            w.commit()?;
            assert!(cache.exists(addr, h, "out.tar")?); // barrier
        }

        let mut targets = cache.list_targets()?.collect::<Result<Vec<_>>>()?;
        targets.sort();
        assert_eq!(targets, vec![a.format(), b.format()]);

        let mut a_entries = cache.list_target_entries(&a)?;
        a_entries.sort();
        assert_eq!(a_entries, vec!["h1".to_string(), "h2".to_string()]);
        assert_eq!(cache.list_target_entries(&b)?, vec!["h9".to_string()]);
        Ok(())
    }

    #[test]
    fn test_local_cache_sqlite_read_after_pending_write() -> Result<()> {
        use std::sync::Arc;

        // Reader started before the writer's commit returns from enqueue must still
        // observe the write once it lands. This exercises the PendingTracker wait path.
        let dir = tempdir()?;
        let cache = Arc::new(LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?);
        let addr = make_addr("pkg", "tgt");
        let hashin = "h1";
        let name = "out.bin";

        for i in 0..16 {
            let mut writer = cache.writer(&addr, hashin, name)?;
            writer.write_all(format!("iter-{i}").as_bytes())?;
            writer.commit()?;

            // Right after commit, the write is enqueued but may not be persisted yet.
            // exists() must wait until the bg thread completes the slot.
            assert!(cache.exists(&addr, hashin, name)?);

            let mut reader = cache.reader(&addr, hashin, name)?.reader;
            let mut got = String::new();
            reader.read_to_string(&mut got)?;
            assert_eq!(got, format!("iter-{i}"));
        }

        Ok(())
    }

    /// A writer dropped without commit leaves no readable entry and no queued
    /// write, and a later write of the same key works.
    #[test]
    fn dropped_writer_commits_nothing() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "abandoned");

        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(b"partial bytes")?;
        drop(w);

        assert!(
            !cache.exists(&addr, "h", "blob")?,
            "an uncommitted write must not surface as a readable entry"
        );
        let err = match cache.reader(&addr, "h", "blob") {
            Ok(_) => panic!("reader must not find an uncommitted write"),
            Err(e) => e,
        };
        assert!(err.is::<NotFoundError>(), "{err:#}");

        // A fresh writer for the same key, committed this time, is readable with
        // the new bytes only.
        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(b"committed bytes")?;
        w.commit()?;
        let mut got = String::new();
        cache
            .reader(&addr, "h", "blob")?
            .reader
            .read_to_string(&mut got)?;
        assert_eq!(got, "committed bytes");
        Ok(())
    }

    /// A `hcore::blocking` pack job runs to completion even when its awaiting
    /// future is dropped, so a job that errors mid-tar abandons its writer with a
    /// partial spool. The spool must be discarded. If the drop of a writer
    /// committed, it would *replace* the good entry under the same key.
    #[test]
    fn mid_stream_failure_cannot_replace_a_good_entry() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheSQLite::with_pipe_limit(
            dir.path().join("cache.db"),
            16 * 1024,
            DEFAULT_MAX_CONCURRENT_PIPES,
        )?;
        let addr = make_addr("pkg", "poisoned");

        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(b"good bytes")?;
        w.commit()?;
        assert!(cache.exists(&addr, "h", "blob")?); // barrier

        // A rewrite of the same key fails mid-stream and is abandoned.
        let mut second = cache.writer(&addr, "h", "blob")?;
        second.write_all(b"par")?;
        drop(second);

        let mut got = String::new();
        cache
            .reader(&addr, "h", "blob")?
            .reader
            .read_to_string(&mut got)?;
        assert_eq!(
            got, "good bytes",
            "an abandoned rewrite must not replace the committed entry"
        );
        Ok(())
    }

    // --- cache.db space reclaim -------------------------------------------

    use crate::engine::cache_db_space::{CompactAction, VacuumMode, sidecar_path};
    use std::time::{SystemTime, UNIX_EPOCH};

    const KIB: u64 = 1024;
    /// Blobs [`fill_and_free`] writes then deletes, and their size: 160 pages
    /// of 8 KiB, i.e. 20 chunks of [`small_policy`]'s 64 KiB.
    const BULK_BLOBS: usize = 40;
    const BULK_BLOB_BYTES: usize = 32 * 1024;

    /// A reclaim policy at test scale: a 64 KiB floor, a cap no test database
    /// reaches (100 % of the file, at most 100 MiB), 64 KiB chunks, and a
    /// budget no test runs out of.
    fn small_policy() -> ReclaimPolicy {
        ReclaimPolicy {
            interval: Duration::from_secs(60 * 60),
            min_free_bytes: 64 * KIB,
            cap_bytes: 100 * 1024 * KIB,
            cap_percent: 100,
            chunk_bytes: 64 * KIB,
            budget: Duration::from_secs(60),
        }
    }

    fn open_with(path: &std::path::Path, policy: ReclaimPolicy) -> Result<LocalCacheSQLite> {
        let cache = open(path)?;
        cache.set_maintenance_overrides(MaintenanceOverrides {
            policy: Some(policy),
            ..MaintenanceOverrides::default()
        });
        Ok(cache)
    }

    /// Write [`BULK_BLOBS`] blobs and delete them, leaving their pages free.
    /// Checkpoint all of it into the main file, then commit one more small row
    /// so the WAL is not empty. `keep` survives.
    fn fill_and_free(cache: &LocalCacheSQLite, path: &std::path::Path) -> Result<Addr> {
        let addr = make_addr("pkg", "reclaim");
        put(cache, &addr, "keep", b"kept bytes")?;
        let blob = vec![0x5a; BULK_BLOB_BYTES];
        for i in 0..BULK_BLOBS {
            put(cache, &addr, &format!("bulk{i}"), &blob)?;
        }
        for i in 0..BULK_BLOBS {
            cache.delete(&addr, "h", &format!("bulk{i}"))?;
        }
        Connection::open(path)?.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        put(cache, &addr, "late", b"after the checkpoint")?;
        assert!(cache.exists(&addr, "h", "late")?, "barrier");
        Ok(addr)
    }

    /// What a reclaim can change, read from outside the cache.
    #[derive(Debug, PartialEq, Eq)]
    struct Snap {
        file: u64,
        wal: u64,
        free_pages: i64,
        sidecar: Option<String>,
    }

    fn snap(path: &std::path::Path) -> Result<Snap> {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        Ok(Snap {
            file: std::fs::metadata(path)?.len(),
            wal: std::fs::metadata(&wal).map_or(0, |m| m.len()),
            free_pages: pragma::<i64>(path, "freelist_count")?,
            sidecar: std::fs::read_to_string(sidecar_path(path)).ok(),
        })
    }

    fn unix_secs(t: SystemTime) -> u64 {
        t.duration_since(UNIX_EPOCH)
            .expect("after the epoch")
            .as_secs()
    }

    fn write_sidecar(path: &std::path::Path, at: SystemTime) -> Result<()> {
        std::fs::write(sidecar_path(path), format!("{}\n", unix_secs(at)))?;
        Ok(())
    }

    /// The row `fill_and_free` keeps still reads back.
    fn assert_kept(cache: &LocalCacheSQLite, addr: &Addr) -> Result<()> {
        let mut data = Vec::new();
        cache
            .reader(addr, "h", "keep")?
            .reader
            .read_to_end(&mut data)?;
        assert_eq!(data, b"kept bytes");
        Ok(())
    }

    /// Run the end-of-request reclaim on a freshly filled database with the
    /// sidecar set to `sidecar` (`None`: absent) and `policy`, and return the
    /// state before, the state after, and what it reported.
    fn reclaim_case(
        policy: ReclaimPolicy,
        sidecar: Option<SystemTime>,
    ) -> Result<(Snap, Snap, CompactAction)> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open_with(&path, policy)?;
        let addr = fill_and_free(&cache, &path)?;
        if let Some(at) = sidecar {
            write_sidecar(&path, at)?;
        }
        let before = snap(&path)?;
        assert!(
            before.free_pages >= 100 && before.wal > 0,
            "setup left free pages and a WAL: {before:?}"
        );
        let report = cache.reclaim_after_trim()?;
        let after = snap(&path)?;
        assert_kept(&cache, &addr)?;
        Ok((before, after, report.action))
    }

    /// A reclaim that ran: the file shrank, no free page is left, the WAL is
    /// truncated and the sidecar moved to now.
    fn assert_vacuumed(before: &Snap, after: &Snap, action: &CompactAction) {
        assert!(
            after.file < before.file,
            "file shrank: {before:?} → {after:?}"
        );
        assert!(
            matches!(action, CompactAction::Vacuumed { complete: true, freed_bytes } if *freed_bytes > 0),
            "{action:?}"
        );
        assert_eq!(after.free_pages, 0, "{before:?} → {after:?}");
        assert_eq!(after.wal, 0, "WAL truncated: {before:?} → {after:?}");
        let now = unix_secs(SystemTime::now());
        let recorded: u64 = after
            .sidecar
            .as_deref()
            .expect("sidecar written")
            .trim()
            .parse()
            .expect("sidecar is unix seconds");
        assert!(
            after.sidecar != before.sidecar && now.abs_diff(recorded) <= 5,
            "sidecar moved to now ({now}): {before:?} → {after:?}"
        );
    }

    fn assert_untouched(before: &Snap, after: &Snap, action: &CompactAction) {
        assert_eq!(*action, CompactAction::Unchanged);
        assert_eq!(before, after, "a reclaim that is not due changes nothing");
    }

    const TEN_MIN: Duration = Duration::from_secs(10 * 60);
    const TWO_HOURS: Duration = Duration::from_secs(2 * 60 * 60);

    /// The interval has not elapsed and free pages are under the cap.
    #[test]
    fn reclaim_waits_out_the_interval_below_the_cap() -> Result<()> {
        let (before, after, action) =
            reclaim_case(small_policy(), Some(SystemTime::now() - TEN_MIN))?;
        assert_untouched(&before, &after, &action);
        Ok(())
    }

    /// The interval has elapsed and free pages are at the floor.
    #[test]
    fn reclaim_runs_once_the_interval_elapsed_above_the_floor() -> Result<()> {
        let (before, after, action) =
            reclaim_case(small_policy(), Some(SystemTime::now() - TWO_HOURS))?;
        assert_vacuumed(&before, &after, &action);
        Ok(())
    }

    /// The interval has not elapsed, but free pages reached the cap.
    #[test]
    fn reclaim_runs_inside_the_interval_at_the_cap() -> Result<()> {
        let policy = ReclaimPolicy {
            cap_bytes: 256 * KIB,
            ..small_policy()
        };
        let (before, after, action) = reclaim_case(policy, Some(SystemTime::now() - TEN_MIN))?;
        assert_vacuumed(&before, &after, &action);
        Ok(())
    }

    /// No record of a last vacuum, or one in the future (the clock moved
    /// back), counts as the interval elapsed.
    #[test]
    fn reclaim_runs_with_a_missing_or_future_sidecar() -> Result<()> {
        let (before, after, action) = reclaim_case(small_policy(), None)?;
        assert!(before.sidecar.is_none());
        assert_vacuumed(&before, &after, &action);

        let future = SystemTime::now() + Duration::from_secs(24 * 60 * 60);
        let (before, after, action) = reclaim_case(small_policy(), Some(future))?;
        assert_vacuumed(&before, &after, &action);
        Ok(())
    }

    /// The interval has elapsed but free pages are under the floor.
    #[test]
    fn reclaim_skips_free_pages_under_the_floor() -> Result<()> {
        let policy = ReclaimPolicy {
            min_free_bytes: 100 * 1024 * KIB,
            ..small_policy()
        };
        let (before, after, action) = reclaim_case(policy, Some(SystemTime::now() - TWO_HOURS))?;
        assert_untouched(&before, &after, &action);
        Ok(())
    }

    /// A reclaim out of budget stops at the first chunk boundary. The pass
    /// reports `complete: false`, the free pages stay, and the sidecar does not
    /// move, so the interval does not restart. The next reclaim, with budget,
    /// finishes.
    #[test]
    fn a_reclaim_out_of_budget_stops_early_and_the_next_one_finishes() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open_with(
            &path,
            ReclaimPolicy {
                budget: Duration::ZERO,
                ..small_policy()
            },
        )?;
        let addr = fill_and_free(&cache, &path)?;
        let old = SystemTime::now() - TWO_HOURS;
        write_sidecar(&path, old)?;
        let before = snap(&path)?;

        let report = cache.reclaim_after_trim()?;
        let after = snap(&path)?;
        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed {
                    complete: false,
                    ..
                }
            ),
            "{report:?}"
        );
        assert_eq!(after.free_pages, before.free_pages, "no chunk ran");
        assert_eq!(after.sidecar, before.sidecar, "the sidecar did not move");
        assert_kept(&cache, &addr)?;

        cache.set_maintenance_overrides(MaintenanceOverrides {
            policy: Some(small_policy()),
            ..MaintenanceOverrides::default()
        });
        let report = cache.reclaim_after_trim()?;
        assert_vacuumed(&after, &snap(&path)?, &report.action);
        assert_kept(&cache, &addr)?;
        Ok(())
    }

    /// A database as an older heph creates it, without `auto_vacuum =
    /// INCREMENTAL`: page size 8 KiB, WAL, the schema at version 1, mode NONE.
    fn none_db(path: &std::path::Path, addr: &Addr) -> Result<()> {
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA page_size = 8192;
             PRAGMA journal_mode = WAL;
             CREATE TABLE artifacts (
                 addr   TEXT NOT NULL,
                 hashin TEXT NOT NULL,
                 name   TEXT NOT NULL,
                 data   BLOB NOT NULL,
                 PRIMARY KEY (addr, hashin, name)
             );
             CREATE INDEX idx_artifacts_addr_hashin ON artifacts (addr, hashin);
             PRAGMA user_version = 1;",
        )?;
        conn.execute(
            "INSERT INTO artifacts (addr, hashin, name, data) VALUES (?1, 'h', 'keep', ?2)",
            rusqlite::params![LocalCacheSQLite::key(addr), b"kept bytes".as_slice()],
        )?;
        Ok(())
    }

    fn has_written_at(path: &std::path::Path) -> Result<bool> {
        has_column(&Connection::open(path)?, "artifacts", "written_at")
    }

    /// The migration from version 1 to 2 adds `written_at` and keeps every row. A
    /// row from before it has no write time, which `max_age_local` reads as
    /// expired.
    #[test]
    fn written_at_migrates_and_keeps_entries() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "old");
        none_db(&path, &addr)?;
        assert!(!has_written_at(&path)?, "a v1 database has no written_at");

        let cache = open(&path)?;
        assert_kept(&cache, &addr)?;
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert!(has_written_at(&path)?);
        assert_eq!(cache.written_at(&addr, "h", "keep")?, None);

        put(&cache, &addr, "new", b"y")?;
        assert!(
            cache.written_at(&addr, "h", "new")?.is_some(),
            "a write after the migration is stamped"
        );
        Ok(())
    }

    /// An older heph writes with an `INSERT OR REPLACE` that names four columns.
    /// That still works on a version 2 database, and leaves `written_at` NULL, even
    /// over a row this heph stamped.
    #[test]
    fn an_older_heph_can_still_insert() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        let cache = open(&path)?;
        put(&cache, &addr, "a", b"x")?;
        assert!(cache.written_at(&addr, "h", "a")?.is_some());

        let older = Connection::open(&path)?;
        for name in ["a", "b"] {
            older.execute(
                "INSERT OR REPLACE INTO artifacts (addr, hashin, name, data) \
                 VALUES (?1, 'h', ?2, ?3)",
                rusqlite::params![LocalCacheSQLite::key(&addr), name, b"older".as_slice()],
            )?;
        }
        drop(older);

        for name in ["a", "b"] {
            let mut data = Vec::new();
            cache
                .reader(&addr, "h", name)?
                .reader
                .read_to_end(&mut data)?;
            assert_eq!(data, b"older", "{name}");
            assert_eq!(cache.written_at(&addr, "h", name)?, None, "{name}");
        }
        Ok(())
    }

    /// The `VACUUM` of a `heph tool gc` conversion and the end-of-request
    /// `incremental_vacuum` both keep the column and its values.
    #[test]
    fn compaction_keeps_written_at() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let old = make_addr("pkg", "old");
        none_db(&path, &old)?;
        let cache = open(&path)?;
        cache.set_maintenance_overrides(MaintenanceOverrides {
            policy: Some(small_policy()),
            free_space: Some(u64::MAX),
            ..MaintenanceOverrides::default()
        });
        let fresh = make_addr("pkg", "fresh");
        put(&cache, &fresh, "a", b"x")?;
        let stamped = cache.written_at(&fresh, "h", "a")?;
        assert!(stamped.is_some());

        let report = cache.compact_for_gc(Box::new(|| true))?;
        assert!(
            matches!(report.action, CompactAction::Converted { .. }),
            "{report:?}"
        );
        assert!(has_written_at(&path)?, "VACUUM kept the column");
        assert_eq!(cache.written_at(&fresh, "h", "a")?, stamped);
        assert_eq!(cache.written_at(&old, "h", "keep")?, None);

        let reclaim = fill_and_free(&cache, &path)?;
        let kept = cache.written_at(&reclaim, "h", "keep")?;
        assert!(kept.is_some());
        write_sidecar(&path, SystemTime::now() - Duration::from_secs(2 * 60 * 60))?;
        let report = cache.reclaim_after_trim()?;
        assert!(
            matches!(report.action, CompactAction::Vacuumed { .. }),
            "{report:?}"
        );
        assert!(has_written_at(&path)?, "incremental_vacuum kept the column");
        assert_eq!(cache.written_at(&reclaim, "h", "keep")?, kept);
        assert_eq!(cache.written_at(&fresh, "h", "a")?, stamped);
        assert_eq!(cache.written_at(&old, "h", "keep")?, None);
        Ok(())
    }

    /// Two processes that migrate one version 1 database at once both succeed. The
    /// second one finds the column already added instead of failing the `ALTER
    /// TABLE`. Two threads, each on its own connection, play the processes.
    #[test]
    fn concurrent_migration_from_two_processes() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "old");
        none_db(&path, &addr)?;

        let barrier = Arc::new(std::sync::Barrier::new(2));
        let threads: Vec<_> = (0..2)
            .map(|_| {
                let (path, barrier) = (path.clone(), Arc::clone(&barrier));
                std::thread::spawn(move || -> Result<()> {
                    barrier.wait();
                    migrate_schema(&path, hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT)
                })
            })
            .collect();
        for t in threads {
            t.join().expect("thread")?;
        }
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert!(has_written_at(&path)?);

        // A migrator that skips the lock (an older heph takes none) and finds
        // the version behind runs the guarded DDL again: it must not fail.
        Connection::open(&path)?.execute_batch("PRAGMA user_version = 1;")?;
        migrate_schema(&path, hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT)?;
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);

        let cache = open(&path)?;
        assert_kept(&cache, &addr)?;
        assert_eq!(cache.written_at(&addr, "h", "keep")?, None);
        Ok(())
    }

    /// An existing NONE database stays NONE, because converting it is a full
    /// rewrite, which only `heph tool gc` does. Its rows stay, writes work, and the
    /// end-of-request reclaim does nothing to it.
    #[test]
    fn an_existing_none_database_stays_none_and_keeps_its_rows() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "reclaim");
        none_db(&path, &addr)?;
        assert_eq!(pragma::<i64>(&path, "auto_vacuum")?, 0);

        let cache = open_with(&path, small_policy())?;
        assert_kept(&cache, &addr)?;
        fill_and_free(&cache, &path)?;
        assert_eq!(pragma::<i64>(&path, "auto_vacuum")?, 0, "still NONE");
        assert_eq!(pragma::<i64>(&path, "page_size")?, 8192);

        let before = snap(&path)?;
        let report = cache.reclaim_after_trim()?;
        assert_eq!(report.before.mode, VacuumMode::None);
        assert_untouched(&before, &snap(&path)?, &report.action);
        assert_kept(&cache, &addr)?;
        Ok(())
    }

    /// A vacuum is chunked: a write queued while it runs commits at the next
    /// chunk boundary, not after the last chunk.
    #[test]
    fn a_write_queued_during_a_vacuum_commits_between_chunks() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open_with(&path, small_policy())?;
        let addr = fill_and_free(&cache, &path)?;
        let free_before = u64::try_from(snap(&path)?.free_pages)?;

        // Per chunk: (index, rows named `mid` visible on the writer connection).
        let seen: Arc<Mutex<Vec<(usize, i64)>>> = Arc::default();
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let (queued_tx, queued_rx) = mpsc::channel::<()>();
        let hook: ChunkHook = Box::new({
            let seen = Arc::clone(&seen);
            move |chunk, conn: &Connection| {
                let n: i64 = conn
                    .query_row(
                        "SELECT count(*) FROM artifacts WHERE name = 'mid'",
                        [],
                        |r| r.get(0),
                    )
                    .expect("count mid");
                seen.lock().expect("seen").push((chunk, n));
                if chunk == 0 {
                    go_tx.send(()).expect("signal the writer");
                    queued_rx
                        .recv_timeout(Duration::from_secs(30))
                        .expect("the write was queued");
                }
            }
        });

        let report = std::thread::scope(|s| -> Result<CompactReport> {
            let (cache, addr) = (&cache, &addr);
            s.spawn(move || {
                go_rx.recv().expect("go");
                put(cache, addr, "mid", b"queued mid-vacuum").expect("queue mid");
                queued_tx.send(()).expect("ack");
            });
            cache.maintain(
                MaintainKind::AfterTrim(small_policy()),
                Box::new(|| true),
                Some(hook),
            )
        })?;

        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed { complete: true, .. }
            ),
            "{report:?}"
        );
        let seen = seen.lock().expect("seen").clone();
        assert_eq!(
            seen.first(),
            Some(&(0, 0)),
            "not committed before: {seen:?}"
        );
        assert_eq!(
            seen.get(1),
            Some(&(1, 1)),
            "committed at the first boundary after it was queued: {seen:?}"
        );
        assert!(
            seen.len() >= 4,
            "the vacuum went on for more chunks after the write: {seen:?}"
        );
        // Whole chunks: the small write queued mid-vacuum can only take free
        // pages, never add a chunk's worth.
        let chunks = u64::try_from(seen.len())?;
        assert!(
            chunks <= free_before.div_ceil(SMALL_CHUNK_PAGES) + 1,
            "{chunks} chunks for {free_before} free pages: {seen:?}"
        );
        assert!(cache.exists(&addr, "h", "mid")?);
        assert_eq!(snap(&path)?.free_pages, 0);
        Ok(())
    }

    /// Another connection's write lock can keep a batch out past the busy timeout,
    /// e.g. when the gc of another process converts the database. The batch is
    /// retried, not dropped. Its slot stays pending meanwhile, and it commits once
    /// the lock is released.
    #[test]
    fn a_batch_kept_out_past_the_busy_timeout_commits_after_release() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        let busy = Duration::from_millis(50);
        cache.set_maintenance_overrides(MaintenanceOverrides {
            busy_timeout: Some(busy),
            ..MaintenanceOverrides::default()
        });
        let addr = make_addr("pkg", "busy");
        put(&cache, &addr, "first", b"spawns the writer")?;
        assert!(cache.exists(&addr, "h", "first")?);

        let holder = Connection::open(&path)?;
        holder.execute_batch("BEGIN IMMEDIATE;")?;
        put(&cache, &addr, "held", b"queued behind the lock")?;
        std::thread::sleep(busy * 10);
        assert!(
            cache
                .pending
                .pending(&LocalCacheSQLite::key(&addr), "h", "held")
                .is_some(),
            "still queued, not dropped, ten busy timeouts in"
        );
        holder.execute_batch("COMMIT;")?;

        let mut data = Vec::new();
        cache
            .reader(&addr, "h", "held")
            .context("committed once the lock was released")?
            .reader
            .read_to_end(&mut data)?;
        assert_eq!(data, b"queued behind the lock");
        Ok(())
    }

    /// The busy deadline belongs to the writer, not to each batch. With the lock
    /// held past it, all `BATCHES` queued batches are given up on in about one
    /// deadline plus one busy timeout per later batch. With a deadline per batch, an
    /// exit that waits on the queue would take `BATCHES` deadlines. A commit after
    /// the release resets the deadline, so the next lock is retried for a whole
    /// deadline again.
    #[test]
    fn the_busy_deadline_spans_batches_and_resets_on_commit() -> Result<()> {
        const BATCHES: u32 = 4;
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        let busy = Duration::from_millis(50);
        let total = Duration::from_millis(1000);
        cache.set_maintenance_overrides(MaintenanceOverrides {
            busy_timeout: Some(busy),
            busy_retry_total: Some(total),
            ..MaintenanceOverrides::default()
        });
        let addr = make_addr("pkg", "deadline");
        put(&cache, &addr, "first", b"spawns the writer")?;
        assert!(cache.exists(&addr, "h", "first")?);

        let holder = Connection::open(&path)?;
        holder.execute_batch("BEGIN IMMEDIATE;")?;
        // Queued behind the closed gate, so the writer takes them in whole batches
        // of `WRITE_BATCH_MAX` and not one by one.
        cache.gate.close();
        let jobs = WRITE_BATCH_MAX * usize::try_from(BATCHES)?;
        for i in 0..jobs {
            put(&cache, &addr, &format!("held-{i}"), b"x")?;
        }
        let started = Instant::now();
        cache.gate.open();
        // Batches drain in order: the last key's slot is released with the
        // last batch, and then the read finds nothing.
        assert!(
            cache
                .reader(&addr, "h", &format!("held-{}", jobs - 1))
                .is_err(),
            "the lock was never released: every batch was given up on"
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed >= total,
            "given up before the deadline: {elapsed:?}"
        );
        // A deadline restarted per batch costs at least `BATCHES` deadlines,
        // so that is the bound. A tighter one would be flaky. The busy handler of
        // sqlite counts its short sleeps at their nominal length, and on a loaded
        // macOS runner each one takes longer. One 50ms busy timeout can then take
        // several times that: 4 batches took 2.48s against a 1s deadline.
        assert!(
            elapsed < total * BATCHES,
            "{BATCHES} batches took {elapsed:?}: the deadline ({total:?}) restarted per batch"
        );

        holder.execute_batch("COMMIT;")?;
        put(&cache, &addr, "after", b"commits once released")?;
        assert!(
            cache.exists(&addr, "h", "after")?,
            "past the deadline, the first batch after the release commits on its one attempt"
        );

        // The commit reset the deadline, so a new lock is retried for much longer
        // than the single busy timeout that an expired deadline allows.
        holder.execute_batch("BEGIN IMMEDIATE;")?;
        put(&cache, &addr, "again", b"retried, not dropped")?;
        std::thread::sleep(busy * 6);
        assert!(
            cache
                .pending
                .pending(&LocalCacheSQLite::key(&addr), "h", "again")
                .is_some(),
            "still retried six busy timeouts in: the deadline was reset"
        );
        holder.execute_batch("COMMIT;")?;
        assert!(cache.exists(&addr, "h", "again")?);
        Ok(())
    }

    /// Pages per chunk under [`small_policy`]: 64 KiB of 8 KiB pages.
    const SMALL_CHUNK_PAGES: u64 = 8;

    /// The free page counts the writer connection sees after each chunk.
    fn freelist_hook(seen: &Arc<Mutex<Vec<u64>>>) -> ChunkHook {
        let seen = Arc::clone(seen);
        Box::new(move |_, conn: &Connection| {
            let n: i64 = conn
                .query_row("PRAGMA freelist_count", [], |r| r.get(0))
                .expect("freelist_count");
            seen.lock()
                .expect("seen")
                .push(u64::try_from(n).expect("non-negative"));
        })
    }

    /// Every chunk of an incremental vacuum frees a whole chunk of pages (the
    /// last one what is left), so a pass over `free` pages takes
    /// `ceil(free / chunk_pages)` chunks. A `PRAGMA incremental_vacuum(N)` that is
    /// stepped once frees only one page, so a pass would take one chunk per page.
    #[test]
    fn each_vacuum_chunk_frees_a_whole_chunk() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open_with(&path, small_policy())?;
        fill_and_free(&cache, &path)?;
        let free_before = u64::try_from(snap(&path)?.free_pages)?;
        assert_eq!(small_policy().chunk_bytes / 8192, SMALL_CHUNK_PAGES);

        let seen: Arc<Mutex<Vec<u64>>> = Arc::default();
        let report = cache.maintain(
            MaintainKind::AfterTrim(small_policy()),
            Box::new(|| true),
            Some(freelist_hook(&seen)),
        )?;

        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed { complete: true, .. }
            ),
            "{report:?}"
        );
        let seen = seen.lock().expect("seen").clone();
        let mut prev = free_before;
        for &free in &seen {
            let freed = prev.saturating_sub(free);
            if free > 0 {
                assert_eq!(freed, SMALL_CHUNK_PAGES, "{free_before} → {seen:?}");
            } else {
                assert!(
                    (1..=SMALL_CHUNK_PAGES).contains(&freed),
                    "{free_before} → {seen:?}"
                );
            }
            prev = free;
        }
        assert_eq!(
            u64::try_from(seen.len())?,
            free_before.div_ceil(SMALL_CHUNK_PAGES),
            "{free_before} free pages → {seen:?}"
        );
        Ok(())
    }
}
