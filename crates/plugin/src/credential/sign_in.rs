//! A source that keeps per-user state and drives its own sign-in.
//!
//! A source declared by a plugin component may return a [`SignIn`] from
//! [`CredentialSource::sign_in`](super::source::CredentialSource::sign_in).
//! It then:
//! - names, at parse and from its config alone, the parts its per-user state
//!   is keyed by ([`SignIn::decl`]);
//! - reads and writes that state through the host
//!   ([`SourceContext::state_read`](super::source::SourceContext::state_read)
//!   and its siblings), and never touches the filesystem itself;
//! - signs in only inside `heph auth login`, through a [`LoginContext`] the
//!   host builds for that call alone. It offers a command that owns the
//!   terminal ([`LoginContext::run_interactive`]) and a choice among options,
//!   which the host's policy answers ([`LoginContext::choose`]).
//!
//! The host owns the state directory, its lock, its generation and the choice
//! policy (precedence, prompts, refusals). A refusal is typed
//! ([`HostRefusal`]) and ends the plugin's call with that error.

use super::source::{CommandRequest, SourceContext};
use serde::{Deserialize, Serialize};

/// What a signing-in source keeps per user: the parts its state directory is
/// keyed by, digested by the host with the component's name. Two declarations
/// naming the same parts share one state (one sign-in).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SignInDecl {
    pub state: Vec<String>,
    /// Host variables passed through, as set, to this source's sign-in and
    /// acquire commands: transport settings (a proxy, a CA bundle), never
    /// identity. Each must match `[A-Za-z_][A-Za-z0-9_]*`.
    ///
    /// Their values reach no key: not the store's resolution key, not a
    /// target's. Material acquired with them is persisted and served to the
    /// next run whatever their values are then. So a variable that selects an
    /// identity (`CLOUD_PROFILE`, `CLOUD_ACCESS_KEY_ID`) must never be named
    /// here. On a reused runner, the next job would be served the last job's
    /// identity. A source's own `env_digest` exists to prevent that.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pass_env: Vec<String>,
    /// The choice scopes this declaration's material depends on (e.g. the
    /// account it signs in to), each `[a-z0-9]{1,64}`: every `scope` its
    /// sign-in asks [`LoginContext::choose`] with, or its acquire reads
    /// with [`SourceContext::choice`]. The host refuses a choice in any
    /// other scope.
    ///
    /// The host keeps a generation per scope beside the session's, and
    /// keys this declaration's material on the session's and these. So a
    /// login re-keys only the credentials whose scopes it signed in. The
    /// exception is a login that may have changed whose session it is: it
    /// re-authenticated, ran an interactive command, or did not finish. That
    /// re-keys every credential on the state. A scope is an opaque string to
    /// the host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
}

impl SignInDecl {
    pub fn new(state: Vec<String>) -> Self {
        Self {
            state,
            ..Self::default()
        }
    }

    pub fn with_pass_env(mut self, pass_env: Vec<String>) -> Self {
        self.pass_env = pass_env;
        self
    }

    pub fn with_scopes(mut self, scopes: Vec<String>) -> Self {
        self.scopes = scopes;
        self
    }
}

/// What `heph auth login` asks of a sign-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct LoginRequest {
    /// Sign in again even when the session is still good (`--force`).
    #[serde(default)]
    pub reauth: bool,
    /// Ask every choice again, ignoring stored answers (`--force`,
    /// `--rechoose`).
    #[serde(default)]
    pub rechoose: bool,
}

/// A choice the source needs made, answered by the host's policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ChoiceRequest {
    /// What is chosen, `[a-z0-9]{1,32}`: e.g. `role`.
    pub id: String,
    /// Among what, `[a-z0-9]{1,64}`: e.g. an account number.
    pub scope: String,
    /// What the choice is about, for the prompt and the refusal.
    pub subject: String,
    /// The options, compared byte for byte. Empty or duplicated is refused.
    pub options: Vec<String>,
    /// The source's own way to make the choice permanent, e.g. a config key.
    #[serde(default)]
    pub hint: Option<String>,
}

impl ChoiceRequest {
    pub fn new(
        id: impl Into<String>,
        scope: impl Into<String>,
        subject: impl Into<String>,
        options: Vec<String>,
    ) -> Self {
        Self {
            id: id.into(),
            scope: scope.into(),
            subject: subject.into(),
            options,
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// Where a choice's answer came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum ChoiceFrom {
    /// The declaration names it: no choice was asked.
    Declared,
    /// The `HEPH_<PLUGIN>_<ID>_<SCOPE>` variable, at `heph auth login`.
    Env,
    /// A stored answer from an earlier login.
    Stored,
    /// The only option.
    Only,
    /// Asked at the terminal.
    Prompt,
    /// An origin that this version has no word for: a newer plugin or a newer
    /// heph named it. It is shown, and nothing decides on it.
    ///
    /// A sign-in state's files read every unknown word as this, and hold
    /// `stored` for it: a heph from before this variant refuses a file with a
    /// word that it does not know. What is read back is therefore `Stored`.
    #[serde(other, rename(serialize = "stored"))]
    Other,
}

impl ChoiceFrom {
    /// How the sign-in report says it.
    pub fn describe(self) -> &'static str {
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

/// A choice's answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Chosen {
    pub value: String,
    pub from: ChoiceFrom,
}

impl Chosen {
    pub fn new(value: impl Into<String>, from: ChoiceFrom) -> Self {
        Self {
            value: value.into(),
            from,
        }
    }
}

/// What a sign-in reports: what `heph auth login` and `heph auth status`
/// show, and what the host keeps beside the state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SignInReport {
    /// What was signed in to.
    pub subject: String,
    /// Each choice made, by its id.
    #[serde(default)]
    pub selections: Vec<(String, Chosen)>,
    /// When the session ends (RFC 3339), when the source can tell. Never an
    /// access token's expiry: that is [`token_expires`](Self::token_expires).
    #[serde(default)]
    pub session_expires: Option<String>,
    /// The source's tool renews its access token on use while the session
    /// lasts (it holds a refresh token).
    #[serde(default)]
    pub refreshable: bool,
    /// When the access token the sign-in left expires (RFC 3339), when the
    /// source can tell. With `refreshable`, a token past it is renewed on
    /// use and the session goes on.
    #[serde(default)]
    pub token_expires: Option<String>,
}

impl SignInReport {
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            ..Self::default()
        }
    }

    pub fn with_selections(mut self, selections: Vec<(String, Chosen)>) -> Self {
        self.selections = selections;
        self
    }

    pub fn with_session_expires(mut self, session_expires: impl Into<String>) -> Self {
        self.session_expires = Some(session_expires.into());
        self
    }

    pub fn with_refreshable(mut self, refreshable: bool) -> Self {
        self.refreshable = refreshable;
        self
    }

    pub fn with_token_expires(mut self, token_expires: impl Into<String>) -> Self {
        self.token_expires = Some(token_expires.into());
        self
    }
}

/// What a signing-in source says about one credential's sign-in, read from
/// its state without running anything: what `heph auth status` shows.
///
/// A state is shared by every declaration naming the same parts, so the
/// status has two halves. One is this credential's own (its subject, its
/// choices), from its config. The other is the [`SessionStatus`] of the state
/// it shares.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SignInStatus {
    /// What this credential signs in to, from its own config.
    pub subject: String,
    /// The choices this credential's sign-in makes. The host answers each
    /// from the declared value, else its stored answer, else "none chosen".
    #[serde(default)]
    pub choices: Vec<ChoiceSlot>,
    /// The session the state holds, shared by every credential keyed to it.
    pub session: SessionStatus,
}

impl SignInStatus {
    pub fn new(subject: impl Into<String>, session: SessionStatus) -> Self {
        Self {
            subject: subject.into(),
            choices: Vec::new(),
            session,
        }
    }

    pub fn with_choices(mut self, choices: Vec<ChoiceSlot>) -> Self {
        self.choices = choices;
        self
    }
}

/// One choice a credential's sign-in makes: the `id` and `scope` it asks
/// [`LoginContext::choose`] with.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ChoiceSlot {
    pub id: String,
    pub scope: String,
    /// The declaration's own answer, when it names one: no choice is asked.
    #[serde(default)]
    pub declared: Option<String>,
}

impl ChoiceSlot {
    pub fn new(id: impl Into<String>, scope: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            scope: scope.into(),
            declared: None,
        }
    }

    pub fn with_declared(mut self, declared: impl Into<String>) -> Self {
        self.declared = Some(declared.into());
        self
    }
}

/// The session a sign-in state holds, as its files say now.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct SessionStatus {
    /// What the session is, e.g. a single sign-on session at a portal.
    pub subject: String,
    /// When its access token expires (RFC 3339), when the source can tell.
    #[serde(default)]
    pub token_expires: Option<String>,
    /// When the session ends (RFC 3339), only when the source can learn it.
    #[serde(default)]
    pub session_expires: Option<String>,
    /// The source's tool can renew the access token on use now.
    #[serde(default)]
    pub refreshable: bool,
}

impl SessionStatus {
    pub fn new(subject: impl Into<String>) -> Self {
        Self {
            subject: subject.into(),
            ..Self::default()
        }
    }

    pub fn with_token_expires(mut self, token_expires: impl Into<String>) -> Self {
        self.token_expires = Some(token_expires.into());
        self
    }

    pub fn with_session_expires(mut self, session_expires: impl Into<String>) -> Self {
        self.session_expires = Some(session_expires.into());
        self
    }

    pub fn with_refreshable(mut self, refreshable: bool) -> Self {
        self.refreshable = refreshable;
        self
    }
}

/// How a command ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum CommandExit {
    /// It exited with this code (`0` for a success, from
    /// [`LoginContext::run_interactive`] only).
    Code(i32),
    /// A signal ended it: the user's Ctrl-C reached it, or heph stopped it.
    Signal(i32),
    /// It was still running at its timeout, and was stopped.
    TimedOut(std::time::Duration),
}

impl CommandExit {
    /// How `status` ended; `None` for a success.
    pub fn of(status: std::process::ExitStatus) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt as _;
        if status.success() {
            return None;
        }
        Some(match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(sig)) => Self::Signal(sig),
            // Neither a code nor a signal: a stopped child, which `wait`
            // does not report for a process it did not trace.
            (None, None) => Self::Code(-1),
        })
    }

    /// Whether it exited `0`.
    pub fn success(self) -> bool {
        self == Self::Code(0)
    }
}

/// A choice heph cannot ask, because there is no terminal. No declared value,
/// variable, stored answer or single option decided it either. Its fields
/// reach `heph auth login --json` as fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ChoiceUnavailable {
    /// The credential being signed in.
    pub addr: String,
    pub subject: String,
    /// What the choice is called (`role`).
    pub id: String,
    pub options: Vec<String>,
    /// The variable that answers it at `heph auth login`.
    pub var: String,
    /// The source's own way to make it permanent.
    pub hint: Option<String>,
}

impl ChoiceUnavailable {
    pub fn new(
        addr: impl Into<String>,
        subject: impl Into<String>,
        id: impl Into<String>,
        options: Vec<String>,
        var: impl Into<String>,
    ) -> Self {
        Self {
            addr: addr.into(),
            subject: subject.into(),
            id: id.into(),
            options,
            var: var.into(),
            hint: None,
        }
    }
}

impl std::fmt::Display for ChoiceUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(
            f,
            "{}: {} offers {} options for {}, and heph cannot ask (no terminal):",
            self.addr,
            self.subject,
            self.options.len(),
            self.id
        )?;
        let shown: Vec<String> = self.options.iter().map(|o| escape_control(o)).collect();
        writeln!(f, "  {}", shown.join(", "))?;
        write!(
            f,
            "pick one: {}=<{}> heph auth login {}",
            self.var, self.id, self.addr
        )?;
        if let Some(hint) = &self.hint {
            write!(f, "\nor {}", escape_control(hint))?;
        }
        Ok(())
    }
}

impl std::error::Error for ChoiceUnavailable {}

/// A request the host refused. It ends the plugin's call with this error,
/// so a source cannot fail later for another reason under its name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum HostRefusal {
    /// `choose` needed a human and there is none.
    ChoiceUnavailable(ChoiceUnavailable),
    /// `choose` refused the request (an id, a scope, the options) or the
    /// answer (a variable's value not among the options).
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    Choice { reason: String },
    /// A state path, size or file the host refuses.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    State { reason: String },
    /// A login-only service asked for outside `heph auth login`.
    #[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
    OutsideLogin { what: String },
}

/// For the [`LoginContext`] of an author's own tests. In a build, heph
/// provides that context.
impl HostRefusal {
    pub fn choice(reason: impl Into<String>) -> Self {
        Self::Choice {
            reason: reason.into(),
        }
    }

    pub fn state(reason: impl Into<String>) -> Self {
        Self::State {
            reason: reason.into(),
        }
    }

    pub fn outside_login(what: impl Into<String>) -> Self {
        Self::OutsideLogin { what: what.into() }
    }
}

impl std::fmt::Display for HostRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ChoiceUnavailable(c) => c.fmt(f),
            Self::Choice { reason } | Self::State { reason } => f.write_str(reason),
            Self::OutsideLogin { what } => write!(
                f,
                "{what} is only available during `heph auth login`; a build never signs in"
            ),
        }
    }
}

impl std::error::Error for HostRefusal {}

/// `s` with every control character (`C0`, `C1` and DEL) escaped, so a list a
/// remote sent cannot control the terminal it is printed to. Everything else,
/// non-ASCII included, is kept.
pub fn escape_control(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c.is_control() {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// State file bytes as they cross the cdylib seam: base64 in a JSON string.
pub mod state_bytes {
    use base64::Engine as _;

    pub fn encode(bytes: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    pub fn decode(text: &str) -> anyhow::Result<Vec<u8>> {
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map_err(|e| anyhow::anyhow!("decoding state bytes: {e}"))
    }
}

/// A source's sign-in: one trait object, so "declares state but cannot sign
/// in" cannot be written.
#[async_trait::async_trait]
pub trait SignIn: Send + Sync {
    /// The state this declaration keeps, from `config` alone: it never reads
    /// state. An error is the declaration's.
    ///
    /// Asked at parse, with no deadline, once for each `config`: the host
    /// keeps the answer. It may be dropped at any await (every run that
    /// wanted it was cancelled), and is then asked again.
    async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl>;
    /// Sign in. Only `heph auth login` calls it, under the state's lock.
    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &serde_json::Value,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport>;
    /// What the state says now about this credential's sign-in. Called by
    /// `heph auth status` only, for a state that is signed in; it reads the
    /// state through `ctx` and runs no command.
    async fn status(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus>;
}

/// What the host hands a sign-in: the source's context, plus the terminal.
///
/// A [`HostRefusal`] from any of its calls ends the login with that refusal,
/// on either transport. Across the cdylib seam the call ends at once (the
/// source's future is dropped). In process, the host ends the login with the
/// refusal when the source returns, whatever the source returned. A source
/// propagates it (`?`) and does nothing after it.
#[async_trait::async_trait]
pub trait LoginContext: SourceContext {
    /// Run a command that owns the terminal. Its env is the acquire allowlist,
    /// the display variables and the source's pass-through set, then
    /// `req.env`. Its cwd is the state directory. Its program resolves through
    /// the source's tools as acquire's does. With no terminal, its stdin is
    /// empty and its output goes to heph's stderr. A non-zero exit is
    /// returned, not failed: the source says what it means. When the user's
    /// Ctrl-C ends it (SIGINT, or its own exit 130), the login is cancelled: a
    /// [`CancelledError`](crate::error::CancelledError).
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit>;
    /// A choice, answered by the host's policy and stored.
    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_control_keeps_text_and_escapes_controls() {
        assert_eq!(escape_control("Dév"), "Dév");
        assert_eq!(escape_control("a\x1b[2Jb"), "a\\u{1b}[2Jb");
        assert_eq!(escape_control("a\u{9b}b"), "a\\u{9b}b");
        assert_eq!(escape_control("a\nb"), "a\\nb");
    }

    #[test]
    fn choice_unavailable_names_the_variable_and_options() {
        let c = ChoiceUnavailable {
            addr: "//auth:x".into(),
            subject: "account 1".into(),
            id: "role".into(),
            options: vec!["A".into(), "B\x1b".into()],
            var: "HEPH_P_ROLE_1".into(),
            hint: Some("set `role = …`".into()),
        };
        let text = c.to_string();
        assert!(text.contains("offers 2 options for role,"), "{text}");
        assert!(text.contains("A, B\\u{1b}"), "{text}");
        assert!(text.contains("HEPH_P_ROLE_1=<role> heph auth login //auth:x"));
        assert!(text.ends_with("or set `role = …`"), "{text}");
    }

    #[test]
    fn login_request_fields_default() {
        let r: LoginRequest = serde_json::from_str("{}").expect("de");
        assert_eq!(r, LoginRequest::default());
    }
}
