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
use crate::engine::credential::{
    CredentialSignInStatus, SignedInAndStillFails, SourceLogin, StoreLookup, parse_for_fetch,
    source_login,
};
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
    ChoiceFrom, ChoiceUnavailable, Chosen, HostRefusal, LoginRequest, SignInReport,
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
    /// One row per root credential: is it available here, from where, and
    /// until when
    ///
    /// The preflight. Exits non-zero unless every credential is `ok`, so a
    /// caller can branch without parsing and then parse to learn what to run.
    ///
    /// A derived credential (a source of it names another credential) is
    /// listed only under `--all` or when named by its address; a line under
    /// the table counts those left out, and its exit still counts them.
    ///
    /// Probes each chain; it does not acquire anything, so it runs no vendor CLI
    /// and signs nobody in. An `ok` row says `held` with its expiry when heph
    /// holds material from the source, or `not checked` when it does not: a
    /// session behind the source that has ended then still reads `ok`.
    ///
    /// Examples:
    ///
    /// `heph auth status`
    ///
    /// `heph auth status //auth/... --json`
    ///
    /// `heph auth status --all` — derived credentials too
    Status(StatusArgs),
    /// The whole chain walk: every source, why each was skipped, which won
    ///
    /// What to run when `status` says something is unavailable and the reason is
    /// not obvious. Prints the same structure the "no source applies" build
    /// failure does, so the diagnostic and the failure can never drift apart.
    ///
    /// Example: `heph auth explain //auth:cloud`
    Explain(ExplainArgs),
    /// Run the sign-in commands of every source that is stale
    ///
    /// Stale is a source the probe skipped, or the chosen source when
    /// acquiring from it fails — the probe only checks that its tool is there,
    /// so an expired session behind an installed tool shows up here. `--force`
    /// signs in to the chosen source regardless.
    ///
    /// With no address, only root credentials are checked, as `heph auth
    /// status` lists them; `--all` checks derived ones too, after the roots.
    ///
    /// Never requires a terminal: it runs the vendor's own command with this
    /// process's stdio attached, so a browser flow works interactively and an
    /// agent sees the URL and code on its own output.
    ///
    /// A source that signs in itself (a plugin's, such as a cloud account)
    /// prints what it signed in to, each choice it made and where the choice
    /// came from, and where its state is. A choice it cannot ask without a
    /// terminal fails with the variable that answers it.
    ///
    /// Examples:
    ///
    /// `heph auth login` — every root credential that has gone stale
    ///
    /// `heph auth login --all` — derived credentials too, after the roots
    ///
    /// `heph auth login //auth:cloud` — one credential
    ///
    /// `heph auth login //auth:cloud --force` — sign in again anyway
    ///
    /// `heph auth login //auth:cloud --rechoose` — pick the role again
    Login(LoginArgs),
    /// Forget the named credentials, or with `--all` every credential, and sign
    /// out of the sources that sign in themselves
    ///
    /// With credentials named: drops what heph holds for each, in this process
    /// and in `<home>/auth`, then removes the sign-in state of each of its
    /// sources that signs in itself. Every other credential is left alone,
    /// except one that signs in through the same state: a state is a session
    /// (one sign-in session behind several accounts), not a credential, so signing
    /// out of it signs out every credential using it.
    ///
    /// With `--all`: clears `<home>/auth`, then removes every sign-in state
    /// under `~/.heph/auth-state`.
    ///
    /// Sign-in states are per user, so either form signs you out in every
    /// checkout. The vendor CLIs' own sessions are untouched — heph does not own
    /// those, and signing you out of a cloud CLI because you asked heph to forget a
    /// cache entry would be a surprise.
    ///
    /// Naming nothing is a usage error (exit 2): forgetting everything takes
    /// `--all`.
    ///
    /// Examples:
    ///
    /// `heph auth logout //auth:cloud` — one credential
    ///
    /// `heph auth logout //auth:cloud //auth:registry` — several
    ///
    /// `heph auth logout --all` — everything
    Logout(LogoutArgs),
}

#[derive(Args, Clone)]
pub struct StatusArgs {
    /// Package matcher limiting which credentials are listed. Defaults to the
    /// whole workspace.
    #[arg(value_name = "PACKAGE_MATCHER")]
    pub matcher: Option<String>,
    /// List derived credentials too
    ///
    /// Without it, only root credentials (no source names another credential)
    /// are listed; one named by its address always is.
    #[arg(long)]
    pub all: bool,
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
    /// Credential to sign in to. Defaults to every root credential that has
    /// gone stale (`--all`: every credential).
    #[arg(value_name = "TARGET_ADDRESS")]
    pub addr: Option<String>,
    /// With no address, sign in to stale derived credentials too
    ///
    /// Without it, only root credentials are checked, as `heph auth status`
    /// lists them; with it, root credentials are signed in to first.
    #[arg(long, conflicts_with = "addr")]
    pub all: bool,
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

/// Naming nothing is a usage error (exit 2) whose message names both forms:
/// clap's "required arguments were not provided: <TARGET_ADDRESS>|--all".
#[derive(Args, Clone)]
#[command(group(
    clap::ArgGroup::new("scope")
        .args(["addrs", "all"])
        .required(true)
        .multiple(false)
))]
pub struct LogoutArgs {
    /// Credentials to forget and sign out of. Name at least one, or pass
    /// `--all`.
    #[arg(value_name = "TARGET_ADDRESS")]
    pub addrs: Vec<String>,
    /// Forget every credential and sign out of every sign-in state
    #[arg(long)]
    pub all: bool,
    #[command(flatten)]
    pub out: output::JsonArgs<LogoutRecord>,
}

impl AuthArgs {
    /// `status`, `explain` and `login` can build targets — a source's `runner`
    /// is one, and probing under it builds it — so they run under the TUI like
    /// `run` does, rather than sitting silent for as long as a devenv shell
    /// takes to build. `logout` touches only the credential store and the
    /// sign-in states, and resolves only the credentials it names.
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

/// What an `ok` row of `status` checked: material held, or only the probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum Checked {
    /// The credential store holds material from the chosen source that a run
    /// would still be handed.
    Held,
    /// Nothing is held: the chosen source's probe passed, and `status` runs
    /// no source, so whether its session still works was not checked.
    NotChecked,
    /// The credential store holds material for the credential, but not
    /// under the key `status` computes for the chosen source, or that key
    /// cannot be computed: it depends on [`Row::parents`], which `status`
    /// does not acquire, so whether a run would be handed that material is
    /// known only by acquiring them ([`StoreLookup::DependsOn`]).
    DependsOnParent,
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
    /// Whether the credential is derived: a source of it names another
    /// credential ([`credential_is_derived`]). Without `--all`, `status`
    /// lists only the credentials for which this is false, and those named
    /// by their address.
    derived: bool,
    /// When the cached material expires, RFC 3339; absent when unknown.
    // Absolute, never a relative `expires_in` — which is only true at the
    // moment it was emitted, and a caller that stores the answer would be
    // wrong by however long it took to get there.
    #[serde(skip_serializing_if = "Option::is_none")]
    expires_at: Option<String>,
    /// On `ok`, what the state rests on: `held` when the credential store
    /// holds material from `source` that a run would still be handed
    /// (`expires_at` says until when), `not_checked` when it holds none and
    /// only the source's probe ran, `depends_on_parent` when it holds some
    /// but whether a run would be handed it depends on the credentials in
    /// `parents`, which `status` does not acquire. Absent otherwise.
    // `status` runs no source, so an `ok` that is `not_checked` says the
    // source applies here (its tool is installed), not that the session
    // behind it still works: a CLI whose login has ended reads `ok`.
    #[serde(skip_serializing_if = "Option::is_none")]
    material: Option<Checked>,
    /// On `material: depends_on_parent`, what the key depends on: the
    /// credentials the source names whose keys `status` cannot compute, or
    /// that it computed and found nothing under, or the target the source
    /// names, in declaration order; absent otherwise.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parents: Vec<String>,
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
    /// For a source that signs in itself and whose state is signed in: this
    /// credential's own sign-in (its subject, its choices) and the session
    /// of the state it shares; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    sign_in: Option<StatusSignInView>,
    /// For a source that signs in itself whose sign-in state could not be
    /// read: why, as text for a human (`sign_in` is then absent, and says
    /// nothing about whether it is signed in); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    sign_in_error: Option<String>,
}

/// What a sign-in just did, as `heph auth login` reports it: the report its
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
    /// The source's tool renews its access token on use while the session
    /// lasts.
    refreshable: bool,
    /// The sign-in state's directory (per user, shared by every checkout).
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
    /// When the access token expires, RFC 3339; absent when the source
    /// cannot tell. With `refreshable`, a token past it is renewed on use.
    #[serde(skip_serializing_if = "Option::is_none")]
    token_expires: Option<String>,
}

/// One credential's sign-in as `heph auth status` reports it. `subject`,
/// `selections` and `unchosen` are this credential's own; `session`,
/// `token_expires`, `session_expires`, `refreshable` and `state` belong to
/// the state, which every credential naming the same session shares.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct StatusSignInView {
    /// What this credential signs in to (an account, a project).
    subject: String,
    /// Each of this credential's choices that is answered: declared, or
    /// stored by an earlier sign-in of this credential's scope.
    selections: Vec<SelectionView>,
    /// When the session ends, RFC 3339; absent when the source cannot tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    session_expires: Option<String>,
    /// The source's tool can renew the access token on use now.
    refreshable: bool,
    /// The sign-in state's directory (per user, shared by every checkout and
    /// by every credential naming the same session).
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
    /// This credential's choices that no one has answered (`role`);
    /// `heph auth login <addr>` asks them. Absent when none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    unchosen: Vec<String>,
    /// What the state's session is (e.g. a sign-in session at a portal).
    session: String,
    /// When the session's access token expires, RFC 3339; absent when the
    /// source cannot tell.
    #[serde(skip_serializing_if = "Option::is_none")]
    token_expires: Option<String>,
    /// The other credentials in this listing that share the state, sorted;
    /// absent when none. Listing-scoped: a credential outside the selection,
    /// or in another checkout, may share the state too, and logging out any
    /// of them signs out all. Group rows by `state`, not by this.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    shared_with: Vec<String>,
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
    /// The plugin named an origin this heph has no word for.
    Other,
}

impl From<ChoiceFrom> for ChoiceFromView {
    fn from(from: ChoiceFrom) -> Self {
        match from {
            ChoiceFrom::Declared => Self::Declared,
            ChoiceFrom::Env => Self::Env,
            ChoiceFrom::Stored => Self::Stored,
            ChoiceFrom::Only => Self::Only,
            ChoiceFrom::Prompt => Self::Prompt,
            ChoiceFrom::Other => Self::Other,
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
            Self::Other => "origin unknown",
        }
    }
}

fn selection_views(selections: &[(String, Chosen)]) -> Vec<SelectionView> {
    selections
        .iter()
        .map(|(id, chosen)| SelectionView {
            id: id.clone(),
            value: chosen.value.clone(),
            from: chosen.from.into(),
        })
        .collect()
}

/// `role Dev (stored; change with …)` for each selection, onto `parts`;
/// the hint goes on the last one when any of them can be changed.
fn push_selections(parts: &mut Vec<String>, selections: &[SelectionView], addr: &str) {
    let changeable = selections
        .iter()
        .any(|s| s.from != ChoiceFromView::Declared);
    for (i, s) in selections.iter().enumerate() {
        let change = if changeable && i + 1 == selections.len() {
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
}

/// A session's state, as one clause: `token expires …, renewed on use;
/// session end unknown; state <dir>`. The access token's expiry is never
/// called the session's end.
fn render_session(
    token_expires: Option<&str>,
    session_expires: Option<&str>,
    refreshable: bool,
    state: &std::path::Path,
) -> String {
    let mut parts = Vec::with_capacity(3);
    match (token_expires, refreshable) {
        (Some(at), true) => parts.push(format!(
            "token expires {}, renewed on use",
            escape_control(at)
        )),
        (Some(at), false) => parts.push(format!("token expires {}", escape_control(at))),
        (None, true) => parts.push("token renewed on use".to_owned()),
        (None, false) => {}
    }
    parts.push(match session_expires {
        Some(at) => format!("session ends {}", escape_control(at)),
        None => "session end unknown".to_owned(),
    });
    format!("{}; state {}", parts.join("; "), state.display())
}

impl SignInView {
    fn new(report: &SignInReport, state: &std::path::Path) -> Self {
        Self {
            subject: report.subject.clone(),
            selections: selection_views(&report.selections),
            session_expires: report.session_expires.clone(),
            refreshable: report.refreshable,
            state: state.to_path_buf(),
            token_expires: report.token_expires.clone(),
        }
    }

    /// The report as one line: `signed in to <subject>, role Dev (stored;
    /// change with …); token expires …; session end unknown; state <dir>`.
    /// Everything a server sent is printed with control characters escaped.
    fn render(&self, addr: &str) -> String {
        let mut parts = vec![format!("signed in to {}", escape_control(&self.subject))];
        push_selections(&mut parts, &self.selections, addr);
        format!(
            "{}; {}",
            parts.join(", "),
            render_session(
                self.token_expires.as_deref(),
                self.session_expires.as_deref(),
                self.refreshable,
                &self.state
            )
        )
    }
}

impl StatusSignInView {
    fn new(status: CredentialSignInStatus) -> Self {
        Self {
            subject: status.subject,
            selections: selection_views(&status.selections),
            session_expires: status.session.session_expires,
            refreshable: status.session.refreshable,
            state: status.state_dir,
            unchosen: status.unchosen,
            session: status.session.subject,
            token_expires: status.session.token_expires,
            shared_with: Vec::new(),
        }
    }

    /// This credential's own part, as one line: `signed in to <subject>,
    /// role Dev (stored; change with …)`, or `<subject>, no role chosen`.
    /// The session is printed once, under the table, as session `number`.
    fn render_own(&self, addr: &str, number: usize) -> String {
        let subject = escape_control(&self.subject);
        let mut parts = vec![if self.unchosen.is_empty() {
            format!("signed in to {subject}")
        } else {
            subject
        }];
        push_selections(&mut parts, &self.selections, addr);
        parts.extend(
            self.unchosen
                .iter()
                .map(|id| format!("no {} chosen", escape_control(id))),
        );
        format!("{}; sign-in session {number}", parts.join(", "))
    }

    /// The state's session, as one line.
    fn render_session(&self) -> String {
        format!(
            "{}: {}",
            escape_control(&self.session),
            render_session(
                self.token_expires.as_deref(),
                self.session_expires.as_deref(),
                self.refreshable,
                &self.state
            )
        )
    }
}

/// A row's `sign_in` and `sign_in_error`.
type SignInRead = (Option<StatusSignInView>, Option<String>);

/// This credential's sign-in, as its state says now; no view for a source
/// that does not sign in itself, or is signed out. A state that cannot be
/// read is the row's `sign_in_error`: `status` reports, it does not fail on
/// one state, and does not read it as signed out either.
async fn sign_in_view(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    src: &SourceDecl,
) -> SignInRead {
    match engine.sign_in_status(rs, addr, src).await {
        Ok(status) => (status.map(StatusSignInView::new), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    }
}

/// Mark each row's sign-in with the other rows sharing its state.
fn link_shared_sessions(rows: &mut [Row]) {
    let mut by_state: std::collections::BTreeMap<std::path::PathBuf, Vec<String>> =
        std::collections::BTreeMap::new();
    for r in rows.iter() {
        if let Some(s) = &r.sign_in {
            by_state
                .entry(s.state.clone())
                .or_default()
                .push(r.addr.clone());
        }
    }
    for r in rows.iter_mut() {
        let addr = &r.addr;
        if let Some(s) = &mut r.sign_in
            && let Some(all) = by_state.get(&s.state)
        {
            s.shared_with = all.iter().filter(|a| *a != addr).cloned().collect();
            s.shared_with.sort();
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
    let listing = status_rows(&engine, &rs, &creds, &m, args.all).await;

    if args.out.enabled() {
        // The TUI is off: the document goes straight to stdout, and the line
        // counting what it leaves out to stderr.
        let cancelled = || rs.ctoken().is_cancelled();
        status_json(
            args.out.printer(),
            &listing.shown,
            gaps.is_empty(),
            &cancelled,
        )?;
        if let Some(note) = hidden_note(&listing.hidden) {
            ctx.sink().write_diagnostic(&note);
        }
    } else {
        // Rendered whole, then printed with the TUI paused: the table must not
        // land inside a live frame.
        let out = render_listing(&listing, gaps.is_empty())?;
        if !out.is_empty() {
            tui::paused!(ctx, { std::io::stdout().write_all(out.as_bytes()) })
                .context("writing the credential table")?;
        }
    }

    // A credential the walk could not reach is not in the table at all, which
    // is worse than one that is not ok.
    crate::commands::errors::require_complete_selection(&gaps)?;
    // Every row, listed or not: a derived credential that is not ok still
    // fails the exit, and the line under the table says which.
    status_verdict(&listing)
}

/// `status`'s rows: the ones it lists, and the derived ones it leaves out
/// without `--all`. Both are judged by [`status_verdict`].
#[derive(Debug, Default)]
struct Listing {
    /// Root credentials, and derived ones under `--all` or named by address.
    shown: Vec<Row>,
    /// Derived credentials neither `--all` nor an address asked for.
    hidden: Vec<Row>,
}

impl Listing {
    /// Every row, listed or not.
    fn all(&self) -> impl Iterator<Item = &Row> {
        self.shown.iter().chain(&self.hidden)
    }
}

/// The rows of `creds` (sorted by address), split as [`Listing`] says: a
/// derived credential is listed under `all`, or when `m` names its address.
async fn status_rows(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    creds: &[(Addr, CredentialDef)],
    m: &Matcher,
    all: bool,
) -> Listing {
    let mut rows = Vec::with_capacity(creds.len());
    let mut listed = Vec::with_capacity(creds.len());
    for (addr, def) in creds {
        let row = row_for(engine, rs, addr, def).await;
        listed.push(all || !row.derived || names_address(m, addr));
        rows.push(row);
    }
    let mut listing = Listing::default();
    for (row, listed) in rows.into_iter().zip(listed) {
        if listed {
            listing.shown.push(row);
        } else {
            listing.hidden.push(row);
        }
    }
    // `shared_with` and `used by` are "in this listing": the listed rows.
    link_shared_sessions(&mut listing.shown);
    listing
}

/// Whether `m` names `addr` by its address, alone or among others: `heph
/// auth status //auth:child` lists `//auth:child` derived or not, where a
/// package matcher lists only the roots under it.
fn names_address(m: &Matcher, addr: &Addr) -> bool {
    match m {
        Matcher::Addr(a) => a == addr,
        Matcher::Or(ms) => ms.iter().any(|m| names_address(m, addr)),
        _ => false,
    }
}

/// The line under `status`'s table counting the derived credentials it left
/// out, and naming those that are not ok (the exit counts them); `None`
/// when it left none out.
fn hidden_note(hidden: &[Row]) -> Option<String> {
    let n = hidden.len();
    if n == 0 {
        return None;
    }
    let not_ok: Vec<&str> = hidden
        .iter()
        .filter(|r| r.state != State::Ok)
        .map(|r| r.addr.as_str())
        .collect();
    let (noun, them) = if n == 1 {
        ("credential", "it")
    } else {
        ("credentials", "them")
    };
    let failing = if not_ok.is_empty() {
        String::new()
    } else {
        format!(" ({} not ok: {})", not_ok.len(), not_ok.join(", "))
    };
    Some(format!(
        "{n} derived {noun} not shown{failing}; `--all` lists {them}\n"
    ))
}

/// `login`'s line, without `--all`, counting the derived credentials it did
/// not check (it cannot say which are stale without checking them); `None`
/// when there were none.
fn skipped_note(skipped: usize) -> Option<String> {
    let (noun, them) = match skipped {
        0 => return None,
        1 => ("credential", "it"),
        _ => ("credentials", "them"),
    };
    Some(format!(
        "{skipped} derived {noun} not checked; `--all` signs in to {them} too"
    ))
}

/// What `status` prints on stdout: [`render_status`] of the listed rows,
/// then [`hidden_note`].
fn render_listing(listing: &Listing, complete: bool) -> anyhow::Result<String> {
    let Some(note) = hidden_note(&listing.hidden) else {
        return render_status(&listing.shown, complete);
    };
    // Nothing listed is not "no credentials here": the note says what is.
    if listing.shown.is_empty() {
        return Ok(note);
    }
    let mut out = render_status(&listing.shown, complete)?;
    out.push('\n');
    out.push_str(&note);
    Ok(out)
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
    // Each state's session once, numbered in order of first use, with the
    // credentials that use it.
    let mut sessions: Vec<(&StatusSignInView, Vec<&str>)> = Vec::new();
    for r in rows {
        // A source that signs in itself has no `login` argv, and still needs
        // the command.
        let tail = match (&r.needs_plugin, r.state, &r.reason) {
            (Some(plugin), _, _) => {
                format!("add the `{plugin}` plugin to `plugins:` in `.hephconfig`")
            }
            (None, State::Ok, _) => match (r.material, &r.expires_at) {
                (Some(Checked::Held), Some(at)) => format!("held, expires {at}"),
                // The store refuses material with no expiry; said anyway.
                (Some(Checked::Held), None) => "held".to_owned(),
                (Some(Checked::NotChecked) | None, _) => "not checked".to_owned(),
                (Some(Checked::DependsOnParent), _) => format!(
                    "not checked: the key depends on {}, which `status` does not acquire",
                    r.parents.join(", ")
                ),
            },
            (None, State::NeedsSignIn, Some(reason)) => {
                format!(
                    "{}; run: heph auth login {}",
                    escape_control(reason),
                    r.addr
                )
            }
            (None, State::NeedsSignIn, None) => {
                format!("run: heph auth login {}", r.addr)
            }
            (None, State::Unavailable, _) => String::new(),
        };
        writeln!(
            out,
            "{:<widest$}  {:<14} {:<24} {tail}",
            r.addr,
            r.state.label(),
            r.source
        )
        .context("render the status table")?;
        if let Some(why) = &r.sign_in_error {
            writeln!(
                out,
                "  sign-in state could not be read: {}",
                escape_control(why)
            )
            .context("render the status table")?;
        }
        if let Some(sign_in) = &r.sign_in {
            let number = match sessions.iter().position(|(s, _)| s.state == sign_in.state) {
                Some(i) => i,
                None => {
                    sessions.push((sign_in, Vec::new()));
                    sessions.len().saturating_sub(1)
                }
            };
            if let Some((_, users)) = sessions.get_mut(number) {
                users.push(&r.addr);
            }
            writeln!(out, "  {}", sign_in.render_own(&r.addr, number + 1))
                .context("render the status table")?;
        }
    }
    if !sessions.is_empty() {
        out.push_str("\nsign-in sessions:\n");
        // "in this listing", always: a state is per user, so credentials
        // outside the selection, or in another checkout, may share it, and
        // logging any of them out signs out every one. No listing can say
        // it is all of them, the unnarrowed one included.
        for (i, (session, users)) in sessions.iter().enumerate() {
            writeln!(
                out,
                "  {}. {}\n     used by {} (in this listing)",
                i + 1,
                session.render_session(),
                users.join(", ")
            )
            .context("render the status table")?;
        }
    }
    // Once, under the table: what an unchecked `ok` does and does not say.
    if rows
        .iter()
        .any(|r| r.state == State::Ok && r.material != Some(Checked::Held))
    {
        out.push_str(
            "\nnot checked: status does not run the source, so an ended session still reads ok\n\
             `heph auth login <addr>` runs it, and signs in again if the session has ended\n",
        );
    }
    Ok(out)
}

/// The exit of `status`: non-zero unless every row is ok, so a caller can
/// branch on the exit status and only then parse to learn what to run. Every
/// row counts, the ones `--all` would add included.
fn status_verdict(listing: &Listing) -> anyhow::Result<()> {
    let not_ok = listing.all().filter(|r| r.state != State::Ok).count();
    if not_ok > 0 {
        anyhow::bail!(
            "{not_ok} of {} credentials are not available here — `heph auth explain <addr>` says \
             why",
            listing.shown.len() + listing.hidden.len()
        );
    }
    Ok(())
}

/// The credential's row, [`Row::derived`] included.
async fn row_for(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
) -> Row {
    let mut row = row_state(engine, rs, addr, def).await;
    row.derived = credential_is_derived(engine, rs, addr, def).await;
    row
}

/// Whether the credential at `addr` is **derived**: some source of it names
/// another credential — its own `credentials = [...]`, or a target source
/// naming a credential (delegation) or a producer target whose dependency
/// closure uses credentials (the ones its key folds in). A credential that
/// is not derived is a **root**: `heph auth status` and `heph auth login`
/// without `--all` handle only roots.
///
/// *Any* source, not the one the chain would choose: which source applies is
/// decided per host when a run walks the chain, and what is listed must not
/// depend on it. Judged from the declarations, never from the credential
/// store, and nothing is acquired. A producer whose closure cannot be
/// resolved counts as not derived: a credential is never hidden because it
/// could not be judged.
async fn credential_is_derived(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    def: &CredentialDef,
) -> bool {
    for src in &def.sources {
        if !src.credentials.is_empty() {
            return true;
        }
        let Some(target) = src
            .target()
            .and_then(|t| hmodel::htaddr::parse_addr_with_base(t, &addr.package).ok())
        else {
            continue;
        };
        if matches!(
            Arc::clone(engine).get_spec(rs.clone(), &target).await,
            Ok(s) if s.driver == DRIVER_NAME
        ) {
            return true;
        }
        match engine.producer_closure_credentials(rs, &target).await {
            Ok(refs) if !refs.is_empty() => return true,
            Ok(_) => {}
            Err(err) => {
                tracing::debug!(%addr, producer = %target, error = %format!("{err:#}"), "the producer's credentials could not be listed; counted as not derived");
            }
        }
    }
    false
}

/// The credential's row, with `derived` false: [`row_for`] sets it.
async fn row_state(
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
            derived: false,
            state: State::Unavailable,
            source: def
                .sources
                .first()
                .map_or_else(|| "—".to_string(), |s| s.label()),
            expires_at: None,
            material: None,
            parents: Vec::new(),
            login: Vec::new(),
            needs_plugin: err
                .downcast_ref::<PresenterPluginMissing>()
                .map(|m| m.plugin.clone()),
            reason: None,
            sign_in: None,
            sign_in_error: None,
        };
    }
    let walk = match engine.walk_chain(rs, addr, def).await {
        Ok(walk) => walk,
        // A probe that did not answer: no source is chosen past it, and no
        // sign-in is offered for a tool that is slow rather than signed out.
        Err(err) => {
            return Row {
                addr: addr.format(),
                derived: false,
                state: State::Unavailable,
                source: err
                    .downcast_ref::<crate::engine::credential::ProbeTimedOut>()
                    .map_or_else(|| "—".to_string(), |t| t.source.clone()),
                expires_at: None,
                material: None,
                parents: Vec::new(),
                login: Vec::new(),
                needs_plugin: None,
                reason: None,
                sign_in: None,
                sign_in_error: None,
            };
        }
    };
    let chosen = walk.iter().find(|s| s.skipped.is_none());
    match chosen {
        Some(step) => {
            let src = def.sources.get(step.index);
            // Keyed as a run keys it, a parent's key computed from its
            // declaration. Status deliberately acquires nothing, so material
            // the store holds under another key, or under one known only by
            // acquiring (a target source, a parent keyed on what acquiring
            // it yields), reads as depending on those parents rather than as
            // a guessed hit.
            let found = match src {
                Some(s) => cached_hit(engine, rs, addr, def, s).await,
                None => StoreLookup::Nothing,
            };
            let (material, expires_at, parents) = match found {
                StoreLookup::Hit(hit) => (
                    Checked::Held,
                    hit.material.expires_at.and_then(rfc3339),
                    Vec::new(),
                ),
                StoreLookup::Nothing => (Checked::NotChecked, None, Vec::new()),
                StoreLookup::DependsOn { parents } => (
                    Checked::DependsOnParent,
                    None,
                    parents.iter().map(Addr::format).collect(),
                ),
            };
            let (sign_in, sign_in_error) = match src {
                Some(src) => sign_in_view(engine, rs, addr, src).await,
                None => (None, None),
            };
            Row {
                addr: addr.format(),
                derived: false,
                state: State::Ok,
                source: step.label.clone(),
                expires_at,
                material: Some(material),
                parents,
                login: Vec::new(),
                needs_plugin: None,
                reason: None,
                sign_in,
                sign_in_error,
            }
        }
        None => {
            let repairable = walk
                .iter()
                .filter_map(|s| def.sources.get(s.index).map(|src| (s, src)))
                .find(|(s, src)| {
                    // Known: the walk asked before it said so.
                    s.sign_in_repairs && engine.known_sign_in(src) || !source_login(src).is_empty()
                });
            match repairable {
                Some((step, src)) => {
                    // Signed in and still not applying (a session that
                    // ended): what it last signed in to says which.
                    let (sign_in, sign_in_error) = sign_in_view(engine, rs, addr, src).await;
                    Row {
                        addr: addr.format(),
                        derived: false,
                        state: State::NeedsSignIn,
                        source: step.label.clone(),
                        expires_at: None,
                        material: None,
                        parents: Vec::new(),
                        login: source_login(src).to_vec(),
                        needs_plugin: None,
                        reason: step.skipped.clone(),
                        sign_in,
                        sign_in_error,
                    }
                }
                None => Row {
                    addr: addr.format(),
                    derived: false,
                    state: State::Unavailable,
                    source: walk
                        .first()
                        .map(|s| s.label.clone())
                        .unwrap_or_else(|| "—".to_string()),
                    expires_at: None,
                    material: None,
                    parents: Vec::new(),
                    login: Vec::new(),
                    needs_plugin: None,
                    // `heph auth explain` gives every source's.
                    reason: None,
                    sign_in: None,
                    sign_in_error: None,
                },
            }
        }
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
    let present = def
        .sources
        .get(index)
        .with_context(|| format!("{addr} has no source {}", index + 1))
        .and_then(|source| def.presentation_for(source));
    let plan = match present {
        Ok(present) => engine
            .predict_refresh(addr, present, &material, acquired_at)
            .await
            .context("rendering the presentation to predict its refresh"),
        Err(e) => Err(e),
    };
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
    /// The material kind it yields (`keypair`, `bearer`, `id_token`, `basic`,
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
    let mut steps = Vec::with_capacity(walk.len());
    for s in &walk {
        let source = def
            .sources
            .get(s.index)
            .with_context(|| format!("{addr} has no source {}", s.index + 1))?;
        let kinds = engine
            .source_kinds(rs, addr, def, source)
            .await
            .with_context(|| format!("{addr}: source {} ({})", s.index + 1, s.label))?;
        let (yields_fields, yields_at_acquire) = match &kinds.yields {
            Yield::Fields(f) | Yield::Files(f) => (f.iter().cloned().collect(), false),
            Yield::Deferred => (Vec::new(), true),
        };
        steps.push(ExplainStep {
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
        });
    }
    Ok(steps)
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
        with_derived: args.all,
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
    /// `--all`: under [`Wanted::All`], derived credentials too
    /// ([`credential_is_derived`]), after the roots. Without it, only roots.
    with_derived: bool,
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

/// How one sign-in ended. An open enum in `--json` (docs/JSON_OUTPUT.md):
/// a variant may be added, and a consumer accepts one it does not know. A
/// decoder of it, should one appear, needs a `#[serde(other)]` variant.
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
        with_derived,
        fail_fast,
        out,
    } = job;
    let terminal = terminal.unwrap_or_else(|| Arc::new(CliTerminal::new(&ctx)));
    let rs = request_state(&engine, &ctx);
    let gaps = crate::engine::Gaps::new("//...");
    // Derived credentials left out without `--all`.
    let mut skipped_derived = 0usize;
    let creds = match wanted {
        Wanted::One(addr) => {
            let spec = Arc::clone(&engine).get_spec(rs.clone(), &addr).await?;
            if spec.driver != DRIVER_NAME {
                return Err(
                    not_a_credential(&engine, &rs, &addr, &spec.driver, AuthVerb::Login).await,
                );
            }
            vec![(addr, parse_for_fetch(&spec)?)]
        }
        Wanted::All(m) => {
            let discovery = crate::engine::Discovery::keep_going_unless(fail_fast, &gaps);
            let all = credentials_matching(&engine, &rs, &m, discovery).await?;
            // Roots first, each group by address: a derived credential's
            // sign-in check acquires its parents, so it is judged once they
            // were signed in to.
            let mut roots = Vec::with_capacity(all.len());
            let mut derived = Vec::new();
            for (addr, def) in all {
                if credential_is_derived(&engine, &rs, &addr, &def).await {
                    derived.push((addr, def));
                } else {
                    roots.push((addr, def));
                }
            }
            if with_derived {
                roots.extend(derived);
            } else {
                skipped_derived = derived.len();
            }
            roots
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
    // signed in, so seven credentials on one sign-in session find it fresh — but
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
    // Credentials a sign-in did not repair ([`SignedInAndStillFails`]): the
    // same, each kept and returned once every credential was tried.
    let mut still_fails: Vec<anyhow::Error> = Vec::new();
    // Whether `--fail-fast` stopped the walk before every credential was
    // tried.
    let mut stopped = false;
    'creds: for (addr, def) in &creds {
        let walk = engine.walk_chain(&rs, addr, def).await?;
        let chosen = walk.iter().position(|s| s.skipped.is_none());
        // Sources the probe found *stale*: the ones it skipped before reaching
        // the chosen one. Running a login for a source that already works would
        // re-open a browser for nothing — and a cloud CLI's two independent logins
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
        //
        // The chosen source, when it has a sign-in: once that sign-in runs
        // below, the source is judged again, and `login` fails if it still
        // does not work. Exiting 0 there would send the next run's failure
        // straight back to `heph auth login`, a loop.
        let mut rejudge: Option<(usize, &SourceDecl)> = None;
        let mut chosen_signed_in = false;
        if let Some(step) = chosen.and_then(|i| walk.get(i))
            && let Some(src) = def.sources.get(step.index)
            // Known: the walk that chose it asked.
            && engine.known_sign_in(src)
        {
            rejudge = Some((step.index, src));
            if flags.force {
                engine.forget_credential(addr)?;
                due.push(step.index);
            } else if flags.rechoose && signs_in_itself(&engine, &rs, src).await? {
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
                chooses |= signs_in_itself(&engine, &rs, src).await?;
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
            if let Some(sign_in) = engine.source_sign_in(&rs, src).await? {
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
                        chosen_signed_in |= rejudge.is_some_and(|(i, _)| i == index);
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
                            stopped = true;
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
                // Run here or above, the sign-in ran this invocation.
                chosen_signed_in |= rejudge.is_some_and(|(i, _)| i == index);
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
        if chosen_signed_in && let Some((_, src)) = rejudge {
            let still = match engine.acquire_credential_usable(&rs, addr, def).await {
                Ok(Ok(_)) => None,
                Ok(Err(lapsed)) => Some(anyhow::Error::new(*lapsed)),
                Err(e) => Some(e),
            };
            if let Some(e) = still {
                still_fails.push(e.context(SignedInAndStillFails {
                    credential: addr.clone(),
                    source: src.label(),
                }));
                if fail_fast {
                    stopped = true;
                    break 'creds;
                }
            }
        }
    }
    if ran == 0 && unavailable.is_empty() && gaps.is_empty() {
        let which = if skipped_derived == 0 {
            "declared"
        } else {
            "root"
        };
        say(
            &ctx,
            json,
            &format!(
                "checked every {which} credential: each works here, so there is nothing to sign \
                 in to"
            ),
        )
        .await?;
    }
    if let Some(note) = skipped_note(skipped_derived) {
        say(&ctx, json, &note).await?;
    }
    // Closed only when every credential was tried (D10): a walk with gaps,
    // or a `--fail-fast` stop, leaves it open.
    if let Some(list) = list
        && gaps.is_empty()
        && !stopped
    {
        let cancelled = || rs.ctoken().is_cancelled();
        list.finish(&cancelled)?;
    }
    crate::commands::errors::require_complete_selection(&gaps)?;
    login_failures(still_fails, unavailable)
}

/// `login`'s failures once every credential was tried: none is `Ok`, one
/// is itself, several are one [`MultiError`](hcore::hmemoizer::MultiError)
/// whose members each keep their typed frames.
fn login_failures(
    mut still_fails: Vec<anyhow::Error>,
    unavailable: Vec<ChoiceUnavailable>,
) -> anyhow::Result<()> {
    if !unavailable.is_empty() {
        still_fails.push(ChoicesUnavailable(unavailable).into());
    }
    if still_fails.len() > 1 {
        return Err(hcore::hmemoizer::MultiError(still_fails).into());
    }
    match still_fails.pop() {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Whether `src` signs in itself (and so may make choices).
async fn signs_in_itself(
    engine: &Engine,
    rs: &crate::engine::request_state::RequestState,
    src: &SourceDecl,
) -> anyhow::Result<bool> {
    Ok(engine.sign_in_decl(rs, src).await?.is_some())
}

/// The `heph auth` command a refusal is for: what it can act on differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AuthVerb {
    /// Acts on a credential one of whose sources signs in.
    Login,
    /// Acts on any credential.
    Logout,
}

/// `heph auth login` or `logout` named a target that is not a credential.
/// Refused, naming the credentials the target reaches, so the refusal says
/// which addresses the command does act on.
#[derive(Debug)]
pub struct NotACredential {
    /// The target named.
    pub addr: Addr,
    /// Its driver.
    pub driver: String,
    /// What it reaches, in the order the walk meets them; `Err` when its own
    /// definition could not be resolved.
    pub uses: Result<Vec<Reached>, anyhow::Error>,
}

/// One credential a target reaches, directly or through a credential's
/// source: one the source needs (`credentials`), the one it delegates to,
/// or one its producer target uses.
#[derive(Debug)]
pub struct Reached {
    /// 0 for a credential the target names itself, one more per source
    /// between them.
    pub depth: usize,
    /// The source, of the credential one level up, that needs this one;
    /// `None` at depth 0.
    pub via: Option<String>,
    /// Where `via` sits: the index, in the walk's list, of the credential
    /// one level up, and the index of that source among its sources; `None`
    /// at depth 0.
    pub under: Option<(usize, usize)>,
    pub addr: Addr,
    pub what: ReachedAs,
}

/// What the walk found at a [`Reached`] address.
#[derive(Debug)]
pub enum ReachedAs {
    /// A credential: `signs_in` when one of its sources has a sign-in, so
    /// `heph auth login` acts on it; `sources`, how many it declares.
    Credential { signs_in: bool, sources: usize },
    /// Listed above: not walked again.
    Repeat,
    /// Deeper than the walk goes.
    TooDeep,
    /// Named as a credential, and a target of another driver.
    NotACredential { driver: String },
    /// Its declaration could not be resolved.
    Unresolved(anyhow::Error),
    /// The producer target `via` names, at this address: its definition,
    /// and so the credentials it uses, could not be resolved.
    ProducerUnresolved(anyhow::Error),
}

/// How deep [`credentials_reached`] walks, in credentials.
const REACH_DEPTH: usize = 8;

/// The source a credential [`credentials_reached`] meets sits under: its
/// label, the index of its credential in the walk's list, and its index
/// among that credential's sources. `None` at depth 0.
type Under = Option<(String, usize, usize)>;

impl std::fmt::Display for NotACredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is a `{}` target, not a credential",
            self.addr, self.driver
        )?;
        let reached = match &self.uses {
            Ok(reached) if reached.is_empty() => return f.write_str(", and uses no credentials"),
            Ok(reached) => reached,
            Err(e) => return write!(f, "\n  the credentials it uses could not be listed: {e:#}"),
        };
        for r in reached {
            let indent = "  ".repeat(r.depth + 1);
            let (via, addr) = (r.via.as_deref().unwrap_or_default(), &r.addr);
            let lead = match &r.via {
                Some(via) => format!("whose source {via} uses {addr}"),
                None => format!("it uses {addr}"),
            };
            match &r.what {
                ReachedAs::Credential { signs_in: true, .. } => {
                    write!(f, "\n{indent}{lead}, which signs in")
                }
                ReachedAs::Credential {
                    signs_in: false, ..
                } => {
                    write!(f, "\n{indent}{lead}, which has no sign-in of its own")
                }
                ReachedAs::Repeat => write!(f, "\n{indent}{lead} (above)"),
                ReachedAs::TooDeep => write!(f, "\n{indent}{lead} (not walked further)"),
                ReachedAs::NotACredential { driver } => {
                    write!(f, "\n{indent}{lead}, a `{driver}` target, not a credential")
                }
                ReachedAs::Unresolved(e) => {
                    write!(f, "\n{indent}{lead}, which could not be resolved: {e:#}")
                }
                ReachedAs::ProducerUnresolved(e) => write!(
                    f,
                    "\n{indent}whose source {via}: the credentials {addr} uses could not be \
                     listed: {e:#}"
                ),
            }?;
        }
        Ok(())
    }
}

impl std::error::Error for NotACredential {}

impl NotACredential {
    /// The credentials reached, each once, in walk order: every one, or
    /// only those that sign in.
    fn credentials(&self, signing_in: bool) -> Vec<&Addr> {
        let Ok(reached) = &self.uses else {
            return Vec::new();
        };
        reached
            .iter()
            .filter_map(|r| match r.what {
                ReachedAs::Credential { signs_in, .. } if signs_in || !signing_in => Some(&r.addr),
                _ => None,
            })
            .collect()
    }

    /// The credentials reached that are not derived under another one
    /// reached, in walk order: those with a source under which the walk met
    /// no credential. Logging these out drops every other one, since a
    /// credential made from another is dropped with it. All of them when
    /// none qualifies (they need each other, in a loop).
    fn roots(&self) -> Vec<&Addr> {
        let Ok(reached) = &self.uses else {
            return Vec::new();
        };
        // The (credential, source) pairs under which a credential sits.
        let covered: std::collections::HashSet<(usize, usize)> = reached
            .iter()
            .filter(|r| matches!(r.what, ReachedAs::Credential { .. } | ReachedAs::Repeat))
            .filter_map(|r| r.under)
            .collect();
        let roots: Vec<&Addr> = reached
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match r.what {
                ReachedAs::Credential { sources, .. }
                    if sources == 0 || (0..sources).any(|s| !covered.contains(&(i, s))) =>
                {
                    Some(&r.addr)
                }
                _ => None,
            })
            .collect();
        if roots.is_empty() {
            self.credentials(false)
        } else {
            roots
        }
    }

    /// What to run instead: for `login`, each credential reached that signs
    /// in; for `logout`, the ones every other is derived under, at once.
    fn hints(&self, verb: AuthVerb) -> Vec<hcore::diagnostic::Hint> {
        use hcore::diagnostic::{Hint, HintKind};
        match verb {
            AuthVerb::Login => {
                let signing = self.credentials(true);
                if signing.is_empty() && !self.credentials(false).is_empty() {
                    return vec![Hint::new(
                        HintKind::Other,
                        "none of them signs in: `heph auth status` says whether each applies here",
                    )];
                }
                signing
                    .into_iter()
                    .map(|a| Hint::new(HintKind::Other, format!("run `heph auth login {a}`")))
                    .collect()
            }
            AuthVerb::Logout => {
                let roots = self.roots();
                if roots.is_empty() {
                    return Vec::new();
                }
                let addrs: Vec<String> = roots.iter().map(|a| a.format()).collect();
                vec![Hint::new(
                    HintKind::Other,
                    format!("run `heph auth logout {}`", addrs.join(" ")),
                )]
            }
        }
    }
}

/// The refusal of `verb` on `addr`, a `driver` target: [`NotACredential`],
/// with what to run instead as its hints. Resolves specs and definitions
/// only: it builds and acquires nothing.
async fn not_a_credential(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
    driver: &str,
    verb: AuthVerb,
) -> anyhow::Error {
    let refusal = NotACredential {
        addr: addr.clone(),
        driver: driver.to_owned(),
        uses: credentials_reached(engine, rs, addr).await,
    };
    let hints = refusal.hints(verb);
    let e = anyhow::Error::new(refusal);
    if hints.is_empty() {
        e
    } else {
        e.context(hplugin::diagnostic::HintFrame(hints))
    }
}

/// The credentials `addr` (not a credential) reaches: the ones it names, then
/// under each, depth first, the ones each of its sources needs — the
/// source's own `credentials`, the credential a target source delegates to,
/// and the ones a producer target's dependency closure uses (its own and
/// its deps', transitively, sorted by address). From the parsed references and
/// declarations; each address is walked once, so a loop ends, and no deeper
/// than [`REACH_DEPTH`].
async fn credentials_reached(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
) -> anyhow::Result<Vec<Reached>> {
    let named = credential_refs(engine, rs, addr).await?;
    // Targets and credentials already walked.
    let mut seen: std::collections::HashSet<Addr> = std::collections::HashSet::new();
    seen.insert(addr.clone());
    // Producers already walked, with the credentials each names: a second
    // credential made by one lists them again, as repeats.
    let mut producers: std::collections::HashMap<Addr, Vec<Addr>> =
        std::collections::HashMap::new();
    let mut out = Vec::new();
    // Depth first in declaration order: the stack holds the next one last.
    // Each with the source it sits under (its label, the index of its
    // credential in `out`, its index among that credential's sources), and
    // the error of a producer that did not resolve, said in place.
    let mut stack: Vec<(usize, Under, Addr, Option<anyhow::Error>)> = named
        .into_iter()
        .rev()
        .map(|a| (0, None, a, None))
        .collect();
    while let Some((depth, via, cred, failed)) = stack.pop() {
        let reached = |what| Reached {
            depth,
            via: via.as_ref().map(|(label, ..)| label.clone()),
            under: via.as_ref().map(|&(_, cred, src)| (cred, src)),
            addr: cred.clone(),
            what,
        };
        if let Some(e) = failed {
            out.push(reached(ReachedAs::ProducerUnresolved(e)));
            continue;
        }
        if !seen.insert(cred.clone()) {
            out.push(reached(ReachedAs::Repeat));
            continue;
        }
        if depth >= REACH_DEPTH {
            out.push(reached(ReachedAs::TooDeep));
            continue;
        }
        let spec = match Arc::clone(engine).get_spec(rs.clone(), &cred).await {
            Ok(spec) => spec,
            Err(e) => {
                out.push(reached(ReachedAs::Unresolved(e)));
                continue;
            }
        };
        if spec.driver != DRIVER_NAME {
            out.push(reached(ReachedAs::NotACredential {
                driver: spec.driver.clone(),
            }));
            continue;
        }
        let def = match parse_for_fetch(&spec) {
            Ok(def) => def,
            Err(e) => {
                out.push(reached(ReachedAs::Unresolved(e)));
                continue;
            }
        };
        let mut signs_in = false;
        for source in &def.sources {
            if engine.has_sign_in(rs, source).await? {
                signs_in = true;
                break;
            }
        }
        let index = out.len();
        out.push(reached(ReachedAs::Credential {
            signs_in,
            sources: def.sources.len(),
        }));
        // Each source's credentials: an address to walk, or a producer whose
        // definition did not resolve, said where it sits.
        let mut under: Vec<(Under, Addr, Option<anyhow::Error>)> = Vec::new();
        for (i, src) in def.sources.iter().enumerate() {
            let at = || Some((src.label(), index, i));
            let parse = |raw: &str| hmodel::htaddr::parse_addr_with_base(raw, &cred.package);
            for raw in &src.credentials {
                // An address that does not parse is the acquire's to report.
                if let Ok(a) = parse(raw) {
                    under.push((at(), a, None));
                }
            }
            let Some(target) = src.target().and_then(|t| parse(t).ok()) else {
                continue;
            };
            let delegates = matches!(
                Arc::clone(engine).get_spec(rs.clone(), &target).await,
                Ok(s) if s.driver == DRIVER_NAME
            );
            if delegates {
                under.push((at(), target, None));
            } else if let Some(refs) = producers.get(&target) {
                under.extend(refs.iter().map(|a| (at(), a.clone(), None)));
            } else if seen.insert(target.clone()) {
                // A producer: the credentials its dependency closure uses,
                // as its key folds them.
                match engine.producer_closure_credentials(rs, &target).await {
                    Ok(refs) => {
                        under.extend(refs.iter().map(|a| (at(), a.clone(), None)));
                        producers.insert(target, refs);
                    }
                    Err(e) => under.push((at(), target, Some(e))),
                }
            }
        }
        stack.extend(
            under
                .into_iter()
                .rev()
                .map(|(at, a, failed)| (depth + 1, at, a, failed)),
        );
    }
    Ok(out)
}

/// The credentials a target names, in declaration order: its definition's
/// credential references.
async fn credential_refs(
    engine: &Arc<Engine>,
    rs: &Arc<crate::engine::request_state::RequestState>,
    addr: &Addr,
) -> anyhow::Result<Vec<Addr>> {
    let def = Arc::clone(engine).get_def(rs.clone(), addr).await?;
    Ok(def
        .target_def
        .inputs
        .iter()
        .filter(|i| crate::engine::credential::is_credential_input(i))
        .map(|i| i.r#ref.r#ref.clone())
        .collect())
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
/// reading another `TOOL_CONFIG`, signs in to something else.
#[derive(Debug, PartialEq, Eq, Hash)]
struct LoginKey {
    argv: Vec<String>,
    /// The runner's address, resolved: `:runner` in two packages is two.
    runner: Option<Addr>,
    env: Vec<(String, String)>,
    /// The tools argv[0] is looked up in, resolved: `:cloud` in two packages is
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
    /// The credential store's directory: emptied with `--all`; with
    /// credentials named, the directory their entries were removed from.
    #[serde(serialize_with = "output::ser::path")]
    cleared: std::path::PathBuf,
    /// The root of the sign-in states, emptied with `--all`: per user, so a
    /// sign-out covers every checkout. Present even when nothing was there.
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
    /// With credentials named, one element per credential, in the order
    /// named; empty with `--all`.
    credentials: Vec<LoggedOutView>,
}

/// One credential `heph auth logout` named.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct LoggedOutView {
    /// The credential's address.
    addr: String,
    /// How many entries the credential store held for it, under any source
    /// or parent identity, and no longer does.
    forgotten: usize,
    /// The credentials derived under it (whose source, or whose source's
    /// producer target, consumed it, directly or through another) whose
    /// entries were forgotten with it, in address order; empty when none.
    derived: Vec<DerivedView>,
    /// One element per source of it that signs in itself, in chain order;
    /// empty when none does.
    signed_out: Vec<SignOutView>,
}

/// A credential whose entries a logout forgot because it was derived under
/// the one named.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct DerivedView {
    /// The derived credential's address.
    addr: String,
    /// How many of its entries were derived under the one named, and are
    /// gone.
    forgotten: usize,
}

/// One sign-in state a credential's logout removed.
#[derive(Debug, Clone, serde::Serialize, output::Shape)]
pub struct SignOutView {
    /// The source, as `heph auth status` names it.
    source: String,
    /// The state's directory, now gone. A state is a session, per user: every
    /// credential that signs in through it, in every checkout, is signed out
    /// with it.
    #[serde(serialize_with = "output::ser::path")]
    state: std::path::PathBuf,
    /// Whether this logout signed it out.
    outcome: SignOutOutcome,
}

/// What a logout found at one sign-in state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, output::Shape)]
#[serde(rename_all = "snake_case")]
pub enum SignOutOutcome {
    /// It was there, and this logout removed it (once, for every credential
    /// named that shares it).
    SignedOut,
    /// Nothing was there: signed out already.
    NotSignedIn,
}

/// What `heph auth logout` forgets: `None` for `--all`, else the addresses
/// named. Naming neither is refused by the parser, never taken to mean
/// everything.
fn logout_scope(args: &LogoutArgs) -> Option<&[String]> {
    (!args.all).then_some(args.addrs.as_slice())
}

/// The credentials named, relative to `cwp`, each once, in the order named.
fn credential_addrs(raw: &[String], cwp: &hmodel::htpkg::PkgBuf) -> anyhow::Result<Vec<Addr>> {
    let mut addrs: Vec<Addr> = Vec::with_capacity(raw.len());
    for raw in raw {
        let addr = hmodel::htaddr::parse_addr_with_base(raw, cwp)
            .with_context(|| format!("parsing the credential address {raw:?}"))?;
        if !addrs.contains(&addr) {
            addrs.push(addr);
        }
    }
    Ok(addrs)
}

async fn logout(
    args: &LogoutArgs,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    // Before the engine: an address that does not parse is refused without
    // touching anything.
    let scope = match logout_scope(args) {
        Some(raw) => Some(credential_addrs(raw, &get_cwp()?)?),
        None => None,
    };
    let (engine, _shutdown) = bootstrap::new_lenient_engine(global, session)?;
    let Some(addrs) = scope else {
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
        return writeln!(std::io::stdout(), "{out}").context("printing the cleared store");
    };
    // Each line as it happens, so a credential that fails part way leaves
    // what was done before it said. Under `--json` the document is a record,
    // which cannot be left open as a list is (docs/JSON_OUTPUT.md): a failure
    // prints none, and the lines of what was done go to stderr instead.
    let json = args.out.enabled();
    let mut held = Vec::new();
    let signed_out = sign_out_of_with(&engine, &addrs, &mut |line| {
        if json {
            held.push(line.to_owned());
            return Ok(());
        }
        writeln!(std::io::stdout(), "{line}").context("printing what was forgotten")
    })
    .await;
    let record = match signed_out {
        Ok(record) => record,
        Err(e) => {
            let mut stderr = std::io::stderr().lock();
            for line in &held {
                // Best-effort, as any diagnostic: the error is what counts.
                drop(writeln!(stderr, "{line}"));
            }
            return Err(e);
        }
    };
    if json {
        return args.out.record(&record, &output::never_cancelled);
    }
    if let Some(note) = signed_out_note(&record) {
        writeln!(std::io::stdout(), "{note}").context("printing what was forgotten")?;
    }
    Ok(())
}

/// [`sign_out_of_with`], returning the lines a human reads beside the
/// record.
#[cfg(test)]
async fn sign_out_of(
    engine: &Arc<Engine>,
    addrs: &[Addr],
) -> anyhow::Result<(LogoutRecord, Vec<String>)> {
    let mut lines = Vec::new();
    let record = sign_out_of_with(engine, addrs, &mut |line: &str| {
        lines.push(line.to_owned());
        Ok(())
    })
    .await?;
    Ok((record, lines))
}

/// Said once after a targeted logout's lines when it removed a sign-in
/// state, as `--all` says it once.
fn signed_out_note(record: &LogoutRecord) -> Option<&'static str> {
    record
        .credentials
        .iter()
        .flat_map(|c| &c.signed_out)
        .any(|s| s.outcome == SignOutOutcome::SignedOut)
        .then_some(
            "sign-in states are per user: every credential that signs in through one of these \
             is signed out too, in every checkout",
        )
}

/// The lines a logout hands on: once one cannot be written (stdout closed),
/// none more is, and the first error waits until the work is done.
struct LogoutLines<'a> {
    on_line: &'a mut (dyn FnMut(&str) -> anyhow::Result<()> + Send),
    failed: Option<anyhow::Error>,
}

impl LogoutLines<'_> {
    fn say(&mut self, line: &str) {
        if self.failed.is_none()
            && let Err(e) = (self.on_line)(line)
        {
            self.failed = Some(e);
        }
    }
}

/// Forget each of `addrs`, in both tiers, then sign out of the sign-in state
/// of each of its sources that signs in itself, each under its lock. Every
/// credential is resolved first, so an address that is no credential
/// forgets nothing. A state two of them share is removed once. Returns the
/// record, and hands `on_line` each line a human reads as soon as what it
/// says is done, so a credential that fails part way leaves what was done
/// before it said. A line `on_line` fails to write stops the lines, not
/// the logout: its error is returned once every credential is done.
async fn sign_out_of_with(
    engine: &Arc<Engine>,
    addrs: &[Addr],
    on_line: &mut (dyn FnMut(&str) -> anyhow::Result<()> + Send),
) -> anyhow::Result<LogoutRecord> {
    let mut lines = LogoutLines {
        on_line,
        failed: None,
    };
    let record = sign_out_of_lines(engine, addrs, &mut lines).await?;
    match lines.failed {
        Some(e) => Err(e),
        None => Ok(record),
    }
}

/// [`sign_out_of_with`]'s work, each line through `lines`.
async fn sign_out_of_lines(
    engine: &Arc<Engine>,
    addrs: &[Addr],
    lines: &mut LogoutLines<'_>,
) -> anyhow::Result<LogoutRecord> {
    let rs = engine.new_state();
    let mut creds = Vec::with_capacity(addrs.len());
    for addr in addrs {
        let spec = Arc::clone(engine).get_spec(rs.clone(), addr).await?;
        if spec.driver != DRIVER_NAME {
            return Err(not_a_credential(engine, &rs, addr, &spec.driver, AuthVerb::Logout).await);
        }
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        let mut states = Vec::new();
        for src in &def.sources {
            if let Some(sign_in) = engine
                .source_sign_in(&rs, src)
                .await
                .with_context(|| format!("credential {addr} via {}", src.label()))?
            {
                states.push((src.label(), sign_in.state));
            }
        }
        creds.push((addr, states));
    }

    let sign_in_root = engine.sign_in_root()?;
    // States already handled, by digest: what was found, and the credential
    // that found it.
    let mut done: std::collections::HashMap<String, (SignOutOutcome, &Addr)> =
        std::collections::HashMap::new();
    let mut views = Vec::with_capacity(creds.len());
    for (addr, states) in creds {
        let forgot = engine.forget_credential(addr)?;
        let forgotten = forgot.entries;
        let derived: Vec<DerivedView> = forgot
            .derived
            .into_iter()
            .map(|(addr, forgotten)| DerivedView { addr, forgotten })
            .collect();
        lines.say(&forgot_line(addr, forgotten, &derived, !states.is_empty()));
        let mut signed_out = Vec::with_capacity(states.len());
        for (source, state) in states {
            let dir = state.dir().display();
            let outcome = if let Some(&(outcome, first)) = done.get(state.digest()) {
                lines.say(&format!(
                    "{addr}: {source} signs in through the same state as {first} ({dir})"
                ));
                outcome
            } else {
                let digest = state.digest().to_owned();
                let removed = engine
                    .logout_sign_in_state(&rs, &state, move || {
                        // Best-effort, as any diagnostic: the wait goes on
                        // regardless.
                        drop(writeln!(
                            std::io::stderr(),
                            "waiting for a sign-in in progress to finish (state {digest})"
                        ));
                    })
                    .await?;
                let outcome = if removed {
                    // What that means is said once, after every line.
                    lines.say(&format!("{addr}: signed out of {source} ({dir})"));
                    SignOutOutcome::SignedOut
                } else {
                    lines.say(&format!("{addr}: {source} was not signed in ({dir})"));
                    SignOutOutcome::NotSignedIn
                };
                done.insert(state.digest().to_owned(), (outcome, addr));
                outcome
            };
            signed_out.push(SignOutView {
                source,
                state: state.dir().to_path_buf(),
                outcome,
            });
        }
        views.push(LoggedOutView {
            addr: addr.format(),
            forgotten,
            derived,
            signed_out,
        });
    }
    Ok(LogoutRecord {
        cleared: crate::engine::CredentialStore::new(&engine.home)
            .root()
            .to_path_buf(),
        state: sign_in_root,
        credentials: views,
    })
}

/// `//x: forgot 1 cached entry`, then what was derived under it:
/// `, and 2 derived from it (//a, //b)`. With nothing forgotten,
/// `//x: nothing cached`, and `, and no sign-in state to remove` when no
/// source of it keeps one (one that does has a line of its own after this).
fn forgot_line(addr: &Addr, forgotten: usize, derived: &[DerivedView], has_state: bool) -> String {
    if forgotten == 0 && derived.is_empty() {
        return if has_state {
            format!("{addr}: nothing cached")
        } else {
            format!("{addr}: nothing cached, and no sign-in state to remove")
        };
    }
    let entries = |n: usize| if n == 1 { "entry" } else { "entries" };
    let line = format!("{addr}: forgot {forgotten} cached {}", entries(forgotten));
    if derived.is_empty() {
        return line;
    }
    let n: usize = derived.iter().map(|d| d.forgotten).sum();
    let names: Vec<&str> = derived.iter().map(|d| d.addr.as_str()).collect();
    format!("{line}, and {n} derived from it ({})", names.join(", "))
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
            credentials: Vec::new(),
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

/// `heph auth status`'s row for the credential at `addr`: its line of the
/// table (with the note under it, when the row needs one) and its `--json`
/// element. The command without its selection, terminal or exit code, for
/// tests that drive an engine end to end.
pub async fn status_row(
    engine: &Arc<Engine>,
    addr: &Addr,
) -> anyhow::Result<(String, serde_json::Value)> {
    let rs = engine.new_state();
    let spec = Arc::clone(engine).get_spec(rs.clone(), addr).await?;
    let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
    let row = row_for(engine, &rs, addr, &def).await;
    Ok((
        render_status(std::slice::from_ref(&row), true)?,
        serde_json::to_value(&row).context("serialize the status row")?,
    ))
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
        run_status_with(engine, json, false).await
    }

    /// [`run_status`], with `--all` when `all`.
    async fn run_status_with(engine: Arc<Engine>, json: bool, all: bool) -> anyhow::Result<()> {
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let args = StatusArgs {
            matcher: None,
            all,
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
    /// (`fixture.helper` is `fixture`'s) names the `.hephconfig` entry to add, as `run`
    /// does, never the registry's bare "no registered plugin provides". The
    /// source applies, so only the missing plugin can fail it.
    #[tokio::test]
    async fn explain_names_the_plugin_a_presentation_needs() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let engine = presenting_engine(
            root.path(),
            vec![("//auth:token", vec![env_source("PATH")])],
            &fixture_helper(),
        )?;
        for json in [false, true] {
            let err = run_explain(Arc::clone(&engine), json)
                .await
                .expect_err("fixture is not configured");
            let missing = hcore::hmemoizer::find::<PresenterPluginMissing>(&err)
                .unwrap_or_else(|| panic!("a typed PresenterPluginMissing: {err:#}"));
            assert_eq!(missing.component, "fixture.helper");
            assert_eq!(missing.plugin, "fixture");
            let msg = format!("{err:#}");
            assert!(msg.contains("`plugins:` in `.hephconfig`"), "{msg}");
            assert!(!msg.contains("no registered plugin provides"), "{msg}");
        }
        Ok(())
    }

    /// A helper presentation: `fixture`'s presenter, which the test engine
    /// does not configure.
    fn fixture_helper() -> Value {
        Value::Map(
            [(
                "helper".to_string(),
                Value::Map(
                    [
                        ("presenter".to_string(), s("fixture.helper")),
                        (
                            "registries".to_string(),
                            Value::List(vec![s("registry.example")]),
                        ),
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
            &fixture_helper(),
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
        assert_eq!(row.needs_plugin.as_deref(), Some("fixture"));
        assert_eq!(row.source, "env(PATH)");
        assert!(row.login.is_empty(), "no sign-in repairs a missing plugin");

        let v = serde_json::to_value(&row)?;
        assert_eq!(v["state"], "unavailable");
        assert_eq!(v["needs_plugin"], "fixture");
        let table = render_status(std::slice::from_ref(&row), true)?;
        assert!(
            table.contains("add the `fixture` plugin to `plugins:` in `.hephconfig`"),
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
            with_derived: false,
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

    /// A choice by somebody that a plugin has a word for and heph hasn't.
    #[test]
    fn a_choice_of_unknown_origin_is_shown() {
        let chosen = Chosen {
            value: "ops".to_owned(),
            from: ChoiceFrom::Other,
        };
        let views = selection_views(&[("role".to_owned(), chosen)]);
        let mut parts = Vec::new();
        push_selections(&mut parts, &views, "//auth:x");
        assert_eq!(
            parts,
            ["role ops (origin unknown; change with heph auth login --rechoose //auth:x)"]
        );
        let json = serde_json::to_value(&views).expect("json");
        assert_eq!(json[0]["from"], "other");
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

    /// A bare `logout` is a usage error (exit 2) naming both forms, the
    /// address and `--all`; credentials and `--all` together are clap's
    /// conflict; each named credential is forgotten once.
    #[test]
    fn bare_logout_says_to_name_a_credential_or_pass_all() {
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            logout: LogoutArgs,
        }
        let parse = |argv: &[&str]| <Cli as clap::Parser>::try_parse_from(argv).map(|c| c.logout);
        let e = parse(&["logout"]).err().expect("nothing named");
        assert_eq!(
            e.kind(),
            clap::error::ErrorKind::MissingRequiredArgument,
            "{e}"
        );
        assert_eq!(e.exit_code(), 2, "{e}");
        let msg = e.to_string();
        assert!(msg.contains("<TARGET_ADDRESS|--all>"), "{msg}");
        assert!(
            logout_scope(&parse(&["logout", "--all"]).expect("parses")).is_none(),
            "--all is everything"
        );
        let e = parse(&["logout", "//auth:a", "--all"])
            .err()
            .expect("a conflict");
        assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{e}");
        let args = parse(&["logout", "//auth:a", "//auth:b", "//auth:a"]).expect("parses");
        let raw = logout_scope(&args).expect("not --all");
        let named = credential_addrs(raw, &PkgBuf::from("")).expect("addresses");
        assert_eq!(
            named.iter().map(Addr::format).collect::<Vec<_>>(),
            ["//auth:a", "//auth:b"]
        );
    }

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        let mut cloud = row("//auth:cloud", State::NeedsSignIn, "exec(cloud)");
        cloud.expires_at = Some("2026-09-08T15:41:00+00:00".to_string());
        cloud.login = vec![vec!["cloud".to_string()]];
        cloud.sign_in = Some(StatusSignInView {
            subject: "account 1".into(),
            selections: vec![SelectionView {
                id: "role".into(),
                value: "dev".into(),
                from: ChoiceFromView::Stored,
            }],
            session_expires: Some("2026-09-08T15:41:00+00:00".into()),
            refreshable: true,
            state: "/home/.heph/auth-state/0".into(),
            unchosen: vec!["region".into()],
            session: "session s1".into(),
            token_expires: Some("2026-09-08T10:41:00+00:00".into()),
            shared_with: vec!["//auth:b".into()],
        });
        output::check_keys(&cloud)?;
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
            credentials: vec![LoggedOutView {
                addr: "//auth:cloud".into(),
                forgotten: 2,
                derived: vec![DerivedView {
                    addr: "//auth:cluster".into(),
                    forgotten: 1,
                }],
                signed_out: vec![SignOutView {
                    source: "fake.account".into(),
                    state: "/home/.heph/auth-state/0".into(),
                    outcome: SignOutOutcome::SignedOut,
                }],
            }],
        })?;
        output::check_keys(&LoginRecord {
            addr: "//auth:cloud".into(),
            source: "fake.account".into(),
            outcome: LoginOutcome::ChoiceUnavailable,
            ran: vec![vec!["cloud".into()]],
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
                token_expires: Some("2026-09-08T10:41:00+00:00".into()),
            }),
            choice_unavailable: Some(ChoiceUnavailableView {
                addr: "//auth:cloud".into(),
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
        // Fails until its sign-in has run, as an expired session does.
        let run = format!(
            r#"if [ -e '{m}' ]; then echo '{{"t":"tok"}}'; else echo 'session expired' >&2; exit 1; fi"#,
            m = marker.display()
        );
        let expired = installed_exec_source(&run, &marker);
        run_login(credential_engine(root.path(), vec![expired])?).await?;
        assert!(marker.exists(), "the chosen source's sign-in ran");
        Ok(())
    }

    /// A sign-in that does not repair the chosen source fails `login`, so it
    /// cannot report success and send the next run back to it: the board's
    /// "login after a sign-in must not loop".
    #[tokio::test]
    async fn login_fails_when_the_chosen_source_still_fails_after_its_sign_in() -> anyhow::Result<()>
    {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let broken = installed_exec_source("echo 'session expired' >&2; exit 1", &marker);
        let e = run_login(credential_engine(root.path(), vec![broken])?)
            .await
            .expect_err("the source still fails after its sign-in");
        assert!(marker.exists(), "the chosen source's sign-in ran");
        assert_signed_in_and_still_fails(&e, &token());
        Ok(())
    }

    /// `e` is login's failure after signing in to `addr` did not repair it:
    /// typed, offering its own hint and no sign-in of `addr` again.
    fn assert_signed_in_and_still_fails(e: &anyhow::Error, addr: &Addr) {
        let still = hcore::hmemoizer::find::<SignedInAndStillFails>(e)
            .unwrap_or_else(|| panic!("a typed SignedInAndStillFails: {e:#}"));
        assert_eq!(still.credential, *addr, "{e:#}");
        let hints = crate::engine::chain_hints(e);
        assert!(hints.contains(&still.hint()), "{hints:?}");
        let again = format!("run `heph auth login {addr}`");
        assert!(
            hints.iter().all(|h| h.text != again),
            "no sign-in of {addr} again: {hints:?}"
        );
    }

    /// `login --all` is its own flag on `login`, and naming a credential
    /// with it is clap's conflict; `status --all` parses beside a matcher.
    #[test]
    fn login_all_conflicts_with_an_address() {
        #[derive(clap::Parser)]
        struct Login {
            #[command(flatten)]
            login: LoginArgs,
        }
        #[derive(clap::Parser)]
        struct Status {
            #[command(flatten)]
            status: StatusArgs,
        }
        let login = |argv: &[&str]| <Login as clap::Parser>::try_parse_from(argv).map(|c| c.login);
        let e = login(&["login", "--all", "//x:y"])
            .err()
            .expect("an address and --all");
        assert_eq!(e.kind(), clap::error::ErrorKind::ArgumentConflict, "{e}");
        let all = login(&["login", "--all"]).expect("--all alone");
        assert!(all.all && all.addr.is_none());
        assert!(!login(&["login"]).expect("bare").all);
        let status = <Status as clap::Parser>::try_parse_from(["status", "--all", "//auth/..."])
            .expect("--all and a matcher")
            .status;
        assert!(status.all);
        assert_eq!(status.matcher.as_deref(), Some("//auth/..."));
    }

    /// Which credentials are derived, from their declarations: a source
    /// naming credentials, a target source delegating to a credential, a
    /// producer whose closure uses one; and which are roots: a plain source,
    /// a producer using none. Any source counts, not only the first.
    #[tokio::test]
    async fn derived_is_any_source_naming_another_credential() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = consumers_engine_with(
            root.path(),
            vec![
                ("//auth:plain", vec![env_source("VALUE")]),
                (
                    "//auth:needs",
                    vec![env_source_needing("VALUE", "//auth:plain")],
                ),
                (
                    "//auth:second",
                    vec![
                        env_source("VALUE"),
                        env_source_needing("VALUE", "//auth:plain"),
                    ],
                ),
                ("//auth:delegates", vec![s("//auth:plain")]),
                ("//auth:delegates_rel", vec![s(":plain")]),
                ("//auth:made", vec![s("//tools:_made")]),
                ("//auth:made_deep", vec![s("//tools:_outer")]),
                ("//auth:made_plain", vec![s("//tools:_plain")]),
            ],
            &[
                ("//tools:_made", &["//auth:plain"]),
                ("//tools:_outer", &[]),
                ("//tools:_plain", &[]),
            ],
            &[("//tools:_outer", &["//tools:_made"])],
        )?;
        let rs = engine.new_state();
        let creds = credentials_matching(
            &engine,
            &rs,
            &Matcher::PackagePrefix(PkgBuf::from("")),
            crate::engine::Discovery::KeepGoing(crate::engine::Gaps::new("//...")),
        )
        .await?;
        let mut got = Vec::new();
        for (addr, def) in &creds {
            got.push((
                addr.format(),
                credential_is_derived(&engine, &rs, addr, def).await,
            ));
        }
        let want = [
            ("//auth:delegates", true),
            ("//auth:delegates_rel", true),
            ("//auth:made", true),
            ("//auth:made_deep", true),
            ("//auth:made_plain", false),
            ("//auth:needs", true),
            ("//auth:plain", false),
            ("//auth:second", true),
        ];
        let got: Vec<(&str, bool)> = got.iter().map(|(a, d)| (a.as_str(), *d)).collect();
        assert_eq!(got, want);
        Ok(())
    }

    /// The parent/child/control workspace for `login`: each one's source is
    /// stale until its sign-in leaves its marker, and the child's names the
    /// parent. Returns the engine and the markers, in that order.
    fn stale_family(
        root: &std::path::Path,
    ) -> anyhow::Result<(Arc<Engine>, [std::path::PathBuf; 3])> {
        let marker = |name: &str| root.join(format!("{name}-signed-in"));
        let markers = [marker("parent"), marker("child"), marker("control")];
        let stale_until = |m: &std::path::Path| {
            let run = format!(
                r#"if [ -e '{m}' ]; then echo '{{"t":"tok"}}'; else echo 'session expired' >&2; exit 1; fi"#,
                m = m.display()
            );
            installed_exec_source(&run, m)
        };
        let [parent, child, control] = &markers;
        let child_source = match stale_until(child) {
            Value::Map(mut m) => {
                m.insert(
                    "credentials".to_string(),
                    Value::List(vec![s("//auth:parent")]),
                );
                Value::Map(m)
            }
            other => other,
        };
        let engine = credentials_engine(
            root,
            vec![
                ("//auth:parent", vec![stale_until(parent)]),
                ("//auth:child", vec![child_source]),
                ("//auth:control", vec![stale_until(control)]),
            ],
        )?;
        Ok((engine, markers))
    }

    async fn login_everything(engine: Arc<Engine>, with_derived: bool) -> anyhow::Result<()> {
        let mut job = login_job(
            Wanted::All(Matcher::PackagePrefix(PkgBuf::from(""))),
            LoginFlags::default(),
            false,
        );
        job.with_derived = with_derived;
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            login_body(engine, job, ctx, None)
        })
        .await
    }

    /// The user's ask, for `login`: with no address it signs in to stale
    /// root credentials only, and says how many derived ones it did not
    /// check; `--all` signs in to the derived ones too, after the roots, so
    /// the child is judged once its parent works.
    #[tokio::test]
    async fn login_signs_in_to_root_credentials_unless_all() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let (engine, [parent, child, control]) = stale_family(root.path())?;
        login_everything(engine, false).await?;
        assert!(parent.exists(), "the stale root //auth:parent signed in");
        assert!(control.exists(), "the stale root //auth:control signed in");
        assert!(!child.exists(), "the derived //auth:child was not checked");
        assert_eq!(
            skipped_note(1).as_deref(),
            Some("1 derived credential not checked; `--all` signs in to it too")
        );
        assert_eq!(
            skipped_note(2).as_deref(),
            Some("2 derived credentials not checked; `--all` signs in to them too")
        );
        assert_eq!(skipped_note(0), None);

        let root = tempfile::tempdir()?;
        let (engine, markers) = stale_family(root.path())?;
        login_everything(engine, true).await?;
        for m in &markers {
            assert!(m.exists(), "{} signed in", m.display());
        }

        // Named, a derived credential is signed in to without `--all`.
        let root = tempfile::tempdir()?;
        let (engine, [parent, child, control]) = stale_family(root.path())?;
        std::fs::write(&parent, "")?;
        let job = login_job(
            Wanted::One(hmodel::htaddr::parse_addr("//auth:child")?),
            LoginFlags::default(),
            false,
        );
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            login_body(engine, job, ctx, None)
        })
        .await?;
        assert!(child.exists(), "the named derived credential signed in");
        assert!(!control.exists(), "only the one named");
        Ok(())
    }

    /// A credential its sign-in did not repair does not stop `login`: the
    /// next credential is still signed in, the `--json` list is closed, and
    /// the command fails once every credential was tried.
    #[tokio::test]
    async fn login_goes_on_past_a_credential_its_sign_in_did_not_repair() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let a_marker = root.path().join("a-signed-in");
        let b_marker = root.path().join("b-signed-in");
        let broken = installed_exec_source("echo 'session expired' >&2; exit 1", &a_marker);
        let run = format!(
            r#"if [ -e '{m}' ]; then echo '{{"t":"tok"}}'; else echo 'session expired' >&2; exit 1; fi"#,
            m = b_marker.display()
        );
        let expired = installed_exec_source(&run, &b_marker);
        let engine = credentials_engine(
            root.path(),
            vec![("//auth:a", vec![broken]), ("//auth:b", vec![expired])],
        )?;
        let doc = root.path().join("login.json");
        let mut job = login_job(
            Wanted::All(Matcher::PackagePrefix(PkgBuf::from(""))),
            LoginFlags::default(),
            true,
        );
        job.out.write_to("--json-out", &doc)?;
        let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
        let session = Arc::new(SessionSlot::new());
        let sink = LogSink::new_direct_with(Arc::clone(&session));
        let e = run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
            login_body(engine, job, ctx, None)
        })
        .await
        .expect_err("//auth:a still fails after its sign-in");
        assert_signed_in_and_still_fails(&e, &hmodel::htaddr::parse_addr("//auth:a")?);
        assert!(a_marker.exists(), "//auth:a's sign-in ran");
        assert!(b_marker.exists(), "//auth:b was still signed in");
        let doc: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&doc)?).context("the --json list is closed")?;
        let mut addrs: Vec<&str> = doc
            .as_array()
            .expect("a list")
            .iter()
            .map(|r| r["addr"].as_str().unwrap_or_default())
            .collect();
        addrs.sort_unstable();
        assert_eq!(addrs, ["//auth:a", "//auth:b"], "{doc:#}");
        Ok(())
    }

    /// The other half of that bug: a source can exit 0 and hand back material
    /// that has already expired (seen from a cloud CLI's config helper, cause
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

    /// A source that still hands back expired material after its sign-in
    /// fails `login` with the lapse.
    #[tokio::test]
    async fn login_fails_when_the_chosen_source_still_hands_back_expired_material()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let marker = root.path().join("signed-in");
        let mut src = match installed_exec_source(r#"printf '{"t":"tok","e":"1"}'"#, &marker) {
            Value::Map(m) => m,
            other => panic!("a source is a map, got {other:?}"),
        };
        src.insert("expires".to_string(), s("e"));
        let e = run_login(credential_engine(root.path(), vec![Value::Map(src)])?)
            .await
            .expect_err("the material is still expired after the sign-in");
        assert!(marker.exists(), "the chosen source's sign-in ran");
        assert_signed_in_and_still_fails(&e, &token());
        let lapsed = hcore::hmemoizer::find::<crate::engine::credential::CredentialLapsed>(&e)
            .unwrap_or_else(|| panic!("the lapse is the cause: {e:#}"));
        assert_eq!(lapsed.credential, token());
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
    /// reading another `TOOL_CONFIG` from its command's would sign in to a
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

    /// `login --force` over every credential: one shared sign-in (one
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
                        "TOOL_CONFIG",
                        "${workspace}/a",
                    )],
                ),
                (
                    "//auth:f",
                    vec![with_source_env(
                        counting_exec_source(working, &by_env),
                        "TOOL_CONFIG",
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
            derived: false,
            state,
            source: source.to_string(),
            expires_at: None,
            material: None,
            parents: Vec::new(),
            login: vec![],
            needs_plugin: None,
            reason: None,
            sign_in: None,
            sign_in_error: None,
        }
    }

    /// The table is what it was before it moved behind the TUI, byte for byte.
    #[test]
    fn the_status_table_renders_unchanged() -> anyhow::Result<()> {
        let mut cloud = row("//auth:cloud", State::NeedsSignIn, "exec(cloud)");
        cloud.login = vec![vec![
            "cloud".to_string(),
            "auth".to_string(),
            "login".to_string(),
        ]];
        let mut tok = row("//auth:tok", State::Ok, "env(CI_TOKEN)");
        tok.expires_at = Some("2026-09-08T15:41:00+00:00".to_string());
        tok.material = Some(Checked::Held);
        let ci = row("//ci:x", State::Unavailable, "oidc(fixture_ci)");
        let rows = [cloud, tok, ci];

        assert_eq!(
            render_status(&rows, true)?,
            "//auth:cloud  needs sign-in  exec(cloud)              run: heph auth login //auth:cloud\n\
             //auth:tok    ok             env(CI_TOKEN)            held, expires 2026-09-08T15:41:00+00:00\n\
             //ci:x        unavailable    oidc(fixture_ci)         \n"
        );

        // Piped, one element per line; absent fields stay absent.
        assert_eq!(
            status_json_text(&rows, true),
            "[\n\
             {\"addr\":\"//auth:cloud\",\"state\":\"needs_sign_in\",\"source\":\"exec(cloud)\",\"derived\":false,\"login\":[[\"cloud\",\"auth\",\"login\"]]},\n\
             {\"addr\":\"//auth:tok\",\"state\":\"ok\",\"source\":\"env(CI_TOKEN)\",\"derived\":false,\"expires_at\":\"2026-09-08T15:41:00+00:00\",\"material\":\"held\"},\n\
             {\"addr\":\"//ci:x\",\"state\":\"unavailable\",\"source\":\"oidc(fixture_ci)\",\"derived\":false}\n\
             ]\n"
        );
        Ok(())
    }

    /// The case the user hit: a CLI whose login had ended handed back expired
    /// material, and `status` said `ok`. `status` still runs no source, so an
    /// `ok` it holds no material for says it was not checked — on its row,
    /// in a line under the table, and as `material` in `--json` — and one
    /// whose material the store holds says until when.
    #[tokio::test]
    async fn status_says_whether_an_ok_was_checked() -> anyhow::Result<()> {
        async fn only_row(engine: &Arc<Engine>) -> anyhow::Result<Row> {
            let rs = engine.new_state();
            let creds = credentials_matching(
                engine,
                &rs,
                &Matcher::PackagePrefix(PkgBuf::from("")),
                crate::engine::Discovery::KeepGoing(crate::engine::Gaps::new("//...")),
            )
            .await?;
            let [(addr, def)] = creds.as_slice() else {
                anyhow::bail!("one credential, got {}", creds.len());
            };
            Ok(row_for(engine, &rs, addr, def).await)
        }

        let root = tempfile::tempdir()?;
        let present = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        let make = || stored_engine(root.path(), &present);
        let engine = make()?;

        // Nothing held: the probe passed, and that is all.
        let row = only_row(&engine).await?;
        assert_eq!(row.state, State::Ok);
        assert_eq!(row.material, Some(Checked::NotChecked));
        assert_eq!(row.expires_at, None);
        let table = render_status(std::slice::from_ref(&row), true)?;
        assert_eq!(
            table,
            "//auth:token  ok             exec(sh)                 not checked\n\
             \n\
             not checked: status does not run the source, so an ended session still reads ok\n\
             `heph auth login <addr>` runs it, and signs in again if the session has ended\n"
        );
        let v = serde_json::to_value(&row)?;
        assert_eq!(v["material"], "not_checked", "{v}");
        assert!(v.get("expires_at").is_none(), "{v}");

        // Material a run left in the store, an hour from now: held, until
        // then, and no footnote.
        let (expires_at, _) = acquired_elsewhere(make).await?;
        let row = only_row(&engine).await?;
        assert_eq!(row.material, Some(Checked::Held));
        let at = rfc3339(expires_at).expect("a timestamp");
        assert_eq!(row.expires_at.as_deref(), Some(at.as_str()));
        let table = render_status(std::slice::from_ref(&row), true)?;
        assert_eq!(
            table,
            format!("//auth:token  ok             exec(sh)                 held, expires {at}\n")
        );
        let v = serde_json::to_value(&row)?;
        assert_eq!(v["material"], "held", "{v}");

        // A held row beside a not-checked one: the footnote once, under the
        // whole table.
        let mut unchecked = self::row("//auth:zz", State::Ok, "env(ZZ)");
        unchecked.material = Some(Checked::NotChecked);
        let table = render_status(&[row, unchecked], true)?;
        assert_eq!(table.matches("not checked:").count(), 1, "{table}");
        assert!(
            table.contains("held, expires ") && table.ends_with("if the session has ended\n"),
            "{table}"
        );

        // The held entry, once it has expired, is no longer held: the row
        // reads not checked, with no expiry.
        engine.advance_wall_clock(std::time::Duration::from_secs(2 * 3600));
        let row = only_row(&engine).await?;
        assert_eq!(
            (row.material, row.expires_at.as_deref()),
            (Some(Checked::NotChecked), None)
        );

        // Not `ok`: no `material` at all.
        let root = tempfile::tempdir()?;
        let unset = credential_engine(
            root.path(),
            vec![env_source("HEPH_AUTH_TEST_CERTAINLY_UNSET_TOKEN")],
        )?;
        let row = only_row(&unset).await?;
        assert_ne!(row.state, State::Ok);
        assert!(serde_json::to_value(&row)?.get("material").is_none());
        Ok(())
    }

    /// A source that needs credentials of its own is keyed under their keys,
    /// each computed from its declaration: its stored entry is found and
    /// reads `held`. One whose key is known only by acquiring, a target
    /// source, reads `depends_on_parent` with what it depends on, even when
    /// the store holds its material: status acquires nothing, so it never
    /// guesses a hit.
    #[tokio::test]
    async fn status_finds_a_derived_entry_and_never_guesses_one_keyed_by_acquiring()
    -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let present = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        let needs_base = match stored_exec_source() {
            Value::Map(mut m) => {
                m.insert(
                    "credentials".to_string(),
                    Value::List(vec![s("//auth:base")]),
                );
                Value::Map(m)
            }
            other => other,
        };
        let engine = presenting_engine_with(
            root.path(),
            vec![
                ("//auth:base", vec![stored_exec_source()]),
                ("//auth:needs", vec![needs_base]),
                ("//auth:kube", vec![s("//auth:base")]),
            ],
            &present,
            Some("1h"),
        )?;
        let rs = engine.new_state();
        for a in ["//auth:base", "//auth:needs", "//auth:kube"] {
            engine
                .acquire_credential(
                    &rs,
                    &hmodel::htaddr::parse_addr(a)?,
                    &crate::engine::credential::Chain::root(),
                )
                .await?;
        }
        assert_eq!(
            sign_in::stored(&engine)?,
            ["//auth:base", "//auth:kube", "//auth:needs"],
            "every one held"
        );
        let rs = engine.new_state();
        let creds = credentials_matching(
            &engine,
            &rs,
            &Matcher::PackagePrefix(PkgBuf::from("")),
            crate::engine::Discovery::KeepGoing(crate::engine::Gaps::new("//...")),
        )
        .await?;
        let mut rows = Vec::new();
        for (addr, def) in &creds {
            rows.push(row_for(&engine, &rs, addr, def).await);
        }
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.addr.as_str(),
                    r.state,
                    r.material,
                    r.expires_at.is_some(),
                    r.parents.clone(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("//auth:base", State::Ok, Some(Checked::Held), true, vec![]),
                (
                    "//auth:kube",
                    State::Ok,
                    Some(Checked::DependsOnParent),
                    false,
                    vec!["//auth:base".to_owned()]
                ),
                ("//auth:needs", State::Ok, Some(Checked::Held), true, vec![]),
            ]
        );
        let kube = rows
            .iter()
            .find(|r| r.addr == "//auth:kube")
            .expect("the kube row");
        assert_eq!(
            render_status(std::slice::from_ref(kube), true)?,
            "//auth:kube  ok             target(//auth:base)      not checked: the key depends on \
             //auth:base, which `status` does not acquire\n\
             \n\
             not checked: status does not run the source, so an ended session still reads ok\n\
             `heph auth login <addr>` runs it, and signs in again if the session has ended\n"
        );
        let v = serde_json::to_value(kube)?;
        assert_eq!(v["material"], "depends_on_parent", "{v}");
        assert_eq!(v["parents"], serde_json::json!(["//auth:base"]), "{v}");
        let needs = serde_json::to_value(rows.last().expect("rows"))?;
        assert!(needs.get("parents").is_none(), "{needs}");
        Ok(())
    }

    /// An `env(var)` source that names `cred`: what makes its credential
    /// derived.
    fn env_source_needing(var: &str, cred: &str) -> Value {
        Value::Map(
            [
                ("kind".to_string(), s("env")),
                ("names".to_string(), Value::List(vec![s(var)])),
                ("credentials".to_string(), Value::List(vec![s(cred)])),
            ]
            .into(),
        )
    }

    /// `status`'s listing of every credential in `engine` under `m`.
    async fn listing_of(engine: &Arc<Engine>, m: &Matcher, all: bool) -> anyhow::Result<Listing> {
        let rs = engine.new_state();
        let creds = credentials_matching(
            engine,
            &rs,
            m,
            crate::engine::Discovery::KeepGoing(crate::engine::Gaps::new("//...")),
        )
        .await?;
        Ok(status_rows(engine, &rs, &creds, m, all).await)
    }

    fn addrs(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.addr.as_str()).collect()
    }

    /// The user's ask: `status` lists root credentials, and a line under the
    /// table counts the derived ones it leaves out; `--all` lists every one,
    /// each saying in `--json` whether it is derived; a credential named by
    /// its address is listed derived or not.
    #[tokio::test]
    async fn status_lists_root_credentials_unless_all() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let engine = credentials_engine(
            root.path(),
            vec![
                ("//auth:parent", vec![env_source("PATH")]),
                (
                    "//auth:child",
                    vec![env_source_needing("PATH", "//auth:parent")],
                ),
                ("//auth:control", vec![env_source("PATH")]),
            ],
        )?;
        let everything = Matcher::PackagePrefix(PkgBuf::from(""));

        let listing = listing_of(&engine, &everything, false).await?;
        assert_eq!(addrs(&listing.shown), ["//auth:control", "//auth:parent"]);
        assert_eq!(addrs(&listing.hidden), ["//auth:child"]);
        assert_eq!(
            render_listing(&listing, true)?,
            "//auth:control  ok             env(PATH)                not checked\n\
             //auth:parent   ok             env(PATH)                not checked\n\
             \n\
             not checked: status does not run the source, so an ended session still reads ok\n\
             `heph auth login <addr>` runs it, and signs in again if the session has ended\n\
             \n\
             1 derived credential not shown; `--all` lists it\n"
        );
        status_verdict(&listing)?;
        run_status(Arc::clone(&engine), false).await?;

        let listing = listing_of(&engine, &everything, true).await?;
        assert_eq!(
            addrs(&listing.shown),
            ["//auth:child", "//auth:control", "//auth:parent"]
        );
        assert!(listing.hidden.is_empty());
        assert!(!render_listing(&listing, true)?.contains("not shown"));
        let derived: Vec<(String, serde_json::Value)> = listing
            .shown
            .iter()
            .map(|r| Ok((r.addr.clone(), serde_json::to_value(r)?["derived"].clone())))
            .collect::<anyhow::Result<_>>()?;
        assert_eq!(
            derived,
            [
                ("//auth:child".to_owned(), serde_json::json!(true)),
                ("//auth:control".to_owned(), serde_json::json!(false)),
                ("//auth:parent".to_owned(), serde_json::json!(false)),
            ]
        );

        // Named by its address, through the command line's own matcher: the
        // derived credential is listed without `--all`.
        let named = crate::commands::utils::resolve_matcher(
            &Some("//auth:child".to_owned()),
            &None,
            &None,
            &PkgBuf::from(""),
            true,
        )?;
        let listing = listing_of(&engine, &named, false).await?;
        assert_eq!(addrs(&listing.shown), ["//auth:child"]);
        assert!(listing.hidden.is_empty());
        Ok(())
    }

    /// A derived credential that is not ok still fails the exit when it is
    /// not listed, and the line under the table names it: otherwise a broken
    /// derived credential would be silent.
    #[tokio::test]
    async fn status_names_a_hidden_derived_credential_that_is_not_ok() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let make = || {
            credentials_engine(
                root.path(),
                vec![
                    ("//auth:parent", vec![env_source("PATH")]),
                    (
                        "//auth:child",
                        vec![env_source_needing(
                            "HEPH_AUTH_TEST_CERTAINLY_UNSET_TOKEN",
                            "//auth:parent",
                        )],
                    ),
                    ("//auth:control", vec![env_source("PATH")]),
                ],
            )
        };
        let listing =
            listing_of(&make()?, &Matcher::PackagePrefix(PkgBuf::from("")), false).await?;
        assert_eq!(addrs(&listing.hidden), ["//auth:child"]);
        assert_eq!(
            listing.hidden.first().map(|r| r.state),
            Some(State::Unavailable)
        );
        assert!(
            render_listing(&listing, true)?.ends_with(
                "\n1 derived credential not shown (1 not ok: //auth:child); `--all` lists it\n"
            ),
            "{}",
            render_listing(&listing, true)?
        );
        for json in [false, true] {
            let err = run_status(make()?, json)
                .await
                .expect_err("the hidden credential is not ok");
            assert!(
                err.to_string().contains("1 of 3 credentials"),
                "json={json}: {err:#}"
            );
            run_status_with(make()?, json, true)
                .await
                .expect_err("listed, it still fails");
        }
        Ok(())
    }

    /// Only derived credentials under the matcher: nothing listed is not
    /// "no credentials here", and the counts read in the plural.
    #[test]
    fn status_with_only_derived_credentials_says_so() -> anyhow::Result<()> {
        let mut a = row("//auth:a", State::Ok, "env(A)");
        a.derived = true;
        let mut b = row("//auth:b", State::NeedsSignIn, "exec(b)");
        b.derived = true;
        let listing = Listing {
            shown: Vec::new(),
            hidden: vec![a, b],
        };
        assert_eq!(
            render_listing(&listing, true)?,
            "2 derived credentials not shown (1 not ok: //auth:b); `--all` lists them\n"
        );
        assert_eq!(
            render_listing(&Listing::default(), true)?,
            "no `credential` targets in this workspace\n"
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
                source: "exec(ci)".to_string(),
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
             2. exec(ci) from host PATH  applies here\n                            \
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
             {\"index\":1,\"source\":\"exec(ci)\",\"chosen\":true,\"hint\":\"\",\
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
                ("run".to_string(), Value::List(vec![s("cli")])),
            ]
            .into();
            m.extend(extra.into_iter().map(|(k, v)| (k.to_string(), v)));
            SourceDecl::parse(&Value::Map(m.into_iter().collect()))
        };
        let host = exec(vec![])?;
        let local = exec(vec![("runner", s("local"))])?;
        let tools = exec(vec![("tools", Value::List(vec![s("//tools:cli")]))])?;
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
             1. exec(cli) from host PATH applies here\n                            \
             yields a kind known at acquire\n  \
             2. exec(cli from //tools:cli) skipped: x\n                            → h\n                            \
             yields a kind known at acquire\n  \
             3. exec(cli)                skipped: x\n                            → h\n                            \
             yields a kind known at acquire\n"
        );
        Ok(())
    }

    #[test]
    fn a_status_row_serializes_the_fix_as_data_not_prose() {
        let row = Row {
            addr: "//auth:cloud".to_string(),
            derived: false,
            state: State::NeedsSignIn,
            source: "exec(cloud)".to_string(),
            expires_at: None,
            material: None,
            parents: Vec::new(),
            login: vec![vec![
                "cloud".to_string(),
                "auth".to_string(),
                "login".to_string(),
            ]],
            needs_plugin: None,
            reason: None,
            sign_in: None,
            sign_in_error: None,
        };
        let v: serde_json::Value = serde_json::to_value(&row).expect("serialize");
        assert_eq!(v["state"], "needs_sign_in");
        assert_eq!(v["login"][0][0], "cloud");
        // Absent rather than null: a consumer branches on presence.
        assert!(v.get("expires_at").is_none());
    }

    #[test]
    fn an_ok_row_carries_an_absolute_expiry() {
        let row = Row {
            addr: "//auth:cloud".to_string(),
            derived: false,
            state: State::Ok,
            source: "exec(cloud)".to_string(),
            expires_at: Some("2026-09-08T15:41:00+00:00".to_string()),
            material: Some(Checked::Held),
            parents: Vec::new(),
            login: vec![],
            needs_plugin: None,
            reason: None,
            sign_in: None,
            sign_in_error: None,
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

    /// A session's clause over every combination a source can report: the
    /// token's expiry known or not, renewable or not (an expired token that
    /// cannot be renewed is still only its expiry: status does not judge
    /// it), and the session's end known or not. The token's expiry is never
    /// called the session's end.
    #[test]
    fn a_session_renders_each_expiry_and_renewal() {
        let state = std::path::Path::new("/s/abc");
        let past = "1970-01-01T00:00:01Z";
        let future = "2030-01-01T00:00:00Z";
        for (token, refreshable, session, want) in [
            (
                Some(future),
                true,
                None,
                "token expires 2030-01-01T00:00:00Z, renewed on use; session end unknown; state /s/abc",
            ),
            (
                Some(future),
                false,
                None,
                "token expires 2030-01-01T00:00:00Z; session end unknown; state /s/abc",
            ),
            (
                Some(past),
                false,
                None,
                "token expires 1970-01-01T00:00:01Z; session end unknown; state /s/abc",
            ),
            (
                Some(past),
                true,
                Some(future),
                "token expires 1970-01-01T00:00:01Z, renewed on use; session ends \
                 2030-01-01T00:00:00Z; state /s/abc",
            ),
            (
                None,
                true,
                None,
                "token renewed on use; session end unknown; state /s/abc",
            ),
            (None, false, None, "session end unknown; state /s/abc"),
            (
                None,
                false,
                Some(future),
                "session ends 2030-01-01T00:00:00Z; state /s/abc",
            ),
            (
                None,
                false,
                Some("2030\u{1b}[2J"),
                "session ends 2030\\u{1b}[2J; state /s/abc",
            ),
        ] {
            assert_eq!(
                render_session(token, session, refreshable, state),
                want,
                "{token:?} {refreshable} {session:?}"
            );
        }
    }

    /// An engine whose targets are `credentials` (each `(addr, sources)`)
    /// and `bash` targets (each `(addr, the credentials it names)`), with
    /// the `bash` driver registered so their definitions resolve.
    fn consumers_engine(
        root: &std::path::Path,
        credentials: Vec<(&str, Vec<Value>)>,
        bash: &[(&str, &[&str])],
    ) -> anyhow::Result<Arc<Engine>> {
        consumers_engine_with(root, credentials, bash, &[])
    }

    /// [`consumers_engine`], each `bash` target named in `deps` depending on
    /// the targets given with it.
    fn consumers_engine_with(
        root: &std::path::Path,
        credentials: Vec<(&str, Vec<Value>)>,
        bash: &[(&str, &[&str])],
        deps: &[(&str, &[&str])],
    ) -> anyhow::Result<Arc<Engine>> {
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root)
        })?;
        crate::commands::bootstrap::register_builtin_factories(&mut engine, root)?;
        engine.apply_builtin("bash", &Default::default())?;
        // `${value}`: the field an `exec` source and `env(VALUE)` yield.
        let present = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${value}"))].into()),
            )]
            .into(),
        );
        let mut targets: Vec<pluginstatictarget::Target> = credentials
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
        targets.extend(bash.iter().map(|(addr, creds)| {
            let deps = deps.iter().find(|(of, _)| of == addr).map(|(_, deps)| {
                (
                    "deps".to_string(),
                    Value::List(deps.iter().map(|d| s(d)).collect()),
                )
            });
            pluginstatictarget::Target {
                addr: (*addr).to_string(),
                driver: "bash".to_string(),
                raw_config: [
                    ("run".to_string(), Value::List(vec![s("true")])),
                    (
                        "credentials".to_string(),
                        Value::List(creds.iter().map(|c| s(c)).collect()),
                    ),
                ]
                .into_iter()
                .chain(deps)
                .collect(),
                ..Default::default()
            }
        }));
        let provider = pluginstatictarget::Provider::new(targets)?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok(Arc::new(engine))
    }

    /// The user's shape: `deploy` (bash) uses the credential `clusterconf`,
    /// whose source is the producer `_clusterconf` (bash), which uses `cloud`,
    /// whose cloud-CLI-like source signs in. `login` and `logout` on either
    /// bash target are refused, naming the credentials reached and which
    /// sign in, and saying what to run instead; on a target that uses none,
    /// saying so. Nothing is forgotten.
    #[tokio::test]
    async fn login_and_logout_on_a_target_name_the_credentials_it_uses() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = consumers_engine(
            root.path(),
            vec![
                ("//tools:clusterconf", vec![s("//tools:_clusterconf")]),
                (
                    "//tools:cloud",
                    vec![env_source("VALUE"), stale_exec_source("true")],
                ),
                ("//tools:badconfig", vec![s("//tools:_bad")]),
                // Yields `token`, which the presentation does not read: a
                // target naming it does not resolve.
                ("//tools:bad", vec![env_source("TOKEN")]),
            ],
            &[
                ("//tools:deploy", &["//tools:clusterconf"]),
                ("//tools:_clusterconf", &["//tools:cloud"]),
                ("//tools:plain", &[]),
                ("//tools:badctl", &["//tools:badconfig"]),
                ("//tools:_bad", &["//tools:bad"]),
            ],
        )?;
        let addr = |a: &str| hmodel::htaddr::parse_addr(a).expect("addr");

        async fn refused_login(engine: &Arc<Engine>, target: Addr) -> anyhow::Error {
            let engine = Arc::clone(engine);
            let (shutdown, _rx) = hcore::shutdown::ShutdownTrigger::new();
            let session = Arc::new(SessionSlot::new());
            let sink = LogSink::new_direct_with(Arc::clone(&session));
            run_with_progress("t", sink, &session, true, false, shutdown, move |ctx| {
                login_body(
                    engine,
                    login_job(
                        Wanted::One(target),
                        LoginFlags {
                            force: false,
                            rechoose: false,
                        },
                        false,
                    ),
                    ctx,
                    None,
                )
            })
            .await
            .expect_err("not a credential")
        }
        fn hints(e: &anyhow::Error) -> Vec<String> {
            crate::engine::chain_hints(e)
                .into_iter()
                .map(|h| h.text)
                .collect()
        }
        fn refusal(e: &anyhow::Error) -> &NotACredential {
            e.downcast_ref::<NotACredential>()
                .unwrap_or_else(|| panic!("a typed refusal: {e:#}"))
        }

        let deploy = "//tools:deploy is a `bash` target, not a credential\n  \
             it uses //tools:clusterconf, which has no sign-in of its own\n    \
             whose source target(//tools:_clusterconf) uses //tools:cloud, which signs in";
        let e = refused_login(&engine, addr("//tools:deploy")).await;
        assert_eq!(refusal(&e).to_string(), deploy);
        let Ok(reached) = &refusal(&e).uses else {
            panic!("resolved: {e:#}");
        };
        let typed: Vec<(usize, Option<&str>, String, bool)> = reached
            .iter()
            .map(|r| {
                let ReachedAs::Credential { signs_in, .. } = r.what else {
                    panic!("a credential: {r:?}");
                };
                (r.depth, r.via.as_deref(), r.addr.format(), signs_in)
            })
            .collect();
        assert_eq!(
            typed,
            [
                (0, None, "//tools:clusterconf".to_owned(), false),
                (
                    1,
                    Some("target(//tools:_clusterconf)"),
                    "//tools:cloud".to_owned(),
                    true
                ),
            ]
        );
        assert_eq!(hints(&e), ["run `heph auth login //tools:cloud`"]);

        let e = sign_out_of(&engine, &[addr("//tools:deploy")])
            .await
            .expect_err("not a credential");
        assert_eq!(refusal(&e).to_string(), deploy);
        // Only cloud: logging it out drops the clusterconf made from it.
        assert_eq!(hints(&e), ["run `heph auth logout //tools:cloud`"]);

        // The producer, named directly, as the user tried next.
        let e = refused_login(&engine, addr("//tools:_clusterconf")).await;
        assert_eq!(
            refusal(&e).to_string(),
            "//tools:_clusterconf is a `bash` target, not a credential\n  \
             it uses //tools:cloud, which signs in"
        );
        assert_eq!(hints(&e), ["run `heph auth login //tools:cloud`"]);

        // A target that uses none says so, and offers nothing to run.
        let plain = "//tools:plain is a `bash` target, not a credential, and uses no credentials";
        let e = refused_login(&engine, addr("//tools:plain")).await;
        assert_eq!(refusal(&e).to_string(), plain);
        assert!(hints(&e).is_empty(), "{:?}", hints(&e));
        let e = sign_out_of(&engine, &[addr("//tools:plain")])
            .await
            .expect_err("not a credential");
        assert_eq!(refusal(&e).to_string(), plain);
        assert!(hints(&e).is_empty(), "{:?}", hints(&e));

        // A producer whose definition does not resolve is said where it
        // sits, not dropped.
        let e = refused_login(&engine, addr("//tools:badctl")).await;
        let Ok(reached) = &refusal(&e).uses else {
            panic!("resolved: {e:#}");
        };
        assert!(
            matches!(
                reached.as_slice(),
                [
                    Reached {
                        what: ReachedAs::Credential {
                            signs_in: false,
                            ..
                        },
                        ..
                    },
                    Reached {
                        depth: 1,
                        what: ReachedAs::ProducerUnresolved(_),
                        ..
                    },
                ]
            ),
            "{reached:?}"
        );
        let text = refusal(&e).to_string();
        assert!(
            text.contains(
                "\n    whose source target(//tools:_bad): the credentials //tools:_bad uses \
                 could not be listed: "
            ),
            "{text}"
        );
        Ok(())
    }

    /// The walk ends on a loop, listing the repeat once and not walking it:
    /// two credentials whose sources need each other.
    #[tokio::test]
    async fn the_credentials_a_target_uses_end_on_a_loop() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let needs = |cred: &str| {
            Value::Map(
                [
                    ("kind".to_string(), s("env")),
                    ("names".to_string(), Value::List(vec![s("VALUE")])),
                    ("credentials".to_string(), Value::List(vec![s(cred)])),
                ]
                .into(),
            )
        };
        let engine = consumers_engine(
            root.path(),
            vec![
                ("//auth:a", vec![needs("//auth:b")]),
                ("//auth:b", vec![needs("//auth:a")]),
            ],
            &[("//p:t", &["//auth:a"])],
        )?;
        let reached = credentials_reached(
            &engine,
            &engine.new_state(),
            &hmodel::htaddr::parse_addr("//p:t")?,
        )
        .await?;
        let typed: Vec<(usize, String, bool)> = reached
            .iter()
            .map(|r| {
                (
                    r.depth,
                    r.addr.format(),
                    matches!(r.what, ReachedAs::Repeat),
                )
            })
            .collect();
        assert_eq!(
            typed,
            [
                (0, "//auth:a".to_owned(), false),
                (1, "//auth:b".to_owned(), false),
                (2, "//auth:a".to_owned(), true),
            ]
        );
        Ok(())
    }

    /// A producer's credentials are those of its whole dependency closure,
    /// as its key is: `clusterconf` is made by `_clusterconf`, which uses no
    /// credential itself but depends on `_token`, which uses `cloud`, which
    /// signs in. `login` and `logout` on the consumer name `cloud`.
    #[tokio::test]
    async fn the_walk_follows_a_producers_dependency_closure() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let engine = consumers_engine_with(
            root.path(),
            vec![
                ("//tools:clusterconf", vec![s("//tools:_clusterconf")]),
                (
                    "//tools:cloud",
                    vec![env_source("VALUE"), stale_exec_source("true")],
                ),
            ],
            &[
                ("//tools:deploy", &["//tools:clusterconf"]),
                ("//tools:_clusterconf", &[]),
                ("//tools:_token", &["//tools:cloud"]),
            ],
            &[("//tools:_clusterconf", &["//tools:_token"])],
        )?;
        let rs = engine.new_state();
        let deploy = hmodel::htaddr::parse_addr("//tools:deploy")?;
        for (verb, want) in [
            (AuthVerb::Login, "run `heph auth login //tools:cloud`"),
            (AuthVerb::Logout, "run `heph auth logout //tools:cloud`"),
        ] {
            let e = not_a_credential(&engine, &rs, &deploy, "bash", verb).await;
            let hints: Vec<String> = crate::engine::chain_hints(&e)
                .into_iter()
                .map(|h| h.text)
                .collect();
            assert_eq!(hints, [want], "{e:#}");
            let refusal = e
                .downcast_ref::<NotACredential>()
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(
                refusal.contains("uses //tools:cloud, which signs in"),
                "{refusal}"
            );
        }
        Ok(())
    }

    /// The walk's other shapes, each with the logout hint it gives: a chain
    /// deeper than the walk goes, a credential address that resolves to
    /// nothing, delegation (`sources = ["//auth:cloud"]`), a producer two
    /// credentials share, and a target whose own definition fails. The
    /// logout hint names only the credentials the others are derived under.
    #[tokio::test]
    async fn the_walk_over_each_shape_and_the_logout_it_suggests() -> anyhow::Result<()> {
        let root = hcore::fsutil::tempdir()?;
        let needs_all = |creds: &[&str]| {
            Value::Map(
                [
                    ("kind".to_string(), s("env")),
                    ("names".to_string(), Value::List(vec![s("VALUE")])),
                    (
                        "credentials".to_string(),
                        Value::List(creds.iter().map(|c| s(c)).collect()),
                    ),
                ]
                .into(),
            )
        };
        let needs = |cred: &str| needs_all(&[cred]);
        // c0 → c1 → … → c9, each needing the next: deeper than REACH_DEPTH.
        let mut creds: Vec<(String, Vec<Value>)> = (0..9)
            .map(|i| {
                (
                    format!("//chain:c{i}"),
                    vec![needs(&format!("//chain:c{}", i + 1))],
                )
            })
            .collect();
        creds.push(("//chain:c9".to_owned(), vec![env_source("VALUE")]));
        creds.extend([
            ("//auth:cloud".to_owned(), vec![env_source("VALUE")]),
            // Its source needs a credential no provider defines.
            ("//auth:orphan".to_owned(), vec![needs("//auth:nope")]),
            // Delegates to cloud.
            ("//auth:kube".to_owned(), vec![s("//auth:cloud")]),
            // Both made by one producer, which uses cloud.
            ("//auth:k1".to_owned(), vec![s("//tools:_prod")]),
            ("//auth:k2".to_owned(), vec![s("//tools:_prod")]),
            (
                "//auth:pair".to_owned(),
                vec![needs_all(&["//auth:k1", "//auth:k2"])],
            ),
            // Yields `token`, which the presentation does not read: a target
            // naming it does not resolve.
            ("//auth:bad".to_owned(), vec![env_source("TOKEN")]),
        ]);
        let engine = consumers_engine(
            root.path(),
            creds.iter().map(|(a, s)| (a.as_str(), s.clone())).collect(),
            &[
                ("//p:deep", &["//chain:c0"]),
                ("//p:missing", &["//auth:orphan"]),
                ("//p:delegated", &["//auth:kube"]),
                ("//p:shared", &["//auth:pair"]),
                ("//tools:_prod", &["//auth:cloud"]),
                ("//p:broken", &["//auth:bad"]),
            ],
        )?;
        let rs = engine.new_state();
        let refused = async |target: &str| -> anyhow::Result<(NotACredential, Vec<String>)> {
            let target = hmodel::htaddr::parse_addr(target)?;
            let e = not_a_credential(&engine, &rs, &target, "bash", AuthVerb::Logout).await;
            let hints = crate::engine::chain_hints(&e)
                .into_iter()
                .map(|h| h.text)
                .collect();
            let refusal = e
                .downcast::<NotACredential>()
                .map_err(|e| anyhow::anyhow!("a typed refusal: {e:#}"))?;
            Ok((refusal, hints))
        };
        let shape = |r: &NotACredential| -> Vec<(usize, String, &'static str)> {
            let Ok(reached) = &r.uses else {
                panic!("resolved: {:?}", r.uses);
            };
            reached
                .iter()
                .map(|r| {
                    let what = match r.what {
                        ReachedAs::Credential { .. } => "credential",
                        ReachedAs::Repeat => "repeat",
                        ReachedAs::TooDeep => "too deep",
                        ReachedAs::NotACredential { .. } => "not a credential",
                        ReachedAs::Unresolved(_) => "unresolved",
                        ReachedAs::ProducerUnresolved(_) => "producer unresolved",
                    };
                    (r.depth, r.addr.format(), what)
                })
                .collect()
        };

        // Eight credentials walked, the ninth said and not walked; the
        // deepest walked one is the one to log out.
        let (r, hints) = refused("//p:deep").await?;
        let mut want: Vec<(usize, String, &str)> = (0..REACH_DEPTH)
            .map(|i| (i, format!("//chain:c{i}"), "credential"))
            .collect();
        want.push((REACH_DEPTH, format!("//chain:c{REACH_DEPTH}"), "too deep"));
        assert_eq!(shape(&r), want);
        assert!(r.to_string().ends_with("(not walked further)"), "{r}");
        assert_eq!(
            hints,
            [format!(
                "run `heph auth logout //chain:c{}`",
                REACH_DEPTH - 1
            )]
        );

        // A source's credential that resolves to nothing: said in place, and
        // the credential above it is the one to log out.
        let (r, hints) = refused("//p:missing").await?;
        assert_eq!(
            shape(&r),
            [
                (0, "//auth:orphan".to_owned(), "credential"),
                (1, "//auth:nope".to_owned(), "unresolved"),
            ]
        );
        assert!(
            r.to_string().contains(
                "whose source env(VALUE) uses //auth:nope, which could not be resolved: "
            ),
            "{r}"
        );
        assert_eq!(hints, ["run `heph auth logout //auth:orphan`"]);

        // Delegation: the credential delegated to sits under the source.
        let (r, hints) = refused("//p:delegated").await?;
        assert_eq!(
            shape(&r),
            [
                (0, "//auth:kube".to_owned(), "credential"),
                (1, "//auth:cloud".to_owned(), "credential"),
            ]
        );
        let via = r.uses.as_ref().ok().and_then(|u| u.get(1)?.via.as_deref());
        assert_eq!(via, Some("target(//auth:cloud)"));
        assert_eq!(hints, ["run `heph auth logout //auth:cloud`"]);

        // A producer two credentials share: its credentials walked once,
        // the second time said as a repeat.
        let (r, hints) = refused("//p:shared").await?;
        assert_eq!(
            shape(&r),
            [
                (0, "//auth:pair".to_owned(), "credential"),
                (1, "//auth:k1".to_owned(), "credential"),
                (2, "//auth:cloud".to_owned(), "credential"),
                (1, "//auth:k2".to_owned(), "credential"),
                (2, "//auth:cloud".to_owned(), "repeat"),
            ]
        );
        assert_eq!(r.to_string().matches(", which has no sign-in").count(), 4);
        assert!(r.to_string().ends_with("uses //auth:cloud (above)"), "{r}");
        assert_eq!(hints, ["run `heph auth logout //auth:cloud`"]);

        // A target whose own definition fails: said, and nothing to run.
        let (r, hints) = refused("//p:broken").await?;
        assert!(r.uses.is_err(), "{:?}", r.uses);
        assert!(
            r.to_string()
                .contains("\n  the credentials it uses could not be listed: "),
            "{r}"
        );
        assert!(hints.is_empty(), "{hints:?}");
        Ok(())
    }

    /// `logout` with an address that names no credential forgets nothing,
    /// and says which: a typo, a relative address resolved against another
    /// package, a matcher. The same credential named twice, in two
    /// spellings, is forgotten once; logging it out again says nothing was
    /// cached.
    #[tokio::test]
    async fn logout_of_a_wrong_address_forgets_nothing() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let present = Value::Map(
            [(
                "env".to_string(),
                Value::Map([("TOKEN".to_string(), s("${token}"))].into()),
            )]
            .into(),
        );
        let make = || stored_engine(root.path(), &present);
        let engine = make()?;
        acquired_elsewhere(make).await?;
        assert_eq!(sign_in::stored(&engine)?, ["//auth:token"]);

        let logout =
            async |raw: &[&str], cwp: &str| -> anyhow::Result<(LogoutRecord, Vec<String>)> {
                let raw: Vec<String> = raw.iter().map(|r| (*r).to_owned()).collect();
                let addrs = credential_addrs(&raw, &PkgBuf::from(cwp))?;
                sign_out_of(&engine, &addrs).await
            };
        for (raw, cwp, named) in [
            (&["//auth:token", "//auth:tokn"][..], "", "//auth:tokn"),
            (&[":token"][..], "other", "//other:token"),
            (&["//auth/..."][..], "", "//auth/..."),
        ] {
            let e = logout(raw, cwp).await.err().expect("refused");
            assert!(format!("{e:#}").contains(named), "{named}: {e:#}");
            assert_eq!(
                sign_in::stored(&engine)?,
                ["//auth:token"],
                "{raw:?}: nothing forgotten"
            );
        }

        let (record, lines) = logout(&["//auth:token", ":token"], "auth").await?;
        assert_eq!(record.credentials.len(), 1, "named once");
        assert_eq!(record.credentials[0].forgotten, 1);
        assert_eq!(lines, ["//auth:token: forgot 1 cached entry"]);
        assert!(sign_in::stored(&engine)?.is_empty());

        let (_, lines) = logout(&["//auth:token"], "").await?;
        assert_eq!(
            lines,
            ["//auth:token: nothing cached, and no sign-in state to remove"]
        );
        Ok(())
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
            engine_with(root, control, credentials, Vec::new())
        }

        /// [`engine`], with `others` beside the credentials.
        fn engine_with(
            root: &std::path::Path,
            control: &Arc<Control>,
            credentials: Vec<(&str, Vec<Value>)>,
            others: Vec<pluginstatictarget::Target>,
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
                .chain(others)
                .collect();
            let provider = pluginstatictarget::Provider::new(targets)?;
            engine.register_provider(move |_| Box::new(provider))?;
            Ok(Arc::new(engine))
        }

        /// Acquire `addr` as a build would, so the store holds its material.
        async fn acquire(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
            let rs = engine.new_state();
            let addr = hmodel::htaddr::parse_addr(addr)?;
            let spec = Arc::clone(engine).get_spec(rs.clone(), &addr).await?;
            let def = parse_for_fetch(&spec)?;
            engine
                .acquire_credential_usable(&rs, &addr, &def)
                .await?
                .map_err(|lapsed| anyhow::anyhow!("{lapsed}"))?;
            Ok(())
        }

        /// The address of each entry the credential store holds, sorted.
        pub(super) fn stored(engine: &Engine) -> anyhow::Result<Vec<String>> {
            let root = crate::engine::CredentialStore::new(&engine.home)
                .root()
                .to_path_buf();
            let mut out = Vec::new();
            let entries = match std::fs::read_dir(&root) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(out),
                Err(e) => return Err(e.into()),
            };
            for entry in entries {
                let path = entry?.path();
                if path.extension().is_some_and(|x| x == "json") {
                    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
                    out.push(v["addr"].as_str().unwrap_or_default().to_owned());
                }
            }
            out.sort();
            Ok(out)
        }

        /// Each credential's `status` state.
        async fn states(engine: &Arc<Engine>) -> anyhow::Result<Vec<(String, State)>> {
            Ok(rows(engine)
                .await?
                .into_iter()
                .map(|r| (r.addr, r.state))
                .collect())
        }

        fn addrs(raw: &[&str]) -> Vec<Addr> {
            raw.iter()
                .map(|a| hmodel::htaddr::parse_addr(a).expect("addr"))
                .collect()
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
            link_shared_sessions(&mut rows);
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

        /// A source that signs in itself and hands back material that had
        /// already expired is signed in to again, with `reauth`: the session
        /// it serves from is spent, however fresh it looks. Login's acquire
        /// finds it, and so does the re-check under the state's lock, which
        /// would otherwise answer "applies" and sign nobody in.
        #[tokio::test]
        async fn lapsed_material_signs_in_again_with_reauth() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
            )?;
            let terminal = || Arc::new(ScriptedTerminal::none());
            login(&engine, one("//auth:a"), PLAIN, terminal(), None).await?;
            assert_eq!(requests(&control), [(false, false)]);
            control
                .lapsed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            login(&engine, one("//auth:a"), PLAIN, terminal(), None).await?;
            assert_eq!(
                requests(&control),
                [(false, false), (true, false)],
                "signed in again, re-authenticating"
            );
            Ok(())
        }

        /// A sign-in whose session still serves lapsed material fails
        /// `login`, and asks for no further `heph auth login`.
        #[tokio::test]
        async fn lapsed_material_that_survives_reauth_fails_login() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
            )?;
            let terminal = || Arc::new(ScriptedTerminal::none());
            login(&engine, one("//auth:a"), PLAIN, terminal(), None).await?;
            control
                .lapse_survives_reauth
                .store(true, std::sync::atomic::Ordering::SeqCst);
            control
                .lapsed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let e = login(&engine, one("//auth:a"), PLAIN, terminal(), None)
                .await
                .expect_err("the session still serves lapsed material");
            assert_eq!(requests(&control), [(false, false), (true, false)]);
            assert_signed_in_and_still_fails(&e, &hmodel::htaddr::parse_addr("//auth:a")?);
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
            assert!(sign_in.get("shared_with").is_none(), "{json:#}");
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
                     heph auth login --rechoose //auth:a); sign-in session 1\n\
                     \n\
                     sign-in sessions:\n  \
                     1. session s1: token renewed on use; session end unknown; state {dir}\n     \
                     used by //auth:a (in this listing)\n"
                )),
                "{table}"
            );
            Ok(())
        }

        /// A sign-in state whose status cannot be read is said in the row,
        /// with why, rather than read as signed out: a line under the row,
        /// and `sign_in_error` in `--json`.
        #[tokio::test]
        async fn status_says_when_a_sign_in_state_cannot_be_read() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
            )?;
            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            control
                .status_fails
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let rows = rows(&engine).await?;
            let json = serde_json::to_value(rows.first().expect("one row"))?;
            assert_eq!(json["state"], "ok", "{json:#}");
            assert!(json.get("sign_in").is_none(), "{json:#}");
            let error = json["sign_in_error"].as_str().unwrap_or_default();
            assert!(error.contains("the session file is torn"), "{json:#}");
            let table = render_status(&rows, true)?;
            assert!(
                table.contains("\n  sign-in state could not be read: the sign-in status of"),
                "{table}"
            );
            assert!(table.contains("the session file is torn\n"), "{table}");
            Ok(())
        }

        /// Each place a choice's answer comes from, and two sessions: `a`
        /// declares its role, `b` was asked at the terminal, both in session
        /// `s1`; `c` has the only option, in `s2`. The sessions are numbered 1
        /// and 2 in order of first use, and a token that cannot be renewed
        /// says when it expires and nothing more.
        #[tokio::test]
        async fn status_numbers_each_session_and_says_where_each_choice_came_from()
        -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            *control.token_expires.lock() = Some("2030-01-01T00:00:00Z".to_owned());
            control
                .not_refreshable
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let declared = |session: &str, account_: &str, role: &str| {
                let mut v = account(session, account_, &["dev", "admin"]);
                if let Value::Map(m) = &mut v
                    && let Some(Value::Map(config)) = m.get_mut("config")
                {
                    config.insert("role".to_string(), s(role));
                }
                v
            };
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![declared("s1", "111", "admin")]),
                    ("//auth:b", vec![account("s1", "222", &["dev", "ops"])]),
                    ("//auth:c", vec![account("s2", "333", &["dev"])]),
                ],
            )?;
            for (addr, answers) in [
                ("//auth:a", &[][..]),
                ("//auth:b", &["ops"][..]),
                ("//auth:c", &[][..]),
            ] {
                login(
                    &engine,
                    one(addr),
                    PLAIN,
                    Arc::new(ScriptedTerminal::tty(answers)),
                    None,
                )
                .await?;
            }
            let rows = rows(&engine).await?;
            let json = rows
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?;
            let sign_in = |i: usize| &json[i]["sign_in"];
            for (i, value, from) in [
                (0, "admin", "declared"),
                (1, "ops", "prompt"),
                (2, "dev", "only"),
            ] {
                assert_eq!(
                    sign_in(i)["selections"],
                    serde_json::json!([{"id": "role", "value": value, "from": from}]),
                    "{json:#?}"
                );
                assert_eq!(sign_in(i)["refreshable"], false);
                assert_eq!(sign_in(i)["token_expires"], "2030-01-01T00:00:00Z");
            }
            assert_ne!(sign_in(0)["state"], sign_in(2)["state"], "two states");
            assert_eq!(sign_in(0)["shared_with"], serde_json::json!(["//auth:b"]));
            assert!(sign_in(2).get("shared_with").is_none(), "{json:#?}");
            let (s1, s2) = (
                sign_in(0)["state"].as_str().expect("a path"),
                sign_in(2)["state"].as_str().expect("a path"),
            );

            let table = render_status(&rows, true)?;
            for line in [
                "\n  signed in to account 111, role admin (declared); sign-in session 1\n",
                "\n  signed in to account 222, role ops (chosen; change with heph auth login \
                 --rechoose //auth:b); sign-in session 1\n",
                "\n  signed in to account 333, role dev (the only option; change with heph auth \
                 login --rechoose //auth:c); sign-in session 2\n",
                &format!(
                    "\nsign-in sessions:\n  1. session s1: token expires 2030-01-01T00:00:00Z; \
                     session end unknown; state {s1}\n     used by //auth:a, //auth:b \
                     (in this listing)\n  \
                     2. session s2: token expires 2030-01-01T00:00:00Z; session end unknown; \
                     state {s2}\n     used by //auth:c (in this listing)\n"
                ),
            ] {
                assert!(table.contains(line), "{line:?} in\n{table}");
            }
            Ok(())
        }

        /// Three accounts sharing session `s1`, two signed in and one never:
        /// each row reports its own account and its own stored role (or none
        /// chosen), never the last sign-in's, and the session they share is
        /// printed once, naming who uses it.
        #[tokio::test]
        async fn status_reports_each_credentials_own_account_and_the_shared_session_once()
        -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:b", vec![account("s1", "222", &["ops"])]),
                    ("//auth:c", vec![account("s1", "333", &["dev"])]),
                ],
            )?;
            for addr in ["//auth:a", "//auth:b"] {
                login(
                    &engine,
                    one(addr),
                    PLAIN,
                    Arc::new(ScriptedTerminal::none()),
                    None,
                )
                .await?;
            }
            let rows = rows(&engine).await?;
            let json = rows
                .iter()
                .map(serde_json::to_value)
                .collect::<Result<Vec<_>, _>>()?;
            let sign_in = |i: usize| &json[i]["sign_in"];
            assert_eq!(sign_in(0)["subject"], "account 111", "{json:#?}");
            assert_eq!(
                sign_in(0)["selections"],
                serde_json::json!([{"id": "role", "value": "dev", "from": "only"}])
            );
            assert!(sign_in(0).get("unchosen").is_none(), "{json:#?}");
            assert_eq!(sign_in(1)["subject"], "account 222");
            assert_eq!(
                sign_in(1)["selections"],
                serde_json::json!([{"id": "role", "value": "ops", "from": "only"}])
            );
            assert_eq!(sign_in(2)["subject"], "account 333");
            assert_eq!(sign_in(2)["selections"], serde_json::json!([]));
            assert_eq!(sign_in(2)["unchosen"], serde_json::json!(["role"]));
            for (i, others) in [
                (0, ["//auth:b", "//auth:c"]),
                (1, ["//auth:a", "//auth:c"]),
                (2, ["//auth:a", "//auth:b"]),
            ] {
                assert_eq!(sign_in(i)["session"], "session s1");
                assert_eq!(sign_in(i)["shared_with"], serde_json::json!(others));
                assert_eq!(sign_in(i)["state"], sign_in(0)["state"]);
                assert!(sign_in(i).get("session_expires").is_none(), "{json:#?}");
            }
            let dir = sign_in(0)["state"].as_str().expect("a path");

            let table = render_status(&rows, true)?;
            for line in [
                "\n  signed in to account 111, role dev (the only option; change with heph auth \
                 login --rechoose //auth:a); sign-in session 1\n",
                "\n  signed in to account 222, role ops (the only option; change with heph auth \
                 login --rechoose //auth:b); sign-in session 1\n",
                "\n  account 333, no role chosen; sign-in session 1\n",
                &format!(
                    "\nsign-in sessions:\n  1. session s1: token renewed on use; session end \
                     unknown; state {dir}\n     used by //auth:a, //auth:b, //auth:c \
                     (in this listing)\n"
                ),
            ] {
                assert!(table.contains(line), "{line:?} in\n{table}");
            }
            assert_eq!(table.matches(dir).count(), 1, "{table}");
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

        /// `logout --all` clears the store and removes every sign-in state,
        /// and its record always carries the state root, even when nothing
        /// was there, and no `credentials`.
        #[tokio::test]
        async fn logout_signs_out_and_reports_the_state_root() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:c", vec![account("s2", "333", &["dev"])]),
                ],
            )?;
            let (record, removed) = sign_out(&engine).await?;
            assert_eq!(removed, 0);
            let json = serde_json::to_value(&record)?;
            assert_eq!(
                json["state"],
                engine.sign_in_root()?.display().to_string(),
                "{json:#}"
            );
            // Present and empty, as its `[object]` shape says.
            assert_eq!(json["credentials"], serde_json::json!([]), "{json:#}");

            login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            acquire(&engine, "//auth:a").await?;
            acquire(&engine, "//auth:c").await?;
            assert_eq!(stored(&engine)?, ["//auth:a", "//auth:c"]);
            let (_, removed) = sign_out(&engine).await?;
            assert_eq!(removed, 2);
            assert!(stored(&engine)?.is_empty(), "the store is cleared");
            let rows = rows(&engine).await?;
            assert!(
                rows.iter().all(|r| (r.state, r.reason.as_deref())
                    == (State::NeedsSignIn, Some("not signed in"))),
                "{rows:?}"
            );
            Ok(())
        }

        /// `logout <addr>` forgets that credential in the store and signs
        /// out of its own source's state; a credential on another session
        /// keeps its entry and its sign-in. Logging out again finds nothing.
        #[tokio::test]
        async fn logout_one_credential_keeps_the_others() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:c", vec![account("s2", "333", &["dev"])]),
                ],
            )?;
            login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            acquire(&engine, "//auth:a").await?;
            acquire(&engine, "//auth:c").await?;
            assert_eq!(stored(&engine)?, ["//auth:a", "//auth:c"]);

            let (record, lines) = sign_out_of(&engine, &addrs(&["//auth:a"])).await?;
            assert_eq!(stored(&engine)?, ["//auth:c"], "only //auth:a forgotten");
            assert_eq!(
                states(&engine).await?,
                [
                    ("//auth:a".to_owned(), State::NeedsSignIn),
                    ("//auth:c".to_owned(), State::Ok)
                ]
            );
            let json = serde_json::to_value(&record)?;
            let dir = json["credentials"][0]["signed_out"][0]["state"]
                .as_str()
                .expect("a path")
                .to_owned();
            assert!(
                std::path::Path::new(&dir).starts_with(engine.sign_in_root()?),
                "{dir}"
            );
            assert!(!std::path::Path::new(&dir).exists(), "{dir} removed");
            assert_eq!(
                json["credentials"],
                serde_json::json!([{
                    "addr": "//auth:a",
                    "forgotten": 1,
                    "derived": [],
                    "signed_out": [
                        {"source": "fake.account", "state": dir, "outcome": "signed_out"},
                    ],
                }]),
                "{json:#}"
            );
            assert_eq!(
                json["cleared"],
                crate::engine::CredentialStore::new(&engine.home)
                    .root()
                    .display()
                    .to_string()
            );
            assert_eq!(
                lines,
                [
                    "//auth:a: forgot 1 cached entry".to_owned(),
                    format!("//auth:a: signed out of fake.account ({dir})"),
                ]
            );
            // What a removed state means is said once, after the lines.
            assert!(
                signed_out_note(&record).is_some_and(|n| n.contains("per user")),
                "{:?}",
                signed_out_note(&record)
            );

            let (record, lines) = sign_out_of(&engine, &addrs(&["//auth:a"])).await?;
            let again = &record.credentials[0];
            assert_eq!(
                (again.forgotten, again.signed_out[0].outcome),
                (0, SignOutOutcome::NotSignedIn)
            );
            assert_eq!(
                lines,
                [
                    "//auth:a: nothing cached".to_owned(),
                    format!("//auth:a: fake.account was not signed in ({dir})"),
                ]
            );
            assert_eq!(signed_out_note(&record), None, "nothing signed out");
            Ok(())
        }

        /// Logging out a credential forgets what was derived under it, and
        /// the line and `--json` name each derived credential; what was
        /// derived under another credential stays.
        #[tokio::test]
        async fn logout_names_the_credentials_derived_under_it() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:c", vec![account("s2", "333", &["dev"])]),
                ],
            )?;
            login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            acquire(&engine, "//auth:a").await?;
            let store = crate::engine::CredentialStore::new(&engine.home);
            let now = std::time::SystemTime::now();
            let material = crate::engine::Material {
                expires_at: Some(now.duration_since(std::time::UNIX_EPOCH)?.as_secs() + 3600),
                ..Default::default()
            };
            for (key, addr, under) in [
                ("kc-a", "//auth:kc-a", "//auth:a"),
                ("kc-b-1", "//auth:kc-b", "//auth:a"),
                ("kc-b-2", "//auth:kc-b", "//auth:a"),
                ("kc-c", "//auth:kc-c", "//auth:c"),
            ] {
                store.put(
                    key,
                    addr,
                    "target(//auth:fetch)",
                    &[under.to_owned()],
                    &material,
                    now,
                )?;
            }

            let (record, lines) = sign_out_of(&engine, &addrs(&["//auth:a"])).await?;
            assert_eq!(stored(&engine)?, ["//auth:kc-c"]);
            assert_eq!(
                lines.first().map(String::as_str),
                Some(
                    "//auth:a: forgot 1 cached entry, and 3 derived from it (//auth:kc-a, \
                     //auth:kc-b)"
                )
            );
            let json = serde_json::to_value(&record)?;
            assert_eq!(
                json["credentials"][0]["derived"],
                serde_json::json!([
                    {"addr": "//auth:kc-a", "forgotten": 1},
                    {"addr": "//auth:kc-b", "forgotten": 2},
                ]),
                "{json:#}"
            );
            Ok(())
        }

        /// A state is a session, not a credential: logging out one account
        /// signs out every other account behind the same session, and keeps
        /// their stored entries (keyed under the generation now gone, so
        /// never served). Two credentials named that share it remove it
        /// once, and the second says whose state it was.
        #[tokio::test]
        async fn logout_of_a_shared_state_signs_out_every_credential_using_it() -> anyhow::Result<()>
        {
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
            let sign_in_all = || async {
                login(
                    &engine,
                    all(),
                    PLAIN,
                    Arc::new(ScriptedTerminal::none()),
                    None,
                )
                .await?;
                for a in ["//auth:a", "//auth:b", "//auth:c"] {
                    acquire(&engine, a).await?;
                }
                anyhow::Ok(())
            };
            sign_in_all().await?;

            sign_out_of(&engine, &addrs(&["//auth:a"])).await?;
            assert_eq!(
                states(&engine).await?,
                [
                    ("//auth:a".to_owned(), State::NeedsSignIn),
                    ("//auth:b".to_owned(), State::NeedsSignIn),
                    ("//auth:c".to_owned(), State::Ok)
                ],
                "//auth:b signs in through //auth:a's session"
            );
            assert_eq!(stored(&engine)?, ["//auth:b", "//auth:c"]);

            sign_in_all().await?;
            let (record, lines) = sign_out_of(&engine, &addrs(&["//auth:a", "//auth:b"])).await?;
            let [a, b] = record.credentials.as_slice() else {
                panic!("two credentials: {record:?}");
            };
            let (a, b) = (&a.signed_out[0], &b.signed_out[0]);
            assert_eq!(a.state, b.state, "one state");
            assert_eq!(
                (a.outcome, b.outcome),
                (SignOutOutcome::SignedOut, SignOutOutcome::SignedOut)
            );
            assert!(
                lines.contains(&format!(
                    "//auth:b: fake.account signs in through the same state as //auth:a ({})",
                    b.state.display()
                )),
                "{lines:#?}"
            );
            assert_eq!(stored(&engine)?, ["//auth:c"]);
            assert_eq!(
                states(&engine).await?.last(),
                Some(&("//auth:c".to_owned(), State::Ok))
            );
            Ok(())
        }

        /// An address that is no credential is refused the way `login`
        /// refuses it, and before anything is forgotten: the credential
        /// named beside it keeps its entry and its sign-in.
        #[tokio::test]
        async fn logout_refuses_a_target_that_is_not_a_credential() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine_with(
                root.path(),
                &control,
                vec![("//auth:a", vec![account("s1", "111", &["dev"])])],
                vec![pluginstatictarget::Target {
                    addr: "//tools:sh".to_string(),
                    driver: "bash".to_string(),
                    ..Default::default()
                }],
            )?;
            login(
                &engine,
                one("//auth:a"),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            acquire(&engine, "//auth:a").await?;
            let e = sign_out_of(&engine, &addrs(&["//auth:a", "//tools:sh"]))
                .await
                .expect_err("not a credential");
            assert!(
                format!("{e:#}").contains("//tools:sh is a `bash` target, not a credential"),
                "{e:#}"
            );
            assert_eq!(stored(&engine)?, ["//auth:a"]);
            assert_eq!(states(&engine).await?, [("//auth:a".to_owned(), State::Ok)]);
            Ok(())
        }

        /// A logout of two credentials whose second fails part way still
        /// says what it did to the first: each line is handed on as it
        /// happens, not once every credential is done.
        #[tokio::test]
        async fn logout_says_what_it_did_before_a_later_credential_fails() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:b", vec![account("s2", "222", &["dev"])]),
                ],
            )?;
            login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            // //auth:b's state lock cannot be taken: a directory sits where
            // its lock file goes.
            let b = hmodel::htaddr::parse_addr("//auth:b")?;
            let spec = Arc::clone(&engine).get_spec(engine.new_state(), &b).await?;
            let def = parse_for_fetch(&spec)?;
            let src = def.sources.first().expect("one source");
            let state = engine
                .source_sign_in(&engine.new_state(), src)
                .await?
                .expect("signs in itself")
                .state;
            let locks = crate::engine::credential_state::state_lock_dir(Some(
                root.path().join(".heph").join("user-home").as_os_str(),
            ))?;
            let lock = locks.join(format!("{}.lock", state.digest()));
            match std::fs::remove_file(&lock) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            std::fs::create_dir_all(&lock)?;

            let mut lines = Vec::new();
            let e = sign_out_of_with(&engine, &addrs(&["//auth:a", "//auth:b"]), &mut |l| {
                lines.push(l.to_owned());
                Ok(())
            })
            .await
            .expect_err("//auth:b's state cannot be locked");
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("//auth:a: nothing cached"))
                    && lines
                        .iter()
                        .any(|l| l.starts_with("//auth:a: signed out of ")),
                "//auth:a's lines, before the failure ({e:#}): {lines:#?}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("//auth:b: nothing cached")),
                "//auth:b's entries were forgotten before its sign-out failed: {lines:#?}"
            );
            Ok(())
        }

        /// A line that cannot be printed (stdout closed: EPIPE) does not stop
        /// a logout halfway: every credential is still forgotten and signed
        /// out, and the first write error is the command's, after the work.
        #[tokio::test]
        async fn logout_finishes_when_its_lines_cannot_be_printed() -> anyhow::Result<()> {
            let root = hcore::fsutil::tempdir()?;
            let control = Arc::new(Control::default());
            let engine = engine(
                root.path(),
                &control,
                vec![
                    ("//auth:a", vec![account("s1", "111", &["dev"])]),
                    ("//auth:b", vec![account("s2", "222", &["dev"])]),
                ],
            )?;
            login(
                &engine,
                all(),
                PLAIN,
                Arc::new(ScriptedTerminal::none()),
                None,
            )
            .await?;
            for a in ["//auth:a", "//auth:b"] {
                acquire(&engine, a).await?;
            }
            assert_eq!(stored(&engine)?, ["//auth:a", "//auth:b"]);

            let mut writes = 0usize;
            let e = sign_out_of_with(&engine, &addrs(&["//auth:a", "//auth:b"]), &mut |_| {
                writes += 1;
                Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
                    .context("printing what was forgotten")
            })
            .await
            .expect_err("the write error is the command's");
            let io = hcore::hmemoizer::find::<std::io::Error>(&e)
                .unwrap_or_else(|| panic!("the write's own error: {e:#}"));
            assert_eq!(io.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(writes, 1, "nothing more is written once a write failed");
            assert!(stored(&engine)?.is_empty(), "both forgotten");
            assert_eq!(
                states(&engine).await?,
                [
                    ("//auth:a".to_owned(), State::NeedsSignIn),
                    ("//auth:b".to_owned(), State::NeedsSignIn)
                ],
                "both signed out"
            );
            Ok(())
        }
    }
}
