//! Front-end implementations of the engine's [`ApprovalHandler`] for the `run`
//! command. The TUI handler surfaces the prompt on the live progress view and
//! awaits a `y`/`n` keypress; the non-TUI handler prints the notice to stderr
//! and only proceeds when `--auto-approve` was passed (it never prompts).

use async_trait::async_trait;

use crate::engine::approval::{
    ApprovalHandler, ApprovalNotice, ApprovalRequest, read_notice_from_store,
};
use crate::tui::approval::{NoticeTexts, Saving};
use crate::tui::failure_report::render_log_box;
use crate::tui::failure_rows::TailRows;
use crate::tui::text::clean_inline;
use crate::tui::{ApprovalBuild, ApprovalCenter, ApprovalNoticeView, DecidedBy};
use hcore::approval_notice::{NOTICE_UNAVAILABLE, ReadNotice};
use hcore::hasync::{Cancellable, StdCancellationToken};

/// Wait for a save, when there is one: see [`Saving::done`].
async fn saved(saving: Option<Saving>) {
    if let Some(saving) = saving {
        saving.done().await;
    }
}

fn views(notices: &[ApprovalNotice]) -> Vec<ApprovalNoticeView> {
    notices
        .iter()
        .map(|n| ApprovalNoticeView {
            name: n.name.clone(),
            sources: n.sources.clone(),
        })
        .collect()
}

/// TUI-mode handler: register the gated target with the shared
/// [`ApprovalCenter`] (rendered on the live view) and await the user's decision.
/// With `--auto-approve` the answer is yes, without a prompt.
///
/// One handler serves one build's request (`Engine::new_state_full`), so it
/// holds that build's scope on the center. A standing Y/N covers the requests of
/// this build only, and ends when the request, and so this handler, is dropped.
pub struct TuiApprovalHandler {
    center: ApprovalCenter,
    build: ApprovalBuild,
    auto_approve: bool,
    /// Reads the notices that the session saves.
    read: ReadNotice,
}

impl TuiApprovalHandler {
    pub fn new(center: ApprovalCenter, auto_approve: bool) -> Self {
        Self {
            build: center.build(),
            center,
            auto_approve,
            read: read_notice_from_store,
        }
    }

    /// Read the notices with `read`, in place of the store's reader.
    #[cfg(test)]
    fn reading(mut self, read: ReadNotice) -> Self {
        self.read = read;
        self
    }
}

#[async_trait]
impl ApprovalHandler for TuiApprovalHandler {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        // The view gets sources only. It reads each notice when it is on screen.
        let notices = views(&req.notices);
        let texts = NoticeTexts::Unread {
            roots: req.roots,
            sources: req.notices.into_iter().map(|n| n.sources).collect(),
            read: self.read,
        };
        if self.auto_approve {
            let by = DecidedBy::AutoApprove;
            let seq = self.center.settled(&req.addr, &notices, true, by);
            saved(self.center.save_notices(seq, texts)).await;
            return Ok(true);
        }
        // Under a standing Y/N the receiver comes back already resolved.
        let ticket = self.center.request(&self.build, req.addr, notices);
        let _open = self.center.cancel_on_drop(ticket.seq);
        // Saved while the prompt waits, so a decision rarely waits for it.
        let saving = self.center.save_notices(ticket.seq, texts);
        let decided = tokio::select! {
            // A request that was decided and cancelled at the same time is recorded
            // as decided, so the decision is also what the engine gets.
            biased;
            // Sender dropped without a decision (shutdown) → treat as rejection.
            decided = ticket.rx => decided.unwrap_or(false),
            // Run cancelled (Ctrl-C): stop waiting and reject. `_open` records the
            // request as cancelled.
            () = ctoken.cancelled() => return Ok(false),
        };
        // A rejected request waits too: the process may exit right after it.
        saved(saving).await;
        Ok(decided)
    }
}

/// Non-TUI (CI / piped / `--no-tui`) handler: always print the notice to stderr,
/// then let the target through only when `--auto-approve` was passed. It never
/// prompts, because there is no interactive view to answer in. Without the flag
/// the gated target is rejected.
pub struct CliApprovalHandler {
    /// Numbers and records the requests. It never has a queue here.
    center: ApprovalCenter,
    auto_approve: bool,
}

impl CliApprovalHandler {
    pub fn new(center: ApprovalCenter, auto_approve: bool) -> Self {
        Self {
            center,
            auto_approve,
        }
    }
}

#[async_trait]
impl ApprovalHandler for CliApprovalHandler {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        _ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        let by = if self.auto_approve {
            DecidedBy::AutoApprove
        } else {
            DecidedBy::NoPrompt
        };
        let notices = views(&req.notices);
        let seq = self
            .center
            .settled(&req.addr, &notices, self.auto_approve, by);
        log_notice(&self.center, seq, &req).await;
        if self.auto_approve {
            tracing::info!("approval: auto-approved {} (--auto-approve)", req.addr);
            Ok(true)
        } else {
            tracing::warn!(
                "approval: {} requires approval; pass --auto-approve to proceed",
                req.addr
            );
            Ok(false)
        }
    }
}

/// Log every notice's contents, read from the store. Always runs in non-TUI
/// mode, regardless of `--auto-approve`, so a gated target's notice is never
/// silently skipped. The line after it says whether the target goes through. The
/// run's session saves the same text, as the notices of request `seq`.
async fn log_notice(center: &ApprovalCenter, seq: u64, req: &ApprovalRequest) {
    if req.notices.is_empty() {
        return;
    }
    let texts = notice_texts(req).await;
    for (notice, text) in req.notices.iter().zip(&texts) {
        let text = text.as_deref().unwrap_or(NOTICE_UNAVAILABLE);
        tracing::info!("{}", notice_block(&req.addr, &notice.name, text));
    }
    saved(center.save_notices(seq, NoticeTexts::Read(texts))).await;
}

/// The notice `name` of `addr`, in the frame a target's log is shown in
/// ([`render_log_box`]). Without color: the log's formatter escapes every ESC.
fn notice_block(addr: &str, name: &str, text: &str) -> String {
    let lines = text.lines().count();
    let rows = TailRows {
        note: (lines == 0).then(|| "(empty)".to_owned()),
        shown: text,
        first_line: 1,
    };
    let label = format!(
        "{name} · {} {}",
        hcore::units::thousands(lines),
        if lines == 1 { "line" } else { "lines" }
    );
    let mut out = format!(
        "approval: what {} shows before it runs\n",
        clean_inline(addr)
    );
    render_log_box(&mut out, &rows, &label, None, false);
    out.truncate(out.trim_end().len());
    out
}

/// Each notice's text, in order, read from the store on the blocking pool
/// through the one capped reader every viewer uses
/// ([`read_notice_from_store`]). `None` is one that cannot be read.
async fn notice_texts(req: &ApprovalRequest) -> Vec<Option<String>> {
    let roots = req.roots.clone();
    let sources: Vec<_> = req.notices.iter().map(|n| n.sources.clone()).collect();
    hcore::blocking::run(move || {
        let texts = sources.iter().map(|s| read_notice_from_store(&roots, s));
        texts.collect()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::session::approvals::read_saved_notice;
    use crate::tui::session::{
        ApprovalHistory, ApprovalStanding, ApprovalVerdict, NoticeNotSaved, SessionHeader,
        SessionRecord, SessionRoot, SessionSlot, files,
    };
    use hcore::approval_notice::{NoticeOrigin, NoticeRoots, NoticeSource};
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn req() -> ApprovalRequest {
        ApprovalRequest {
            addr: "//a:b".to_string(),
            notices: vec![],
            roots: NoticeRoots {
                home: PathBuf::from("/nonexistent-heph-home"),
                root: PathBuf::from("/nonexistent-heph-root"),
            },
        }
    }

    #[tokio::test]
    async fn tui_auto_approve_skips_prompt() {
        let center = ApprovalCenter::new();
        let handler = TuiApprovalHandler::new(center.clone(), true);
        let ctoken = StdCancellationToken::new();
        assert!(handler.request_approval(req(), &ctoken).await.unwrap());
        // Auto-approve never enqueues a prompt.
        assert!(!center.is_active());
    }

    /// The TUI handler reads no notice: it hands the view each notice's
    /// sources, in order, for the approval view to read from the store when
    /// it is on screen (`tui::dashboard::approval::NoticeStore`).
    #[tokio::test]
    async fn tui_hands_the_view_each_notice_by_its_sources() {
        let center = ApprovalCenter::new();
        let handler = TuiApprovalHandler::new(center.clone(), false);
        let ctoken = StdCancellationToken::new();
        let mut r = req();
        r.notices = vec![
            ApprovalNotice {
                name: "plan".into(),
                sources: vec![NoticeSource {
                    addr: "//a:plan".into(),
                    origin: NoticeOrigin::Cache {
                        addr: "//a:plan".into(),
                        revision: "h1".into(),
                        hashout: "o1".into(),
                    },
                }],
            },
            ApprovalNotice {
                name: "none".into(),
                sources: Vec::new(),
            },
        ];
        let expected: Vec<_> = r
            .notices
            .iter()
            .map(|n| (n.name.clone(), n.sources.clone()))
            .collect();
        let (decided, ()) = tokio::join!(handler.request_approval(r, &ctoken), async {
            loop {
                if let Some(view) = center.current() {
                    let shown: Vec<_> = view
                        .notices
                        .iter()
                        .map(|n| (n.name.clone(), n.sources.clone()))
                        .collect();
                    assert_eq!(shown, expected);
                    center.respond(view.seq, false, Vec::new());
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        assert!(!decided.unwrap());
    }

    #[tokio::test]
    async fn tui_resolves_from_center_decision() {
        let center = ApprovalCenter::new();
        let handler = TuiApprovalHandler::new(center.clone(), false);
        let ctoken = StdCancellationToken::new();
        // The handler and the responder run at the same time: the handler enqueues
        // and waits on the receiver, and the responder waits for the prompt to
        // appear, then approves it.
        let (decided, ()) = tokio::join!(handler.request_approval(req(), &ctoken), async {
            loop {
                if let Some(view) = center.current() {
                    center.respond(view.seq, true, Vec::new());
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        assert!(decided.unwrap());
        assert!(!center.is_active());
    }

    #[tokio::test]
    async fn tui_cancellation_rejects() {
        let center = ApprovalCenter::new();
        let handler = TuiApprovalHandler::new(center.clone(), false);
        let ctoken = StdCancellationToken::new();
        ctoken.cancel();
        // A cancelled run rejects the gated target instead of hanging.
        assert!(!handler.request_approval(req(), &ctoken).await.unwrap());
    }

    /// A notice has the same frame in the log as a target's log, and its content
    /// can't draw over the frame or the terminal.
    #[test]
    fn a_notice_is_framed_as_a_log_is() {
        assert_eq!(
            notice_block("//infra:apply", "plan", "+ bucket\n\n- \u{1b}[2Jqueue\n"),
            "approval: what //infra:apply shows before it runs\n\
             \x20   ╭─[plan · 3 lines]\n\
             \x20 1 │ + bucket\n\
             \x20 2 │ \n\
             \x20 3 │ - \\x1b[2Jqueue\n\
             \x20   ╰────"
        );
        assert_eq!(
            notice_block("//infra:apply", "plan", ""),
            "approval: what //infra:apply shows before it runs\n  (empty)"
        );
        let long = "line\n".repeat(1200);
        let shown = notice_block("//infra:apply", "plan", &long);
        assert!(shown.contains("╭─[plan · 1,200 lines]"), "{shown}");
        assert!(shown.contains("\n  1200 │ line\n"), "all of it: {shown}");
    }

    /// A session recording under `root`, and the center of its run.
    fn recording(root: &std::path::Path) -> (Arc<SessionSlot>, ApprovalCenter) {
        let slot = Arc::new(SessionSlot::new());
        slot.configure(Ok(Some(SessionRoot::new(root))), vec!["heph".into()]);
        slot.open(SessionHeader::default(), true).expect("opens");
        let center = ApprovalCenter::for_session(Arc::clone(&slot));
        (slot, center)
    }

    /// A request with one notice, the workspace file `PLAN` under `root`.
    fn req_with_plan(root: &std::path::Path, text: &str) -> ApprovalRequest {
        std::fs::write(root.join("PLAN"), text).expect("write PLAN");
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        hasher.update(text.as_bytes());
        hasher.update(&[0]);
        ApprovalRequest {
            addr: "//a:b".into(),
            notices: vec![ApprovalNotice {
                name: "plan".into(),
                sources: vec![NoticeSource {
                    addr: "//a:plan".into(),
                    origin: NoticeOrigin::File {
                        path: "PLAN".into(),
                        out_path: "PLAN".into(),
                        x: false,
                        hashout: format!("{:x}", hasher.digest()),
                    },
                }],
            }],
            roots: NoticeRoots {
                home: root.join("home"),
                root: root.to_path_buf(),
            },
        }
    }

    /// The requests that the session's log holds, as a viewer reads them.
    fn recorded(slot: &SessionSlot) -> ApprovalHistory {
        slot.finish(Some(0));
        let log = slot.dir().expect("open").join(files::EVENTS);
        let mut history = ApprovalHistory::default();
        for line in std::fs::read_to_string(log).expect("log").lines() {
            let record: SessionRecord = serde_json::from_str(line).expect("record");
            if let Some(kind) = &record.session {
                history.apply(record.at_unix_ms, kind);
            }
        }
        history
    }

    fn saved(slot: &SessionSlot, seq: u64) -> Option<String> {
        read_saved_notice(&slot.dir()?, seq, 0)
    }

    /// Ask, and answer with `answer` once the request is pending.
    async fn ask(
        center: &ApprovalCenter,
        handler: &TuiApprovalHandler,
        req: ApprovalRequest,
        answer: impl FnOnce(u64),
    ) -> bool {
        let ctoken = StdCancellationToken::new();
        let (decided, ()) = tokio::join!(handler.request_approval(req, &ctoken), async {
            loop {
                if let Some(view) = center.current() {
                    answer(view.seq);
                    break;
                }
                tokio::task::yield_now().await;
            }
        });
        decided.expect("decided")
    }

    /// Every way a request can be decided is recorded with what decided it, under
    /// a number of its own, and with the text of its notice. A viewer reads from
    /// the log what the run's own view holds.
    #[tokio::test]
    async fn every_decision_is_recorded_with_its_notice() {
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (slot, center) = recording(root.path());
        let ctoken = StdCancellationToken::new();
        let plan = || req_with_plan(ws.path(), "drop the table");

        let tui = TuiApprovalHandler::new(center.clone(), false);
        let read = || vec!["plan".to_owned()];
        assert!(
            ask(&center, &tui, plan(), |seq| {
                center.respond(seq, true, read()).expect("pending");
            })
            .await
        );
        assert!(
            !ask(&center, &tui, plan(), |seq| {
                center.respond(seq, false, Vec::new()).expect("pending");
            })
            .await
        );
        assert!(
            ask(&center, &tui, plan(), |seq| {
                center.set_standing(seq, ApprovalStanding::Approve);
            })
            .await
        );
        assert!(tui.request_approval(plan(), &ctoken).await.unwrap());
        for auto in [
            &TuiApprovalHandler::new(center.clone(), true) as &dyn ApprovalHandler,
            &CliApprovalHandler::new(center.clone(), true),
        ] {
            assert!(auto.request_approval(plan(), &ctoken).await.unwrap());
        }
        let cli = CliApprovalHandler::new(center.clone(), false);
        assert!(!cli.request_approval(plan(), &ctoken).await.unwrap());
        // A build of its own: the Y above holds for the first one.
        let other = TuiApprovalHandler::new(center.clone(), false);
        assert!(
            !ask(&center, &other, plan(), |seq| {
                center.set_standing(seq, ApprovalStanding::Reject);
            })
            .await
        );
        assert!(!other.request_approval(plan(), &ctoken).await.unwrap());

        let history = recorded(&slot);
        let got: Vec<_> = history
            .entries()
            .iter()
            .map(|e| {
                let (_, d) = e.decided.as_ref().expect("decided");
                (e.request.seq, d.verdict, d.by.expect("by"), d.read.len())
            })
            .collect();
        use ApprovalVerdict::{Approved, Rejected};
        assert_eq!(
            got,
            [
                (1, Approved, DecidedBy::Key, 1),
                (2, Rejected, DecidedBy::Key, 0),
                (3, Approved, DecidedBy::Standing, 0),
                (4, Approved, DecidedBy::Standing, 0),
                (5, Approved, DecidedBy::AutoApprove, 0),
                (6, Approved, DecidedBy::AutoApprove, 0),
                (7, Rejected, DecidedBy::NoPrompt, 0),
                (8, Rejected, DecidedBy::Standing, 0),
                (9, Rejected, DecidedBy::Standing, 0),
            ]
        );
        for seq in 1..=9 {
            assert_eq!(
                saved(&slot, seq).as_deref(),
                Some("drop the table"),
                "{seq}"
            );
        }
        assert_eq!(center.history().entries().len(), history.entries().len());
    }

    /// The target can rewrite the file its notice was read from. Its run starts
    /// when the handler returns, so the text is saved by then.
    #[tokio::test]
    async fn the_notice_is_saved_before_the_target_can_change_it() {
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (slot, center) = recording(root.path());
        let handler = TuiApprovalHandler::new(center, true);
        let req = req_with_plan(ws.path(), "before");
        let ctoken = StdCancellationToken::new();
        assert!(handler.request_approval(req, &ctoken).await.unwrap());
        std::fs::write(ws.path().join("PLAN"), "after").unwrap();
        assert_eq!(saved(&slot, 1).as_deref(), Some("before"));
    }

    /// A cancelled request is recorded as cancelled, not as rejected.
    #[tokio::test]
    async fn a_cancelled_request_is_recorded_as_cancelled() {
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (slot, center) = recording(root.path());
        let handler = TuiApprovalHandler::new(center.clone(), false);
        let ctoken = StdCancellationToken::new();
        ctoken.cancel();
        let req = req_with_plan(ws.path(), "plan");
        assert!(!handler.request_approval(req, &ctoken).await.unwrap());
        assert!(!center.is_active());
        let history = recorded(&slot);
        let (_, d) = history.entries()[0].decided.as_ref().expect("over");
        assert_eq!((d.verdict, d.by), (ApprovalVerdict::Cancelled, None));
    }

    /// A notice that cannot be read does not fail the request, and the session
    /// says why it has no text.
    #[tokio::test]
    async fn an_unreadable_notice_is_recorded_as_such() {
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (slot, center) = recording(root.path());
        let handler = TuiApprovalHandler::new(center, true);
        let req = req_with_plan(ws.path(), "plan");
        std::fs::remove_file(ws.path().join("PLAN")).unwrap();
        let ctoken = StdCancellationToken::new();
        assert!(handler.request_approval(req, &ctoken).await.unwrap());
        assert_eq!(saved(&slot, 1), None);
        assert_eq!(
            recorded(&slot).entries()[0].not_saved,
            [(0, NoticeNotSaved::ReadFailed)]
        );
    }

    /// A run that records no session reads no notice. A recorded one reads it once,
    /// which shows that the count is right.
    #[tokio::test]
    async fn an_unrecorded_run_reads_no_notice() {
        static READS: AtomicUsize = AtomicUsize::new(0);
        fn counted(_: &NoticeRoots, _: &[NoticeSource]) -> Option<String> {
            READS.fetch_add(1, Ordering::Relaxed);
            Some("plan".into())
        }
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let ctoken = StdCancellationToken::new();
        let unrecorded = ApprovalCenter::for_session(Arc::new(SessionSlot::new()));
        let (_slot, recorded) = recording(root.path());
        for (center, reads) in [(unrecorded, 0), (recorded, 1)] {
            let handler = TuiApprovalHandler::new(center, true).reading(counted);
            let req = req_with_plan(ws.path(), "plan");
            assert!(handler.request_approval(req, &ctoken).await.unwrap());
            assert_eq!(READS.load(Ordering::Relaxed), reads);
        }
    }

    /// A store that hangs holds neither the build nor the exit. The handler answers
    /// after its bounded wait and records why there is no text, and the runtime
    /// drops while the read still hangs.
    #[test]
    fn a_hung_store_holds_neither_the_build_nor_the_exit() {
        fn hangs(_: &NoticeRoots, _: &[NoticeSource]) -> Option<String> {
            loop {
                std::thread::park();
            }
        }
        let (root, ws) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (slot, center) = recording(root.path());
        let handler = TuiApprovalHandler::new(center, true).reading(hangs);
        let req = req_with_plan(ws.path(), "plan");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctoken = StdCancellationToken::new();
        let asked = Instant::now();
        assert!(rt.block_on(handler.request_approval(req, &ctoken)).unwrap());
        let waited = asked.elapsed();
        assert!(waited >= crate::tui::approval::SAVE_WAIT, "{waited:?}");
        // On a thread of its own, so that a drop that waits fails the test.
        let (dropped, done) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(rt);
            dropped.send(())
        });
        done.recv_timeout(Duration::from_secs(30))
            .expect("the runtime drops while the read hangs");
        assert_eq!(
            recorded(&slot).entries()[0].not_saved,
            [(0, NoticeNotSaved::TimedOut)]
        );
    }

    #[tokio::test]
    async fn cli_auto_approve_returns_true() {
        let handler = CliApprovalHandler::new(ApprovalCenter::new(), true);
        let ctoken = StdCancellationToken::new();
        assert!(handler.request_approval(req(), &ctoken).await.unwrap());
    }

    #[tokio::test]
    async fn cli_without_auto_approve_rejects() {
        // Non-TUI never prompts: without --auto-approve the gated target is denied.
        let handler = CliApprovalHandler::new(ApprovalCenter::new(), false);
        let ctoken = StdCancellationToken::new();
        assert!(!handler.request_approval(req(), &ctoken).await.unwrap());
    }
}
