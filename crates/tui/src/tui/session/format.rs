//! The on-disk shapes of a session directory, shared by the recorder (this
//! crate) and every viewer (`heph session …`, a future daemon's replies).
//!
//! The parts are versioned independently. A version is bumped only on an
//! incompatible change:
//!
//! - [`META_FORMAT`] versions the *directory contract*: the file names, the
//!   `lock` semantics, the id scheme, the cleanup rules. A viewer refuses a
//!   newer one with an error that names both versions ([`MetaError::TooNew`]).
//! - [`SNAPSHOT_VERSION`] versions [`SessionSnapshot`] as `status.json` holds it
//!   on disk. `heph session show --json` prints the snapshot's fields without
//!   this version.
//! - `events.ndjson` has no version. Changes to it only add, under the same skew
//!   rules as the plugin wire (`hcore::events` module docs).
//!
//! In all of them, a new field is `#[serde(default)]`, an unknown field is
//! ignored, and an unknown enum variant decodes to `Unknown`. There are no untagged
//! enums: they can decode to the wrong variant silently, with no error and no
//! `Unknown`.

use std::fmt;

use hcore::events::{BuildEvent, BuildEventKind};
pub use hcore::session_record::RunLogRecord;
use serde::{Deserialize, Serialize};

use super::id::SessionId;

/// The directory contract's version. See the module docs.
pub const META_FORMAT: u32 = 1;

/// [`SessionSnapshot`]'s version. See the module docs.
pub const SNAPSHOT_VERSION: u32 = 1;

/// The capability a session advertises when its process answers an in-flight
/// request (`inflight.request` → `inflight.txt`). A viewer does not ask a session
/// that does not list it, because the viewer would only wait until a timeout.
pub const CAPABILITY_INFLIGHT: &str = "inflight";

/// The capability of a session that records every approval request and its
/// decision. Without it, no such record means that an older heph wrote the
/// session, not that nothing asked.
pub const CAPABILITY_APPROVALS: &str = "approvals";

/// File names inside a session directory. Frozen for every format: cleanup and
/// `list` of a newer format's directory depend on `lock` meaning the same thing.
pub mod files {
    /// Written once at start, atomically.
    pub const META: &str = "meta.json";
    /// `flock(LOCK_EX)` held by the owner for its whole life. Held = alive.
    pub const LOCK: &str = "lock";
    /// The append-only record log, one JSON record per line.
    pub const EVENTS: &str = "events.ndjson";
    /// The latest [`super::SessionSnapshot`], rewritten atomically.
    pub const STATUS: &str = "status.json";
    /// Created by a viewer to ask for an in-flight report. It is the only file a
    /// viewer writes.
    pub const INFLIGHT_REQUEST: &str = "inflight.request";
    /// The in-flight report the owner wrote in answer.
    pub const INFLIGHT_REPORT: &str = "inflight.txt";
    /// Empty, created at the first approval request. Cleanup keeps a session
    /// that has it for longer, and must not read the records to know.
    pub const HAS_APPROVALS: &str = "has-approvals";
}

/// Which header a viewer renders the session with: the build counts, or `gc`'s
/// sweep totals. Comes from the view the command ran with
/// ([`crate::tui::TUIAppView::session_header`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeaderKind {
    #[default]
    Build,
    Gc,
    /// A header a newer heph knows about; a viewer falls back to `Build`.
    #[serde(other)]
    Unknown,
}

/// What a command's view says about how a viewer should title the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionHeader {
    pub kind: HeaderKind,
    /// The view's label (the TUI's bottom border, the line backend's first line).
    pub label: String,
}

/// `meta.json`: who the session is. Written once, before the lock is taken.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMeta {
    /// [`META_FORMAT`] of the heph that wrote it.
    pub format: u32,
    pub id: SessionId,
    /// The process that owns the session. It does not identify the session: the id
    /// does, and under a daemon one pid would hold many sessions.
    pub owner_pid: u32,
    pub started_unix_ms: u64,
    pub heph_version: String,
    /// The command line, lossily decoded. A session records nothing that the
    /// terminal would not have shown.
    #[serde(default)]
    pub argv: Vec<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub workspace_root: Option<String>,
    /// The workspace's resolved home (`.heph/` by default).
    #[serde(default)]
    pub home_dir: Option<String>,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub header: HeaderKind,
    /// Whether the run drew the interactive TUI (else the line backend).
    #[serde(default)]
    pub interactive: bool,
    /// What the owner answers besides writing its records, e.g.
    /// [`CAPABILITY_INFLIGHT`].
    #[serde(default)]
    pub capabilities: Vec<String>,
}

/// Why a `meta.json` could not be used.
#[derive(Debug)]
pub enum MetaError {
    /// Written by a heph whose directory contract this one does not know.
    TooNew { found: u32, supported: u32 },
    /// Not a `meta.json` this heph can read.
    Invalid(serde_json::Error),
}

impl fmt::Display for MetaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooNew { found, supported } => write!(
                f,
                "session format {found} needs a newer heph (this heph reads format {supported})"
            ),
            Self::Invalid(e) => write!(f, "unreadable session meta.json: {e}"),
        }
    }
}

impl std::error::Error for MetaError {}

impl SessionMeta {
    /// Decode a `meta.json`. Refuses a newer [`META_FORMAT`] with an error that
    /// names both versions, *before* it decodes the rest: a newer format may have
    /// changed any other field.
    pub fn decode(bytes: &[u8]) -> Result<Self, MetaError> {
        #[derive(Deserialize)]
        struct Probe {
            format: u32,
        }
        let probe: Probe = serde_json::from_slice(bytes).map_err(MetaError::Invalid)?;
        if probe.format > META_FORMAT {
            return Err(MetaError::TooNew {
                found: probe.format,
                supported: META_FORMAT,
            });
        }
        serde_json::from_slice(bytes).map_err(MetaError::Invalid)
    }

    /// Whether the owner answers in-flight requests.
    pub fn has_capability(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }
}

/// One line of `events.ndjson`.
///
/// Both keys are optional. A build event has `kind`: a [`BuildEventKind`] encoded
/// exactly as on the plugin wire, so a `BuildEvent`'s own JSON *is* a valid
/// record. A session record has `session`. A reader skips a line with neither. It
/// skips and counts a line that does not decode ([`super::reader::RecordReader`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub at_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<BuildEventKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionRecordKind>,
}

impl SessionRecord {
    /// The record's build event, if it carries one.
    pub fn build_event(&self) -> Option<BuildEvent> {
        self.kind.as_ref().map(|kind| BuildEvent {
            fetch: None,
            at_unix_ms: self.at_unix_ms,
            kind: kind.clone(),
        })
    }

    /// A session-only record stamped `at_unix_ms`.
    pub fn session(at_unix_ms: u64, kind: SessionRecordKind) -> Self {
        Self {
            at_unix_ms,
            kind: None,
            session: Some(kind),
        }
    }
}

/// The records only a session has. They are not [`BuildEventKind`] variants,
/// because a plugin hook must not receive them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum SessionRecordKind {
    /// A line the terminal showed, at the terminal's filter (so `debug!` too
    /// under `-v`). It is lossy UTF-8 and stored without escapes: a viewer must
    /// escape control bytes on output. `level` is empty for a diagnostic the
    /// process wrote to the sink itself.
    Log {
        #[serde(default)]
        level: String,
        #[serde(default)]
        msg: String,
        /// The line's number in this process's log sink, from 1. A replay after a
        /// full screen selects lines by it.
        #[serde(default)]
        seq: u64,
    },
    /// The process is exiting. Written before the lock is released, so "lock
    /// free and no `End`" means exactly "crashed".
    End {
        /// `None`: killed by a signal, or a panic before an exit code existed.
        #[serde(default)]
        exit_code: Option<i32>,
        #[serde(default)]
        panicked: bool,
    },
    /// `events.ndjson` reached its size cap, and no build event follows. `End`,
    /// `InflightWritten`, `Finished`, `Output`, `Label`, `RunLog` and an
    /// `Approval` that clears the prompt still do. `Log` records follow until the
    /// bytes they add past the cap reach `LOG_CEILING` (256 MiB), and are then
    /// dropped. `status.json` is still updated.
    Truncated,
    /// The owner answered an in-flight request: `inflight.txt` is fresh.
    InflightWritten,
    /// The TUI's label changed during the run, for example when `heph run` learns
    /// that it invokes an entrypoint. `meta.json`'s `label` is only the first one.
    Label {
        #[serde(default)]
        label: String,
    },
    /// The approval prompt the TUI shows, or `None` when none is pending, and the
    /// standing Y/N decision in force. The prompt's keys act on the run, so a
    /// viewer shows the prompt without them. The record does not hold a notice's
    /// text: that is in a file beside the log, see [`super::approvals`]. Written
    /// past the cap too, so that a viewer of a long build still finds the notice
    /// sources and the standing decision.
    Approval {
        #[serde(default)]
        prompt: Option<Box<ApprovalPrompt>>,
        /// Absent when there is no standing decision. A value this heph does not
        /// know reads as `None`. An error would drop the whole record, and the
        /// prompt with it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            deserialize_with = "lenient_standing"
        )]
        standing: Option<ApprovalStanding>,
    },
    /// The TUI was torn down at `at_unix_ms`. Its final summary measured the
    /// elapsed time against that time. The terminal printed what follows (`Log`,
    /// `Output`) below that summary.
    Finished {
        /// The user stopped the run, so its summary said `stopped`. Absent
        /// (and so `false`) when not stopped.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stopped: bool,
    },
    /// Text the process wrote directly to its terminal and not through the log: the
    /// rendered failure report. Stored without escapes, like `Log`. Text longer
    /// than 1 MiB is cut there, with a marker line.
    Output {
        #[serde(default)]
        text: String,
    },
    /// A run's live log was created. `file`, relative to `meta.json`'s home, says
    /// where the run writes its output. Written past the cap too, so a follower
    /// finds a run that starts after the cap. Trust it only while the session's
    /// lock is held and no `ExecuteEnd` for the addr follows it. Read it through
    /// [`super::run_logs`], and never join `file` to a path directly.
    RunLog(Box<RunLogRecord>),
    /// A target asked for approval. Every request has one, also a request that no
    /// prompt showed (a standing Y/N, `--auto-approve`, a run with no terminal).
    /// Written past the cap too, like `ApprovalDecided`.
    ApprovalRequested(Box<ApprovalRequestedRecord>),
    /// The text of notice `index` of request `seq` is not in the session's
    /// directory. A notice with no such record, and no file, was not saved because
    /// the request was cancelled first, or the process or its recorder stopped.
    ApprovalNoticeNotSaved {
        #[serde(default)]
        seq: u64,
        #[serde(default)]
        index: usize,
        #[serde(default)]
        reason: NoticeNotSaved,
    },
    /// A request is over. A request without one is pending while the session is
    /// live, and was never decided once it ended.
    ApprovalDecided(Box<ApprovalDecidedRecord>),
    /// A record a newer heph writes.
    #[serde(other)]
    Unknown,
}

/// [`SessionRecordKind::ApprovalRequested`]: the request's number, unique in
/// the session, its target, and its notices with the sources they were read
/// from. The text is in a file beside the log, see [`super::approvals`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRequestedRecord {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub addr: String,
    #[serde(default)]
    pub notices: Vec<ApprovalPromptNotice>,
}

/// [`SessionRecordKind::ApprovalDecided`]: how request `seq` ended.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalDecidedRecord {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub verdict: ApprovalVerdict,
    /// Absent for a cancelled request, which nobody decided.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<DecidedBy>,
    /// The notices that were on screen before the decision, by name.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub read: Vec<String>,
}

/// How an approval request ended.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalVerdict {
    Approved,
    Rejected,
    /// The target was cancelled while it waited.
    Cancelled,
    /// A verdict a newer heph writes.
    #[default]
    #[serde(other)]
    Unknown,
}

/// What decided an approval request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DecidedBy {
    /// y or n, on that request.
    Key,
    /// A standing Y or N.
    Standing,
    /// `--auto-approve`.
    AutoApprove,
    /// The run had no terminal to ask in, and no `--auto-approve`.
    NoPrompt,
    /// A decider a newer heph writes.
    #[serde(other)]
    Unknown,
}

impl DecidedBy {
    /// What decided, as the decision line, the Approvals tab, the approval view
    /// and `heph session approvals` say it: `by key (y)`. For
    /// [`NoPrompt`](Self::NoPrompt) it is the reason, and what to do about it.
    pub fn words(self, approved: bool) -> &'static str {
        match (self, approved) {
            (Self::Key, true) => "by key (y)",
            (Self::Key, false) => "by key (n)",
            (Self::Standing, true) => "by standing approval (Y)",
            (Self::Standing, false) => "by standing rejection (N)",
            (Self::AutoApprove, _) => "by --auto-approve",
            (Self::NoPrompt, _) => "no terminal to ask in (--auto-approve lets it run)",
            (Self::Unknown, _) => "by a newer heph",
        }
    }
}

/// Why a notice's text is not in the session's directory.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeNotSaved {
    /// The session already holds [`super::approvals::NOTICES_CAP`] bytes of them.
    SessionLimit,
    /// The text could not be read when the target asked.
    ReadFailed,
    /// The file could not be written.
    WriteFailed,
    /// Reading and writing it took longer than the target may wait for it
    /// ([`SAVE_WAIT`](crate::tui::approval::SAVE_WAIT)).
    TimedOut,
    /// A reason a newer heph writes.
    #[default]
    #[serde(other)]
    Unknown,
}

impl NoticeNotSaved {
    /// The reason in words, after "notice unavailable: ".
    pub fn reason(self) -> &'static str {
        match self {
            Self::SessionLimit => "not saved, this session reached its 64 MiB limit for notices",
            Self::ReadFailed => "not saved, heph could not read it when the target asked",
            Self::WriteFailed => "not saved, heph could not write it to the session",
            Self::TimedOut => "not saved, to read and write it took more than 2 seconds",
            Self::Unknown => "not saved",
        }
    }
}

/// A pending approval prompt as [`SessionRecordKind::Approval`] records it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPrompt {
    /// Every pending request, oldest first. The prompt row names the first one. An
    /// attached viewer's Approvals tab and approval view show the whole queue.
    /// Never empty in a written record: with no pending request, the prompt is
    /// absent.
    #[serde(default)]
    pub queue: Vec<ApprovalQueued>,
}

/// One pending request of [`ApprovalPrompt::queue`]: its number, its target and
/// its notices. A notice says where its text comes from, never the text itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalQueued {
    #[serde(default)]
    pub seq: u64,
    #[serde(default)]
    pub addr: String,
    /// When the request was queued. The viewer measures the wait from this time.
    #[serde(default)]
    pub queued_at_unix_ms: u64,
    #[serde(default)]
    pub notices: Vec<ApprovalPromptNotice>,
}

/// One notice of an approval request: where its text comes from, not what it
/// says. The session saves the text in a file of its own
/// ([`super::approvals`]). A reader that finds no such file uses these sources to
/// read it from the store: heph's local cache, or a source file in the workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalPromptNotice {
    #[serde(default)]
    pub name: String,
    /// The artifacts the notice's text is kept in, in order. Empty when another
    /// heph wrote a source that this one does not know.
    #[serde(default, deserialize_with = "known_sources")]
    pub sources: Vec<hcore::approval_notice::NoticeSource>,
}

/// A notice's sources, or none when one of them has an unknown shape. Without
/// this, one such source would lose the whole record, and with it the request.
fn known_sources<'de, D>(d: D) -> Result<Vec<hcore::approval_notice::NoticeSource>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let sources = serde_json::Value::deserialize(d)?;
    Ok(serde_json::from_value(sources).unwrap_or_default())
}

impl ApprovalPromptNotice {
    /// The notice's text. `read` (the engine's `read_notice_from_store`, capped)
    /// reads it from [`Self::sources`] under `roots`: the session's home and its
    /// `meta.workspace_root`. Returns
    /// [`hcore::approval_notice::NOTICE_UNAVAILABLE`] when a source is not where it
    /// was recorded, or when the record names none. This blocks, so do not call it
    /// on the render task.
    pub fn read(
        &self,
        roots: &hcore::approval_notice::NoticeRoots,
        read: hcore::approval_notice::ReadNotice,
    ) -> Result<String, NoticeUnavailable> {
        if self.sources.is_empty() {
            return Err(NoticeUnavailable);
        }
        read(roots, &self.sources).ok_or(NoticeUnavailable)
    }
}

/// A recorded notice could not be read back. Show
/// [`hcore::approval_notice::NOTICE_UNAVAILABLE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoticeUnavailable;

impl std::fmt::Display for NoticeUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(hcore::approval_notice::NOTICE_UNAVAILABLE)
    }
}

/// A standing approval decision: after Y (or N), every request of the build
/// is approved (or rejected) without a prompt, until the build ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStanding {
    /// Y: shown as `auto-approving (Y)`.
    Approve,
    /// N: shown as `auto-rejecting (N)`.
    Reject,
}

/// `Approval.standing` as this heph knows it: a value a newer writer added
/// decodes as `None`.
fn lenient_standing<'de, D>(d: D) -> Result<Option<ApprovalStanding>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Lenient {
        Known(ApprovalStanding),
        Unknown(serde::de::IgnoredAny),
    }
    Ok(match Option::<Lenient>::deserialize(d)? {
        Some(Lenient::Known(s)) => Some(s),
        Some(Lenient::Unknown(_)) | None => None,
    })
}

impl ApprovalStanding {
    /// The indicator the line, the title row and `heph session show` print.
    pub fn indicator(self) -> &'static str {
        match self {
            Self::Approve => "auto-approving (Y)",
            Self::Reject => "auto-rejecting (N)",
        }
    }
}

/// The most entries each list of a `status.json` snapshot keeps. `totals` holds
/// each list's full length. A viewer that needs every entry folds `events.ndjson`
/// instead.
pub const STATUS_LIST_CAP: usize = 100;

/// `status.json`, a viewer's `--json`, and later a daemon's reply: what the
/// session is doing now.
///
/// In `status.json` each list holds at most its first [`STATUS_LIST_CAP`]
/// entries, so the file stays small whatever the size of the build. `totals` says
/// how long each list really is and whether it was cut. A fold of the event log
/// (`show`, `attach`) has every entry, and says `truncated: false`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// [`SNAPSHOT_VERSION`] of the heph that wrote it.
    pub version: u32,
    /// The first and the latest build event's server timestamp.
    #[serde(default)]
    pub first_event_unix_ms: Option<u64>,
    #[serde(default)]
    pub last_event_unix_ms: Option<u64>,
    #[serde(default)]
    pub counts: SnapshotCounts,
    /// Targets with an operation open (executing, reading or writing a cache),
    /// oldest first.
    #[serde(default)]
    pub running: Vec<RunningTarget>,
    /// Targets blocked on a result lock, on admission, on a remote cache's
    /// credential or on the download of a plugin's asset, sorted.
    #[serde(default)]
    pub waiting: Vec<String>,
    /// Failed targets, in failure order.
    #[serde(default)]
    pub failed: Vec<String>,
    #[serde(default)]
    pub lock_waits: Vec<LockWaitEntry>,
    #[serde(default)]
    pub admission_waits: Vec<AdmissionWaitEntry>,
    #[serde(default)]
    pub credential_waits: Vec<CredentialWaitEntry>,
    /// Has no entry in `totals`, because `waiting` counts its targets.
    #[serde(default)]
    pub download_waits: Vec<DownloadWaitEntry>,
    /// Each list's full length, and whether the list above was cut to
    /// [`STATUS_LIST_CAP`].
    #[serde(default)]
    pub totals: ListTotals,
    /// `events.ndjson` reached its cap, so a fold of it has less than this snapshot.
    #[serde(default)]
    pub truncated: bool,
    /// Set once the process wrote its `End`.
    #[serde(default)]
    pub end: Option<SessionEnd>,
}

/// One list's full length, and whether the snapshot's copy was cut.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape,
)]
pub struct ListTotal {
    #[serde(default)]
    pub total: u64,
    #[serde(default)]
    pub truncated: bool,
}

impl ListTotal {
    /// The full length of a list of `len` entries, of which the snapshot keeps
    /// at most `cap`.
    pub fn of(len: usize, cap: usize) -> Self {
        Self {
            total: u64::try_from(len).unwrap_or(u64::MAX),
            truncated: len > cap,
        }
    }
}

/// [`SessionSnapshot::totals`]: one [`ListTotal`] per list.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape,
)]
pub struct ListTotals {
    #[serde(default)]
    pub running: ListTotal,
    #[serde(default)]
    pub waiting: ListTotal,
    #[serde(default)]
    pub failed: ListTotal,
    #[serde(default)]
    pub lock_waits: ListTotal,
    #[serde(default)]
    pub admission_waits: ListTotal,
    #[serde(default)]
    pub credential_waits: ListTotal,
}

impl ListTotals {
    /// Whether any list was cut.
    pub fn any_truncated(&self) -> bool {
        [
            self.running,
            self.waiting,
            self.failed,
            self.lock_waits,
            self.admission_waits,
            self.credential_waits,
        ]
        .iter()
        .any(|t| t.truncated)
    }
}

impl Default for SessionSnapshot {
    fn default() -> Self {
        Self {
            version: SNAPSHOT_VERSION,
            first_event_unix_ms: None,
            last_event_unix_ms: None,
            counts: SnapshotCounts::default(),
            running: Vec::new(),
            waiting: Vec::new(),
            failed: Vec::new(),
            lock_waits: Vec::new(),
            admission_waits: Vec::new(),
            credential_waits: Vec::new(),
            download_waits: Vec::new(),
            totals: ListTotals::default(),
            truncated: false,
            end: None,
        }
    }
}

/// A [`SessionSnapshot`] written by a heph this one cannot read.
#[derive(Debug)]
pub enum SnapshotError {
    TooNew { found: u32, supported: u32 },
    Invalid(serde_json::Error),
}

impl fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooNew { found, supported } => write!(
                f,
                "session snapshot version {found} needs a newer heph (this heph reads version {supported})"
            ),
            Self::Invalid(e) => write!(f, "unreadable session snapshot: {e}"),
        }
    }
}

impl std::error::Error for SnapshotError {}

impl SessionSnapshot {
    /// Decode a snapshot. Refuses a newer [`SNAPSHOT_VERSION`] with an error that
    /// names both versions.
    pub fn decode(bytes: &[u8]) -> Result<Self, SnapshotError> {
        #[derive(Deserialize)]
        struct Probe {
            version: u32,
        }
        let probe: Probe = serde_json::from_slice(bytes).map_err(SnapshotError::Invalid)?;
        if probe.version > SNAPSHOT_VERSION {
            return Err(SnapshotError::TooNew {
                found: probe.version,
                supported: SNAPSHOT_VERSION,
            });
        }
        serde_json::from_slice(bytes).map_err(SnapshotError::Invalid)
    }
}

/// The header's numbers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct SnapshotCounts {
    /// Matched top-level targets so far. `None` before the matcher reported.
    #[serde(default)]
    pub matched: Option<u64>,
    /// Whether `matched` is final.
    #[serde(default)]
    pub matched_complete: bool,
    /// Matched targets that finished.
    #[serde(default)]
    pub matched_done: u64,
    /// Matched targets that finished from the cache. A hit announced on a target
    /// that is still running counts when the target ends.
    #[serde(default)]
    pub matched_cached: u64,
    /// Every target that finished, matched or not.
    #[serde(default)]
    pub finished: u64,
    /// Targets between their result's start and end.
    #[serde(default)]
    pub in_flight: u64,
    /// Targets whose driver ran to success.
    #[serde(default)]
    pub executed: u64,
    /// Targets that failed. A target that a stop ended (Ctrl-C, or fail-fast after
    /// another target failed) is not counted here and is not in the snapshot's
    /// `failed` list. It counts only in `finished`. Snapshots from older hephs do
    /// count those here.
    #[serde(default)]
    pub failed: u64,
    /// Running targets that are in no `waiting` entry. Counted over the full lists,
    /// because `running` and `waiting` in `status.json` may each be cut. With it, a
    /// viewer can still tell that every running target waits. `None` when an older
    /// heph wrote the snapshot: a viewer then compares the lists.
    #[serde(default)]
    pub running_unblocked: Option<u64>,
}

/// A target with an operation open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct RunningTarget {
    pub addr: String,
    /// `execute`, `local_cache_write`, `remote_cache_read`, …. A viewer shows an
    /// unknown name as it is.
    pub op: String,
    /// When the open operation started.
    pub since_unix_ms: u64,
}

/// A target blocked on its result lock.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct LockWaitEntry {
    pub addr: String,
    /// The process holding the lock, when it could be named. A viewer maps it to
    /// that process's session.
    #[serde(default)]
    pub holder_pid: Option<u32>,
    /// Set with no pid: the target waits for readers of the cached revision.
    #[serde(default)]
    pub in_use_by_readers: bool,
    pub since_unix_ms: u64,
}

/// A target that has waited for admission longer than the notice threshold.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct AdmissionWaitEntry {
    pub addr: String,
    pub pool: String,
    pub need: u64,
    pub free: u64,
    pub ahead: u64,
    pub since_unix_ms: u64,
}

/// A target waiting for a remote cache's credential before its lookup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct CredentialWaitEntry {
    pub addr: String,
    /// The credential's address.
    pub credential: String,
    pub since_unix_ms: u64,
}

/// A target waiting for the download of a plugin's asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadWaitEntry {
    pub addr: String,
    pub plugin: String,
    /// As the plugin's manifest names it.
    pub asset: String,
    pub since_unix_ms: u64,
}

/// How the session ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, output_derive::Shape)]
pub struct SessionEnd {
    pub at_unix_ms: u64,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub panicked: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> SessionMeta {
        SessionMeta {
            format: META_FORMAT,
            id: SessionId::new(1_763_000_000_000, 3),
            owner_pid: 42,
            started_unix_ms: 1_763_000_000_000,
            heph_version: "v0.0.0-dev".into(),
            argv: vec!["heph".into(), "run".into()],
            cwd: Some("/w".into()),
            workspace_root: Some("/w".into()),
            home_dir: Some("/w/.heph".into()),
            label: "run".into(),
            header: HeaderKind::Build,
            interactive: false,
            capabilities: vec![CAPABILITY_INFLIGHT.into()],
        }
    }

    /// A viewer refuses a newer directory format and names both versions. It does so
    /// before it reads fields that the newer format may have changed (here, an id
    /// it cannot parse).
    #[test]
    fn newer_format_is_refused_by_name() {
        let json = br#"{"format": 9, "id": "not-an-id-in-format-9"}"#;
        let err = SessionMeta::decode(json).expect_err("format 9 is refused");
        assert!(
            matches!(
                err,
                MetaError::TooNew {
                    found: 9,
                    supported: META_FORMAT
                }
            ),
            "{err:?}"
        );
        let text = err.to_string();
        assert!(
            text.contains("format 9") && text.contains(&format!("format {META_FORMAT}")),
            "{text}"
        );

        let m = meta();
        let bytes = serde_json::to_vec(&m).expect("encode");
        assert_eq!(SessionMeta::decode(&bytes).expect("own format decodes"), m);
    }

    /// A missing field gets its default, an unknown field is ignored, and an unknown
    /// header kind decodes to `Unknown`.
    #[test]
    fn meta_tolerates_missing_and_unknown_fields() {
        let json = br#"{"format":1,"id":"0000000001","owner_pid":7,"started_unix_ms":0,
            "heph_version":"v1","header":"cache_report","from_the_future":true}"#;
        let m = SessionMeta::decode(json).expect("decodes");
        assert_eq!(m.header, HeaderKind::Unknown);
        assert!(m.argv.is_empty() && m.capabilities.is_empty());
        assert!(!m.has_capability(CAPABILITY_INFLIGHT));
    }

    /// A `status.json` from an older heph has no `credential_waits` and no
    /// `download_waits`, under the same version. It must still read, with both
    /// lists empty.
    #[test]
    fn snapshot_without_the_newer_waits_decodes() {
        let json = br#"{"version":1,"waiting":["//a:b"],
            "totals":{"waiting":{"total":1,"truncated":false}}}"#;
        let s = SessionSnapshot::decode(json).expect("decodes");
        assert_eq!(s.waiting, ["//a:b"]);
        assert!(s.credential_waits.is_empty() && s.download_waits.is_empty());
        assert_eq!(s.totals.credential_waits, ListTotal::default());
    }

    /// An event record is the plugin wire's `BuildEvent` byte for byte. An unknown
    /// kind of build event or of session record decodes as `Unknown`.
    #[test]
    fn unknown_record_decodes_as_unknown() {
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 5,
            kind: BuildEventKind::ResultStart {
                addr: "//a:b".into(),
            },
        };
        let wire = serde_json::to_string(&ev).expect("encode event");
        let rec = SessionRecord {
            at_unix_ms: 5,
            kind: Some(ev.kind.clone()),
            session: None,
        };
        assert_eq!(serde_json::to_string(&rec).expect("encode record"), wire);

        let future_event: SessionRecord =
            serde_json::from_str(r#"{"at_unix_ms":1,"kind":{"type":"FromTheFuture","x":1}}"#)
                .expect("an unknown event kind decodes");
        assert!(matches!(future_event.kind, Some(BuildEventKind::Unknown)));

        let future_session: SessionRecord =
            serde_json::from_str(r#"{"at_unix_ms":1,"session":{"type":"Paused","why":"x"}}"#)
                .expect("an unknown session kind decodes");
        assert_eq!(future_session.session, Some(SessionRecordKind::Unknown));

        let end: SessionRecord =
            serde_json::from_str(r#"{"at_unix_ms":1,"session":{"type":"End"}}"#)
                .expect("an End with no fields decodes");
        assert_eq!(
            end.session,
            Some(SessionRecordKind::End {
                exit_code: None,
                panicked: false
            })
        );
    }

    /// Each view record round-trips under its wire `type`. An older reader that does
    /// not know the record (here, an unknown `type`) reads it as `Unknown`, and the
    /// stream does not fail.
    #[test]
    fn view_records_round_trip() {
        let prompt = ApprovalPrompt {
            queue: vec![ApprovalQueued {
                seq: 4,
                addr: "//a:gated".into(),
                queued_at_unix_ms: 1_700_000_000_000,
                notices: vec![ApprovalPromptNotice {
                    name: "terms".into(),
                    sources: vec![
                        hcore::approval_notice::NoticeSource {
                            addr: "//a:terms".into(),
                            origin: hcore::approval_notice::NoticeOrigin::Cache {
                                addr: "//a:terms".into(),
                                revision: "abc123_1700000000000000000".into(),
                                hashout: "def456".into(),
                            },
                        },
                        hcore::approval_notice::NoticeSource {
                            addr: "//@heph/fs:file@f=a/TERMS".into(),
                            origin: hcore::approval_notice::NoticeOrigin::View {
                                source: Box::new(hcore::approval_notice::NoticeOrigin::File {
                                    path: "a/TERMS".into(),
                                    out_path: "a/TERMS".into(),
                                    x: false,
                                    hashout: "0f0f".into(),
                                }),
                                paths: vec![("a/TERMS".into(), "TERMS".into())],
                            },
                        },
                    ],
                }],
            }],
        };
        for (kind, ty) in [
            (
                SessionRecordKind::Label {
                    label: "Invoking //a:b".into(),
                },
                "Label",
            ),
            (
                SessionRecordKind::Approval {
                    prompt: Some(Box::new(prompt)),
                    standing: None,
                },
                "Approval",
            ),
            (
                SessionRecordKind::Approval {
                    prompt: None,
                    standing: Some(ApprovalStanding::Reject),
                },
                "Approval",
            ),
            (SessionRecordKind::Finished { stopped: false }, "Finished"),
            (SessionRecordKind::Finished { stopped: true }, "Finished"),
            (
                SessionRecordKind::Output {
                    text: "× target failed\n\u{1b}[31mred\u{1b}[0m\n".into(),
                },
                "Output",
            ),
            (
                SessionRecordKind::RunLog(Box::new(RunLogRecord {
                    addr: "//a:b".into(),
                    hashin: "abc123".into(),
                    file: "runs/02kf5/17.log".into(),
                })),
                "RunLog",
            ),
        ] {
            let rec = SessionRecord::session(7, kind);
            let json = serde_json::to_string(&rec).expect("encode");
            assert!(json.contains(&format!(r#""type":"{ty}""#)), "{json}");
            let back: SessionRecord = serde_json::from_str(&json).expect("decode");
            assert_eq!(back.session, rec.session, "{json}");
            assert_eq!(back.at_unix_ms, 7);
            // What an older reader sees: the same record under a name it lacks.
            let older = json.replace(&format!(r#""type":"{ty}""#), r#""type":"NotYetKnown""#);
            let old: SessionRecord = serde_json::from_str(&older).expect("decode as unknown");
            assert_eq!(old.session, Some(SessionRecordKind::Unknown), "{older}");
        }
    }

    /// `Finished` writes `stopped` only when it is true. Otherwise the record is only
    /// `{"type":"Finished"}`, which reads back as not stopped.
    #[test]
    fn finished_writes_stopped_only_when_set() {
        let plain = SessionRecord::session(7, SessionRecordKind::Finished { stopped: false });
        let json = serde_json::to_string(&plain).expect("encode");
        assert!(
            json.ends_with(r#""session":{"type":"Finished"}}"#),
            "{json}"
        );
        let back: SessionRecord = serde_json::from_str(&json).expect("decode");
        assert_eq!(
            back.session,
            Some(SessionRecordKind::Finished { stopped: false })
        );

        let stopped = SessionRecord::session(7, SessionRecordKind::Finished { stopped: true });
        let json = serde_json::to_string(&stopped).expect("encode");
        assert!(json.contains(r#""stopped":true"#), "{json}");
        let back: SessionRecord = serde_json::from_str(&json).expect("decode");
        assert_eq!(back.session, stopped.session);
    }

    /// A notice with no recorded sources reads as unavailable, and the store is not
    /// asked. A record without `sources` decodes as such a notice. A notice with
    /// sources is read from them.
    #[test]
    fn notice_reads_through_the_store_by_its_sources() {
        use hcore::approval_notice::{NoticeOrigin, NoticeRoots, NoticeSource};
        fn store(roots: &NoticeRoots, sources: &[NoticeSource]) -> Option<String> {
            assert!(
                !sources.is_empty(),
                "a notice with no sources reaches the store"
            );
            let NoticeOrigin::Cache { revision, .. } = &sources[0].origin else {
                panic!("not a cache origin: {sources:?}");
            };
            Some(format!(
                "{}@{revision} in {}",
                sources[0].addr,
                roots.home.display()
            ))
        }
        fn never(_: &NoticeRoots, _: &[NoticeSource]) -> Option<String> {
            None
        }
        let json = r#"{"at_unix_ms":3,"session":{"type":"Approval","prompt":{"queue":[{"seq":1,"addr":"//a:b","notices":[{"name":"plan"}]}]}}}"#;
        let rec: SessionRecord = serde_json::from_str(json).expect("decode");
        let Some(SessionRecordKind::Approval { prompt, .. }) = rec.session else {
            panic!("not an Approval: {rec:?}");
        };
        let mut notice = prompt.expect("prompt").queue[0].notices[0].clone();
        let roots = NoticeRoots {
            home: "/nonexistent-heph-home".into(),
            root: "/nonexistent-heph-root".into(),
        };
        assert_eq!(notice.read(&roots, store), Err(NoticeUnavailable));
        assert_eq!(NoticeUnavailable.to_string(), "notice unavailable");

        notice.sources = vec![NoticeSource {
            addr: "//a:plan".into(),
            origin: NoticeOrigin::Cache {
                addr: "//a:plan".into(),
                revision: "h1".into(),
                hashout: "o1".into(),
            },
        }];
        assert_eq!(
            notice.read(&roots, store).as_deref(),
            Ok("//a:plan@h1 in /nonexistent-heph-home")
        );
        assert_eq!(notice.read(&roots, never), Err(NoticeUnavailable));
    }

    /// A newer heph may write an `Approval` with a standing decision that this heph
    /// does not know. Only the decision then reads as `None`: the prompt is kept.
    #[test]
    fn approval_record_with_an_unknown_standing_keeps_its_prompt() {
        for standing in [r#""approve_once""#, r#"{"later":1}"#, "7"] {
            let json = format!(
                r#"{{"at_unix_ms":3,"session":{{"type":"Approval","prompt":{{"queue":[{{"seq":1,"addr":"//a:b"}}]}},"standing":{standing}}}}}"#
            );
            let rec: SessionRecord = serde_json::from_str(&json).expect("decode");
            let Some(SessionRecordKind::Approval { prompt, standing }) = rec.session else {
                panic!("not an Approval: {rec:?}");
            };
            assert_eq!(standing, None, "{json}");
            assert_eq!(prompt.expect("the prompt survives").queue[0].addr, "//a:b");
        }
        // A known value still decodes.
        let json =
            r#"{"at_unix_ms":3,"session":{"type":"Approval","prompt":null,"standing":"reject"}}"#;
        let rec: SessionRecord = serde_json::from_str(json).expect("decode");
        let Some(SessionRecordKind::Approval { standing, .. }) = rec.session else {
            panic!("not an Approval: {rec:?}");
        };
        assert_eq!(standing, Some(ApprovalStanding::Reject));
    }

    /// The snapshot round-trips. A newer version is refused with an error that names
    /// both versions.
    #[test]
    fn snapshot_json_is_versioned() {
        let snap = SessionSnapshot {
            last_event_unix_ms: Some(9),
            failed: vec!["//a:b".into()],
            lock_waits: vec![LockWaitEntry {
                addr: "//a:c".into(),
                holder_pid: Some(77),
                in_use_by_readers: false,
                since_unix_ms: 3,
            }],
            end: Some(SessionEnd {
                at_unix_ms: 10,
                exit_code: Some(1),
                panicked: false,
            }),
            ..SessionSnapshot::default()
        };
        let bytes = serde_json::to_vec(&snap).expect("encode");
        assert_eq!(SessionSnapshot::decode(&bytes).expect("decode"), snap);

        let newer = format!(r#"{{"version":{}}}"#, SNAPSHOT_VERSION + 1);
        let err = SessionSnapshot::decode(newer.as_bytes()).expect_err("newer refused");
        let text = err.to_string();
        assert!(
            text.contains(&format!("version {}", SNAPSHOT_VERSION + 1))
                && text.contains(&format!("version {SNAPSHOT_VERSION}")),
            "{text}"
        );
        let minimal: SessionSnapshot =
            SessionSnapshot::decode(br#"{"version":1}"#).expect("every field defaults");
        assert_eq!(minimal, SessionSnapshot::default());
    }
}
