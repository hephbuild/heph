//! Fire-and-forget background cleanup on dedicated OS threads.
//!
//! Posting to a queue is a non-blocking `crossbeam_channel::send`. Long-lived
//! worker threads drain that queue and run each job inline. No tokio worker is
//! parked for the cleanup, and no job depends on a tokio waker. On macOS, wakes
//! that cross threads were seen to get lost under load
//! (`docs/RCA_MACOS_WAKER.md`). An isolated test did not reproduce that
//! (`docs/CONCURRENCY_MEASUREMENTS.md`). The dedicated threads are needed
//! anyway: jobs that nobody awaits, but that process exit counts through
//! `bg_pending`, need a long-lived owner.
//!
//! Each job is an opaque `FnOnce`, so the layer that built the sandbox also
//! decides how to tear it down. The FUSE bridge removes its upper-side dir
//! directly, bypassing the live mount. The OS bridge removes the plain sandbox
//! dir. The cleaner does not branch.
//!
//! ## Two lanes, one job class each
//!
//! There are two classes of background job, and they must not share a queue:
//!
//! * [`Lane::Reclaim`] frees disk space, with one job per executed target. For
//!   a finished Go sandbox the job is a `remove_dir_all` of 5k–50k inodes.
//!   Without this lane a build can fill the disk.
//! * [`Lane::Bookkeeping`] is cache housekeeping. Its one job is the batched
//!   `cache.history` trim that the drop of `RequestStateData` submits. The trim
//!   spends most of its time in sqlite round-trips and frees little per target.
//!
//! The trim is submitted when the request state drops. At that moment the
//! reclaim backlog is deepest, because the sandboxes the run finished with can
//! still be queued for removal. On a shared FIFO queue the trim would run after
//! all of them. Process exit waits for `bg_pending`, which both lanes feed, so
//! it would take the sum of the two costs. With separate threads it takes the
//! larger one, and a stalled sqlite round-trip delays only bookkeeping.
//!
//! The split also protects removals from a future bookkeeping job that runs
//! once per target, in the middle of a run. On a shared queue such a job would
//! put every removal behind a sqlite wait, just when execution peaks.
//!
//! The lanes do not use `hcore::blocking`. That pool is sized for *bounded*
//! jobs and already carries the cache writes (tar/gzip/borsh), so queued sqlite
//! waits would compete with those writes. Neither lane may move onto a tokio
//! runtime, because of the lost wakes described above.
//!
//! ## Ordering
//!
//! Callers must call `enqueue` only *after* every read of the sandbox is
//! complete. The bookkeeping lane runs its jobs in FIFO order on its one thread.
//! The reclaim lane drains one queue with up to four threads
//! (`MAX_RECLAIM_WORKERS`), so its jobs run concurrently and in **no** order
//! relative to each other. [`generation`] claims order the sandbox removals, not
//! the queue position. There is no ordering guarantee *between* lanes either.
//!
//! The claims cover the plain sandbox directory, which is all that
//! [`generation::remove_stale`] knows about. The upper side of a FUSE run
//! (`<fuse.upper>/<rel>`) is a separate tree. [`SandboxTeardown::reclaim`]
//! removes it for a failed run that is not kept. Known gap: nothing removes the
//! upper dir of a superseded or cancelled run, or of a failed run kept by
//! `--keep-failed-sandboxes`. Such a dir outlives the slot its run released, so
//! it is also outside the bound of the `sandbox` pool described below. Running
//! the reclaim lane in FIFO order would not close the gap.
//!
//! Both lanes decrement the same per-request `bg_pending` counter, so the
//! shutdown path that blocks on it drains both.
//!
//! ## The reclaim backlog is bounded
//!
//! The queue itself is unbounded, and posting never blocks. What bounds the
//! backlog is the `sandbox` resource pool (`resource_pool`'s module docs):
//!
//! * The execute of a managed driver is admitted with one slot of that pool
//!   beside its cpu, before its sandbox exists.
//! * The slot is split off the grant and moves with the sandbox's
//!   [`SandboxTeardown`] into the removal job. It is released when the removal
//!   returns.
//! * So the live sandboxes, plus those queued for removal or being removed,
//!   number at most the pool's capacity. When removal falls behind, new runs
//!   wait in admission instead of filling the disk.
//! * A credential producer takes a slot too. Its consumer acquires credentials
//!   before its own admission, so no run waits for a slot while it holds one.
//! * The sandbox of a failed run is inside the bound: its slot moves into the
//!   reclaim that is queued once the failure slot is filled.
//!
//! Outside the bound are invocation sandboxes and the failed sandboxes kept by
//! `--keep-failed-sandboxes` (one per failed addr).
use crossbeam_channel::{Sender, unbounded};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::{io, thread};

/// `remove_dir_all` that recovers from `PermissionDenied`. The Go module
/// cache (and other read-only tooling) leaves `0555` directories behind;
/// the kernel refuses to unlink their children until the dir is writable.
/// On the first permission failure it recursively runs `chmod 0777` on every
/// directory under `dir` and retries the removal once.
///
/// Borrowed from the Go toolchain's `modfetch.MakeDirsReadWrite`
/// (`src/cmd/go/internal/modfetch/fetch.go` at golang/go@3c72dd513c30).
// It lives in `heph-core` so that the driver-support crate can share it.
pub use hcore::fsutil::remove_dir_all;

/// One cleanup unit. Returning an `io::Result` lets the cleaner thread
/// emit a uniform log line on failure (filtering out `NotFound`, which
/// is common when retries collide).
pub type SandboxCleanupJob = Box<dyn FnOnce() -> io::Result<()> + Send + 'static>;

/// Per-request count of cleanup jobs that are queued or running. It lives in the
/// request state (see `RequestStateData::bg_pending`). Each job carries it, so
/// the global cleaner threads decrement the right request's counter once the job
/// has run. The shutdown path keeps the TUI open and the process alive until the
/// count reaches zero, so the process never exits during a removal. The last
/// decrement wakes that wait, so it does not poll (see [`hcore::pending`]).
pub use hcore::pending::PendingCounter;

/// Queue entry: a failure `label`, the job, and the request counter to
/// decrement when it completes.
type Job = (String, SandboxCleanupJob, PendingCounter);

/// Which queue, and so which worker threads, a job runs on.
///
/// The two classes have very different costs, and one must never queue behind
/// the other; see the module docs for why. Every job names its lane explicitly
/// so a third class cannot be added by accident.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lane {
    /// Disk reclamation: `remove_dir_all` of a finished sandbox. A delay here
    /// raises the build's peak disk use and the wait at the end of the build.
    Reclaim,
    /// Cache bookkeeping: the GC trim after cache writes. It blocks on sqlite
    /// and frees little. A delay costs little, so it never shares a queue with
    /// `Reclaim`.
    Bookkeeping,
}

/// Generations per sandbox path. They keep a removal job of an older execute
/// away from the execute that owns the path now.
///
/// The hazard: a sandbox removal is detached the moment it is queued. The stale
/// removal before a run is on `hcore::blocking`'s pool, and its awaiter can be
/// cancelled, which is routine because an abandoned execute is cancelled. The
/// cleanup after a run is on a cleaner thread, and nobody awaits it. A later
/// execute of the same target recreates the directory that such a late job is
/// about to delete. A `remove_dir_all` on a live sandbox silently deletes
/// freshly written outputs.
///
/// The scheme: **claim at queue time, check at walk time.** Every destructive
/// job carries the generation its execute [`claim`]ed. When the job runs, it
/// reads the path's current generation and declines if that has changed. This
/// holds in *every* queue order, pool order and lock order. The claim happens
/// synchronously in the execute itself, before a successor can exist, and the
/// check happens under the gate at the last moment:
///
/// * A stale job that starts after the successor's claim sees `current !=
///   claimed` and declines. Declining is always safe: the successor's own
///   [`remove_stale`] has already removed the same tree, or is about to.
/// * A job that passed its check walks under the `walk` lock, so the
///   successor's own [`remove_stale`] queues behind it. Everything that walk
///   touches is older than the successor's sandbox, because the successor
///   creates its sandbox only after its awaited [`remove_stale`] returns.
/// * A cancelled execute with no successor keeps the current claim, so its own
///   queued jobs still run and remove its tree.
///
/// Each path needs two separate locks. [`claim`] takes only the `generation`
/// mutex, for an increment. That takes microseconds even during a walk, so it is
/// safe to call inline on a tokio worker at queue time. A walk holds the `walk`
/// mutex for its whole duration and takes `generation` only for the staleness
/// check. Walks run on dedicated OS threads (the blocking pool, the reclaim
/// lane's workers), never on tokio workers. Two reclaim workers with jobs for
/// one path take turns on its `walk` lock. The lock order is `walk` then
/// `generation`, and nothing takes them in the other order.
///
/// The per-addr execute lock (`ResultLock::lock_execute`) serializes the
/// executes of one addr, within a process and across processes. So the
/// generation cannot advance under a *live* run, only past a cancelled or
/// completed one.
///
/// Not covered: a late job from *another process*. The flock serializes the
/// executes but not their detached jobs, and this registry is local to the
/// process. Queued jobs die with the process that queued them, which bounds the
/// exposure. Every detached removal shares it: a passing run's bridge job, a
/// cancelled run's drop reclaim, and a failed run's reclaim (queued once its
/// failure slot is filled, and free to run after the execute lock is released).
pub mod generation {
    use std::collections::HashMap;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

    /// One path's gate. `walk` serializes destructive walks; `generation` is
    /// the claim counter, held only for increments and comparisons so
    /// [`claim`](super::generation::claim) never blocks behind a walk.
    #[derive(Default)]
    struct PathGate {
        walk: Mutex<()>,
        generation: Mutex<u64>,
    }

    /// The registry lock is held only to fetch or insert the per-path gate,
    /// never across a walk, so unrelated sandboxes do not serialize each other.
    ///
    /// Never pruned, on purpose. It holds one entry of about a hundred bytes per
    /// distinct sandbox path (roughly, per executed target addr) for the life of
    /// the process. Pruning would need proof that no queued job still references
    /// the path, and this module exists to avoid that bookkeeping.
    static GATES: OnceLock<Mutex<HashMap<PathBuf, Arc<PathGate>>>> = OnceLock::new();

    fn gate_for(dir: &Path) -> Arc<PathGate> {
        let mut gates = GATES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        Arc::clone(gates.entry(dir.to_path_buf()).or_default())
    }

    /// A panicking job poisons only its own path's locks; both protect plain
    /// values that are always consistent.
    fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
        m.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Claim `dir` for a new execute. Advances the generation and returns it;
    /// every removal job this execute queues carries the returned value. It does
    /// no filesystem work and takes no walk lock, so it is safe to call inline
    /// on the async path at queue time. That puts the claim *before* any
    /// successor can exist.
    pub fn claim(dir: &Path) -> u64 {
        let gate = gate_for(dir);
        let mut generation = lock(&gate.generation);
        *generation += 1;
        *generation
    }

    /// Run `f` under `dir`'s walk lock, only if the path still belongs to the
    /// execute that claimed `claimed`; a superseded job declines with `Ok(())`.
    /// It blocks: call it from a dedicated OS thread, never a runtime worker.
    pub(crate) fn run_if_current(
        dir: &Path,
        claimed: u64,
        what: &str,
        f: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let gate = gate_for(dir);
        let _walk = lock(&gate.walk);
        let current = *lock(&gate.generation);
        if current != claimed {
            tracing::debug!(
                dir = %dir.display(),
                claimed,
                current,
                "skipping {what} superseded by a newer execute",
            );
            return Ok(());
        }
        f()
    }

    /// Remove the tree at `dir`, with the claim its execute took at queue time.
    /// The removal before a run calls it on the blocking pool; a reclaim calls it
    /// on the reclaim lane. Declines if a successor has claimed the path: a
    /// queued job whose awaiter was cancelled must never delete the successor's
    /// live sandbox.
    pub fn remove_stale(dir: &Path, claimed: u64) -> io::Result<()> {
        run_if_current(
            dir,
            claimed,
            "stale sandbox removal",
            || match super::remove_dir_all(dir) {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
                Err(err) => Err(err),
            },
        )
    }

    /// Wrap a bridge-owned cleanup job so it runs only if `dir` still belongs
    /// to the execute that claimed `claimed`.
    pub fn guarded(
        dir: PathBuf,
        claimed: u64,
        job: super::SandboxCleanupJob,
    ) -> super::SandboxCleanupJob {
        Box::new(move || run_if_current(&dir, claimed, "sandbox cleanup", job))
    }

    #[cfg(test)]
    pub(super) fn current_generation(dir: &Path) -> u64 {
        *lock(&gate_for(dir).generation)
    }
}

/// Owns a claimed sandbox's teardown from claim to resolution, so that
/// **every** exit makes exactly one teardown decision.
///
/// It is armed in `Engine::execute` the moment the path is
/// [`generation::claim`]ed, and carried back to `execute_and_cache_inner`. The
/// exits are:
///
/// * [`complete`](Self::complete): **success** (the run and its cache write
///   finished, or the cache write failed with an error value). The cleanup job
///   of the bridge is enqueued, guarded by this run's generation. The bridge
///   job knows the real layout (plain dir or FUSE upper side).
/// * [`defer_for_failure`](Self::defer_for_failure), then
///   [`reclaim`](Self::reclaim): **the target failed** (an `Err` is
///   propagating out of the execute). This is the default for a failure.
///   Nothing is queued while the failure arm reads the sandbox: the tars of
///   the `in_place` write-back, and the failure slot's copy of the log and
///   unpack of `failure_out`. Then the generation-checked reclaim is enqueued,
///   which also removes the FUSE upper-side directory when the run wrote
///   there. The failure box renders the log tail from the slot's copy, never
///   from the sandbox, so the reclaim cannot race it. A material target (its
///   sandbox holds presented credentials) takes `reclaim` too, whatever the
///   flag says, and stays armed until then.
/// * [`leave_for_diagnostics`](Self::leave_for_diagnostics): **the target
///   failed under `--keep-failed-sandboxes`**. The sandbox stays on disk,
///   untouched, so the user can inspect it. The next execute's
///   [`generation::remove_stale`] removes it. At most one tree per failed addr.
/// * `Drop` without any of these: **cancellation or abandonment only** (the
///   future was dropped or unwound without resolving). A generation-checked
///   [`generation::remove_stale`] is enqueued. It declines if a successor
///   already claimed the path; otherwise it removes this run's half-written
///   tree. Without this, every cancelled execute leaves its sandbox tree
///   behind, and a fail-fast run can cancel thousands. Nothing else collects
///   them: `gc` has no sandbox sweep.
///
/// The drop path enqueues the reclaim and not the bridge job, on purpose. The
/// bridge job needs the slot guards deregistered first, and only the completion
/// path guarantees that. The reclaim touches only the logical directory, exactly
/// as the next execute's `remove_stale` would.
///
/// It also carries the run's `sandbox` pool slot, when it took one
/// ([`with_sandbox_slot`](Self::with_sandbox_slot)). A path that queues a
/// removal moves the slot into that job, which releases it once the removal
/// returns. A path that queues none releases the slot at once:
/// `leave_for_diagnostics`, a `complete` with no bridge job, and a drop after
/// `defer_for_failure` (a cancellation during the fill, or a run abandoned after
/// its timeout).
pub struct SandboxTeardown {
    dir: PathBuf,
    /// The claim on `dir`, `None` for a run that claimed none
    /// ([`unclaimed`](Self::unclaimed)).
    generation: Option<u64>,
    pending: PendingCounter,
    /// The bridge-owned cleanup closure, handed over once the run responded.
    job: Option<SandboxCleanupJob>,
    /// This sandbox's slot in the engine's `sandbox` pool, split off the
    /// run's admission grant.
    slot: Option<crate::engine::resource_pool::Reservation>,
    /// The request's count of removals still holding a `sandbox` slot
    /// (`RequestStateData::sandbox_removals`). The removal that carries `slot`
    /// counts in it.
    removals: Option<PendingCounter>,
    /// What each removal this teardown queues waits for first. A test uses it
    /// to simulate a slow disk. Nothing outside tests.
    hold: RemovalHold,
    armed: bool,
}

/// Hand-written because the bridge's cleanup closure is not `Debug`. It reports
/// only whether the closure is present.
impl std::fmt::Debug for SandboxTeardown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxTeardown")
            .field("dir", &self.dir)
            .field("generation", &self.generation)
            .field("armed", &self.armed)
            .field("job", &self.job.is_some())
            .field("slot", &self.slot.is_some())
            .finish()
    }
}

/// Wrap `job` so that it releases `slot` once it has run, whether it removed,
/// declined (a successor owns the path), failed or panicked. A job dropped
/// before it runs (a closed lane) releases the slot too. Without a slot, `job`
/// is returned as it is.
///
/// The removal counts in [`ResourcePool::removals_pending`] from this call until
/// the slot is released, and in `removals`, the request's own count, when given.
///
/// The release runs on the reclaim lane's OS thread. `Reservation`'s drop needs
/// no runtime and wakes a queued tokio waiter (`resource_pool`'s module docs).
///
/// [`ResourcePool::removals_pending`]: crate::engine::resource_pool::ResourcePool::removals_pending
fn releasing(
    job: SandboxCleanupJob,
    slot: Option<crate::engine::resource_pool::Reservation>,
    hold: RemovalHold,
    removals: Option<PendingCounter>,
) -> SandboxCleanupJob {
    let Some(slot) = slot else {
        return job;
    };
    let slot = CountedRemoval::new(slot.into_removal(), removals);
    Box::new(move || {
        // Dropped on every way out of this closure, an unwind included, and
        // with the closure when it never runs.
        let _slot = slot;
        hold.wait();
        job()
    })
}

/// A pending removal's slot and its request's count of them. The slot is
/// released before the count drops, so whoever sees the count reach zero
/// samples a pool that already has every one of the request's slots back.
#[derive(Debug)]
struct CountedRemoval {
    slot: Option<crate::engine::resource_pool::PendingRemoval>,
    removals: Option<PendingCounter>,
}

impl CountedRemoval {
    fn new(
        slot: crate::engine::resource_pool::PendingRemoval,
        removals: Option<PendingCounter>,
    ) -> Self {
        if let Some(n) = &removals {
            n.fetch_add(1, Ordering::AcqRel);
        }
        Self {
            slot: Some(slot),
            removals,
        }
    }
}

impl Drop for CountedRemoval {
    fn drop(&mut self) {
        drop(self.slot.take());
        if let Some(n) = &self.removals {
            n.fetch_sub(1, Ordering::AcqRel);
        }
    }
}

/// What a removal holding a `sandbox` slot waits for before it runs. A test
/// simulates a slow disk with a fixed delay
/// ([`Engine::set_sandbox_removal_delay`]), or holds removals until it opens a
/// [`RemovalGate`]. Empty, and a no-op, outside tests.
///
/// [`Engine::set_sandbox_removal_delay`]: crate::engine::Engine::set_sandbox_removal_delay
#[derive(Debug, Clone, Default)]
pub(crate) struct RemovalHold {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) delay: std::time::Duration,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) gate: Option<Arc<GateState>>,
}

impl RemovalHold {
    /// Sleep the delay, then wait for the gate to be open. Runs on a reclaim
    /// lane thread, or on the blocking thread of an invocation's teardown.
    pub(crate) fn wait(&self) {
        #[cfg(any(test, feature = "test-support"))]
        {
            if !self.delay.is_zero() {
                thread::sleep(self.delay);
            }
            if let Some(gate) = &self.gate {
                let mut open = gate.open.lock();
                while !*open {
                    gate.changed.wait(&mut open);
                }
            }
        }
    }
}

/// A [`RemovalGate`]'s shared state: whether it is open, and the condition
/// the held removals wait on.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug, Default)]
pub(crate) struct GateState {
    open: parking_lot::Mutex<bool>,
    changed: parking_lot::Condvar,
}

/// Holds every sandbox removal that releases a `sandbox` slot until the test
/// opens it ([`Engine::set_sandbox_removal_gate`]). A slot then stays pending
/// removal for exactly as long as the test needs, which no fixed delay can
/// guarantee. Dropping the gate opens it, so a test that fails with it closed
/// does not leave reclaim lane threads parked forever.
///
/// [`Engine::set_sandbox_removal_gate`]: crate::engine::Engine::set_sandbox_removal_gate
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct RemovalGate {
    state: Arc<GateState>,
}

#[cfg(any(test, feature = "test-support"))]
impl RemovalGate {
    /// A gate that holds removals until [`open`](Self::open).
    pub fn closed() -> Self {
        Self {
            state: Arc::default(),
        }
    }

    /// Let every held and later removal run.
    pub fn open(&self) {
        *self.state.open.lock() = true;
        self.state.changed.notify_all();
    }

    /// Hold every removal that has not passed the gate yet, again.
    pub fn close(&self) {
        *self.state.open.lock() = false;
    }

    pub(crate) fn state(&self) -> Arc<GateState> {
        Arc::clone(&self.state)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for RemovalGate {
    fn drop(&mut self) {
        self.open();
    }
}

impl SandboxTeardown {
    /// Take ownership of tearing down `dir`, which the caller has just
    /// [`generation::claim`]ed as `generation`.
    pub fn arm(dir: PathBuf, generation: u64, pending: PendingCounter) -> Self {
        Self {
            dir,
            generation: Some(generation),
            pending,
            job: None,
            slot: None,
            removals: None,
            hold: RemovalHold::default(),
            armed: true,
        }
    }

    /// The teardown of a run that makes no sandbox and holds no lock another
    /// process sees: `dir` may be another process's live sandbox of the same
    /// address, so nothing here ever removes it.
    pub fn unclaimed(dir: PathBuf, pending: PendingCounter) -> Self {
        let mut teardown = Self::arm(dir, 0, pending);
        teardown.generation = None;
        teardown.armed = false;
        teardown
    }

    /// Hand this teardown the run's `sandbox` pool slot, released when the
    /// sandbox's removal returns (or at once, when nothing will remove it).
    /// `removals` is the request's count of removals still holding a slot:
    /// the removal that carries this one counts in it until it releases.
    #[must_use = "dropping the teardown queues its reclaim at once"]
    pub fn with_sandbox_slot(
        mut self,
        slot: Option<crate::engine::resource_pool::Reservation>,
        removals: PendingCounter,
    ) -> Self {
        self.slot = slot;
        self.removals = Some(removals);
        self
    }

    /// Make each removal this teardown queues wait for `hold` first, so a
    /// test can simulate a slow disk.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn with_removal_hold(mut self, hold: RemovalHold) -> Self {
        self.hold = hold;
        self
    }

    /// The claimed sandbox directory.
    pub fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    /// The generation this run [`generation::claim`]ed the directory at.
    pub fn generation(&self) -> Option<u64> {
        self.generation
    }

    /// Hand over the bridge's cleanup closure once the run has responded.
    pub fn set_job(&mut self, job: Option<SandboxCleanupJob>) {
        self.job = job;
    }

    /// The run completed (with a success or an error value): enqueue the
    /// bridge cleanup, guarded by the generation. Call it only after every
    /// reader of the sandbox is done; `cache_locally` is one of them.
    ///
    /// The sandbox slot moves into the job. With no job (a driver that hands
    /// over no cleanup) nothing is queued, and the slot is released here.
    pub fn complete(mut self, label: String) {
        self.armed = false;
        let slot = self.slot.take();
        if let Some(job) = self.job.take() {
            enqueue(
                Lane::Reclaim,
                label,
                releasing(
                    match self.generation {
                        Some(claimed) => generation::guarded(self.dir.clone(), claimed, job),
                        None => job,
                    },
                    slot,
                    std::mem::take(&mut self.hold),
                    self.removals.take(),
                ),
                Arc::clone(&self.pending),
            );
        }
    }

    /// The target failed and `--keep-failed-sandboxes` asked for its sandbox:
    /// leave it on disk so the user can inspect it. Neither the bridge job nor a
    /// reclaim is enqueued, and the tree survives until this target's next run
    /// removes it. `Drop` must never do this: a cancelled run would leave its
    /// tree behind.
    ///
    /// The sandbox slot is released here. A kept sandbox cannot hold it, because
    /// nothing removes the tree until the addr runs again. Kept sandboxes have
    /// their own bound: one tree per failed addr.
    pub fn leave_for_diagnostics(mut self) {
        self.armed = false;
        self.job = None;
        self.slot = None;
    }

    /// The target failed, and its sandbox is removed once the failure arm is
    /// done reading it (the `in_place` write-back, the failure slot's fill). The
    /// caller [`reclaim`](Self::reclaim)s it then. This is the default for a
    /// failed run; `--keep-failed-sandboxes` takes
    /// [`leave_for_diagnostics`](Self::leave_for_diagnostics) instead.
    ///
    /// Until that reclaim nothing is queued, and the drop reclaim is disarmed.
    /// The fill unpacks files out of the sandbox on a blocking thread that a
    /// cancellation does not stop, so a cancellation must not queue a removal
    /// under it. Such a drop releases the slot at once and leaves the tree to
    /// the `remove_stale` of this addr's next run. A run abandoned after its
    /// timeout is dropped this way on purpose: its process may still be writing
    /// to the tree.
    #[must_use = "dropping a deferred teardown leaves the sandbox on disk; call reclaim()"]
    pub fn defer_for_failure(mut self) -> Self {
        self.armed = false;
        self.job = None;
        self
    }

    /// The target failed and its sandbox must not outlive the failure: enqueue
    /// the generation-checked removal now. This is the default for a failure
    /// ([`defer_for_failure`](Self::defer_for_failure)), and always happens when
    /// the target's outputs are credential material. The sandbox slot moves into
    /// the job, which releases it once the removal returns. Call it once nothing
    /// reads the sandbox any more, after the failure slot's fill.
    ///
    /// Do not use [`complete`](Self::complete) here: a failed run hands over no
    /// bridge job, so `complete` would enqueue nothing and leave the presented
    /// credentials on disk.
    ///
    /// `fuse_upper` is the sandbox's FUSE upper-side directory, when the run
    /// went through the mount. The run's writes, presented credentials included,
    /// are there and not in `dir`. It is removed directly, bypassing the mount,
    /// as the FUSE bridge's own cleanup job does for a passing run. The same
    /// generation check as for `dir` covers it, because a successor of this addr
    /// reuses the same upper path.
    pub fn reclaim(mut self, fuse_upper: Option<PathBuf>) {
        self.armed = false;
        self.job = None;
        let (Some(upper), Some(claimed)) = (fuse_upper, self.generation) else {
            self.enqueue_reclaim();
            return;
        };
        let dir = self.dir.clone();
        let remove = |p: &std::path::Path| match remove_dir_all(p) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            other => other,
        };
        let job: SandboxCleanupJob = Box::new(move || {
            // Try both removals; the job returns the first error.
            let upper = remove(&upper);
            let plain = remove(&dir);
            upper.and(plain)
        });
        enqueue(
            Lane::Reclaim,
            format!("reclaim {}", self.dir.display()),
            releasing(
                generation::guarded(self.dir.clone(), claimed, job),
                self.slot.take(),
                std::mem::take(&mut self.hold),
                self.removals.take(),
            ),
            Arc::clone(&self.pending),
        );
    }

    fn enqueue_reclaim(&mut self) {
        let Some(generation) = self.generation else {
            return;
        };
        let dir = self.dir.clone();
        let label = format!("reclaim {}", dir.display());
        enqueue(
            Lane::Reclaim,
            label,
            releasing(
                Box::new(move || generation::remove_stale(&dir, generation)),
                self.slot.take(),
                std::mem::take(&mut self.hold),
                self.removals.take(),
            ),
            Arc::clone(&self.pending),
        );
    }
}

impl Drop for SandboxTeardown {
    fn drop(&mut self) {
        if self.armed {
            self.enqueue_reclaim();
        }
    }
}

impl Lane {
    /// This lane's queue.
    ///
    /// Each lane has its own `OnceLock`, so its threads start only when a job is
    /// enqueued onto it: a run with no cacheable target never starts the
    /// bookkeeping thread. A failure to start one lane also leaves the other
    /// lane's sender usable.
    fn cell(self) -> &'static OnceLock<Sender<Job>> {
        static RECLAIM: OnceLock<Sender<Job>> = OnceLock::new();
        static BOOKKEEPING: OnceLock<Sender<Job>> = OnceLock::new();
        match self {
            Lane::Reclaim => &RECLAIM,
            Lane::Bookkeeping => &BOOKKEEPING,
        }
    }

    /// The OS thread name of this lane's workers.
    ///
    /// `heph-sandbox-cleaner` is 20 bytes, over Linux's 16-byte `PR_SET_NAME`
    /// limit, so `/proc/*/comm`, `gdb` and `perf` show `heph-sandbox-cl`. Rust's
    /// own `Thread::name` reports the full string on every target. The name does
    /// not match [`Lane::Reclaim`] because existing stack dumps use it.
    fn thread_name(self) -> &'static str {
        match self {
            Lane::Reclaim => "heph-sandbox-cleaner",
            Lane::Bookkeeping => "heph-cache-gc",
        }
    }
}

/// The most worker threads the reclaim lane runs.
///
/// A `remove_dir_all` costs one `unlink` or `rmdir` per inode, and a single
/// thread leaves most of the filesystem's parallelism unused. A cold Go
/// `validate` finishes thousands of sandboxes faster than one thread can remove
/// them. The cap keeps a burst of removals from competing with the build for the
/// whole machine. It is a chosen bound, not a measured optimum.
const MAX_RECLAIM_WORKERS: usize = 4;

/// How many worker threads `lane` drains its queue with.
///
/// Reclaim: [`MAX_RECLAIM_WORKERS`], or fewer on a smaller machine. Bookkeeping:
/// exactly one, because a second thread would only contend with the first on
/// sqlite, and a delay there costs little.
fn lane_workers(lane: Lane) -> usize {
    match lane {
        Lane::Reclaim => thread::available_parallelism()
            .map_or(1, std::num::NonZero::get)
            .min(MAX_RECLAIM_WORKERS),
        Lane::Bookkeeping => 1,
    }
}

/// Spawn one lane's worker threads and return its queue.
///
/// Every worker drains the same queue (crossbeam's channel is multi-consumer),
/// so with more than one worker jobs on the lane run concurrently and in no
/// particular order. Nothing on the reclaim lane depends on its order:
/// [`generation`] claims order the sandbox removals, not the queue position. The
/// removal of an invocation sandbox holds its `.owner` lock while it walks, and a
/// concurrent sweep skips a locked sandbox.
fn spawn_lane(lane: Lane) -> io::Result<Sender<Job>> {
    let name = lane.thread_name();
    let (tx, rx) = unbounded::<Job>();
    for _ in 0..lane_workers(lane) {
        spawn_worker(lane, rx.clone())
            // Name the lane in the error: `sender` starts both lanes from one
            // expression, so the panic location does not say which one failed.
            .map_err(|e| io::Error::new(e.kind(), format!("spawn {name} thread: {e}")))?;
    }
    Ok(tx)
}

/// One worker of `lane`: runs every job it takes off `rx` until the queue
/// closes, which it never does in practice (the sender is a process-lifetime
/// static).
fn spawn_worker(lane: Lane, rx: crossbeam_channel::Receiver<Job>) -> io::Result<()> {
    thread::Builder::new()
        .name(lane.thread_name().into())
        .spawn(move || {
            for (label, job, pending) in rx.iter() {
                // Without `catch_unwind`, a panicking job would kill this
                // long-lived thread, and its later cleanups would never run.
                let outcome = catch_unwind(AssertUnwindSafe(job));
                // Decrement after the job runs, not on dequeue, so the
                // counter reaches zero only once the work is done.
                pending.fetch_sub(1, Ordering::AcqRel);
                match outcome {
                    Ok(Ok(())) => (),
                    Ok(Err(err)) if err.kind() == io::ErrorKind::NotFound => (),
                    // Log `?lane` here and in `enqueue`, never the thread name.
                    // Otherwise a log query for `lane=Reclaim` silently misses
                    // these lines.
                    Ok(Err(err)) => {
                        tracing::error!(
                            error = %err,
                            label = %label,
                            ?lane,
                            "background cleanup job failed",
                        );
                    }
                    Err(_) => {
                        tracing::error!(
                            label = %label,
                            ?lane,
                            "background cleanup job panicked",
                        );
                    }
                }
            }
        })
        .map(drop)
}

fn sender(lane: Lane) -> &'static Sender<Job> {
    // Panic, as `hcore::blocking` does: a process that cannot spawn its worker
    // threads has nothing to fall back to.
    lane.cell()
        .get_or_init(|| spawn_lane(lane).expect("spawn background cleanup lane"))
}

/// Enqueue a cleanup job onto `lane` and return without waiting for it. `label`
/// is used only in the log line of a job that fails. `pending` is the request's
/// count of pending jobs: this call increments it, and the lane's worker
/// decrements it once the job has run. Both lanes share one counter, so a
/// shutdown that blocks on it drains both.
pub fn enqueue(lane: Lane, label: String, job: SandboxCleanupJob, pending: PendingCounter) {
    // Resolve the queue *before* counting: `sender` spawns the lane's threads on
    // first use and panics if that fails. Counting first would leave
    // `bg_pending` above zero forever. The shutdown path waits for zero, so a
    // failed spawn would hang the run instead of ending it.
    let tx = sender(lane);
    // Count before sending, so the counter never reads zero while a job is
    // queued. The worker decrements it once the job has run.
    //
    // Do not split this into a call that counts now and one that submits later.
    // Both TUI backends wait for the counter before exit, with no time limit, so
    // only the later submit could release that count. An abandoned memoizer cell
    // can keep a `RequestStateData` alive (see the retained future in
    // `hmemoizer::cell`, and the `fail_fast` fanout that drops in-flight
    // awaiters). The submit would then never come, and the process would never
    // exit. So the counter counts only work that is already in this queue.
    pending.fetch_add(1, Ordering::AcqRel);
    if let Err(err) = tx.send((label, job, Arc::clone(&pending))) {
        pending.fetch_sub(1, Ordering::AcqRel);
        tracing::error!(error = %err, ?lane, "background cleanup lane closed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    fn wait_for(flag: &AtomicBool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while !flag.load(Ordering::SeqCst) {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        true
    }

    fn counter() -> PendingCounter {
        hcore::pending::Pending::new_counter()
    }

    /// Opens a gate on drop, so a failing assertion cannot leave a lane's worker
    /// thread parked for the rest of the test binary.
    struct OpenOnDrop(Arc<AtomicBool>);

    impl Drop for OpenOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// A job that occupies its lane's thread until `gate` opens, raising
    /// `started` as soon as it is genuinely running rather than merely queued.
    fn gated_job(started: Arc<AtomicBool>, gate: Arc<AtomicBool>) -> SandboxCleanupJob {
        Box::new(move || {
            started.store(true, Ordering::SeqCst);
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        })
    }

    const ALL_LANES: [Lane; 2] = [Lane::Reclaim, Lane::Bookkeeping];

    /// The lane threads are global to the process. A test that parks one can make
    /// *another* test that waits on that lane fail as if the lanes shared a
    /// queue. Every test that parks a lane holds this lock first, so at most one
    /// does so at a time.
    static PARKED: Mutex<()> = Mutex::new(());

    fn park_lock() -> std::sync::MutexGuard<'static, ()> {
        PARKED.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[test]
    fn enqueue_runs_job_on_every_lane() {
        for lane in ALL_LANES {
            let ran = Arc::new(AtomicBool::new(false));
            let ran_clone = Arc::clone(&ran);
            enqueue(
                lane,
                format!("enqueue_runs_job_on_every_lane {lane:?}"),
                Box::new(move || {
                    ran_clone.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                counter(),
            );
            assert!(
                wait_for(&ran, Duration::from_secs(5)),
                "job did not run on {lane:?}"
            );
        }
    }

    /// `reclaim` removes a failed material target's sandbox without a bridge
    /// job, because a failed run hands none over.
    #[test]
    fn reclaim_removes_a_failed_material_sandbox() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sandbox = dir.path().join("__target_fetch");
        std::fs::create_dir_all(sandbox.join("ws")).expect("mkdir");
        std::fs::write(sandbox.join("ws/cred.json"), b"secret").expect("write");
        let generation = generation::claim(&sandbox);
        SandboxTeardown::arm(sandbox.clone(), generation, counter()).reclaim(None);
        let deadline = Instant::now() + Duration::from_secs(5);
        while sandbox.exists() {
            assert!(Instant::now() < deadline, "the sandbox was not reclaimed");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Under FUSE a failed material run's writes, the presented credential
    /// included, are in the upper-side directory and not in the plain sandbox.
    /// `reclaim` removes both. The plain dir need not exist, because the FUSE
    /// bridge redirects the run away from it.
    #[test]
    fn reclaim_removes_a_failed_material_sandboxs_fuse_upper() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sandbox = dir.path().join("sandbox/__target_fetch");
        let upper = dir.path().join("sandboxfuse1/upper/__target_fetch");
        std::fs::create_dir_all(sandbox.join("ws")).expect("mkdir");
        std::fs::create_dir_all(upper.join("ws")).expect("mkdir upper");
        std::fs::write(upper.join("ws/cred.json"), b"secret").expect("write");
        let pending = counter();
        let generation = generation::claim(&sandbox);
        SandboxTeardown::arm(sandbox.clone(), generation, Arc::clone(&pending))
            .reclaim(Some(upper.clone()));
        wait_drained(&pending, Duration::from_secs(5));
        assert!(!upper.exists(), "the upper side holds the credential");
        assert!(!sandbox.exists());

        // Without a plain dir, the upper side is still removed.
        std::fs::create_dir_all(upper.join("ws")).expect("mkdir upper");
        let generation = generation::claim(&sandbox);
        SandboxTeardown::arm(sandbox.clone(), generation, Arc::clone(&pending))
            .reclaim(Some(upper.clone()));
        wait_drained(&pending, Duration::from_secs(5));
        assert!(!upper.exists());

        // A successor's claim makes the reclaim decline, because the upper path
        // then belongs to the successor.
        std::fs::create_dir_all(upper.join("ws")).expect("mkdir upper");
        let stale = generation::claim(&sandbox);
        let _successor = generation::claim(&sandbox);
        SandboxTeardown::arm(sandbox.clone(), stale, Arc::clone(&pending))
            .reclaim(Some(upper.clone()));
        wait_drained(&pending, Duration::from_secs(5));
        assert!(upper.exists(), "a superseded reclaim declines");
    }

    #[test]
    fn enqueue_removes_tempdir_via_closure() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("nested");
        std::fs::create_dir_all(target.join("a/b")).expect("mkdir");
        std::fs::write(target.join("a/b/file"), b"x").expect("write file");
        assert!(target.exists());
        let target_for_job = target.clone();
        let done = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&done);
        enqueue(
            Lane::Reclaim,
            "enqueue_removes_tempdir_via_closure".to_string(),
            Box::new(move || {
                let res = std::fs::remove_dir_all(&target_for_job);
                done_clone.store(true, Ordering::SeqCst);
                res
            }),
            counter(),
        );
        assert!(
            wait_for(&done, Duration::from_secs(5)),
            "job did not run within 5s"
        );
        assert!(!target.exists(), "cleanup closure did not remove target");
    }

    #[test]
    fn enqueue_swallows_notfound() {
        // A lane must keep running jobs after one returns NotFound. The test
        // makes no assertion on log output, because tracing is global.
        for lane in ALL_LANES {
            enqueue(
                lane,
                format!("enqueue_swallows_notfound_first {lane:?}"),
                Box::new(|| Err(io::Error::from(io::ErrorKind::NotFound))),
                counter(),
            );
            let ran = Arc::new(AtomicBool::new(false));
            let ran_clone = Arc::clone(&ran);
            enqueue(
                lane,
                format!("enqueue_swallows_notfound_followup {lane:?}"),
                Box::new(move || {
                    ran_clone.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                counter(),
            );
            assert!(
                wait_for(&ran, Duration::from_secs(5)),
                "{lane:?} stopped processing after NotFound"
            );
        }
    }

    #[test]
    fn pending_counter_drains_to_zero_after_job_runs() {
        // A blocked job holds the request counter at 1 until the lane finishes
        // the job. The shutdown path keeps the TUI and the process alive until
        // that counter is 0.
        let _parked = park_lock();
        let pending = counter();
        let gate = Arc::new(AtomicBool::new(false));
        let _release = OpenOnDrop(Arc::clone(&gate));
        let started = Arc::new(AtomicBool::new(false));
        enqueue(
            Lane::Reclaim,
            "pending_counter_drains_to_zero_after_job_runs".to_string(),
            gated_job(Arc::clone(&started), Arc::clone(&gate)),
            Arc::clone(&pending),
        );
        assert_eq!(
            pending.load(Ordering::Acquire),
            1,
            "counter must rise while job is in flight"
        );
        gate.store(true, Ordering::SeqCst);
        assert!(
            wait_for(&started, Duration::from_secs(5)),
            "job did not run"
        );
        // Wait for the worker to decrement the counter after the job.
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending.load(Ordering::Acquire) > 0 {
            assert!(Instant::now() < deadline, "counter did not drain to zero");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A blocked job on one lane must not delay a job on the other, in either
    /// direction.
    ///
    /// The GC trim blocks on a sqlite round-trip. If both classes shared one FIFO
    /// thread, a sandbox removal could not start until that round-trip returned,
    /// and a trim would wait for every removal queued before it. The test covers
    /// both directions, so it fails if the classes share *either* queue.
    #[test]
    fn a_blocked_lane_does_not_delay_the_other() {
        for (blocked, observed) in [
            (Lane::Bookkeeping, Lane::Reclaim),
            (Lane::Reclaim, Lane::Bookkeeping),
        ] {
            let _parked = park_lock();
            let gate = Arc::new(AtomicBool::new(false));
            // Opens the gate even if an assertion below unwinds, so a failing run
            // does not block a lane for the rest of the test binary.
            let _release = OpenOnDrop(Arc::clone(&gate));

            let started = Arc::new(AtomicBool::new(false));
            enqueue(
                blocked,
                format!("a_blocked_lane_does_not_delay_the_other/blocked {blocked:?}"),
                gated_job(Arc::clone(&started), Arc::clone(&gate)),
                counter(),
            );
            // Enqueue onto the observed lane only once the blocked job occupies a
            // worker thread. Otherwise a shared queue could run the second job
            // first by luck, and the test would pass against a single queue.
            assert!(
                wait_for(&started, Duration::from_secs(5)),
                "{blocked:?} job never started"
            );

            let ran = Arc::new(AtomicBool::new(false));
            let ran_job = Arc::clone(&ran);
            enqueue(
                observed,
                format!("a_blocked_lane_does_not_delay_the_other/observed {observed:?}"),
                Box::new(move || {
                    ran_job.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                counter(),
            );
            // The timeout is long on purpose. On a shared queue `ran` cannot
            // become true until `_release` drops, so only a failing run waits this
            // long. A short timeout would report "the lanes share a queue" under
            // ordinary CI load, because every other test in this binary also feeds
            // these process-global lanes.
            assert!(
                wait_for(&ran, Duration::from_secs(30)),
                "{observed:?} did not run while {blocked:?} was parked — the lanes share a queue"
            );
        }
    }

    /// Shutdown blocks until `bg_pending` reaches zero. That counter must include
    /// the jobs of both lanes, or the process can exit during a removal or a
    /// trim.
    #[test]
    fn both_lanes_drain_the_same_pending_counter() {
        let _parked = park_lock();
        let pending = counter();
        let gate = Arc::new(AtomicBool::new(false));
        let _release = OpenOnDrop(Arc::clone(&gate));

        let started = ALL_LANES.map(|lane| {
            let started = Arc::new(AtomicBool::new(false));
            enqueue(
                lane,
                format!("both_lanes_drain_the_same_pending_counter {lane:?}"),
                gated_job(Arc::clone(&started), Arc::clone(&gate)),
                Arc::clone(&pending),
            );
            started
        });
        // Both jobs must be running, not only queued. Otherwise the assertion
        // below would test only the enqueue side.
        for (lane, started) in ALL_LANES.iter().zip(&started) {
            assert!(
                wait_for(started, Duration::from_secs(30)),
                "{lane:?} job never started"
            );
        }
        assert_eq!(
            pending.load(Ordering::Acquire),
            ALL_LANES.len(),
            "every lane must count into the request's single bg_pending"
        );

        gate.store(true, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while pending.load(Ordering::Acquire) > 0 {
            assert!(
                Instant::now() < deadline,
                "bg_pending did not drain: shutdown would exit before cleanup finished"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[cfg(unix)]
    #[test]
    fn remove_dir_all_recovers_from_readonly_dirs() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("sandbox");
        let inner = root.join("ro");
        std::fs::create_dir_all(&inner).expect("mkdir");
        std::fs::write(inner.join("file"), b"x").expect("write file");
        // The kernel refuses to unlink the children of a 0555 dir, so a plain
        // remove_dir_all fails with PermissionDenied.
        std::fs::set_permissions(&inner, std::fs::Permissions::from_mode(0o555)).expect("chmod ro");

        assert!(
            std::fs::remove_dir_all(&root).is_err(),
            "precondition: plain removal must fail on read-only dir"
        );

        remove_dir_all(&root).expect("chmod-retry removal must succeed");
        assert!(!root.exists(), "directory should be gone");
    }

    /// The removal *before* a run must decline when its execute is superseded,
    /// as the cleanup after a run does.
    ///
    /// The hazard: execute N queues that removal on the blocking pool, and is
    /// cancelled while it awaits it. The job is `'static`, so it still runs, at
    /// any later time. Meanwhile execute N+1 for the same addr claims the path,
    /// creates the sandbox and starts writing. N's job can run after that: the
    /// pool can have a backlog, or the thread can be descheduled between dequeue
    /// and the gate (std `Mutex` is not FIFO). The job must then see its stale
    /// claim and decline. It must not advance the generation and remove the live
    /// sandbox of N+1. This is why [`generation::claim`] runs at queue time on
    /// the async path, and the queued walk checks the claim again when it runs.
    #[test]
    fn a_superseded_pre_run_removal_declines_instead_of_deleting_the_new_sandbox() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("mkdir");

        // Execute N's removal job, built exactly as `execute.rs` queues it: the
        // claim is taken inline, the walk is deferred. N is then cancelled, and
        // the job stays queued on the pool.
        let claim_n = generation::claim(&sandbox);
        let n_job = {
            let sandbox = sandbox.clone();
            move || generation::remove_stale(&sandbox, claim_n)
        };

        // Execute N+1 claims the path and starts writing.
        let claim_n1 = generation::claim(&sandbox);
        assert!(claim_n1 > claim_n, "claims must advance");
        generation::remove_stale(&sandbox, claim_n1).expect("N+1 stale removal");
        std::fs::create_dir_all(&sandbox).expect("recreate N+1");
        std::fs::write(sandbox.join("fresh-output"), b"x").expect("write");

        // Only now does the pool run N's job.
        n_job().expect("a superseded pre-run removal reports success without acting");

        assert!(
            sandbox.join("fresh-output").exists(),
            "a superseded execute's pre-run removal must not delete the \
             successor's live sandbox"
        );
    }

    /// A cleanup job from a superseded execute must not touch the path.
    ///
    /// The hazard: execute N has queued its cleanup job, but the job has not run
    /// yet. Execute N+1 claims the path, removes stale bytes, and starts
    /// writing. When N's job runs, the generation has advanced and the job must
    /// decline. Otherwise it would delete the outputs that N+1 just wrote.
    #[test]
    fn a_superseded_cleanup_job_declines_instead_of_deleting_the_new_sandbox() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");

        // Execute N claims the path and queues its cleanup with generation N.
        std::fs::create_dir_all(&sandbox).expect("mkdir N");
        let gen_n = generation::claim(&sandbox);
        generation::remove_stale(&sandbox, gen_n).expect("N stale removal");
        std::fs::create_dir_all(&sandbox).expect("recreate N");
        let stale_job = generation::guarded(
            sandbox.clone(),
            gen_n,
            Box::new({
                let sandbox = sandbox.clone();
                move || std::fs::remove_dir_all(&sandbox)
            }),
        );

        // Execute N+1 claims the path and writes fresh output.
        let gen_n1 = generation::claim(&sandbox);
        assert!(gen_n1 > gen_n, "generations must advance");
        generation::remove_stale(&sandbox, gen_n1).expect("N+1 stale removal");
        std::fs::create_dir_all(&sandbox).expect("recreate N+1");
        std::fs::write(sandbox.join("fresh-output"), b"x").expect("write");

        // N's job runs only now, after the claim of N+1.
        stale_job().expect("a superseded job reports success without acting");
        assert!(
            sandbox.join("fresh-output").exists(),
            "a superseded cleanup job must not delete the newer execute's sandbox"
        );

        // The current generation's own job still cleans up.
        let live_job = generation::guarded(
            sandbox.clone(),
            gen_n1,
            Box::new({
                let sandbox = sandbox.clone();
                move || std::fs::remove_dir_all(&sandbox)
            }),
        );
        live_job().expect("current-generation cleanup runs");
        assert!(
            !sandbox.exists(),
            "the owning generation's cleanup must run"
        );
    }

    /// `remove_stale` queues behind a cleanup walk already in progress on the
    /// same path, instead of racing it.
    #[test]
    fn remove_stale_waits_for_an_in_flight_cleanup_walk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("mkdir");
        let generation_now = generation::claim(&sandbox);
        generation::remove_stale(&sandbox, generation_now).expect("stale removal");
        std::fs::create_dir_all(&sandbox).expect("recreate");

        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let walk = generation::guarded(
            sandbox.clone(),
            generation_now,
            Box::new({
                let (entered, release) = (Arc::clone(&entered), Arc::clone(&release));
                let sandbox = sandbox.clone();
                move || {
                    entered.store(true, Ordering::SeqCst);
                    while !release.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    std::fs::remove_dir_all(&sandbox)
                }
            }),
        );
        let walker = std::thread::spawn(walk);
        assert!(
            wait_for(&entered, Duration::from_secs(2)),
            "cleanup walk did not start"
        );

        // The successor claims immediately (inline, never blocked by the
        // walk) but its own removal must queue behind the in-flight walk.
        let claim_next = generation::claim(&sandbox);
        assert!(claim_next > generation_now);
        let reclaimed = Arc::new(AtomicBool::new(false));
        let reclaimer = std::thread::spawn({
            let (sandbox, reclaimed) = (sandbox.clone(), Arc::clone(&reclaimed));
            move || {
                generation::remove_stale(&sandbox, claim_next).expect("reclaim");
                reclaimed.store(true, Ordering::SeqCst);
            }
        });

        std::thread::sleep(Duration::from_millis(50));
        assert!(
            !reclaimed.load(Ordering::SeqCst),
            "remove_stale must wait for the in-flight walk, not race it"
        );

        release.store(true, Ordering::SeqCst);
        walker.join().expect("walker").expect("walk result");
        reclaimer.join().expect("reclaimer");
        assert!(
            wait_for(&reclaimed, Duration::from_secs(2)),
            "remove_stale must proceed once the walk finishes"
        );
    }

    /// The gate registry is per-path: one sandbox's walk must not serialize an
    /// unrelated sandbox's reclaim.
    #[test]
    fn generations_are_independent_per_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        let gen_a = generation::claim(&a);
        let before_b = generation::current_generation(&b);
        assert_eq!(
            generation::current_generation(&a),
            gen_a,
            "a claim must advance its own path"
        );
        assert_eq!(
            generation::current_generation(&b),
            before_b,
            "and leave other paths untouched"
        );
    }

    /// Wait until `pending` is zero: the cleaner has run everything queued.
    fn wait_drained(pending: &PendingCounter, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while pending.load(Ordering::Acquire) > 0 {
            assert!(Instant::now() < deadline, "cleaner did not drain in time");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// A teardown armed over `sandbox`, holding a bridge job that records
    /// whether it ran.
    fn failed_teardown(
        sandbox: &std::path::Path,
        pending: &PendingCounter,
    ) -> (SandboxTeardown, Arc<AtomicBool>) {
        std::fs::create_dir_all(sandbox).expect("mkdir");
        std::fs::write(sandbox.join("log.txt"), b"distinctive-marker-line\n").expect("write");
        let claim = generation::claim(sandbox);
        let mut teardown = SandboxTeardown::arm(sandbox.to_path_buf(), claim, Arc::clone(pending));
        let bridge_ran = Arc::new(AtomicBool::new(false));
        teardown.set_job(Some(Box::new({
            let (bridge_ran, sandbox) = (Arc::clone(&bridge_ran), sandbox.to_path_buf());
            move || {
                bridge_ran.store(true, Ordering::SeqCst);
                std::fs::remove_dir_all(&sandbox)
            }
        })));
        (teardown, bridge_ran)
    }

    /// By default, nothing is queued against a failed run's sandbox while the
    /// failure arm reads it (the write-back's tars, the slot's fill). Otherwise
    /// a removal could race the fill, which still unpacks files out of the tree.
    /// Once the failure arm is done, the reclaim removes the sandbox.
    ///
    /// The bridge job never runs: a failed run's removal is the
    /// generation-checked reclaim, not the passing run's cleanup.
    #[test]
    fn a_failed_execute_removes_its_sandbox_once_the_failure_is_kept() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let pending = counter();
        let (teardown, bridge_ran) = failed_teardown(&sandbox, &pending);

        let held = teardown.defer_for_failure();
        assert_eq!(
            pending.load(Ordering::Acquire),
            0,
            "a deferred teardown must enqueue nothing while the failure is kept"
        );
        assert!(
            sandbox.join("log.txt").exists(),
            "the sandbox must still be there for the failure slot's fill"
        );

        held.reclaim(None);
        wait_drained(&pending, Duration::from_secs(5));
        assert!(!sandbox.exists(), "the reclaim removes the failed sandbox");
        assert!(
            !bridge_ran.load(Ordering::SeqCst),
            "the bridge job must be dropped unused on the failure path"
        );
    }

    /// Under `--keep-failed-sandboxes` a failed run's sandbox stays on disk,
    /// untouched. The bridge job is dropped unused and no reclaim is queued. The
    /// pending counter proves it: it never increases, so nothing can delete the
    /// tree later. This addr's next run removes it.
    #[test]
    fn a_kept_failed_execute_leaves_its_sandbox() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let pending = counter();
        let (teardown, bridge_ran) = failed_teardown(&sandbox, &pending);

        teardown.leave_for_diagnostics();

        assert_eq!(
            pending.load(Ordering::Acquire),
            0,
            "a kept sandbox's teardown must enqueue nothing — neither the \
             bridge job nor a reclaim"
        );
        assert!(
            !bridge_ran.load(Ordering::SeqCst),
            "the bridge job must be dropped unused on the failure path"
        );
        assert!(
            sandbox.join("log.txt").exists(),
            "a kept sandbox must survive until the addr's next run"
        );
    }

    /// A cancelled execute's teardown reclaims its half-written sandbox.
    ///
    /// Without this, a fail-fast run, which can cancel thousands of executes,
    /// leaks one tree per cancelled execute. Each cancelled execute drops its
    /// `SandboxTeardown`, and each drop must queue a reclaim: `gc` has no sandbox
    /// sweep, so nothing else collects these trees. A *failed* execute resolves
    /// its teardown explicitly instead: see
    /// `a_failed_execute_removes_its_sandbox_once_the_failure_is_kept`.
    #[test]
    fn a_dropped_teardown_reclaims_its_sandbox() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("mkdir");
        std::fs::write(sandbox.join("half-written"), b"x").expect("write");

        let pending = counter();
        let claim = generation::claim(&sandbox);
        let teardown = SandboxTeardown::arm(sandbox.clone(), claim, Arc::clone(&pending));

        // Cancelled mid-run: dropped without `complete`, no bridge job yet.
        drop(teardown);

        wait_drained(&pending, Duration::from_secs(2));
        assert!(
            !sandbox.exists(),
            "a dropped teardown with a current claim must reclaim the sandbox"
        );
    }

    /// The reclaim of a dropped teardown declines when a successor has claimed
    /// the path.
    ///
    /// Keep this test together with `a_dropped_teardown_reclaims_its_sandbox`,
    /// which proves that `Drop` enqueues the reclaim. Alone, this test would also
    /// pass if `Drop` enqueued *nothing at all*: the count would stay 0 and the
    /// wait would return immediately.
    #[test]
    fn a_superseded_teardown_reclaim_declines() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");

        let pending = counter();
        let claim_n = generation::claim(&sandbox);
        let teardown = SandboxTeardown::arm(sandbox.clone(), claim_n, Arc::clone(&pending));

        // The successor claims the path and writes before N's reclaim runs.
        let claim_n1 = generation::claim(&sandbox);
        generation::remove_stale(&sandbox, claim_n1).expect("successor stale removal");
        std::fs::create_dir_all(&sandbox).expect("recreate");
        std::fs::write(sandbox.join("fresh-output"), b"x").expect("write");

        drop(teardown);

        wait_drained(&pending, Duration::from_secs(2));
        assert!(
            sandbox.join("fresh-output").exists(),
            "a superseded teardown's reclaim must not touch the successor's sandbox"
        );
    }

    /// `complete` enqueues the bridge job, guarded by the generation, exactly
    /// once. It consumes the teardown, so no reclaim can follow.
    #[test]
    fn a_completed_teardown_enqueues_the_bridge_job_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        std::fs::create_dir_all(&sandbox).expect("mkdir");

        let pending = counter();
        let claim = generation::claim(&sandbox);
        let mut teardown = SandboxTeardown::arm(sandbox.clone(), claim, Arc::clone(&pending));

        let ran = Arc::new(AtomicBool::new(false));
        teardown.set_job(Some(Box::new({
            let (ran, sandbox) = (Arc::clone(&ran), sandbox.clone());
            move || {
                ran.store(true, Ordering::SeqCst);
                std::fs::remove_dir_all(&sandbox)
            }
        })));
        teardown.complete("test".to_string());

        assert!(
            wait_for(&ran, Duration::from_secs(2)),
            "the bridge job must run on completion"
        );
        wait_drained(&pending, Duration::from_secs(2));
        assert!(
            !sandbox.exists(),
            "the bridge job's removal must have applied"
        );
    }

    /// `complete` with no bridge job enqueues nothing. Some drivers hand back no
    /// cleanup closure.
    #[test]
    fn a_completed_teardown_without_a_job_enqueues_nothing() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let sandbox = tmp.path().join("sandbox");
        let pending = counter();
        let claim = generation::claim(&sandbox);
        let teardown = SandboxTeardown::arm(sandbox.clone(), claim, Arc::clone(&pending));
        teardown.complete("test".to_string());
        assert_eq!(
            pending.load(Ordering::Acquire),
            0,
            "no job, no queue entry — and no reclaim either, complete consumed it"
        );
    }

    #[test]
    fn enqueue_survives_panicking_job() {
        // A panic must not kill a lane's thread. The lane gets one panicking job
        // per worker, so if panics killed workers, none would be left to run the
        // next job.
        for lane in ALL_LANES {
            let pending = counter();
            for _ in 0..lane_workers(lane) {
                enqueue(
                    lane,
                    format!("enqueue_survives_panicking_job_panicker {lane:?}"),
                    Box::new(|| panic!("boom")),
                    Arc::clone(&pending),
                );
            }
            let ran = Arc::new(AtomicBool::new(false));
            let ran_clone = Arc::clone(&ran);
            enqueue(
                lane,
                format!("enqueue_survives_panicking_job_followup {lane:?}"),
                Box::new(move || {
                    ran_clone.store(true, Ordering::SeqCst);
                    Ok(())
                }),
                Arc::clone(&pending),
            );
            assert!(
                wait_for(&ran, Duration::from_secs(5)),
                "{lane:?} stopped processing after panic"
            );
            // A panicking job must still decrement the counter.
            let deadline = Instant::now() + Duration::from_secs(5);
            while pending.load(Ordering::Acquire) > 0 {
                assert!(Instant::now() < deadline, "counter leaked after panic");
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    /// The reclaim lane runs as many gated jobs at once as it has workers. With a
    /// single thread the second job never starts while the first is parked.
    #[test]
    fn the_reclaim_lane_runs_its_workers_concurrently() {
        let _parked = park_lock();
        let workers = lane_workers(Lane::Reclaim);
        assert!(
            (1..=MAX_RECLAIM_WORKERS).contains(&workers),
            "{workers} reclaim workers"
        );
        let gate = Arc::new(AtomicBool::new(false));
        let _release = OpenOnDrop(Arc::clone(&gate));
        let pending = counter();
        let started: Vec<_> = (0..workers)
            .map(|i| {
                let started = Arc::new(AtomicBool::new(false));
                enqueue(
                    Lane::Reclaim,
                    format!("the_reclaim_lane_runs_its_workers_concurrently {i}"),
                    gated_job(Arc::clone(&started), Arc::clone(&gate)),
                    Arc::clone(&pending),
                );
                started
            })
            .collect();
        for (i, started) in started.iter().enumerate() {
            assert!(
                wait_for(started, Duration::from_secs(30)),
                "reclaim job {i} of {workers} never ran while the others were parked — the lane \
                 is not draining with {workers} workers"
            );
        }
        assert_eq!(pending.load(Ordering::Acquire), workers);
        gate.store(true, Ordering::SeqCst);
        wait_drained(&pending, Duration::from_secs(5));
    }

    /// `bg_pending` stays exact with several workers draining one queue. Every
    /// job (passing, failing, `NotFound`, panicking) increments it exactly once
    /// and decrements it exactly once, whichever worker takes the job. Several
    /// threads enqueue at once, so the increments race each other.
    #[test]
    fn a_multi_worker_drain_keeps_bg_pending_exact() {
        const PRODUCERS: usize = 4;
        const PER_PRODUCER: usize = 64;
        const TOTAL: usize = PRODUCERS * PER_PRODUCER;

        let _parked = park_lock();
        let pending = counter();
        let gate = Arc::new(AtomicBool::new(false));
        let _release = OpenOnDrop(Arc::clone(&gate));
        let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));

        std::thread::scope(|s| {
            for p in 0..PRODUCERS {
                let (pending, gate, ran) = (&pending, &gate, &ran);
                s.spawn(move || {
                    for i in 0..PER_PRODUCER {
                        let (gate, ran) = (Arc::clone(gate), Arc::clone(ran));
                        enqueue(
                            Lane::Reclaim,
                            format!("a_multi_worker_drain_keeps_bg_pending_exact {p}/{i}"),
                            Box::new(move || {
                                while !gate.load(Ordering::SeqCst) {
                                    std::thread::sleep(Duration::from_millis(1));
                                }
                                ran.fetch_add(1, Ordering::SeqCst);
                                match i % 4 {
                                    0 => Ok(()),
                                    1 => Err(io::Error::from(io::ErrorKind::NotFound)),
                                    2 => Err(io::Error::other("expected test failure")),
                                    _ => panic!("expected test panic"),
                                }
                            }),
                            Arc::clone(pending),
                        );
                    }
                });
            }
        });
        // Every job is queued or parked on a worker: none has finished, so the
        // count is exactly what was enqueued.
        assert_eq!(pending.load(Ordering::Acquire), TOTAL);

        gate.store(true, Ordering::SeqCst);
        wait_drained(&pending, Duration::from_secs(30));
        assert_eq!(ran.load(Ordering::SeqCst), TOTAL, "every job ran once");
        // An extra decrement would wrap the `usize` to a huge value, and shutdown
        // would wait forever.
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(pending.load(Ordering::Acquire), 0);
    }

    /// Every way a teardown resolves gives its `sandbox` slot back. The four that
    /// queue a removal (a completion, a reclaim, a deferred reclaim, a drop)
    /// release it after the removal. The three that queue none (left for
    /// diagnostics, a completion with no bridge job, a deferred teardown dropped
    /// by a cancellation) release it at once. A path that kept the slot would
    /// shrink the pool by one for the rest of the process.
    #[test]
    fn every_teardown_path_releases_its_sandbox_slot() {
        use crate::engine::resource_pool::{Limit, ResourcePool};
        use futures::FutureExt as _;
        use hplugin::provider::PoolName;
        const CPU: u64 = hplugin::driver::Resources::MICROS_PER_CPU;
        let pool = ResourcePool::new([
            (PoolName::cpu(), Limit::Bounded(4 * CPU)),
            (PoolName::sandbox(), Limit::Bounded(1)),
        ]);
        let tmp = tempfile::tempdir().expect("tempdir");
        let pending = counter();

        type Resolve = fn(SandboxTeardown, &std::path::Path);
        let legs: [(&str, Resolve, bool); 7] = [
            (
                "complete",
                |mut t, dir| {
                    let dir = dir.to_path_buf();
                    t.set_job(Some(Box::new(move || std::fs::remove_dir_all(&dir))));
                    t.complete("complete".into());
                },
                true,
            ),
            ("complete, no job", |t, _| t.complete("none".into()), false),
            ("reclaim", |t, _| t.reclaim(None), true),
            (
                "defer_for_failure, reclaim",
                |t, _| t.defer_for_failure().reclaim(None),
                true,
            ),
            (
                "defer_for_failure, drop",
                |t, _| drop(t.defer_for_failure()),
                false,
            ),
            ("drop", |t, _| drop(t), true),
            (
                "leave_for_diagnostics",
                |t, _| t.leave_for_diagnostics(),
                false,
            ),
        ];
        for (i, (leg, resolve, removes)) in legs.into_iter().enumerate() {
            let sandbox = tmp.path().join(format!("sandbox{i}"));
            std::fs::create_dir_all(&sandbox).expect("mkdir");
            // The pool holds one slot, so this is granted at once only if the
            // previous case gave its slot back.
            let mut grant = pool
                .acquire_with(&Default::default(), &[(PoolName::sandbox(), 1)])
                .expect("acquire")
                .now_or_never()
                .unwrap_or_else(|| panic!("the leg before {leg} kept its slot"))
                .expect("granted");
            let slot = grant.split_off(PoolName::SANDBOX).expect("a sandbox slot");
            // The run ends before its sandbox is removed, so its cpu returns
            // first.
            drop(grant);
            assert_eq!(pool.available(PoolName::CPU), Some(4 * CPU), "{leg}");
            assert_eq!(pool.available(PoolName::SANDBOX), Some(0), "{leg}");
            let claim = generation::claim(&sandbox);
            let teardown = SandboxTeardown::arm(sandbox.clone(), claim, Arc::clone(&pending))
                .with_sandbox_slot(Some(slot), PendingCounter::default());
            resolve(teardown, &sandbox);
            wait_drained(&pending, Duration::from_secs(30));
            assert_eq!(pool.available(PoolName::SANDBOX), Some(1), "{leg}");
            assert_eq!(!sandbox.exists(), removes, "{leg}: removed?");
        }
    }

    /// A removal job holds its slot while it runs. It gives the slot back when it
    /// returns, when it panics, and when it is dropped before it runs (a closed
    /// lane). The release wakes a queued waiter from a thread with no runtime.
    #[test]
    fn a_reclaim_job_releases_its_slot_however_it_ends() {
        use crate::engine::resource_pool::{Limit, Reservation, ResourcePool};
        use futures::FutureExt as _;
        use hplugin::provider::PoolName;
        let pool = ResourcePool::new([
            (PoolName::cpu(), Limit::Bounded(4_000_000)),
            (PoolName::sandbox(), Limit::Bounded(1)),
        ]);
        let slot = |pool: &Arc<ResourcePool>| -> Reservation {
            let mut grant = pool
                .acquire_with(&Default::default(), &[(PoolName::sandbox(), 1)])
                .expect("acquire")
                .now_or_never()
                .expect("granted at once")
                .expect("granted");
            grant.split_off(PoolName::SANDBOX).expect("slot")
        };

        // The request's count of removals that hold a slot. It decreases only
        // after the slot is released, however the job ends.
        let removals = PendingCounter::default();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let job = releasing(
            Box::new({
                let pool = Arc::clone(&pool);
                let seen = Arc::clone(&seen);
                move || {
                    *seen.lock().expect("lock") = pool.available(PoolName::SANDBOX);
                    Ok(())
                }
            }),
            Some(slot(&pool)),
            RemovalHold::default(),
            None,
        );
        // A run waits for the slot, parked in an executor on its own thread. Only
        // a wake from the job's release, on a third thread with no runtime, can
        // finish it. `parked` is set at its first `Pending`.
        let mut waiter = pool
            .acquire_with(&Default::default(), &[(PoolName::sandbox(), 1)])
            .expect("acquire");
        let parked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let waiting = std::thread::spawn({
            let parked = Arc::clone(&parked);
            move || {
                futures::executor::block_on(std::future::poll_fn(|cx| {
                    let polled = waiter.poll_unpin(cx);
                    if polled.is_pending() {
                        parked.store(true, Ordering::Release);
                    }
                    polled
                }))
            }
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while !parked.load(Ordering::Acquire) {
            assert!(!waiting.is_finished(), "granted while the slot is held");
            assert!(
                std::time::Instant::now() < deadline,
                "the waiter never parked"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!waiting.is_finished(), "the slot is held");
        std::thread::spawn(job)
            .join()
            .expect("no panic")
            .expect("job");
        assert_eq!(*seen.lock().expect("lock"), Some(0), "held during removal");
        while !waiting.is_finished() {
            assert!(
                std::time::Instant::now() < deadline,
                "the release never woke the parked waiter"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        let woken = waiting
            .join()
            .expect("no panic")
            .expect("woken by the release");
        drop(woken);

        let panics = releasing(
            Box::new(|| panic!("removal panicked")),
            Some(slot(&pool)),
            RemovalHold::default(),
            Some(Arc::clone(&removals)),
        );
        assert_eq!(removals.load(Ordering::Acquire), 1, "counted while queued");
        assert!(catch_unwind(AssertUnwindSafe(panics)).is_err());
        assert_eq!(pool.available(PoolName::SANDBOX), Some(1), "after a panic");
        assert_eq!(removals.load(Ordering::Acquire), 0, "after a panic");

        drop(releasing(
            Box::new(|| Ok(())),
            Some(slot(&pool)),
            RemovalHold::default(),
            Some(Arc::clone(&removals)),
        ));
        assert_eq!(pool.available(PoolName::SANDBOX), Some(1), "dropped unrun");
        assert_eq!(removals.load(Ordering::Acquire), 0, "dropped unrun");
    }

    /// A closed [`RemovalGate`] holds a removal, and so its slot, until it is
    /// opened. Dropping the gate opens it, so a test that fails with the gate
    /// closed does not park reclaim lane threads forever.
    #[test]
    fn a_removal_gate_holds_the_removal_and_its_slot_until_it_opens() {
        use crate::engine::resource_pool::{Limit, ResourcePool};
        use futures::FutureExt as _;
        use hplugin::provider::PoolName;
        let pool = ResourcePool::new([
            (PoolName::cpu(), Limit::Bounded(4_000_000)),
            (PoolName::sandbox(), Limit::Bounded(1)),
        ]);
        for by_drop in [false, true] {
            // Open and close it first: a gate that is closed again must hold.
            let gate = RemovalGate::closed();
            gate.open();
            gate.close();
            let mut grant = pool
                .acquire_with(&Default::default(), &[(PoolName::sandbox(), 1)])
                .expect("acquire")
                .now_or_never()
                .expect("granted at once")
                .expect("granted");
            let slot = grant.split_off(PoolName::SANDBOX).expect("slot");
            let ran = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let job = releasing(
                Box::new({
                    let ran = Arc::clone(&ran);
                    move || {
                        ran.store(true, Ordering::Release);
                        Ok(())
                    }
                }),
                Some(slot),
                RemovalHold {
                    gate: Some(gate.state()),
                    ..RemovalHold::default()
                },
                None,
            );
            let removing = std::thread::spawn(job);
            std::thread::sleep(Duration::from_millis(50));
            assert!(!removing.is_finished(), "by_drop={by_drop}: held");
            assert!(!ran.load(Ordering::Acquire), "by_drop={by_drop}: not run");
            assert_eq!(pool.available(PoolName::SANDBOX), Some(0), "slot held");
            if by_drop {
                drop(gate);
            } else {
                gate.open();
            }
            removing.join().expect("no panic").expect("job");
            assert!(ran.load(Ordering::Acquire), "by_drop={by_drop}: ran");
            assert_eq!(pool.available(PoolName::SANDBOX), Some(1), "released");
        }
    }

    /// A removal counts as pending from the moment it is queued, while the gate
    /// holds it and while it runs. The count returns to 0 once the removal has
    /// returned, has panicked, or was dropped before it ran.
    #[test]
    fn a_pending_removal_is_counted_until_it_returns() {
        use crate::engine::resource_pool::{Limit, ResourcePool};
        use futures::FutureExt as _;
        use hplugin::provider::PoolName;
        let pool = ResourcePool::new([
            (PoolName::cpu(), Limit::Bounded(4_000_000)),
            (PoolName::sandbox(), Limit::Bounded(2)),
        ]);
        let slot = || {
            pool.acquire_with(&Default::default(), &[(PoolName::sandbox(), 1)])
                .expect("acquire")
                .now_or_never()
                .expect("granted at once")
                .expect("granted")
                .split_off(PoolName::SANDBOX)
                .expect("slot")
        };
        assert_eq!(pool.removals_pending(), 0);
        let gate = RemovalGate::closed();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let job = releasing(
            Box::new({
                let pool = Arc::clone(&pool);
                let seen = Arc::clone(&seen);
                move || {
                    *seen.lock().expect("lock") = Some(pool.removals_pending());
                    Ok(())
                }
            }),
            Some(slot()),
            RemovalHold {
                gate: Some(gate.state()),
                ..RemovalHold::default()
            },
            None,
        );
        assert_eq!(pool.removals_pending(), 1, "queued");
        assert_eq!(pool.snapshot().main.removals_pending, 1, "in the snapshot");
        let removing = std::thread::spawn(job);
        std::thread::sleep(Duration::from_millis(50));
        assert!(!removing.is_finished(), "held by the gate");
        assert_eq!(pool.removals_pending(), 1, "held by the gate");
        gate.open();
        removing.join().expect("no panic").expect("job");
        assert_eq!(*seen.lock().expect("lock"), Some(1), "while removing");
        assert_eq!(pool.removals_pending(), 0, "after the removal");
        assert_eq!(pool.available(PoolName::SANDBOX), Some(2), "released");

        let panics = releasing(
            Box::new(|| panic!("removal panicked")),
            Some(slot()),
            RemovalHold::default(),
            None,
        );
        assert_eq!(pool.removals_pending(), 1);
        assert!(catch_unwind(AssertUnwindSafe(panics)).is_err());
        assert_eq!(pool.removals_pending(), 0, "after a panic");

        let unrun = releasing(
            Box::new(|| Ok(())),
            Some(slot()),
            RemovalHold::default(),
            None,
        );
        assert_eq!(pool.removals_pending(), 1);
        drop(unrun);
        assert_eq!(pool.removals_pending(), 0, "dropped unrun");
    }
}
