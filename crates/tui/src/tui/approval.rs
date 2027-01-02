//! Shared state between a target that needs approval (engine side) and the
//! interactive TUI (render and keyboard). The engine's approval handler queues
//! a request and awaits a one-shot decision. The [`TuiProgressView`] renders
//! the pending prompt on the main view, and the interactive backend resolves it
//! from a keypress.
//!
//! Each request gets a sequence number when it is queued, and a decision names
//! the number it decides ([`ApprovalCenter::respond`]). So a key decides the
//! request on screen, even when that is not the front of the queue. A number
//! that is not in the queue decides nothing. A queued request whose receiver
//! closed (its target was cancelled) is dropped from the queue.
//!
//! A standing decision ([`ApprovalCenter::set_standing`], Y/N) approves or
//! rejects every request of one build pending now and every one that build
//! queues later. It belongs to the build ([`ApprovalBuild`]), not the center,
//! and ends when the build's handle drops. Setting it, deciding the queue under
//! it, and the check in [`ApprovalCenter::request`] are one critical section of
//! the center's mutex, so no request slips between them.
//!
//! A decision on a queued request logs one line ([`ApprovalDecision::line`])
//! once the lock is released, also when a standing decision made it. A request
//! that never had a prompt ([`ApprovalCenter::settled`]) logs none here.
//!
//! The run's session records every request and how it ended, whoever decided it.
//! It also saves the text of each notice ([`ApprovalCenter::save_notices`]).
//!
//! [`TuiProgressView`]: crate::tui::progress::TuiProgressView

mod saver;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};

use tokio::sync::oneshot;

use crate::tui::LogSink;
use crate::tui::session::approvals::StagedNotice;
use crate::tui::session::{
    ApprovalDecidedRecord, ApprovalHistory, ApprovalPromptNotice, ApprovalRequestedRecord,
    ApprovalVerdict, NoticeNotSaved, SessionRecordKind, SessionSlot, StopNotice,
};

pub use crate::tui::session::{ApprovalStanding, DecidedBy};
pub use saver::{NoticeTexts, SAVE_WAIT, Saving};

/// One notice of a request: the input group name and the sources its text is
/// kept in (`hcore::approval_notice`), never the text. The approval view
/// reads the text when it is on screen: the copy the session saved
/// (`session::approvals`), or the store through the one capped reader. A session
/// records the same sources for a viewer in another process.
#[derive(Clone, Debug)]
pub struct ApprovalNoticeView {
    pub name: String,
    pub sources: Vec<hcore::approval_notice::NoticeSource>,
}

struct Pending {
    seq: u64,
    build: u64,
    /// When the build started, for the decision line's `at`.
    started: Instant,
    /// When the request was queued: how long it has waited.
    queued: Instant,
    /// The same instant on the wall clock, for the session record: an
    /// attached viewer measures the wait from it.
    queued_unix_ms: u64,
    addr: String,
    notices: Vec<ApprovalNoticeView>,
    responder: oneshot::Sender<bool>,
}

#[derive(Default)]
struct Inner {
    /// Gated targets awaiting a decision, oldest first.
    queue: VecDeque<Pending>,
    /// The last sequence number handed out; numbers start at 1.
    last_seq: u64,
    /// The last build number handed out.
    last_build: u64,
    /// Where decision lines go in the interactive TUI; `None`: `tracing`.
    log: Option<LogSink>,
    /// Standing decisions by build. A center serves one build in practice,
    /// so a list beats a map.
    standing: Vec<(u64, ApprovalStanding)>,
    /// Every request so far, also the decided ones, which the approval view
    /// can still open.
    history: ApprovalHistory,
    /// The thread that saves notices, once a request had one to save.
    saver: Option<mpsc::Sender<saver::Job>>,
}

impl Inner {
    /// Drop every queued request whose receiver is gone: its target was
    /// cancelled, so no decision can reach it and none must be shown.
    fn prune(&mut self) {
        self.queue.retain(|p| !p.responder.is_closed());
    }

    fn standing_of(&self, build: u64) -> Option<ApprovalStanding> {
        self.standing
            .iter()
            .find_map(|&(b, s)| (b == build).then_some(s))
    }

    fn next_seq(&mut self) -> u64 {
        self.last_seq += 1;
        self.last_seq
    }
}

/// Cloneable handle to the pending-approval queue, shared between the engine's
/// approval handler and the TUI renderer/backend.
#[derive(Clone, Default)]
pub struct ApprovalCenter {
    inner: Arc<Mutex<Inner>>,
    /// The run's session, which records each request and its decision.
    session: Option<Arc<SessionSlot>>,
}

impl std::fmt::Debug for ApprovalCenter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApprovalCenter").finish_non_exhaustive()
    }
}

/// One build's scope on an [`ApprovalCenter`]: the requests it queues, and the
/// standing decision set on them, which ends when this handle drops (the build
/// is over).
#[derive(Debug)]
pub struct ApprovalBuild {
    center: ApprovalCenter,
    id: u64,
    started: Instant,
}

impl Drop for ApprovalBuild {
    fn drop(&mut self) {
        self.center.lock().standing.retain(|&(b, _)| b != self.id);
    }
}

/// A queued request: its number, and the receiver resolved with the decision.
/// A request decided as it arrived (a standing decision) has its receiver
/// already resolved.
#[derive(Debug)]
pub struct ApprovalTicket {
    pub seq: u64,
    pub rx: oneshot::Receiver<bool>,
}

/// A request that may still be decided ([`ApprovalCenter::cancel_on_drop`]).
/// Dropped before a decision, it takes the request off the queue and records it
/// as cancelled.
#[derive(Debug)]
pub struct OpenRequest {
    center: ApprovalCenter,
    seq: u64,
}

impl Drop for OpenRequest {
    fn drop(&mut self) {
        let mut inner = self.center.lock();
        if inner.history.is_decided(self.seq) {
            return;
        }
        inner.queue.retain(|p| p.seq != self.seq);
        let stopped = self.center.note(
            &mut inner,
            SessionRecordKind::ApprovalDecided(Box::new(ApprovalDecidedRecord {
                seq: self.seq,
                verdict: ApprovalVerdict::Cancelled,
                by: None,
                read: Vec::new(),
            })),
        );
        drop(inner);
        report(stopped);
    }
}

/// Say that the session stopped recording, if it did. Called with the center's
/// lock released: a log line may need it.
fn report(stopped: Option<StopNotice>) {
    if let Some(stopped) = stopped {
        stopped.report();
    }
}

/// One decided request, as its decision line reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalDecision {
    pub seq: u64,
    pub addr: String,
    pub approved: bool,
    pub by: DecidedBy,
    /// Since the build started.
    pub at: Duration,
    /// How many notices the target declared.
    pub notices: usize,
    /// The notices read before deciding, by name. Always empty for a
    /// standing decision.
    pub read: Vec<String>,
}

impl ApprovalDecision {
    /// The scrollback line recording this decision, e.g.
    /// `✓ approved //x · by standing approval (Y) after 2m16s · notices not
    /// read`. The duration is the time since the build started.
    pub fn line(&self) -> String {
        self.line_in(false)
    }

    /// [`line`](Self::line), painted when `color`: `✓ approved` green bold or
    /// `✗ rejected` red bold, the address plain, the details after it dim.
    pub fn line_in(&self, color: bool) -> String {
        use crossterm::style::Stylize;
        let decided = if self.approved {
            "✓ approved"
        } else {
            "✗ rejected"
        };
        let by = self.by.words(self.approved);
        let mut details = format!(" · {by} after {}", hcore::units::human_duration(self.at));
        if self.notices > 0 {
            if self.read.is_empty() {
                details.push_str(" · notices not read");
            } else {
                details.push_str(" · read ");
                details.push_str(&self.read.join(", "));
            }
        }
        if !color {
            return format!("{decided} {}{details}", self.addr);
        }
        let decided = if self.approved {
            decided.green().bold()
        } else {
            decided.red().bold()
        };
        format!("{decided} {}{}", self.addr, details.dim())
    }

    fn of(p: &Pending, approved: bool, by: DecidedBy, read: Vec<String>) -> Self {
        Self {
            seq: p.seq,
            addr: p.addr.clone(),
            approved,
            by,
            at: p.started.elapsed(),
            notices: p.notices.len(),
            read,
        }
    }

    fn as_record(&self) -> SessionRecordKind {
        decided_record(self.seq, self.approved, self.by, self.read.clone())
    }
}

fn decided_record(seq: u64, approved: bool, by: DecidedBy, read: Vec<String>) -> SessionRecordKind {
    SessionRecordKind::ApprovalDecided(Box::new(ApprovalDecidedRecord {
        seq,
        verdict: if approved {
            ApprovalVerdict::Approved
        } else {
            ApprovalVerdict::Rejected
        },
        by: Some(by),
        read,
    }))
}

fn requested_record(seq: u64, addr: &str, notices: &[ApprovalNoticeView]) -> SessionRecordKind {
    SessionRecordKind::ApprovalRequested(Box::new(ApprovalRequestedRecord {
        seq,
        addr: addr.to_owned(),
        notices: notices
            .iter()
            .map(|n| ApprovalPromptNotice {
                name: n.name.clone(),
                sources: n.sources.clone(),
            })
            .collect(),
    }))
}

/// Put each decision's line in the scrollback. Called with the center's lock
/// released.
///
/// With a sink (the interactive TUI, [`ApprovalCenter::set_log_sink`]) the
/// line goes to it as written, painted when the sink has colour: `tracing`
/// would escape the paint and prefix a level. Without one it is an INFO
/// event.
fn record(sink: Option<&LogSink>, decisions: &[ApprovalDecision]) {
    for d in decisions {
        match sink {
            Some(sink) => sink.write_diagnostic(&format!("{}\n", d.line_in(sink.color_enabled()))),
            None => tracing::info!("{}", d.line()),
        }
    }
}

/// A render-ready snapshot of one pending request.
#[derive(Clone, Debug)]
pub struct ApprovalView {
    pub seq: u64,
    pub addr: String,
    pub notices: Vec<ApprovalNoticeView>,
    /// How many further targets are queued behind this one.
    pub queued_behind: usize,
}

/// What the terminal is told when a request joins the run's queue: the
/// newest request, and how many are pending with it. The backend rings the
/// bell and, in a terminal that shows one, posts a notification saying so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalAlert {
    /// As the engine queued it: untrusted until escaped.
    pub addr: String,
    pub pending: usize,
}

/// One pending request as a frame reads it: its number, target, notices by
/// name and sources, and how long it has waited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedApproval {
    pub seq: u64,
    pub addr: String,
    pub notices: Vec<NoticeRef>,
    pub waited: Duration,
}

/// A notice by name and the sources its text is kept in. Without a source, a
/// viewer shows "notice unavailable".
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoticeRef {
    pub name: String,
    pub sources: Vec<hcore::approval_notice::NoticeSource>,
}

impl ApprovalCenter {
    pub fn new() -> Self {
        Self::default()
    }

    /// A center whose requests and decisions `session` records.
    pub fn for_session(session: Arc<SessionSlot>) -> Self {
        Self {
            inner: Arc::default(),
            session: Some(session),
        }
    }

    /// Put `kind` in the history and in the session. The caller holds the lock, so
    /// both have a request before its decision. The session takes it with one
    /// channel push, and nothing it does takes this lock. The caller reports the
    /// stop that comes back after the unlock ([`report`]). A session stops once,
    /// so of several calls at most one returns a stop.
    #[must_use = "a latched stop must be reported after the unlock"]
    fn note(&self, inner: &mut Inner, kind: SessionRecordKind) -> Option<StopNotice> {
        let at = hcore::events::now_unix_ms();
        inner.history.apply(at, &kind);
        self.session.as_ref()?.record_approval(at, kind)
    }

    /// [`ApprovalHistory::revision`] of [`Self::history`], without the copy.
    pub fn history_revision(&self) -> u64 {
        self.lock().history.revision()
    }

    /// Every request so far, pending or over, oldest first.
    pub fn history(&self) -> ApprovalHistory {
        self.lock().history.clone()
    }

    /// The session that saves this run's notices, if it has one.
    pub fn session(&self) -> Option<&Arc<SessionSlot>> {
        self.session.as_ref()
    }

    /// Whether the run's session saves notices. When it does not, nobody needs to
    /// read one to save it.
    fn saves_notices(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.is_recording())
    }

    /// Start to save the texts of request `seq`'s notices in the run's session, on
    /// a thread of its own. The caller waits with [`Saving::done`]. `None`, and
    /// nothing is read, when no session records or there is no notice. A text that
    /// is not saved is recorded as such, and never fails the request.
    pub fn save_notices(&self, seq: u64, texts: NoticeTexts) -> Option<Saving> {
        if texts.is_empty() || !self.saves_notices() {
            return None;
        }
        let (job, saving) = Saving::new(self, seq, texts);
        // A job that reaches no thread is dropped. `Saving::done` then records its
        // notices as not saved.
        let sent = {
            let mut inner = self.lock();
            match &inner.saver {
                Some(saver) => Ok(saver.send(job).is_ok()),
                None => saver::spawn().map(|saver| {
                    let sent = saver.send(job).is_ok();
                    inner.saver = Some(saver);
                    sent
                }),
            }
        };
        match sent {
            Ok(true) => {}
            Ok(false) => tracing::debug!("the thread that saves notices is gone"),
            Err(e) => tracing::debug!(error = %e, "cannot start the thread that saves notices"),
        }
        Some(saving)
    }

    /// Write a notice's text beside its final file, without making it visible.
    fn stage_notice(
        &self,
        seq: u64,
        index: usize,
        text: &str,
    ) -> Result<StagedNotice, NoticeNotSaved> {
        self.session
            .as_ref()
            .ok_or(NoticeNotSaved::WriteFailed)?
            .stage_notice(seq, index, text)
    }

    /// Record that the session has no text for notice `index` of request `seq`.
    fn notice_not_saved(&self, seq: u64, index: usize, reason: NoticeNotSaved) {
        let kind = SessionRecordKind::ApprovalNoticeNotSaved { seq, index, reason };
        let stopped = self.note(&mut self.lock(), kind);
        report(stopped);
    }

    /// Number and record a request that was decided without the queue, by
    /// `--auto-approve` or for lack of a terminal. It logs no line. The handler
    /// without a TUI logs one of its own. Under the TUI's `--auto-approve` only the
    /// session records the request.
    pub fn settled(
        &self,
        addr: &str,
        notices: &[ApprovalNoticeView],
        approved: bool,
        by: DecidedBy,
    ) -> u64 {
        let mut inner = self.lock();
        let seq = inner.next_seq();
        let asked = self.note(&mut inner, requested_record(seq, addr, notices));
        let decided = self.note(&mut inner, decided_record(seq, approved, by, Vec::new()));
        drop(inner);
        report(asked.or(decided));
        seq
    }

    /// Write decision lines to `sink`, the interactive TUI's, instead of
    /// through `tracing`: painted when the sink has colour, with no level in
    /// front.
    pub fn set_log_sink(&self, sink: LogSink) {
        self.lock().log = Some(sink);
    }

    /// Record `decisions`' lines; the lock is taken only to read the sink.
    fn record(&self, decisions: &[ApprovalDecision]) {
        let sink = self.lock().log.clone();
        record(sink.as_ref(), decisions);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        // A poisoned lock means that a thread panicked while it held the lock.
        // The queue is plain data, so take the guard anyway: a second panic
        // here would stop the renderer.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The lock, with requests whose target was cancelled dropped.
    fn lock_pruned(&self) -> std::sync::MutexGuard<'_, Inner> {
        let mut inner = self.lock();
        inner.prune();
        inner
    }

    /// Open a build's scope: what [`Self::request`] queues under, and what a
    /// standing decision covers.
    pub fn build(&self) -> ApprovalBuild {
        let id = {
            let mut inner = self.lock();
            inner.last_build += 1;
            inner.last_build
        };
        ApprovalBuild {
            center: self.clone(),
            id,
            started: Instant::now(),
        }
    }

    /// Engine side: queue a gated target of `build` and return its number and
    /// the receiver resolved when it is decided. Under a standing decision of
    /// `build` it is decided here instead, its line logged, and the receiver
    /// comes back resolved. Dropping the receiver (request cancelled) drops the
    /// request from the queue.
    pub fn request(
        &self,
        build: &ApprovalBuild,
        addr: String,
        notices: Vec<ApprovalNoticeView>,
    ) -> ApprovalTicket {
        let (tx, rx) = oneshot::channel();
        let (seq, decided, stopped) = {
            let mut inner = self.lock_pruned();
            let seq = inner.next_seq();
            let mut stopped = self.note(&mut inner, requested_record(seq, &addr, &notices));
            let pending = Pending {
                seq,
                build: build.id,
                started: build.started,
                queued: Instant::now(),
                queued_unix_ms: hcore::events::now_unix_ms(),
                addr,
                notices,
                responder: tx,
            };
            let decided = match inner.standing_of(build.id) {
                Some(standing) => {
                    let approved = standing == ApprovalStanding::Approve;
                    let decision =
                        ApprovalDecision::of(&pending, approved, DecidedBy::Standing, Vec::new());
                    // The receiver is in hand, so the send cannot fail.
                    let _sent = pending.responder.send(approved);
                    stopped = stopped.or(self.note(&mut inner, decision.as_record()));
                    Some(decision)
                }
                None => {
                    inner.queue.push_back(pending);
                    None
                }
            };
            (seq, decided, stopped)
        };
        report(stopped);
        if let Some(d) = decided {
            self.record(std::slice::from_ref(&d));
        }
        ApprovalTicket { seq, rx }
    }

    /// Record request `seq` as cancelled when the result drops, unless it was
    /// decided by then. The engine's handler holds it while it waits.
    pub fn cancel_on_drop(&self, seq: u64) -> OpenRequest {
        OpenRequest {
            center: self.clone(),
            seq,
        }
    }

    /// Whether a prompt is currently awaiting a decision.
    pub fn is_active(&self) -> bool {
        !self.lock_pruned().queue.is_empty()
    }

    /// The newest pending request and its number, if it was queued after
    /// request `seq`: numbers grow with each request. `None` when idle, or
    /// when nothing newer is pending (nothing is copied then).
    pub fn newest_since(&self, seq: u64) -> Option<(u64, ApprovalAlert)> {
        let inner = self.lock_pruned();
        let newest = inner.queue.back().filter(|p| p.seq > seq)?;
        Some((
            newest.seq,
            ApprovalAlert {
                addr: newest.addr.clone(),
                pending: inner.queue.len(),
            },
        ))
    }

    /// Snapshot the front request for rendering, or `None` when idle.
    pub fn current(&self) -> Option<ApprovalView> {
        let inner = self.lock_pruned();
        let front = inner.queue.front()?;
        Some(ApprovalView {
            seq: front.seq,
            addr: front.addr.clone(),
            notices: front.notices.clone(),
            queued_behind: inner.queue.len().saturating_sub(1),
        })
    }

    /// Every pending request, oldest first.
    pub fn pending(&self) -> Vec<ApprovalView> {
        let inner = self.lock_pruned();
        let len = inner.queue.len();
        inner
            .queue
            .iter()
            .enumerate()
            .map(|(i, p)| ApprovalView {
                seq: p.seq,
                addr: p.addr.clone(),
                notices: p.notices.clone(),
                queued_behind: len - i - 1,
            })
            .collect()
    }

    /// The oldest pending request's address and how many are pending: what
    /// the prompt row and the spotlight read, several times a frame, without
    /// copying the queue.
    pub fn front(&self) -> Option<(String, usize)> {
        let inner = self.lock_pruned();
        inner
            .queue
            .front()
            .map(|p| (p.addr.clone(), inner.queue.len()))
    }

    /// Every pending request, oldest first, without its notices' text: what
    /// the approval view reads (it reads a notice from the store by its
    /// sources, off the render task).
    pub fn queue(&self) -> Vec<QueuedApproval> {
        let inner = self.lock_pruned();
        inner
            .queue
            .iter()
            .map(|p| QueuedApproval {
                seq: p.seq,
                addr: p.addr.clone(),
                notices: p
                    .notices
                    .iter()
                    .map(|n| NoticeRef {
                        name: n.name.clone(),
                        sources: n.sources.clone(),
                    })
                    .collect(),
                waited: p.queued.elapsed(),
            })
            .collect()
    }

    /// The standing decision in force, if any build has one.
    pub fn standing(&self) -> Option<ApprovalStanding> {
        self.lock().standing.first().map(|&(_, s)| s)
    }

    /// Every pending request as a session records it, by number and notice
    /// sources (what an attached viewer's approval view reads): no notice
    /// content, no responder. `None` when idle, without allocating.
    pub fn prompt(&self) -> Option<crate::tui::session::ApprovalPrompt> {
        use crate::tui::session::{ApprovalPromptNotice, ApprovalQueued};
        let inner = self.lock_pruned();
        if inner.queue.is_empty() {
            return None;
        }
        Some(crate::tui::session::ApprovalPrompt {
            queue: inner
                .queue
                .iter()
                .map(|p| ApprovalQueued {
                    seq: p.seq,
                    addr: p.addr.clone(),
                    queued_at_unix_ms: p.queued_unix_ms,
                    notices: p
                        .notices
                        .iter()
                        .map(|n| ApprovalPromptNotice {
                            name: n.name.clone(),
                            sources: n.sources.clone(),
                        })
                        .collect(),
                })
                .collect(),
        })
    }

    /// Decide request `seq`, having read the notices named in `read`, and log
    /// its line. Nothing happens, and `None` comes back, when `seq` is no
    /// longer queued: already decided, or its target cancelled.
    pub fn respond(&self, seq: u64, approve: bool, read: Vec<String>) -> Option<ApprovalDecision> {
        let (decision, stopped) = {
            let mut inner = self.lock_pruned();
            let at = inner.queue.iter().position(|p| p.seq == seq)?;
            let pending = inner.queue.remove(at)?;
            let decision = ApprovalDecision::of(&pending, approve, DecidedBy::Key, read);
            // A receiver dropped since the prune: cancelled, nothing decided.
            pending.responder.send(approve).ok()?;
            let stopped = self.note(&mut inner, decision.as_record());
            (decision, stopped)
        };
        report(stopped);
        self.record(std::slice::from_ref(&decision));
        Some(decision)
    }

    /// Y/N: approve (or reject) every pending request of the build request
    /// `seq` belongs to, and every request that build queues later, logging a
    /// line for each. Returns the requests decided now. Nothing happens when
    /// `seq` is no longer queued.
    pub fn set_standing(&self, seq: u64, standing: ApprovalStanding) -> Vec<ApprovalDecision> {
        let approved = standing == ApprovalStanding::Approve;
        let (decided, stopped) = {
            let mut inner = self.lock_pruned();
            let Some(build) = inner.queue.iter().find(|p| p.seq == seq).map(|p| p.build) else {
                return Vec::new();
            };
            match inner.standing.iter_mut().find(|(b, _)| *b == build) {
                Some(entry) => entry.1 = standing,
                None => inner.standing.push((build, standing)),
            }
            let mut decided = Vec::new();
            let mut stopped = None;
            let mut kept = VecDeque::with_capacity(inner.queue.len());
            for pending in std::mem::take(&mut inner.queue) {
                if pending.build != build {
                    kept.push_back(pending);
                    continue;
                }
                let decision =
                    ApprovalDecision::of(&pending, approved, DecidedBy::Standing, Vec::new());
                if pending.responder.send(approved).is_ok() {
                    stopped = stopped.or(self.note(&mut inner, decision.as_record()));
                    decided.push(decision);
                }
            }
            inner.queue = kept;
            (decided, stopped)
        };
        report(stopped);
        self.record(&decided);
        decided
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notice(name: &str) -> ApprovalNoticeView {
        ApprovalNoticeView {
            name: name.to_string(),
            sources: Vec::new(),
        }
    }

    #[tokio::test]
    async fn request_then_approve_resolves_receiver() {
        let center = ApprovalCenter::new();
        let build = center.build();
        let t = center.request(&build, "//a:b".to_string(), vec![notice("plan")]);
        assert!(center.is_active());
        let view = center.current().expect("active");
        assert_eq!(view.addr, "//a:b");
        assert_eq!(view.seq, t.seq);
        assert_eq!(view.notices.len(), 1);

        let d = center
            .respond(t.seq, true, vec!["plan".into()])
            .expect("decided");
        assert!(!center.is_active());
        assert!(t.rx.await.expect("decision"));
        assert!(
            d.line().starts_with("✓ approved //a:b · by key (y) after "),
            "{}",
            d.line()
        );
        assert!(d.line().ends_with(" · read plan"), "{}", d.line());
    }

    /// With a sink (the interactive TUI) a decision's line goes to it as
    /// written, one line, with no log level in front.
    #[tokio::test]
    async fn decision_line_goes_to_the_sink() {
        let sink = LogSink::new_direct_with(Arc::new(crate::tui::session::SessionSlot::new()));
        let mut rx = sink.switch_to_buffered();
        let center = ApprovalCenter::new();
        center.set_log_sink(sink.clone());
        let build = center.build();
        let t = center.request(&build, "//a:b".to_string(), vec![]);
        let d = center.respond(t.seq, true, Vec::new()).expect("decided");
        let got = rx.try_recv().expect("a line");
        // The sink has colour or not depending on the test's stderr, so
        // compare the line without its paint.
        let text = String::from_utf8(got.bytes).expect("utf-8");
        assert_eq!(
            crate::tui::text::clean_inline(text.trim_end_matches('\n')),
            d.line()
        );
        assert!(text.ends_with('\n'), "{text:?}");
    }

    /// With colour, the verdict of the decision line is green or red bold and
    /// its details are dim. Without colour it is the plain line, which CI and
    /// the log record keep.
    #[test]
    fn decision_line_colours() {
        use crossterm::style::Stylize;
        let d = ApprovalDecision {
            seq: 1,
            addr: "//a:b".into(),
            approved: true,
            by: DecidedBy::Key,
            at: Duration::from_secs(3),
            notices: 1,
            read: vec!["plan".into()],
        };
        assert_eq!(d.line_in(false), d.line());
        assert!(!d.line().contains('\x1b'), "{:?}", d.line());
        let details = d.line().replacen("✓ approved //a:b", "", 1);
        assert_eq!(
            d.line_in(true),
            format!("{} //a:b{}", "✓ approved".green().bold(), details.dim())
        );
        let rejected = ApprovalDecision {
            approved: false,
            ..d
        };
        assert!(
            rejected
                .line_in(true)
                .starts_with(&format!("{} //a:b", "✗ rejected".red().bold())),
            "{:?}",
            rejected.line_in(true)
        );
    }

    #[tokio::test]
    async fn reject_sends_false_and_queue_advances() {
        let center = ApprovalCenter::new();
        let build = center.build();
        let t1 = center.request(&build, "//a:1".to_string(), vec![]);
        let t2 = center.request(&build, "//a:2".to_string(), vec![]);
        assert_eq!(center.current().expect("active").queued_behind, 1);
        assert_eq!(center.front(), Some(("//a:1".to_owned(), 2)));

        center.respond(t1.seq, false, Vec::new());
        assert!(!t1.rx.await.expect("decision"));
        // Second prompt is now active.
        assert_eq!(center.current().expect("active").addr, "//a:2");
        assert_eq!(center.front(), Some(("//a:2".to_owned(), 1)));
        center.respond(t2.seq, true, Vec::new());
        assert!(t2.rx.await.expect("decision"));
        assert!(!center.is_active());
        assert_eq!(center.front(), None);
    }

    /// With the view on the second of three requests, y decides that one, not
    /// the front of the queue. A number already decided decides nothing. This
    /// test covers only the center. `approval_view_decides_and_returns` in
    /// `crates/bin-e2e` covers the screen.
    #[test]
    fn y_decides_the_request_on_screen() {
        let center = ApprovalCenter::new();
        let build = center.build();
        let mut t1 = center.request(&build, "//a:1".into(), vec![]);
        let mut t2 = center.request(&build, "//a:2".into(), vec![]);
        let mut t3 = center.request(&build, "//a:3".into(), vec![]);
        let on_screen = center.pending()[1].clone();
        assert_eq!((on_screen.seq, on_screen.addr.as_str()), (t2.seq, "//a:2"));

        let d = center
            .respond(on_screen.seq, true, Vec::new())
            .expect("decided");
        assert_eq!(d.addr, "//a:2");
        assert_eq!(t2.rx.try_recv(), Ok(true));
        assert!(t1.rx.try_recv().is_err(), "the front is still pending");
        assert!(t3.rx.try_recv().is_err());
        let left: Vec<_> = center.pending().into_iter().map(|v| v.addr).collect();
        assert_eq!(left, ["//a:1", "//a:3"]);

        // Pressed again on a number already decided: nothing happens, and
        // in particular the front is not decided in its place.
        assert_eq!(center.respond(on_screen.seq, false, Vec::new()), None);
        assert_eq!(center.pending().len(), 2);
        assert!(t1.rx.try_recv().is_err());
    }

    /// A queued request whose target was cancelled (receiver dropped) leaves
    /// the queue, and answering its number does nothing.
    #[test]
    fn cancelled_request_is_dropped() {
        let center = ApprovalCenter::new();
        let build = center.build();
        let t1 = center.request(&build, "//a:1".into(), vec![]);
        let t2 = center.request(&build, "//a:2".into(), vec![]);
        let seq1 = t1.seq;
        drop(t1);
        assert_eq!(center.current().expect("active").addr, "//a:2");
        assert_eq!(center.pending().len(), 1);
        assert_eq!(center.respond(seq1, true, Vec::new()), None);
        drop(t2);
        assert!(!center.is_active());
        assert!(center.prompt().is_none());
    }

    /// Y approves the pending requests of its build and the later ones, and
    /// ends with the build. This test covers only the center.
    /// `approval_view_decides_and_returns` in `crates/bin-e2e` covers the
    /// screen. An attached viewer holds no center, so it cannot set a standing
    /// decision (`only_the_live_view_acts_on_the_run`).
    #[test]
    fn standing_yes_covers_later_requests() {
        let center = ApprovalCenter::new();
        let build = center.build();
        let other = center.build();
        let mut t1 = center.request(&build, "//a:1".into(), vec![notice("plan")]);
        let mut t2 = center.request(&build, "//a:2".into(), vec![]);
        let mut foreign = center.request(&other, "//b:1".into(), vec![]);
        assert_eq!(center.standing(), None, "no Y/N: nothing stands");

        let decided = center.set_standing(t2.seq, ApprovalStanding::Approve);
        let addrs: Vec<_> = decided.iter().map(|d| d.addr.as_str()).collect();
        assert_eq!(
            addrs,
            ["//a:1", "//a:2"],
            "every pending request of the build, once each"
        );
        assert_eq!(t1.rx.try_recv(), Ok(true));
        assert_eq!(t2.rx.try_recv(), Ok(true));
        assert!(
            decided[0]
                .line()
                .starts_with("✓ approved //a:1 · by standing approval (Y) after ")
                && decided[0].line().ends_with(" · notices not read"),
            "{}",
            decided[0].line()
        );
        assert_eq!(center.standing(), Some(ApprovalStanding::Approve));

        // Scoped to the build: another build's request still waits.
        assert!(foreign.rx.try_recv().is_err());
        assert_eq!(center.pending().len(), 1);

        // A later request of the build is decided as it arrives, never queued.
        let mut t3 = center.request(&build, "//a:3".into(), vec![]);
        assert_eq!(t3.rx.try_recv(), Ok(true));
        assert_eq!(center.pending().len(), 1, "only the other build's request");
        // Its number decides nothing now.
        assert_eq!(center.respond(t3.seq, false, Vec::new()), None);

        // N on the other build rejects its requests, now and later.
        let rejected = center.set_standing(foreign.seq, ApprovalStanding::Reject);
        assert_eq!(rejected.len(), 1);
        assert!(
            rejected[0]
                .line()
                .starts_with("✗ rejected //b:1 · by standing rejection (N) after "),
            "{}",
            rejected[0].line()
        );
        assert_eq!(foreign.rx.try_recv(), Ok(false));
        let mut later = center.request(&other, "//b:2".into(), vec![]);
        assert_eq!(later.rx.try_recv(), Ok(false));

        // The standing decision ends with its build.
        drop(build);
        assert_eq!(center.standing(), Some(ApprovalStanding::Reject));
        drop(other);
        assert_eq!(center.standing(), None);
        let fresh = center.build();
        let mut t = center.request(&fresh, "//c:1".into(), vec![]);
        assert!(t.rx.try_recv().is_err(), "a new build prompts again");
    }

    /// A request that arrives at the same time as Y is decided exactly once.
    /// Either it is queued before Y and Y decides it, or it is decided as it
    /// arrives. It is never left pending.
    #[test]
    fn standing_races_request_without_losing_one() {
        const N: usize = 64;
        for _ in 0..20 {
            let center = ApprovalCenter::new();
            let build = Arc::new(center.build());
            let first = center.request(&build, "//a:0".into(), vec![]);
            let barrier = Arc::new(std::sync::Barrier::new(N + 1));
            let handles: Vec<_> = (1..=N)
                .map(|i| {
                    let (center, build, barrier) = (center.clone(), build.clone(), barrier.clone());
                    std::thread::spawn(move || {
                        barrier.wait();
                        center.request(&build, format!("//a:{i}"), vec![])
                    })
                })
                .collect();
            barrier.wait();
            let by_y = center.set_standing(first.seq, ApprovalStanding::Approve);
            let tickets: Vec<_> = handles
                .into_iter()
                .map(|h| h.join().expect("join"))
                .collect();
            for mut t in tickets.into_iter().chain([first]) {
                assert_eq!(
                    t.rx.try_recv(),
                    Ok(true),
                    "request {} left undecided",
                    t.seq
                );
            }
            assert!(!center.is_active());
            assert!(!by_y.is_empty() && by_y.len() <= N + 1);
        }
    }
}
