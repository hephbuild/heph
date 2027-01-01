//! The recorder: one OS thread per session that writes what the process does.
//!
//! Recording must never slow or fail the build. All a build task does to feed
//! the recorder is one `std::sync::mpsc` send: the channel is unbounded, the
//! thread does all the IO, and a recording failure only stops the recording.
//! The thread folds its own [`BuildState`], so `status.json` does not depend on
//! which view the command drew.
//!
//! Files (all `0600`, every fd `O_CLOEXEC`):
//!
//! - `events.ndjson`: through a `BufWriter`, flushed 250ms after the first
//!   unflushed byte and at exit; capped at [`EVENTS_CAP`] with a `Truncated`
//!   record, after which only `End`/`InflightWritten`, `RunLog`, the view records
//!   [`outlives_cap`] names, and `Log` records up to [`LOG_CEILING`] bytes of
//!   them, are appended.
//! - `status.json`: at most once a second and only when something changed,
//!   written to a temp file and renamed over.
//!
//! Shutdown: `End` is appended and flushed, then the final `status.json`
//! (carrying the exit) is written, and only then is the lock released. So "lock
//! free and no `End`" means exactly "crashed". The caller waits for that with a
//! timeout, never a bare `join`.
//!
//! Failure: the "stopped" latch is set *before* the single `warn!`, because
//! that `warn!` reaches the log tap, which would otherwise feed the recorder
//! that is failing. Then the thread drops its receiver, so every later send fails
//! at once and the backlog is freed. The thread must not panic: the process's
//! panic hook leaves raw mode under a live TUI.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use hcore::events::{BuildEvent, EventReceiver, now_unix_ms};
use tokio::sync::mpsc::error::TryRecvError;

use super::cleanup::{self, Retention};
use super::format::{
    ApprovalPrompt, ApprovalStanding, SessionEnd, SessionRecord, SessionRecordKind,
    SessionSnapshot, files,
};
use super::holder::{HolderNames, event_holder_pid};
use crate::tui::app::TUIAppView;
use crate::tui::progress::BuildState;

/// `events.ndjson` stops growing past this, except for the records a
/// viewer needs at the end and for `Log` records, up to [`LOG_CEILING`].
pub const EVENTS_CAP: u64 = 64 * 1024 * 1024;

/// How many bytes of `Log` records are written past [`EVENTS_CAP`]. A replay
/// after a full screen reads heph's own lines from disk, so they outlive the
/// cap; past this they are dropped, and the replay says how many it skipped.
pub const LOG_CEILING: u64 = 256 * 1024 * 1024;

/// Messages queued and not yet taken by the recorder past which it stops: a
/// disk slower than the event rate must not grow the process without bound.
pub const MAX_PENDING: usize = 500_000;

/// Delay from the first unflushed byte to its flush.
const FLUSH_EVERY: Duration = Duration::from_millis(250);
/// Minimum gap between two `status.json` writes.
const STATUS_EVERY: Duration = Duration::from_secs(1);
/// How long the exiting process waits for `End` to be written.
pub const FINISH_TIMEOUT: Duration = Duration::from_secs(3);

/// What the recorder thread is sent.
#[derive(Debug)]
enum Msg {
    Event(BuildEvent),
    Log {
        at_unix_ms: u64,
        seq: u64,
        level: &'static str,
        msg: String,
    },
    /// Flush everything received so far, then answer whether it reached the
    /// file. The channel is FIFO, so every record sent before this is ahead.
    Flush {
        ack: mpsc::SyncSender<bool>,
    },
    InflightWritten {
        at_unix_ms: u64,
    },
    /// A view record (`Label`, `Approval`, `Finished`, `Output`), or a
    /// `RunLog`: a session record the build itself did not emit.
    View {
        at_unix_ms: u64,
        kind: SessionRecordKind,
    },
    End {
        at_unix_ms: u64,
        exit_code: Option<i32>,
        panicked: bool,
        ack: mpsc::SyncSender<()>,
    },
}

/// State shared between the recorder thread and every sender.
#[derive(Debug)]
struct Shared {
    /// The failure latch. Once set, nothing is sent and the thread exits.
    stopped: AtomicBool,
    /// Messages sent and not yet received.
    pending: AtomicUsize,
    /// The owner finished the session: every later send is dropped, silently.
    finished: AtomicBool,
    /// The owner's `flock`, held until `End` is on disk. Here rather than on the
    /// thread so a recorder that stopped early still holds the session alive
    /// until the process finishes it.
    lock: Mutex<Option<File>>,
}

impl Shared {
    /// Latch the failure; whether this call latched it.
    fn latch(&self) -> bool {
        !self.stopped.swap(true, Ordering::AcqRel)
    }

    /// Latch the failure, then report it. The order matters: the report reaches
    /// the log tap, which must already see the latch.
    fn stop(&self, why: &str, error: Option<&io::Error>) {
        if self.latch() {
            match error {
                Some(error) => tracing::warn!(%error, "{why}; this run's session stops recording"),
                None => tracing::warn!("{why}; this run's session stops recording"),
            }
        }
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn release_lock(&self) {
        drop(
            self.lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
    }
}

const FELL_BEHIND: &str = "the session recorder fell more than 500000 records behind";

/// A recording stop latched by a send made inside a lock that a `warn!` must not
/// run under. Inside the log sink's, it would re-enter the sink and deadlock.
/// Its holder reports it once it has let go of the lock.
#[derive(Debug)]
#[must_use = "a latched stop is reported once, by its holder"]
pub struct StopNotice(&'static str);

impl StopNotice {
    /// The one `warn!` for this stop.
    pub fn report(self) {
        tracing::warn!("{}; this run's session stops recording", self.0);
    }
}

/// Why [`SessionTap::flush`] did not get the records to disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FlushFailed {
    /// The recording stopped, or the session finished.
    Stopped,
    /// The recorder did not answer in time.
    TimedOut,
}

impl std::fmt::Display for FlushFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Stopped => "the session's recording stopped",
            Self::TimedOut => "the session recorder did not flush in time",
        })
    }
}

/// A handle that feeds the recorder. Cheap to clone; every send is one channel
/// push and two atomics, and never blocks.
#[derive(Debug, Clone)]
pub struct SessionTap {
    tx: mpsc::Sender<Msg>,
    shared: Arc<Shared>,
}

impl SessionTap {
    /// Send `msg`; whether it was queued, and a stop this send latched, which
    /// the caller reports (see [`StopNotice`]).
    fn try_send(&self, msg: Msg) -> (bool, Option<StopNotice>) {
        if self.shared.is_stopped() || self.shared.finished.load(Ordering::Acquire) {
            return (false, None);
        }
        if self.shared.pending.fetch_add(1, Ordering::Relaxed) >= MAX_PENDING {
            self.shared.pending.fetch_sub(1, Ordering::Relaxed);
            let notice = self.shared.latch().then_some(StopNotice(FELL_BEHIND));
            return (false, notice);
        }
        if self.tx.send(msg).is_err() {
            // The thread is gone (stopped, or finished): nothing to undo but the
            // count.
            self.shared.pending.fetch_sub(1, Ordering::Relaxed);
            return (false, None);
        }
        (true, None)
    }

    fn send(&self, msg: Msg) {
        if let (_, Some(notice)) = self.try_send(msg) {
            notice.report();
        }
    }

    /// Record a build event, already folded into the view.
    pub fn event(&self, ev: BuildEvent) {
        self.send(Msg::Event(ev));
    }

    /// Record line `seq` of the log sink, a line the terminal showed. Called
    /// inside the sink's lock, so it never logs: a stop it latched comes back
    /// for the caller to report once it has let go.
    #[must_use = "a latched stop must be reported outside the sink's lock"]
    pub fn log(&self, seq: u64, level: &'static str, msg: String) -> Option<StopNotice> {
        self.try_send(Msg::Log {
            at_unix_ms: now_unix_ms(),
            seq,
            level,
            msg,
        })
        .1
    }

    /// Wait, at most `timeout`, until every record sent before this call is
    /// in `events.ndjson`. Fails at once when the recording stopped or the
    /// session finished: a caller must not wait on a recorder that is gone.
    pub fn flush(&self, timeout: Duration) -> Result<(), FlushFailed> {
        let (ack, acked) = mpsc::sync_channel(1);
        match self.try_send(Msg::Flush { ack }) {
            (true, _) => {}
            (false, notice) => {
                if let Some(notice) = notice {
                    notice.report();
                }
                return Err(FlushFailed::Stopped);
            }
        }
        match acked.recv_timeout(timeout) {
            Ok(true) => Ok(()),
            // `false`: the flush failed and stopped the recording. Disconnected:
            // the thread stopped before it got there.
            Ok(false) | Err(RecvTimeoutError::Disconnected) => Err(FlushFailed::Stopped),
            Err(RecvTimeoutError::Timeout) => Err(FlushFailed::TimedOut),
        }
    }

    /// Record what the terminal showed besides build events and log lines,
    /// so a viewer draws the same UI: a label change, the approval prompt,
    /// the teardown instant, a failure report. `at_unix_ms` is the instant
    /// it stands for (a `Finished`'s is the clock the summary used).
    pub fn view(&self, at_unix_ms: u64, kind: SessionRecordKind) {
        self.send(Msg::View { at_unix_ms, kind });
    }

    /// Record one step of an approval request. Called with the approval center
    /// locked, so it never logs: a stop it latched comes back for the caller to
    /// report after the unlock.
    #[must_use = "a latched stop must be reported outside the center's lock"]
    pub fn approval(&self, at_unix_ms: u64, kind: SessionRecordKind) -> Option<StopNotice> {
        self.try_send(Msg::View { at_unix_ms, kind }).1
    }

    /// Record that a run's live log was created, past the cap too.
    pub fn run_log(&self, record: hcore::session_record::RunLogRecord) {
        self.send(Msg::View {
            at_unix_ms: now_unix_ms(),
            kind: SessionRecordKind::RunLog(Box::new(record)),
        });
    }

    /// Record that `inflight.txt` was just rewritten.
    pub fn inflight_written(&self) {
        self.send(Msg::InflightWritten {
            at_unix_ms: now_unix_ms(),
        });
    }

    /// Whether the recording stopped on a failure.
    pub fn is_stopped(&self) -> bool {
        self.shared.is_stopped()
    }
}

/// The build-event receiver a backend consumes, with the session tap on its
/// receive side. Each event is moved to the recorder right after the view
/// folded it, so what is recorded is exactly what was folded.
///
/// It also resolves lock holders for the view. An event carrying a holder pid
/// not yet claimed waits, parked here, while [`HolderNames::resolve_blocking`]
/// scans the sessions directory on a thread of its own. It is folded once the
/// answer is in the shared cache. So the view names the session on the first
/// event that carries the pid and never does IO itself, and the reactor never
/// runs the scan. Each pid is scanned at most once (it is claimed before its
/// scan starts, and the answer is cached).
///
/// The wait is bounded by [`HOLDER_SCAN_WAIT`]: past it the event is folded
/// showing the pid, and the scan is left to finish on its own. It runs on a
/// detached thread rather than the blocking pool, because a runtime's shutdown
/// waits for its blocking tasks, and a hung `~/.heph` (NFS) would delay the
/// exit. The pid stays claimed, so later events do not scan for it again. A
/// late answer still reaches the cache and names the pid from then on.
#[derive(Debug)]
pub struct TappedReceiver {
    rx: EventReceiver,
    tap: Option<SessionTap>,
    holders: HolderNames,
    /// An event taken from `rx` whose holder is being resolved. Kept here,
    /// not in the `recv` future, so a `recv` dropped by a `select!` loses
    /// nothing: the next call picks it up first.
    parked: Option<Parked>,
}

/// How long the receiver holds an event for its holder's scan before folding
/// it with the pid alone.
pub(crate) const HOLDER_SCAN_WAIT: std::time::Duration = std::time::Duration::from_millis(200);

#[derive(Debug)]
struct Parked {
    ev: BuildEvent,
    /// Completes when the scan has stored its answer (or its thread is gone).
    /// `None` when the thread could not be started.
    resolving: Option<tokio::sync::oneshot::Receiver<()>>,
    /// When to stop waiting, fixed at parking so a dropped `recv` does not
    /// restart the clock.
    deadline: tokio::time::Instant,
}

/// Scan for `pid`'s session on a detached thread; the receiver completes once
/// the answer is cached.
fn spawn_scan(holders: HolderNames, pid: u32) -> Option<tokio::sync::oneshot::Receiver<()>> {
    let (done, resolving) = tokio::sync::oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("heph-holder-scan".to_owned())
        .spawn(move || {
            holders.resolve_blocking(pid);
            if done.send(()).is_err() {
                // The receiver gave up waiting: the answer is in the cache.
                tracing::trace!(pid, "a lock holder's session scan finished late");
            }
        });
    match spawned {
        Ok(_detached) => Some(resolving),
        Err(error) => {
            // The pid stays claimed and unnamed: the notice shows the pid.
            tracing::debug!(%error, "naming a lock holder's session");
            None
        }
    }
}

impl TappedReceiver {
    pub fn new(rx: EventReceiver, tap: Option<SessionTap>, holders: HolderNames) -> Self {
        Self {
            rx,
            tap,
            holders,
            parked: None,
        }
    }

    /// Await the next event, fold it with `apply`, record it. `None` once every
    /// sender is gone. Cancel-safe: an event is either still in the channel,
    /// parked here while its holder resolves, or folded and recorded in the
    /// poll that takes it out of the parking. A parked event waits at most
    /// [`HOLDER_SCAN_WAIT`] from when it was parked.
    pub async fn recv(&mut self, apply: impl FnOnce(&BuildEvent)) -> Option<()> {
        if self.parked.is_none() {
            let ev = self.rx.recv().await?;
            match event_holder_pid(&ev).filter(|pid| self.holders.claim(*pid)) {
                None => {
                    self.fold(ev, apply);
                    return Some(());
                }
                Some(pid) => {
                    self.parked = Some(Parked {
                        ev,
                        resolving: spawn_scan(self.holders.clone(), pid),
                        deadline: tokio::time::Instant::now() + HOLDER_SCAN_WAIT,
                    });
                }
            }
        }
        if let Some(Parked {
            resolving: Some(resolving),
            deadline,
            ..
        }) = self.parked.as_mut()
        {
            // A scan past its wait, or whose thread died, leaves the pid
            // unnamed: the notice falls back to the pid.
            if tokio::time::timeout_at(*deadline, resolving).await.is_err() {
                tracing::debug!("a lock holder's session scan is slow; showing the pid");
            }
        }
        if let Some(parked) = self.parked.take() {
            self.fold(parked.ev, apply);
        }
        Some(())
    }

    /// [`Self::recv`] without waiting. A parked event is folded first, named
    /// only if its scan already finished: this drain runs at teardown, where
    /// waiting on a scan would hold up the exit.
    pub fn try_recv(&mut self, apply: impl FnOnce(&BuildEvent)) -> Result<(), TryRecvError> {
        if let Some(parked) = self.parked.take() {
            self.fold(parked.ev, apply);
            return Ok(());
        }
        let ev = self.rx.try_recv()?;
        self.fold(ev, apply);
        Ok(())
    }

    /// [`Self::try_recv`] until nothing is queued: every event already sent
    /// is folded, none is waited for.
    pub fn drain(&mut self, mut apply: impl FnMut(&BuildEvent)) {
        while self.try_recv(&mut apply).is_ok() {}
    }

    /// Await the next event and only record it. For a backend that has stopped
    /// folding (the line backend, after its summary) but whose process still
    /// emits.
    pub async fn recv_record_only(&mut self) -> Option<()> {
        let ev = match self.parked.take() {
            Some(parked) => parked.ev,
            None => self.rx.recv().await?,
        };
        if let Some(tap) = &self.tap {
            tap.event(ev);
        }
        Some(())
    }

    fn fold(&self, ev: BuildEvent, apply: impl FnOnce(&BuildEvent)) {
        apply(&ev);
        if let Some(tap) = &self.tap {
            tap.event(ev);
        }
    }
}

/// What the run's view showed besides build events and log lines, recorded
/// when it changes so `heph session attach` draws it too: the label and the
/// approval prompt, then the teardown instant. The interactive backend reads
/// the view once per tick; a record goes out only on a change.
#[derive(Debug)]
pub(crate) struct ViewTap {
    tap: SessionTap,
    /// The label last recorded (`meta.json` holds the first).
    label: String,
    approval: Option<ApprovalPrompt>,
    standing: Option<ApprovalStanding>,
}

impl ViewTap {
    pub(crate) fn new(tap: SessionTap, view: &impl TUIAppView) -> Self {
        Self {
            tap,
            label: view.session_header().label,
            approval: None,
            standing: None,
        }
    }

    /// Record the label or approval prompt if either changed.
    pub(crate) fn observe(&mut self, view: &impl TUIAppView) {
        let label = view.session_header().label;
        if label != self.label {
            self.tap.view(
                now_unix_ms(),
                SessionRecordKind::Label {
                    label: label.clone(),
                },
            );
            self.label = label;
        }
        let approval = view.pending_approval();
        let standing = view.approval_standing();
        if approval != self.approval || standing != self.standing {
            self.tap.view(
                now_unix_ms(),
                SessionRecordKind::Approval {
                    prompt: approval.clone().map(Box::new),
                    standing,
                },
            );
            self.approval = approval;
            self.standing = standing;
        }
    }

    /// The TUI was torn down, its summary measured at `at_ms`: record what
    /// changed since the last tick, then `Finished`.
    pub(crate) fn finished(&mut self, view: &impl TUIAppView, at_ms: u64) {
        self.observe(view);
        self.tap.view(
            at_ms,
            SessionRecordKind::Finished {
                stopped: view.stopped(),
            },
        );
    }
}

/// A bug in the recorder, for the test that proves one does not fail the app.
/// Compiled out of every non-test build.
#[cfg(test)]
fn injected_panic() {
    panic!("injected recorder panic");
}

#[cfg(not(test))]
fn injected_panic() {}

/// View records written past the cap, like `End`, because a viewer of a
/// truncated session still needs them:
///
/// - `Finished`: when the summary was measured.
/// - `Output`: the failure report, once per run.
/// - `Label`: a change is one short line.
/// - `Approval`: a few short lines per gated target. They carry the sources its
///   notices are rendered again from, the standing Y/N decision, and its clear,
///   without which an earlier prompt would stay on a viewer's screen.
/// - `ApprovalRequested`, `ApprovalNoticeNotSaved`, `ApprovalDecided`: a few short
///   lines per gated target, the only record of what was approved.
/// - `RunLog`: one short line per run that writes anything, and the only way a
///   follower finds the log of a run that starts after the cap.
fn outlives_cap(kind: &SessionRecordKind) -> bool {
    match kind {
        SessionRecordKind::Finished { .. }
        | SessionRecordKind::Output { .. }
        | SessionRecordKind::Label { .. }
        | SessionRecordKind::RunLog(_)
        | SessionRecordKind::Approval { .. }
        | SessionRecordKind::ApprovalRequested(_)
        | SessionRecordKind::ApprovalNoticeNotSaved { .. }
        | SessionRecordKind::ApprovalDecided(_) => true,
        SessionRecordKind::Log { .. }
        | SessionRecordKind::End { .. }
        | SessionRecordKind::Truncated
        | SessionRecordKind::InflightWritten
        | SessionRecordKind::Unknown => false,
    }
}

/// Test-only fault injection. Always default outside tests.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Faults {
    /// Panic on the first event, as a bug in the recorder would.
    pub(crate) panic_on_event: bool,
    /// Fail to take the session's lock, as an NFS `ENOLCK` would.
    pub(crate) fail_lock: bool,
    /// [`EVENTS_CAP`] in its place, so a test reaches it with a few records.
    pub(crate) events_cap: Option<u64>,
    /// [`LOG_CEILING`] in its place.
    pub(crate) log_ceiling: Option<u64>,
    /// [`NOTICES_CAP`](super::approvals::NOTICES_CAP) in its place.
    pub(crate) notices_cap: Option<u64>,
}

/// What the recorder thread starts with.
pub(crate) struct RecorderStart {
    pub(crate) dir: PathBuf,
    /// The sessions root, cleaned before recording starts.
    pub(crate) root: PathBuf,
    pub(crate) lock: File,
    pub(crate) events: Box<dyn Write + Send>,
    pub(crate) retention: Retention,
    /// A private-sessions root to sweep of every ended session too.
    pub(crate) private_root: Option<PathBuf>,
    pub(crate) faults: Faults,
}

/// The owner's handle on a running recorder.
#[derive(Debug)]
pub struct Recorder {
    tap: SessionTap,
}

impl Recorder {
    /// Spawn the recorder thread. The caller has created the directory, written
    /// `meta.json` and taken the lock.
    pub(crate) fn spawn(start: RecorderStart) -> io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let shared = Arc::new(Shared {
            stopped: AtomicBool::new(false),
            pending: AtomicUsize::new(0),
            finished: AtomicBool::new(false),
            lock: Mutex::new(Some(start.lock)),
        });
        // The thread logs through the subscriber the spawner had: the global
        // one in the binary, a test's own in a test. Only a scoped one is
        // carried: the global one reaches the thread already, and a scoped
        // default takes every thread's tracing calls off their fast path
        // while it is set.
        let dispatch = hcore::blocking::has_scoped_default()
            .then(|| tracing::dispatcher::get_default(Clone::clone));
        let thread_shared = Arc::clone(&shared);
        let RecorderStart {
            dir,
            root,
            events,
            retention,
            private_root,
            faults,
            ..
        } = start;
        std::thread::Builder::new()
            .name("heph-session-recorder".to_owned())
            .spawn(move || {
                let _dispatch = dispatch.as_ref().map(hcore::blocking::set_default);
                match cleanup::cleanup(&root, SystemTime::now(), retention) {
                    Ok(report) if !report.removed.is_empty() => {
                        tracing::debug!(removed = report.removed.len(), "cleaned ended sessions");
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!(error = %e, "cannot clean ended sessions"),
                }
                // A killed `HEPH_NO_SESSION` run's directory: nobody else
                // reads it, so it goes whatever its age. Missing is normal.
                if let Some(private) = &private_root
                    && let Err(e) =
                        cleanup::cleanup(private, SystemTime::now(), super::private_retention())
                    && e.kind() != io::ErrorKind::NotFound
                {
                    tracing::debug!(error = %e, "cannot clean ended private sessions");
                }
                let mut thread = RecorderThread {
                    dir,
                    events: BufWriter::new(events),
                    events_bytes: 0,
                    events_cap: faults.events_cap.unwrap_or(EVENTS_CAP),
                    truncated: false,
                    log_bytes_past_cap: 0,
                    log_ceiling: faults.log_ceiling.unwrap_or(LOG_CEILING),
                    unflushed_since: None,
                    state: BuildState::new(),
                    end: None,
                    dirty: true,
                    last_status: None,
                    line: Vec::new(),
                    shared: thread_shared,
                    faults,
                };
                thread.run(&rx);
            })?;
        Ok(Self {
            tap: SessionTap { tx, shared },
        })
    }

    /// A tap feeding this recorder.
    pub fn tap(&self) -> SessionTap {
        self.tap.clone()
    }

    /// Write `End` and release the lock, waiting at most `timeout` for the
    /// recorder to say it did. Idempotent: only the first call does anything.
    ///
    /// If the recorder stopped, or does not answer in time, the lock is released
    /// here with no `End` on disk. A viewer reads that as a lost session, which
    /// is correct: its last records may be missing.
    pub fn finish(&self, exit_code: Option<i32>, panicked: bool, timeout: Duration) {
        let shared = &self.tap.shared;
        // From here every tap drops its sends: nothing may follow `End`.
        if shared.finished.swap(true, Ordering::AcqRel) {
            return;
        }
        if !shared.is_stopped() {
            let (ack, acked) = mpsc::sync_channel(1);
            // Counted like every other message: the thread uncounts each one
            // it receives, `End` included.
            shared.pending.fetch_add(1, Ordering::Relaxed);
            let sent = self
                .tap
                .tx
                .send(Msg::End {
                    at_unix_ms: now_unix_ms(),
                    exit_code,
                    panicked,
                    ack,
                })
                .is_ok();
            if !sent {
                shared.pending.fetch_sub(1, Ordering::Relaxed);
            }
            if sent {
                match acked.recv_timeout(timeout) {
                    Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
                    Err(RecvTimeoutError::Timeout) => tracing::debug!(
                        timeout_ms = u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                        "session recorder did not finish in time"
                    ),
                }
            }
        }
        shared.release_lock();
    }
}

struct RecorderThread {
    dir: PathBuf,
    events: BufWriter<Box<dyn Write + Send>>,
    events_bytes: u64,
    events_cap: u64,
    truncated: bool,
    /// Bytes of `Log` records written past the cap, at most `log_ceiling`.
    log_bytes_past_cap: u64,
    log_ceiling: u64,
    /// When the oldest unflushed byte was written.
    unflushed_since: Option<Instant>,
    state: BuildState,
    end: Option<SessionEnd>,
    /// The state changed since `status.json` was last written.
    dirty: bool,
    last_status: Option<Instant>,
    /// Reused serialization buffer.
    line: Vec<u8>,
    shared: Arc<Shared>,
    faults: Faults,
}

/// Whether the loop goes on.
enum Flow {
    Continue,
    Stop,
}

impl RecorderThread {
    fn run(&mut self, rx: &mpsc::Receiver<Msg>) {
        loop {
            if self.shared.is_stopped() {
                return;
            }
            if let Flow::Stop = self.tick() {
                return;
            }
            let msg = match self.next_deadline() {
                Some(at) => rx.recv_timeout(at.saturating_duration_since(Instant::now())),
                None => rx
                    .recv()
                    .map_err(|_disconnected| RecvTimeoutError::Disconnected),
            };
            match msg {
                Ok(msg) => {
                    self.shared.pending.fetch_sub(1, Ordering::Relaxed);
                    if let Flow::Stop = self.handle(msg, rx) {
                        return;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // Every tap dropped without an `End`: flush what there is and
                // stop. The lock stays with whoever finishes the session.
                Err(RecvTimeoutError::Disconnected) => {
                    if self.flush().is_ok() {
                        drop(self.write_status());
                    }
                    return;
                }
            }
        }
    }

    /// The next instant something is due: a flush or a status write.
    fn next_deadline(&self) -> Option<Instant> {
        let flush = self.unflushed_since.map(|t| t + FLUSH_EVERY);
        let status = self.dirty.then(|| {
            self.last_status
                .map_or_else(Instant::now, |t| t + STATUS_EVERY)
        });
        match (flush, status) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Do whatever is due.
    fn tick(&mut self) -> Flow {
        let now = Instant::now();
        if self.unflushed_since.is_some_and(|t| now >= t + FLUSH_EVERY)
            && let Err(e) = self.flush()
        {
            return self.fail("cannot write the session's events", &e);
        }
        if self.dirty
            && self.last_status.is_none_or(|t| now >= t + STATUS_EVERY)
            && let Err(e) = self.write_status()
        {
            return self.fail("cannot write the session's status", &e);
        }
        Flow::Continue
    }

    fn handle(&mut self, msg: Msg, rx: &mpsc::Receiver<Msg>) -> Flow {
        let written = match msg {
            Msg::Event(ev) => {
                if self.faults.panic_on_event {
                    injected_panic();
                }
                self.state.apply(&ev);
                self.dirty = true;
                self.append_capped(&ev)
            }
            Msg::Log {
                at_unix_ms,
                seq,
                level,
                msg,
            } => self.append_log(&SessionRecord::session(
                at_unix_ms,
                SessionRecordKind::Log {
                    level: level.to_owned(),
                    msg,
                    seq,
                },
            )),
            Msg::Flush { ack } => {
                let flushed = self.flush();
                // The asker may have timed out and gone.
                ack.send(flushed.is_ok()).unwrap_or_default();
                flushed
            }
            Msg::InflightWritten { at_unix_ms } => self
                .append(&SessionRecord::session(
                    at_unix_ms,
                    SessionRecordKind::InflightWritten,
                ))
                .and_then(|()| self.flush()),
            Msg::View { at_unix_ms, kind } if outlives_cap(&kind) => {
                if matches!(kind, SessionRecordKind::ApprovalRequested(_)) {
                    self.mark_approvals();
                }
                self.append(&SessionRecord::session(at_unix_ms, kind))
            }
            Msg::View { at_unix_ms, kind } => {
                self.append_capped(&SessionRecord::session(at_unix_ms, kind))
            }
            Msg::End {
                at_unix_ms,
                exit_code,
                panicked,
                ack,
            } => {
                self.end_session(rx, at_unix_ms, exit_code, panicked);
                // The finisher may have timed out and gone; nothing to tell it.
                ack.send(()).unwrap_or_default();
                return Flow::Stop;
            }
        };
        match written {
            Ok(()) => Flow::Continue,
            Err(e) => self.fail("cannot write the session's events", &e),
        }
    }

    /// Create [`files::HAS_APPROVALS`]. Without it the session is only kept for a
    /// shorter time, so a failure does not stop the recording.
    fn mark_approvals(&self) {
        use std::os::unix::fs::OpenOptionsExt as _;
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.dir.join(files::HAS_APPROVALS));
        if let Err(e) = created {
            tracing::debug!(error = %e, "cannot mark the session as having approvals");
        }
    }

    /// In this order: everything queued before `End`, `End`, the flush, the
    /// final status, the lock.
    fn end_session(
        &mut self,
        rx: &mpsc::Receiver<Msg>,
        at_unix_ms: u64,
        exit_code: Option<i32>,
        panicked: bool,
    ) {
        while let Ok(msg) = rx.try_recv() {
            self.shared.pending.fetch_sub(1, Ordering::Relaxed);
            // A second `End` cannot be queued: `finish` sends once.
            if let Flow::Stop = self.handle(msg, rx) {
                return;
            }
        }
        let end = SessionRecord::session(
            at_unix_ms,
            SessionRecordKind::End {
                exit_code,
                panicked,
            },
        );
        if let Err(e) = self.append(&end).and_then(|()| self.flush()) {
            self.fail("cannot write the session's end", &e);
            return;
        }
        self.end = Some(SessionEnd {
            at_unix_ms,
            exit_code,
            panicked,
        });
        if let Err(e) = self.write_status() {
            self.fail("cannot write the session's status", &e);
            return;
        }
        self.shared.release_lock();
    }

    fn fail(&self, why: &str, error: &io::Error) -> Flow {
        self.shared.stop(why, Some(error));
        Flow::Stop
    }

    /// Append a build event or log line, unless the cap is reached; the first
    /// record over it is replaced by `Truncated`.
    fn append_capped(&mut self, record: &impl serde::Serialize) -> io::Result<()> {
        if self.truncated {
            return Ok(());
        }
        if !self.encode(record) {
            return Ok(());
        }
        if self.over_cap() {
            return self.truncate();
        }
        self.write_line()
    }

    /// Append a `Log` record. Under the cap it is written like any record. Past
    /// the cap (after the `Truncated`) it is written while the `Log` bytes past
    /// the cap stay within the ceiling, then dropped. A replay counts the
    /// numbers it misses.
    fn append_log(&mut self, record: &SessionRecord) -> io::Result<()> {
        if !self.encode(record) {
            return Ok(());
        }
        if !self.truncated {
            if !self.over_cap() {
                return self.write_line();
            }
            // `truncate` reuses the line buffer: encode the Log again after.
            self.truncate()?;
            if !self.encode(record) {
                return Ok(());
            }
        }
        let len = u64::try_from(self.line.len()).unwrap_or(u64::MAX);
        let past = self.log_bytes_past_cap.saturating_add(len);
        if past > self.log_ceiling {
            // Latched: a shorter line after this one could still fit, but
            // writing it would leave a gap. The numbers on disk past the cap
            // must stay a prefix.
            self.log_bytes_past_cap = u64::MAX;
            return Ok(());
        }
        self.log_bytes_past_cap = past;
        self.write_line()
    }

    /// The encoded line would take the file past the cap.
    fn over_cap(&self) -> bool {
        let len = u64::try_from(self.line.len()).unwrap_or(u64::MAX);
        self.events_bytes.saturating_add(len) > self.events_cap
    }

    /// Write `Truncated` in place of the first record over the cap.
    fn truncate(&mut self) -> io::Result<()> {
        self.truncated = true;
        self.dirty = true;
        self.append(&SessionRecord::session(
            now_unix_ms(),
            SessionRecordKind::Truncated,
        ))
    }

    /// Append a record regardless of the cap (`End`, `Truncated`,
    /// `InflightWritten`, and what [`outlives_cap`] lets through: a viewer
    /// needs them).
    fn append(&mut self, record: &impl serde::Serialize) -> io::Result<()> {
        if !self.encode(record) {
            return Ok(());
        }
        self.write_line()
    }

    /// Serialize `record` into the line buffer. `false` (and nothing written)
    /// for a record that does not serialize, which no record type here does.
    fn encode(&mut self, record: &impl serde::Serialize) -> bool {
        self.line.clear();
        if let Err(e) = serde_json::to_writer(&mut self.line, record) {
            tracing::debug!(error = %e, "skipping an unserializable session record");
            return false;
        }
        self.line.push(b'\n');
        true
    }

    fn write_line(&mut self) -> io::Result<()> {
        self.events.write_all(&self.line)?;
        self.events_bytes = self
            .events_bytes
            .saturating_add(u64::try_from(self.line.len()).unwrap_or(u64::MAX));
        if self.unflushed_since.is_none() {
            self.unflushed_since = Some(Instant::now());
        }
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.unflushed_since = None;
        self.events.flush()
    }

    fn write_status(&mut self) -> io::Result<()> {
        let mut snapshot: SessionSnapshot =
            self.state.snapshot_capped(super::format::STATUS_LIST_CAP);
        snapshot.truncated = self.truncated;
        snapshot.end = self.end.clone();
        write_atomically(&self.dir, files::STATUS, &snapshot)?;
        self.dirty = false;
        self.last_status = Some(Instant::now());
        Ok(())
    }
}

/// Write `value` as JSON to `dir/name` through a `0600` temp file renamed over
/// it, so a reader sees the old file or the new one, never half of one.
///
/// Encoded into memory first: serde_json writes token by token, so writing
/// straight into the file would cost one `write(2)` per token.
pub(crate) fn write_atomically(
    dir: &Path,
    name: &str,
    value: &impl serde::Serialize,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    write_bytes_atomically(dir, name, &bytes)
}

/// [`write_atomically`] for bytes already encoded, or not JSON
/// (`inflight.txt`).
pub fn write_bytes_atomically(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    io::Write::write_all(tmp.as_file_mut(), bytes)?;
    tmp.persist(dir.join(name)).map_err(|e| e.error)?;
    Ok(())
}
