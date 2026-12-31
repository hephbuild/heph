//! This workspace's heph sessions, in the editor (docs/LSP.md, "Sessions").
//!
//! A poller on its own thread reads the sessions through [`LspSessions`] on a
//! timer and sends the loop a view: the live sessions of this workspace. The
//! loop turns each view into `$/progress` ([`Progress`]). The poller only
//! reads: nothing here writes into a session directory, and nothing read here
//! reaches anything but progress items and `heph/sessions`.

use anyhow::Context as _;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use lsp_server::{Message, Notification, Request, RequestId};
use lsp_types::{
    NumberOrString, ProgressParams, ProgressParamsValue, WorkDoneProgress, WorkDoneProgressBegin,
    WorkDoneProgressCreateParams, WorkDoneProgressEnd, WorkDoneProgressReport,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

/// The poll interval while a session of this workspace is live and the
/// window is focused.
pub const LIVE_INTERVAL: Duration = Duration::from_secs(1);
/// The poll interval otherwise. An unfocused window that shows no session is
/// not polled for.
pub const IDLE_INTERVAL: Duration = Duration::from_secs(5);
/// How long after its last read an ended or unreadable session of this
/// workspace is read again, although neither its files nor its lock say it
/// changed. Both signals can miss a change: a failed probe reads as not held,
/// and a stamp may not move. This limits how long such a change stays hidden.
/// The cost is one read (`meta.json`, `status.json`) per such session every
/// 30s. Sessions read in the same poll are all due again in the same poll.
/// Another workspace's session is never read again.
pub const STALE_REREAD: Duration = Duration::from_secs(30);

/// How the LSP reads heph sessions: the binary's implementation over
/// `SessionSource` (`crates/tui`), which this crate does not depend on.
/// Synchronous: the implementation holds the runtime handle it needs. Every
/// method only reads.
pub trait LspSessions: Send + Sync + std::fmt::Debug {
    /// The rows of `heph session list --json` for the sessions `workspace`
    /// [matches](WorkspaceRoot::matches), built by the list command's own
    /// row builder.
    fn list(&self, workspace: &WorkspaceRoot) -> anyhow::Result<Vec<Value>>;

    /// Every recorded session, with what a stat of its files says. Reads no
    /// file and probes no lock: a poll costs a stat per finished session.
    fn stat(&self) -> anyhow::Result<Vec<SessionStat>>;

    /// Whether session `id`'s owner holds its lock (the session source's own
    /// probe). Asked only of a session that the last read found not live or
    /// could not read, and never of one known to be another workspace's. The
    /// lock can change while no file does: a session may be read after its
    /// `meta.json` was written but before its owner took the lock. The probe
    /// is what gets it read again once the lock is held. A probe that fails
    /// answers `false`: the session is still read again after
    /// [`STALE_REREAD`].
    fn lock_held(&self, id: &str) -> bool;

    /// One session, read. `None`: it is gone, or has no readable `meta.json`
    /// yet.
    fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>>;
}

/// One session's files as a stat sees them: a session whose stamp is
/// unchanged since a read that found it ended is not read again, unless its
/// lock was taken since or [`STALE_REREAD`] has passed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStat {
    pub id: String,
    pub meta: Option<FileStamp>,
    pub status: Option<FileStamp>,
}

/// A file's modification time and length.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

/// One session, as the editor shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspSession {
    pub id: String,
    /// The workspace it ran in, as `meta.json` records it.
    pub workspace_root: Option<String>,
    /// Its owner holds the lock and has not written its end, and its
    /// `status.json`, when there is one, reads. A session whose owner died
    /// without an end (crashed, killed) is not live.
    pub live: bool,
    /// The command line it runs (`heph run //go/payments:test`).
    pub title: String,
    /// `None` before its first `status.json`.
    pub counts: Option<SessionCounts>,
    /// The target it is on (its oldest running one), when any.
    pub now: Option<String>,
}

/// How far a session got: `heph session list --json`'s `progress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCounts {
    pub done: u64,
    pub total: Option<u64>,
    pub total_complete: bool,
}

/// What the poller waits with, and its clock. [`SessionTimer::default`] is
/// the real clock; a test takes [`SessionTimer::manual`] and decides when
/// each wait elapses.
#[derive(Clone, Debug, Default)]
pub struct SessionTimer(Option<Arc<ManualTimer>>);

impl SessionTimer {
    /// A timer whose waits elapse only on [`ManualTimer::elapse`], and whose
    /// clock moves only by the waits that elapsed.
    pub fn manual() -> (SessionTimer, Arc<ManualTimer>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let manual = Arc::new(ManualTimer {
            waits: Mutex::new(std::collections::VecDeque::new()),
            changed: Condvar::new(),
            elapse_tx: tx,
            elapse_rx: rx,
            start: Instant::now(),
            elapsed: Mutex::new(Duration::ZERO),
        });
        (SessionTimer(Some(Arc::clone(&manual))), manual)
    }

    /// Now: the real clock's, or the manual timer's start plus every timeout
    /// it elapsed (a wait a command ended moves it by nothing).
    fn now(&self) -> Instant {
        match &self.0 {
            None => Instant::now(),
            Some(manual) => {
                manual.start
                    + *manual
                        .elapsed
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
            }
        }
    }

    /// Wait up to `timeout` (`None`: no timeout) for a command.
    fn wait(&self, commands: &Receiver<PollCommand>, timeout: Option<Duration>) -> Waited {
        let Some(manual) = &self.0 else {
            return match timeout {
                Some(t) => match commands.recv_timeout(t) {
                    Ok(c) => Waited::Command(c),
                    Err(RecvTimeoutError::Timeout) => Waited::Elapsed,
                    Err(RecvTimeoutError::Disconnected) => Waited::Closed,
                },
                None => commands.recv().map_or(Waited::Closed, Waited::Command),
            };
        };
        manual.record(timeout);
        // No timeout: only a command ends the wait.
        let never = crossbeam_channel::never();
        let elapse = if timeout.is_some() {
            &manual.elapse_rx
        } else {
            &never
        };
        crossbeam_channel::select! {
            recv(commands) -> c => c.map_or(Waited::Closed, Waited::Command),
            recv(elapse) -> _ => {
                if let Some(t) = timeout {
                    *manual.elapsed.lock().unwrap_or_else(PoisonError::into_inner) += t;
                }
                Waited::Elapsed
            },
        }
    }
}

/// The test side of [`SessionTimer::manual`].
#[derive(Debug)]
pub struct ManualTimer {
    /// Each wait the poller started, oldest first, until a test takes it.
    waits: Mutex<std::collections::VecDeque<Option<Duration>>>,
    changed: Condvar,
    elapse_tx: Sender<()>,
    elapse_rx: Receiver<()>,
    /// The clock's zero.
    start: Instant,
    /// The timeouts of the waits that elapsed, summed: how far the clock
    /// moved since `start`.
    elapsed: Mutex<Duration>,
}

impl ManualTimer {
    fn record(&self, timeout: Option<Duration>) {
        self.waits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_back(timeout);
        self.changed.notify_all();
    }

    /// The next wait the poller started, in order: `Some(None)` is a wait
    /// with no timeout (unfocused, no session shown). `None` if none starts
    /// within `within`.
    pub fn next_wait(&self, within: Duration) -> Option<Option<Duration>> {
        let deadline = std::time::Instant::now() + within;
        let mut waits = self.waits.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(w) = waits.pop_front() {
                return Some(w);
            }
            let left = deadline.checked_duration_since(std::time::Instant::now())?;
            waits = self
                .changed
                .wait_timeout(waits, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// End the poller's current timed wait.
    pub fn elapse(&self) {
        // The poller is gone: nothing waits.
        let _sent = self.elapse_tx.send(());
    }
}

/// What the loop tells the poller.
#[derive(Debug)]
pub(crate) enum PollCommand {
    /// `heph/windowFocus`.
    Focus(bool),
}

enum Waited {
    Command(PollCommand),
    Elapsed,
    Closed,
}

/// What one poll sends the loop.
#[derive(Debug, Default)]
pub(crate) struct SessionView {
    /// The live sessions of this workspace, sorted by id.
    pub(crate) live: Vec<LspSession>,
    /// The sessions read before and no longer listed: their directories are
    /// gone, so their ids never come back.
    pub(crate) removed: Vec<String>,
}

/// How long [`Poller::stop`] waits for the poller thread before leaving it
/// behind. A poll is a stat per session and a read of the live ones:
/// milliseconds. A thread still polling after this is stuck in a filesystem
/// call (a hung network mount) that nothing here can interrupt. LSP shutdown
/// must not wait on it: an editor kills a server that does not exit, or hangs
/// with it. The stuck thread ends when the process exits.
const STOP_TIMEOUT: Duration = Duration::from_secs(1);

/// The poller thread and the loop's ends of its channels.
pub(crate) struct Poller {
    commands: Option<Sender<PollCommand>>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Never sent on: disconnects when the thread's closure ends, returned
    /// or unwound, so [`Poller::stop`] can wait for it with a timeout.
    finished: Receiver<()>,
    pub(crate) views: Receiver<SessionView>,
}

impl Poller {
    /// Start polling `sessions` for the live sessions of `root`.
    pub(crate) fn start(
        sessions: Arc<dyn LspSessions>,
        root: WorkspaceRoot,
        timer: SessionTimer,
        intervals: (Duration, Duration),
    ) -> anyhow::Result<Poller> {
        let (commands, command_rx) = crossbeam_channel::unbounded();
        let (view_tx, views) = crossbeam_channel::unbounded();
        let (finished_tx, finished) = crossbeam_channel::bounded::<()>(0);
        let thread = std::thread::Builder::new()
            .name("heph-lsp-sessions".to_owned())
            .spawn(move || {
                // Dropped when this closure ends, however it ends.
                let _finished = finished_tx;
                poll_loop(&*sessions, root, &timer, intervals, &command_rx, &view_tx);
            })
            .context("starting the session poller")?;
        Ok(Poller {
            commands: Some(commands),
            thread: Some(thread),
            finished,
            views,
        })
    }

    pub(crate) fn send(&self, command: PollCommand) {
        if let Some(c) = &self.commands {
            // The poller is gone (stopped, or it panicked): nothing to tell.
            let _sent = c.send(command);
        }
    }

    /// Stop polling: drop the command sender, so the poller returns at its
    /// next wait, and join it. If it has not returned within
    /// [`STOP_TIMEOUT`], detach it instead. Stopping always completes.
    pub(crate) fn stop(&mut self) {
        self.commands = None;
        let Some(t) = self.thread.take() else {
            return;
        };
        match self.finished.recv_timeout(STOP_TIMEOUT) {
            Err(RecvTimeoutError::Timeout) => {
                tracing::warn!(
                    timeout = ?STOP_TIMEOUT,
                    "the session poller did not stop; leaving it behind"
                );
            }
            // Its end dropped: the thread is returning, so this join is
            // immediate.
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                if t.join().is_err() {
                    tracing::warn!("the session poller panicked");
                }
            }
        }
    }
}

impl Drop for Poller {
    fn drop(&mut self) {
        self.stop();
    }
}

fn poll_loop(
    sessions: &dyn LspSessions,
    root: WorkspaceRoot,
    timer: &SessionTimer,
    (live_interval, idle_interval): (Duration, Duration),
    commands: &Receiver<PollCommand>,
    views: &Sender<SessionView>,
) {
    let mut state = PollState::new(root);
    let mut sent: Vec<LspSession> = Vec::new();
    let mut focused = true;
    loop {
        let view = state.poll_at(sessions, timer.now());
        if view.live != sent || !view.removed.is_empty() {
            sent.clone_from(&view.live);
            if views.send(view).is_err() {
                return;
            }
        }
        // Wait for the next poll: the interval, or a regained focus.
        loop {
            let timeout = if focused {
                Some(if sent.is_empty() {
                    idle_interval
                } else {
                    live_interval
                })
            } else {
                // An unfocused window can still be on screen: an item it
                // shows must get its `end`. Not `sent`, which a failed
                // listing empties: that one is retried.
                state.any_live().then_some(idle_interval)
            };
            match timer.wait(commands, timeout) {
                Waited::Elapsed => break,
                Waited::Closed => return,
                Waited::Command(PollCommand::Focus(f)) => {
                    let regained = f && !focused;
                    focused = f;
                    if regained {
                        break;
                    }
                }
            }
        }
    }
}

/// What the poller remembers of a session between polls: its stat at the
/// last read, when that was, whether its lock was held then, and what that
/// read found.
struct Known {
    stat: SessionStat,
    /// When it was last read, on the poller's clock: an ended or unreadable
    /// session is read again [`STALE_REREAD`] after it.
    read_at: Instant,
    /// The lock was held when it was last read, as far as the poller knows:
    /// `false` when that read was not preceded by a probe (a new session, or
    /// one live at its read before), so a held lock reads it once more.
    lock_held: bool,
    read: Read,
}

/// What a session's last read found.
enum Read {
    /// Its `workspace_root` is another workspace's: never read again.
    Foreign,
    /// Its `workspace_root` is this workspace's.
    Ours { live: bool },
    /// Nothing readable: no `meta.json` yet, a torn file, or removed after
    /// the stat. Read again once its files change.
    Unreadable,
}

/// The LSP's workspace root, as both the poller and `heph/sessions` match a
/// session's recorded `workspace_root` against it: the one match, so the
/// progress items and the request never disagree about which sessions are
/// this workspace's.
#[derive(Debug, Clone)]
pub struct WorkspaceRoot {
    /// As given.
    given: String,
    /// `given` with every symlink resolved, or as given when it cannot be.
    canonical: PathBuf,
    /// Whether each other recorded root resolved to `canonical`, so a root is
    /// resolved once (a stat per component, on whichever thread asks: the
    /// loop's for `heph/sessions`), not on every request. Shared by the
    /// clones the poller and the loop hold, and cleared when it reaches
    /// [`RESOLVED_CAP`]: a root resolved again after that costs time only.
    resolved: Arc<Mutex<HashMap<String, bool>>>,
    /// How a recorded root is resolved: [`canonical`], or a test's counter.
    resolve: fn(&str) -> PathBuf,
}

/// The most recorded roots [`WorkspaceRoot`] remembers: far more than the
/// workspaces one machine runs heph in.
const RESOLVED_CAP: usize = 1024;

/// `path` with every symlink resolved, or `path` itself when it cannot be
/// (gone, unreadable): a root that no longer resolves still matches its own
/// spelling.
fn canonical(path: &str) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| PathBuf::from(path))
}

impl WorkspaceRoot {
    /// `root`, canonicalized once.
    pub fn new(root: &str) -> WorkspaceRoot {
        WorkspaceRoot::with_resolver(root, canonical)
    }

    fn with_resolver(root: &str, resolve: fn(&str) -> PathBuf) -> WorkspaceRoot {
        WorkspaceRoot {
            given: root.to_owned(),
            canonical: resolve(root),
            resolved: Arc::default(),
            resolve,
        }
    }

    /// The root as given.
    pub fn as_str(&self) -> &str {
        &self.given
    }

    /// `recorded` (a session's `workspace_root`) names this workspace: the
    /// same spelling, or the same directory once both sides' symlinks are
    /// resolved, so a workspace opened through a symlink matches a session
    /// recorded under the real path, and the other way round. Each distinct
    /// `recorded` is resolved once.
    pub fn matches(&self, recorded: &str) -> bool {
        if recorded == self.given {
            return true;
        }
        if let Some(&ours) = self.resolved().get(recorded) {
            return ours;
        }
        // Outside the lock: a resolve stuck on a hung mount holds up only
        // its own caller.
        let ours = (self.resolve)(recorded) == self.canonical;
        let mut resolved = self.resolved();
        if resolved.len() >= RESOLVED_CAP {
            resolved.clear();
        }
        resolved.insert(recorded.to_owned(), ours);
        ours
    }

    fn resolved(&self) -> std::sync::MutexGuard<'_, HashMap<String, bool>> {
        self.resolved.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The poller's cache: each session's `workspace_root`, read once per id,
/// and whether it was live.
pub(crate) struct PollState {
    root: WorkspaceRoot,
    known: HashMap<String, Known>,
}

impl PollState {
    pub(crate) fn new(root: WorkspaceRoot) -> PollState {
        PollState {
            root,
            known: HashMap::new(),
        }
    }

    fn is_ours(&self, workspace_root: Option<&str>) -> bool {
        workspace_root.is_some_and(|w| self.root.matches(w))
    }

    /// Whether a session of this workspace was live at its last read: one is
    /// shown, or would be had the last listing not failed.
    fn any_live(&self) -> bool {
        self.known
            .values()
            .any(|k| matches!(k.read, Read::Ours { live: true }))
    }

    /// [`PollState::poll_at`] on the real clock.
    #[cfg(test)]
    pub(crate) fn poll(&mut self, sessions: &dyn LspSessions) -> SessionView {
        self.poll_at(sessions, Instant::now())
    }

    /// The live sessions of this workspace, sorted by id, at `now` on the
    /// poller's clock. Also reports each session read before and no longer
    /// listed.
    ///
    /// Stats every session. Reads each one that is new or was live. Reads an
    /// ended or unreadable one again only when its files changed, its lock was
    /// taken, or its last read is [`STALE_REREAD`] old. Only the locks of
    /// ended and unreadable sessions are probed. Another workspace's session
    /// is read once and never probed.
    pub(crate) fn poll_at(&mut self, sessions: &dyn LspSessions, now: Instant) -> SessionView {
        let stats = match sessions.stat() {
            Ok(s) => s,
            // Nothing listed, but nothing known to be removed either: a
            // failed listing forgets no session.
            Err(e) => {
                tracing::debug!(error = %format!("{e:#}"), "listing sessions for the editor");
                return SessionView::default();
            }
        };
        let present: HashSet<&str> = stats.iter().map(|s| s.id.as_str()).collect();
        let mut removed = Vec::new();
        self.known.retain(|id, _| {
            let listed = present.contains(id.as_str());
            if !listed {
                removed.push(id.clone());
            }
            listed
        });
        let mut view = Vec::new();
        for stat in &stats {
            let lock_held = match self.known.get_mut(&stat.id) {
                // New, or live at its last read: read whatever its lock says.
                None => false,
                Some(known) => match known.read {
                    Read::Foreign => continue,
                    Read::Ours { live: true } => false,
                    // Probed before the read, so a lock taken after the probe
                    // still differs at the next one.
                    Read::Ours { live: false } | Read::Unreadable => {
                        let held = sessions.lock_held(&stat.id);
                        // The files are unchanged, and the lock was held at
                        // the last read or is not held (so not live): another
                        // read would find the same. An old read is repeated
                        // anyway, for a change that both signals missed (a
                        // failed probe, a stamp that did not move).
                        let fresh = now.saturating_duration_since(known.read_at) < STALE_REREAD;
                        if fresh && known.stat == *stat && (known.lock_held || !held) {
                            known.lock_held = held;
                            continue;
                        }
                        held
                    }
                },
            };
            let read = match sessions.snapshot(&stat.id) {
                Ok(Some(s)) => {
                    if !self.is_ours(s.workspace_root.as_deref()) {
                        Read::Foreign
                    } else {
                        let live = s.live;
                        if live {
                            view.push(s);
                        }
                        Read::Ours { live }
                    }
                }
                // Gone meanwhile (the next stat drops it), or not readable
                // yet: read again once its files change.
                Ok(None) => Read::Unreadable,
                Err(e) => {
                    tracing::debug!(session = %stat.id, error = %format!("{e:#}"), "skipping session");
                    Read::Unreadable
                }
            };
            self.known.insert(
                stat.id.clone(),
                Known {
                    stat: stat.clone(),
                    read_at: now,
                    lock_held,
                    read,
                },
            );
        }
        view.sort_by(|a, b| a.id.cmp(&b.id));
        SessionView {
            live: view,
            removed,
        }
    }
}

/// The `$/progress` items of the live sessions, one token per session.
pub(crate) struct Progress {
    shown: HashMap<String, (NumberOrString, LspSession)>,
    /// Tokens already used, per session id, so a session shown again after
    /// its end (its `status.json` read again) never reuses one. Kept until
    /// the session is no longer listed.
    generations: HashMap<String, u32>,
}

impl Progress {
    pub(crate) fn new() -> Progress {
        Progress {
            shown: HashMap::new(),
            generations: HashMap::new(),
        }
    }

    /// The messages that move the editor from what it shows to `view`:
    /// `create` and `begin` for a new session, `report` for a changed one,
    /// `end` for one no longer live. `request_id` names each `create`.
    pub(crate) fn update(
        &mut self,
        view: SessionView,
        mut request_id: impl FnMut() -> RequestId,
    ) -> Vec<Message> {
        let SessionView {
            live: view,
            removed,
        } = view;
        for id in &removed {
            self.generations.remove(id);
        }
        let mut out = Vec::new();
        let ids: HashSet<&str> = view.iter().map(|s| s.id.as_str()).collect();
        let gone: Vec<String> = self
            .shown
            .keys()
            .filter(|id| !ids.contains(id.as_str()))
            .cloned()
            .collect();
        for id in gone {
            if let Some((token, _)) = self.shown.remove(&id) {
                out.push(progress(
                    token,
                    WorkDoneProgress::End(WorkDoneProgressEnd::default()),
                ));
            }
        }
        for s in view {
            match self.shown.get_mut(&s.id) {
                Some((_, shown)) if *shown == s => {}
                Some((token, shown)) => {
                    out.push(progress(
                        token.clone(),
                        WorkDoneProgress::Report(WorkDoneProgressReport {
                            cancellable: Some(false),
                            message: Some(message(&s)),
                            percentage: percentage(&s),
                        }),
                    ));
                    *shown = s;
                }
                None => {
                    let generation = self.generations.entry(s.id.clone()).or_insert(0);
                    let token = NumberOrString::String(match *generation {
                        0 => format!("heph/session/{}", s.id),
                        n => format!("heph/session/{}/{n}", s.id),
                    });
                    *generation += 1;
                    out.push(Message::Request(Request::new(
                        request_id(),
                        "window/workDoneProgress/create".to_owned(),
                        WorkDoneProgressCreateParams {
                            token: token.clone(),
                        },
                    )));
                    out.push(progress(
                        token.clone(),
                        WorkDoneProgress::Begin(WorkDoneProgressBegin {
                            title: s.title.clone(),
                            cancellable: Some(false),
                            message: Some(message(&s)),
                            percentage: percentage(&s),
                        }),
                    ));
                    self.shown.insert(s.id.clone(), (token, s));
                }
            }
        }
        out
    }
}

fn progress(token: NumberOrString, value: WorkDoneProgress) -> Message {
    Message::Notification(Notification::new(
        "$/progress".to_owned(),
        ProgressParams {
            token,
            value: ProgressParamsValue::WorkDone(value),
        },
    ))
}

/// `34/120 · //go/payments:build_test`: the counts as `heph session list`'s
/// PROGRESS column writes them, then the target it is on.
fn message(s: &LspSession) -> String {
    let mut m = match s.counts {
        Some(SessionCounts {
            done,
            total: Some(total),
            total_complete,
        }) => format!("{done}/{}{total}", if total_complete { "" } else { "~" }),
        Some(SessionCounts { done, .. }) => format!("{done} done"),
        None => "starting".to_owned(),
    };
    if let Some(now) = &s.now {
        m.push_str(" · ");
        m.push_str(now);
    }
    m
}

/// Only once the total is complete: a provisional one would move backwards.
fn percentage(s: &LspSession) -> Option<u32> {
    let c = s.counts?;
    let total = c.total.filter(|_| c.total_complete)?;
    if total == 0 {
        return Some(100);
    }
    u32::try_from(c.done.min(total).saturating_mul(100) / total).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn live(id: &str, counts: Option<SessionCounts>) -> LspSession {
        LspSession {
            id: id.to_owned(),
            workspace_root: Some("/w".to_owned()),
            live: true,
            title: "heph run //a:b".to_owned(),
            counts,
            now: Some("//a:c".to_owned()),
        }
    }

    #[test]
    fn percentage_only_once_the_total_is_complete() {
        let mut c = SessionCounts {
            done: 34,
            total: Some(120),
            total_complete: false,
        };
        assert_eq!(percentage(&live("a", Some(c))), None);
        assert_eq!(message(&live("a", Some(c))), "34/~120 · //a:c");
        c.total_complete = true;
        assert_eq!(percentage(&live("a", Some(c))), Some(28));
        assert_eq!(message(&live("a", Some(c))), "34/120 · //a:c");
        c.total = Some(0);
        c.done = 0;
        assert_eq!(percentage(&live("a", Some(c))), Some(100));
        assert_eq!(percentage(&live("a", None)), None);
    }

    fn shown(live: Vec<LspSession>) -> SessionView {
        SessionView {
            live,
            removed: Vec::new(),
        }
    }

    #[test]
    fn a_session_shown_again_gets_a_new_token() {
        let mut p = Progress::new();
        let mut n = 0;
        let mut next = || {
            n += 1;
            RequestId::from(n)
        };
        let begun = p.update(shown(vec![live("a", None)]), &mut next);
        assert_eq!(begun.len(), 2, "create, begin");
        let ended = p.update(shown(Vec::new()), &mut next);
        assert_eq!(ended.len(), 1, "end");
        let again = p.update(shown(vec![live("a", None)]), &mut next);
        let Message::Request(create) = &again[0] else {
            panic!("create first: {again:?}");
        };
        assert_eq!(create.params["token"], "heph/session/a/1");
    }

    /// Answers a stat listing the sessions in `listed`, each unreadable.
    #[derive(Debug)]
    struct Listed(Mutex<Vec<&'static str>>);

    impl LspSessions for Listed {
        fn list(&self, _workspace: &WorkspaceRoot) -> anyhow::Result<Vec<Value>> {
            Ok(Vec::new())
        }

        fn stat(&self) -> anyhow::Result<Vec<SessionStat>> {
            let listed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
            Ok(listed
                .iter()
                .map(|id| SessionStat {
                    id: (*id).to_owned(),
                    meta: None,
                    status: None,
                })
                .collect())
        }

        fn lock_held(&self, _id: &str) -> bool {
            true
        }

        fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>> {
            Ok(Some(live(id, None)))
        }
    }

    /// One session `a` of workspace `root`, whose files never change: it is
    /// live exactly while `held` (its lock) and not `ended`, as the real
    /// source reads it.
    #[derive(Debug)]
    struct OneSession {
        root: String,
        held: Mutex<bool>,
        /// Its end is written (the lock may still be held).
        ended: Mutex<bool>,
        /// Every probe fails, and so answers not held.
        probe_fails: Mutex<bool>,
        snapshots: Mutex<usize>,
        probes: Mutex<usize>,
    }

    impl OneSession {
        fn new(root: &str) -> OneSession {
            OneSession {
                root: root.to_owned(),
                held: Mutex::new(true),
                ended: Mutex::new(false),
                probe_fails: Mutex::new(false),
                snapshots: Mutex::new(0),
                probes: Mutex::new(0),
            }
        }

        fn set_held(&self, held: bool) {
            *self.held.lock().unwrap_or_else(PoisonError::into_inner) = held;
        }

        fn probes(&self) -> usize {
            *self.probes.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn held(&self) -> bool {
            *self.held.lock().unwrap_or_else(PoisonError::into_inner)
        }

        fn snapshots(&self) -> usize {
            *self
                .snapshots
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
        }
    }

    impl LspSessions for OneSession {
        fn list(&self, _workspace: &WorkspaceRoot) -> anyhow::Result<Vec<Value>> {
            Ok(Vec::new())
        }

        fn stat(&self) -> anyhow::Result<Vec<SessionStat>> {
            let file = Some(FileStamp {
                modified: None,
                len: 1,
            });
            Ok(vec![SessionStat {
                id: "a".to_owned(),
                meta: file,
                status: file,
            }])
        }

        fn lock_held(&self, _id: &str) -> bool {
            *self.probes.lock().unwrap_or_else(PoisonError::into_inner) += 1;
            !*self
                .probe_fails
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                && self.held()
        }

        fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>> {
            *self
                .snapshots
                .lock()
                .unwrap_or_else(PoisonError::into_inner) += 1;
            Ok(Some(LspSession {
                workspace_root: Some(self.root.clone()),
                live: self.held() && !*self.ended.lock().unwrap_or_else(PoisonError::into_inner),
                ..live(id, None)
            }))
        }
    }

    fn ids(view: &SessionView) -> Vec<&str> {
        view.live.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn a_session_read_before_its_lock_is_taken_appears_once_it_is() {
        // `meta.json` is written, the owner has not taken the lock yet.
        let sessions = OneSession::new("/w");
        *sessions.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        assert!(state.poll(&sessions).live.is_empty(), "not live yet");
        assert_eq!(sessions.probes(), 0, "a new session is read, not probed");
        assert!(state.poll(&sessions).live.is_empty());
        assert_eq!(
            sessions.snapshots(),
            1,
            "unchanged and not live: not read again"
        );
        assert_eq!(sessions.probes(), 1, "ours and not live: probed");

        // The owner takes the lock; no file changes until its first status.
        *sessions.held.lock().unwrap_or_else(PoisonError::into_inner) = true;
        assert_eq!(ids(&state.poll(&sessions)), ["a"], "read again, live");
        assert_eq!(sessions.snapshots(), 2);
        assert_eq!(ids(&state.poll(&sessions)), ["a"]);
        assert_eq!(sessions.probes(), 2, "live: read every poll, not probed");
    }

    #[test]
    fn a_session_read_with_its_lock_held_and_ended_is_not_read_again() {
        // Its end written, the owner still holds the lock until it exits.
        let sessions = OneSession::new("/w");
        *sessions
            .ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        assert!(state.poll(&sessions).live.is_empty());
        // The first read had no probe before it: once more, with one.
        assert!(state.poll(&sessions).live.is_empty());
        assert_eq!(sessions.snapshots(), 2);
        for _ in 0..3 {
            assert!(state.poll(&sessions).live.is_empty());
        }
        assert_eq!(
            sessions.snapshots(),
            2,
            "read with the lock held, unchanged since: not read again"
        );
    }

    #[test]
    fn a_transition_the_probe_and_the_stamps_missed_shows_after_stale_reread() {
        // Read before its owner took the lock. Then the owner takes it, but
        // no file changes and every probe fails.
        let sessions = OneSession::new("/w");
        sessions.set_held(false);
        *sessions
            .probe_fails
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        let t0 = Instant::now();
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        assert!(state.poll_at(&sessions, t0).live.is_empty(), "not live yet");
        sessions.set_held(true);

        for at in [
            Duration::from_secs(1),
            IDLE_INTERVAL,
            STALE_REREAD.saturating_sub(Duration::from_millis(1)),
        ] {
            assert!(
                state.poll_at(&sessions, t0 + at).live.is_empty(),
                "at {at:?}: nothing says it changed"
            );
        }
        assert_eq!(
            sessions.snapshots(),
            1,
            "not read again before the interval"
        );
        assert_eq!(sessions.probes(), 3, "probed every poll");

        assert_eq!(
            ids(&state.poll_at(&sessions, t0 + STALE_REREAD)),
            ["a"],
            "read again after the interval: live"
        );
        assert_eq!(sessions.snapshots(), 2);
    }

    #[test]
    fn an_ended_session_is_read_again_once_per_stale_reread() {
        // Ended and its lock released: every probe answers not held.
        let sessions = OneSession::new("/w");
        sessions.set_held(false);
        let t0 = Instant::now();
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        let mut reads = Vec::new();
        let step = Duration::from_secs(1);
        let mut at = Duration::ZERO;
        while at <= STALE_REREAD * 2 {
            assert!(state.poll_at(&sessions, t0 + at).live.is_empty());
            reads.push(sessions.snapshots());
            at += step;
        }
        let read_at: Vec<usize> = reads
            .windows(2)
            .enumerate()
            .filter(|(_, w)| w[1] > w[0])
            .map(|(i, _)| i + 1)
            .collect();
        let every = usize::try_from(STALE_REREAD.as_secs()).expect("small");
        assert_eq!(
            (reads.first().copied(), read_at),
            (Some(1), vec![every, every * 2]),
            "read when new, then once per interval, counted from the last read"
        );
    }

    #[test]
    fn another_workspaces_session_is_never_read_again_by_the_timer() {
        let sessions = OneSession::new("/other");
        let t0 = Instant::now();
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        for n in 0..4 {
            assert!(
                state
                    .poll_at(&sessions, t0 + STALE_REREAD * n)
                    .live
                    .is_empty()
            );
        }
        assert_eq!(
            (sessions.snapshots(), sessions.probes()),
            (1, 0),
            "read once, never probed, never read again"
        );
    }

    #[test]
    fn another_workspaces_session_is_never_probed() {
        let sessions = OneSession::new("/other");
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        for _ in 0..3 {
            assert!(state.poll(&sessions).live.is_empty());
        }
        assert_eq!(sessions.snapshots(), 1, "read once");
        assert_eq!(sessions.probes(), 0, "its lock is never probed");

        // Not even when its lock moves.
        *sessions.held.lock().unwrap_or_else(PoisonError::into_inner) = false;
        state.poll(&sessions);
        assert_eq!((sessions.snapshots(), sessions.probes()), (1, 0));
    }

    #[test]
    fn a_workspace_opened_through_a_symlink_matches_its_sessions() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");
        let real = real.canonicalize().expect("canonical");
        let (real, link) = (real.to_str().expect("utf-8"), link.to_str().expect("utf-8"));

        // The LSP opened through the link, the session recorded the real
        // path; and the other way round.
        for (lsp_root, recorded) in [(link, real), (real, link)] {
            let mut state = PollState::new(WorkspaceRoot::new(lsp_root));
            assert_eq!(
                ids(&state.poll(&OneSession::new(recorded))),
                ["a"],
                "LSP at {lsp_root}, session recorded at {recorded}"
            );
        }
        // Another workspace still does not match.
        let other = dir.path().join("other");
        std::fs::create_dir(&other).expect("mkdir");
        let mut state = PollState::new(WorkspaceRoot::new(link));
        let other = OneSession::new(other.to_str().expect("utf-8"));
        assert!(state.poll(&other).live.is_empty());
    }

    #[test]
    fn a_root_that_no_longer_resolves_still_matches_its_own_spelling() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("gone");
        let gone = gone.to_str().expect("utf-8");
        let mut state = PollState::new(WorkspaceRoot::new(gone));
        assert_eq!(ids(&state.poll(&OneSession::new(gone))), ["a"]);
        assert!(
            state.poll(&OneSession::new("/elsewhere")).live.is_empty(),
            "nor anything else"
        );
    }

    thread_local! {
        /// The recorded roots [`counted`] resolved on this thread.
        static RESOLVED: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    }

    /// [`canonical`], recording each path it resolves.
    fn counted(path: &str) -> PathBuf {
        RESOLVED.with(|r| r.borrow_mut().push(path.to_owned()));
        canonical(path)
    }

    fn resolved() -> Vec<String> {
        RESOLVED.with(|r| std::mem::take(&mut *r.borrow_mut()))
    }

    #[test]
    fn a_recorded_root_is_resolved_once() {
        let root = WorkspaceRoot::with_resolver("/w", counted);
        assert_eq!(resolved(), ["/w"], "the root itself, once");
        let clone = root.clone();

        // As `heph/sessions` asks, request after request.
        for _ in 0..3 {
            assert!(root.matches("/w"), "its own spelling");
            assert!(!root.matches("/other"));
            assert!(!clone.matches("/other"), "the poller's clone shares it");
        }
        assert_eq!(resolved(), ["/other"], "each other root resolved once");

        // Bounded: full, it forgets and resolves again. `/other` and these
        // fill it; the last of these clears it.
        for n in 0..RESOLVED_CAP {
            assert!(!root.matches(&format!("/r{n}")));
        }
        assert_eq!(resolved().len(), RESOLVED_CAP);
        assert_eq!(root.resolved().len(), 1, "cleared at the cap");
        assert!(!root.matches("/other"));
        assert_eq!(resolved(), ["/other"], "forgotten, resolved again");
    }

    #[test]
    fn two_symlinks_to_one_directory_match() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let (link_a, link_b) = (dir.path().join("link_a"), dir.path().join("link_b"));
        std::os::unix::fs::symlink(&real, &link_a).expect("symlink");
        std::os::unix::fs::symlink(&real, &link_b).expect("symlink");
        let (a, b) = (
            link_a.to_str().expect("utf-8"),
            link_b.to_str().expect("utf-8"),
        );
        // Neither spelling is the real path: only resolving both sides
        // matches them.
        assert!(WorkspaceRoot::new(a).matches(b));
        assert!(WorkspaceRoot::new(b).matches(a));
    }

    #[test]
    fn a_trailing_slash_names_the_same_root() {
        let dir = tempfile::tempdir().expect("tempdir");
        let real = dir.path().join("real");
        std::fs::create_dir(&real).expect("mkdir");
        let real = real.to_str().expect("utf-8");
        let slashed = format!("{real}/");
        assert!(WorkspaceRoot::new(real).matches(&slashed));
        assert!(WorkspaceRoot::new(&slashed).matches(real));

        // A root that no longer resolves: its spelling, slash or not.
        let gone = dir.path().join("gone");
        let gone = gone.to_str().expect("utf-8");
        assert!(WorkspaceRoot::new(gone).matches(&format!("{gone}/")));
        assert!(!WorkspaceRoot::new(gone).matches(real));
    }

    #[test]
    fn a_session_no_longer_listed_is_forgotten() {
        let sessions = Listed(Mutex::new(vec!["a", "b"]));
        let mut state = PollState::new(WorkspaceRoot::new("/w"));
        let mut p = Progress::new();
        let mut n = 0;
        let mut next = || {
            n += 1;
            RequestId::from(n)
        };
        let view = state.poll(&sessions);
        assert!(view.removed.is_empty());
        assert_eq!(p.update(view, &mut next).len(), 4, "create, begin each");

        // `a`'s directory is removed (a clean, a gc).
        *sessions.0.lock().unwrap_or_else(PoisonError::into_inner) = vec!["b"];
        let view = state.poll(&sessions);
        assert_eq!(view.removed, ["a"]);
        assert_eq!(p.update(view, &mut next).len(), 1, "a's end");
        assert!(
            !p.generations.contains_key("a") && p.generations.contains_key("b"),
            "a removed session's token count is dropped, a listed one's kept: {:?}",
            p.generations
        );
        assert!(state.poll(&sessions).removed.is_empty(), "reported once");
    }
}
