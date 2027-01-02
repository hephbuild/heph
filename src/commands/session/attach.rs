//! `heph session attach`: the session's own TUI (or line output), fed from its
//! recording instead of an engine.
//!
//! The backends run unchanged, and the TUI is the run's own
//! [`tui::TuiProgressView`] in its attached role: the same view, render
//! functions and layout, with only what acts on the run left out (see
//! `Role` in `progress.rs`). The app's `run` routes each record through
//! [`SessionFeed::route`]: a build event goes to `ctx.event_sender()`, a log
//! line or failure report is printed through the sink, and the run's label,
//! approval prompt and finish instant go into the feed the view reads. What
//! the run printed below its final summary is printed below this viewer's,
//! once its TUI is torn down. `q` and Ctrl-C detach: they end this viewer,
//! never the session. The viewer records no session of its own.
//!
//! When the session ends (or was over when attached), the interactive view
//! stays up until `q` or Ctrl-C. It is frozen at the final state, with a
//! notice saying how and when the session ended. Only then does `attach`
//! exit, with the code for how the session ended ([`outcome_result`]). The
//! line form exits when the session ends, as nobody is there to press a key.

use crate::tui::session::SessionSlot;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use futures::StreamExt as _;
use futures::stream::BoxStream;
use hcore::shutdown::ShutdownTrigger;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::show::new_view;
use super::{SessionExit, ViewOpts, escape_replayed, require_known, resolve};
use crate::tui::session::{
    FeedRunLogLocator, HeaderKind, HolderNames, Routed, SessionFeed, SessionId, SessionItem,
    SessionMeta, SessionSource,
};
use crate::tui::{self, App, AppContext, CIAppView, LogSink};

/// How the follow ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// `q` or Ctrl-C: the session goes on.
    Detached,
    /// The session wrote its `End`.
    Ended(Option<i32>),
    /// The process went away without writing `End`.
    Lost,
}

pub(crate) async fn attach(
    sources: &[&dyn SessionSource],
    opts: ViewOpts,
    arg: &str,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &crate::commands::GlobalOptions,
) -> anyhow::Result<()> {
    let no_tui = global.no_tui;
    let (i, entry) = resolve(sources, arg, opts).await?;
    let meta = require_known(&entry)?.clone();
    let source = *sources
        .get(i)
        .ok_or_else(|| anyhow::anyhow!("the session's source went missing"))?;
    let stream = source.subscribe(entry.id).await?;

    // Ctrl-C, from the TUI's key handler or a SIGINT, detaches.
    let (shutdown, detach_rx) = ShutdownTrigger::new();
    let sigint_task = match trigger_on(SignalKind::interrupt(), shutdown.clone()) {
        Ok(task) => Some(task),
        Err(e) => {
            tracing::warn!(error = %e, "listening for ctrl-c; it will kill heph instead of detaching");
            None
        }
    };
    let interactive = tui::should_use_tui(no_tui);
    let app = AttachApp::new(
        global,
        meta,
        entry.live,
        source.holder_names(entry.id),
        stream,
        detach_rx,
        interactive,
    )
    .with_dir(source.dir(entry.id));
    let after = app.after.clone();
    // Boxed: the future holds the whole app, too large for its callers' frames.
    let run = Box::pin(tui::run_app(
        app,
        sink.clone(),
        session,
        interactive,
        shutdown,
    ));
    let outcome = run.await;
    if let Some(task) = sigint_task {
        task.abort();
    }
    // The run printed these below its final summary; the viewer's own summary
    // was printed at its teardown, so they land in the same place.
    sink.write_diagnostic(&after.take());
    let outcome = outcome?;
    if let Some(note) = exit_note(entry.id, outcome) {
        sink.write_diagnostic(&note);
    }
    outcome_result(entry.id, outcome)
}

/// Pulls `trigger` on every `kind` signal, from a spawned task.
///
/// The listener is armed here, on the calling thread, before the task is
/// spawned. `tokio::signal::ctrl_c()` arms nothing until it is first polled:
/// a Ctrl-C that lands before a worker polls the task would get SIGINT's
/// default action, and kill heph instead of detaching. The kind is a
/// parameter only so the test can prove this with a signal nobody else in
/// the test binary listens for.
pub(crate) fn trigger_on(
    kind: SignalKind,
    trigger: ShutdownTrigger,
) -> std::io::Result<JoinHandle<()>> {
    let mut sig = signal(kind)?;
    Ok(tokio::spawn(async move {
        while sig.recv().await.is_some() {
            trigger.trigger();
        }
    }))
}

/// The stderr line saying why `attach` exits as it does, when the code alone
/// would mislead. A session that recorded a code other than 0, 1 or 130 (an
/// older heph's, or not an exit status at all) mirrors as 1, and this names
/// the code it recorded. An `End` with no code is an error of its own,
/// rendered with its reason.
pub(crate) fn exit_note(id: SessionId, outcome: Outcome) -> Option<String> {
    let Outcome::Ended(Some(code)) = outcome else {
        return None;
    };
    match code {
        0 | 1 | 130 => None,
        _ => Some(format!("heph: session {id} exited {code}; exiting 1\n")),
    }
}

/// The command's result for how the follow ended.
pub(crate) fn outcome_result(id: SessionId, outcome: Outcome) -> anyhow::Result<()> {
    match outcome {
        Outcome::Detached | Outcome::Ended(Some(0)) => Ok(()),
        Outcome::Ended(Some(code)) => Err(SessionExit::mirrored(code).into()),
        Outcome::Ended(None) => Err(anyhow::anyhow!(
            "session {id} ended without an exit code (killed by a signal, or it panicked)"
        )),
        Outcome::Lost => Err(anyhow::anyhow!(
            "session {id} was lost: its process went away without recording its end"
        )),
    }
}

/// Text the run printed after its TUI was torn down, held until the viewer's
/// own TUI is: printed above a live viewport it would land above the summary.
#[derive(Debug, Clone, Default)]
struct AfterTeardown(Arc<Mutex<String>>);

impl AfterTeardown {
    fn push(&self, text: &str) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push_str(text);
    }

    fn take(&self) -> String {
        std::mem::take(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// What the attached dashboard reads logs and outputs through.
///
/// The viewer runs nothing, so it has no in-process run to read. An engine
/// over the run's own home reads what that heph wrote, through the same log
/// API and listings the run's dashboard uses. The engine is built from the
/// workspace root the session recorded, so attach works from any directory.
///
/// The LAST LINE column finds a running target's live file through the
/// session's own `RunLog` records ([`FeedRunLogLocator`]), and only if the
/// session was live when it was resolved. The Log tab finds it through every
/// live session under HOME, as the run's own Log tab does. Attached to a
/// session that is already over, neither names a live file.
enum Readers {
    Engine {
        tails: Arc<crate::commands::log::EngineTails>,
        target: Arc<crate::commands::log::EngineTargetReader>,
        /// The run's home, as this terminal resolves it too, and its
        /// workspace root: the approval view reads notices from the store
        /// under them by the sources the session recorded (read-only).
        notices: hcore::approval_notice::NoticeRoots,
    },
    /// No engine reads that home from here: why, in the tabs' words.
    Unavailable(String),
}

impl Readers {
    fn for_session(
        global: &crate::commands::GlobalOptions,
        meta: &SessionMeta,
        id: SessionId,
        live: bool,
        feed: &SessionFeed,
    ) -> Self {
        let (Some(root), Some(home), Some(locator)) = (
            meta.workspace_root.as_deref(),
            meta.home_dir.as_deref(),
            FeedRunLogLocator::new(feed.clone(), id, meta, live),
        ) else {
            return Self::Unavailable("the session recorded no workspace".into());
        };
        let (engine, resolved) =
            match crate::commands::bootstrap::new_reader_engine(global, std::path::Path::new(root))
            {
                Ok(built) => built,
                Err(e) => {
                    tracing::debug!(error = %format!("{e:#}"), "no reader engine for the session");
                    return Self::Unavailable(format!("{e:#}"));
                }
            };
        // The same workspace can resolve another home here (`HEPH_HOME`,
        // a profile, a moved checkout): its cache is not the run's, so
        // reading it would show another build's logs.
        if resolved != std::path::Path::new(home) {
            return Self::Unavailable(
                "this terminal resolves the workspace to another heph home than the run's".into(),
            );
        }
        let rt = tokio::runtime::Handle::current();
        Self::Engine {
            tails: Arc::new(
                crate::commands::log::EngineTails::new(Arc::clone(&engine), rt.clone())
                    .with_locator(Arc::new(locator)),
            ),
            target: Arc::new(crate::commands::log::EngineTargetReader::new(engine, rt)),
            notices: hcore::approval_notice::NoticeRoots {
                home: resolved,
                root: std::path::PathBuf::from(root),
            },
        }
    }
}

/// The target screen's reader when no engine reads the run's home.
struct NotAttached(String);

impl tui::dashboard::TargetReader for NotAttached {
    fn open_log(&self, _addr: &str) -> tui::dashboard::LogOpened {
        tui::dashboard::LogOpened::Unavailable(format!(
            "log not available when attached: {}",
            self.0
        ))
    }

    fn outputs(&self, _addr: &str, _failed: bool) -> tui::dashboard::OutputsFound {
        tui::dashboard::OutputsFound::Unavailable(format!(
            "outputs not available when attached: {}",
            self.0
        ))
    }
}

pub(super) struct AttachApp {
    id: SessionId,
    meta: SessionMeta,
    /// How this viewer names a lock holder's pid; the run's view named it
    /// from its own sessions directory the same way.
    holders: HolderNames,
    /// What the run's terminal showed besides build events, read by the view.
    feed: SessionFeed,
    /// The dashboard's log and output readers; `None` on the line backend.
    readers: Option<Readers>,
    /// The session's directory, where the run saved its notices.
    dir: Option<std::path::PathBuf>,
    after: AfterTeardown,
    stream: BoxStream<'static, anyhow::Result<SessionItem>>,
    detach_rx: mpsc::UnboundedReceiver<()>,
    quit_tx: mpsc::UnboundedSender<()>,
    quit_rx: mpsc::UnboundedReceiver<()>,
}

impl AttachApp {
    /// The viewer of `meta`'s session, following `stream`. Only the
    /// dashboard (`interactive`) reads logs, outputs and notices; the line
    /// backend needs no reader.
    pub(super) fn new(
        global: &crate::commands::GlobalOptions,
        meta: SessionMeta,
        live: bool,
        holders: HolderNames,
        stream: BoxStream<'static, anyhow::Result<SessionItem>>,
        detach_rx: mpsc::UnboundedReceiver<()>,
        interactive: bool,
    ) -> Self {
        let (quit_tx, quit_rx) = mpsc::unbounded_channel();
        let feed = SessionFeed::default();
        let readers =
            interactive.then(|| Readers::for_session(global, &meta, meta.id, live, &feed));
        Self {
            id: meta.id,
            meta,
            holders,
            feed,
            readers,
            dir: None,
            after: AfterTeardown::default(),
            stream,
            detach_rx,
            quit_tx,
            quit_rx,
        }
    }

    /// Read the notices that the run saved in `dir`, the session's directory.
    pub(super) fn with_dir(mut self, dir: Option<std::path::PathBuf>) -> Self {
        self.dir = dir;
        self
    }

    /// The feed `run` routes each record into, for a test to route a
    /// recorded session through without a backend.
    #[cfg(test)]
    pub(super) fn feed(&self) -> &SessionFeed {
        &self.feed
    }
}

/// The line form: only selects which stock line view a session gets, and
/// renders nothing itself. A session recorded without a TUI already logged
/// every line a line view would print, so its log records are the whole
/// output; one that had a TUI gets the line view of its kind.
pub(crate) enum LineView {
    Quiet,
    Progress(Box<tui::CiProgressView>),
    Gc(Box<tui::GcCiView>),
}

impl LineView {
    fn as_view(&mut self) -> Option<&mut dyn CIAppView> {
        match self {
            Self::Quiet => None,
            Self::Progress(v) => Some(v.as_mut()),
            Self::Gc(v) => Some(v.as_mut()),
        }
    }

    fn as_view_ref(&self) -> Option<&dyn CIAppView> {
        match self {
            Self::Quiet => None,
            Self::Progress(v) => Some(v.as_ref()),
            Self::Gc(v) => Some(v.as_ref()),
        }
    }
}

impl CIAppView for LineView {
    fn begin(&self) {
        if let Some(v) = self.as_view_ref() {
            v.begin();
        }
    }

    fn apply(&mut self, ev: &hcore::events::BuildEvent) {
        if let Some(v) = self.as_view() {
            v.apply(ev);
        }
    }

    fn finish(&self) {
        if let Some(v) = self.as_view_ref() {
            v.finish();
        }
    }

    fn name_lock_holders(&mut self, names: HolderNames) {
        if let Some(v) = self.as_view() {
            v.name_lock_holders(names);
        }
    }
}

#[async_trait]
impl App for AttachApp {
    type Output = Outcome;
    type TuiView = tui::TuiProgressView;
    type CiView = LineView;

    fn tui_view(&self) -> Self::TuiView {
        let quit = self.quit_tx.clone();
        // Attached, the view is the dashboard: it has no line.
        let view = new_view(&self.meta).attached(self.id, self.feed.clone(), move || {
            // The app may already be gone; then there is nothing to detach.
            let _gone = quit.send(());
        });
        let view = match &self.dir {
            Some(dir) => view.with_saved_notices(dir.clone()),
            None => view,
        };
        match &self.readers {
            // A notice that the session did not save is read only from the run's
            // own home; elsewhere it reads "notice unavailable", never a path.
            Some(Readers::Engine {
                tails,
                target,
                notices,
            }) => view
                .with_log_reader(Arc::clone(tails) as _)
                .with_target_reader(Arc::clone(target) as _)
                .with_notices(
                    notices.clone(),
                    crate::engine::approval::read_notice_from_store,
                ),
            Some(Readers::Unavailable(why)) => {
                view.with_target_reader(Arc::new(NotAttached(why.clone())))
            }
            None => view,
        }
    }

    fn ci_view(&self) -> Self::CiView {
        if !self.meta.interactive {
            LineView::Quiet
        } else {
            match self.meta.header {
                HeaderKind::Gc => {
                    LineView::Gc(Box::new(tui::GcCiView::new(self.meta.label.clone())))
                }
                // A failure's tail as the run carried it: already cut to the
                // run's own --log-lines.
                HeaderKind::Build | HeaderKind::Unknown => LineView::Progress(Box::new(
                    tui::CiProgressView::new(self.meta.label.clone()).with_log_lines(usize::MAX),
                )),
            }
        }
    }

    fn records_session(&self) -> bool {
        false
    }

    /// The backend hands these to the view and resolves through them, as it
    /// does a run's own.
    fn lock_holders(&self) -> Option<HolderNames> {
        Some(self.holders.clone())
    }

    async fn run(mut self, ctx: AppContext) -> anyhow::Result<Outcome> {
        let events = ctx.event_sender();
        // The time of the last record read: the instant a session's end is
        // shown against.
        let mut last_at = None;
        loop {
            let item = tokio::select! {
                item = self.stream.next() => item,
                _ = self.detach_rx.recv() => return Ok(Outcome::Detached),
                _ = self.quit_rx.recv() => return Ok(Outcome::Detached),
            };
            // A follower that stopped without saying how: nothing more will
            // come, and nothing says the session ended cleanly.
            let Some(item) = item else {
                return Ok(self.ended(None, true, last_at));
            };
            let record = match item? {
                SessionItem::Record(record) => record,
                SessionItem::CaughtUp { skipped } => {
                    if skipped > 0 {
                        tracing::warn!(skipped, "some recorded lines could not be read");
                    }
                    continue;
                }
                SessionItem::Ended { exit, lost } => {
                    return Ok(self.ended(exit, lost, last_at));
                }
            };
            last_at = Some(record.at_unix_ms);
            match self.feed.route(*record) {
                Routed::Event(ev) => {
                    if let Some(tx) = &events {
                        // The renderer is gone only when the backend is
                        // tearing down; the next select ends the loop.
                        drop(tx.send(*ev));
                    }
                }
                // The run's own colours, on a viewer that takes colour.
                Routed::Print(text) => ctx
                    .sink()
                    .write_diagnostic(&escape_replayed(&text, ctx.sink().color_enabled())),
                Routed::AfterTeardown(text) => self
                    .after
                    .push(&escape_replayed(&text, ctx.sink().color_enabled())),
                Routed::Nothing => {}
            }
        }
    }
}

impl AttachApp {
    /// The session is over: returns the outcome `attach` exits with.
    ///
    /// It also puts the end in the feed, unless the user asked to leave as
    /// the end arrived. The interactive view then stays on screen, saying how
    /// the session ended, until `q` or Ctrl-C. The line backend never holds:
    /// nobody is there to press a key. `last_at` is the time of the session's
    /// last record read.
    pub(super) fn ended(&mut self, exit: Option<i32>, lost: bool, last_at: Option<u64>) -> Outcome {
        use crate::tui::session::{EndKind, SessionEnd};
        let (outcome, kind) = if lost {
            (Outcome::Lost, EndKind::Lost)
        } else {
            (Outcome::Ended(exit), EndKind::Exited(exit))
        };
        // A `q` or Ctrl-C that raced the end was a request to leave: honour
        // it rather than hold for another press.
        let leaving = self.quit_rx.try_recv().is_ok() || self.detach_rx.try_recv().is_ok();
        if !leaving {
            self.feed.set_ended(SessionEnd {
                kind,
                at_ms: last_at.unwrap_or_else(hcore::events::now_unix_ms),
            });
        }
        outcome
    }
}
