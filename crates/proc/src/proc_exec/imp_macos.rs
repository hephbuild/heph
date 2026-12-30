//! macOS subprocess pipeline: `posix_spawn` ([`posix_macos`]; `std::process` for
//! what that cannot start) + `std::thread` + `std::sync::mpsc`.
//!
//! No tokio types touch the spawn/drain/wait path. The only point where tokio
//! is involved is `block_in_place` at the async boundary, so the calling task
//! synchronously parks on a `std::sync::mpsc` condvar. Tokio's cross-thread
//! waker (`mio::Waker` → `EVFILT_USER`) is never used — see the module docs on
//! [`super`] for why, and note that this rules out `yield_now` *after* a
//! `block_in_place` as much as it rules out `spawn_blocking`: once the core has
//! been handed off, the task's own wake goes out over the remote path. Where a
//! blocking wait needs to be interruptible it terminates on a flag, not on a
//! wake.

use crate::process_supervisor;
use crate::process_watcher;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use hcore::hasync::Cancellable;
use std::io::{self, Write as _};
use std::process::{ChildStdin, ExitStatus, Output};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::{CHUNK_SIZE, STREAM_DRAIN_CHUNKS, Spec, StreamId, posix_macos};

/// Granularity for `recv_timeout` polls during `wait_or_cancel`. 100ms keeps
/// CPU idle while still giving sub-second cancel response. Independent of
/// the watcher's own 1s backstop poll.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Budget for joining drain threads after `exit_rx` has resolved. A drain
/// `read()` still blocking after this strongly implies a surviving
/// descendant (e.g. a daemon double-forked by the immediate child and
/// reparented to pid 1) is holding the pipe write end. We escalate with
/// `killpg` on the pgid (relies on the spawning driver setting
/// `setsid: true`) and grant a second budget.
///
/// One window, taken from the cross-backend [`super::DRAIN_DEADLINE`] so the
/// two backends share a single knob — but note this side spends it *twice*
/// (once before the `killpg`, once after), so the worst-case post-exit drain
/// is ~2x Linux's. See [`super::DRAIN_DEADLINE`] for what that divergence
/// does and does not cost.
const DRAIN_JOIN_BUDGET: Duration = super::DRAIN_DEADLINE;

/// Polling interval while waiting for drain threads' "done" flags after
/// `exit_rx`. Short enough to keep latency low; large enough not to spin.
const DRAIN_JOIN_POLL: Duration = Duration::from_millis(10);

/// How often the merged output park re-checks what [`Handle`] says of the
/// drains ([`DrainEnd`]).
///
/// This is a **liveness backstop, not a poll loop**: a chunk wakes the park
/// immediately, so a live stream never pays for it, and the whole loop runs
/// inside a *single* `block_in_place` — one worker handoff per park, exactly
/// as an unsliced `recv()` costs. The tick only decides how quickly the
/// reader notices that no chunk is ever coming.
///
/// It has to be a flag rather than an enclosing `timeout`. A future parked in
/// `block_in_place` is never `Pending`, so nothing outside it can end it —
/// `timeout` cannot fire, `select!` cannot drop the branch, `abort` has no
/// yield point. The obvious repair, returning `Pending` between ticks, is
/// worse than the disease: after `block_in_place` gives the core away the task
/// usually resumes core-less, so its next wake goes out through
/// `push_remote_task` → `notify_parked_remote` → `mio::Waker` → `EVFILT_USER`
/// — the very wake this module exists to avoid depending on. Terminating on a
/// flag the drain side sets keeps the whole path on the condvar.
const OUTPUT_PARK_TICK: Duration = Duration::from_millis(100);

fn is_multi_thread() -> bool {
    matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    )
}

/// Synchronously park the calling worker on `f` (multi-thread) or call `f`
/// inline (current-thread). Used for short non-blocking work (closing
/// stdin, joining drain threads). Callers MUST NOT pass `f` that performs
/// an indefinite blocking wait on current-thread — use [`recv_async`] for
/// channel waits instead.
fn block_or_inline<F, R>(f: F) -> R
where
    F: FnOnce() -> R,
{
    if is_multi_thread() {
        tokio::task::block_in_place(f)
    } else {
        f()
    }
}

/// One item on the merged drain channel. Chunks carry the stream they came
/// from so the single consumer can route them.
///
/// There is no explicit per-stream EOF marker: a drain thread owns its clone
/// of the sender and drops it on return, so "both streams finished" is
/// exactly "the channel disconnected". Nothing downstream needs to observe
/// one stream ending while the other runs.
enum DrainMsg {
    Chunk(StreamId, Vec<u8>),
    Err(StreamId, io::Error),
}

impl DrainMsg {
    fn stream(&self) -> StreamId {
        match self {
            Self::Chunk(id, _) | Self::Err(id, _) => *id,
        }
    }

    /// How many bytes of the child's output it carries.
    fn len(&self) -> usize {
        match self {
            Self::Chunk(_, chunk) => chunk.len(),
            Self::Err(..) => 0,
        }
    }
}

/// How much the drain threads may buffer ahead of the consumer.
///
/// Deliberately per-call-site rather than one global policy:
///
/// - **Streaming** ([`spawn`]) has a consumer running concurrently with the
///   child, so a bound turns into backpressure on the child and caps the
///   parent's heap.
/// - **Batch** ([`output`]) has *no* consumer until the child has been
///   reaped — it collects with `take_queued` afterwards. A bound there is a
///   guaranteed deadlock: the drain would block in `send`, stop reading, the
///   pipe would fill, and the child would never exit to release the wait that
///   would start the consumer.
///
/// `crossbeam_channel` rather than `std::sync::mpsc` only because std splits
/// bounded and unbounded into two *sender* types, which would force an enum
/// and a hand-written `send` on every drain thread to carry the choice.
/// Crossbeam's park is the same kernel wait, so the no-tokio-waker property
/// is unchanged.
#[derive(Clone, Copy)]
enum DrainCapacity {
    Bounded(usize),
    Unbounded,
}

impl DrainCapacity {
    fn channel(self) -> (Sender<DrainMsg>, Receiver<DrainMsg>) {
        match self {
            Self::Bounded(n) => crossbeam_channel::bounded(n),
            Self::Unbounded => crossbeam_channel::unbounded(),
        }
    }
}

/// Async reader over **both** of the child's output streams, backed by one
/// `std::sync::mpsc::Receiver`. Each `recv()` parks the calling worker via
/// `block_in_place` on the condvar inside the channel; never goes through
/// tokio's waker.
///
/// One receiver for two streams is the point. A per-stream reader whose
/// `recv` blocks the task means the first stream polled owns the task until
/// the child exits, and the other stream's output is invisible until then —
/// a compile that is quiet on stdout and noisy on stderr showed nothing at
/// all until it finished.
pub struct OutputReader {
    rx: Receiver<DrainMsg>,
    end: Arc<DrainEnd>,
    /// The streams that were piped.
    streams: Vec<StreamTail>,
}

/// What the [`OutputReader`] knows of one stream, to tell when the child's own
/// part of it is over although a process it left behind keeps the pipe open.
///
/// Per stream, so that a job flooding one of them does not use up what the
/// child may still have in the other.
struct StreamTail {
    id: StreamId,
    drain: Arc<DrainState>,
    /// Messages taken off the channel, against [`DrainState::handed`].
    seen: usize,
    /// How many bytes read since [`DrainEnd::unwatched`] can still be the
    /// child's. Everything past them was written by a process it left behind,
    /// and is discarded.
    of_the_child: usize,
}

impl StreamTail {
    fn new(id: StreamId, drain: &DrainHandle) -> Self {
        Self {
            id,
            drain: Arc::clone(&drain.state),
            seen: 0,
            of_the_child: LEFT_BY_THE_CHILD,
        }
    }

    /// Whether nothing of the child's is still to come, given whether the
    /// stream has been `quiet` for long enough.
    fn over(&self, quiet: bool) -> bool {
        if self.of_the_child == 0 {
            return true;
        }
        // The flags before the count: the drain raises the count first, so
        // this one includes every message handed over before the flag changed.
        let handing_over_nothing = self.drain.done.load(Ordering::Acquire)
            || (quiet && !self.drain.sending.load(Ordering::Acquire));
        handing_over_nothing && self.seen >= self.drain.handed.load(Ordering::Acquire)
    }
}

/// What the [`Handle`] side tells the [`OutputReader`] about drains that have
/// not reached EOF. A detached thread keeps its sender, so without this the
/// channel would never disconnect and the reader never end. See
/// [`OUTPUT_PARK_TICK`].
#[derive(Default)]
struct DrainEnd {
    /// The drains were found blocked in a `read` that nothing will end:
    /// nothing more is coming.
    abandoned: AtomicBool,
    /// The wait is over, so nobody looks at the drains any more. A drain that
    /// was busy handing over output at the deadline may block in that same
    /// `read` afterwards, and only the reader is left to notice.
    unwatched: AtomicBool,
}

/// The most a child can have left behind in one stream when it is reaped: a full
/// channel, the chunk the stream's drain holds and a full pipe.
const LEFT_BY_THE_CHILD: usize = STREAM_DRAIN_CHUNKS * CHUNK_SIZE + CHUNK_SIZE + 64 * 1024;

/// One spawned drain thread and what it says of itself.
struct DrainHandle {
    join: JoinHandle<()>,
    state: Arc<DrainState>,
}

/// What a drain thread publishes, for the wait and for the [`OutputReader`].
#[derive(Default)]
struct DrainState {
    /// Set right before the thread returns. Lets `Handle::wait` poll for
    /// completion under a deadline without calling `JoinHandle::join` (which
    /// has no timeout).
    done: AtomicBool,
    /// True while the thread is parked handing a chunk to the consumer rather
    /// than reading the pipe. The two are opposite diagnoses: a thread stuck
    /// in `read` is waiting on a stray descendant and only `killpg` can help
    /// it, while one stuck in `send` is waiting on *our* consumer, which no
    /// signal can hurry and which always releases it in the end (a dropped
    /// receiver fails the `send` outright).
    sending: AtomicBool,
    /// Messages handed over so far. Raised before `sending` is cleared and
    /// `done` is set, so whoever sees either of those sees this too.
    handed: AtomicUsize,
}

impl DrainState {
    /// Hand `msg` to the consumer. Returns `false` if there is none any more.
    fn hand_over(&self, tx: &Sender<DrainMsg>, msg: DrainMsg) -> bool {
        self.sending.store(true, Ordering::Release);
        let taken = tx.send(msg).is_ok();
        self.handed.fetch_add(1, Ordering::Release);
        self.sending.store(false, Ordering::Release);
        taken
    }
}

impl DrainHandle {
    fn finished(&self) -> bool {
        self.state.done.load(Ordering::Acquire)
    }

    /// Blocked on something only the consumer can end, so neither the
    /// escalation nor the abandon applies.
    fn waiting_on_consumer(&self) -> bool {
        !self.finished() && self.state.sending.load(Ordering::Acquire)
    }

    /// Blocked on a `read` that may never return.
    fn waiting_on_pipe(&self) -> bool {
        !self.finished() && !self.state.sending.load(Ordering::Acquire)
    }
}

/// Poll all drain `done` flags until they're set or `budget` elapses.
/// Returns `true` if every drain finished. Uses tokio's timer; the caller
/// must be in async context.
async fn poll_drains(drains: &[DrainHandle], budget: Duration) -> bool {
    if drains.is_empty() {
        return true;
    }
    let deadline = Instant::now() + budget;
    loop {
        if drains.iter().all(DrainHandle::finished) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let sleep = DRAIN_JOIN_POLL.min(deadline - now);
        tokio::time::sleep(sleep).await;
    }
}

/// Join every drain thread, dropping the result. The threads have set
/// `done` so the join is essentially non-blocking — this is just OS-level
/// cleanup of the thread resources.
fn join_finished(drains: Vec<DrainHandle>) {
    block_or_inline(|| {
        for d in drains {
            drop(d.join.join());
        }
    });
}

/// Wait for drain threads to reach EOF after the child has exited.
///
/// Happy path: every drain returns within `DRAIN_JOIN_BUDGET`. Bug-B
/// path: an orphaned descendant (reparented to pid 1 because the
/// immediate child double-forked) is still holding the pipe write end.
/// For a child spawned with `setsid` (`own_group`) we escalate with
/// `process_supervisor::kill_group(pid)` — `killpg` on the group, which
/// holds the whole tree; never the pid itself, which the watcher has
/// already reaped. A child in heph's own group has no group of its own to
/// kill, so nothing is sent. If that fails or was not possible (fd dup'd
/// into a process outside the group), we log and detach the still-running
/// threads rather than parking the runtime forever.
///
/// **The bounded streaming drain adds a third state**, and conflating it with
/// the second would be a bug in both directions. A thread parked in a full
/// `send` is not waiting on the child at all — it is waiting on our own
/// consumer, which no signal can hurry. Escalating would fire `killpg`
/// at a pid the watcher has already reaped (macOS recycles pids, and heph
/// spawns thousands per build), and abandoning would tell the reader to stop
/// while chunks are still queued for it. So the escalation and the abandon
/// both key off [`DrainHandle::waiting_on_pipe`] only; a consumer-blocked
/// drain is left to go on. It may then block in `read` for good, behind the
/// same kind of descendant, with this function long returned: that one the
/// reader ends itself ([`DrainEnd::unwatched`]).
async fn drain_with_deadline(pid: i32, own_group: bool, drains: Vec<DrainHandle>, end: &DrainEnd) {
    if drains.is_empty() {
        return;
    }
    if poll_drains(&drains, DRAIN_JOIN_BUDGET).await {
        join_finished(drains);
        return;
    }

    if drains.iter().any(DrainHandle::waiting_on_pipe) {
        tracing::warn!(
            pid,
            own_group,
            "proc_exec: drain threads still reading after child exit; killpg on pgid"
        );
        if own_group {
            process_supervisor::kill_group(pid);
        }

        if poll_drains(&drains, DRAIN_JOIN_BUDGET).await {
            join_finished(drains);
            return;
        }
    }

    let stuck = drains.iter().filter(|d| d.waiting_on_pipe()).count();
    let slow = drains.iter().filter(|d| d.waiting_on_consumer()).count();
    let finished: Vec<DrainHandle> = drains.into_iter().filter(DrainHandle::finished).collect();
    join_finished(finished);

    if stuck > 0 {
        // Nothing will ever end these reads, and they still hold their
        // senders, so the channel will never disconnect. Tell the reader
        // directly — unless the other stream's drain still has output to hand
        // over, which the reader must not stop short of.
        if slow == 0 {
            end.abandoned.store(true, Ordering::Release);
        }
        tracing::warn!(
            pid,
            stuck,
            "proc_exec: drain threads still blocked on read after killpg; detaching"
        );
    }
    if slow > 0 {
        tracing::debug!(
            pid,
            slow,
            "proc_exec: drain threads still handing output to a slower consumer; \
             leaving them to finish"
        );
    }
    // Stuck thread JoinHandles fall out of scope here; the OS threads
    // remain alive until their read() finally returns. Acceptable leak
    // — the alternative is parking a tokio worker indefinitely.
}

/// Name the stream a read error came from. With both streams on one channel
/// a bare `io::Error` no longer says which pipe failed, and "reading the
/// child's output failed" is not a diagnosis.
fn stream_error(id: StreamId, e: io::Error) -> io::Error {
    let stream = match id {
        StreamId::Stdout => "stdout",
        StreamId::Stderr => "stderr",
    };
    io::Error::new(e.kind(), format!("reading child {stream}: {e}"))
}

impl OutputReader {
    /// Wait for the next chunk from either stream. Returns `Ok(None)` once
    /// **both** streams have finished, `Ok(Some((stream, chunk)))` for data,
    /// or `Err(_)` if a drain thread reported an io error.
    ///
    /// Must not be polled on the same task as [`Handle::wait_or_cancel`] —
    /// see [`Handle`].
    ///
    /// Cancel-safe: there is no suspension point between taking a message off
    /// the channel and returning it, so a dropped `recv` cannot lose a chunk.
    pub async fn recv(&mut self) -> io::Result<Option<(StreamId, Vec<u8>)>> {
        self.recv_tagged().await.map_err(|(_, e)| e)
    }

    /// [`recv`](Self::recv), with a read error naming the stream it ended:
    /// a caller for which one stream is data and the other log treats the
    /// two differently. Same cancel-safety.
    pub async fn recv_tagged(
        &mut self,
    ) -> Result<Option<(StreamId, Vec<u8>)>, (StreamId, io::Error)> {
        match self.recv_msg().await {
            Some(DrainMsg::Chunk(id, chunk)) => Ok(Some((id, chunk))),
            Some(DrainMsg::Err(id, e)) => Err((id, stream_error(id, e))),
            None => Ok(None),
        }
    }

    /// Park until a message arrives, both streams finish, or the `Handle` side
    /// abandons a drain that will never reach EOF.
    ///
    /// The whole loop lives in **one** `block_in_place`: the tick re-checks a
    /// flag, it does not re-enter the runtime. Deliberately not
    /// `tokio::task::yield_now` between ticks — see [`OUTPUT_PARK_TICK`].
    async fn recv_msg(&mut self) -> Option<DrainMsg> {
        // Since when this call has had nothing of the child's, with nobody
        // watching the drains.
        let mut quiet = None;
        if is_multi_thread() {
            tokio::task::block_in_place(|| {
                loop {
                    match self.rx.recv_timeout(OUTPUT_PARK_TICK) {
                        Ok(msg) => {
                            if let Some(msg) = self.accept(msg) {
                                return Some(msg);
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => return None,
                        // Queued messages always win: `recv_timeout` only
                        // times out on an *empty* channel, so giving up here
                        // cannot drop anything already handed over.
                        Err(RecvTimeoutError::Timeout) => {
                            if self.end.abandoned.load(Ordering::Acquire) {
                                return None;
                            }
                        }
                    }
                    if self.nothing_more(&mut quiet) {
                        return None;
                    }
                }
            })
        } else {
            loop {
                match self.rx.try_recv() {
                    Ok(msg) => {
                        if let Some(msg) = self.accept(msg) {
                            return Some(msg);
                        }
                    }
                    Err(TryRecvError::Disconnected) => return None,
                    Err(TryRecvError::Empty) => {
                        if self.end.abandoned.load(Ordering::Acquire) {
                            return None;
                        }
                    }
                }
                if self.nothing_more(&mut quiet) {
                    return None;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
    }

    /// `msg`, unless it is past what the child can have left in its stream.
    fn accept(&mut self, msg: DrainMsg) -> Option<DrainMsg> {
        let id = msg.stream();
        let Some(stream) = self.streams.iter_mut().find(|s| s.id == id) else {
            return Some(msg);
        };
        stream.seen += 1;
        if !self.end.unwatched.load(Ordering::Acquire) {
            return Some(msg);
        }
        if stream.of_the_child == 0 {
            return None;
        }
        stream.of_the_child = stream.of_the_child.saturating_sub(msg.len());
        Some(msg)
    }

    /// Whether to stop although the pipes are still open. Once nobody watches
    /// the drains, that is when each stream has ended, has brought all that can
    /// be the child's, or has been quiet for [`DRAIN_JOIN_BUDGET`], the window
    /// the wait itself gives a drain.
    ///
    /// `quiet` carries the start of that window within one `recv`. One clock
    /// serves both streams, because whatever a stream brings of the child's
    /// ends the call; and it covers no time the consumer spent elsewhere.
    fn nothing_more(&self, quiet: &mut Option<Instant>) -> bool {
        if !self.end.unwatched.load(Ordering::Acquire) {
            return false;
        }
        let quiet = quiet.get_or_insert_with(Instant::now).elapsed() >= DRAIN_JOIN_BUDGET;
        if !self.streams.iter().all(|s| s.over(quiet)) {
            return false;
        }
        tracing::warn!(
            "proc_exec: the child is gone and a process it left behind holds its \
             output open; no longer reading it"
        );
        true
    }
}

/// Async stdin writer wrapping `std::process::ChildStdin`. Each write goes
/// through `block_in_place` so the caller can sit in a tokio task while the
/// underlying write is a sync `std::io::Write`.
///
/// The write blocks once the child's 64 KiB stdin pipe fills and the child is
/// not reading, and `block_in_place` does not make that `Pending` — so a
/// caller must not drive this on the same task as an [`OutputReader`]. See
/// `pluginexec::pump_stdin`, which is why it spawns.
pub struct StdinPump {
    inner: Arc<Mutex<Option<ChildStdin>>>,
}

impl StdinPump {
    pub async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        let inner = Arc::clone(&self.inner);
        let data = data.to_vec();
        block_or_inline(move || {
            let mut guard = inner
                .lock()
                .map_err(|e| io::Error::other(format!("stdin pump mutex poisoned: {e}")))?;
            if let Some(w) = guard.as_mut() {
                w.write_all(&data)
            } else {
                Err(io::Error::other("stdin pump closed"))
            }
        })
    }

    pub async fn shutdown(&mut self) -> io::Result<()> {
        let inner = Arc::clone(&self.inner);
        block_or_inline(move || {
            let mut guard = inner
                .lock()
                .map_err(|e| io::Error::other(format!("stdin pump mutex poisoned: {e}")))?;
            // Dropping ChildStdin closes the write end of the pipe; the child
            // sees EOF on its stdin.
            drop(guard.take());
            Ok(())
        })
    }
}

/// Live child handle: the drain threads' join handles and the merged output
/// channel. `process_watcher` reaps the process. Consume via
/// [`wait`](Self::wait) or [`wait_or_cancel`] to learn how it ended.
///
/// # Invariant: never poll a wait on the same task as [`OutputReader::recv`]
///
/// Both park the worker in `block_in_place`, and `wait_or_cancel` does so in
/// a loop that only ends when the child does. A `join!` of the two therefore
/// resolves to "the wait owns the task; nothing is read from the pipes; the
/// child blocks in `write(2)` once they fill; the child never exits" — a
/// deadlock, not a slowdown. Callers must `tokio::spawn` the wait (which is
/// what `pluginexec` does) or drive the reader elsewhere. The same applies to
/// tests: a canceller or a wait `join!`ed onto the reader's task is not just
/// flaky, it is wrong.
pub struct Handle {
    pid: i32,
    /// Spawned with `setsid`, so `pid` is also the id of a group that holds
    /// only the child's own descendants — the one a cancel kills.
    own_group: bool,
    stdin: Option<StdinPump>,
    output: Option<OutputReader>,
    drains: Vec<DrainHandle>,
    /// Shared with the [`OutputReader`].
    end: Arc<DrainEnd>,
    reaped: bool,
    /// Receiver registered with `process_watcher` at spawn time. The matching
    /// sender lives in the watcher's `pending` map; that registration is what
    /// guarantees `waitpid` runs even when the Handle is dropped without
    /// `wait*` being called (e.g. caller returns Err between spawn and wait).
    /// Without this, Drop's `kill_child` would SIGKILL the pid but nobody
    /// would reap it — permanent zombie.
    exit_rx: Option<mpsc::Receiver<io::Result<ExitStatus>>>,
    /// Auto-untracks the pid on the supervisor sidecar when the Handle is
    /// dropped. `None` if the supervisor was not initialized (e.g. tests).
    _track_guard: Option<process_supervisor::TrackGuard>,
}

impl Handle {
    pub fn pid(&self) -> i32 {
        self.pid
    }

    pub fn take_stdin(&mut self) -> Option<StdinPump> {
        self.stdin.take()
    }

    /// Take the merged stdout+stderr reader. `None` when neither stream was
    /// piped. Must be driven on a different task from the wait — see
    /// [`Handle`].
    pub fn take_output(&mut self) -> Option<OutputReader> {
        self.output.take()
    }

    /// Wait for exit, but cancel by `SIGKILL`-ing the child if `cancel`
    /// fires. Still consumes the final exit status before returning so the
    /// pid is reaped (no zombies).
    ///
    /// Parks its worker in `block_in_place` for the child's whole lifetime,
    /// and unlike [`OutputReader::recv`] has no tick: this wait is guaranteed
    /// to end (the watcher always sends an exit status) and on runtime
    /// teardown a wait that yielded might never be polled again, leaving the
    /// child unkilled and unreaped. The cost of that choice is the invariant
    /// on [`Handle`] — this must not share a task with an [`OutputReader`].
    pub(super) async fn wait_or_cancel(
        mut self,
        cancel: &(dyn Cancellable + Send + Sync),
    ) -> io::Result<ExitStatus> {
        let rx = self.exit_rx.take().expect("exit_rx must be set by spawn()");
        let pid = self.pid;
        // Multi-thread: block_in_place + recv_timeout poll; no tokio waker.
        // Current-thread (tests): async try_recv + tokio::time::sleep poll
        // so sibling tasks can make progress on the single thread.
        let status = if is_multi_thread() {
            let cancel_ref = cancel;
            tokio::task::block_in_place(move || -> io::Result<ExitStatus> {
                // Cancellation escalates: SIGINT first, then SIGKILL if the
                // child outlives the grace window. `interrupted_at` records
                // when we sent SIGINT so the same poll loop can time the grace.
                let mut interrupted_at: Option<Instant> = None;
                let mut killed = false;
                loop {
                    match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
                        Ok(Ok(s)) => return Ok(s),
                        Ok(Err(e)) => return Err(e),
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            if cancel_ref.is_cancelled() {
                                match interrupted_at {
                                    None => {
                                        process_supervisor::interrupt_child(pid);
                                        interrupted_at = Some(Instant::now());
                                    }
                                    Some(at) if !killed && at.elapsed() >= super::CANCEL_GRACE => {
                                        process_supervisor::kill_child(pid);
                                        killed = true;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            return Err(io::Error::other("watcher dropped sender"));
                        }
                    }
                }
            })?
        } else {
            let mut interrupted_at: Option<Instant> = None;
            let mut killed = false;
            loop {
                match rx.try_recv() {
                    Ok(Ok(s)) => break s,
                    Ok(Err(e)) => return Err(e),
                    Err(mpsc::TryRecvError::Empty) => {
                        if cancel.is_cancelled() {
                            match interrupted_at {
                                None => {
                                    process_supervisor::interrupt_child(pid);
                                    interrupted_at = Some(Instant::now());
                                }
                                Some(at) if !killed && at.elapsed() >= super::CANCEL_GRACE => {
                                    process_supervisor::kill_child(pid);
                                    killed = true;
                                }
                                _ => {}
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => {
                        return Err(io::Error::other("watcher dropped sender"));
                    }
                }
            }
        };
        self.reaped = true;
        let cancelled = cancel.is_cancelled();
        // The child is gone, but a descendant that ignored the SIGINT (a
        // shell's `&` job starts with it ignored) is not: kill what is left
        // of the group. Before the drain, which would otherwise wait on any
        // pipe that descendant holds; and within a poll of the watcher's reap,
        // which is what makes the id safe to signal (see `kill_group`).
        if cancelled && self.own_group {
            process_supervisor::kill_group(self.pid);
        }
        let drains = std::mem::take(&mut self.drains);
        drain_with_deadline(self.pid, self.own_group, drains, &self.end).await;
        if cancelled {
            return Err(io::Error::other("cancelled"));
        }
        Ok(status)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        // The wait consumes the handle, so this runs as it returns, and also
        // when it is dropped part way through its drain.
        self.end.unwatched.store(true, Ordering::Release);
        if self.reaped {
            return;
        }
        // Killed-without-wait path: SIGKILL the child. The pid was registered
        // with `process_watcher` at spawn time, so the watcher's NOTE_EXIT
        // handler (or the 1s WNOHANG backstop) will call `waitpid` and reap
        // the zombie. We do NOT block on the exit_rx here — that would risk a
        // deadlock on a runtime worker — but dropping it is safe because the
        // watcher reaps before it tries to send on the sender. Linux's Drop
        // does the same.
        process_supervisor::kill_unreaped(self.pid, self.own_group);
        // Nothing will run `drain_with_deadline` for this child now, so a
        // surviving descendant holding a pipe would leave an `OutputReader`
        // parked with no termination condition. Release it.
        self.end.abandoned.store(true, Ordering::Release);
    }
}

pub(super) fn spawn(spec: Spec) -> io::Result<Handle> {
    spawn_with(spec, DrainCapacity::Bounded(STREAM_DRAIN_CHUNKS))
}

fn spawn_with(spec: Spec, capacity: DrainCapacity) -> io::Result<Handle> {
    let own_group = spec.setsid;
    let mut child = match posix_macos::candidates(&spec) {
        Some(candidates) => {
            super::ensure_supervisor_for(&spec.program)?;
            posix_macos::start(spec, &candidates)?
        }
        None => super::build_command(spec)?.0.spawn()?.into(),
    };
    let pid = child.pid;

    let stdin_pump = child.stdin.take().map(|s| StdinPump {
        inner: Arc::new(Mutex::new(Some(s))),
    });

    // One channel, one clone of the sender per drain thread. The original is
    // dropped below so the receiver disconnects exactly when the *last*
    // stream finishes — that disconnect is the merged reader's EOF.
    let (tx, rx) = capacity.channel();
    let mut drains = Vec::with_capacity(2);
    let mut streams = Vec::with_capacity(2);
    if let Some(s) = child.stdout.take() {
        let drain = spawn_drain_thread(s, StreamId::Stdout, tx.clone());
        streams.push(StreamTail::new(StreamId::Stdout, &drain));
        drains.push(drain);
    }
    if let Some(s) = child.stderr.take() {
        let drain = spawn_drain_thread(s, StreamId::Stderr, tx.clone());
        streams.push(StreamTail::new(StreamId::Stderr, &drain));
        drains.push(drain);
    }
    drop(tx);
    let end = Arc::new(DrainEnd::default());
    let output = (!drains.is_empty()).then_some(OutputReader {
        rx,
        end: Arc::clone(&end),
        streams,
    });

    let track_guard = process_supervisor::register_child(pid);
    // Register with the kqueue watcher *before* returning the Handle. This
    // guarantees `waitpid` will eventually run on this pid even if the caller
    // drops the Handle without calling `wait*` (e.g. an error path between
    // spawn and wait in pluginexec). Without this registration, Drop's
    // `kill_child` would SIGKILL the pid but nobody would reap it → permanent
    // zombie observed under PPID of main heph.
    let exit_rx = process_watcher::register(pid);

    Ok(Handle {
        pid,
        own_group,
        stdin: stdin_pump,
        output,
        drains,
        end,
        reaped: false,
        exit_rx: Some(exit_rx),
        _track_guard: track_guard,
    })
}

pub(super) async fn output(
    spec: Spec,
    cancel: &(dyn Cancellable + Send + Sync),
) -> io::Result<Output> {
    // Unbounded on purpose. Nothing consumes the channel until the wait below
    // returns, so a bound here would stop the drains, fill the pipes, and
    // wedge the child — see `DrainCapacity`.
    let mut handle = spawn_with(spec, DrainCapacity::Unbounded)?;
    let queued = handle.take_output();

    // No collector needed on this side: the drain threads spawned by
    // `spawn_with` already read the pipes concurrently with the child (so the
    // 64 KiB pipe buffer can never wedge it) and park the chunks in their
    // unbounded channel. `wait_or_cancel` bounds the join on those threads
    // via `drain_with_deadline`, so by the time it returns either every
    // chunk has been queued or the drain has been abandoned.
    //
    // This drops the two `heph-proc-collect` threads a previous version
    // spawned per subprocess. Those threads were the actual hang: the
    // abandoned drain thread still holds its sender, so the collector's
    // `rx.recv()` never returned and `output` joined it under
    // `block_in_place`, parking a tokio worker for the descendant's whole
    // lifetime. The trade is memory: chunks now sit in the channel as
    // separate 8 KiB `Vec`s until the child exits instead of being folded
    // into one growing buffer as they arrive, so peak is ~2x the payload
    // while `take_queued` copies them out. Unbounded, as it was before.
    let status = handle.wait_or_cancel(cancel).await?;

    let (stdout, stderr) = take_queued(queued)?;

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Split everything the drain threads have already queued into the two
/// streams, without blocking.
///
/// Finished drains have dropped their senders, so this walks the channel to
/// `Disconnected` and returns both streams complete. An abandoned drain (a
/// descendant that outlived the child still holds the pipe write end) leaves
/// its sender alive; we stop at `Empty` and return what the child itself
/// wrote rather than parking on bytes that are not ours. Dropping the
/// receiver here also releases the stuck thread the moment its `read`
/// returns, since its next `send` fails.
fn take_queued(reader: Option<OutputReader>) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let Some(reader) = reader else {
        return Ok((Vec::new(), Vec::new()));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    loop {
        match reader.rx.try_recv() {
            Ok(DrainMsg::Chunk(StreamId::Stdout, chunk)) => stdout.extend_from_slice(&chunk),
            Ok(DrainMsg::Chunk(StreamId::Stderr, chunk)) => stderr.extend_from_slice(&chunk),
            Ok(DrainMsg::Err(id, e)) => return Err(stream_error(id, e)),
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => {
                return Ok((stdout, stderr));
            }
        }
    }
}

fn spawn_drain_thread<R: io::Read + Send + 'static>(
    mut src: R,
    id: StreamId,
    tx: Sender<DrainMsg>,
) -> DrainHandle {
    let state = Arc::new(DrainState::default());
    let state_for_thread = Arc::clone(&state);
    let jh = std::thread::Builder::new()
        .name("heph-proc-drain".into())
        .spawn(move || {
            let mut buf = vec![0u8; CHUNK_SIZE];
            // Single exit point so `done` is always flipped to true on
            // any return path (EOF, send-error, read-error). The
            // bounded-join in `drain_with_deadline` relies on this flag.
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break, // EOF: drop tx → receiver sees Disconnected
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // Through `hand_over` exactly like the chunk path
                        // below: on a full bounded channel it blocks on *our*
                        // consumer, not on the child, and `waiting_on_pipe`
                        // must not misread that as a stray descendant still
                        // holding the read end — that misread escalates to
                        // `killpg` on a pid the watcher may have already
                        // reaped and macOS may have already recycled.
                        state_for_thread.hand_over(&tx, DrainMsg::Err(id, e));
                        break;
                    }
                };
                #[expect(
                    clippy::indexing_slicing,
                    reason = "n <= buf.len() by Read::read contract"
                )]
                let slice = buf[..n].to_vec();
                // On a bounded channel this blocks once the consumer is
                // `STREAM_DRAIN_CHUNKS` behind, which stops us reading and
                // lets the pipe fill — deliberate backpressure onto the
                // child's `write(2)`. Published so `drain_with_deadline` can
                // tell that apart from a `read` that will never return; see
                // `DrainState::sending`.
                if !state_for_thread.hand_over(&tx, DrainMsg::Chunk(id, slice)) {
                    break; // receiver dropped: stop reading
                }
            }
            state_for_thread.done.store(true, Ordering::Release);
        })
        .expect("spawn heph-proc-drain thread");
    DrainHandle { join: jh, state }
}

#[cfg(test)]
mod tests {
    use super::super::StdioSpec;
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::ffi::OsString;
    use std::path::PathBuf;

    /// `script` in a session of its own, with its stdout piped.
    fn sh(script: &str) -> Spec {
        Spec {
            program: PathBuf::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from(script)],
            env: vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))],
            cwd: PathBuf::from("/"),
            stdin: StdioSpec::Null,
            stdout: StdioSpec::Piped,
            stderr: StdioSpec::Null,
            setsid: true,
            ctty: false,
        }
    }

    /// Run `script`, which leaves a job behind that holds its stdout, and read
    /// its output only once the wait has returned: a consumer that is behind at
    /// the drain's deadline. Returns the bytes read up to the reader's EOF, or
    /// `None` if it had none within ten seconds.
    ///
    /// One chunk of buffer, so any three chunks leave the drain blocked handing
    /// one over, whatever the machine's load.
    async fn read_after_the_wait(script: &str) -> Option<usize> {
        let mut handle = spawn_with(sh(script), DrainCapacity::Bounded(1)).expect("spawn");
        let pid = handle.pid();
        let mut reader = handle.take_output().expect("stdout is piped");
        let cancel: Arc<StdCancellationToken> = Arc::new(StdCancellationToken::new());
        let status = handle.spawn_wait(cancel).await.expect("wait task");
        assert!(status.expect("wait").success());

        let read = tokio::spawn(async move {
            let mut total = 0;
            while let Some((_, chunk)) = reader.recv().await.expect("no read error") {
                total += chunk.len();
            }
            total
        });
        let total = tokio::time::timeout(Duration::from_secs(10), read).await;
        // The job is still in the group, so its id names nobody else. Without
        // this a reader that has no end would hold up the runtime's shutdown.
        process_supervisor::kill_group(pid);
        total.ok().map(|joined| joined.expect("read task"))
    }

    /// A drain blocked on its consumer at the deadline is not stuck, so the
    /// wait leaves it. It then finds the pipe held open by a background job,
    /// and nobody is left to say so: the reader has to end by itself.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_consumer_behind_at_the_deadline_is_not_left_waiting() {
        const PAYLOAD: usize = 3 * CHUNK_SIZE;
        let read =
            read_after_the_wait(&format!("head -c {PAYLOAD} /dev/zero; sleep 60 & exit 0")).await;
        assert_eq!(read, Some(PAYLOAD), "the reader waits for a stray job");
    }

    /// The same with a job that never stops writing: the channel is never empty.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_job_that_keeps_writing_does_not_hold_the_reader() {
        let read = read_after_the_wait("yes & exit 0").await;
        assert!(read.is_some(), "the reader follows a stray job for ever");
    }

    /// The most a child can leave behind once the channel is full: the chunk in
    /// the drain's hands and a full pipe.
    const LAST_WORDS: usize = CHUNK_SIZE + 64 * 1024;

    /// The stream the stray job never stops writing to.
    struct Flood;

    impl io::Read for Flood {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b'y');
            Ok(buf.len())
        }
    }

    /// The other stream: the child's last words, then what `after` says.
    struct LastWords {
        left: usize,
        after: After,
    }

    enum After {
        Eof,
        /// The job holds the pipe open, silent, until the sender is dropped.
        Held(mpsc::Receiver<()>),
    }

    impl io::Read for LastWords {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 {
                if let After::Held(open) = &self.after {
                    _ = open.recv();
                }
                return Ok(0);
            }
            // A drain thread the machine is slow to schedule, so the flood
            // brings many chunks for each of these.
            std::thread::sleep(Duration::from_millis(5));
            let n = buf.len().min(self.left);
            buf[..n].fill(b'x');
            self.left -= n;
            Ok(n)
        }
    }

    /// Read both streams of a child that is gone, with nobody watching the
    /// drains, from a channel the job has already filled. Returns the bytes
    /// read of `quiet`, and how long the reader took to end.
    async fn read_beside_a_flood(quiet: StreamId, after: After) -> (usize, Duration) {
        let flooded = match quiet {
            StreamId::Stdout => StreamId::Stderr,
            StreamId::Stderr => StreamId::Stdout,
        };
        let (tx, rx) = DrainCapacity::Bounded(STREAM_DRAIN_CHUNKS).channel();
        let flood = spawn_drain_thread(Flood, flooded, tx.clone());
        while !rx.is_full() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let last_words = LastWords {
            left: LAST_WORDS,
            after,
        };
        let rest = spawn_drain_thread(last_words, quiet, tx);
        let end = Arc::new(DrainEnd::default());
        end.unwatched.store(true, Ordering::Release);
        let mut reader = OutputReader {
            rx,
            end,
            streams: vec![
                StreamTail::new(flooded, &flood),
                StreamTail::new(quiet, &rest),
            ],
        };

        let read = tokio::spawn(async move {
            let started = Instant::now();
            let mut total = 0;
            while let Some((id, chunk)) = reader.recv().await.expect("no read error") {
                if id == quiet {
                    total += chunk.len();
                }
            }
            (total, started.elapsed())
        });
        tokio::time::timeout(Duration::from_secs(10), read)
            .await
            .expect("the reader follows a stray job for ever")
            .expect("read task")
    }

    /// A job flooding one stream does not use up what the child left in the
    /// other, whichever is which, and the reader still ends: at the other
    /// stream's end, or once that has been silent.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_flood_on_one_stream_does_not_cut_the_other() {
        for quiet in [StreamId::Stderr, StreamId::Stdout] {
            let (read, _) = read_beside_a_flood(quiet, After::Eof).await;
            assert_eq!(read, LAST_WORDS, "the child's last {quiet} is cut");

            let (open, held) = mpsc::channel();
            let (read, took) = read_beside_a_flood(quiet, After::Held(held)).await;
            assert_eq!(read, LAST_WORDS, "the child's last {quiet} is cut");
            assert!(took >= DRAIN_JOIN_BUDGET, "gave up on {quiet} in {took:?}");
            drop(open);
        }
    }

    /// The same with a real child, whose job floods one stream and holds both:
    /// all the child wrote arrives, in both. The consumer starts only once the
    /// wait has returned.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn all_a_child_wrote_arrives_beside_a_flooding_job() {
        // What fits in a pipe, so that the child ends without a reader.
        const LAST: usize = 56 * 1024;
        // The job writes `y` lines, the child zeros.
        for (quiet, script) in [
            (
                StreamId::Stderr,
                format!(
                    "head -c {LAST} /dev/zero; yes & sleep 0.3; head -c {LAST} /dev/zero >&2; exit 0"
                ),
            ),
            (
                StreamId::Stdout,
                format!(
                    "head -c {LAST} /dev/zero >&2; yes >&2 & sleep 0.3; head -c {LAST} /dev/zero; exit 0"
                ),
            ),
        ] {
            let mut handle = spawn(Spec {
                stderr: StdioSpec::Piped,
                ..sh(&script)
            })
            .expect("spawn");
            let pid = handle.pid();
            let mut reader = handle.take_output().expect("both are piped");
            let cancel: Arc<StdCancellationToken> = Arc::new(StdCancellationToken::new());
            let status = handle.spawn_wait(cancel).await.expect("wait task");
            assert!(status.expect("wait").success());

            let read = tokio::spawn(async move {
                let (mut stdout, mut stderr) = (0, 0);
                while let Some((id, chunk)) = reader.recv().await.expect("no read error") {
                    let of_the_child = chunk.iter().filter(|b| **b == 0).count();
                    match id {
                        StreamId::Stdout => stdout += of_the_child,
                        StreamId::Stderr => stderr += of_the_child,
                    }
                }
                (stdout, stderr)
            });
            let read = tokio::time::timeout(Duration::from_secs(10), read).await;
            // The job is still in the group, so its id names nobody else.
            process_supervisor::kill_group(pid);
            let read = read.expect("the reader ends").expect("read task");
            assert_eq!(read, (LAST, LAST), "(stdout, stderr), {quiet} not flooded");
        }
    }
}
