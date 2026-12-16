//! `heph auth` — the preflight, and the one place a human signs in.
//!
//! # Why this is top-level and not `heph tool auth`
//!
//! It is a command a developer runs directly and often, which is the line the
//! `tool` group is on the other side of, and it matches the shape of every vendor
//! CLI a user already has muscle memory for. That also makes it frozen once
//! shipped: moving it later would need a permanent alias.
//!
//! # A build never signs anyone in
//!
//! It fails with the exact command to run, and a human runs it here, in the
//! foreground, where heph owns the terminal because it is the only thing using
//! it. That removes a whole seam — nothing has to hand a child process the
//! terminal mid-build — and it removes an event: with no prompt during a build,
//! no login URL can reach the hook stream and end up in a pull-request comment.
//!
//! # And even `login` does not require a tty
//!
//! An agent's stderr is not a terminal. It runs the command, relays the URL and
//! code a human needs, and the human finishes elsewhere. Demanding a terminal
//! would strand the agent with no path forward.

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::progress_app::{DashboardArgs, request_state, run_with_progress_out};
use crate::engine::credential::{SourceLogin, StoreLookup, parse_for_fetch, source_login};
use crate::engine::credential_presenter::PresenterPluginMissing;
use crate::engine::credential_state::{Answer, ChoicePrompt, Hold, LoginTerminal};
use crate::engine::{Engine, get_cwp};
use crate::tui::session::SessionSlot;
use crate::tui::{self, AppContext, LogSink};
use anyhow::Context as _;
use clap::{Args, Subcommand};
use hbuiltins::plugincredential::{CredentialDef, DRIVER_NAME, SourceDecl, SourceKind};
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hplugin::credential::sign_in::escape_control;
use hplugin::credential::source::Yield;
use hplugin::credential::source::{
    ChoiceFrom, ChoiceUnavailable, HostRefusal, LoginRequest, SignInReport,
};
use std::io::Write as _;
use std::sync::Arc;

#[derive(Args)]
pub struct AuthArgs {
    #[command(subcommand)]
    pub command: AuthCommands,
}

#[derive(Subcommand)]
pub enum AuthCommands {
    /// One row per declared credential: is it available here, from where, and
    /// until when
    ///
    /// The preflight. Exits non-zero unless every row is `ok`, so a caller can
    /// branch without parsing and then parse to learn what to run.
    ///
    /// Probes each chain; it does not acquire anything, so it runs no vendor CLI
    /// and signs nobody in.
    ///
    /// Examples:
    ///
    /// `heph auth status`
    ///
    /// `heph auth status //auth/... --json`
    Status(StatusArgs),
    /// The whole chain walk: every source, why each was skipped, which won
    ///
    /// What to run when `status` says something is unavailable and the reason is
    /// not obvious. Prints the same structure the "no source applies" build
    /// failure does, so the diagnostic and the failure can never drift apart.
    ///
    /// Example: `heph auth explain //auth:aws`
    Explain(ExplainArgs),
    /// Run the sign-in commands of every source that is stale
    ///
    /// Stale is a source the probe skipped, or the chosen source when
    /// acquiring from it fails — the probe only checks that its tool is there,
    /// so an expired session behind an installed tool shows up here. `--force`
    /// signs in to the chosen source regardless.
    ///
    /// Never requires a terminal: it runs the vendor's own command with this
    /// process's stdio attached, so a browser flow works interactively and an
    /// agent sees the URL and code on its own output.
    ///
    /// A source that signs in itself (a plugin's, such as an SSO account)
    /// prints what it signed in to, each choice it made and where the choice
    /// came from, and where its state is. A choice it cannot ask without a
    /// terminal fails with the variable that answers it.
    ///
    /// Examples:
    ///
    /// `heph auth login` — everything that has gone stale
    ///
    /// `heph auth login //auth:aws` — one credential
    ///
    /// `heph auth login //auth:aws --force` — sign in again anyway
    ///
    /// `heph auth login //auth:aws --rechoose` — pick the role again
    Login(LoginArgs),
    /// Forget every acquired credential, in this process and on disk, and sign
    /// out of every source that signs in itself
    ///
    /// Clears `<home>/auth`, then removes the sign-in states under
    /// `~/.heph/auth-state`. Those are per user, so this signs you out in
    /// every checkout. The vendor CLIs' own sessions are untouched — heph
    /// does not own those, and signing you out of `aws` because you asked heph to
    /// forget a cache entry would be a surprise.
    Logout(LogoutArgs),
}

#[derive(Args, Clone)]
pub struct StatusArgs {
    /// Package matcher limiting which credentials are listed. Defaults to the
    /// whole workspace.
    #[arg(value_name = "PACKAGE_MATCHER")]
    pub matcher: Option<String>,
    #[command(flatten)]
    pub dashboard: DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<Row>,
}

#[derive(Args, Clone)]
pub struct ExplainArgs {
    /// The credential to explain.
    #[arg(value_name = "TARGET_ADDRESS")]
    pub addr: String,
    #[command(flatten)]
    pub dashboard: DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<ExplainView>,
}

#[derive(Args, Clone)]
pub struct LoginArgs {
    /// Credential to sign in to. Defaults to every one that has gone stale.
    #[arg(value_name = "TARGET_ADDRESS")]
    pub addr: Option<String>,
    /// Sign in again even where the session still works, forgetting what heph cached for the credential
    ///
    /// To switch accounts, or when a session is broken in a way heph cannot see.
    #[arg(long, short)]
    pub force: bool,
    /// Make the source's choices again (a role, say) without signing in again
    ///
    /// Name the credential to choose for. Stored answers are not used. A
    /// source whose sign-in only runs commands makes no choices, and this
    /// does nothing for it.
    #[arg(long, conflicts_with = "force")]
    pub rechoose: bool,
    #[command(flatten)]
    pub dashboard: DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<LoginRecord>,
}

#[derive(Args, Clone)]
pub struct LogoutArgs {
    #[command(flatten)]
    pub out: output::JsonArgs<LogoutRecord>,
}

impl AuthArgs {
    /// `status`, `explain` and `login` can build targets — a source's `runner`
    /// is one, and probing under it builds it — so they run under the TUI like
    /// `run` does, rather than sitting silent for as long as a devenv shell
    /// takes to build. `logout` touches only the credential store.
    pub fn execute(
        &self,
        sink: LogSink,
        session: &Arc<SessionSlot>,
        global: &GlobalOptions,
    ) -> anyhow::Result<()> {
        match &self.command {
            AuthCommands::Status(a) => {
                bootstrap::block_on(status(a.clone(), sink, session, global.clone()))?
            }
            AuthCommands::Explain(a) => {
                bootstrap::block_on(explain(a.clone(), sink, session, global.clone()))?
            }
            AuthCommands::Login(a) => {
                bootstrap::block_on(login(a.clone(), sink, session, global.clone()))?
            }
            AuthCommands::Logout(a) => bootstrap::block_on(logout(a, session, global))?,
        }
    }
}

/// What `status` says about one credential.
///
/// Three states, and the distinction between the last two is the whole value of
/// the command: "you need to run something" is actionable, "nothing here can
/// work" is a configuration bug.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// A source applies here.
    Ok,
    /// No source applies, but one of them has a sign-in command.
    NeedsSignIn,
    /// No source applies and none can be repaired by signing in.
    Unavailable,
}

impl State {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::NeedsSignIn => "needs sign-in",
            Self::Unavailable => "unavailable",
        }
    }
}

/// `heph auth status --json`: one element per credential, sorted by address.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct Row {
    /// The credential's address.
    addr: String,
    /// `ok`, `needs_sign_in` or `unavailable`.
    state: State,
    /// The winning source, or the first one that could be repaired.
    source: String,
    /// When the cached material expires, RFC 3339; absent when unknown.
    // Absolute, never a relative `expires_in` — which is only true at the
    // moment it was emitted, and a caller that stores the answer would be
    // wrong by however long it took to get there.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    /// The sign-in commands to run, each an argv; absent when there is none.
    // Structured data rather than prose, so `--json` consumers and the
    // terminal render the same instruction.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    login: Vec<Vec<String>>,
    /// The plugin a presentation of this credential needs and the workspace
    /// does not configure (D7), so the state is `unavailable`; absent
    /// otherwise. The fix is its entry in `.hephconfig`'s `plugins:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    needs_plugin: Option<String>,
    /// On `needs_sign_in`, why the source in `source` does not apply, as its
    /// probe said; absent otherwise (`heph auth explain` has every source's).
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// What the source in `source` last signed in to, for a source that
    /// signs in itself and is signed in; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    sign_in: Option<SignInView>,
}

/// What a source that signs in itself last signed in to: the report its
/// sign-in made, and where its state is.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct SignInView {
    /// What was signed in to (an account, a project).
    subject: String,
    /// Each choice the sign-in made.
    selections: Vec<SelectionView>,
    /// When the session ends, RFC 3339; absent when the source cannot tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_expires: Option<String>,
    /// The source's tool renews its token until the session ends.
    refreshable: bool,
    /// The sign-in state's directory (per user, shared by every checkout).
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
}

/// One choice a sign-in made.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct SelectionView {
    /// What was chosen (`role`).
    id: String,
    /// The answer.
    value: String,
    /// Where the answer came from.
    from: ChoiceFromView,
}

/// Where a choice's answer came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum ChoiceFromView {
    /// The declaration names it.
    Declared,
    /// The `HEPH_<PLUGIN>_<ID>_<SCOPE>` variable.
    Env,
    /// A stored answer from an earlier sign-in.
    Stored,
    /// The only option.
    Only,
    /// Asked at the terminal.
    Prompt,
}

impl From<ChoiceFrom> for ChoiceFromView {
    fn from(from: ChoiceFrom) -> Self {
        match from {
            ChoiceFrom::Declared => Self::Declared,
            ChoiceFrom::Env => Self::Env,
            ChoiceFrom::Stored => Self::Stored,
            ChoiceFrom::Only => Self::Only,
            ChoiceFrom::Prompt => Self::Prompt,
        }
    }
}

impl ChoiceFromView {
    fn describe(self) -> &'static str {
        match self {
            Self::Declared => "declared",
            Self::Env => "from the environment",
            Self::Stored => "stored",
            Self::Only => "the only option",
            Self::Prompt => "chosen",
        }
    }
}

impl SignInView {
    fn new(report: &SignInReport, state: &std::path::Path) -> Self {
        Self {
            subject: report.subject.clone(),
            selections: report
                .selections
                .iter()
                .map(|(id, chosen)| SelectionView {
                    id: id.clone(),
                    value: chosen.value.clone(),
                    from: chosen.from.into(),
                })
                .collect(),
            session_expires: report.session_expires.clone(),
            refreshable: report.refreshable,
            state: state.to_path_buf(),
        }
    }

    /// The report as one line: `signed in to <subject>, role Dev (stored;
    /// change with …), session ends …; state <dir>`. Everything a server
    /// sent is printed with control characters escaped.
    fn render(&self, addr: &str) -> String {
        let mut parts = vec![format!("signed in to {}", escape_control(&self.subject))];
        let changeable = self
            .selections
            .iter()
            .any(|s| s.from != ChoiceFromView::Declared);
        for (i, s) in self.selections.iter().enumerate() {
            let change = if changeable && i + 1 == self.selections.len() {
                format!("; change with heph auth login --rechoose {addr}")
            } else {
                String::new()
            };
            parts.push(format!(
                "{} {} ({}{change})",
                escape_control(&s.id),
                escape_control(&s.value),
                s.from.describe()
            ));
        }
        if let Some(at) = &self.session_expires {
            parts.push(format!("session ends {}", escape_control(at)));
        }
        if self.refreshable {
            parts.push("token refreshes until the session ends".to_owned());
        }
        format!("{}; state {}", parts.join(", "), self.state.display())
    }
}

/// What a signed-in source last reported, read from its state; `None` for
/// a source that does not sign in itself, or is signed out. A state that
/// cannot be read is logged and reported as `None`: `status` reports, it
/// does not fail on one state.
async fn sign_in_view(engine: &Engine, addr: &Addr, src: &SourceDecl) -> Option<SignInView> {
    let state = match engine.source_sign_in(src) {
        Ok(Some(sign_in)) => sign_in.state,
        Ok(None) => return None,
        Err(e) => {
            tracing::warn!(%addr, error = %format!("{e:#}"), "reading the sign-in state");
            return None;
        }
    };
    let read = state.clone();
    let meta = hcore::blocking::run(move || -> anyhow::Result<_> {
        if read.generation()?.is_none() {
            return Ok(None);
        }
        read.read_meta()
    })
    .await;
    match meta {
        Ok(meta) => meta.map(|m| SignInView::new(&m.report, state.dir())),
        Err(e) => {
            tracing::warn!(%addr, error = %format!("{e:#}"), "reading the sign-in state");
            None
        }
    }
}

async fn status(
    args: StatusArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let m = credential_matcher(args.matcher.as_deref())?;
    let (engine, shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let label = format!(
        "Checking credentials in {}",
        args.matcher.as_deref().unwrap_or("//...")
    );
    let dashboard = args.dashboard.dashboard;
    run_with_progress_out(
        label,
        sink,
        session,
        global.no_tui,
        &args.out.clone(),
        dashboard,
        shutdown,
        move |ctx| status_body(engine, args, m, global.fail_fast, ctx),
    )
    .await
}

async fn status_body(
    engine: Arc<Engine>,
    args: StatusArgs,
    m: Matcher,
    fail_fast: bool,
    ctx: AppContext,
) -> anyhow::Result<()> {
    let rs = request_state(&engine, &ctx);
    let gaps = crate::engine::Gaps::new(args.matcher.as_deref().unwrap_or("//..."));
    let discovery = crate::engine::Discovery::keep_going_unless(fail_fast, &gaps);
    let creds = credentials_matching(&engine, &rs, &m, discovery).await?;

    let mut rows = Vec::with_capacity(creds.len());
    for (addr, def) in &creds {
        rows.push(row_for(&engine, &rs, addr, def).await);
    }

    if args.out.enabled() {
        // The TUI is off: the document goes straight to stdout.
        let cancelled = || rs.ctoken().is_cancelled();
        status_json(args.out.printer(), &rows, gaps.is_empty(), &cancelled)?;
    } else {
        // Rendered whole, then printed with the TUI paused: the table must not
        // land inside a live frame.
        let out = render_status(&rows, gaps.is_empty())?;
        if !out.is_empty() {
            tui::paused!(ctx, { std::io::stdout().write_all(out.as_bytes()) })
                .context("writing the credential table")?;
        }
    }

    // A credential the walk could not reach is not in the table at all, which
    // is worse than one that is not ok.
    crate::commands::errors::require_complete_selection(&gaps)?;
    status_verdict(&rows)
}

/// `status --json`: the rows, closed only when the walk reached the whole
/// selection (D10).
fn status_json<W: std::io::Write>(
    printer: output::Printer<'_, Row, W>,
    rows: &[Row],
    complete: bool,
    cancelled: output::Cancelled<'_>,
) -> anyhow::Result<()> {
    let mut list = printer.start_list()?;
    if list.push_iter(rows)? == output::Flow::Continue && complete {
        list.finish(cancelled)?;
    }
    Ok(())
}

/// What `status` prints on stdout. `complete` is whether the walk reached the
/// whole selection.
fn render_status(rows: &[Row], complete: bool) -> anyhow::Result<String> {
    use std::fmt::Write as _;

    if rows.is_empty() {
        // "None here" would be a claim the walk cannot make if it skipped
        // part of the workspace; the incomplete block says that instead.
        return Ok(if complete {
            "no `credential` targets in this workspace\n".to_string()
        } else {
            String::new()
        });
    }
    let mut out = String::new();
    let widest = rows.iter().map(|r| r.addr.len()).max().unwrap_or(0);
    for r in rows {
        // A source that signs in itself has no `login` argv, and still needs
        // the command.
        let tail = match (&r.needs_plugin, &r.expires_at, r.state, &r.reason) {
            (Some(plugin), _, _, _) => {
                format!("add the `{plugin}` plugin to `plugins:` in `.hephconfig`")
            }
            (None, Some(at), _, _) => format!("expires {at}"),
            (None, None, State::NeedsSignIn, Some(reason)) => {
                format!(
                    "{}; run: heph auth login {}",
                    escape_control(reason),
                    r.addr
                )
            }
            (None, None, State::NeedsSignIn, None) => {
                format!("run: heph auth login {}", r.addr)
            }
            (None, None, _, _) => String::new(),
        };
        writeln!(
            out,
            "{:<widest$}  {:<14} {:<24} {tail}",
            r.addr,
            r.state.label(),
            r.source
        )
        .context("render the status table")?;
        if let Some(sign_in) = &r.sign_in {
            writeln!(out, "  {}", sign_in.render(&r.addr)).context("render the status table")?;
        }
    }
    Ok(out)
}

/// The exit of `status`: non-zero unless every row is ok, so a caller can
/// branch on the exit status and only then parse to learn what to run.
fn status_verdict(rows: &[Row]) -> anyhow::Result<()> {
    if rows.iter().any(|r| r.state != State::Ok) {
        anyhow::bail!(
            "{} of {} credentials are not available here — `heph auth explain <addr>` says why",
            rows.iter().filter(|r| r.state != State::Ok).count(),
            rows.len()
        );
    }
    Ok(())
}

async fn row_for(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
) -> Row {
    // D7 before any source is probed, as `run`, `explain` and `login` check
    // it: a presenter of an unconfigured plugin makes the credential
    // unusable here whichever source would win, and no sign-in repairs that.
    if let Err(err) = engine.check_presenter_plugins(addr, def) {
        return Row {
            addr: addr.format(),
            state: State::Unavailable,
            source: def
                .sources
                .first()
                .map_or_else(|| "—".to_string(), |s| s.label()),
            expires_at: None,
            login: Vec::new(),
            needs_plugin: err
                .downcast_ref::<PresenterPluginMissing>()
                .map(|m| m.plugin.clone()),
            reason: None,
            sign_in: None,
        };
    }
    let walk = match engine.walk_chain(rs, addr, def).await {
        Ok(walk) => walk,
        // A probe that did not answer: no source is chosen past it, and no
        // sign-in is offered for a tool that is slow rather than signed out.
        Err(err) => {
            return Row {
                addr: addr.format(),
                state: State::Unavailable,
                source: err
                    .downcast_ref::<crate::engine::credential::ProbeTimedOut>()
                    .map_or_else(|| "—".to_string(), |t| t.source.clone()),
                expires_at: None,
                login: Vec::new(),
                needs_plugin: None,
                reason: None,
                sign_in: None,
            };
        }
    };
    let chosen = walk.iter().find(|s| s.skipped.is_none());
    match chosen {
        Some(step) => {
            let src = def.sources.get(step.index);
            // Best-effort: the disk tier is keyed on the chosen source *and the
            // identity that acquired it*, and status deliberately acquires
            // nothing — so a credential whose key depends on what acquiring
            // another one yields reports no expiry rather than a guessed one.
            let expires_at = match src {
                Some(s) => cached_expiry(engine, rs, addr, def, s).await,
                None => None,
            };
            Row {
                addr: addr.format(),
                state: State::Ok,
                source: step.label.clone(),
                expires_at,
                login: Vec::new(),
                needs_plugin: None,
                reason: None,
                sign_in: match src {
                    Some(src) => sign_in_view(engine, addr, src).await,
                    None => None,
                },
            }
        }
        None => {
            let repairable = walk
                .iter()
                .filter_map(|s| def.sources.get(s.index).map(|src| (s, src)))
                .find(|(s, src)| {
                    s.sign_in_repairs && engine.has_sign_in(src) || !source_login(src).is_empty()
                });
            match repairable {
                Some((step, src)) => Row {
                    addr: addr.format(),
                    state: State::NeedsSignIn,
                    source: step.label.clone(),
                    expires_at: None,
                    login: source_login(src).to_vec(),
                    needs_plugin: None,
                    reason: step.skipped.clone(),
                    // Signed in and still not applying (a session that
                    // ended): what it last signed in to says which.
                    sign_in: sign_in_view(engine, addr, src).await,
                },
                None => Row {
                    addr: addr.format(),
                    state: State::Unavailable,
                    source: walk
                        .first()
                        .map(|s| s.label.clone())
                        .unwrap_or_else(|| "—".to_string()),
                    expires_at: None,
                    login: Vec::new(),
                    needs_plugin: None,
                    // `heph auth explain` gives every source's.
                    reason: None,
                    sign_in: None,
                },
            }
        }
    }
}

/// The expiry of a cached entry for this credential + source, when one exists.
async fn cached_expiry(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
    source: &SourceDecl,
) -> Option<String> {
    match cached_hit(engine, rs, addr, def, source).await {
        StoreLookup::Hit(hit) => rfc3339(hit.material.expires_at?),
        StoreLookup::Nothing | StoreLookup::DependsOn { .. } => None,
    }
}

/// The store entry a run acquiring `addr` through `source` would be handed,
/// or why status and explain cannot tell ([`Engine::stored_hit`]): the key
/// of a source naming other credentials folds in theirs, computed from
/// their declarations without acquiring them. Best-effort: a key that
/// cannot be computed (signed out) holds nothing as far as status and
/// explain can tell. A `persist = False` credential holds nothing there: a
/// run neither writes nor reads its entry.
async fn cached_hit(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
    source: &SourceDecl,
) -> StoreLookup {
    if !def.persist {
        return StoreLookup::Nothing;
    }
    match engine.stored_hit(rs, addr, source).await {
        Ok(found) => found,
        Err(err) => {
            tracing::debug!(%addr, source = %source.label(), error = %format!("{err:#}"), "no store key for the chosen source");
            StoreLookup::Nothing
        }
    }
}

/// Unix seconds as RFC 3339, `None` past what a timestamp holds.
fn rfc3339(secs: u64) -> Option<String> {
    let at = chrono::DateTime::from_timestamp(i64::try_from(secs).ok()?, 0)?;
    Some(at.to_rfc3339())
}

/// `heph auth explain --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct ExplainView {
    /// The credential's address.
    addr: String,
    /// Every source of its chain, in order: whether it applies here, and why
    /// not.
    sources: Vec<ExplainStep>,
    /// Every remote cache that names it (`caches.<name>.credential`), in
    /// config order, and where it stands in this process: a cache
    /// credential is acquired lazily, at the cache's first remote lookup, so
    /// a fresh `explain` reports `not_bootstrapped` (D28).
    caches: Vec<ExplainCache>,
    /// What refresh ahead would do with the material held now, in this
    /// process or the credential store, through the presentation of the
    /// source that acquired it (R-D13). A prediction from the function a
    /// run's timer uses, not a guarantee. Always present since `explain`
    /// reports why there is no prediction: mode `not_predicted`, reason
    /// `nothing_held` (`explain` acquires nothing), `depends_on_parent` (the
    /// store holds material for it, but whether a run would use it depends
    /// on what acquiring `parents` yields) or `render_failed` (the
    /// presentation cannot be rendered without a build). A heph that
    /// predates `not_predicted` left the object out instead.
    #[serde(skip_serializing_if = "Option::is_none")]
    refresh: Option<ExplainRefresh>,
    /// When the held material expires and where that came from; absent when
    /// it has no expiry, or nothing holds it. Present on `render_failed`
    /// when the held material has an expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    expiry: Option<ExplainExpiry>,
}

/// [`ExplainView::refresh`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ExplainRefresh {
    /// How the material is kept current: a presented file `file_rewrite`
    /// ahead of expiry, a helper fetching `on_demand` on each call, or a
    /// `snapshot` the target keeps as it started; `not_predicted` when
    /// `explain` cannot tell, its `reason` saying why.
    mode: RefreshModeView,
    /// Why, when it is not the plain case: `no_expiry` (nothing to refresh
    /// ahead of), `no_qualifying_file` (no presented file carries the
    /// material; an environment variable is never rewritten) or
    /// `short_lifetime` (rewrites are paced by the 15 s floor); on
    /// `not_predicted`, `nothing_held`, `depends_on_parent` or
    /// `render_failed`. A newer heph may add one.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<PlanReasonView>,
    /// On `depends_on_parent`: the credentials the store key depends on,
    /// which `explain` does not acquire (or the target the source names,
    /// which it does not read or run), as addresses, in declaration order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parents: Vec<String>,
    /// On `no_expiry`, when the source names a JWT for the expiry: why the
    /// JWT gave none.
    #[serde(skip_serializing_if = "Option::is_none")]
    no_jwt_exp: Option<NoJwtExpView>,
    /// The same reason, for the text form's wording.
    #[serde(skip)]
    no_jwt_exp_why: Option<hplugin::credential::NoJwtExp>,
    /// On `file_rewrite`: how far ahead of the expiry the file is
    /// rewritten, in seconds, before a run's jitter (which only moves it
    /// earlier, by at most 30 s).
    #[serde(skip_serializing_if = "Option::is_none")]
    lead_secs: Option<u64>,
    /// On `file_rewrite`: when, RFC 3339: the expiry less the lead.
    #[serde(skip_serializing_if = "Option::is_none")]
    point: Option<String>,
    /// What the prediction was made from: material this `process` holds, or
    /// the credential `store`'s entry; `nothing` on `nothing_held` and
    /// `depends_on_parent`.
    from: HeldIn,
    /// On `render_failed`: why, for the text form's wording.
    #[serde(skip)]
    render_error: Option<String>,
}

/// [`ExplainView::expiry`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ExplainExpiry {
    /// The expiry, RFC 3339.
    at: String,
    /// Where it came from: what the `source` reported, a declared `ttl`, or
    /// the `exp` claim of the JWT the source names (`jwt_exp`).
    origin: ExpiryOriginView,
}

/// [`ExplainRefresh::mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum RefreshModeView {
    FileRewrite,
    OnDemand,
    Snapshot,
    NotPredicted,
}

/// [`ExplainRefresh::reason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum PlanReasonView {
    NoExpiry,
    NoQualifyingFile,
    ShortLifetime,
    NothingHeld,
    /// The store holds material for the credential, but its key depends on
    /// [`ExplainRefresh::parents`], which `explain` does not acquire.
    DependsOnParent,
    RenderFailed,
}

/// [`ExplainRefresh::no_jwt_exp`]: [`hplugin::credential::NoJwtExp`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum NoJwtExpView {
    NotAString,
    NotAJwt,
    TooLarge,
    NotBase64,
    NotJson,
    NoExp,
    NotAnInteger,
    Past,
    TooFar,
}

/// [`ExplainRefresh::from`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum HeldIn {
    Process,
    Store,
    /// No material the prediction was made from: `not_predicted` with
    /// `nothing_held` or `depends_on_parent`.
    Nothing,
}

/// [`ExplainExpiry::origin`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum ExpiryOriginView {
    Source,
    Ttl,
    JwtExp,
}

impl From<hplugin::credential::NoJwtExp> for NoJwtExpView {
    fn from(r: hplugin::credential::NoJwtExp) -> Self {
        use hplugin::credential::NoJwtExp as N;
        match r {
            N::NotAString => Self::NotAString,
            N::NotAJwt => Self::NotAJwt,
            N::TooLarge => Self::TooLarge,
            N::NotBase64 => Self::NotBase64,
            N::NotJson => Self::NotJson,
            N::NoExp => Self::NoExp,
            N::NotAnInteger => Self::NotAnInteger,
            N::Past => Self::Past,
            N::TooFar => Self::TooFar,
        }
    }
}

/// The prediction's two parts for `material`, acquired at `acquired_at`.
fn explain_prediction(
    plan: &crate::engine::credential_refresh::RefreshPlan,
    material: &hplugin::credential::Material,
    from: HeldIn,
) -> (ExplainRefresh, Option<ExplainExpiry>) {
    use crate::engine::credential_refresh::{PlanReason, RefreshMode};
    use hplugin::credential::ExpiryNote;
    let note = material.expiry_note;
    let no_jwt_exp = match note {
        Some(ExpiryNote::NoJwtExp(r)) if material.expires_at.is_none() => Some(r),
        _ => None,
    };
    let refresh = ExplainRefresh {
        mode: match plan.mode {
            RefreshMode::FileRewrite => RefreshModeView::FileRewrite,
            RefreshMode::OnDemand => RefreshModeView::OnDemand,
            RefreshMode::Snapshot => RefreshModeView::Snapshot,
        },
        reason: plan.reason.map(|r| match r {
            PlanReason::NoExpiry => PlanReasonView::NoExpiry,
            PlanReason::NoQualifyingFile => PlanReasonView::NoQualifyingFile,
            PlanReason::ShortLifetime => PlanReasonView::ShortLifetime,
        }),
        parents: Vec::new(),
        no_jwt_exp: no_jwt_exp.map(Into::into),
        no_jwt_exp_why: no_jwt_exp,
        lead_secs: plan.lead.map(|l| l.as_secs()),
        point: plan
            .point
            .and_then(|p| p.duration_since(std::time::UNIX_EPOCH).ok())
            .and_then(|d| rfc3339(d.as_secs())),
        from,
        render_error: None,
    };
    (refresh, explain_expiry(material))
}

/// [`ExplainView::expiry`] for `material`: `None` when it has no expiry.
fn explain_expiry(material: &hplugin::credential::Material) -> Option<ExplainExpiry> {
    use hplugin::credential::ExpiryNote;
    let at = material.expires_at.and_then(rfc3339)?;
    Some(ExplainExpiry {
        at,
        origin: match material.expiry_note {
            Some(ExpiryNote::Ttl) => ExpiryOriginView::Ttl,
            Some(ExpiryNote::JwtExp) => ExpiryOriginView::JwtExp,
            Some(ExpiryNote::NoJwtExp(_)) | None => ExpiryOriginView::Source,
        },
    })
}

/// A `not_predicted` [`ExplainRefresh`]: `reason` says why, `render_error`
/// what failed on `render_failed`.
fn not_predicted(
    reason: PlanReasonView,
    from: HeldIn,
    render_error: Option<String>,
) -> ExplainRefresh {
    ExplainRefresh {
        mode: RefreshModeView::NotPredicted,
        reason: Some(reason),
        parents: Vec::new(),
        no_jwt_exp: None,
        no_jwt_exp_why: None,
        lead_secs: None,
        point: None,
        from,
        render_error,
    }
}

/// `not_predicted{depends_on_parent}`: the store holds material for the
/// credential, but its key depends on `parents`.
fn depends_on_parent(parents: &[Addr]) -> ExplainRefresh {
    ExplainRefresh {
        parents: parents.iter().map(Addr::format).collect(),
        ..not_predicted(PlanReasonView::DependsOnParent, HeldIn::Nothing, None)
    }
}

/// [`ExplainView::refresh`] and [`ExplainView::expiry`]: from the material
/// this process holds, else the store's entry for the chosen source.
/// `not_predicted` when nothing holds the material (`nothing_held`), when
/// the store holds some whose key depends on a credential `explain` does not
/// acquire (`depends_on_parent`), or when the presentation cannot be
/// rendered for the prediction (`render_failed`, the held material's expiry
/// still reported).
async fn explain_refresh(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
    steps: &[ExplainStep],
) -> (ExplainRefresh, Option<ExplainExpiry>) {
    let chosen = steps
        .iter()
        .find(|s| s.chosen)
        .and_then(|s| Some((s.index, def.sources.get(s.index)?)));
    let held = match (engine.held_credential(addr), chosen) {
        (Some(a), _) => Some((a.material, a.acquired_at, a.source_index, HeldIn::Process)),
        (None, Some((index, source))) => match cached_hit(engine, rs, addr, def, source).await {
            StoreLookup::Hit(hit) => Some((hit.material, hit.acquired_at, index, HeldIn::Store)),
            StoreLookup::DependsOn { parents } => return (depends_on_parent(&parents), None),
            StoreLookup::Nothing => None,
        },
        (None, None) => None,
    };
    let Some((material, acquired_at, index, from)) = held else {
        return (
            not_predicted(PlanReasonView::NothingHeld, HeldIn::Nothing, None),
            None,
        );
    };
    let plan = def
        .sources
        .get(index)
        .with_context(|| format!("{addr} has no source {}", index + 1))
        .and_then(|source| def.presentation_for(source))
        .and_then(|present| {
            engine
                .predict_refresh(addr, present, &material, acquired_at)
                .context("rendering the presentation to predict its refresh")
        });
    match plan {
        Ok(plan) => explain_prediction(&plan, &material, from),
        Err(err) => (
            not_predicted(PlanReasonView::RenderFailed, from, Some(format!("{err:#}"))),
            explain_expiry(&material),
        ),
    }
}

/// `explain`'s refresh lines: the prediction, or why there is none, then
/// the expiry when the material has one.
fn render_explain_refresh(refresh: &ExplainRefresh, expiry: Option<&ExplainExpiry>) -> String {
    let held = match refresh.from {
        HeldIn::Process => "held in this process",
        HeldIn::Store => "cached in the credential store",
        HeldIn::Nothing => "nothing holds it",
    };
    let mut out = match refresh.mode {
        RefreshModeView::NotPredicted => match refresh.reason {
            Some(PlanReasonView::NothingHeld) => {
                "  refresh: not predicted: nothing holds the material yet (`explain` acquires \
                 nothing; a run or `heph auth login` does)"
                    .to_owned()
            }
            Some(PlanReasonView::DependsOnParent) => format!(
                "  refresh: not predicted: the key depends on {}, which `explain` does not \
                 acquire (the credential store holds material for this credential, but whether \
                 a run would use it is known only by acquiring)",
                refresh.parents.join(", ")
            ),
            _ => format!(
                "  refresh: not predicted: {}",
                refresh
                    .render_error
                    .as_deref()
                    .unwrap_or("the presentation cannot be rendered")
            ),
        },
        RefreshModeView::FileRewrite => {
            let mut s = format!(
                "  refresh: the presented file is rewritten {}s before expiry, at {} (predicted \
                 from the material {held})",
                refresh.lead_secs.unwrap_or_default(),
                refresh.point.as_deref().unwrap_or("?"),
            );
            if refresh.reason == Some(PlanReasonView::ShortLifetime) {
                s.push_str("; short-lived, so rewrites are paced by the 15s floor");
            }
            s
        }
        RefreshModeView::OnDemand => format!(
            "  refresh: on demand: the helper fetches on each call (predicted from the material \
             {held})"
        ),
        RefreshModeView::Snapshot => {
            let why = match (refresh.reason, refresh.no_jwt_exp_why) {
                (Some(PlanReasonView::NoExpiry), Some(jwt)) => {
                    format!("the material has no expiry: its JWT gives no usable `exp` ({jwt})")
                }
                (Some(PlanReasonView::NoExpiry), None) => "the material has no expiry".to_owned(),
                (Some(PlanReasonView::NoQualifyingFile), _) => {
                    "no presented file carries the material, and an environment variable is \
                     never rewritten"
                        .to_owned()
                }
                _ => "nothing is rewritten".to_owned(),
            };
            format!("  refresh: none, a snapshot: {why} (predicted from the material {held})")
        }
    };
    out.push('\n');
    if let Some(e) = expiry {
        let origin = match e.origin {
            ExpiryOriginView::Source => "as the source reported",
            ExpiryOriginView::Ttl => "from the declared ttl",
            ExpiryOriginView::JwtExp => "from its JWT's exp",
        };
        out.push_str(&format!("  expires {} ({origin})\n", e.at));
    }
    out
}

/// One remote cache in [`ExplainView::caches`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ExplainCache {
    /// The cache's name in `.hephconfig`.
    name: String,
    /// Where the cache's credential stands.
    state: CacheState,
    /// On `disabled`: what turned it off, `acquire`, `kind`, `refresh` or
    /// `closure`; absent otherwise. A newer heph may add one.
    #[serde(skip_serializing_if = "Option::is_none")]
    phase: Option<String>,
    /// On `disabled`: why, on one line; absent otherwise. Its wording is not
    /// contract.
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// On `disabled`: the command that signs in again, as argv; empty when
    /// signing in would not help, and on every other state.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    remedy: Vec<String>,
}

/// [`ExplainCache::state`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum CacheState {
    /// Nothing has needed the cache yet: its credential is acquired lazily.
    NotBootstrapped,
    /// Its credential's first fetch is running.
    Fetching,
    /// The cache has material and is used like any other.
    Enabled,
    /// The cache is skipped for the rest of the run.
    Disabled,
}

impl ExplainCache {
    fn of(name: String, state: crate::engine::cache_credential::CacheCredentialState) -> Self {
        use crate::engine::cache_credential::CacheCredentialState as S;
        let (state, disabled) = match state {
            S::NotBootstrapped => (CacheState::NotBootstrapped, None),
            S::Fetching => (CacheState::Fetching, None),
            S::Enabled => (CacheState::Enabled, None),
            S::Disabled {
                phase,
                reason,
                remedy,
            } => (CacheState::Disabled, Some((phase, reason, remedy))),
        };
        let (phase, reason, remedy) = match disabled {
            Some((phase, reason, remedy)) => {
                (Some(phase.as_str().to_owned()), Some(reason), remedy)
            }
            None => (None, None, Vec::new()),
        };
        Self {
            name,
            state,
            phase,
            reason,
            remedy,
        }
    }
}

/// One source in [`ExplainView::sources`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ExplainStep {
    /// Its position in the chain, from 0.
    index: usize,
    /// The source, as `status` names it (`env(TOKEN)`).
    source: String,
    /// Whether it is the one that applies here.
    chosen: bool,
    /// Why it was skipped; absent for the chosen one.
    #[serde(skip_serializing_if = "Option::is_none")]
    skipped: Option<String>,
    /// What to do about the skip.
    hint: String,
    /// The material kind it yields (`aws`, `bearer`, `id_token`, `basic`,
    /// `files`), known from its declaration. Absent when it is known only
    /// once the source acquires (`yields_at_acquire`), or when the fields it
    /// yields fit no single kind (`yields_fields` lists them).
    #[serde(skip_serializing_if = "Option::is_none")]
    yields: Option<String>,
    /// The fields (or, for `files`, the file names) it yields, sorted; empty
    /// when known only at acquire.
    yields_fields: Vec<String>,
    /// Whether what it yields is known only once it acquires (a target or a
    /// passthrough source): the kind check runs then, not at parse.
    yields_at_acquire: bool,
    /// The presenters of the presentation it uses, in call order, each with
    /// the kinds it accepts.
    presenters: Vec<ExplainPresenter>,
    /// Where an `exec` source's program comes from; `None` for every other
    /// kind. Rendered only: the label names the tools already, and a source
    /// without them is shown as running from the host PATH (board E1).
    #[serde(skip)]
    program: Option<ProgramFrom>,
}

/// One presenter in [`ExplainStep::presenters`].
#[derive(Debug, serde::Serialize, output::Shape)]
pub struct ExplainPresenter {
    /// The presenter component, `<plugin>.<local>` (`auth.template`).
    presenter: String,
    /// The material kinds whose fields meet every field it requires.
    accepts: Vec<String>,
    /// Whether it requires no material field, so any kind meets it
    /// (`accepts` is then empty).
    accepts_any: bool,
}

impl ExplainStep {
    /// What the source yields, for the text form.
    fn yields_text(&self) -> String {
        match &self.yields {
            _ if self.yields_at_acquire => "a kind known at acquire".to_string(),
            Some(kind) => kind.clone(),
            None if self.yields_fields.is_empty() => "nothing".to_string(),
            None => format!("{} (no single kind)", self.yields_fields.join(", ")),
        }
    }
}

/// Where an `exec` source finds its program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProgramFrom {
    /// Whatever this host's PATH resolves: no tools, no runner.
    HostPath,
    /// Its runner's environment.
    Runner,
    /// Its tools, staged by the engine.
    Tools,
}

impl ProgramFrom {
    fn of(source: &SourceDecl) -> Option<Self> {
        match &source.kind {
            SourceKind::Exec { tools, .. } if !tools.is_empty() => Some(Self::Tools),
            SourceKind::Exec {
                runner: Some(_), ..
            } => Some(Self::Runner),
            SourceKind::Exec { .. } => Some(Self::HostPath),
            _ => None,
        }
    }
}

async fn explain(
    args: ExplainArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let cwp = get_cwp()?;
    let addr = hmodel::htaddr::parse_addr_with_base(&args.addr, &cwp)?;
    let (engine, shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let label = format!("Explaining {addr}");
    let dashboard = args.dashboard.dashboard;
    run_with_progress_out(
        label,
        sink,
        session,
        global.no_tui,
        &args.out.clone(),
        dashboard,
        shutdown,
        move |ctx| explain_body(engine, addr, args.out, ctx),
    )
    .await
}

async fn explain_body(
    engine: Arc<Engine>,
    addr: Addr,
    json: output::JsonArgs<ExplainView>,
    ctx: AppContext,
) -> anyhow::Result<()> {
    let rs = request_state(&engine, &ctx);
    let spec = Arc::clone(&engine).get_spec(rs.clone(), &addr).await?;
    if spec.driver != DRIVER_NAME {
        anyhow::bail!(
            "{addr} is a `{}` target, not a credential — `heph auth explain` walks a credential's \
             source chain",
            spec.driver
        );
    }
    let def = parse_for_fetch(&spec)?;
    let steps = explain_steps(&engine, &rs, &addr, &def).await?;
    let caches = explain_caches(&engine, &addr);
    let prediction = explain_refresh(&engine, &rs, &addr, &def, &steps).await;

    if json.enabled() {
        // `--json` reports the walk and exits 0 either way: whether a source
        // was chosen is in the document.
        let view = explain_view(&addr, steps, caches, prediction);
        let cancelled = || rs.ctoken().is_cancelled();
        return json.record(&view, &cancelled);
    }
    let mut out = render_explain(&addr, &steps)?;
    out.push_str(&render_explain_refresh(
        &prediction.0,
        prediction.1.as_ref(),
    ));
    for cache in &caches {
        out.push_str(&render_explain_cache(cache));
    }
    tui::paused!(ctx, { std::io::stdout().write_all(out.as_bytes()) })
        .context("writing the explanation")?;
    if !steps.iter().any(|s| s.chosen) {
        anyhow::bail!("no source applies here");
    }
    Ok(())
}

/// The `--json` document: a prediction whose render failed is
/// `not_predicted{render_failed}`, its error logged as a warning since the
/// document does not carry the wording.
fn explain_view(
    addr: &Addr,
    sources: Vec<ExplainStep>,
    caches: Vec<ExplainCache>,
    (refresh, expiry): (ExplainRefresh, Option<ExplainExpiry>),
) -> ExplainView {
    if let Some(err) = &refresh.render_error {
        tracing::warn!(credential = %addr, error = %err, "refresh not predicted");
    }
    ExplainView {
        addr: addr.format(),
        sources,
        caches,
        refresh: Some(refresh),
        expiry,
    }
}

/// The chain walk of `def`, each source with what it yields and what its
/// presenters accept (I14).
async fn explain_steps(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
) -> anyhow::Result<Vec<ExplainStep>> {
    // D7 before any source is probed: a presenter of an unconfigured plugin
    // names the `.hephconfig` entry to add, as `run` does.
    engine.check_presenter_plugins(addr, def)?;
    let walk = engine.walk_chain(rs, addr, def).await?;
    walk.iter()
        .map(|s| {
            let source = def
                .sources
                .get(s.index)
                .with_context(|| format!("{addr} has no source {}", s.index + 1))?;
            let kinds = engine
                .source_kinds(addr, def, source)
                .with_context(|| format!("{addr}: source {} ({})", s.index + 1, s.label))?;
            let (yields_fields, yields_at_acquire) = match &kinds.yields {
                Yield::Fields(f) | Yield::Files(f) => (f.iter().cloned().collect(), false),
                Yield::Deferred => (Vec::new(), true),
            };
            Ok(ExplainStep {
                index: s.index,
                source: s.label.clone(),
                chosen: s.skipped.is_none(),
                skipped: s.skipped.clone(),
                hint: s.hint.clone(),
                yields: kinds.kind,
                yields_fields,
                yields_at_acquire,
                presenters: kinds
                    .presenters
                    .into_iter()
                    .map(|p| ExplainPresenter {
                        presenter: p.component,
                        accepts_any: p.accepts.is_none(),
                        accepts: p.accepts.unwrap_or_default(),
                    })
                    .collect(),
                program: ProgramFrom::of(source),
            })
        })
        .collect()
}

/// [`ExplainView::caches`]: every remote cache that names `addr`, in config
/// order, with where it stands in this process. Reads the cache set only, so
/// it never starts a fetch.
fn explain_caches(engine: &Engine, addr: &Addr) -> Vec<ExplainCache> {
    engine
        .remote_caches()
        .caches_naming(addr)
        .into_iter()
        .map(|(name, state)| ExplainCache::of(name, state))
        .collect()
}

/// `explain`'s line for one remote cache that names the credential.
fn render_explain_cache(cache: &ExplainCache) -> String {
    let state = match (cache.state, &cache.reason) {
        (CacheState::NotBootstrapped, _) => {
            "acquired lazily, at the cache's first remote lookup".to_owned()
        }
        (CacheState::Fetching, _) => "being fetched".to_owned(),
        (CacheState::Enabled, _) => "enabled".to_owned(),
        (CacheState::Disabled, reason) => {
            let mut s = format!("disabled: {}", reason.as_deref().unwrap_or(""));
            if !cache.remedy.is_empty() {
                s.push_str(&format!(" → {}", cache.remedy.join(" ")));
            }
            s
        }
    };
    format!("  remote cache {:?}: {state}\n", cache.name)
}

/// What `explain` prints on stdout.
fn render_explain(addr: &Addr, steps: &[ExplainStep]) -> anyhow::Result<String> {
    use std::fmt::Write as _;

    let mut out = String::new();
    let mut line = |s: std::fmt::Arguments<'_>| {
        out.write_fmt(s)
            .and_then(|()| out.write_char('\n'))
            .context("render the source chain")
    };
    line(format_args!("{addr}"))?;
    for s in steps {
        // E1: an `exec` source without tools runs whatever this host's PATH
        // resolves, and says so.
        let source: std::borrow::Cow<'_, str> = match s.program {
            Some(ProgramFrom::HostPath) => format!("{} from host PATH", s.source).into(),
            _ => s.source.as_str().into(),
        };
        match &s.skipped {
            None => line(format_args!(
                "  {}. {:<24} applies here",
                s.index + 1,
                source
            ))?,
            Some(reason) => {
                line(format_args!(
                    "  {}. {:<24} skipped: {reason}",
                    s.index + 1,
                    source
                ))?;
                line(format_args!("{:28}→ {}", "", s.hint))?;
            }
        }
        // The kind check's two sides (I14), after the lines above so those
        // keep their order.
        line(format_args!("{:28}yields {}", "", s.yields_text()))?;
        for p in &s.presenters {
            let accepts = if p.accepts_any {
                "any kind".to_string()
            } else if p.accepts.is_empty() {
                "no material kind".to_string()
            } else {
                p.accepts.join(", ")
            };
            line(format_args!(
                "{:28}presented by {}, which accepts {accepts}",
                "", p.presenter
            ))?;
        }
    }
    Ok(out)
}

/// `--rechoose` re-asks one credential's choices: a bare one says to name
/// it, rather than clap's "missing argument".
fn rechoose_names_a_credential(args: &LoginArgs) -> anyhow::Result<()> {
    anyhow::ensure!(
        !args.rechoose || args.addr.is_some(),
        "--rechoose makes one credential's choices again: name the credential, as in `heph auth \
         login --rechoose <TARGET_ADDRESS>`"
    );
    Ok(())
}

async fn login(
    args: LoginArgs,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    rechoose_names_a_credential(&args)?;
    let (engine, shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let label = match &args.addr {
        Some(a) => format!("Signing in to {a}"),
        None => "Signing in".to_string(),
    };
    let wanted = match &args.addr {
        Some(raw) => Wanted::One(hmodel::htaddr::parse_addr_with_base(raw, &get_cwp()?)?),
        None => Wanted::All(credential_matcher(None)?),
    };
    let dashboard = args.dashboard.dashboard;
    let job = LoginJob {
        wanted,
        flags: LoginFlags {
            force: args.force,
            rechoose: args.rechoose,
        },
        fail_fast: global.fail_fast,
        out: args.out.clone(),
    };
    run_with_progress_out(
        label,
        sink,
        session,
        global.no_tui,
        &args.out,
        dashboard,
        shutdown,
        move |ctx| login_body(engine, job, ctx, None),
    )
    .await
}

/// `--force` and `--rechoose`.
#[derive(Debug, Clone, Copy, Default)]
struct LoginFlags {
    /// Sign in again, and make every choice again.
    force: bool,
    /// Make every choice again, without signing in again.
    rechoose: bool,
}

/// One `heph auth login`: what it signs in to and how.
struct LoginJob {
    wanted: Wanted,
    flags: LoginFlags,
    fail_fast: bool,
    out: output::JsonArgs<LoginRecord>,
}

/// `heph auth login --json`: one element per sign-in, in the order they ran.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct LoginRecord {
    /// The credential's address.
    addr: String,
    /// The source signed in to, as `heph auth status` names it.
    source: String,
    /// What happened.
    outcome: LoginOutcome,
    /// The sign-in commands run, each an argv; absent when none ran.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    ran: Vec<Vec<String>>,
    /// On `signed_in`, what the source signed in to; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    sign_in: Option<SignInView>,
    /// On `choice_unavailable`, the choice heph could not ask; absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    choice_unavailable: Option<ChoiceUnavailableView>,
}

/// How one sign-in ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum LoginOutcome {
    /// The source's sign-in commands ran.
    Ran,
    /// A source that signs in itself signed in.
    SignedIn,
    /// Re-checked under its lock, the source applies: another sign-in
    /// landed while this one waited.
    Applies,
    /// A choice needed a terminal and there was none; the command exits 1.
    ChoiceUnavailable,
}

/// A choice heph could not ask (no terminal), and how to answer it.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct ChoiceUnavailableView {
    /// The credential being signed in.
    addr: String,
    /// What the choice is about (an account).
    subject: String,
    /// What is chosen (`role`).
    id: String,
    /// The options, as the source offered them.
    options: Vec<String>,
    /// The variable that answers it at `heph auth login`.
    var: String,
    /// The source's own way to make the answer permanent; absent when it
    /// has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    hint: Option<String>,
}

impl From<&ChoiceUnavailable> for ChoiceUnavailableView {
    fn from(c: &ChoiceUnavailable) -> Self {
        Self {
            addr: c.addr.clone(),
            subject: c.subject.clone(),
            id: c.id.clone(),
            options: c.options.clone(),
            var: c.var.clone(),
            hint: c.hint.clone(),
        }
    }
}

/// Choices `heph auth login` could not ask, each already reported: the
/// command exits 1 once every credential was tried.
#[derive(Debug)]
pub struct ChoicesUnavailable(pub Vec<ChoiceUnavailable>);

impl std::fmt::Display for ChoicesUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, c) in self.0.iter().enumerate() {
            if i > 0 {
                writeln!(f)?;
            }
            c.fmt(f)?;
        }
        Ok(())
    }
}

impl std::error::Error for ChoicesUnavailable {}

/// The terminal a source that signs in itself uses, over the TUI: a hold
/// pauses it (`Input` hands the keys and Ctrl-C to the command, `Output`
/// keeps Ctrl-C heph's), a question is read from the terminal, and a
/// notice goes through the sink so it never lands inside a frame.
struct CliTerminal {
    pauser: tui::app::Pauser,
    sink: LogSink,
    tty: bool,
}

impl CliTerminal {
    fn new(ctx: &AppContext) -> Self {
        use std::io::IsTerminal as _;
        Self {
            pauser: ctx.pauser(),
            sink: ctx.sink().clone(),
            tty: std::io::stdin().is_terminal() && std::io::stderr().is_terminal(),
        }
    }
}

/// The longest answer read; a longer line is no option's number or value.
const ANSWER_CAP: usize = 4096;

#[async_trait::async_trait]
impl LoginTerminal for CliTerminal {
    fn is_terminal(&self) -> bool {
        self.tty
    }

    async fn hold(&self, why: Hold) -> Box<dyn Send> {
        let kind = match why {
            Hold::Input => tui::PauseFor::Input,
            Hold::Output => tui::PauseFor::Output,
        };
        Box::new(self.pauser.pause_for(kind).await)
    }

    async fn ask(&self, prompt: ChoicePrompt) -> anyhow::Result<Answer> {
        use tokio::io::AsyncReadExt as _;
        {
            let mut err = std::io::stderr().lock();
            for line in &prompt.lines {
                writeln!(err, "{line}").context("printing the choice")?;
            }
            write!(err, "{}", prompt.question).context("printing the choice")?;
            err.flush().context("printing the choice")?;
        }
        // An async reader of its own, not a blocking read of fd 0: dropped
        // when a cancel ends the question, it leaves no thread parked on the
        // terminal, and the TUI reads the keys again once it resumes.
        let mut reader =
            tui::tty::TtyReader::from_stdin().context("reading the answer from the terminal")?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = reader
                .read(&mut byte)
                .await
                .context("reading the answer from the terminal")?;
            match byte.first() {
                _ if n == 0 && line.is_empty() => return Ok(Answer::Eof),
                _ if n == 0 => break,
                Some(b'\n') => break,
                Some(&b) if line.len() < ANSWER_CAP => line.push(b),
                _ => {}
            }
        }
        Ok(Answer::Line(String::from_utf8_lossy(&line).into_owned()))
    }

    fn notice(&self, line: &str) {
        self.sink.write_diagnostic(&format!("{line}\n"));
    }
}

/// What `login` signs in to.
enum Wanted {
    /// The one credential named on the command line.
    One(Addr),
    /// Every credential under the matcher that has gone stale.
    All(Matcher),
}

/// The body of `heph auth login`. `terminal` is the one a source that signs
/// in itself uses; `None` is this process's ([`CliTerminal`]).
async fn login_body(
    engine: Arc<Engine>,
    job: LoginJob,
    ctx: AppContext,
    terminal: Option<Arc<dyn LoginTerminal>>,
) -> anyhow::Result<()> {
    let LoginJob {
        wanted,
        flags,
        fail_fast,
        out,
    } = job;
    let terminal = terminal.unwrap_or_else(|| Arc::new(CliTerminal::new(&ctx)));
    let rs = request_state(&engine, &ctx);
    let gaps = crate::engine::Gaps::new("//...");
    let creds = match wanted {
        Wanted::One(addr) => {
            let spec = Arc::clone(&engine).get_spec(rs.clone(), &addr).await?;
            if spec.driver != DRIVER_NAME {
                anyhow::bail!("{addr} is a `{}` target, not a credential", spec.driver);
            }
            vec![(addr, parse_for_fetch(&spec)?)]
        }
        Wanted::All(m) => {
            let discovery = crate::engine::Discovery::keep_going_unless(fail_fast, &gaps);
            credentials_matching(&engine, &rs, &m, discovery).await?
        }
    };

    let pauser = ctx.pauser();
    // With the document on stdout, every line for a human goes to stderr
    // instead, a sign-in command's stdout included.
    let json = out.on_stdout();
    let mut list = if out.enabled() {
        Some(out.printer().start_list()?)
    } else {
        None
    };
    let mut ran = 0usize;
    // Sign-ins this invocation already ran, so one that several credentials
    // share runs once. Without `--force` the walk below already mostly sees to
    // that — each credential is probed and acquired *after* the previous one
    // signed in, so seven credentials on one SSO session find it fresh — but
    // `--force` signs in to every chosen source regardless, and one credential
    // can list a command on two stale sources.
    let mut signed_in: std::collections::HashSet<LoginKey> = std::collections::HashSet::new();
    // The states of sources that sign in themselves this invocation signed
    // in to, by (component, state digest): `--force` re-authenticates only
    // the first login of each, so seven accounts behind one session get one
    // device code, and every login still makes its own account's choices.
    let mut states: std::collections::HashSet<(String, String)> = std::collections::HashSet::new();
    // Choices heph could not ask: each is reported, the other credentials
    // are still tried (unless `--fail-fast`), and the command exits 1.
    let mut unavailable: Vec<ChoiceUnavailable> = Vec::new();
    'creds: for (addr, def) in &creds {
        let walk = engine.walk_chain(&rs, addr, def).await?;
        let chosen = walk.iter().position(|s| s.skipped.is_none());
        // Sources the probe found *stale*: the ones it skipped before reaching
        // the chosen one. Running a login for a source that already works would
        // re-open a browser for nothing — and gcloud's two independent logins
        // are exactly why this is per-source rather than per-credential. A
        // source after the chosen one was never probed, so it is not stale.
        let mut due: Vec<usize> = walk
            .iter()
            .take(chosen.unwrap_or(walk.len()))
            .map(|s| s.index)
            .collect();
        // The chosen source's probe only asks whether its tool is *there*, so
        // an expired session behind a tool that is installed reads as fine. If
        // it has a sign-in to offer, find out the way a build would — by
        // acquiring, and judging the material as a run does — and sign in
        // when that fails or hands back material no run would be handed (a
        // CLI serving its cached token, expired, exits 0). `--force` signs in
        // regardless, and forgets what the old session minted so the next
        // build does not keep serving it. `--rechoose` makes a source that
        // signs in itself choose again, which needs its login.
        if let Some(step) = chosen.and_then(|i| walk.get(i))
            && let Some(src) = def.sources.get(step.index)
            && engine.has_sign_in(src)
        {
            if flags.force {
                engine.forget_credential(addr)?;
                due.push(step.index);
            } else if flags.rechoose && signs_in_itself(&engine, src)? {
                due.push(step.index);
            } else {
                let fails = match engine.acquire_credential_usable(&rs, addr, def).await {
                    Ok(Ok(_)) => None,
                    Ok(Err(lapsed)) => Some(lapsed.to_string()),
                    Err(e) => Some(format!("{e:#}")),
                };
                if let Some(why) = fails {
                    say(
                        &ctx,
                        json,
                        &format!("{addr}: {} does not work here: {why}", step.label),
                    )
                    .await?;
                    due.push(step.index);
                }
            }
        }
        if flags.rechoose {
            let mut chooses = false;
            for src in due.iter().filter_map(|&i| def.sources.get(i)) {
                chooses |= signs_in_itself(&engine, src)?;
            }
            if !chooses {
                say(
                    &ctx,
                    json,
                    &format!(
                        "{addr}: --rechoose changes nothing here: no source of it signs in \
                         itself, so none makes choices (a sign-in command chooses on its own)"
                    ),
                )
                .await?;
            }
        }
        for (index, src) in due
            .iter()
            .filter_map(|&i| def.sources.get(i).map(|src| (i, src)))
        {
            // A source that signs in itself: the engine drives its login,
            // under its state's lock, with this process's terminal.
            if let Some(sign_in) = engine.source_sign_in(src)? {
                let first = states.insert((
                    src.component().unwrap_or_default().to_owned(),
                    sign_in.state.digest().to_owned(),
                ));
                let req = LoginRequest {
                    reauth: flags.force && first,
                    rechoose: flags.force || flags.rechoose,
                };
                let mut record = LoginRecord {
                    addr: addr.format(),
                    source: src.label(),
                    outcome: LoginOutcome::Applies,
                    ran: Vec::new(),
                    sign_in: None,
                    choice_unavailable: None,
                };
                match engine
                    .run_source_login(&rs, addr, def, index, req, terminal.as_ref())
                    .await
                {
                    Ok(SourceLogin::SignedIn { report, state_dir }) => {
                        let view = SignInView::new(&report, &state_dir);
                        if !json {
                            say(
                                &ctx,
                                json,
                                &format!("{addr}: {}", view.render(&addr.format())),
                            )
                            .await?;
                        }
                        record.outcome = LoginOutcome::SignedIn;
                        record.sign_in = Some(view);
                    }
                    Ok(SourceLogin::Applies) => {
                        say(
                            &ctx,
                            json,
                            &format!(
                                "{addr}: {} applies now: another sign-in landed while this one \
                                 waited",
                                src.label()
                            ),
                        )
                        .await?;
                    }
                    Err(e) => {
                        let Some(HostRefusal::ChoiceUnavailable(c)) =
                            hcore::hmemoizer::find::<HostRefusal>(&e)
                        else {
                            return Err(e);
                        };
                        record.outcome = LoginOutcome::ChoiceUnavailable;
                        record.choice_unavailable = Some(c.into());
                        push_login_record(&mut list, &record)?;
                        unavailable.push(c.clone());
                        if fail_fast {
                            break 'creds;
                        }
                        continue;
                    }
                }
                push_login_record(&mut list, &record)?;
                ran += 1;
                continue;
            }
            let mut ran_here = Vec::new();
            for argv in source_login(src) {
                if argv.is_empty() {
                    continue;
                }
                if !signed_in.insert(LoginKey::new(addr, src, argv)?) {
                    say(
                        &ctx,
                        json,
                        &format!(
                            "{addr}: `{}` already ran above (the same sign-in: same command, \
                             runner and source env)",
                            argv.join(" ")
                        ),
                    )
                    .await?;
                    continue;
                }
                // The vendor command gets the terminal for as long as it runs:
                // the TUI steps aside — cooked mode, and its key reader torn
                // down so it cannot eat the keystrokes a device-code prompt
                // reads — and comes back when the command exits. `Input`, not
                // `Output`: the user is typing at the vendor CLI, so their Ctrl-C
                // is for it; it dies of the SIGINT and the failure below ends the
                // command. A no-op on the line backend.
                let status = {
                    let _terminal = pauser.pause_for(tui::PauseFor::Input).await;
                    let line = format!("{addr}: {}", argv.join(" "));
                    if json {
                        writeln!(std::io::stderr(), "{line}")
                    } else {
                        writeln!(std::io::stdout(), "{line}")
                    }
                    .context("writing the sign-in command")?;
                    // Through the engine's exec-runner seam, so a source whose
                    // tool lives in a devenv shell signs in *there* — the same
                    // place its probe looked. Stdio is inherited: a browser flow
                    // needs the terminal when there is one, and an agent needs
                    // to see the URL and code on its own output when there is
                    // not. Under `--json` the command's stdout goes to stderr,
                    // so stdout stays the document.
                    engine.run_login_with(&rs, addr, src, argv, json).await?
                };
                if !status.success() {
                    anyhow::bail!("{addr}: `{}` exited with {status}", argv.join(" "));
                }
                ran += 1;
                ran_here.push(argv.clone());
            }
            if !ran_here.is_empty() {
                push_login_record(
                    &mut list,
                    &LoginRecord {
                        addr: addr.format(),
                        source: src.label(),
                        outcome: LoginOutcome::Ran,
                        ran: ran_here,
                        sign_in: None,
                        choice_unavailable: None,
                    },
                )?;
            }
        }
    }
    if ran == 0 && unavailable.is_empty() && gaps.is_empty() {
        say(
            &ctx,
            json,
            "nothing to sign in to — every declared credential already applies here",
        )
        .await?;
    }
    // Closed only when every credential was tried (D10): a walk with gaps,
    // or a `--fail-fast` stop, leaves it open.
    if let Some(list) = list
        && gaps.is_empty()
        && !(fail_fast && !unavailable.is_empty())
    {
        let cancelled = || rs.ctoken().is_cancelled();
        list.finish(&cancelled)?;
    }
    crate::commands::errors::require_complete_selection(&gaps)?;
    if !unavailable.is_empty() {
        return Err(ChoicesUnavailable(unavailable).into());
    }
    Ok(())
}

/// Whether `src` signs in itself (and so may make choices).
fn signs_in_itself(engine: &Engine, src: &SourceDecl) -> anyhow::Result<bool> {
    Ok(engine.sign_in_decl(src)?.is_some())
}

/// Add `record` to `login --json`'s list, when there is one. A reader that
/// left stops nothing: the sign-ins still run, and later pushes are no-ops.
fn push_login_record<W: std::io::Write>(
    list: &mut Option<output::ListWriter<'_, LoginRecord, W>>,
    record: &LoginRecord,
) -> anyhow::Result<()> {
    if let Some(list) = list {
        match list.push(record)? {
            output::Flow::Continue | output::Flow::Stop => {}
        }
    }
    Ok(())
}

/// A line for whoever runs `login`: stdout, with the TUI out of the way; under
/// `--json`, stdout is the document, so stderr through the sink.
async fn say(ctx: &AppContext, json: bool, line: &str) -> anyhow::Result<()> {
    if json {
        ctx.sink().write_diagnostic(&format!("{line}\n"));
        return Ok(());
    }
    tui::paused!(ctx, { writeln!(std::io::stdout(), "{line}") })
        .context("writing the sign-in notice")
}

/// What makes two sign-ins the same one: the command, where it runs, and the
/// variables its source sets — the same argv under another `runner`, or
/// reading another `AWS_CONFIG_FILE`, signs in to something else.
#[derive(Debug, PartialEq, Eq, Hash)]
struct LoginKey {
    argv: Vec<String>,
    /// The runner's address, resolved: `:runner` in two packages is two.
    runner: Option<Addr>,
    env: Vec<(String, String)>,
    /// The tools argv[0] is looked up in, resolved: `:aws` in two packages is
    /// two programs, so two sign-ins.
    tools: Vec<String>,
}

impl LoginKey {
    fn new(addr: &Addr, src: &SourceDecl, argv: &[String]) -> anyhow::Result<Self> {
        let (runner, env, tools) = match &src.kind {
            SourceKind::Exec {
                runner, env, tools, ..
            } => (
                runner
                    .as_deref()
                    .map(|r| {
                        hmodel::htaddr::parse_addr_with_base(r, &addr.package)
                            .with_context(|| format!("{addr}: runner {r:?}"))
                    })
                    .transpose()?,
                env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                tools
                    .iter()
                    .map(|t| {
                        hplugin::driver::TargetAddr::parse(t, &addr.package)
                            .map(|ta| ta.to_string())
                            .with_context(|| format!("{addr}: tool {t:?}"))
                    })
                    .collect::<anyhow::Result<_>>()?,
            ),
            _ => (None, Vec::new(), Vec::new()),
        };
        Ok(Self {
            argv: argv.to_vec(),
            runner,
            env,
            tools,
        })
    }
}

/// `heph auth logout --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct LogoutRecord {
    /// The credential store's directory, now empty.
    #[serde(serialize_with = "output::ser::path")]
    cleared: std::path::PathBuf,
    /// The root of the sign-in states, now empty: per user, so the sign-out
    /// covers every checkout. Present even when nothing was there.
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
}

async fn logout(
    args: &LogoutArgs,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    let (engine, _shutdown) = bootstrap::new_lenient_engine(global, session)?;
    let (record, removed) = sign_out(&engine).await?;
    if args.out.enabled() {
        return args.out.record(&record, &output::never_cancelled);
    }
    let mut out = format!(
        "cleared {}\nsigned out of {removed} sign-in state(s) under {}",
        record.cleared.display(),
        record.state.display()
    );
    if removed > 0 {
        out.push_str(": they are per user, so this signs you out in every checkout");
    }
    writeln!(std::io::stdout(), "{out}").context("printing the cleared store")
}

/// Clear the material store, then sign out of every source that signs in
/// itself, each state under its lock (a login in progress finishes first,
/// and this says so on stderr). Returns the record and how many states
/// were removed.
async fn sign_out(engine: &Arc<Engine>) -> anyhow::Result<(LogoutRecord, usize)> {
    // Both tiers. The process one is empty in a fresh `heph auth logout`, but
    // clearing only the disk would make this command mean something different
    // depending on who called it.
    engine.forget_credentials();
    let store = crate::engine::CredentialStore::new(&engine.home);
    store.clear()?;
    let rs = engine.new_state();
    let states = engine
        .logout_sign_in_states(&rs, |digest| {
            // Best-effort, as any diagnostic: the wait goes on regardless.
            drop(writeln!(
                std::io::stderr(),
                "waiting for a sign-in in progress to finish (state {digest})"
            ));
        })
        .await?;
    Ok((
        LogoutRecord {
            cleared: store.root().to_path_buf(),
            state: states.root,
        },
        states.removed,
    ))
}

/// The selection `credentials_matching` walks: the workspace, or `matcher`.
fn credential_matcher(matcher: Option<&str>) -> anyhow::Result<Matcher> {
    let cwp = get_cwp()?;
    // Through the expression slot, not the positional one: the single-positional
    // form takes an *address*, and the selection here is a package matcher.
    crate::commands::utils::resolve_matcher(
        &Some(matcher.unwrap_or("//...").to_string()),
        &None,
        &None,
        &cwp,
        true,
    )
}

/// Every `credential` target under `m`.
///
/// Selects with `driver(auth.credential)`, so a provider that lists each target's
/// driver (go, buildfile) decides every other target from its listing without
/// resolving it — no `go list` anywhere. Only a candidate whose driver is
/// unknown is resolved to decide.
///
/// Unless `--fail-fast`, keeps going past a candidate that cannot be resolved:
/// a broken package elsewhere in the workspace must not hide the credentials
/// that do resolve. The caller reports the skips once it has shown what it
/// found.
async fn credentials_matching(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    m: &Matcher,
    discovery: crate::engine::Discovery,
) -> anyhow::Result<Vec<(Addr, CredentialDef)>> {
    use futures::TryStreamExt as _;
    let m = Matcher::And(vec![m.clone(), Matcher::Driver(DRIVER_NAME.to_string())]);
    // `query_spec`, not `query` + `get_spec`: a listed candidate may not resolve
    // standalone (go's per-platform variants), and that is not a broken target.
    let stream = Arc::clone(engine).query_spec(rs.clone(), &m, discovery);
    tokio::pin!(stream);
    let mut out = Vec::new();
    while let Some(spec) = stream.try_next().await? {
        // Defensive: a listed Yes is confirmed to exist, not to be a credential.
        if spec.driver != DRIVER_NAME {
            continue;
        }
        let addr = spec.addr.clone();
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        out.push((addr, def));
    }
    out.sort_by_key(|a| a.0.format());
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::progress_app::run_with_progress;
    use crate::engine::Config;
    use crate::engine::provider::{
        ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
        ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse, Provider,
    };
    use futures::future::BoxFuture;
    use hbuiltins::pluginstatictarget;
    use hcore::hasync::Cancellable;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;

    /// Lists `//auth:phantom` and can `get` nothing — the shape of go's
    /// per-platform variants, which `list` advertises and `get` declines.
    struct PhantomLister;

    impl Provider for PhantomLister {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "phantom".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            let addr = Addr::new(
                req.package.clone(),
                "phantom".to_string(),
                Default::default(),
            );
            Box::pin(async move {
                let items = vec![Ok(ListResponse::addr_only(addr))];
                Ok(Box::new(items.into_iter()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    /// `heph auth login` walks the whole workspace for credentials, so one
    /// listed-but-unresolvable candidate anywhere used to fail it with
    /// `target not found`.
    #[tokio::test]
    async fn an_unresolvable_candidate_does_not_fail_the_credential_walk() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        let s = |v: &str| Value::String(v.to_string());
        let credential = pluginstatictarget::Target {
            addr: "//auth:token".to_string(),
            driver: DRIVER_NAME.to_string(),
            raw_config: [
                (
                    "sources".to_string(),
                    Value::List(vec![Value::Map(
                        [
                            ("kind".to_string(), s("env")),
                            ("names".to_string(), Value::List(vec![s("MY_TOKEN")])),
                        ]
                        .into(),
                    )]),
                ),
                (
                    "present".to_string(),
                    Value::Map(
                        [(
                            "env".to_string(),
                            Value::Map([("MY_TOKEN".to_string(), s("${my_token}"))].into()),
                        )]
                        .into(),
                    ),
                ),
            ]
            .into(),
            ..Default::default()
        };
        let provider = pluginstatictarget::Provider::new(vec![credential])?;
        engine.register_provider(move |_| Box::new(provider))?;
        engine.register_provider(|_| Box::new(PhantomLister))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let gaps = crate::engine::Gaps::new("//...");
        let creds = credentials_matching(
            &engine,
            &rs,
            &Matcher::PackagePrefix(PkgBuf::from("")),
            crate::engine::Discovery::KeepGoing(Arc::clone(&gaps)),
        )
        .await?;

        let addrs: Vec<String> = creds.iter().map(|(a, _)| a.format()).collect();
        assert_eq!(addrs, vec!["//auth:token".to_string()]);
        assert!(
            gaps.is_empty(),
            "a candidate that was never there is not an incomplete selection"
        );
        Ok(())
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn env_source(name: &str) -> Value {
        Value::Map(
            [
                ("kind".to_string(), s("env")),
                ("names".to_string(), Value::List(vec![s(name)])),
            ]
            .into(),
        )
    }

    /// An `exec` source whose tool is nowhere on PATH, so the probe finds it
    /// stale and `login` runs `login_argv`.
    fn stale_exec_source(login_argv: &str) -> Value {
        Value::Map(
            [
                ("kind".to_string(), s("exec")),
                (
                    "run".to_string(),
                    Value::List(vec![s("heph-auth-test-no-such-tool")]),
                ),
                ("login".to_string(), Value::List(vec![s(login_argv)])),
            ]
            .into(),
        )
    }

    /// An engine whose only target is `//auth:token`, a credential with
    /// `sources`.
    fn credential_engine(
        root: &std::path::Path,
        sources: Vec<Value>,
    ) -> anyhow::Result<Arc<Engine>> {
        credentials_engine(root, vec![("//auth:token", sources)])
    }

    /// An engine whose targets are the credentials given, each `(addr, sources)`.
    fn credentials_engine(
        root: &std::path::Path,
        credentials: Vec<(&str, Vec<Value>)>,
    ) -> anyhow::Result<Arc<Engine>> {
        let present = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        presenting_engine(root, credentials, &present)
    }

    /// [`credentials_engine`], each credential presented through `present`.
    fn presenting_engine(
        root: &std::path::Path,
        credentials: Vec<(&str, Vec<Value>)>,
        present: &Value,
    ) -> anyhow::Result<Arc<Engine>> {
        presenting_engine_with(root, credentials, present, None)
    }

    /// [`presenting_engine`], each credential declaring `ttl` when given.
    fn presenting_engine_with(
        root: &std::path::Path,
        credentials: Vec<(&str, Vec<Value>)>,
        present: &Value,
        ttl: Option<&str>,
    ) -> anyhow::Result<Arc<Engine>> {
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root)
        })?;
        let targets = credentials
            .into_iter()
            .map(|(addr, sources)| pluginstatictarget::Target {
                addr: addr.to_string(),
                driver: DRIVER_NAME.to_string(),
                raw_config: [
                    ("sources".to_string(), Value::List(sources)),
                    ("present".to_string(), present.clone()),
                ]
                .into_iter()
                .chain(ttl.map(|ttl| ("ttl".to_string(), s(ttl))))
                .collect(),
                ..Default::default()
            })
            .collect();
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok(Arc::new(engine))
    }

    fn token() -> Addr {
        hmodel::htaddr::parse_addr("//auth:token").expect("addr")
    }

    /// The status body under the line backend an agent gets — the path the
    /// command takes with no tty.
    async fn run_status(engine: Arc<Engine>, json: bool) -> anyhow::Result<()> {
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let args = StatusArgs {
            matcher: None,
            dashboard: DashboardArgs::default(),
            out: json_args(json),
        };
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            status_body(
                engine,
                args,
                Matcher::PackagePrefix(PkgBuf::from("")),
                false,
                ctx,
            )
        })
        .await
    }

    /// Moving `status` under the progress app must not move its exit: zero when
    /// every row is ok, non-zero — with the count — when one is not, `--json`
    /// or not.
    #[tokio::test]
    async fn status_exits_non_zero_unless_every_row_is_ok() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        // PATH is set wherever a test runs.
        let ok = credential_engine(root.path(), vec![env_source("PATH")])?;
        run_status(Arc::clone(&ok), false).await?;
        run_status(ok, true).await?;

        let root = tempfile::tempdir()?;
        let unset = || env_source("HEPH_AUTH_TEST_CERTAINLY_UNSET_TOKEN");
        for json in [false, true] {
            let missing = credential_engine(root.path(), vec![unset()])?;
            let err = run_status(missing, json)
                .await
                .expect_err("an unavailable credential fails the preflight");
            assert!(
                err.to_string().contains("1 of 1 credentials"),
                "json={json}: {err:#}"
            );
        }
        Ok(())
    }

    async fn run_explain(engine: Arc<Engine>, json: bool) -> anyhow::Result<()> {
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            explain_body(engine, token(), json_args(json), ctx)
        })
        .await
    }

    /// `explain` fails when nothing applies — except under `--json`, where
    /// whether a source was chosen is in the document.
    #[tokio::test]
    async fn explain_fails_when_no_source_applies_unless_json() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let ok = credential_engine(root.path(), vec![env_source("PATH")])?;
        run_explain(ok, false).await?;

        let root = tempfile::tempdir()?;
        let unset = || env_source("HEPH_AUTH_TEST_CERTAINLY_UNSET_TOKEN");
        let err = run_explain(credential_engine(root.path(), vec![unset()])?, false)
            .await
            .expect_err("nothing applies");
        assert!(err.to_string().contains("no source applies"), "{err:#}");
        run_explain(credential_engine(root.path(), vec![unset()])?, true).await?;
        Ok(())
    }

    /// D7 on `explain`, which reads the presenters without resolving a
    /// consumer: a presentation through an unconfigured plugin's presenter
    /// (docker's is `oci`'s) names the `.hephconfig` entry to add, as `run`
    /// does, never the registry's bare "no registered plugin provides". The
    /// source applies, so only the missing plugin can fail it.
    #[tokio::test]
    async fn explain_names_the_plugin_a_presentation_needs() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let engine = presenting_engine(
            root.path(),
            vec![("//auth:token", vec![env_source("PATH")])],
            &docker_helper(),
        )?;
        for json in [false, true] {
            let err = run_explain(Arc::clone(&engine), json)
                .await
                .expect_err("oci is not configured");
            let missing = hcore::hmemoizer::find::<PresenterPluginMissing>(&err)
                .unwrap_or_else(|| panic!("a typed PresenterPluginMissing: {err:#}"));
            assert_eq!(missing.component, "oci.docker");
            assert_eq!(missing.plugin, "oci");
            let msg = format!("{err:#}");
            assert!(msg.contains("`plugins:` in `.hephconfig`"), "{msg}");
            assert!(!msg.contains("no registered plugin provides"), "{msg}");
        }
        Ok(())
    }

    /// A docker helper presentation: `oci`'s presenter, which the test
    /// engine does not configure.
    fn docker_helper() -> Value {
        Value::Map(
            [(
                "helper".to_string(),
                Value::Map(
                    [
                        ("presenter".to_string(), s("oci.docker")),
                        ("registries".to_string(), Value::List(vec![s("ghcr.io")])),
                    ]
                    .into(),
                ),
            )]
            .into(),
        )
    }

    /// D7 on `status`, which probes the chain but never presents: a
    /// credential whose presenter's plugin is not configured is
    /// `unavailable` (no sign-in repairs it), naming the plugin as data, as
    /// `run`, `explain` and `login` refuse it. Its source applies, so before
    /// the check it read `ok`.
    #[tokio::test]
    async fn status_names_the_plugin_a_presentation_needs() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let engine = presenting_engine(
            root.path(),
            vec![("//auth:token", vec![env_source("PATH")])],
            &docker_helper(),
        )?;
        let rs = engine.new_state();
        let creds = credentials_matching(
            &engine,
            &rs,
            &Matcher::PackagePrefix(PkgBuf::from("")),
            crate::engine::Discovery::KeepGoing(crate::engine::Gaps::new("//...")),
        )
        .await?;
        let [(addr, def)] = creds.as_slice() else {
            panic!("one credential, got {}", creds.len());
        };
        let row = row_for(&engine, &rs, addr, def).await;
        assert_eq!(row.state, State::Unavailable);
        assert_eq!(row.needs_plugin.as_deref(), Some("oci"));
        assert_eq!(row.source, "env(PATH)");
        assert!(row.login.is_empty(), "no sign-in repairs a missing plugin");

        let v = serde_json::to_value(&row)?;
        assert_eq!(v["state"], "unavailable");
        assert_eq!(v["needs_plugin"], "oci");
        let table = render_status(std::slice::from_ref(&row), true)?;
        assert!(
            table.contains("add the `oci` plugin to `plugins:` in `.hephconfig`"),
            "{table}"
        );

        for json in [false, true] {
            let err = run_status(Arc::clone(&engine), json)
                .await
                .expect_err("a credential whose presenter is missing is not ok");
            assert!(
                err.to_string().contains("1 of 1 credentials"),
                "json={json}: {err:#}"
            );
        }
        Ok(())
    }

    /// `explain` shows the kind check's two sides (I14), in the text and in
    /// `--json`: what each source yields (known at parse, or only at acquire)
    /// and what each presenter of its presentation accepts. The fields it had
    /// before stay as they were.
    #[tokio::test]
    async fn explain_shows_yielded_and_accepted_kinds() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let passthrough = Value::Map(
            [
                ("kind".to_string(), s("passthrough")),
                (
                    "paths".to_string(),
                    Value::Map(
                        [("token".to_string(), s("/heph-auth-test/certainly/not/here"))].into(),
                    ),
                ),
            ]
            .into(),
        );
        let engine = credential_engine(root.path(), vec![env_source("TOKEN"), passthrough])?;
        let rs = engine.new_state();
        let addr = token();
        let spec = Arc::clone(&engine).get_spec(rs.clone(), &addr).await?;
        let def = parse_for_fetch(&spec)?;
        let steps = explain_steps(&engine, &rs, &addr, &def).await?;

        let text = render_explain(&addr, &steps)?;
        assert!(text.contains("yields bearer\n"), "{text}");
        assert!(text.contains("yields a kind known at acquire\n"), "{text}");
        assert!(
            text.contains("presented by auth.template, which accepts bearer\n"),
            "{text}"
        );
        // A skipped source's hint is still the line right after it.
        let lines: Vec<&str> = text.lines().collect();
        let skipped = lines
            .iter()
            .position(|l| l.contains("skipped:"))
            .expect("the passthrough is skipped");
        assert!(
            lines
                .get(skipped + 1)
                .is_some_and(|l| l.trim_start().starts_with("→ ")),
            "{text}"
        );

        let json = serde_json::to_value(ExplainView {
            addr: addr.format(),
            sources: steps,
            caches: Vec::new(),
            refresh: None,
            expiry: None,
        })?;
        let template = serde_json::json!([{
            "presenter": "auth.template",
            "accepts": ["bearer"],
            "accepts_any": false,
        }]);
        let env = &json["sources"][0];
        assert_eq!(env["source"], "env(TOKEN)", "{json:#}");
        assert_eq!(env["index"], 0);
        assert!(env["hint"].is_string(), "{json:#}");
        assert_eq!(env["yields"], "bearer", "{json:#}");
        assert_eq!(env["yields_fields"], serde_json::json!(["token"]));
        assert_eq!(env["yields_at_acquire"], false);
        assert_eq!(env["presenters"], template, "{json:#}");
        let pass = &json["sources"][1];
        assert_eq!(pass["chosen"], false, "{json:#}");
        assert!(pass.get("yields").is_none(), "{json:#}");
        assert_eq!(pass["yields_fields"], serde_json::json!([]));
        assert_eq!(pass["yields_at_acquire"], true);
        assert_eq!(pass["presenters"], template, "{json:#}");
        Ok(())
    }

    async fn run_login(engine: Arc<Engine>) -> anyhow::Result<()> {
        run_login_with(engine, false).await
    }

    async fn run_login_with(engine: Arc<Engine>, force: bool) -> anyhow::Result<()> {
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            login_body(
                engine,
                login_job(
                    Wanted::One(token()),
                    LoginFlags {
                        force,
                        rechoose: false,
                    },
                    false,
                ),
                ctx,
                None,
            )
        })
        .await
    }

    /// A login job with no output flags unless `json`.
    fn login_job(wanted: Wanted, flags: LoginFlags, json: bool) -> LoginJob {
        LoginJob {
            wanted,
            flags,
            fail_fast: false,
            out: json_args(json),
        }
    }

    /// The output flags as `--json` gives them, or as none does.
    fn json_args<R: output::Record + 'static>(json: bool) -> output::JsonArgs<R> {
        if json {
            output::JsonArgs::try_parse_from(["--json"]).expect("--json parses")
        } else {
            output::JsonArgs::default()
        }
    }

    /// A bare `--rechoose` parses, and says to name the credential.
    #[test]
    fn bare_rechoose_says_to_name_the_credential() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            login: LoginArgs,
        }
        let parse = |argv: &[&str]| {
            <Cli as clap::Parser>::try_parse_from(argv)
                .expect("parses")
                .login
        };
        let e = rechoose_names_a_credential(&parse(&["login", "--rechoose"]))
            .expect_err("no credential named");
        assert!(format!("{e:#}").contains("name the credential"), "{e:#}");
        rechoose_names_a_credential(&parse(&["login", "--rechoose", "//auth:a"]))
            .expect("a credential named");
    }

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        let mut aws = row("//auth:aws", State::NeedsSignIn, "exec(aws)");
        aws.expires_at = Some("2026-09-08T15:41:00+00:00".to_string());
        aws.login = vec![vec!["aws".to_string()]];
        output::check_keys(&aws)?;
        output::check_keys(&ExplainView {
            addr: "//auth:token".to_string(),
            sources: vec![ExplainStep {
                index: 0,
                source: "env(TOKEN)".to_string(),
                chosen: false,
                skipped: Some("TOKEN unset".to_string()),
                hint: "set TOKEN".to_string(),
                yields: Some("bearer".to_string()),
                yields_fields: vec!["token".to_string()],
                yields_at_acquire: false,
                presenters: vec![ExplainPresenter {
                    presenter: "auth.template".to_string(),
                    accepts: vec!["bearer".to_string()],
                    accepts_any: false,
                }],
                program: None,
            }],
            caches: vec![ExplainCache::of(
                "shared".into(),
                crate::engine::cache_credential::CacheCredentialState::Disabled {
                    phase: crate::engine::cache_credential::CacheDisablePhase::Acquire,
                    reason: "could not be acquired (x)".into(),
                    remedy: vec!["heph".into()],
                },
            )],
            refresh: Some(ExplainRefresh {
                mode: RefreshModeView::Snapshot,
                reason: Some(PlanReasonView::NoExpiry),
                parents: vec!["//auth:parent".to_owned()],
                no_jwt_exp: Some(NoJwtExpView::NotAJwt),
                no_jwt_exp_why: None,
                lead_secs: Some(360),
                point: Some("2026-09-08T15:35:00+00:00".into()),
                from: HeldIn::Process,
                render_error: None,
            }),
            expiry: Some(ExplainExpiry {
                at: "2026-09-08T15:41:00+00:00".into(),
                origin: ExpiryOriginView::JwtExp,
            }),
        })?;
        output::check_keys(&LogoutRecord {
            cleared: "/home/.heph/auth".into(),
            state: "/home/.heph/auth-state".into(),
        })?;
        output::check_keys(&LoginRecord {
            addr: "//auth:aws".into(),
            source: "fake.account".into(),
            outcome: LoginOutcome::ChoiceUnavailable,
            ran: vec![vec!["aws".into()]],
            sign_in: Some(SignInView {
                subject: "account 1".into(),
                selections: vec![SelectionView {
                    id: "role".into(),
                    value: "dev".into(),
                    from: ChoiceFromView::Prompt,
                }],
                session_expires: Some("2026-09-08T15:41:00+00:00".into()),
                refreshable: true,
                state: "/home/.heph/auth-state/0".into(),
            }),
            choice_unavailable: Some(ChoiceUnavailableView {
                addr: "//auth:aws".into(),
                subject: "account 1".into(),
                id: "role".into(),
                options: vec!["dev".into()],
                var: "HEPH_FAKE_ROLE_1".into(),
                hint: Some("set `role`".into()),
            }),
        })
    }

    /// An `exec` source whose tool *is* on PATH, so the probe chooses it, and
    /// whose sign-in leaves `marker` behind as proof it ran.
    fn installed_exec_source(run: &str, marker: &std::path::Path) -> Value {
        Value::Map(
            [
                ("kind".to_string(), s("exec")),
                (
                    "run".to_string(),
                    Value::List(vec![s("sh"), s("-c"), s(run)]),
                ),
                (
                    "fields".to_string(),
                    Value::Map([("token".to_string(), s("t"))].into()),
                ),
                (
                    "login".to_string(),
                    Value::List(vec![
                        s("sh"),
                        s("-c"),
                        s(&format!("touch '{}'", marker.display())),
                    ]),
                ),
            ]
            .into(),
        )
    }

    /// The reported bug: the probe only checks that the tool is installed, so
    /// an expired session behind it read as "nothing to sign in to". `login`
    /// now acquires from the chosen source and signs in when that fails.
    #[tokio::test]
    async fn login_signs_in_when_the_chosen_source_fails_to_acquire() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let expired = installed_exec_source("echo 'session expired' >&2; exit 1", &marker);
        run_login(credential_engine(root.path(), vec![expired])?).await?;
        assert!(marker.exists(), "the chosen source's sign-in ran");
        Ok(())
    }

    /// The other half of that bug: a source can exit 0 and hand back material
    /// that has already expired (seen from gcloud's `config-helper`, cause
    /// unknown). A run fails on that material (`CredentialLapsed`), so login must
    /// count it as "does not work here" and sign in, and the material the
    /// source hands back after the sign-in is what is served next, not the
    /// expired one.
    #[tokio::test]
    async fn login_signs_in_when_the_chosen_source_hands_back_expired_material()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        // `"1"` is a unix timestamp in 1970; after the sign-in, one in 2100.
        let run = format!(
            r#"if [ -e '{m}' ]; then e=4102444800; else e=1; fi; printf '{{"t":"tok","e":"%s"}}' "$e""#,
            m = marker.display()
        );
        let mut src = match installed_exec_source(&run, &marker) {
            Value::Map(m) => m,
            other => panic!("a source is a map, got {other:?}"),
        };
        src.insert("expires".to_string(), s("e"));
        let engine = credential_engine(root.path(), vec![Value::Map(src)])?;
        run_login(Arc::clone(&engine)).await?;
        assert!(marker.exists(), "the chosen source's sign-in ran");

        let acquired = engine
            .acquire_credential(
                &engine.new_state(),
                &token(),
                &crate::engine::credential::Chain::root(),
            )
            .await?;
        assert_eq!(
            acquired.material.expires_at,
            Some(4_102_444_800),
            "after the sign-in, the source's fresh material is served"
        );
        Ok(())
    }

    /// A chosen source that acquires is left alone — unless `--force`, which
    /// signs in regardless.
    #[tokio::test]
    async fn login_leaves_a_working_source_alone_unless_forced() -> anyhow::Result<()> {
        let working = r#"echo '{"t":"tok"}'"#;

        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let src = installed_exec_source(working, &marker);
        run_login(credential_engine(root.path(), vec![src])?).await?;
        assert!(!marker.exists(), "a working session needs no sign-in");

        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let src = installed_exec_source(working, &marker);
        run_login_with(credential_engine(root.path(), vec![src])?, true).await?;
        assert!(marker.exists(), "--force signs in anyway");
        Ok(())
    }

    /// A source after the chosen one was never probed, so it is not stale and
    /// its sign-in does not run.
    #[tokio::test]
    async fn login_skips_sources_the_walk_never_reached() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let unreached = installed_exec_source("exit 1", &marker);
        run_login(credential_engine(
            root.path(),
            vec![env_source("PATH"), unreached],
        )?)
        .await?;
        assert!(!marker.exists(), "an unreached source is not signed in to");
        Ok(())
    }

    /// An `exec` source with `run` and a sign-in that appends a line to
    /// `marker`, so a test can count how often it ran.
    fn counting_exec_source(run: &str, marker: &std::path::Path) -> Value {
        let mut m = match installed_exec_source(run, marker) {
            Value::Map(m) => m,
            other => panic!("a source is a map, got {other:?}"),
        };
        m.insert(
            "login".to_string(),
            Value::List(vec![
                s("sh"),
                s("-c"),
                s(&format!("echo x >> '{}'", marker.display())),
            ]),
        );
        Value::Map(m)
    }

    fn lines(path: &std::path::Path) -> usize {
        std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
    }

    /// `source` with `env = {name: value}`.
    fn with_source_env(source: Value, name: &str, value: &str) -> Value {
        let mut m = match source {
            Value::Map(m) => m,
            other => panic!("a source is a map, got {other:?}"),
        };
        m.insert(
            "env".to_string(),
            Value::Map([(name.to_string(), s(value))].into()),
        );
        Value::Map(m)
    }

    /// A sign-in runs in its source's `env`, `${workspace}` rendered: a login
    /// reading another `AWS_CONFIG_FILE` from its command's would sign in to a
    /// session the command never sees.
    #[tokio::test]
    async fn a_sign_in_runs_with_its_source_env() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("seen");
        let mut m = match stale_exec_source("unused") {
            Value::Map(m) => m,
            other => panic!("a source is a map, got {other:?}"),
        };
        m.insert(
            "login".to_string(),
            Value::List(vec![
                s("sh"),
                s("-c"),
                s(&format!("printf %s \"$HEPH_T_X\" > '{}'", marker.display())),
            ]),
        );
        let src = with_source_env(Value::Map(m), "HEPH_T_X", "${workspace}/x");
        run_login(credential_engine(root.path(), vec![src])?).await?;
        assert_eq!(
            std::fs::read_to_string(&marker)?,
            format!("{}/x", root.path().display())
        );
        Ok(())
    }

    /// `login --force` over every credential: one shared sign-in (one SSO
    /// session behind seven credentials) used to open one browser per
    /// credential. It runs once; a different command still runs.
    #[tokio::test]
    async fn login_runs_a_shared_sign_in_once() -> anyhow::Result<()> {
        let working = r#"echo '{"t":"tok"}'"#;
        let root = tempfile::tempdir()?;
        let shared = root.path().join("shared");
        let other = root.path().join("other");
        let by_env = root.path().join("by-env");
        let engine = credentials_engine(
            root.path(),
            vec![
                ("//auth:a", vec![counting_exec_source(working, &shared)]),
                ("//auth:b", vec![counting_exec_source(working, &shared)]),
                ("//auth:c", vec![counting_exec_source(working, &shared)]),
                ("//auth:d", vec![counting_exec_source(working, &other)]),
                // One argv, two source `env`s: two sign-ins.
                (
                    "//auth:e",
                    vec![with_source_env(
                        counting_exec_source(working, &by_env),
                        "AWS_CONFIG_FILE",
                        "${workspace}/a",
                    )],
                ),
                (
                    "//auth:f",
                    vec![with_source_env(
                        counting_exec_source(working, &by_env),
                        "AWS_CONFIG_FILE",
                        "${workspace}/b",
                    )],
                ),
            ],
        )?;
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            login_body(
                engine,
                login_job(
                    Wanted::All(Matcher::PackagePrefix(PkgBuf::from(""))),
                    LoginFlags {
                        force: true,
                        rechoose: false,
                    },
                    false,
                ),
                ctx,
                None,
            )
        })
        .await?;
        assert_eq!(lines(&shared), 1, "one shared sign-in, run once");
        assert_eq!(lines(&other), 1, "a different sign-in still runs");
        assert_eq!(
            lines(&by_env),
            2,
            "the same argv under another source `env` is another sign-in"
        );
        Ok(())
    }

    /// D13: a source with tools signs in with its tools. `login` builds and
    /// stages them first, and argv[0] runs from the kept sandbox's `bin/`,
    /// never from the host PATH (the CLI is on no PATH here).
    #[tokio::test]
    async fn login_builds_the_tools_first() -> anyhow::Result<()> {
        const CLI: &str = "heph-auth-test-login-cli";
        let root = hcore::fsutil::tempdir()?;
        let marker = root.path().join("signed-in");
        let bin = root.path().join("bin");
        std::fs::create_dir_all(&bin)?;
        let cli = bin.join(CLI);
        std::fs::write(
            &cli,
            format!(
                "#!/bin/sh\nprintf '%s %s\\n' \"$0\" \"$1\" >> '{}'\necho '{{\"t\":\"tok\"}}'\n",
                marker.display()
            ),
        )?;
        std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
        let source = Value::Map(
            [
                ("kind".to_string(), s("exec")),
                ("run".to_string(), Value::List(vec![s(CLI)])),
                (
                    "fields".to_string(),
                    Value::Map([("token".to_string(), s("t"))].into()),
                ),
                (
                    "tools".to_string(),
                    Value::List(vec![s(&format!("//@heph/fs:file@f=bin/{CLI}"))]),
                ),
                ("login".to_string(), Value::List(vec![s(CLI), s("login")])),
            ]
            .into(),
        );
        let engine = credential_engine(root.path(), vec![source])?;
        let fetch = engine
            .home
            .join("auth")
            .join("fetch")
            .join(std::process::id().to_string());
        run_login_with(Arc::clone(&engine), true).await?;

        let ran = std::fs::read_to_string(&marker).context("the sign-in ran")?;
        let (program, arg) = ran
            .lines()
            .find(|l| l.ends_with(" login"))
            .and_then(|l| l.rsplit_once(' '))
            .with_context(|| format!("no sign-in line in {ran:?}"))?;
        assert_eq!(arg, "login");
        let program = std::path::Path::new(program);
        let sandbox = program
            .parent()
            .and_then(std::path::Path::parent)
            .context("the CLI's sandbox")?;
        assert_eq!(
            program.strip_prefix(sandbox)?,
            std::path::Path::new("bin").join(CLI),
            "the sign-in ran the tool's CLI from the sandbox's bin/: {ran:?}"
        );
        assert_eq!(
            sandbox.parent(),
            Some(fetch.as_path()),
            "the sandbox is this engine's kept fetch sandbox: {ran:?}"
        );
        Ok(())
    }

    /// One credential listing the same sign-in on two stale sources runs it
    /// once.
    #[tokio::test]
    async fn login_runs_a_sign_in_two_stale_sources_share_once() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let stale = || {
            let mut m = match counting_exec_source("exit 1", &marker) {
                Value::Map(m) => m,
                other => panic!("a source is a map, got {other:?}"),
            };
            m.insert(
                "run".to_string(),
                Value::List(vec![s("heph-auth-test-no-such-tool")]),
            );
            Value::Map(m)
        };
        run_login(credential_engine(root.path(), vec![stale(), stale()])?).await?;
        assert_eq!(lines(&marker), 1);
        Ok(())
    }

    /// `login` runs a stale source's sign-in command with the terminal handed
    /// over (a no-op pause on the line backend) and takes its exit: a failed
    /// sign-in fails the command.
    #[tokio::test]
    async fn login_runs_the_stale_sign_in_and_takes_its_exit() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        run_login(credential_engine(
            root.path(),
            vec![stale_exec_source("true")],
        )?)
        .await?;

        let root = tempfile::tempdir()?;
        let err = run_login(credential_engine(
            root.path(),
            vec![stale_exec_source("false")],
        )?)
        .await
        .expect_err("a failed sign-in fails the command");
        assert!(err.to_string().contains("`false` exited with"), "{err:#}");

        // Nothing stale: nothing runs, and that is a success.
        let root = tempfile::tempdir()?;
        run_login(credential_engine(root.path(), vec![env_source("PATH")])?).await?;
        Ok(())
    }

    fn row(addr: &str, state: State, source: &str) -> Row {
        Row {
            addr: addr.to_string(),
            state,
            source: source.to_string(),
            expires_at: None,
            login: vec![],
            needs_plugin: None,
            reason: None,
            sign_in: None,
        }
    }

    /// The table is what it was before it moved behind the TUI, byte for byte.
    #[test]
    fn the_status_table_renders_unchanged() -> anyhow::Result<()> {
        let mut aws = row("//auth:aws", State::NeedsSignIn, "exec(aws)");
        aws.login = vec![vec![
            "aws".to_string(),
            "sso".to_string(),
            "login".to_string(),
        ]];
        let mut gh = row("//auth:gh", State::Ok, "env(GH_TOKEN)");
        gh.expires_at = Some("2026-09-08T15:41:00+00:00".to_string());
        let ci = row("//ci:x", State::Unavailable, "oidc(github_actions)");
        let rows = [aws, gh, ci];

        assert_eq!(
            render_status(&rows, true)?,
            "//auth:aws  needs sign-in  exec(aws)                run: heph auth login //auth:aws\n\
             //auth:gh   ok             env(GH_TOKEN)            expires 2026-09-08T15:41:00+00:00\n\
             //ci:x      unavailable    oidc(github_actions)     \n"
        );

        // Piped, one element per line; absent fields stay absent.
        assert_eq!(
            status_json_text(&rows, true),
            "[\n\
             {\"addr\":\"//auth:aws\",\"state\":\"needs_sign_in\",\"source\":\"exec(aws)\",\"login\":[[\"aws\",\"sso\",\"login\"]]},\n\
             {\"addr\":\"//auth:gh\",\"state\":\"ok\",\"source\":\"env(GH_TOKEN)\",\"expires_at\":\"2026-09-08T15:41:00+00:00\"},\n\
             {\"addr\":\"//ci:x\",\"state\":\"unavailable\",\"source\":\"oidc(github_actions)\"}\n\
             ]\n"
        );
        Ok(())
    }

    fn status_json_text(rows: &[Row], complete: bool) -> String {
        let json = json_args::<Row>(true);
        let mut out = Vec::new();
        status_json(
            json.printer_to(&mut out, output::Style::Compact),
            rows,
            complete,
            &output::never_cancelled,
        )
        .expect("print");
        String::from_utf8(out).expect("utf-8")
    }

    /// An empty table says "none here" only when the walk reached everything;
    /// otherwise the incomplete-selection block is the answer. Under `--json`
    /// a walk that left gaps leaves the list unclosed (D10).
    #[test]
    fn an_empty_status_claims_none_only_for_a_complete_walk() -> anyhow::Result<()> {
        assert_eq!(
            render_status(&[], true)?,
            "no `credential` targets in this workspace\n"
        );
        assert_eq!(render_status(&[], false)?, "");
        let complete: serde_json::Value = serde_json::from_str(&status_json_text(&[], true))?;
        assert_eq!(complete, serde_json::json!([]));
        let gaps = status_json_text(&[row("//a:b", State::Ok, "env(X)")], false);
        assert!(
            serde_json::from_str::<serde_json::Value>(&gaps).is_err(),
            "{gaps:?}"
        );
        Ok(())
    }

    #[test]
    fn the_explain_chain_renders_unchanged() -> anyhow::Result<()> {
        let steps = [
            ExplainStep {
                index: 0,
                source: "env(TOKEN)".to_string(),
                chosen: false,
                skipped: Some("TOKEN unset".to_string()),
                hint: "export TOKEN".to_string(),
                yields: Some("bearer".to_string()),
                yields_fields: vec!["token".to_string()],
                yields_at_acquire: false,
                presenters: vec![ExplainPresenter {
                    presenter: "auth.template".to_string(),
                    accepts: vec!["bearer".to_string()],
                    accepts_any: false,
                }],
                program: None,
            },
            ExplainStep {
                index: 1,
                source: "exec(gh)".to_string(),
                chosen: true,
                skipped: None,
                hint: String::new(),
                yields: None,
                yields_fields: Vec::new(),
                yields_at_acquire: true,
                presenters: vec![ExplainPresenter {
                    presenter: "auth.template".to_string(),
                    accepts: Vec::new(),
                    accepts_any: true,
                }],
                program: Some(ProgramFrom::HostPath),
            },
        ];
        // The lines it printed before the kinds keep their text and order; the
        // kinds follow each source's.
        assert_eq!(
            render_explain(&token(), &steps)?,
            "//auth:token\n  \
             1. env(TOKEN)               skipped: TOKEN unset\n                            \
             → export TOKEN\n                            \
             yields bearer\n                            \
             presented by auth.template, which accepts bearer\n  \
             2. exec(gh) from host PATH  applies here\n                            \
             yields a kind known at acquire\n                            \
             presented by auth.template, which accepts any kind\n"
        );
        let json = json_args::<ExplainView>(true);
        let mut out = Vec::new();
        json.printer_to(&mut out, output::Style::Compact).record(
            &ExplainView {
                addr: token().format(),
                sources: steps.into(),
                caches: vec![ExplainCache::of(
                    "shared".into(),
                    crate::engine::cache_credential::CacheCredentialState::NotBootstrapped,
                )],
                refresh: None,
                expiry: None,
            },
            &output::never_cancelled,
        )?;
        assert_eq!(
            String::from_utf8(out)?,
            "{\"addr\":\"//auth:token\",\"sources\":[\
             {\"index\":0,\"source\":\"env(TOKEN)\",\"chosen\":false,\"skipped\":\"TOKEN unset\",\"hint\":\"export TOKEN\",\
             \"yields\":\"bearer\",\"yields_fields\":[\"token\"],\"yields_at_acquire\":false,\
             \"presenters\":[{\"presenter\":\"auth.template\",\"accepts\":[\"bearer\"],\"accepts_any\":false}]},\
             {\"index\":1,\"source\":\"exec(gh)\",\"chosen\":true,\"hint\":\"\",\
             \"yields_fields\":[],\"yields_at_acquire\":true,\
             \"presenters\":[{\"presenter\":\"auth.template\",\"accepts\":[],\"accepts_any\":true}]}],\
             \"caches\":[{\"name\":\"shared\",\"state\":\"not_bootstrapped\"}]}\n"
        );
        assert_eq!(
            render_explain_cache(&ExplainCache::of(
                "shared".into(),
                crate::engine::cache_credential::CacheCredentialState::NotBootstrapped,
            )),
            "  remote cache \"shared\": acquired lazily, at the cache's first remote lookup\n"
        );
        Ok(())
    }

    /// D28: `explain --json` lists each remote cache whose `credential`
    /// names the credential, from the engine's own cache set, with where it
    /// stands in this process. Acquisition is lazy, so a fresh process
    /// reports `not_bootstrapped`; a cache naming another credential, or
    /// none, is left out.
    #[tokio::test]
    async fn explain_json_shows_cache_credential_state() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let cache = |name: &str, credential: Option<&str>| -> anyhow::Result<_> {
            Ok(crate::engine::RemoteCacheDef {
                name: name.to_owned(),
                uri: format!("https://cache.invalid/{name}"),
                read: true,
                write: true,
                concurrency: 1,
                endpoint: None,
                region: None,
                credential: credential.map(hmodel::htaddr::parse_addr).transpose()?,
            })
        };
        let engine = Engine::new(Config {
            parallelism: None,
            remote_caches: vec![
                cache("plain", None)?,
                cache("shared", Some("//auth:token"))?,
                cache("theirs", Some("//auth:other"))?,
            ],
            ..Config::for_tests(root.path())
        })?;
        let mut out = Vec::new();
        json_args::<ExplainView>(true)
            .printer_to(&mut out, output::Style::Compact)
            .record(
                &ExplainView {
                    addr: token().format(),
                    sources: Vec::new(),
                    caches: explain_caches(&engine, &token()),
                    refresh: None,
                    expiry: None,
                },
                &output::never_cancelled,
            )?;
        assert_eq!(
            String::from_utf8(out)?,
            "{\"addr\":\"//auth:token\",\"sources\":[],\
             \"caches\":[{\"name\":\"shared\",\"state\":\"not_bootstrapped\"}]}\n"
        );
        Ok(())
    }

    /// `explain --json`'s document for `//auth:token` on `engine`, built
    /// through the steps [`explain_body`] takes.
    async fn explain_json(engine: &Arc<Engine>) -> anyhow::Result<serde_json::Value> {
        let rs = engine.new_state();
        let spec = Arc::clone(engine).get_spec(rs.clone(), &token()).await?;
        let def = parse_for_fetch(&spec)?;
        let steps = explain_steps(engine, &rs, &token(), &def).await?;
        let prediction = explain_refresh(engine, &rs, &token(), &def, &steps).await;
        let view = explain_view(&token(), steps, Vec::new(), prediction);
        let mut out = Vec::new();
        json_args::<ExplainView>(true)
            .printer_to(&mut out, output::Style::Compact)
            .record(&view, &output::never_cancelled)?;
        Ok(serde_json::from_slice(&out)?)
    }

    /// An `exec` source the probe chooses, yielding `{"token": "t1"}`: under
    /// a credential with a `ttl`, what it yields is stored.
    fn stored_exec_source() -> Value {
        Value::Map(
            [
                ("kind".to_string(), s("exec")),
                (
                    "run".to_string(),
                    Value::List(vec![s("sh"), s("-c"), s(r#"printf '{"token":"t1"}'"#)]),
                ),
                (
                    "fields".to_string(),
                    Value::Map([("token".to_string(), s("token"))].into()),
                ),
            ]
            .into(),
        )
    }

    /// `//auth:token` from [`stored_exec_source`], living an hour, presented
    /// through `present`.
    fn stored_engine(root: &std::path::Path, present: &Value) -> anyhow::Result<Arc<Engine>> {
        presenting_engine_with(
            root,
            vec![("//auth:token", vec![stored_exec_source()])],
            present,
            Some("1h"),
        )
    }

    /// What a run in another process leaves: `//auth:token` acquired by a
    /// second engine `make` builds on the same workspace, its material filed
    /// in the store by acquisition itself. Its expiry and when it was
    /// acquired, in unix seconds.
    async fn acquired_elsewhere(
        make: impl FnOnce() -> anyhow::Result<Arc<Engine>>,
    ) -> anyhow::Result<(u64, u64)> {
        let other = make()?;
        let rs = other.new_state();
        let got = other
            .acquire_credential(&rs, &token(), &crate::engine::credential::Chain::root())
            .await?;
        anyhow::ensure!(!got.from_disk, "a first acquisition runs the source");
        let expires_at = got
            .material
            .expires_at
            .context("the ttl gives it an expiry")?;
        let acquired_at = got
            .acquired_at
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs();
        Ok((expires_at, acquired_at))
    }

    /// R-D13: `explain --json` carries the refresh prediction and the expiry
    /// for material the store holds: a presented file is rewritten ahead of
    /// a ttl expiry, by the timer's lead; an environment-only presentation
    /// is a snapshot, as no file carries the material. Nothing held, the
    /// refresh is `not_predicted{nothing_held}` and the expiry absent.
    #[tokio::test]
    async fn auth_explain_json_has_refresh_and_expiry() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let files = Value::Map(
            [(
                "files".to_string(),
                Value::Map([("token".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        let make = || stored_engine(root.path(), &files);
        let engine = make()?;
        let doc = explain_json(&engine).await?;
        assert_eq!(
            doc["refresh"],
            serde_json::json!({
                "mode": "not_predicted",
                "reason": "nothing_held",
                "from": "nothing",
            }),
            "nothing held, nothing predicted: {doc}"
        );
        assert!(doc.get("expiry").is_none(), "{doc}");

        // Material a run left in the store.
        let (expires_at, _) = acquired_elsewhere(make).await?;
        let expires = rfc3339(expires_at).expect("rfc3339");
        let doc = explain_json(&engine).await?;
        // An hour's life: the 60s skew margin plus the 5 min lead cap.
        let lead = 360;
        assert_eq!(
            doc["refresh"],
            serde_json::json!({
                "mode": "file_rewrite",
                "lead_secs": lead,
                "point": rfc3339(expires_at - lead).expect("rfc3339"),
                "from": "store",
            }),
            "{doc}"
        );
        assert_eq!(
            doc["expiry"],
            serde_json::json!({"at": expires, "origin": "ttl"}),
            "{doc}"
        );

        let root = tempfile::tempdir()?;
        let env = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        let make = || stored_engine(root.path(), &env);
        let engine = make()?;
        let (expires_at, _) = acquired_elsewhere(make).await?;
        let expires = rfc3339(expires_at).expect("rfc3339");
        let doc = explain_json(&engine).await?;
        assert_eq!(
            doc["refresh"],
            serde_json::json!({
                "mode": "snapshot",
                "reason": "no_qualifying_file",
                "from": "store",
            }),
            "{doc}"
        );
        assert_eq!(
            doc["expiry"],
            serde_json::json!({"at": expires, "origin": "ttl"}),
            "{doc}"
        );
        Ok(())
    }

    fn refresh_view(mode: RefreshModeView, from: HeldIn) -> ExplainRefresh {
        ExplainRefresh {
            mode,
            reason: None,
            parents: Vec::new(),
            no_jwt_exp: None,
            no_jwt_exp_why: None,
            lead_secs: None,
            point: None,
            from,
            render_error: None,
        }
    }

    /// PV3: a render that failed is `not_predicted{render_failed}` from where
    /// the material is held, and still reports the material's expiry, in
    /// both forms; the `--json` document leaves the error's wording out.
    #[test]
    fn a_failed_render_is_not_predicted_and_keeps_the_expiry() -> anyhow::Result<()> {
        let material = hplugin::credential::Material {
            expires_at: Some(1_765_447_200),
            expiry_note: Some(hplugin::credential::ExpiryNote::Ttl),
            ..Default::default()
        };
        let refresh = not_predicted(
            PlanReasonView::RenderFailed,
            HeldIn::Store,
            Some("the presentation names a deferred value".to_owned()),
        );
        let expiry = explain_expiry(&material);
        assert_eq!(
            render_explain_refresh(&refresh, expiry.as_ref()),
            "  refresh: not predicted: the presentation names a deferred value\n\
             \x20 expires 2025-12-11T10:00:00+00:00 (from the declared ttl)\n"
        );
        let doc = serde_json::to_value(explain_view(
            &token(),
            Vec::new(),
            Vec::new(),
            (refresh, expiry),
        ))?;
        assert_eq!(
            doc["refresh"],
            serde_json::json!({
                "mode": "not_predicted",
                "reason": "render_failed",
                "from": "store",
            }),
            "{doc}"
        );
        assert_eq!(
            doc["expiry"],
            serde_json::json!({"at": "2025-12-11T10:00:00+00:00", "origin": "ttl"}),
            "{doc}"
        );
        Ok(())
    }

    /// R-D13's text form: each prediction, phrased as one, names where the
    /// material it was made from is held; nothing held and a failed render
    /// say why there is none.
    #[test]
    fn the_explain_refresh_lines_render_unchanged() {
        let at = "2026-12-11T10:00:00+00:00";
        let expiry = |origin| ExplainExpiry {
            at: at.to_owned(),
            origin,
        };
        let rewrite = ExplainRefresh {
            lead_secs: Some(360),
            point: Some("2026-12-11T09:54:00+00:00".to_owned()),
            ..refresh_view(RefreshModeView::FileRewrite, HeldIn::Store)
        };
        let short = ExplainRefresh {
            reason: Some(PlanReasonView::ShortLifetime),
            lead_secs: Some(15),
            point: Some("2026-12-11T09:59:45+00:00".to_owned()),
            ..refresh_view(RefreshModeView::FileRewrite, HeldIn::Process)
        };
        let on_demand = refresh_view(RefreshModeView::OnDemand, HeldIn::Process);
        let no_jwt = ExplainRefresh {
            reason: Some(PlanReasonView::NoExpiry),
            no_jwt_exp: Some(NoJwtExpView::NotAJwt),
            no_jwt_exp_why: Some(hplugin::credential::NoJwtExp::NotAJwt),
            ..refresh_view(RefreshModeView::Snapshot, HeldIn::Process)
        };
        let env_only = ExplainRefresh {
            reason: Some(PlanReasonView::NoQualifyingFile),
            ..refresh_view(RefreshModeView::Snapshot, HeldIn::Store)
        };
        let ttl = expiry(ExpiryOriginView::Ttl);
        let jwt = expiry(ExpiryOriginView::JwtExp);
        let reported = expiry(ExpiryOriginView::Source);
        let got = [
            render_explain_refresh(&rewrite, Some(&ttl)),
            render_explain_refresh(&short, Some(&jwt)),
            render_explain_refresh(&on_demand, Some(&reported)),
            render_explain_refresh(&no_jwt, None),
            render_explain_refresh(&env_only, Some(&ttl)),
            render_explain_refresh(
                &not_predicted(PlanReasonView::NothingHeld, HeldIn::Nothing, None),
                None,
            ),
            render_explain_refresh(
                &depends_on_parent(&[
                    hmodel::htaddr::parse_addr("//auth:parent").expect("addr"),
                    hmodel::htaddr::parse_addr("//auth:other").expect("addr"),
                ]),
                None,
            ),
            render_explain_refresh(
                &not_predicted(
                    PlanReasonView::RenderFailed,
                    HeldIn::Process,
                    Some("the presentation names a deferred value".to_owned()),
                ),
                None,
            ),
        ]
        .concat();
        assert_eq!(
            got,
            "  refresh: the presented file is rewritten 360s before expiry, at \
             2026-12-11T09:54:00+00:00 (predicted from the material cached in the credential \
             store)\n\
             \x20 expires 2026-12-11T10:00:00+00:00 (from the declared ttl)\n\
             \x20 refresh: the presented file is rewritten 15s before expiry, at \
             2026-12-11T09:59:45+00:00 (predicted from the material held in this process); \
             short-lived, so rewrites are paced by the 15s floor\n\
             \x20 expires 2026-12-11T10:00:00+00:00 (from its JWT's exp)\n\
             \x20 refresh: on demand: the helper fetches on each call (predicted from the \
             material held in this process)\n\
             \x20 expires 2026-12-11T10:00:00+00:00 (as the source reported)\n\
             \x20 refresh: none, a snapshot: the material has no expiry: its JWT gives no usable \
             `exp` (it is not a JWT (three dot-separated segments)) (predicted from the material \
             held in this process)\n\
             \x20 refresh: none, a snapshot: no presented file carries the material, and an \
             environment variable is never rewritten (predicted from the material cached in the \
             credential store)\n\
             \x20 expires 2026-12-11T10:00:00+00:00 (from the declared ttl)\n\
             \x20 refresh: not predicted: nothing holds the material yet (`explain` acquires \
             nothing; a run or `heph auth login` does)\n\
             \x20 refresh: not predicted: the key depends on //auth:parent, //auth:other, which \
             `explain` does not acquire (the credential store holds material for this \
             credential, but whether a run would use it is known only by acquiring)\n\
             \x20 refresh: not predicted: the presentation names a deferred value\n"
        );
    }

    /// Board E1: only an `exec` source with neither tools nor a runner is
    /// explained as running from the host PATH; with tools the label names
    /// them, and a runner owns its own PATH.
    #[test]
    fn explain_names_the_host_path_only_for_an_exec_source_without_tools() -> anyhow::Result<()> {
        let exec = |extra: Vec<(&str, Value)>| -> anyhow::Result<SourceDecl> {
            let mut m: std::collections::BTreeMap<String, Value> = [
                ("kind".to_string(), s("exec")),
                ("run".to_string(), Value::List(vec![s("aws")])),
            ]
            .into();
            m.extend(extra.into_iter().map(|(k, v)| (k.to_string(), v)));
            SourceDecl::parse(&Value::Map(m.into_iter().collect()))
        };
        let host = exec(vec![])?;
        let local = exec(vec![("runner", s("local"))])?;
        let tools = exec(vec![("tools", Value::List(vec![s("//tools:aws")]))])?;
        let runner = exec(vec![("runner", s("//tools:devenv"))])?;
        let env = SourceDecl::parse(&env_source("TOKEN"))?;
        assert_eq!(ProgramFrom::of(&host), Some(ProgramFrom::HostPath));
        assert_eq!(ProgramFrom::of(&local), Some(ProgramFrom::HostPath));
        assert_eq!(ProgramFrom::of(&tools), Some(ProgramFrom::Tools));
        assert_eq!(ProgramFrom::of(&runner), Some(ProgramFrom::Runner));
        assert_eq!(ProgramFrom::of(&env), None);

        let steps: Vec<ExplainStep> = [&host, &tools, &runner]
            .into_iter()
            .enumerate()
            .map(|(index, src)| ExplainStep {
                index,
                source: src.label(),
                chosen: index == 0,
                skipped: (index > 0).then(|| "x".to_string()),
                hint: "h".to_string(),
                yields: None,
                yields_fields: Vec::new(),
                yields_at_acquire: true,
                presenters: Vec::new(),
                program: ProgramFrom::of(src),
            })
            .collect();
        assert_eq!(
            render_explain(&token(), &steps)?,
            "//auth:token\n  \
             1. exec(aws) from host PATH applies here\n                            \
             yields a kind known at acquire\n  \
             2. exec(aws from //tools:aws) skipped: x\n                            → h\n                            \
             yields a kind known at acquire\n  \
             3. exec(aws)                skipped: x\n                            → h\n                            \
             yields a kind known at acquire\n"
        );
        Ok(())
    }

    #[test]
    fn a_status_row_serializes_the_fix_as_data_not_prose() {
        let row = Row {
            addr: "//auth:aws".to_string(),
            state: State::NeedsSignIn,
            source: "exec(aws)".to_string(),
            expires_at: None,
            login: vec![vec![
                "aws".to_string(),
                "sso".to_string(),
                "login".to_string(),
            ]],
            needs_plugin: None,
            reason: None,
            sign_in: None,
        };
        let v: serde_json::Value = serde_json::to_value(&row).expect("serialize");
        assert_eq!(v["state"], "needs_sign_in");
        assert_eq!(v["login"][0][0], "aws");
        // Absent rather than null: a consumer branches on presence.
        assert!(v.get("expires_at").is_none());
    }

    #[test]
    fn an_ok_row_carries_an_absolute_expiry() {
        let row = Row {
            addr: "//auth:aws".to_string(),
            state: State::Ok,
            source: "exec(aws)".to_string(),
            expires_at: Some("2026-09-08T15:41:00+00:00".to_string()),
            login: vec![],
            needs_plugin: None,
            reason: None,
            sign_in: None,
        };
        let v: serde_json::Value = serde_json::to_value(&row).expect("serialize");
        assert_eq!(v["expires_at"], "2026-09-08T15:41:00+00:00");
        assert!(
            v.get("login").is_none(),
            "an available credential has nothing to run"
        );
    }

    #[test]
    fn the_three_states_read_the_way_the_terminal_prints_them() {
        assert_eq!(State::Ok.label(), "ok");
        assert_eq!(State::NeedsSignIn.label(), "needs sign-in");
        assert_eq!(State::Unavailable.label(), "unavailable");
    }

    mod sign_in {
        //! `login`, `status` and `logout` over a source that signs in itself:
        //! the engine's sign-in fixture (`fake.account`) and a scripted
        //! terminal.

        use super::*;
        use crate::engine::sign_in_fixture::{Control, ScriptedTerminal};

        /// A `fake.account` source: `account` in `session`, offering `roles`.
        fn account(session: &str, account: &str, roles: &[&str]) -> Value {
            Value::Map(
                [
                    ("kind".to_string(), s("fake.account")),
                    (
                        "config".to_string(),
                        Value::Map(
                            [
                                ("session".to_string(), s(session)),
                                ("account".to_string(), s(account)),
                                (
                                    "roles".to_string(),
                                    Value::List(roles.iter().map(|r| s(r)).collect()),
                                ),
                            ]
                            .into(),
                        ),
                    ),
                ]
                .into(),
            )
        }

        /// An engine with the fixture's `fake` plugin, whose targets are the
        /// credentials given, each `(addr, sources)`.
        fn engine(
            root: &std::path::Path,
            control: &Arc<Control>,
            credentials: Vec<(&str, Vec<Value>)>,
        ) -> anyhow::Result<Arc<Engine>> {
            let mut engine = Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(root)
            })?;
            let control = Arc::clone(control);
            engine.register_plugin("fake", move |_| {
                Ok(crate::engine::sign_in_fixture::plugin(Arc::clone(&control)))
            })?;
            let present = Value::Map(
                [(
                    "env".to_string(),
                    Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
                )]
                .into(),
            );
            let targets = credentials
                .into_iter()
                .map(|(addr, sources)| pluginstatictarget::Target {
                    addr: addr.to_string(),
                    driver: DRIVER_NAME.to_string(),
                    raw_config: [
                        ("sources".to_string(), Value::List(sources)),
                        ("present".to_string(), present.clone()),
                    ]
                    .into(),
                    ..Default::default()
                })
                .collect();
            let provider = pluginstatictarget::Provider::new(targets)?;
            engine.register_provider(move |_| Box::new(provider))?;
            Ok(Arc::new(engine))
        }

        fn all() -> Wanted {
            Wanted::All(Matcher::PackagePrefix(PkgBuf::from("")))
        }

        fn one(addr: &str) -> Wanted {
            Wanted::One(hmodel::htaddr::parse_addr(addr).expect("addr"))
        }

        const PLAIN: LoginFlags = LoginFlags {
            force: false,
            rechoose: false,
        };
        const FORCE: LoginFlags = LoginFlags {
            force: true,
            rechoose: false,
        };
        const RECHOOSE: LoginFlags = LoginFlags {
            force: false,
            rechoose: true,
        };

        /// `login` on the line backend with `terminal`; with `json`, the
        /// document goes to `json`'s file.
        async fn login(
            engine: &Arc<Engine>,
            wanted: Wanted,
            flags: LoginFlags,
            terminal: Arc<ScriptedTerminal>,
            json: Option<&std::path::Path>,
        ) -> anyhow::Result<()> {
            let mut job = login_job(wanted, flags, json.is_some());
            if let Some(path) = json {
                job.out.write_to("--json-out", path)?;
            }
            let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
            let session = Arc::new(SessionSlot::new());
            let sink = LogSink::new_direct_with(Arc::clone(&session));
            let engine = Arc::clone(engine);
            run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
                login_body(engine, job, ctx, Some(terminal))
            })
            .await
        }

        async fn rows(engine: &Arc<Engine>) -> anyhow::Result<Vec<Row>> {
            let rs = engine.new_state();
            let creds = credentials_matching(
                engine,
                &rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                crate::engine::Discovery::keep_going_unless(
                    true,
                    &crate::engine::Gaps::new("//..."),
                ),
            )
            .await?;
            let mut rows = Vec::new();
            for (addr, def) in &creds {
                rows.push(row_for(engine, &rs, addr, def).await);
            }
            Ok(rows)
        }

        fn requests(control: &Control) -> Vec<(bool, bool)> {
            control
                .requests
                .lock()
                .iter()
                .map(|r| (r.reauth, r.rechoose))
                .collect()
        }

        /// `--force` over seven accounts behind one session is one device
        /// code: `reauth` goes to the first login of the state only, and
        /// `rechoose` to every one, so each account still makes its choice.
        #[tokio::test]
        async fn one_device_code_per_state() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:b", vec![account("s1", "222", &["dev"])]),
                    ("//auth:c", vec![account("s2", "333", &["dev"])]),
                ],
            )?;
            let terminal = Arc::new(ScriptedTerminal::none());
            login(&engine, all(), PLAIN, Arc::clone(&terminal), None).await?;
            assert_eq!(
                requests(&control),
                [(false, false); 3],
                "a stale login asks for neither"
            );
            control.requests.lock().clear();
            login(&engine, all(), FORCE, terminal, None).await?;
            assert_eq!(
                requests(&control),
                [(true, true), (false, true), (true, true)],
                "one reauth per state (s1, then s2), a rechoose for each account"
            );
            Ok(())
        }

        /// `--rechoose` re-asks the stored choice and signs nobody in again:
        /// `rechoose` without `reauth`, and the new answer is what status
        /// reports.
        #[tokio::test]
        async fn rechoose_flag_does_not_reauth() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev", "ops"])])],
            )?;
            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::tty(&["1"])),
                None,
            )
            .await?;
            // Without a flag, a source that applies is left alone.
            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            assert_eq!(requests(&control), [(false, false)]);
            let terminal = Arc::new(ScriptedTerminal::tty(&["ops"]));
            login(
                &engine,
                one("//auth:a"),
                RECHOOSE,
                Arc::clone(&terminal),
                None,
            )
            .await?;
            assert_eq!(requests(&control), [(false, false), (false, true)]);
            assert_eq!(
                terminal.holds.lock().as_slice(),
                [Hold::Output],
                "a choice keeps Ctrl-C heph's"
            );
            let rows = rows(&engine).await?;
            let sign_in = rows
                .first()
                .and_then(|r| r.sign_in.clone())
                .expect("signed in");
            let [selection] = sign_in.selections.as_slice() else {
                panic!("one selection: {sign_in:?}");
            };
            assert_eq!(
                (selection.value.as_str(), selection.from),
                ("ops", ChoiceFromView::Prompt)
            );
            Ok(())
        }

        /// `--rechoose` on a source whose sign-in only runs commands says it
        /// changes nothing, and runs no sign-in for a source that works.
        #[tokio::test]
        async fn rechoose_on_a_command_sign_in_changes_nothing() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let marker = root.path().join("signed-in");
            let src = installed_exec_source(r#"echo '{"t":"tok"}'"#, &marker);
            let engine = credential_engine(root.path(), vec![src])?;
            let terminal = Arc::new(ScriptedTerminal::none());
            login(&engine, one("//auth:token"), RECHOOSE, terminal, None).await?;
            assert!(!marker.exists(), "no sign-in ran");
            Ok(())
        }

        /// `status` before and after a sign-in: the probe's reason and the
        /// command while signed out; then what was signed in to, each choice
        /// and where it came from, whether the token refreshes, and the
        /// state, in the table and in `--json`.
        #[tokio::test]
        async fn auth_status_shows_sign_in() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
            )?;
            let before = rows(&engine).await?;
            let row = before.first().expect("one row");
            assert_eq!(row.state, State::NeedsSignIn);
            assert_eq!(row.reason.as_deref(), Some("not signed in"));
            assert!(row.sign_in.is_none());
            let table = render_status(&before, true)?;
            assert!(
                table.contains("not signed in; run: heph auth login //auth:a"),
                "{table}"
            );

            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            let after = rows(&engine).await?;
            let row = after.first().expect("one row");
            assert_eq!(row.state, State::Ok);
            let state = engine.sign_in_root()?;
            let json = serde_json::to_value(row)?;
            let sign_in = &json["sign_in"];
            assert_eq!(sign_in["subject"], "account 111", "{json:#}");
            assert_eq!(
                sign_in["selections"],
                serde_json::json!([{"id": "role", "value": "dev", "from": "only"}])
            );
            assert_eq!(sign_in["refreshable"], true);
            assert!(sign_in.get("session_expires").is_none(), "{json:#}");
            let dir = sign_in["state"].as_str().expect("a path");
            assert!(
                std::path::Path::new(dir).starts_with(&state),
                "{dir} under {}",
                state.display()
            );
            assert!(json.get("reason").is_none(), "{json:#}");
            let table = render_status(&after, true)?;
            assert!(
                table.contains(&format!(
                    "\n  signed in to account 111, role dev (the only option; change with \
                     heph auth login --rechoose //auth:a), token refreshes until the session \
                     ends; state {dir}\n"
                )),
                "{table}"
            );
            Ok(())
        }

        /// No terminal and two roles: `login --json` reports the choice as
        /// fields (the variable that answers it, the options), still tries
        /// the other credentials, closes the list, and fails.
        #[tokio::test]
        async fn choice_unavailable_reaches_json_as_fields() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev", "ops"])]),
                    ("//auth:b", vec![account("s1", "222", &["dev"])]),
                ],
            )?;
            let out = root.path().join("login.json");
            let err = login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                Some(&out),
            )
            .await
            .expect_err("a choice nobody can make");
            let unavailable = hcore::hmemoizer::find::<ChoicesUnavailable>(&err)
                .expect("typed: ChoicesUnavailable");
            assert_eq!(unavailable.0.len(), 1);
            assert!(!crate::commands::errors::is_cancelled(&err), "exit 1");
            let doc: serde_json::Value = serde_json::from_slice(&std::fs::read(&out)?)?;
            assert_eq!(
                doc,
                serde_json::json!([
                    {
                        "addr": "//auth:a",
                        "source": "fake.account",
                        "outcome": "choice_unavailable",
                        "choice_unavailable": {
                            "addr": "//auth:a",
                            "subject": "account 111",
                            "id": "role",
                            "options": ["dev", "ops"],
                            "var": "HEPH_FAKE_ROLE_111",
                            "hint": "set `role` on the declaration",
                        },
                    },
                    {
                        "addr": "//auth:b",
                        "source": "fake.account",
                        "outcome": "signed_in",
                        "sign_in": doc[1]["sign_in"].clone(),
                    },
                ]),
                "{doc:#}"
            );
            assert_eq!(doc[1]["sign_in"]["selections"][0]["from"], "only");
            Ok(())
        }

        /// Ctrl-C at the prompt ends the login as a cancel, which `main`
        /// exits 130 with.
        #[tokio::test]
        async fn cancel_at_the_prompt_is_a_cancel() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev", "ops"])])],
            )?;
            // No answers: the prompt waits, as a human who never types.
            let terminal = Arc::new(ScriptedTerminal::tty(&[]));
            let running = tokio::spawn(enclose::enclose!((engine, terminal) async move {
                login(&engine, one("//auth:a"), PLAIN, terminal, None).await
            }));
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                terminal.asking.notified(),
            )
            .await?;
            engine.cancel_all_requests();
            let err = tokio::time::timeout(std::time::Duration::from_secs(60), running)
                .await??
                .expect_err("cancelled");
            assert!(crate::commands::errors::is_cancelled(&err), "{err:#}");
            Ok(())
        }

        /// `logout` removes every sign-in state, and its record always
        /// carries the state root, even when nothing was there.
        #[tokio::test]
        async fn logout_signs_out_and_reports_the_state_root() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
            )?;
            let (record, removed) = sign_out(&engine).await?;
            assert_eq!(removed, 0);
            let json = serde_json::to_value(&record)?;
            assert_eq!(
                json["state"],
                engine.sign_in_root()?.display().to_string(),
                "{json:#}"
            );

            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            assert_eq!(
                rows(&engine).await?.first().map(|r| r.state),
                Some(State::Ok)
            );
            let (_, removed) = sign_out(&engine).await?;
            assert_eq!(removed, 1);
            let row = rows(&engine).await?;
            let row = row.first().expect("one row");
            assert_eq!(
                (row.state, row.reason.as_deref()),
                (State::NeedsSignIn, Some("not signed in"))
            );
            Ok(())
        }
    }
}
