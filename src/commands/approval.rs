//! Front-end implementations of the engine's [`ApprovalHandler`] for the `run`
//! command. The TUI handler surfaces the prompt on the live progress view and
//! awaits a `y`/`n` keypress; the non-TUI handler prints the notice to stderr
//! and only proceeds when `--auto-approve` was passed (it never prompts).

use async_trait::async_trait;

use crate::engine::approval::{ApprovalHandler, ApprovalRequest, read_notice_from_store};
use crate::tui::failure_report::render_log_box;
use crate::tui::failure_rows::TailRows;
use crate::tui::text::clean_inline;
use crate::tui::{ApprovalBuild, ApprovalCenter, ApprovalNoticeView};
use hcore::approval_notice::NOTICE_UNAVAILABLE;
use hcore::hasync::{Cancellable, StdCancellationToken};

/// TUI-mode handler: register the gated target with the shared
/// [`ApprovalCenter`] (rendered on the live view) and await the user's decision.
/// `--auto-approve` short-circuits to yes without surfacing a prompt.
///
/// One handler serves one build's request (`Engine::new_state_full`),
/// so it holds that build's scope on the center: a standing Y/N covers this
/// build's requests only, and ends when the request (and so this handler) is
/// dropped.
pub struct TuiApprovalHandler {
    center: ApprovalCenter,
    build: ApprovalBuild,
    auto_approve: bool,
}

impl TuiApprovalHandler {
    pub fn new(center: ApprovalCenter, auto_approve: bool) -> Self {
        Self {
            build: center.build(),
            center,
            auto_approve,
        }
    }
}

#[async_trait]
impl ApprovalHandler for TuiApprovalHandler {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        if self.auto_approve {
            return Ok(true);
        }
        // Sources only: the approval view reads each notice from the store
        // when it is on screen, through the one capped reader.
        let notices = req
            .notices
            .into_iter()
            .map(|n| ApprovalNoticeView {
                name: n.name,
                sources: n.sources,
            })
            .collect();
        // Under a standing Y/N the receiver comes back already resolved.
        let rx = self.center.request(&self.build, req.addr, notices).rx;
        tokio::select! {
            // Sender dropped without a decision (shutdown) → treat as rejection.
            decided = rx => Ok(decided.unwrap_or(false)),
            // Run cancelled (Ctrl-C): stop waiting and reject.
            () = ctoken.cancelled() => Ok(false),
        }
    }
}

/// Non-TUI (CI / piped / `--no-tui`) handler: always print the notice to stderr,
/// then let the target through only when `--auto-approve` was passed. It never
/// prompts — there is no interactive view to host a decision — so without the
/// flag the gated target is rejected.
pub struct CliApprovalHandler {
    auto_approve: bool,
}

impl CliApprovalHandler {
    pub fn new(auto_approve: bool) -> Self {
        Self { auto_approve }
    }
}

#[async_trait]
impl ApprovalHandler for CliApprovalHandler {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        _ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        log_notice(&req).await;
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
/// silently skipped. Whether it goes through is the line after it.
async fn log_notice(req: &ApprovalRequest) {
    if req.notices.is_empty() {
        return;
    }
    for (notice, text) in req.notices.iter().zip(notice_texts(req).await) {
        tracing::info!("{}", notice_block(&req.addr, &notice.name, &text));
    }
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
/// ([`read_notice_from_store`]); one that cannot be read is
/// [`NOTICE_UNAVAILABLE`].
async fn notice_texts(req: &ApprovalRequest) -> Vec<String> {
    let roots = req.roots.clone();
    let sources: Vec<_> = req.notices.iter().map(|n| n.sources.clone()).collect();
    hcore::blocking::run(move || {
        sources
            .iter()
            .map(|s| {
                read_notice_from_store(&roots, s).unwrap_or_else(|| NOTICE_UNAVAILABLE.to_owned())
            })
            .collect()
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::approval::{ApprovalNotice, ApprovalRequest};
    use hcore::approval_notice::{NoticeOrigin, NoticeRoots, NoticeSource};
    use std::path::PathBuf;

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
        // Drive the handler and the responder concurrently: the handler enqueues
        // and parks on the receiver; the responder waits for the prompt to appear,
        // then approves it.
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

    /// A notice stands out of the log around it as a target's log does, and
    /// what it holds can't draw over the frame or the terminal.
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

    #[tokio::test]
    async fn cli_auto_approve_returns_true() {
        let handler = CliApprovalHandler::new(true);
        let ctoken = StdCancellationToken::new();
        assert!(handler.request_approval(req(), &ctoken).await.unwrap());
    }

    #[tokio::test]
    async fn cli_without_auto_approve_rejects() {
        // Non-TUI never prompts: without --auto-approve the gated target is denied.
        let handler = CliApprovalHandler::new(false);
        let ctoken = StdCancellationToken::new();
        assert!(!handler.request_approval(req(), &ctoken).await.unwrap());
    }
}
