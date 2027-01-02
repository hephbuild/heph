//! The approvals of a run: what each target asked, what its notices said, and
//! how the request was decided.
//!
//! [`ApprovalHistory`] is one fold with two feeders. The running process updates
//! it as requests arrive and are decided. A viewer builds it from the session's
//! `ApprovalRequested`, `ApprovalNoticeNotSaved` and `ApprovalDecided` records.
//! So the run's own screen, an attached one and `heph session approvals` agree.
//!
//! A notice's text is a file of its own in the session's directory
//! ([`notice_file`]), not a record: a reader of `events.ndjson` never pays for
//! it, and a viewer reads only the text it shows. The files are direct children
//! of the directory, because cleanup counts only those against the byte budget.

use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use hcore::approval_notice::{NOTICE_READ_CAP, NOTICE_UNAVAILABLE};

use super::format::{
    ApprovalDecidedRecord, ApprovalRequestedRecord, ApprovalVerdict, DecidedBy, NoticeNotSaved,
    SessionRecordKind,
};

/// How many bytes of notices one session saves. A notice that would go past it
/// is not saved, and its record says so.
pub const NOTICES_CAP: u64 = 64 * 1024 * 1024;

/// The most bytes read back from one saved notice: the reader's cap, and room
/// for the line it ends a cut text with.
const SAVED_READ_CAP: u64 = NOTICE_READ_CAP as u64 * 3 + 64 * 1024;

/// How the name of a notice's temporary file starts. The recorder writes
/// temporary files of its own in the same directory, so the name says whose a
/// file is.
pub(crate) const STAGED_PREFIX: &str = ".notice-";

/// The file of a session's directory that holds notice `index` of request
/// `seq`.
pub fn notice_file(seq: u64, index: usize) -> String {
    format!("notice-{seq}-{index}.txt")
}

/// The saved text of a notice, `None` when `dir` has none. Blocking.
pub fn read_saved_notice(dir: &Path, seq: u64, index: usize) -> Option<String> {
    let path = dir.join(notice_file(seq, index));
    let read = || -> io::Result<String> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut bytes = Vec::new();
        file.take(SAVED_READ_CAP).read_to_end(&mut bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };
    match read() {
        Ok(text) => Some(text),
        Err(e) => {
            if e.kind() != io::ErrorKind::NotFound {
                tracing::debug!(path = %path.display(), error = %e, "cannot read a saved notice");
            }
            None
        }
    }
}

/// Saves notices into an open session's directory, up to a byte budget.
#[derive(Debug)]
pub(super) struct NoticeWriter {
    used: AtomicU64,
    cap: u64,
    /// The session is finished, so nothing may appear in its directory.
    closed: AtomicBool,
}

impl NoticeWriter {
    pub(super) fn new(cap: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            cap,
            closed: AtomicBool::new(false),
        }
    }

    /// Refuse every notice from now on, also one that is already staged.
    pub(super) fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Write `text` to a temporary file under `dir`. [`StagedNotice::keep`] gives
    /// it its name. Blocking.
    pub(super) fn stage(
        self: &Arc<Self>,
        dir: &Path,
        seq: u64,
        index: usize,
        text: &str,
    ) -> Result<StagedNotice, NoticeNotSaved> {
        let len = u64::try_from(text.len()).unwrap_or(u64::MAX);
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(len).filter(|&n| n <= self.cap)
            })
            .map_err(|_over| NoticeNotSaved::SessionLimit)?;
        let budget = Budget {
            writer: Arc::clone(self),
            len,
        };
        let write = || -> io::Result<tempfile::NamedTempFile> {
            let mut file = tempfile::Builder::new()
                .prefix(STAGED_PREFIX)
                .tempfile_in(dir)?;
            file.as_file_mut().write_all(text.as_bytes())?;
            Ok(file)
        };
        match write() {
            Ok(file) => Ok(StagedNotice {
                file,
                path: dir.join(notice_file(seq, index)),
                budget,
            }),
            Err(e) => {
                tracing::debug!(seq, index, error = %e, "cannot write an approval notice");
                Err(NoticeNotSaved::WriteFailed)
            }
        }
    }
}

/// A notice's share of the session's byte budget, given back when it drops.
#[derive(Debug)]
struct Budget {
    writer: Arc<NoticeWriter>,
    len: u64,
}

impl Budget {
    /// The text is saved, so its bytes stay counted.
    fn spend(mut self) {
        self.len = 0;
    }
}

impl Drop for Budget {
    fn drop(&mut self) {
        self.writer.used.fetch_sub(self.len, Ordering::Relaxed);
    }
}

/// A notice's text in a temporary file of its session. Dropping it removes the
/// file, as if it was never written.
#[derive(Debug)]
pub struct StagedNotice {
    file: tempfile::NamedTempFile,
    path: PathBuf,
    budget: Budget,
}

impl StagedNotice {
    /// Make the notice visible, whole, by rename. Blocking.
    pub fn keep(self) -> Result<(), NoticeNotSaved> {
        if self.budget.writer.closed.load(Ordering::Acquire) {
            return Err(NoticeNotSaved::WriteFailed);
        }
        match self.file.persist(&self.path) {
            Ok(_) => {
                self.budget.spend();
                Ok(())
            }
            Err(e) => {
                tracing::debug!(error = %e.error, "cannot save an approval notice");
                Err(NoticeNotSaved::WriteFailed)
            }
        }
    }
}

/// One request of a run, pending or over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalEntry {
    pub request: ApprovalRequestedRecord,
    pub requested_unix_ms: u64,
    /// The notices whose text was not saved, by index, and why.
    pub not_saved: Vec<(usize, NoticeNotSaved)>,
    /// `None` while the request is pending, and for good when the process died
    /// before the decision.
    pub decided: Option<(u64, ApprovalDecidedRecord)>,
}

impl ApprovalEntry {
    /// How the request ended, in one word, with its glyph: a row's. A request with
    /// no decision reads as `not decided`, so ask only once the run is over.
    pub fn verdict_words(&self) -> (&'static str, &'static str) {
        match self.decided.as_ref().map(|(_, d)| d.verdict) {
            Some(ApprovalVerdict::Approved) => ("✓", "approved"),
            Some(ApprovalVerdict::Rejected) => ("✗", "rejected"),
            Some(ApprovalVerdict::Cancelled) => ("–", "cancelled"),
            Some(ApprovalVerdict::Unknown) => ("–", "decided"),
            None => ("–", "not decided"),
        }
    }

    /// What decided the request, as in `by key (y)`. `None` when nothing did.
    pub fn by_words(&self) -> Option<&'static str> {
        let (_, d) = self.decided.as_ref()?;
        Some(d.by?.words(d.verdict == ApprovalVerdict::Approved))
    }

    /// The whole outcome, as in `✓ approved by key (y)`.
    pub fn outcome(&self) -> String {
        let (glyph, word) = self.verdict_words();
        let Some(by) = self.by_words() else {
            return format!("{glyph} {word}");
        };
        // The words for `NoPrompt` are a reason, not a decider.
        let no_prompt = self
            .decided
            .as_ref()
            .is_some_and(|(_, d)| d.by == Some(DecidedBy::NoPrompt));
        let comma = if no_prompt { "," } else { "" };
        format!("{glyph} {word}{comma} {by}")
    }

    /// Why the session has no text for notice `index`, when it recorded that.
    pub fn not_saved_reason(&self, index: usize) -> Option<NoticeNotSaved> {
        self.not_saved
            .iter()
            .find_map(|&(i, why)| (i == index).then_some(why))
    }

    /// What a viewer shows in place of notice `index`, which neither the session
    /// nor the store could give.
    pub fn why_unavailable(&self, index: usize) -> String {
        let why = self.not_saved_reason(index).map_or(
            "not saved in this session, and its source is gone or changed",
            NoticeNotSaved::reason,
        );
        format!("{NOTICE_UNAVAILABLE}: {why}")
    }
}

/// Every approval request of a run, in the order of their numbers.
#[derive(Debug, Clone, Default)]
pub struct ApprovalHistory {
    entries: Vec<Arc<ApprovalEntry>>,
    revision: u64,
}

impl ApprovalHistory {
    /// Every request, oldest first. Cheap to clone: a frame takes one copy.
    pub fn entries(&self) -> &[Arc<ApprovalEntry>] {
        &self.entries
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// A number that changes with every change of this history, so that a caller
    /// can tell whether what it made from it still holds.
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether request `seq` is over.
    pub fn is_decided(&self, seq: u64) -> bool {
        // Newest first, as in `entry`.
        let mut newest_first = self.entries.iter().rev();
        newest_first
            .find(|e| e.request.seq == seq)
            .is_some_and(|e| e.decided.is_some())
    }

    fn entry(&mut self, seq: u64) -> Option<&mut ApprovalEntry> {
        // Newest first: a decision is nearly always on a recent request.
        self.entries
            .iter_mut()
            .rev()
            .find(|e| e.request.seq == seq)
            .map(Arc::make_mut)
    }

    /// Fold `record`, written at `at_unix_ms`. Any other record is ignored, and
    /// so is a second decision of one request: the first is what happened.
    pub fn apply(&mut self, at_unix_ms: u64, record: &SessionRecordKind) {
        match record {
            SessionRecordKind::ApprovalRequested(r) => {
                self.entries.push(Arc::new(ApprovalEntry {
                    request: (**r).clone(),
                    requested_unix_ms: at_unix_ms,
                    not_saved: Vec::new(),
                    decided: None,
                }));
            }
            SessionRecordKind::ApprovalNoticeNotSaved { seq, index, reason } => {
                if let Some(e) = self.entry(*seq) {
                    e.not_saved.push((*index, *reason));
                }
            }
            SessionRecordKind::ApprovalDecided(d) => {
                if let Some(e) = self.entry(d.seq)
                    && e.decided.is_none()
                {
                    e.decided = Some((at_unix_ms, (**d).clone()));
                }
            }
            _ => return,
        }
        self.revision += 1;
    }

    /// How many requests were rejected.
    pub fn rejected(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| {
                e.decided
                    .as_ref()
                    .is_some_and(|(_, d)| d.verdict == ApprovalVerdict::Rejected)
            })
            .count()
    }
}

/// Where a session's saved notices are.
#[derive(Debug, Clone)]
pub enum SavedNotices {
    /// The session this process records, resolved when a notice is read: the view
    /// exists before the session opens.
    Own(Arc<super::SessionSlot>),
    /// The directory of a session that a viewer reads.
    Dir(PathBuf),
}

impl SavedNotices {
    /// [`read_saved_notice`] from this session.
    pub fn read(&self, seq: u64, index: usize) -> Option<String> {
        match self {
            Self::Own(slot) => read_saved_notice(&slot.dir()?, seq, index),
            Self::Dir(dir) => read_saved_notice(dir, seq, index),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::session::{ApprovalPromptNotice, SessionRecord};
    use std::os::unix::fs::PermissionsExt as _;

    fn requested(seq: u64) -> SessionRecordKind {
        SessionRecordKind::ApprovalRequested(Box::new(ApprovalRequestedRecord {
            seq,
            addr: "//a:b".into(),
            notices: vec![ApprovalPromptNotice::default()],
        }))
    }

    fn decided(seq: u64, verdict: ApprovalVerdict) -> SessionRecordKind {
        SessionRecordKind::ApprovalDecided(Box::new(ApprovalDecidedRecord {
            seq,
            verdict,
            by: Some(DecidedBy::Key),
            read: Vec::new(),
        }))
    }

    /// Save one notice of request `seq`, as the saver does.
    fn save(
        w: &Arc<NoticeWriter>,
        dir: &Path,
        (seq, index): (u64, usize),
        text: &str,
    ) -> Result<(), NoticeNotSaved> {
        w.stage(dir, seq, index, text)?.keep()
    }

    /// A run with no terminal says why it rejected, and how to let it run.
    #[test]
    fn a_rejection_without_a_terminal_says_what_to_do() {
        let mut h = ApprovalHistory::default();
        h.apply(1, &requested(1));
        h.apply(
            2,
            &SessionRecordKind::ApprovalDecided(Box::new(ApprovalDecidedRecord {
                seq: 1,
                verdict: ApprovalVerdict::Rejected,
                by: Some(DecidedBy::NoPrompt),
                read: Vec::new(),
            })),
        );
        assert_eq!(
            h.entries()[0].outcome(),
            "✗ rejected, no terminal to ask in (--auto-approve lets it run)"
        );
    }

    /// Notices past the budget are refused and leave no file, a smaller one
    /// that still fits is saved, and only the user can read what was saved.
    #[test]
    fn notice_budget_bounds_what_a_session_saves() {
        let dir = tempfile::tempdir().expect("tempdir");
        let w = Arc::new(NoticeWriter::new(10));
        assert_eq!(save(&w, dir.path(), (1, 0), "12345678"), Ok(()));
        assert_eq!(
            save(&w, dir.path(), (1, 1), "123"),
            Err(NoticeNotSaved::SessionLimit)
        );
        assert_eq!(save(&w, dir.path(), (2, 0), "12"), Ok(()));
        assert_eq!(read_saved_notice(dir.path(), 1, 1), None);
        assert_eq!(read_saved_notice(dir.path(), 2, 0).as_deref(), Some("12"));
        let mode = std::fs::metadata(dir.path().join(notice_file(1, 0)))
            .expect("saved")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    /// A write that fails, or is given up, gives its bytes back to the budget.
    #[test]
    fn a_notice_that_is_not_kept_frees_its_budget() {
        let dir = tempfile::tempdir().expect("tempdir");
        let w = Arc::new(NoticeWriter::new(4));
        assert_eq!(
            save(&w, &dir.path().join("gone"), (1, 0), "1234"),
            Err(NoticeNotSaved::WriteFailed)
        );
        drop(w.stage(dir.path(), 1, 0, "1234").expect("staged"));
        assert_eq!(save(&w, dir.path(), (1, 0), "1234"), Ok(()));
    }

    /// A planted symlink is not followed out of the session's directory.
    #[test]
    fn a_saved_notice_is_not_read_through_a_symlink() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other = dir.path().join("secret");
        std::fs::write(&other, "secret").expect("write");
        std::os::unix::fs::symlink(&other, dir.path().join(notice_file(1, 0))).expect("link");
        assert_eq!(read_saved_notice(dir.path(), 1, 0), None);
    }

    #[test]
    fn history_keeps_the_first_decision_and_ignores_unknown_requests() {
        let mut h = ApprovalHistory::default();
        h.apply(1, &requested(1));
        h.apply(2, &requested(2));
        h.apply(3, &decided(2, ApprovalVerdict::Rejected));
        h.apply(4, &decided(2, ApprovalVerdict::Cancelled));
        h.apply(5, &decided(9, ApprovalVerdict::Approved));
        let verdicts: Vec<_> = h
            .entries()
            .iter()
            .map(|e| e.decided.as_ref().map(|(at, d)| (*at, d.verdict)))
            .collect();
        assert_eq!(verdicts, [None, Some((3, ApprovalVerdict::Rejected))]);
        assert_eq!(h.rejected(), 1);
    }

    /// A newer heph may write a verdict, a decider or a reason this one does not
    /// know. The record still decodes, and the rest of it is kept.
    #[test]
    fn unknown_values_keep_their_record() {
        let line = r#"{"at_unix_ms":3,"session":{"type":"ApprovalDecided","seq":7,"verdict":"deferred","by":"robot"}}"#;
        let rec: SessionRecord = serde_json::from_str(line).expect("decodes");
        let Some(SessionRecordKind::ApprovalDecided(d)) = rec.session else {
            panic!("not a decision: {rec:?}");
        };
        assert_eq!(
            (d.seq, d.verdict, d.by),
            (7, ApprovalVerdict::Unknown, Some(DecidedBy::Unknown))
        );
        let line = r#"{"at_unix_ms":3,"session":{"type":"ApprovalNoticeNotSaved","seq":7,"index":0,"reason":"eaten"}}"#;
        let rec: SessionRecord = serde_json::from_str(line).expect("decodes");
        assert!(matches!(
            rec.session,
            Some(SessionRecordKind::ApprovalNoticeNotSaved {
                reason: NoticeNotSaved::Unknown,
                ..
            })
        ));
    }

    /// A newer heph may keep a notice somewhere this one does not know. The request
    /// still decodes, with its name and no source, and the other notices keep
    /// theirs.
    #[test]
    fn unknown_sources_keep_their_request() {
        let line = r#"{"at_unix_ms":3,"session":{"type":"ApprovalRequested","seq":7,"addr":"//a:b","notices":[
            {"name":"new","sources":[{"addr":"//a:p","origin":{"kind":"cloud","url":"u"}}]},
            {"name":"odd","sources":"elsewhere"},
            {"name":"old","sources":[{"addr":"//a:p","origin":{"kind":"cache","addr":"//a:p","revision":"r","hashout":"h"}}]}]}}"#;
        let rec: SessionRecord = serde_json::from_str(line).expect("decodes");
        let Some(SessionRecordKind::ApprovalRequested(r)) = rec.session else {
            panic!("not a request: {rec:?}");
        };
        let got: Vec<_> = r
            .notices
            .iter()
            .map(|n| (n.name.as_str(), n.sources.len()))
            .collect();
        assert_eq!(got, [("new", 0), ("odd", 0), ("old", 1)]);
    }
}
