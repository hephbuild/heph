//! This workspace's heph sessions, in the editor (docs/LSP.md, "Sessions").
//!
//! A poller on its own thread reads the sessions through [`LspSessions`] on a
//! timer and sends the loop a view: the live sessions of this workspace. The
//! loop turns each view into `$/progress` ([`Progress`]). The poller only
//! reads: nothing here writes into a session directory (I10), and nothing
//! read here reaches anything but progress items and `heph/sessions` (I12).

use anyhow::Context as _;
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender};
use lsp_server::{Message, Notification, Request, RequestId};
use lsp_types::{
    NumberOrString, ProgressParams, ProgressParamsValue, WorkDoneProgress, WorkDoneProgressBegin,
    WorkDoneProgressCreateParams, WorkDoneProgressEnd, WorkDoneProgressReport,
};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

/// The poll interval while a session of this workspace is live.
pub const LIVE_INTERVAL: Duration = Duration::from_secs(1);
/// The poll interval otherwise.
pub const IDLE_INTERVAL: Duration = Duration::from_secs(5);

/// How the LSP reads heph sessions: the binary's implementation over
/// `SessionSource` (`crates/tui`), which this crate does not depend on.
/// Synchronous: the implementation holds the runtime handle it needs. Every
/// method only reads.
pub trait LspSessions: Send + Sync + std::fmt::Debug {
    /// The rows of `heph session list --json` for the sessions of
    /// `workspace_root`, built by the list command's own row builder.
    fn list(&self, workspace_root: &str) -> anyhow::Result<Vec<Value>>;

    /// Every recorded session, with what a stat of its files says. Reads no
    /// file: a poll costs a stat per finished session.
    fn stat(&self) -> anyhow::Result<Vec<SessionStat>>;

    /// One session, read. `None`: it is gone, or has no readable `meta.json`
    /// yet.
    fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>>;
}

/// One session's files as a stat sees them: a session whose stamp is
/// unchanged since a read that found it ended is not read again.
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

/// What the poller waits with. [`SessionTimer::default`] is the real clock; a
/// test takes [`SessionTimer::manual`] and decides when each wait elapses.
#[derive(Clone, Debug, Default)]
pub struct SessionTimer(Option<Arc<ManualTimer>>);

impl SessionTimer {
    /// A timer whose waits elapse only on [`ManualTimer::elapse`].
    pub fn manual() -> (SessionTimer, Arc<ManualTimer>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        let manual = Arc::new(ManualTimer {
            waits: Mutex::new(std::collections::VecDeque::new()),
            changed: Condvar::new(),
            elapse_tx: tx,
            elapse_rx: rx,
        });
        (SessionTimer(Some(Arc::clone(&manual))), manual)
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
        // Unfocused: only a command ends the wait.
        let never = crossbeam_channel::never();
        let elapse = if timeout.is_some() {
            &manual.elapse_rx
        } else {
            &never
        };
        crossbeam_channel::select! {
            recv(commands) -> c => c.map_or(Waited::Closed, Waited::Command),
            recv(elapse) -> _ => Waited::Elapsed,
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
    /// with no timeout (unfocused). `None` if none starts within `within`.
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
/// call (a hung network mount) that nothing here can interrupt, and LSP
/// shutdown must not wait on it: an editor kills a server that does not exit,
/// or hangs with it. The stuck thread is left to process exit.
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
        root: String,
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
                poll_loop(&*sessions, &root, &timer, intervals, &command_rx, &view_tx);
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
    /// next wait, and join it — or, if it has not returned within
    /// [`STOP_TIMEOUT`], detach it. Stopping always completes.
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
    root: &str,
    timer: &SessionTimer,
    (live_interval, idle_interval): (Duration, Duration),
    commands: &Receiver<PollCommand>,
    views: &Sender<SessionView>,
) {
    let mut state = PollState::new(root);
    let mut sent: Vec<LspSession> = Vec::new();
    let mut focused = true;
    loop {
        if focused {
            let view = state.poll(sessions);
            if view.live != sent || !view.removed.is_empty() {
                sent.clone_from(&view.live);
                if views.send(view).is_err() {
                    return;
                }
            }
        }
        // Wait for the next poll: the interval, or a regained focus.
        loop {
            let timeout = focused.then_some(if sent.is_empty() {
                idle_interval
            } else {
                live_interval
            });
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
/// last read, and what that read found.
struct Known {
    stat: SessionStat,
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

/// The poller's cache: each session's `workspace_root`, read once per id,
/// and whether it was live.
pub(crate) struct PollState {
    root: String,
    known: HashMap<String, Known>,
}

impl PollState {
    pub(crate) fn new(root: &str) -> PollState {
        PollState {
            root: root.to_owned(),
            known: HashMap::new(),
        }
    }

    /// The live sessions of this workspace, sorted by id. Stats every
    /// session; reads only one that is new, was live, or whose files changed
    /// since a read found it ended or unreadable. Another workspace's session
    /// is read once. Also reports each session read before and no longer
    /// listed.
    pub(crate) fn poll(&mut self, sessions: &dyn LspSessions) -> SessionView {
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
            match self.known.get(&stat.id) {
                Some(Known {
                    read: Read::Foreign,
                    ..
                }) => continue,
                Some(Known {
                    stat: known,
                    read: Read::Ours { live: false } | Read::Unreadable,
                }) if known == stat => continue,
                _ => {}
            }
            let read = match sessions.snapshot(&stat.id) {
                Ok(Some(s)) => {
                    if s.workspace_root.as_deref() != Some(self.root.as_str()) {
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
        fn list(&self, _workspace_root: &str) -> anyhow::Result<Vec<Value>> {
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

        fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>> {
            Ok(Some(live(id, None)))
        }
    }

    #[test]
    fn a_session_no_longer_listed_is_forgotten() {
        let sessions = Listed(Mutex::new(vec!["a", "b"]));
        let mut state = PollState::new("/w");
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
