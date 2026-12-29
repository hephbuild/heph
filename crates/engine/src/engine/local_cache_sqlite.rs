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
/// Its job is to make exhaustion *diagnosable* rather than to prevent it: see
/// [`read_pool_headroom`], which is a budget and not a guarantee. It stays
/// generous because the alternative failure is worse — a shortage that would have
/// cleared turns into a failed build.
const READ_POOL_TIMEOUT: Duration = Duration::from_secs(30);

/// How long the schema check waits for its pooled read connection — see
/// [`LocalCacheSQLite::check_schema`].
const SCHEMA_CHECK_TIMEOUT: Duration = Duration::from_millis(500);

/// Read connections to keep beyond the streaming-read (pipe permit) budget, for
/// the callers that take one with **no** permit.
///
/// Sizing the pool at exactly the permit budget leaves zero headroom, and a
/// streaming read holds its connection until the *consumer* drops the reader —
/// so a burst of streaming reads can own every connection for an unbounded time
/// while `exists`, `list_targets`, `list_target_entries`, `seekable_reader` and
/// the SELECT phase of `reader` are still trying to acquire one. Those then
/// block for [`READ_POOL_TIMEOUT`] on paths that are supposed to be a single
/// indexed lookup.
///
/// **A budget, not a proof.** The demand it covers is real threads — tokio
/// workers, `hcore::blocking` jobs, rayon, and on Linux one FUSE session
/// thread per core, each of which takes an unpermitted connection per `read` and
/// per `copy_up` — and under simultaneous peak load from all of them the pool can
/// still be exhausted. Two of the callers are not brief either: `list_targets`'
/// producer holds its connection for a whole GC stream, and `seekable_reader`'s
/// `OwnedBlob` holds one for the reader's lifetime.
///
/// Derived from the pipe budget, so it tracks the parallelism the *caller* asked
/// for (`2 * cfg.parallelism`) rather than what the machine happens to have —
/// `--jobs 4` on a 64-core box should not size a pool for 64-way work. Capped
/// because every connection carries `cache_size = -64000` and `mmap_size = 256
/// MiB`, so this is not a free sum.
fn read_pool_headroom(pipe_limit: usize) -> usize {
    pipe_limit.clamp(16, 64)
}

/// Cap on the bytes one write transaction moves.
///
/// Batching amortizes the commit, but the blob `io::copy` happens *inside* the
/// transaction, so the batch's byte total is how long the single writer thread is
/// unavailable — and every reader of a key in it, plus every reader of a key
/// merely queued behind it, waits on `PendingSlot`'s untimed condvar for that
/// whole time. Counted alone, 64 jobs is anywhere from a few KiB to the spill
/// threshold times 64.
///
/// Whichever limit is reached first ends the batch. A single job larger than this
/// still goes on its own — one blob cannot be split across transactions — so this
/// bounds the batching, not the blob.
const WRITE_BATCH_MAX_BYTES: i64 = 32 * 1024 * 1024;

type Key = (String, String, String);

/// Bounds the streaming reads open at once, each of which holds a pooled
/// connection until its reader drops. The "pipe" names (this, the permit,
/// `with_pipe_limit`) are from when the streaming path copied through a pipe.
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
    /// **Contract:** callers must be on a thread that may block — a dedicated OS
    /// thread (the sqlite writer thread, a `hcore::blocking` job, a rayon
    /// worker) or a tokio worker that has handed off its core via
    /// `tokio::task::block_in_place`. Calling this directly from a tokio task
    /// parks the worker and can starve the runtime; so does
    /// `hproc::process_supervisor::block_or_inline`, which on Linux *is* inline on
    /// the worker — the cache write path goes through `hcore::blocking` instead.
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
/// Both kinds of waiter are real: GC and the FUSE reader are on OS threads where
/// parking is exactly right, while the engine's read path is a tokio task where
/// parking is the bug. [`settle`](Self::settle) serves both out of one
/// critical section.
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
    /// Raw wakers rather than a `tokio::sync::Notify`/`oneshot` so the slot
    /// needs no runtime to exist: plain waker traffic works from any polling
    /// context, costs nothing extra, and keeps this type free of assumptions
    /// about who drives it.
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
    /// landed. For OS-thread callers only — see [`PendingSlot`].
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
    /// The wake-up is issued by the sqlite writer thread, off-runtime — plain
    /// cross-thread waker traffic, which is trusted: the dropped-wake hazard
    /// this wait used to insure with `hcore::blocking`'s backstop failed to
    /// reproduce across ~40M wakes (`docs/CONCURRENCY_MEASUREMENTS.md` §2),
    /// and the registry it armed no longer exists.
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
    /// Key → the slot that will be the *last* to complete for that key.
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
    /// The lock spans the send because the tracker's whole contract is that the
    /// slot a reader finds for a key is the last one to complete for it.
    /// Registering and sending separately breaks that: two writers of one key
    /// interleave as *A registers, B registers, B sends, A sends*, leaving the map
    /// pointing at B's slot while the channel completes it first — the reader
    /// wakes and reads bytes A is about to overwrite. The send is a push onto an
    /// unbounded channel, so the critical section stays a pointer swap either way.
    ///
    /// Registration deliberately happens here, at enqueue, and not when a writer
    /// is *opened*: the window a reader can be made to wait for is the queue→commit
    /// gap, which the writer thread bounds. Registering at open would stretch it
    /// across the caller's whole streaming write — a remote blob's download and
    /// gunzip, or a target's tar and compress — which nothing bounds.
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
        // died — which also dropped every command still in the channel. So neither
        // this slot nor the one it displaced will ever be completed by anyone.
        // Clear the key and complete the displaced slot by hand, or a reader that
        // already found it waits on a commit that is never coming: an OS thread
        // parks forever, and a task hangs on a `PendingWrite` with no timeout and
        // nothing to see. Our own slot was never published — the insert and this
        // rollback are one critical section — so it needs no completion.
        m.remove(&key);
        drop(m);
        if let Some(previous) = superseded {
            previous.settle(false);
        }
        None
    }

    /// The in-flight slot for a key, for a caller that wants to await the commit
    /// rather than park on it. `None` — the common case — means a probe of this
    /// key will not block.
    fn pending(&self, addr: &str, hashin: &str, name: &str) -> Option<Arc<PendingSlot>> {
        let m = self.map.lock().expect("pending tracker poisoned");
        // Idle map short-circuits before the scan; the caller already paid for the
        // formatted addr, which its own lookup needs either way.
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

    /// Map holds only in-flight writes/deletes (typically empty on the read hot
    /// path), so a borrowed scan beats allocating an owned `Key` tuple purely to
    /// call `get`.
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

/// A maintenance pass (see [`cache_db_space`]) for the writer thread, which runs
/// it on its connection — the one every cache write goes through — and sends the
/// outcome back on `reply`.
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

/// Test-only brake on the writer thread, held closed while a test observes the
/// queued-but-uncommitted states.
///
/// `Existence::Queued`, a superseded write and a queued delete all live in the
/// window between enqueue and commit, which the writer thread closes in
/// microseconds — racing it produces flaky tests that mostly assert nothing. The
/// whole type and its call site are test-only (`cfg(test)` or the
/// `test-support` feature, which `crates/e2e` reaches it through
/// [`Engine::hold_local_cache_writes`](crate::engine::Engine::hold_local_cache_writes)),
/// so production keeps the unbraked loop.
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
/// A database at this version (or newer) has the tables and indexes below and
/// its persistent settings (WAL; 8 KiB pages if it was created at this version)
/// applied,
/// so opening it runs no DDL: before this, every process re-ran the whole
/// `CREATE … IF NOT EXISTS` batch, which parses the schema on a read-write
/// connection on the startup path of every command. A database below it — a
/// fresh file, or one written before the version existed (`0`) — is brought up
/// by [`migrate_schema`], which is idempotent and serialized across processes.
///
/// Bump it, and extend [`migrate_schema`], with any schema change. An older heph
/// opening a newer database re-runs its own `IF NOT EXISTS` DDL unconditionally
/// and never reads this value, so a bump does not lock older binaries out.
///
/// - 1: `artifacts (addr, hashin, name, data)`.
/// - 2: `artifacts.written_at`, nullable unix milliseconds: when this heph
///   wrote the entry, what `max_age_local` measures (D27). An older heph's
///   inserts name their columns and leave it NULL; so does a remote fill.
const SCHEMA_VERSION: i64 = 2;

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
/// migrated) before the first connection of either kind; read connections are
/// opened by the pool as reads need them; the read-write connection and its
/// writer thread exist only once something is written. A command that reads
/// the cache and writes nothing never opens a read-write connection, and so
/// never pays the checkpoint-and-unlink a read-write connection's close costs.
pub struct LocalCacheSQLite {
    db_path: PathBuf,
    /// The outcome of this process's one schema check (and migration, if one
    /// was needed). A failure is latched as its rendered chain: every later
    /// use returns the same error at once instead of re-running the check, its
    /// lock wait and its pool retries on every read.
    schema: std::sync::OnceLock<Result<(), String>>,
    read_pool: r2d2::Pool<SqliteConnectionManager>,
    /// The writer, spawned by the first write; a failed spawn is latched like
    /// [`Self::schema`].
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
    /// The lock is held for the whole pass, the conversion's `VACUUM`
    /// included, which rewrites the file and holds its write lock throughout:
    /// another heph process using this home meanwhile waits — its schema check
    /// on the migration lock (up to `MIGRATE_LOCK_TIMEOUT`, only for a database
    /// it has to migrate), its cache writes on the write lock, which its writer
    /// retries for up to [`WRITE_BUSY_RETRY_TOTAL`] in all before dropping the
    /// batches still kept out.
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
    /// would otherwise drain the writer — an entrypoint invocation, whose
    /// freshly built deps must be cached when the tool exits (D43). Writes
    /// queued after the call are not waited for. Awaits; never parks a worker.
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
        // Nothing to delete opens no writer, as a loop of zero deletes would not.
        if names.is_empty() {
            return Ok(());
        }
        let addr_key = Self::key(addr);
        let tx = self.writer_tx()?;
        // A name repeated in one call is queued once: a second registration
        // would supersede the first slot in the tracker, and only the slot the
        // tracker holds is released if the writer thread dies.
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

    /// [`Self::with_pipe_limit`] with the pool knobs given rather than derived:
    /// without the [`DEFAULT_MAX_CONCURRENT_PIPES`] floor a test can saturate the
    /// pipe budget without writing 64 blobs, and with an explicit headroom and
    /// timeout it can reach the exhaustion path in milliseconds instead of 30
    /// seconds.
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
    /// `connect_delay` to open, standing in for a loaded machine where the
    /// pool's helper thread is slow to get scheduled.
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
            // Zero, so building the pool opens nothing: a connection is opened
            // by the first read that needs one (after the schema check), not at
            // engine construction for every command whether it reads or not.
            .min_idle(Some(0))
            // Once opened, a connection stays: with `min_idle` 0 the default
            // 10-minute idle timeout would reap every idle connection, and the
            // next read would have to open one again — the open that stalls for
            // the whole connection timeout if the db file has gone since (see
            // `check_schema`).
            .idle_timeout(None)
            // Explicit rather than inherited: this bound is load-bearing for the
            // stall it converts into an error, and it should not move because
            // r2d2 changed a default.
            .connection_timeout(read_pool_timeout)
            // Likewise pinned. It defaults to `true`, running `manager.is_valid()`
            // on every checkout — free today only because `r2d2_sqlite`'s
            // `is-valid` feature is off, so that call is `execute_batch("")`. One
            // feature unification away it becomes a round trip per checkout, i.e.
            // per FUSE read, from an unrelated crate.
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
    /// is not building — an attached viewer reading an approval notice back.
    /// It never creates, migrates or writes the database: one that is missing
    /// or below [`SCHEMA_VERSION`] is unavailable, and every write errors.
    ///
    /// Every blob is read whole, inline: such a reader reads a few small blobs,
    /// and has no use for the streaming path's permits.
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

    /// The brake on this cache's writer thread. See [`WriterGate`]. It lives on
    /// the cache rather than the writer, so it can be closed before the writer
    /// thread is spawned by the first write.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn writer_gate(&self) -> Arc<WriterGate> {
        Arc::clone(&self.gate)
    }

    /// Make sure the schema is at [`SCHEMA_VERSION`] before any connection
    /// uses it. Once per process; free after the first call, and a failure is
    /// returned again, at once, to every later caller (see [`Self::schema`]).
    fn ensure_schema(&self) -> Result<()> {
        self.schema
            .get_or_init(|| self.check_schema().map_err(|e| format!("{e:#}")))
            .as_ref()
            .map(|_| ())
            .map_err(|e| anyhow::anyhow!("sqlite cache {:?} is unavailable: {e}", self.db_path))
    }

    /// The schema check behind [`Self::ensure_schema`].
    ///
    /// It reads `user_version` on a pooled read connection — the one the first
    /// read needed anyway — and only a database below the current version is
    /// opened read-write for [`migrate_schema`]. A missing file goes straight
    /// to the migration: a read-only open of it would fail. So does one the
    /// check cannot read — the migration's read-write open then reports the
    /// real error, and a database another process is creating at this moment
    /// is waited for under the migration lock rather than failed.
    ///
    /// The check's connection wait is [`SCHEMA_CHECK_TIMEOUT`], not the pool's:
    /// nothing else holds a connection yet, so the only way to wait at all is
    /// an open that fails, which r2d2 retries until the timeout — 30 s of
    /// stall per process for a database it cannot open.
    fn check_schema(&self) -> Result<()> {
        let current = self.db_path.exists()
            && self
                .read_pool
                .get_timeout(SCHEMA_CHECK_TIMEOUT)
                .ok()
                .and_then(|conn| {
                    conn.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))
                        .ok()
                })
                .is_some_and(|version| version >= SCHEMA_VERSION);
        if !current && self.read_only {
            anyhow::bail!("absent or not current, and this handle only reads");
        }
        if !current {
            migrate_schema(&self.db_path)?;
            // Leave one read connection idle in the pool, as the check above
            // does for a database that was already current. Without it, the
            // first read after the db file vanished (a cache dir removed
            // mid-run, a test's tempdir dropped under a queued trim) has to
            // open one, and r2d2 retries that failing open for the pool's full
            // 30 s timeout. A held connection keeps reading the unlinked file,
            // as the eager pool before lazy opening did.
            //
            // This wait is the pool's, not `SCHEMA_CHECK_TIMEOUT`: the
            // migration just opened this file, so an open that is still
            // pending here is a slow one, not one that will fail. On a loaded
            // CI runner the helper thread took longer than 500 ms to run it,
            // and the whole cache was reported unavailable.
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
    /// commit ([`LocalCache::writer_at`]): a copy's source stamp, or NULL for
    /// a remote fill, which `max_age_local` reads as expired (D27).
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
        // would make every reader of the key wait out the caller's whole
        // streaming write — see `PendingTracker::register_and_send`. A writer
        // dropped without commit therefore strands no waiter: nothing was ever
        // registered for it.
        Ok(Box::new(SqliteCacheWriter {
            writer_tx: self.writer_tx()?.clone(),
            pending: self.pending.clone(),
            key: Some((Self::key(addr), hashin.to_string(), name.to_string())),
            buf: Some(SpooledTempFile::new(SPOOL_MEM_THRESHOLD)),
            size: 0,
            stamp,
        }))
    }

    /// The committed entry's bytes and `written_at`, in one statement — one
    /// read snapshot, so both are of the same write. `None` when absent.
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
    /// Failure here is the connection timeout elapsing far more often than sqlite
    /// being broken, and the two have nothing in common to investigate — so the
    /// message names the pool rather than the query. r2d2's own error is kept as
    /// the source, which is what distinguishes "waited and nothing freed up" from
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
            // If join fails (panic in bg thread), there's nothing useful to do here.
            drop(handle.join());
        }
    }
}

/// Bring the database at `db_path` up to [`SCHEMA_VERSION`], creating it (and
/// its directory) if needed.
///
/// Safe against other processes doing the same at the same moment. Migrators
/// serialize on an exclusive `flock` of `<db>-migrate.lock` (waiting at most
/// [`MIGRATE_LOCK_TIMEOUT`](hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT)) and re-read the
/// version under it, so only the first one does any work. The lock is not
/// belt-and-braces: switching a database to WAL takes its exclusive lock
/// *without* consulting the busy handler, so two processes creating the same
/// fresh database used to fail one of them with "database is locked" — under
/// the old open-time DDL just as much as here. The DDL and the version stamp
/// still commit in one `BEGIN IMMEDIATE` transaction, so a migrator from an
/// older heph (which takes no lock) can only ever find the objects present.
fn migrate_schema(db_path: &std::path::Path) -> Result<()> {
    if let Some(parent) = db_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating sqlite cache dir {parent:?}"))?;
    }
    let _lock =
        hwalk::migrate_lock::lock_migration(db_path, hwalk::migrate_lock::MIGRATE_LOCK_TIMEOUT)
            .context("serializing the sqlite cache schema migration")?;

    let mut conn = Connection::open(db_path)
        .with_context(|| format!("opening sqlite cache at {db_path:?}"))?;
    conn.busy_timeout(Duration::from_secs(10))
        .context("setting sqlite cache busy timeout")?;
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("reading sqlite cache schema version")?;
    if version >= SCHEMA_VERSION {
        // Another process migrated while this one waited for the lock.
        return Ok(());
    }
    // Outside the transaction: none can change inside one. All persist in the
    // file, and the order is load-bearing: the page size and auto-vacuum only
    // take effect on a database whose header is not written yet, and switching
    // to WAL writes it — WAL first left every database at the 4 KiB default
    // and auto-vacuum NONE, which is what every pre-versioning database has.
    // On such a database (version 0, already WAL) the page size is a silent
    // no-op, which is harmless: it is a per-file setting every sqlite reads.
    //
    // `auto_vacuum = INCREMENTAL` only on a database with no tables yet: there
    // it is free, and it lets the end-of-request reclaim return free pages to
    // the filesystem (`cache_db_space`). An existing NONE database stays NONE
    // on open — switching it takes a full `VACUUM`, a rewrite of the whole file
    // that no open may stall on; `heph tool gc` does it when the disk has room.
    // The mode lives in the header, so an older heph opens either kind.
    let fresh: bool = conn
        .query_row("SELECT count(*) = 0 FROM sqlite_master", [], |row| {
            row.get(0)
        })
        .context("reading sqlite cache schema")?;
    //
    // Page size first: `auto_vacuum` ahead of it fixed the page size at the
    // 4 KiB default (pinned by `a_fresh_database_gets_its_persistent_pragmas`).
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
    // COLUMN` has no `IF NOT EXISTS`, so v1 → v2 asks `table_info` inside the
    // transaction: an older heph (which takes no migration lock) may have
    // created the table, and a migrator that lost a race finds the column.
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
         CREATE INDEX IF NOT EXISTS idx_artifacts_addr_hashin ON artifacts (addr, hashin);",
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
/// A panic anywhere in [`writer_loop`] used to leave the whole map registered
/// forever. That parked an OS thread — visible in a stack dump — but now an
/// awaiting task would hang on a `PendingWrite` that never resolves, with no
/// timeout, no error and nothing to see. Draining on unwind turns a silent hang
/// back into a cache miss.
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

/// Bytes a command will move inside the transaction. A delete moves none — it is
/// one indexed `DELETE`, and batching those freely is the point.
fn write_bytes(cmd: &WriterCmd) -> i64 {
    match cmd {
        WriterCmd::Write(job) => job.size,
        WriterCmd::Delete(_) | WriterCmd::Maintain(_) => 0,
    }
}

/// Take `first` plus whatever is already queued, up to [`WRITE_BATCH_MAX`] jobs
/// or [`WRITE_BATCH_MAX_BYTES`] of blob data — whichever comes first. A
/// maintenance job met on the way ends the batch and goes onto `maintenance`
/// instead: it is not a write, and the writes queued after it wait for it.
fn collect_batch(
    first: WriterCmd,
    rx: &mpsc::Receiver<WriterCmd>,
    maintenance: &mut VecDeque<MaintainJob>,
) -> Vec<WriterCmd> {
    let mut batch = Vec::with_capacity(WRITE_BATCH_MAX);
    let mut batch_bytes = write_bytes(&first);
    batch.push(first);
    // The byte check is *before* the `try_recv`, so a first job that is already
    // over the cap goes alone rather than dragging a second one in with it.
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
/// keeps its batches out (`SQLITE_BUSY` after the connection's busy timeout),
/// counted from the first refusal since the last commit — across batches, not
/// per batch. Long enough to outlast another process's `heph tool gc`
/// converting a large `cache.db`, whose `VACUUM` holds the write lock for the
/// whole rewrite; bounded so a stuck holder (a suspended gc, say) cannot park
/// the writer, every reader of a queued key, and the owner's exit, forever.
pub(crate) const WRITE_BUSY_RETRY_TOTAL: Duration = Duration::from_secs(5 * 60);
/// The longest pause between two attempts of a kept-out batch.
const WRITE_BUSY_BACKOFF_MAX: Duration = Duration::from_secs(2);

/// Whether `e` is sqlite reporting another connection's lock.
///
/// `SQLITE_BUSY` only. Without shared-cache mode, which heph never enables,
/// `SQLITE_LOCKED` is a conflict inside this one connection (a statement still
/// reading a table being dropped, say): no other process releases it, so
/// retrying it would only wait out the deadline.
fn is_busy(e: &anyhow::Error) -> bool {
    e.chain()
        .filter_map(|c| c.downcast_ref::<rusqlite::Error>())
        .any(|e| e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy))
}

/// [`process_batch`], retried while another process's write lock keeps it
/// out, until the cache is `closing` (dropped: it must not hang its owner's
/// exit) or the lock has kept the writer out for [`WriterEnv::busy_retry_total`].
///
/// The deadline is the writer's, not the batch's: it starts at the first
/// refusal since the last commit ([`WriterEnv::busy_since`]) and only a commit
/// resets it. Once it has passed, each later batch gets a single attempt — one
/// busy timeout — until one commits, so a lock that is never released costs
/// the whole queue the deadline plus one busy timeout per batch, not the
/// deadline per batch.
///
/// A failed attempt rolled back, so the next one starts from nothing; each
/// attempt waits out the busy timeout itself, the pause between two only
/// spaces them. A batch that is given up on is lost: normally a miss, but see
/// the module docs of `cache_db_space` for when it is not.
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

    // Whether the batch succeeded or not, the pending slots must be released so that
    // readers don't hang. On failure the readers will simply observe NotFound from the
    // DB, which is the correct behavior for a write that didn't land; a delete that
    // didn't is an error to whoever waits for it.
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
/// its chunks, so a vacuum delays a cache write by at most one chunk. A failure
/// is the requester's to report; it never touches the write path.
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

        // Release the lookup's connection before acquiring semaphore + a fresh
        // pipe connection, which looks the key up again: a rowid is only good
        // inside the snapshot it was read in (see `open_blob`), and the key may
        // be gone by now — a miss, then.
        drop(blob);
        drop(conn);

        // Semaphore acquired before pool, to bound the streaming reads (each
        // holding a pooled connection) to the permit budget.
        let permit = self.pipe_sem.acquire();
        let blob = OwnedBlob::new(self.read_conn()?, &addr_key, hashin, name)?;
        let size = blob.len() as u64;

        // The consumer reads the blob directly; the blob and its connection go
        // back to the pool when the reader drops, then the permit is released.
        // A read error reaches the consumer as one.
        Ok(SizedReader {
            size,
            reader: Box::new(GuardedReader {
                inner: blob,
                _permit: permit,
            }),
            bytes: None,
        })
    }

    /// A blob that [`reader`](Self::reader) reads inline, without the rest that it may wait for: the
    /// schema check, the commit of a queued write of the key, and a connection (one that is idle, or
    /// none: opening one is up to the pool's helper thread).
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
        // Report the queue rather than wait on it — deliberately *not*
        // `self.exists`, whose `wait_if_pending` would park on a slot registered
        // after the check below and put the caller's thread right back on the
        // condvar this method exists to avoid.
        //
        // Nothing here blocks: a write landing between the check and the SELECT
        // simply isn't seen, and "absent" is a legitimate answer for a reader with
        // no happens-before against a concurrent write.
        let addr_key = Self::key(addr);
        if let Some(slot) = self.pending.pending(&addr_key, hashin, name) {
            return Ok(Existence::Queued(PendingWrite::new(slot.wait_async())));
        }
        Ok(Existence::Committed(
            self.exists_committed(&addr_key, hashin, name)?,
        ))
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        // The inherent `exists_committed` is exactly this method's contract: one
        // indexed point lookup, no `wait_if_pending`.
        Self::exists_committed(self, &Self::key(addr), hashin, name)
    }

    /// One point lookup of `length(data)`, rather than the default's `reader`,
    /// which takes a streaming permit and a second connection for a large blob
    /// only to drop them.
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
        // Stream distinct addrs over a bounded channel: the producer holds one
        // pooled connection and a `SELECT DISTINCT addr` cursor on a dedicated
        // thread, the consumer pulls one addr at a time. Bounded so a slow
        // consumer (GC locking/resolving each target) applies backpressure
        // instead of buffering every target in memory.
        let conn = self.read_conn()?;
        let (tx, rx) = mpsc::sync_channel::<Result<String>>(256);
        // Dedicated thread (not rayon) so a saturated rayon pool can't starve
        // this long-lived producer and deadlock the consumer on `recv`.
        std::thread::Builder::new()
            .name("heph-gc-list-targets".to_string())
            .spawn(move || {
                let mut stmt = match conn.prepare("SELECT DISTINCT addr FROM artifacts") {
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
            .prepare_cached("SELECT DISTINCT hashin FROM artifacts WHERE addr=?1")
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
            .prepare_cached("SELECT name FROM artifacts WHERE addr=?1 AND hashin=?2")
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
        // A delete must have landed before the caller moves on — GC counts freed
        // bytes against it — so this waits rather than reporting the queue like
        // `existence` does. That makes `delete` a thread-parking call by contract:
        // its callers (`gc_entry`, `SpillWriter::spill`) must be on the blocking
        // pool or a dedicated OS thread, never on a runtime worker.
        anyhow::ensure!(
            slot.wait(),
            "the cache could not commit the delete of {name}"
        );
        Ok(())
    }

    /// Queue every delete, then wait on them all: the writer thread drains
    /// them into one batch, so a revision costs one commit instead of one per
    /// artifact. An error when any did not commit. Parks the thread, like
    /// [`delete`](Self::delete).
    fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> Result<()> {
        let mut slots = Vec::with_capacity(names.len());
        let queued = self.queue_deletes(addr, hashin, names, |slot| slots.push(slot));
        // Waited on even when a later send failed, so whatever was queued has
        // settled before the caller sees the error — as with one delete at a
        // time, where the deletes before the failing one had landed.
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
/// A rowid names a row only inside the snapshot it was read in. Opened by
/// rowid in a later transaction, the blob could be another key's: another
/// process deleting the row and inserting a different key that reuses the
/// rowid, or a `VACUUM` renumbering the rows of a table with no `INTEGER
/// PRIMARY KEY` (as `artifacts` has none), would serve that key's bytes as
/// this one's — a wrong cache hit.
///
/// So the lookup's cursor is kept open, its statement unreset, until the blob
/// is open. A connection's read transaction — and with it, in WAL mode, its
/// snapshot — lasts while any of its statements is active, so the lookup and
/// the open see one snapshot; once open, the blob is that active statement,
/// and every read through it sees the same snapshot until it is dropped.
/// `a_blob_opened_under_the_lookup_cursor_reads_the_lookups_snapshot` pins
/// this down.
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
/// 1. *Drop order* — `blob` is declared before `_conn`, and Rust drops fields in
///    declaration order, so the blob is finalized while its connection is alive.
/// 2. *A stable address* — the connection is behind a `Box`, so the
///    `&Connection` the blob captured stays valid when this struct is moved.
///
/// The `Box` is the subtle one and is **not** an allocation to optimize away.
/// [`r2d2::PooledConnection`] stores its `Connection` inline, so without the
/// indirection the borrow would be taken from a local that is then *moved* into
/// the returned struct (and moved again by every `Box::new`/return after it),
/// leaving the blob pointing at a dead stack slot. Reads then go through a
/// dangling pointer, which surfaces as sqlite's `RefCell` appearing already
/// mutably borrowed — a panic inside `Blob::read`, followed by a second panic in
/// this struct's own drop, i.e. a non-unwinding abort of the whole process.
/// Boxing first is what makes the address the blob captured outlive the moves.
struct OwnedBlob {
    blob: rusqlite::blob::Blob<'static>,
    /// Boxed for address stability — see the type doc. Never dereferenced here;
    /// it exists to keep the connection alive and pinned for `blob`.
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

        // Stamped at enqueue, not at the batch commit: the entry was complete
        // now, and a batch held back by another process's lock must not make
        // it read younger.
        let written_at_ms = match &self.stamp {
            Stamp::Now(clock) => Some(clock.now_ms()),
            Stamp::At(at) => *at,
        };
        // The key becomes pending here, at enqueue — see `writer` for why not at
        // open. From this point `exists`/`reader` wait for the writer thread's
        // batch commit rather than answering from stale committed state.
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
            // The registration was rolled back inside `register_and_send`, so
            // readers fall through to the DB and observe NotFound rather than
            // waiting for a commit that will never come.
            .context("queueing a cache write: sqlite writer thread is gone")?;
        Ok(())
    }
}

impl SqliteCacheWriter {
    /// Abandon the entry, as a drop would, but hand back the bytes written so
    /// far, rewound to the first one. Nothing reaches the cache.
    ///
    /// So the spill cache can move a staged prefix to its FS store without a
    /// round trip through sqlite. Nothing is queued and nothing was registered
    /// (that happens in `commit`), so no reader of the key waits on it.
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
        // Dropped without commit: discard the spool. Nothing was registered for
        // this key (that happens at enqueue, in `commit`), so no waiter is
        // stranded — the entry simply never existed.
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

    /// The read connection left idle after a migration may be slow to open —
    /// the pool's one helper thread is not scheduled at once on a loaded
    /// machine — and that is not a failure. Waiting for it with the schema
    /// check's 500 ms reported the cache unavailable (`timed out waiting for
    /// connection`, plugingo-e2e on a busy CI runner).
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

    /// A fresh database is created at the current schema version.
    #[test]
    fn a_fresh_database_is_stamped_with_the_schema_version() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let cache = open(&path)?;
        assert!(!cache.exists(&make_addr("pkg", "t"), "h", "a")?);
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        assert!(has_index(&path)?);
        Ok(())
    }

    /// At the current version the DDL is skipped: an object it would recreate
    /// stays absent. Below it — a database from before the version existed — the
    /// DDL runs again and the version is stamped.
    #[test]
    fn ddl_runs_only_when_the_schema_version_is_behind() -> Result<()> {
        let dir = tempdir()?;
        let path = dir.path().join("cache.db");
        let addr = make_addr("pkg", "t");
        put(&open(&path)?, &addr, "a", b"x")?;

        // Current version, index removed by hand: reopening must not notice.
        Connection::open(&path)?.execute_batch("DROP INDEX idx_artifacts_addr_hashin;")?;
        let cache = open(&path)?;
        assert!(cache.exists(&addr, "h", "a")?);
        put(&cache, &addr, "b", b"y")?;
        drop(cache);
        assert!(
            !has_index(&path)?,
            "DDL must be skipped at the current version"
        );

        // An older database (version 0): the DDL is applied and the version set.
        Connection::open(&path)?.execute_batch("PRAGMA user_version = 0;")?;
        let cache = open(&path)?;
        assert!(cache.exists(&addr, "h", "b")?, "migration keeps the data");
        drop(cache);
        assert!(has_index(&path)?, "DDL must run on an older database");
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);
        Ok(())
    }

    /// Several caches opening the same fresh database at the same instant — the
    /// shape of concurrent heph processes on a new home — all succeed, and every
    /// write lands.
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

    /// The persistent pragmas take effect on a fresh database: the page size is
    /// set before the switch to WAL writes the header (WAL first silently left
    /// it at 4096), and auto-vacuum is deliberately left off.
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

    /// Asserts that a use of a broken cache fails promptly — well under the
    /// migration lock's and the pool's waits — with an error naming the db, and
    /// that the failure is latched: a second use returns the same error again,
    /// promptly, without re-running the check.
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

    /// The cache dir vanishing after first use (a concurrent clean, or a test's
    /// tempdir dropped while a deferred trim is still queued) must not turn the
    /// next read into a 30 s stall: the first use leaves a read connection in
    /// the pool, on a fresh database as on an existing one, and that
    /// connection keeps answering. Before, the pool opened nothing for a fresh
    /// db, the next read had to open the vanished file, and r2d2 retried that
    /// for its whole timeout — which parked the bookkeeping lane under the
    /// sandbox-cleaner tests.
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

    /// A database this process cannot open at all. r2d2 retries a failing
    /// open until the pool's 30 s timeout, which the schema check used to wait
    /// out in full.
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

    /// The open-time batch the previous binary (before `user_version`,
    /// 372319d9) ran on every open, verbatim.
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

    /// A current database opened by the previous binary in between (a
    /// downgrade and back) keeps its version, settings and rows, and the next
    /// open migrates nothing: it never takes the migration lock.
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

    /// A write command of a declared size. The spool is empty — `collect_batch`
    /// only reads `size`, which is what the real writer records too.
    fn write_cmd(name: &str, size: i64) -> WriterCmd {
        WriterCmd::Write(WriteJob {
            key: ("//pkg:t".to_string(), "h".to_string(), name.to_string()),
            buf: SpooledTempFile::new(SPOOL_MEM_THRESHOLD),
            size,
            written_at_ms: None,
            slot: PendingSlot::new(),
        })
    }

    /// The blob `io::copy` runs *inside* the write transaction, so the batch's
    /// byte total is how long the single writer thread is unavailable — and every
    /// reader of a key in that batch, or merely queued behind it, waits on an
    /// untimed condvar for exactly that long. Counting to 64 says nothing about
    /// it: 64 jobs is anywhere from a few KiB to 64× the spill threshold.
    #[test]
    fn a_write_batch_is_bounded_by_bytes_as_well_as_count() {
        let (tx, rx) = mpsc::channel();
        // Twenty jobs at a tenth of the cap each — well under the count bound of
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

    /// One blob cannot be split across transactions, so an over-cap job goes
    /// alone rather than being joined by another.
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

    /// Deletes move no bytes — one indexed `DELETE` each — so batching them
    /// freely is the whole point and the byte cap must not throttle them.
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
    /// drains them as one batch — with the writer held, all of them are in
    /// flight at once, where one `delete` at a time would show only the first.
    /// A name given twice does no harm, and everything named is gone after.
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
        // tracker locked: the poisoned lock would panic the writer thread, then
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

    /// A batch that does not commit, as on a full disk, deleted nothing: whoever
    /// waited for its deletes must hear so, or it counts bytes still on disk as
    /// freed.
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
    /// Small, so a saturated cache is cheap to build: the tests below need the
    /// permit budget full, not large.
    const HELD_PIPES: usize = 2;

    /// Writes `HELD_PIPES` blobs above the inline threshold and returns readers
    /// for all of them, undrained — so every pipe permit and its pooled
    /// connection stays taken until the readers drop.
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
    /// Racing against a deadline rather than measuring: on a loaded CI box a
    /// wall-clock assertion on an unblocked lookup is a coin flip, but "did it
    /// beat 5s" separates it cleanly from a pool parked for the full timeout.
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
    /// Sized at exactly the pipe budget, a handful of undrained readers therefore
    /// owned every connection in the pool, and the callers that take one with no
    /// pipe permit at all — `exists` here, but equally `list_targets`,
    /// `list_target_entries` and `seekable_reader` — blocked behind them for
    /// `READ_POOL_TIMEOUT` on what is a single indexed lookup.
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

    /// The pipe path is the *bursty* holder; `list_targets` is the permanent one.
    /// Its producer thread keeps a pooled connection and an open cursor for the
    /// whole GC stream, and blocks in `send` on a bounded channel — so a consumer
    /// that stops pulling parks that connection indefinitely. Headroom has to
    /// survive its own named long-hold callers, not just a burst.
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

    /// Headroom is a budget, not a guarantee — under simultaneous peak load from
    /// every unpermitted caller the pool can still run out. What must not happen
    /// then is a silent stall: the wait is bounded, and the error says the pool
    /// was exhausted rather than blaming the query that happened to be last.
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
    /// writer is opened for it. Registering at open makes every reader of the key
    /// wait out the caller's whole streaming write — a remote blob's download and
    /// gunzip, or a target's tar and compress — which nothing bounds; only the
    /// queue→commit gap is the writer thread's to close.
    ///
    /// Probed on a helper thread so a regression fails on the timeout instead of
    /// hanging the suite on an untimed condvar.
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

        // And once committed (queued), the wait is back on: the value is visible.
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

    /// The tracker's contract is that the slot a reader finds for a key is the
    /// *last* one to complete for it, which holds only while map order matches
    /// channel order. `register_and_send` keeps them in step by holding the map
    /// lock across the send; registering and sending separately lets two writers
    /// of one key interleave and leaves the map pointing at the slot that
    /// completes first, so a reader wakes and reads bytes the other write is about
    /// to overwrite.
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

    /// The point of the async waiter: a task waiting on a queued write must leave
    /// its worker free for everything else.
    ///
    /// The waiter is `tokio::spawn`ed rather than awaited inline, and that is the
    /// whole test. `#[tokio::test(flavor = "multi_thread")]` drives the test body
    /// on the *calling* thread via `block_on`, so an inline wait leaves the worker
    /// free and the test passes even against a thread-parking implementation —
    /// verified by swapping in `PendingSlot::wait`. Spawned, the waiter competes
    /// for the single worker: a parking implementation occupies it, the ticker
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
        // Stands in for the sqlite writer thread: completes the slot off-runtime,
        // and only once the runtime has demonstrably kept running. The spin is
        // bounded so a failing run ends instead of burning a core for the rest of
        // the test binary's life.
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

    /// A slot completed before the first poll must resolve at once rather than
    /// stranding a late waiter on a wake-up that already happened.
    #[tokio::test]
    async fn a_slot_completed_before_the_first_poll_resolves_at_once() {
        let slot = PendingSlot::new();
        slot.settle(true);
        tokio::time::timeout(std::time::Duration::from_secs(5), slot.wait_async())
            .await
            .expect("a slot completed before the first poll must resolve at once");
    }

    /// `settle` drains a `Vec` of wakers, so every task parked on one slot has to
    /// be woken — a single-waiter test would pass against a `notify_one`-shaped
    /// implementation that strands the rest.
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

    /// `existence` is the read path's probe now, and it must clear a saturated pool
    /// for the same reason `exists` must: it is one indexed lookup, and the whole
    /// point of it not waiting on the write queue is lost if it instead waits
    /// [`READ_POOL_TIMEOUT`] for a connection.
    ///
    /// Sibling of `undrained_streaming_reads_do_not_starve_an_indexed_lookup`, over
    /// the method the engine actually calls.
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

    /// The settled states: `existence` must agree with `exists` whenever nothing is
    /// in flight, or every caller of `exists_local` gets a different answer to the
    /// probe it replaced.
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

    /// Scribble over a few KiB of stack below the current frame.
    ///
    /// Only meaningful for the test above: it turns "the blob may point at a
    /// popped frame" from a platform-dependent maybe into a deterministic
    /// corruption. `black_box` keeps the writes from being optimized out.
    #[inline(never)]
    fn clobber_stack() {
        let mut scratch = [0xAAu8; 8192];
        std::hint::black_box(&mut scratch);
    }

    /// A seekable blob reader must survive being returned, boxed and moved.
    ///
    /// `OwnedBlob` extends the blob's borrow of its connection to `'static`. That
    /// is only sound while the `Connection` the blob captured stays put — and
    /// `PooledConnection` stores it inline, so taking the borrow *before* moving
    /// the connection into the struct leaves the blob pointing at a dead stack
    /// slot. The reader still constructs fine; it is the reads afterwards that go
    /// through a dangling pointer, which is why nothing catches it at the seam.
    ///
    /// This drives the shape `TarIndex::build` uses — interleaved seeks and short
    /// reads, well past the first buffer — across the move boundary, and checks
    /// the bytes rather than merely that it did not crash. Corrupt reads from a
    /// reused stack slot fail the comparison even when they do not panic.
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

        // Distinctive, position-dependent bytes: a wrong offset or a garbage read
        // cannot coincidentally match.
        let payload: Vec<u8> = (0..64_000u32).map(|i| (i % 251) as u8).collect();
        queued_write(&cache, &addr, "blob", &payload);
        assert!(cache.exists(&addr, "h", "blob")?); // barrier

        // Returned boxed from `seekable_reader`, then moved again into this local.
        let mut reader = cache
            .seekable_reader(&addr, "h", "blob")?
            .expect("sqlite serves a seekable reader");

        // Overwrite the stack region `OwnedBlob::new` and its callers used. If the
        // blob captured an address in a frame that has since been popped, this is
        // what a later caller doing ordinary work would do to it — made explicit
        // and immediate so the failure is deterministic here instead of appearing
        // as an abort somewhere downstream on one platform.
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

    /// A queued write has no settled answer, so `existence` reports the queue
    /// rather than guessing — and once the gate opens, the awaited answer is the
    /// write that landed.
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

    /// **The asymmetry the post-write cache trim is built on.**
    ///
    /// `exists` waits on this key's in-flight write (`wait_if_pending`);
    /// `list_target_entries` is a plain `SELECT DISTINCT hashin` and does not.
    /// So a revision whose every write is still queued is *invisible to an
    /// enumeration and knowable to a probe*.
    ///
    /// `Engine::try_trim_after_write` depends on exactly this: it counts with
    /// `list_target_entries`, corrects that count with `existence`, and orders the
    /// enumeration that chooses what to delete with `exists`. Its own tests use a
    /// double that *models* the asymmetry, so this is the test that says the
    /// backend really has it — delete `wait_if_pending` from `exists` and this
    /// fails here, where the property lives, instead of nowhere.
    ///
    /// Every observation is *captured* while the gate is shut and asserted only
    /// after it reopens. A panic with the gate closed would leave the writer
    /// thread parked in it, and `LocalCacheSQLite::drop` joins that thread — so
    /// asserting in place turns any failure into a hung test process instead of a
    /// red one. (Found exactly that way: the first version of this test deadlocked
    /// under the mutation it exists to catch.)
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
        // The non-blocking probe knows better, and does not settle it either.
        let existence_while_queued = cache.existence(&addr, "h", "manifest-v1.borsh")?;

        // `exists` must *block* until the write lands, on another thread since
        // this one has to open the gate.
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

    /// The other half of the same story, and the reason the trim's correction is
    /// *conditional*: `cache_locally` writes artifacts before the manifest on one
    /// FIFO writer, so a revision whose blob has committed is already in the
    /// enumeration even while its manifest is queued. That is the common case on a
    /// warm run, and it must cost no probe at all.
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

        // Captured, not asserted, while the gate is shut — see the test above.
        let listed = cache.list_target_entries(&addr)?;
        cache.gate.open();

        assert_eq!(
            listed,
            vec!["h".to_string()],
            "the hashin is listed on the strength of the committed blob alone"
        );
        Ok(())
    }

    /// The case a "queued means present" shortcut would get wrong: `delete`
    /// registers a slot too, so a key mid-GC reports `Queued` and then resolves to
    /// *absent*.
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

    /// The property the tracker exists for, end to end. Two writers on one key are
    /// opened in one order and queued in the *reverse* order; the reader must
    /// observe the last-enqueued bytes.
    ///
    /// Registering at writer-open would map the key to the slot of the
    /// last-*opened* writer — `second` here — which the writer thread completes
    /// first, so the reader would wake early and read "second" just before "first"
    /// overwrote it.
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

    /// A leaked map entry is invisible and fatal: `existence` would report `Queued`
    /// forever and `exists_local` would wait out its retries on every probe of that
    /// key for the rest of the process.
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

    /// Arm [`AFTER_ROWID_LOOKUP`] to do what another process's delete and a
    /// later insert reusing the rowid would: replace the looked-up row with
    /// `other`'s, at the same rowid.
    fn reuse_the_rowid_after_lookup(path: &std::path::Path, other: &Addr, bytes: &[u8]) {
        let path = path.to_path_buf();
        let other = LocalCacheSQLite::key(other);
        let bytes = bytes.to_vec();
        AFTER_ROWID_LOOKUP.with_borrow_mut(|hook| {
            *hook = Some(Box::new(move |row_id| {
                let conn = Connection::open(&path).expect("open a second connection");
                conn.busy_timeout(Duration::from_secs(10))
                    .expect("busy timeout");
                // `other` too, should an earlier swap have left it behind.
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

    /// A read whose row is replaced between its rowid lookup and its blob
    /// open — a delete, then an insert reusing the rowid — never serves the
    /// replacement's bytes as its own key: it serves the key's bytes from the
    /// lookup's snapshot, or misses. Serving the other key's bytes would be a
    /// wrong cache hit. Covers the inline, pipe and seekable paths.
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
    /// delivers the whole blob. A short `Ok` is the one wrong answer: the
    /// consumer would take a truncated blob for the artifact. The pipe copy this
    /// path once went through swallowed a read error as an early EOF.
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

    /// What `open_blob` rests on: with the lookup's cursor open until the blob
    /// opens, a row another connection replaces in between at the same rowid
    /// is invisible to the blob *and* to every other statement on the
    /// connection while the blob is open — one snapshot — and visible once the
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

    /// The commit-on-success contract at the backend that had the hole: a writer
    /// dropped without commit leaves no trace — not a readable entry, not a
    /// queued write — and does not poison the key for a later attempt.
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

    /// The poisoning schedule that motivated commit-on-success: a
    /// `hcore::blocking` pack job runs to completion even when its awaiting
    /// future is dropped, so a job that errors mid-tar abandons its writer with
    /// a partial spool. Under commit-on-drop that partial spool was enqueued and
    /// *replaced* the good entry under the same key; it must be discarded.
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

    /// Write [`BULK_BLOBS`] blobs and delete them, leaving their pages free;
    /// checkpoint the lot into the main file, then commit one more small row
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

    /// (1) The interval has not elapsed and free pages are under the cap.
    #[test]
    fn reclaim_waits_out_the_interval_below_the_cap() -> Result<()> {
        let (before, after, action) =
            reclaim_case(small_policy(), Some(SystemTime::now() - TEN_MIN))?;
        assert_untouched(&before, &after, &action);
        Ok(())
    }

    /// (2) The interval has elapsed and free pages are at the floor.
    #[test]
    fn reclaim_runs_once_the_interval_elapsed_above_the_floor() -> Result<()> {
        let (before, after, action) =
            reclaim_case(small_policy(), Some(SystemTime::now() - TWO_HOURS))?;
        assert_vacuumed(&before, &after, &action);
        Ok(())
    }

    /// (3) The interval has not elapsed, but free pages reached the cap.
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

    /// (4) No record of a last vacuum, or one in the future (the clock moved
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

    /// (5) The interval has elapsed but free pages are under the floor.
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

    /// (6) A reclaim out of budget stops at the first chunk boundary: the pass
    /// reports `complete: false`, the free pages stay, the sidecar does not
    /// move (so the interval does not restart) — and the next reclaim, with
    /// budget, finishes.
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

    /// A database from before `auto_vacuum = INCREMENTAL`, as every existing
    /// one is: page size 8 KiB, WAL, the schema at version 1, mode NONE.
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

    /// v1 → v2 adds `written_at` and keeps every row; a row from before the
    /// migration has no write time, which `max_age_local` reads as expired.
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

    /// N-1 heph's write — `INSERT OR REPLACE` naming four columns — still
    /// works on a v2 database, and leaves `written_at` NULL (even over a row
    /// this heph stamped).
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

    /// Compaction — the `VACUUM` of a `heph tool gc` conversion, and the
    /// end-of-request `incremental_vacuum` — keeps the column and its values.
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

    /// Two processes migrating one v1 database at once — two threads, each on
    /// its own connection — both succeed: the loser of the race finds the
    /// column already added instead of failing the `ALTER TABLE`.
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
                    migrate_schema(&path)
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
        migrate_schema(&path)?;
        assert_eq!(user_version(&path)?, SCHEMA_VERSION);

        let cache = open(&path)?;
        assert_kept(&cache, &addr)?;
        assert_eq!(cache.written_at(&addr, "h", "keep")?, None);
        Ok(())
    }

    /// The new binary leaves an existing NONE database NONE — converting it is
    /// a full rewrite, `heph tool gc`'s to do — keeps its rows, writes to it,
    /// and its end-of-request reclaim does nothing to it.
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

    /// A batch another connection's write lock keeps out past the busy
    /// timeout — another process's gc converting the database, say — is
    /// retried, not dropped: its slot stays pending meanwhile, and it commits
    /// once the lock is released.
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

    /// The busy deadline is the writer's, not each batch's: with the lock held
    /// past it, `BATCHES` queued batches are all given up on in about the
    /// deadline plus one busy timeout per later batch — not `BATCHES` times
    /// the deadline, which an exit waiting on the queue would sit through. A
    /// commit after the release resets it, so the next lock is retried for a
    /// whole deadline again.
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
        // Queued behind the closed gate, so they split into whole batches of
        // `WRITE_BATCH_MAX` instead of trickling in one by one.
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
        // so that is the bound. The batches' own cost is not bounded tighter:
        // sqlite's busy handler counts its short sleeps at their nominal
        // length, and on a loaded macOS runner each one oversleeps, so one
        // 50ms busy timeout has taken several times that (4 batches took
        // 2.48s there against a 1s deadline).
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

        // The commit reset the deadline: a new lock is retried again, well past
        // the single busy timeout a still-expired deadline would allow.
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
    /// `ceil(free / chunk_pages)` chunks — not one per page, which is what a
    /// `PRAGMA incremental_vacuum(N)` stepped once does.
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
