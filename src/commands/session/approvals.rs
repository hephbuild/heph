//! `heph session approvals`: what the targets of a run asked to be approved,
//! what their notices said, and how each request ended.

use std::path::PathBuf;

use anyhow::Context as _;
use futures::StreamExt as _;
use hcore::approval_notice::NoticeRoots;
use serde::Serialize;

use super::{
    Out, SessionState, ViewOpts, derive_state, escape, escape_text, require_known, resolve,
};
use crate::engine::approval::read_notice_from_store;
use crate::tui::dashboard::approval::NoticeStore;
use crate::tui::session::approvals::notice_file;
use crate::tui::session::{
    ApprovalEntry, ApprovalHistory, ApprovalVerdict, CAPABILITY_APPROVALS, DecidedBy,
    NoticeNotSaved, SavedNotices, SessionEntry, SessionItem, SessionMeta, SessionSource,
};

/// One approval request of a session.
#[derive(Debug, Serialize, output::Record)]
pub struct ApprovalRow {
    /// The request's number in the session.
    seq: u64,
    /// The target that asked.
    addr: String,
    /// How it ended, or that it did not.
    decision: RequestDecision,
    /// What decided it; `null` when nothing did.
    by: Option<RequestDecidedBy>,
    /// When the target asked.
    requested_unix_ms: u64,
    /// When the request ended; `null` while it has not.
    decided_unix_ms: Option<u64>,
    /// The notices the target declared, in order.
    notices: Vec<NoticeView>,
}

/// How an approval request ended, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RequestDecision {
    Approved,
    Rejected,
    /// The target was cancelled while it waited.
    Cancelled,
    /// Not decided yet: the session still runs.
    Pending,
    /// Never decided: the session is over.
    Undecided,
    /// A verdict that a newer heph recorded.
    Unknown,
}

/// What decided an approval request, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RequestDecidedBy {
    /// y or n, on that request.
    Key,
    /// A standing Y or N.
    Standing,
    /// `--auto-approve`.
    AutoApprove,
    /// The run had no terminal to ask in.
    NoPrompt,
    /// A decider that a newer heph recorded.
    Unknown,
}

/// Why a notice has no text, as `--json` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoticeMissing {
    /// The session reached its limit for notices.
    SessionLimit,
    /// The text could not be read when the target asked.
    ReadFailed,
    /// The text could not be written to the session.
    WriteFailed,
    /// To read and write the text took too long.
    TimedOut,
    /// A reason that a newer heph recorded.
    Unknown,
    /// The session recorded no reason, and the notice's source is gone or changed.
    NotRecorded,
}

impl NoticeMissing {
    fn of(reason: Option<NoticeNotSaved>) -> Self {
        match reason {
            Some(NoticeNotSaved::SessionLimit) => Self::SessionLimit,
            Some(NoticeNotSaved::ReadFailed) => Self::ReadFailed,
            Some(NoticeNotSaved::WriteFailed) => Self::WriteFailed,
            Some(NoticeNotSaved::TimedOut) => Self::TimedOut,
            Some(NoticeNotSaved::Unknown) => Self::Unknown,
            None => Self::NotRecorded,
        }
    }
}

/// One notice of an [`ApprovalRow`].
#[derive(Debug, Serialize, output::Shape)]
pub(crate) struct NoticeView {
    name: String,
    /// Whether the notice was on screen before the decision.
    read: bool,
    /// The file the session saved the text in; `null` when it saved none.
    path: Option<String>,
    /// The text, unescaped. Only when an address is given, and `null` when it
    /// cannot be read.
    text: Option<String>,
    /// Why `text` is `null` although an address is given.
    unavailable: Option<NoticeMissing>,
}

/// Read `entry`'s approval requests. An older heph recorded none, which is an
/// error and not an empty answer.
async fn history(
    source: &dyn SessionSource,
    entry: &SessionEntry,
    meta: &SessionMeta,
) -> anyhow::Result<ApprovalHistory> {
    if !meta.has_capability(CAPABILITY_APPROVALS) {
        anyhow::bail!(
            "session {} was recorded by heph {}, which kept no approval history",
            entry.id,
            escape(&meta.heph_version)
        );
    }
    let mut history = ApprovalHistory::default();
    let mut stream = source
        .subscribe(entry.id)
        .await
        .with_context(|| format!("reading session {}", entry.id))?;
    while let Some(item) = stream.next().await {
        match item.with_context(|| format!("reading session {}", entry.id))? {
            SessionItem::Record(r) => {
                if let Some(kind) = &r.session {
                    history.apply(r.at_unix_ms, kind);
                }
            }
            SessionItem::CaughtUp { skipped } => {
                if skipped > 0 {
                    tracing::warn!(
                        skipped,
                        "some recorded lines could not be read; an approval may be missing"
                    );
                }
                break;
            }
            SessionItem::Ended { .. } => break,
        }
    }
    Ok(history)
}

/// The requests `addr` made, or all of them. An address that made none is an
/// error that names those that did.
fn selected<'a>(
    history: &'a ApprovalHistory,
    addr: Option<&str>,
) -> anyhow::Result<Vec<&'a ApprovalEntry>> {
    let all = history.entries().iter().map(AsRef::as_ref);
    let Some(addr) = addr else {
        return Ok(all.collect());
    };
    // An absolute address needs no workspace: a session can be read from anywhere.
    let addr = if addr.starts_with("//") {
        crate::htaddr::parse_addr(addr)
    } else {
        crate::commands::utils::parse_addr_arg(addr)
    }
    .with_context(|| format!("parsing {addr}"))?
    .format();
    let found: Vec<_> = all.filter(|e| e.request.addr == addr).collect();
    if found.is_empty() {
        let mut asked: Vec<&str> = history
            .entries()
            .iter()
            .map(|e| e.request.addr.as_str())
            .collect();
        asked.sort_unstable();
        asked.dedup();
        if asked.is_empty() {
            anyhow::bail!("{addr} did not ask for approval in this session; no target did");
        }
        anyhow::bail!(
            "{addr} did not ask for approval in this session; these did: {}",
            escape(&asked.join(", "))
        );
    }
    Ok(found)
}

/// Reads the notices of one session.
struct Notices {
    dir: Option<PathBuf>,
    store: Option<NoticeStore>,
}

impl Notices {
    fn of(dir: Option<PathBuf>, meta: &SessionMeta) -> Self {
        let store = meta
            .home_dir
            .as_ref()
            .zip(meta.workspace_root.as_ref())
            .map(|(home, root)| {
                let roots = NoticeRoots {
                    home: home.into(),
                    root: root.into(),
                };
                NoticeStore::new(roots, read_notice_from_store)
            });
        let store = match &dir {
            Some(dir) => Some(NoticeStore::saved_first(
                SavedNotices::Dir(dir.clone()),
                store,
            )),
            None => store,
        };
        Self { dir, store }
    }

    /// The text of notice `index` of `entry`. `None` when neither the session nor
    /// the store has it.
    fn text(&self, entry: &ApprovalEntry, index: usize) -> Option<String> {
        let sources = entry
            .request
            .notices
            .get(index)
            .map_or(&[][..], |n| &n.sources);
        self.store.as_ref()?.read(entry.request.seq, index, sources)
    }

    fn path(&self, entry: &ApprovalEntry, index: usize) -> Option<String> {
        let path = self
            .dir
            .as_ref()?
            .join(notice_file(entry.request.seq, index));
        // Not through a symlink: the reader of a saved notice refuses one too.
        std::fs::symlink_metadata(&path)
            .is_ok_and(|m| m.is_file())
            .then(|| path.to_string_lossy().into_owned())
    }
}

/// `decision` and `by`, as `--json` names them.
fn decision(entry: &ApprovalEntry, live: bool) -> (RequestDecision, Option<RequestDecidedBy>) {
    let Some((_, d)) = &entry.decided else {
        let open = if live {
            RequestDecision::Pending
        } else {
            RequestDecision::Undecided
        };
        return (open, None);
    };
    let verdict = match d.verdict {
        ApprovalVerdict::Approved => RequestDecision::Approved,
        ApprovalVerdict::Rejected => RequestDecision::Rejected,
        ApprovalVerdict::Cancelled => RequestDecision::Cancelled,
        ApprovalVerdict::Unknown => RequestDecision::Unknown,
    };
    let by = d.by.map(|by| match by {
        DecidedBy::Key => RequestDecidedBy::Key,
        DecidedBy::Standing => RequestDecidedBy::Standing,
        DecidedBy::AutoApprove => RequestDecidedBy::AutoApprove,
        DecidedBy::NoPrompt => RequestDecidedBy::NoPrompt,
        DecidedBy::Unknown => RequestDecidedBy::Unknown,
    });
    (verdict, by)
}

fn json_row(entry: &ApprovalEntry, live: bool, notices: &Notices, with_text: bool) -> ApprovalRow {
    let (decision, by) = decision(entry, live);
    let read = entry
        .decided
        .as_ref()
        .map_or(&[][..], |(_, d)| d.read.as_slice());
    ApprovalRow {
        seq: entry.request.seq,
        addr: entry.request.addr.clone(),
        decision,
        by,
        requested_unix_ms: entry.requested_unix_ms,
        decided_unix_ms: entry.decided.as_ref().map(|(at, _)| *at),
        notices: entry
            .request
            .notices
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let text = with_text.then(|| notices.text(entry, i)).flatten();
                let unavailable = (with_text && text.is_none())
                    .then(|| NoticeMissing::of(entry.not_saved_reason(i)));
                NoticeView {
                    name: n.name.clone(),
                    read: read.contains(&n.name),
                    path: notices.path(entry, i),
                    text,
                    unavailable,
                }
            })
            .collect(),
    }
}

/// `#3 //infra:apply · ✓ approved by key (y)`.
fn title(entry: &ApprovalEntry, live: bool) -> String {
    let outcome = if live && entry.decided.is_none() {
        "✦ awaits approval".to_owned()
    } else {
        entry.outcome()
    };
    format!(
        "#{} {} · {outcome}",
        entry.request.seq,
        escape(&entry.request.addr)
    )
}

pub(crate) async fn approvals(
    sources: &[&dyn SessionSource],
    opts: ViewOpts,
    arg: &str,
    addr: Option<&str>,
    json: &output::JsonArgs<ApprovalRow>,
    out: Out<'_>,
) -> anyhow::Result<()> {
    let (i, entry) = resolve(sources, arg, opts).await?;
    let meta = require_known(&entry)?;
    let source = *sources
        .get(i)
        .context("the session's source went missing")?;
    let history = history(source, &entry, meta).await?;
    let shown = selected(&history, addr)?;
    let live = matches!(
        derive_state(&entry, opts.now_ms, opts.stall),
        SessionState::Running | SessionState::Waiting | SessionState::Quiet
    );
    let notices = Notices::of(source.dir(entry.id), meta);
    if json.enabled() {
        // One row at a time: a row can hold megabytes of text.
        let rows = shown
            .iter()
            .map(|e| json_row(e, live, &notices, addr.is_some()));
        return json
            .printer_to(out.w, out.style)
            .list_iter(rows, &output::never_cancelled);
    }
    let w = out.w;
    if shown.is_empty() {
        return writeln!(w, "no target asked for approval").context("writing the approvals");
    }
    for (k, e) in shown.iter().enumerate() {
        let mut text = title(e, live);
        if addr.is_none() {
            let names: Vec<&str> = e.request.notices.iter().map(|n| n.name.as_str()).collect();
            if !names.is_empty() {
                text.push_str(&format!(" · notices: {}", escape(&names.join(", "))));
            }
            writeln!(w, "{text}").context("writing the approvals")?;
            continue;
        }
        if k > 0 {
            text.insert(0, '\n');
        }
        writeln!(w, "{text}").context("writing the approvals")?;
        for (i, n) in e.request.notices.iter().enumerate() {
            writeln!(w, "\n── {} ──", escape(&n.name)).context("writing the approvals")?;
            let body = notices.text(e, i).unwrap_or_else(|| e.why_unavailable(i));
            let body = escape_text(&body);
            writeln!(w, "{}", body.strip_suffix('\n').unwrap_or(&body))
                .context("writing the approvals")?;
        }
    }
    if addr.is_none() {
        writeln!(
            w,
            "\nRead a notice: heph session approvals {} <addr>",
            entry.id
        )
        .context("writing the approvals")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::session::tests::{hold_lock, json_args, meta, write_session};
    use crate::tui::session::{
        ApprovalDecidedRecord, ApprovalPromptNotice, ApprovalRequestedRecord, FileSource,
        SessionId, SessionRecord, SessionRecordKind,
    };
    use std::time::Duration;

    const T0: u64 = 1_794_666_000_000;

    fn asked(seq: u64, addr: &str) -> SessionRecord {
        SessionRecord::session(
            T0 + seq,
            SessionRecordKind::ApprovalRequested(Box::new(ApprovalRequestedRecord {
                seq,
                addr: addr.into(),
                notices: vec![ApprovalPromptNotice {
                    name: "plan".into(),
                    sources: Vec::new(),
                }],
            })),
        )
    }

    fn ended(seq: u64, verdict: ApprovalVerdict, by: Option<DecidedBy>) -> SessionRecord {
        SessionRecord::session(
            T0 + seq + 100,
            SessionRecordKind::ApprovalDecided(Box::new(ApprovalDecidedRecord {
                seq,
                verdict,
                by,
                read: vec!["plan".into()],
            })),
        )
    }

    /// A session where `//a:gate` asked twice and `//a:other` once, recorded
    /// under `root`. Only the first request has its notice saved.
    fn recorded(root: &std::path::Path, capable: bool) -> (SessionId, PathBuf) {
        let id = SessionId::new(T0, 7);
        let mut m = meta(id, 1, &["heph", "run"]);
        if capable {
            m.capabilities.push(CAPABILITY_APPROVALS.to_owned());
        }
        let records = [
            asked(1, "//a:gate"),
            asked(2, "//a:other"),
            ended(1, ApprovalVerdict::Approved, Some(DecidedBy::Key)),
            asked(3, "//a:gate"),
            SessionRecord::session(
                T0 + 50,
                SessionRecordKind::ApprovalNoticeNotSaved {
                    seq: 3,
                    index: 0,
                    reason: NoticeNotSaved::SessionLimit,
                },
            ),
            ended(3, ApprovalVerdict::Rejected, Some(DecidedBy::Standing)),
        ];
        let dir = write_session(root, &m, &records, None);
        std::fs::write(dir.join(notice_file(1, 0)), "drop \u{1b}[2Jtable\n").expect("notice");
        (id, dir)
    }

    async fn run(root: &std::path::Path, addr: Option<&str>, json: bool) -> anyhow::Result<String> {
        let source = FileSource::new(root);
        let mut buf = Vec::new();
        let args = json_args(json);
        approvals(
            &[&source],
            ViewOpts {
                now_ms: T0 + 1000,
                stall: Duration::from_secs(60),
                version: "test",
            },
            &SessionId::new(T0, 7).encode(),
            addr,
            &args,
            Out {
                w: &mut buf,
                style: output::Style::Compact,
            },
        )
        .await?;
        Ok(String::from_utf8(buf)?)
    }

    /// A decided request is listed with how it ended. An undecided one is pending
    /// while the session is live and not decided once the process is gone.
    #[tokio::test]
    async fn lists_every_request_with_its_outcome() {
        let root = tempfile::tempdir().expect("tempdir");
        let (id, dir) = recorded(root.path(), true);
        let out = run(root.path(), None, false).await.expect("lists");
        assert_eq!(
            out,
            format!(
                "#1 //a:gate · ✓ approved by key (y) · notices: plan\n\
                 #2 //a:other · – not decided · notices: plan\n\
                 #3 //a:gate · ✗ rejected by standing rejection (N) · notices: plan\n\
                 \nRead a notice: heph session approvals {id} <addr>\n"
            )
        );
        let _live = hold_lock(&dir);
        let out = run(root.path(), Some("//a:other"), false)
            .await
            .expect("live");
        assert!(out.contains("✦ awaits approval"), "{out}");
    }

    /// An address prints the text of each of its requests, escaped for the
    /// terminal, and says why a text is missing.
    #[tokio::test]
    async fn an_address_prints_its_notices() {
        let root = tempfile::tempdir().expect("tempdir");
        recorded(root.path(), true);
        let out = run(root.path(), Some("//a:gate"), false)
            .await
            .expect("prints");
        assert_eq!(
            out,
            "#1 //a:gate · ✓ approved by key (y)\n\n── plan ──\ndrop \\u{1b}[2Jtable\n\
             \n#3 //a:gate · ✗ rejected by standing rejection (N)\n\n── plan ──\n\
             notice unavailable: not saved, this session reached its 64 MiB limit for notices\n"
        );
    }

    /// `--json` carries the text only for an address, unescaped, so that a list
    /// of many requests stays small.
    #[tokio::test]
    async fn json_has_the_text_only_for_an_address() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_, dir) = recorded(root.path(), true);
        let parse = |s: String| serde_json::from_str::<serde_json::Value>(&s).expect("json");
        let all = parse(run(root.path(), None, true).await.expect("json"));
        assert_eq!(all.as_array().map(Vec::len), Some(3));
        assert_eq!(all[0]["decision"], "approved");
        assert_eq!(all[0]["by"], "key");
        assert_eq!(all[0]["notices"][0]["text"], serde_json::Value::Null);
        assert_eq!(
            all[0]["notices"][0]["path"],
            dir.join(notice_file(1, 0)).to_string_lossy().as_ref()
        );
        assert_eq!(all[1]["decision"], "undecided");
        assert_eq!(all[1]["by"], serde_json::Value::Null);
        assert_eq!(
            all[0]["notices"][0]["unavailable"],
            serde_json::Value::Null,
            "no address: nothing was read"
        );
        let one = parse(
            run(root.path(), Some("//a:gate"), true)
                .await
                .expect("json"),
        );
        assert_eq!(one[0]["notices"][0]["text"], "drop \u{1b}[2Jtable\n");
        assert_eq!(one[0]["notices"][0]["read"], true);
        assert_eq!(one[1]["notices"][0]["text"], serde_json::Value::Null);
        assert_eq!(one[1]["notices"][0]["unavailable"], "session_limit");
        let other = parse(
            run(root.path(), Some("//a:other"), true)
                .await
                .expect("json"),
        );
        assert_eq!(other[0]["notices"][0]["unavailable"], "not_recorded");
    }

    /// A notice's `path` is a file that heph saved, never a symlink in its place:
    /// what it points to is not the notice.
    #[tokio::test]
    async fn json_has_no_path_for_a_symlink() {
        let root = tempfile::tempdir().expect("tempdir");
        let (_, dir) = recorded(root.path(), true);
        let saved = dir.join(notice_file(1, 0));
        let secret = root.path().join("secret");
        std::fs::rename(&saved, &secret).expect("move");
        std::os::unix::fs::symlink(&secret, &saved).expect("link");
        let all = run(root.path(), None, true).await.expect("json");
        let all: serde_json::Value = serde_json::from_str(&all).expect("json");
        assert_eq!(all[0]["notices"][0]["path"], serde_json::Value::Null);
    }

    /// Without a recorded reason, the text says what is known.
    #[tokio::test]
    async fn a_notice_without_a_reason_says_so() {
        let root = tempfile::tempdir().expect("tempdir");
        recorded(root.path(), true);
        let out = run(root.path(), Some("//a:other"), false)
            .await
            .expect("prints");
        assert!(
            out.contains(
                "notice unavailable: not saved in this session, and its source is gone or changed"
            ),
            "{out}"
        );
    }

    /// An unknown address and a session of an older heph are errors, never an
    /// empty answer that reads as "nothing was approved".
    #[tokio::test]
    async fn what_it_cannot_answer_is_an_error() {
        let root = tempfile::tempdir().expect("tempdir");
        recorded(root.path(), true);
        let e = run(root.path(), Some("//a:gat"), true)
            .await
            .expect_err("unknown address");
        assert!(format!("{e:#}").contains("//a:gate, //a:other"), "{e:#}");
        let old = tempfile::tempdir().expect("tempdir");
        recorded(old.path(), false);
        let e = run(old.path(), None, true).await.expect_err("old session");
        assert!(
            format!("{e:#}").contains("kept no approval history"),
            "{e:#}"
        );
    }
}
