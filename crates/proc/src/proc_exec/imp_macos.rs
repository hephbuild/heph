//! macOS subprocess pipeline: `posix_spawn` ([`posix_macos`]; `std::process` for
//! what that cannot start) + `std::thread` + blocking channels.
//!
//! No tokio types touch the spawn/drain/wait path. The only point where tokio
//! is involved is `block_in_place` at the async boundary, where the calling
//! task parks synchronously on the condvar of a channel. Tokio's cross-thread
//! waker (`mio::Waker` → `EVFILT_USER`) is never used, because it can lose
//! wakes: see the module docs on [`super`].
//!
//! This rules out `spawn_blocking`, and also `yield_now` *after* a
//! `block_in_place`: once the core has been handed off, the task's own wake goes
//! through that waker. A blocking wait that must be interruptible ends on a
//! flag, not on a wake.

use crate::process_supervisor;
use crate::process_watcher::{self, Watcher};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, TryRecvError};
use hcore::hasync::Cancellable;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::OwnedFd;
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

/// Budget for joining drain threads after `exit_rx` has resolved. When a drain
/// `read()` still blocks after this, a surviving descendant almost certainly
/// holds the write end of the pipe (e.g. a daemon that the immediate child
/// double-forked, reparented to pid 1). We then `killpg` the pgid, which needs
/// the spawning driver to set `setsid: true`, and grant a second budget.
///
/// Both backends take the window from [`super::DRAIN_DEADLINE`]. This one can
/// spend it *twice*, once before the `killpg` and once after, so its longest
/// drain after an exit is ~2x that of Linux. [`super::DRAIN_DEADLINE`] says what
/// that difference costs.
const DRAIN_JOIN_BUDGET: Duration = super::DRAIN_DEADLINE;

/// Polling interval while waiting for drain threads' "done" flags after
/// `exit_rx`. Short enough to keep latency low; large enough not to spin.
const DRAIN_JOIN_POLL: Duration = Duration::from_millis(10);

/// How often a reader that waits for output re-checks what [`Handle`] says of
/// the drains ([`DrainEnd`]).
///
/// The tick only decides how quickly the reader notices that no chunk will ever
/// come. A chunk wakes the reader at once, so a live stream does not pay for the
/// tick. The whole loop runs inside a *single* `block_in_place`, so it costs one
/// worker handoff per wait, the same as a `recv()` without a tick.
///
/// The end must be a flag, not a `timeout` around the reader. A future parked in
/// `block_in_place` is never `Pending`, so nothing outside can end it: `timeout`
/// cannot fire, `select!` cannot drop the branch, `abort` has no yield point.
///
/// Do not return `Pending` between ticks either. After `block_in_place` gives
/// the core away, the task usually resumes without one. Its next wake then goes
/// through `push_remote_task` → `notify_parked_remote` → `mio::Waker` →
/// `EVFILT_USER`, the wake that this module must not depend on. A flag that the
/// drain side sets keeps the whole path on the condvar.
const OUTPUT_PARK_TICK: Duration = Duration::from_millis(100);

fn is_multi_thread() -> bool {
    matches!(
        tokio::runtime::Handle::try_current().map(|h| h.runtime_flavor()),
        Ok(tokio::runtime::RuntimeFlavor::MultiThread)
    )
}

/// Synchronously park the calling worker on `f` (multi-thread) or call `f`
/// inline (current-thread). Used for short non-blocking work (closing
/// stdin, joining drain threads). On current-thread, `f` MUST NOT block
/// without a limit: it would stop every other task. Poll a channel with
/// `try_recv` there instead.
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
/// There is no EOF marker per stream. A drain thread owns its clone of the
/// sender and drops it on return, so the channel disconnects exactly when both
/// streams have finished. No consumer needs to see one stream end while the
/// other runs.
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
/// The two callers need different answers:
///
/// - **Streaming** ([`spawn`]) has a consumer that runs while the child runs.
///   A bound makes the child wait for a slow consumer, and limits the parent's
///   heap.
/// - **Batch** ([`output`]) has *no* consumer until the child has been reaped:
///   it collects with `take_queued` afterwards. A bound there is a deadlock. The
///   drain blocks in `send` and stops reading, and the pipe fills. The child
///   then never exits, so the wait never ends and the consumer never starts.
///
/// The channel is from `crossbeam_channel` because `std::sync::mpsc` has two
/// *sender* types, one bounded and one unbounded. Every drain thread would need
/// an enum and its own `send` to carry the choice. Crossbeam parks in the same
/// kernel wait, so it does not use tokio's waker either.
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
/// `crossbeam_channel` receiver. Each `recv()` parks the calling worker via
/// `block_in_place` on the condvar inside the channel, and never goes through
/// tokio's waker.
///
/// The two streams must share one receiver. `recv` blocks the task, so with a
/// reader per stream the first stream polled would hold the task until the child
/// exits. The output of the other stream would stay invisible until then: a
/// compile that writes only to stderr would show nothing until it finished.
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
        // Read the flags before the count. The drain raises the count before it
        // changes a flag, so this count includes every message handed over
        // before that change.
        let handing_over_nothing = self.drain.done.load(Ordering::Acquire)
            || (quiet && !self.drain.sending.load(Ordering::Acquire));
        handing_over_nothing && self.seen >= self.drain.handed.load(Ordering::Acquire)
    }
}

/// What the [`Handle`] side tells the [`OutputReader`] about drains that have
/// not reached EOF. A detached thread keeps its sender, so without this the
/// channel would never disconnect and the reader would never end. See
/// [`OUTPUT_PARK_TICK`].
#[derive(Default)]
struct DrainEnd {
    /// The drains were found blocked in a `read` that nothing will end:
    /// nothing more is coming.
    abandoned: AtomicBool,
    /// The wait is over, so only the reader still looks at the drains. A drain
    /// that was handing over output at the deadline may block in that same
    /// `read` afterwards, and the reader must notice it.
    unwatched: AtomicBool,
}

/// The most a child can have left behind in one stream when it is reaped: a full
/// channel, the chunk the stream's drain holds and a full pipe.
const LEFT_BY_THE_CHILD: usize = STREAM_DRAIN_CHUNKS * CHUNK_SIZE + CHUNK_SIZE + 64 * 1024;

/// One spawned drain thread and the state it publishes.
struct DrainHandle {
    join: JoinHandle<()>,
    state: Arc<DrainState>,
}

/// What a drain thread publishes, for the wait and for the [`OutputReader`].
#[derive(Default)]
struct DrainState {
    /// Set right before the thread returns. Lets [`poll_drains`] wait for the
    /// end under a deadline without `JoinHandle::join`, which has no timeout.
    done: AtomicBool,
    /// True while the thread hands a message to the consumer, false while it
    /// reads the pipe. The two need different treatment. A thread blocked in
    /// `read` waits on a stray descendant, and only `killpg` can help it. A
    /// thread blocked in `send` waits on *our* consumer, which no signal makes
    /// faster. The consumer always releases it in the end, since a dropped
    /// receiver makes the `send` fail.
    sending: AtomicBool,
    /// Messages handed over so far. Raised before `sending` is cleared and
    /// `done` is set, so a thread that sees either change sees this one too.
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

/// Join every drain thread and drop the result. The threads have set `done`, so
/// the join barely blocks. It only frees the OS resources of the threads.
fn join_finished(drains: Vec<DrainHandle>) {
    block_or_inline(|| {
        for d in drains {
            drop(d.join.join());
        }
    });
}

/// Wait for drain threads to reach EOF after the child has exited.
///
/// A drain can be in one of three states at the deadline:
///
/// 1. It has returned within `DRAIN_JOIN_BUDGET`. This is the normal case.
/// 2. It is blocked in `read`, because an orphaned descendant still holds the
///    write end of the pipe. The immediate child double-forked it, so its parent
///    is pid 1. For a child spawned with `setsid` (`own_group`) we call
///    `process_supervisor::kill_group(pid)`, a `killpg` on the group that holds
///    the whole tree. We never signal the pid itself, which the watcher has
///    already reaped. A child in heph's own group has no group of its own to
///    kill, so nothing is sent. The read can still block after that, for example
///    when the fd was dup'd into a process outside the group. We then log, and
///    detach the threads that still run, so that the runtime does not park
///    forever.
/// 3. It is blocked in `send` on a full channel, which only the bounded streaming
///    drain can be. It waits on our own consumer, not on the child, and no signal
///    makes that faster.
///
/// The third state must not be treated as the second. A `killpg` would go to a
/// pid the watcher has already reaped, and macOS reuses pids while heph spawns
/// thousands per build. An abandon would tell the reader to stop while chunks
/// are still queued for it. So both depend on [`DrainHandle::waiting_on_pipe`]
/// only, and a drain that waits on the consumer goes on. It may block in `read`
/// for good after this function has returned, behind the same kind of descendant.
/// The reader then ends by itself ([`DrainEnd::unwatched`]).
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
        // directly. Do not when the drain of the other stream still has output
        // to hand over, which the reader must not miss.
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
    // The JoinHandles of blocked threads are dropped here. The OS threads stay
    // alive until their read() returns. We accept this leak, because a join
    // would park a tokio worker without a limit.
}

/// Name the stream a read error came from. Both streams share one channel, so a
/// bare `io::Error` does not say which pipe failed.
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
    /// Must not be polled on the same task as [`Handle::wait_or_cancel`]: that
    /// deadlocks (see [`Handle`]).
    ///
    /// Cancel-safe: there is no suspension point between taking a message off
    /// the channel and returning it, so a dropped `recv` cannot lose a chunk.
    pub async fn recv(&mut self) -> io::Result<Option<(StreamId, Vec<u8>)>> {
        self.recv_tagged().await.map_err(|(_, e)| e)
    }

    /// [`recv`](Self::recv), with a read error that names the stream it ended.
    /// A caller needs the name when one stream is data and the other is a log.
    /// Cancel-safe in the same way.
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
    /// The whole loop runs in **one** `block_in_place`: the tick re-checks a
    /// flag and does not re-enter the runtime. Do not call
    /// `tokio::task::yield_now` between ticks: [`OUTPUT_PARK_TICK`] says why.
    async fn recv_msg(&mut self) -> Option<DrainMsg> {
        // When this call began to get nothing of the child's, once the wait no
        // longer watches the drains.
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
                        // `recv_timeout` times out only on an *empty* channel,
                        // so an end here cannot drop a message that is already
                        // handed over.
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

    /// Whether to stop although the pipes are still open. Always false while the
    /// wait still watches the drains. After that it is true once each stream has
    /// ended, has brought all that can be the child's, or has been quiet for
    /// [`DRAIN_JOIN_BUDGET`], the window the wait itself gives a drain.
    ///
    /// `quiet` carries the start of that window within one `recv`, so the window
    /// covers no time the consumer spent elsewhere. One clock serves both
    /// streams, because the call ends when either brings output of the child's.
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
/// The write blocks once the child's 64 KiB stdin pipe is full and the child is
/// not reading, and `block_in_place` does not make that `Pending`. So a caller
/// must not drive this on the same task as an [`OutputReader`].
/// `pluginexec::pump_stdin` spawns a task for this reason.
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
/// channel. `process_watcher` reaps the process. Consume it with
/// [`spawn_wait`](Self::spawn_wait) to learn how the process ended.
///
/// # Invariant: never poll a wait on the same task as [`OutputReader::recv`]
///
/// Both park the worker in `block_in_place`, and `wait_or_cancel` does so in
/// a loop that ends only when the child does. A `join!` of the two is therefore
/// a deadlock. The wait holds the task, so nothing reads from the pipes. The
/// child blocks in `write(2)` once they are full, and never exits. Callers must
/// run the wait on its own task, which is what `spawn_wait` does. In a test too,
/// a wait or a canceller must not be `join!`ed onto the task of the reader.
pub struct Handle {
    pid: i32,
    /// Spawned with `setsid`, so `pid` is also the id of a group that holds
    /// only the child and its descendants. A cancel kills that group.
    own_group: bool,
    stdin: Option<StdinPump>,
    output: Option<OutputReader>,
    drains: Vec<DrainHandle>,
    /// Shared with the [`OutputReader`].
    end: Arc<DrainEnd>,
    reaped: bool,
    /// Receiver registered with `process_watcher` at spawn time. The matching
    /// sender lives in the watcher's `pending` map. That registration guarantees
    /// that `waitpid` runs even when the Handle is dropped without a wait (e.g.
    /// the caller returns Err between spawn and wait). Without it, Drop would
    /// SIGKILL the pid but nothing would reap it, which leaves a permanent
    /// zombie.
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
    /// piped. Must be driven on a different task from the wait (see
    /// [`Handle`]).
    pub fn take_output(&mut self) -> Option<OutputReader> {
        self.output.take()
    }

    /// Wait for exit. If `cancel` fires, send SIGINT to the child, and SIGKILL
    /// once the grace window is over. Either way this takes the final exit
    /// status before it returns, so the pid is reaped (no zombies).
    ///
    /// It parks its worker in `block_in_place` for the child's whole lifetime
    /// and never yields. The wait always ends, because the watcher always sends
    /// an exit status. A wait that yielded might never be polled again when the
    /// runtime shuts down, which would leave the child alive or not reaped. The
    /// price is the invariant on [`Handle`]: this must not share a task with an
    /// [`OutputReader`].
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
        // Kill what is left of the group. The child is gone, but a descendant
        // that ignored the SIGINT is not, and a shell starts its `&` jobs with
        // SIGINT ignored. Do it before the drain, which would otherwise wait on
        // any pipe that descendant holds. It comes within a poll of the
        // watcher's reap, which is what makes the id safe to signal (see
        // `kill_group`).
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
        // Dropped without a complete wait: SIGKILL the child. The pid was
        // registered with `process_watcher` at spawn time, so the watcher's
        // NOTE_EXIT handler (or its 1s WNOHANG poll) calls `waitpid` and reaps
        // the zombie. Do NOT block on the exit_rx here: that could deadlock a
        // runtime worker. It is safe to drop it, because the watcher reaps
        // before it sends. Linux's Drop kills the same processes.
        process_supervisor::kill_unreaped(self.pid, self.own_group);
        // Nothing will run `drain_with_deadline` for this child, so a surviving
        // descendant that holds a pipe would leave an `OutputReader` parked for
        // ever. Release it.
        self.end.abandoned.store(true, Ordering::Release);
    }
}

pub(super) fn spawn(spec: Spec) -> io::Result<Handle> {
    spawn_with(spec, DrainCapacity::Bounded(STREAM_DRAIN_CHUNKS))
}

fn spawn_with(spec: Spec, capacity: DrainCapacity) -> io::Result<Handle> {
    let drain = spawn_drain_thread::<File>;
    spawn_drained_by(spec, capacity, process_watcher::start, drain)
}

/// [`spawn_with`], where `watcher` starts the thread that collects programs, and
/// `drain` the one that reads one stream.
fn spawn_drained_by(
    spec: Spec,
    capacity: DrainCapacity,
    watcher: impl FnOnce() -> io::Result<&'static Watcher>,
    drain: impl Fn(File, StreamId, Sender<DrainMsg>) -> io::Result<DrainHandle>,
) -> io::Result<Handle> {
    let watcher = watcher()?;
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

    let track_guard = process_supervisor::register_child(pid);
    // Register with the kqueue watcher *before* returning the Handle. This
    // guarantees that `waitpid` runs on this pid even if the caller drops the
    // Handle without a wait (e.g. an error path between spawn and wait in
    // pluginexec). Without it, Drop would SIGKILL the pid but nothing would reap
    // it, which leaves a permanent zombie under the main heph process.
    let exit_rx = watcher.register(pid);
    let end = Arc::new(DrainEnd::default());
    let mut handle = Handle {
        pid,
        own_group,
        stdin: stdin_pump,
        output: None,
        drains: Vec::with_capacity(2),
        end: Arc::clone(&end),
        reaped: false,
        exit_rx: Some(exit_rx),
        _track_guard: track_guard,
    };

    // One channel, one clone of the sender per drain thread. The original is
    // dropped below so the receiver disconnects exactly when the *last*
    // stream finishes. That disconnect is the merged reader's EOF.
    let (tx, rx) = capacity.channel();
    let mut streams = Vec::with_capacity(2);
    let pipes = [
        (StreamId::Stdout, child.stdout.take().map(OwnedFd::from)),
        (StreamId::Stderr, child.stderr.take().map(OwnedFd::from)),
    ];
    for (id, pipe) in pipes {
        let Some(pipe) = pipe else { continue };
        // The child already runs. A failure here, for example at the limit of
        // threads, drops `handle`, and that kills the child.
        let drain = drain(pipe.into(), id, tx.clone())?;
        streams.push(StreamTail::new(id, &drain));
        handle.drains.push(drain);
    }
    drop(tx);
    handle.output = (!streams.is_empty()).then_some(OutputReader { rx, end, streams });
    Ok(handle)
}

pub(super) async fn output(
    spec: Spec,
    cancel: &(dyn Cancellable + Send + Sync),
) -> io::Result<Output> {
    // Unbounded on purpose. Nothing consumes the channel until the wait below
    // returns, so a bound here would stop the drains, fill the pipes and block
    // the child for ever (see `DrainCapacity`).
    let mut handle = spawn_with(spec, DrainCapacity::Unbounded)?;
    let queued = handle.take_output();

    // Nothing collects the output while the child runs. The drain threads read
    // the pipes, so a full 64 KiB pipe never blocks the child, and they queue
    // the chunks in their unbounded channel. `wait_or_cancel` bounds the join on
    // those threads via `drain_with_deadline`. When it returns, either every
    // chunk is queued or the drain has been abandoned.
    //
    // Do not add a thread that collects from the channel until EOF. An abandoned
    // drain thread still holds its sender, so that `rx.recv()` would not return.
    // A join on it would park a tokio worker for the whole lifetime of the
    // descendant. The price is memory: the chunks stay in the channel as
    // separate 8 KiB `Vec`s until the child exits, so the peak is ~2x the
    // payload while `take_queued` copies them out.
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
/// `Disconnected` and returns both streams complete. An abandoned drain keeps
/// its sender, because a descendant that outlived the child still holds the
/// write end of the pipe. This then stops at `Empty` and returns what the child
/// itself wrote, and does not wait for the output of the descendant. The
/// receiver is dropped here, so the blocked thread ends as soon as its `read`
/// returns: its next `send` fails.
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
) -> io::Result<DrainHandle> {
    let state = Arc::new(DrainState::default());
    let state_for_thread = Arc::clone(&state);
    let jh = std::thread::Builder::new()
        .name("heph-proc-drain".into())
        .spawn(move || {
            let mut buf = vec![0u8; CHUNK_SIZE];
            // The loop has a single exit point, so `done` is set after an EOF, a
            // send error and a read error alike. The bounded join in
            // `drain_with_deadline` relies on this flag.
            loop {
                let n = match src.read(&mut buf) {
                    Ok(0) => break, // EOF: drop tx → receiver sees Disconnected
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => {
                        // Through `hand_over`, like the chunk path below. On a
                        // full bounded channel it blocks on *our* consumer, not
                        // on the child. `waiting_on_pipe` must not take that for
                        // a stray descendant that still holds the write end:
                        // the result would be a `killpg` on a pid the watcher
                        // may have reaped and macOS may have reused.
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
                // `STREAM_DRAIN_CHUNKS` behind. The thread then stops reading,
                // the pipe fills, and the child waits in `write(2)`, which is
                // intended. `hand_over` publishes this state, so that
                // `drain_with_deadline` can tell it from a `read` that will
                // never return (see `DrainState::sending`).
                if !state_for_thread.hand_over(&tx, DrainMsg::Chunk(id, slice)) {
                    break; // receiver dropped: stop reading
                }
            }
            state_for_thread.done.store(true, Ordering::Release);
        })
        .map_err(|e| {
            let what = format!("starting the thread that reads the process's {id}: {e}");
            io::Error::new(e.kind(), what)
        })?;
    Ok(DrainHandle { join: jh, state })
}

#[cfg(test)]
mod tests {
    use super::super::StdioSpec;
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use std::ffi::OsString;
    use std::io::Read as _;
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

    /// At the limit of threads the program runs before heph learns that nobody
    /// will read its output. It must not be left running, and heph must not end.
    #[test]
    fn a_program_whose_output_nobody_can_read_is_ended() {
        let pid = std::cell::Cell::new(0);
        let drain = |mut pipe: File, id, tx| {
            if id == StreamId::Stderr {
                return Err(io::Error::from_raw_os_error(libc::EAGAIN));
            }
            let mut line = [0; 16];
            let n = pipe.read(&mut line)?;
            let line = String::from_utf8_lossy(line.get(..n).expect("read"));
            pid.set(line.trim().parse().expect("a pid"));
            spawn_drain_thread(pipe, id, tx)
        };
        let spec = Spec {
            stderr: StdioSpec::Piped,
            ..sh("echo $$; sleep 60")
        };
        let watcher = process_watcher::start;
        let started = spawn_drained_by(spec, DrainCapacity::Unbounded, watcher, drain);
        let error = started.err().expect("no thread for stderr");
        assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));

        let started = Instant::now();
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(pid.get(), 0) } == 0 {
            assert!(started.elapsed() < Duration::from_secs(10), "it still runs");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Without the watcher nobody can collect the program, so none may run.
    #[test]
    fn no_program_is_started_when_the_watcher_cannot_start() {
        let (mut output, stdout) = io::pipe().expect("pipe");
        let spec = Spec {
            stdout: StdioSpec::Fd(stdout.into()),
            ..sh("echo it ran")
        };
        let refused = || Err(io::Error::from_raw_os_error(libc::EAGAIN));
        let drain = spawn_drain_thread::<File>;
        let started = spawn_drained_by(spec, DrainCapacity::Unbounded, refused, drain);
        let error = started.err().expect("no watcher");
        assert_eq!(error.raw_os_error(), Some(libc::EAGAIN));

        // Ends when nobody holds the other side any more, a program included.
        let mut said = String::new();
        output.read_to_string(&mut said).expect("read");
        assert_eq!(said, "");
    }

    /// Run `script`, which leaves a job behind that holds its stdout. Read its
    /// output only once the wait has returned, as a consumer does that is behind
    /// at the drain's deadline. Returns the bytes read up to the reader's EOF, or
    /// `None` if there was no EOF within ten seconds.
    ///
    /// The channel holds one chunk, so any three chunks leave the drain blocked
    /// in a hand-over, whatever the machine's load.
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
        // The job is still in the group, so its id names no other group. Without
        // this kill, a reader that never ends would block the runtime's
        // shutdown.
        process_supervisor::kill_group(pid);
        total.ok().map(|joined| joined.expect("read task"))
    }

    /// A drain blocked on its consumer at the deadline is not stuck, so the
    /// wait leaves it. It then blocks on a pipe that a background job holds open.
    /// The wait has returned and cannot report that, so the reader must end by
    /// itself.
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

    /// The most a child can leave behind once the channel is full: the chunk the
    /// drain holds and a full pipe.
    const LAST_WORDS: usize = CHUNK_SIZE + 64 * 1024;

    /// The stream the stray job never stops writing to.
    struct Flood;

    impl io::Read for Flood {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            buf.fill(b'y');
            Ok(buf.len())
        }
    }

    /// The other stream: the last output of the child, then what `after` says.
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
            // Act like a drain thread that the machine is slow to schedule, so
            // that the flood brings many chunks for each of these.
            std::thread::sleep(Duration::from_millis(5));
            let n = buf.len().min(self.left);
            buf[..n].fill(b'x');
            self.left -= n;
            Ok(n)
        }
    }

    /// Read both streams of a child that is gone, after the wait has ended, from
    /// a channel the job has already filled. Returns the bytes read of `quiet`,
    /// and how long the reader took to end.
    async fn read_beside_a_flood(quiet: StreamId, after: After) -> (usize, Duration) {
        let flooded = match quiet {
            StreamId::Stdout => StreamId::Stderr,
            StreamId::Stderr => StreamId::Stdout,
        };
        let (tx, rx) = DrainCapacity::Bounded(STREAM_DRAIN_CHUNKS).channel();
        let flood = spawn_drain_thread(Flood, flooded, tx.clone()).expect("a thread");
        while !rx.is_full() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        let last_words = LastWords {
            left: LAST_WORDS,
            after,
        };
        let rest = spawn_drain_thread(last_words, quiet, tx).expect("a thread");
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

    /// A job that floods one stream does not use up what the child left in the
    /// other, whichever stream it is. The reader still ends: when the other
    /// stream ends, or once that stream has been silent for long enough.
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

    /// The same with a real child, whose job floods one stream and holds both.
    /// Everything the child wrote arrives, in both streams. The consumer starts
    /// only once the wait has returned.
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
            // The job is still in the group, so its id names no other group.
            process_supervisor::kill_group(pid);
            let read = read.expect("the reader ends").expect("read task");
            assert_eq!(read, (LAST, LAST), "(stdout, stderr), {quiet} not flooded");
        }
    }
}
