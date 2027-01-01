//! The credential presenter interface: what a plugin implements to give
//! acquired material to a tool, and the rules the host enforces on every
//! presenter.
//!
//! A presenter is **pure**: [`CredentialPresenter::present`]
//! returns rendered values (environment variables, file bytes, helper shim
//! names, config sections) and never writes anything. The host writes the
//! files at `0600` into the presentation directory, and the helper shims
//! into a directory it owns. It checks every name the presenter produced
//! against the presenter's static [`PresenterDecl`]. Every call into a
//! presenter runs behind [`guarded_async`] ([`guarded`] for its declaration),
//! so a panic at any poll fails the presentation and not the process.
//!
//! Every type a presenter gets or returns is plain data (`serde` both ways),
//! so the same calls work for a presenter in a loaded plugin.

pub mod declare;
pub mod kit;
pub mod sign_in;
pub mod source;

use anyhow::Context as _;
use hcore::diagnostic::escape_control;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{ParamType, StructField};
use hcore::suggest::{did_you_mean_text, suggest};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long before its stated expiry material stops being handed out.
///
/// A credential whose *whole* life is shorter than this is still usable (see
/// [`Material::usable_at`]). A secret store's cluster tokens can live for 30
/// seconds, and they are what most needs a callback presentation.
pub const SKEW_MARGIN: Duration = Duration::from_secs(60);

/// Acquired credential material.
///
/// The one type in heph that holds a secret. It is never hashed, never packed
/// into an artifact, never put on the event stream, never printed by `inspect`,
/// and its `Debug` deliberately shows only field *names*. Its serde form is the
/// credential store's disk format, and it is what a presenter plugin decodes:
/// it must not change.
///
/// A field is added only as `#[serde(default, skip_serializing_if = …)]`, as
/// `env_digest` and `expiry_note` are. An entry written without the field then
/// still loads, and material that leaves it unset serializes to the same bytes
/// as without it.
///
/// [`ExpiryNote`] and [`NoJwtExp`] are closed on disk: an older heph does not
/// decode a variant that a newer one added. Each reader fails safely. The store
/// drops an entry it cannot decode, which is a miss that acquires again. A
/// presenter plugin's decode fails with an error that names the request.
#[derive(Clone, Default, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Material {
    /// Named string values, reachable from a presentation as `${<name>}`.
    pub fields: BTreeMap<String, String>,
    /// Named files, reachable as `${file:<name>}`. Either a host path a
    /// `passthrough` source exposed in place, or a file this store owns.
    pub files: BTreeMap<String, PathBuf>,
    /// Absolute expiry, in Unix seconds. `None` means the source reported none
    /// and the declaration set no `ttl`.
    pub expires_at: Option<u64>,
    /// Set by a source whose material, or the request that fetched it, was
    /// derived from host environment values its declaration names (an `env`
    /// source's names, a `$VAR` in an http template). It is a digest of those
    /// values. For a value that must not be hashed, it is a digest of what
    /// tells it from every other (a private key's public half). The `HOME` an
    /// acquire is handed and `~` expansion do not count.
    ///
    /// The host never persists such material to the disk tier, whatever its
    /// expiry: on a reused machine the next job's environment is another
    /// identity. The host folds the digest into the key the material was
    /// acquired under, so a credential acquired through it gets another key
    /// when the values change. It strips the digest before the material goes
    /// anywhere else.
    ///
    /// Serde-defaulted and left out when unset: material from a source that
    /// predates it reads as derived from nothing, and the disk format of every
    /// entry the host may write stays the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_digest: Option<String>,
    /// Where `expires_at` came from, when it is not simply what the source
    /// reported, or why a source that reads one found none. `heph auth
    /// explain` names it. It selects nothing and reaches no hash.
    ///
    /// Serde-defaulted and left out when unset, like `env_digest`: an entry
    /// from a heph without this field reads as "as reported", and every entry
    /// that leaves it unset keeps its disk form byte for byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_note: Option<ExpiryNote>,
}

/// [`Material::expiry_note`]: what heph knows about where an expiry came
/// from. Absent means the source reported `expires_at` as it is (or reported
/// none and nothing filled one in).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum ExpiryNote {
    /// A declared `ttl` (the source's or the credential's) filled it in.
    Ttl,
    /// The `exp` claim of the JWT the source's `expires = {"jwt_exp": …}`
    /// names.
    JwtExp,
    /// The source names a JWT for its expiry and the JWT gave none usable, so
    /// the material has no expiry.
    NoJwtExp(NoJwtExp),
}

/// Why a JWT gave no expiry. Carries no byte of the token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum NoJwtExp {
    /// The named field is absent, or not a string.
    NotAString,
    /// Not three `.`-separated segments: opaque, or encrypted (JWE).
    NotAJwt,
    /// The payload is over the size a JWT's claims may take.
    TooLarge,
    /// The payload is not base64url.
    NotBase64,
    /// The payload is not a JSON object.
    NotJson,
    /// The claims have no `exp`.
    NoExp,
    /// `exp` is not a non-negative whole number of seconds.
    NotAnInteger,
    /// `exp` is not after now.
    Past,
    /// `exp` is too far from now to be a short-lived token's expiry.
    TooFar,
}

impl std::fmt::Display for NoJwtExp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotAString => "the field is missing or not a string",
            Self::NotAJwt => "it is not a JWT (three dot-separated segments)",
            Self::TooLarge => "its payload is over 16 KiB",
            Self::NotBase64 => "its payload is not base64url",
            Self::NotJson => "its payload is not a JSON object",
            Self::NoExp => "its claims have no `exp`",
            Self::NotAnInteger => "its `exp` is not a whole number of seconds",
            Self::Past => "its `exp` has passed",
            Self::TooFar => "its `exp` is more than a year away",
        })
    }
}

/// Names only, so that a `{material:?}` in a log line, a span field or a panic
/// message can never leak a token.
impl std::fmt::Debug for Material {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Material")
            .field("fields", &self.fields.keys().collect::<Vec<_>>())
            .field("files", &self.files.keys().collect::<Vec<_>>())
            .field("expires_at", &self.expires_at)
            .field("env_derived", &self.env_digest.is_some())
            .field("expiry_note", &self.expiry_note)
            .finish()
    }
}

impl Material {
    pub fn with_fields(mut self, fields: BTreeMap<String, String>) -> Self {
        self.fields = fields;
        self
    }

    pub fn with_files(mut self, files: BTreeMap<String, PathBuf>) -> Self {
        self.files = files;
        self
    }

    pub fn with_expires_at(mut self, expires_at: u64) -> Self {
        self.expires_at = Some(expires_at);
        self
    }

    pub fn with_env_digest(mut self, env_digest: impl Into<String>) -> Self {
        self.env_digest = Some(env_digest.into());
        self
    }

    pub fn with_expiry_note(mut self, expiry_note: ExpiryNote) -> Self {
        self.expiry_note = Some(expiry_note);
        self
    }

    /// Whether this material may still be handed to a target at `now`.
    ///
    /// Material with no expiry is always usable. It is also never written to
    /// disk, so each process acquires it again and it is not trusted forever.
    ///
    /// The margin shrinks for short-lived material. Otherwise a token whose
    /// total life is under a minute would never be usable, and a callback
    /// presentation exists to serve those tokens.
    ///
    /// An `expires_at` too far out for a `SystemTime` is no expiry.
    pub fn usable_at(&self, now: SystemTime, acquired_at: SystemTime) -> bool {
        let Some(expiry) = self.expiry() else {
            return true;
        };
        let lifetime = expiry.duration_since(acquired_at).unwrap_or(Duration::ZERO);
        let margin = SKEW_MARGIN.min(lifetime / 2);
        expiry
            .checked_sub(margin)
            .is_some_and(|usable_until| now < usable_until)
    }

    /// The absolute expiry as a wall time, or `None` when there is none.
    ///
    /// `expires_at` comes from a source, so it can be any `u64`: one past what a
    /// `SystemTime` holds is treated as no expiry rather than a panic.
    pub fn expiry(&self) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(Duration::from_secs(self.expires_at?))
    }

    /// Every secret string in this material, for the log redactor.
    ///
    /// Field values only: a file *path* is not a secret, and redacting it would
    /// damage ordinary output. The contents of a file are not redacted: files
    /// are `0600` inside a sandbox that is deleted when the run ends.
    pub fn secrets(&self) -> impl Iterator<Item = &str> {
        self.fields.values().map(String::as_str)
    }

    /// The first field present under any of `spellings`.
    pub fn field(&self, spellings: &[&str]) -> Option<&str> {
        spellings
            .iter()
            .find_map(|n| self.fields.get(*n))
            .map(String::as_str)
    }
}

/// An environment variable name a presenter may produce.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum EnvName {
    /// Exactly this name, compared byte for byte.
    Exact(String),
    /// `<prefix><n>` for a decimal `n`: an indexed family. Only under a
    /// prefix the presenter owns ([`PresenterDecl::env_prefixes`]).
    Indexed(String),
}

impl EnvName {
    fn matches(&self, name: &str) -> bool {
        match self {
            Self::Exact(n) => n == name,
            Self::Indexed(prefix) => name
                .strip_prefix(prefix.as_str())
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())),
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Exact(n) | Self::Indexed(n) => n,
        }
    }
}

/// One material field a presenter reads, with every spelling it accepts, in
/// the order it tries them (the first present wins).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct AcceptedField {
    pub name: String,
    pub spellings: Vec<String>,
    pub required: bool,
    /// What the declaration can do instead of yielding this field, when a
    /// source does not: the kind check's refusal ([`KindMismatch`]) ends with
    /// it. Typically a presenter setting that supplies the field. Absent on
    /// the wire when unset, so a plugin that predates it still decodes.
    ///
    /// [`KindMismatch`]: source::KindMismatch
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

impl AcceptedField {
    pub fn new(name: impl Into<String>, spellings: Vec<String>, required: bool) -> Self {
        Self {
            name: name.into(),
            spellings,
            required,
            hint: None,
        }
    }

    /// The same field, with `hint` for a source that does not yield it.
    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }
}

/// What a presenter may produce, declared once and checked by the host on
/// every render. Anything it renders that is not declared here is refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct PresenterDecl {
    /// Environment variables.
    pub env: Vec<EnvName>,
    /// Files in the credential's presentation directory: one plain component
    /// each.
    pub files: Vec<String>,
    /// A subdirectory of the presentation directory the presenter's files go
    /// into instead (e.g. a tool whose config variable names a directory),
    /// and of the consumer's directory its [`merged_files`](Self::merged_files)
    /// go into. One of its own [`owned_names`](Self::owned_names).
    pub subdir: Option<String>,
    /// Keys of the config sections it hands its [`merge`](CredentialPresenter::merge).
    pub config_keys: Vec<String>,
    /// Files its merge writes into the consumer's presentation directory.
    pub merged_files: Vec<String>,
    /// It merges, though it has neither [`config_keys`](Self::config_keys)
    /// nor [`merged_files`](Self::merged_files), either of which says so by
    /// itself: its merge only sets environment. Unset in a declaration that
    /// has one of the two. Absent from the JSON when unset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merges: bool,
    /// Helper shims the host writes for it, by executable name.
    pub shims: Vec<String>,
    /// Helper shims named once per credential: each `<name>` here is
    /// rendered as [`credential_shim`]`(name, credential)`, which the host
    /// checks against the credential presented. For a tool that resolves a
    /// helper by executable name from one document merged across a
    /// consumer's credentials: the document names each credential's own
    /// shim, so every request reaches the credential that declared it.
    #[serde(default)]
    pub credential_shims: Vec<String>,
    /// The material fields it reads.
    pub accepts: Vec<AcceptedField>,
    /// Whether it answers helper requests ([`CredentialPresenter::respond`]).
    pub responds: bool,
    /// Whether a helper request carries a body on stdin, which the host reads
    /// (bounded by [`HELPER_STDIN_MAX`]) before calling `respond`.
    pub reads_request: bool,
    /// Its names come from the declaration rather than from this list: the
    /// builtin template presenter ([`TEMPLATE_PRESENTER`]) only, whose names
    /// the host checks at render instead.
    pub templated: bool,
    /// The material kinds it defines: each name once across every registered
    /// presenter.
    #[serde(default)]
    pub kinds: Vec<source::MaterialKindDecl>,
    /// Environment names that select content rather than carry material: no
    /// presenter may declare one, this one included. Compared with ASCII case
    /// folded.
    #[serde(default)]
    pub content_selectors: Vec<String>,
    /// Environment name prefixes it owns exclusively: no other presenter may
    /// produce a name under one, and an [`EnvName::Indexed`] family must be
    /// under one. A prefix two presenters claim is refused at registration.
    #[serde(default)]
    pub env_prefixes: Vec<String>,
    /// Names in a presentation directory it owns exclusively (a file, its
    /// [`subdir`](Self::subdir), its merged files): no other presenter may
    /// name one, in any case. A name two presenters claim is refused at
    /// registration.
    #[serde(default)]
    pub owned_names: Vec<String>,
    /// Whether every source of one credential must make the same
    /// [`check`](CredentialPresenter::check) claims of it: a tool selecting a
    /// claim would otherwise reach a different identity, or none, depending
    /// on which source won.
    #[serde(default)]
    pub uniform_claims: bool,
    /// Environment names through which a tool reads this presenter's
    /// identity without it, so a presentation setting one in its `env`
    /// counts as presenting through it.
    #[serde(default)]
    pub env_claim: Option<EnvClaim>,
    /// The settings a helper naming it takes beside its
    /// [`presenter`](HELPER_PRESENTER_KEY) key, each with its type. The host
    /// types a presentation's `helper` from every registered presenter's
    /// ([`helper_union`]), so a BUILD file and the editor check each key and
    /// value before the presenter is called. Empty: a helper naming it takes
    /// no setting. Its [`check`](CredentialPresenter::check) stays the
    /// authority on what a config means.
    #[serde(default)]
    pub helper_fields: Vec<HelperField>,
    /// An HTTP listener the host opens for each credential presented through
    /// it as a helper, answered by [`serve`](CredentialPresenter::serve).
    /// The host hands its address to [`present`](CredentialPresenter::present)
    /// ([`PresentRequest::listener`]); what the target is told of it is
    /// whatever `present` renders into its declared [`env`](Self::env).
    /// Absent from the JSON when unset, so an older host reads none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener: Option<ListenerDecl>,
}

/// One setting a helper naming a presenter takes
/// ([`PresenterDecl::helper_fields`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HelperField {
    pub name: String,
    pub ty: HelperFieldType,
}

impl HelperField {
    pub fn new(name: impl Into<String>, ty: HelperFieldType) -> Self {
        Self {
            name: name.into(),
            ty,
        }
    }
}

/// The type of a [`HelperField`]'s value: the shapes a presenter's config is
/// decoded from. Serialized as `"string"`, `"bool"`, `"int"`, `"strings"` or
/// `{"one_of": [...]}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum HelperFieldType {
    String,
    Bool,
    Int,
    /// A list of strings.
    Strings,
    /// One of these strings.
    OneOf(Vec<String>),
}

impl HelperFieldType {
    /// The signature type of a value of this type.
    pub fn param_type(&self) -> ParamType {
        match self {
            Self::String => ParamType::String,
            Self::Bool => ParamType::Bool,
            Self::Int => ParamType::Int,
            Self::Strings => ParamType::list(ParamType::String),
            Self::OneOf(values) => ParamType::one_of(values.iter().cloned()),
        }
    }
}

/// The key a helper dict names its presenter component under:
/// `helper = {"presenter": "<plugin>.<name>", …}`.
pub const HELPER_PRESENTER_KEY: &str = "presenter";

/// The name the host defines a presentation's `helper` type under
/// ([`ParamType::Named`]), once every plugin has registered.
pub const HELPER_TYPE: &str = "credential.helper";

/// A presentation's `helper` as a signature or schema writes it: the type
/// the host defines as [`HELPER_TYPE`] from the registered presenters
/// ([`helper_union`]). Outside an engine that type is not defined, and this is
/// any helper naming any presenter ([`any_helper`]).
pub fn helper_ty() -> ParamType {
    ParamType::named(HELPER_TYPE, any_helper())
}

/// A helper naming any presenter: a component, or a dict beside settings of
/// any type a [`HelperField`] may have.
fn any_helper() -> ParamType {
    ParamType::union(vec![
        ParamType::String,
        ParamType::map(ParamType::union(vec![
            ParamType::String,
            ParamType::Bool,
            ParamType::Int,
            ParamType::list(ParamType::String),
        ])),
    ])
}

/// A helper dict naming `component`: its [`HELPER_PRESENTER_KEY`] and exactly
/// the settings `fields` declares, in order.
pub fn helper_dict_ty(component: &str, fields: &[HelperField]) -> ParamType {
    ParamType::Struct(
        std::iter::once(StructField::new(
            HELPER_PRESENTER_KEY,
            ParamType::literal(component),
        ))
        .chain(
            fields
                .iter()
                .map(|f| StructField::new(f.name.as_str(), f.ty.param_type())),
        )
        .collect(),
    )
}

/// The `helper` type of a set of presenters: one of their components (the
/// shorthand), or the helper dict ([`helper_dict_ty`]) of one of them. It is
/// sorted by component, so the type does not depend on registration order.
///
/// A helper that names an unknown component stays as open as [`helper_ty`]'s
/// fallback. Its plugin may only be missing from the config: the engine
/// refuses that with an error naming the plugin to add, and a type error must
/// not come first. A dict naming a known component is checked against that
/// component's dict alone, because the `presenter` key is the union's tag
/// ([`ParamType::Union`]). So a setting it does not take, or a value of the
/// wrong type, is refused.
pub fn helper_union<'a>(
    presenters: impl IntoIterator<Item = (&'a str, &'a [HelperField])>,
) -> ParamType {
    let mut presenters: Vec<(&str, &[HelperField])> = presenters.into_iter().collect();
    presenters.sort_unstable_by_key(|(c, _)| *c);
    let names = presenters.iter().map(|(c, _)| ParamType::literal(*c));
    let dicts = presenters.iter().map(|(c, f)| helper_dict_ty(c, f));
    ParamType::union(names.chain(dicts).chain([any_helper()]).collect())
}

/// Check `config`, a helper dict without its [`HELPER_PRESENTER_KEY`], against
/// the settings `presenter` declares: it refuses exactly what [`helper_union`]
/// does. A plugin calls it, because the host does not type a target that names
/// the credential driver itself, and its config arrives unchecked.
///
/// No setting is required by its declaration, so a missing one passes both.
/// The error names the setting and the types, and never quotes a value.
pub fn check_helper_config(
    presenter: &str,
    fields: &[HelperField],
    config: &Value,
) -> anyhow::Result<()> {
    let config = match config {
        Value::Map(config) => config,
        // No config at all.
        Value::Null() => return Ok(()),
        _ => anyhow::bail!("the settings of the presenter `{presenter}` are not a dict"),
    };
    // The first by name, so the message does not depend on hash order.
    let settings: BTreeMap<_, _> = config.iter().collect();
    for (name, value) in settings {
        let shown = escape_control(name);
        let Some(field) = fields.iter().find(|f| f.name == *name) else {
            let near = suggest(name, fields.iter().map(|f| f.name.as_str()));
            let near = did_you_mean_text(&near).map_or(String::new(), |near| format!(" ({near})"));
            let declared = fields
                .iter()
                .map(|f| format!("`{}: {}`", f.name, f.ty.param_type().render()));
            let declared = match fields.is_empty() {
                true => "none".to_owned(),
                false => declared.collect::<Vec<_>>().join(", "),
            };
            anyhow::bail!(
                "`helper.{shown}` is not a setting of the presenter `{presenter}`{near}: it takes \
                 {declared}"
            );
        };
        let ty = field.ty.param_type();
        if !ty.matches(value) {
            let got = match (&field.ty, value) {
                // `describe_mismatch` would quote it.
                (HelperFieldType::OneOf(_), Value::String(_)) => "another string".to_owned(),
                _ => ty.describe_mismatch(value),
            };
            anyhow::bail!(
                "`helper.{shown}` has the wrong type for the presenter `{presenter}`: expected \
                 {}, got {got}",
                ty.render()
            );
        }
    }
    Ok(())
}

/// What a presenter's HTTP listener forwards to it ([`PresenterDecl::listener`]).
///
/// The host binds `127.0.0.1` on a port the kernel picks, once per credential
/// presented through it in one run, and closes it when the run ends. It checks
/// no peer: any local process may connect while the run lasts. For every
/// presenter, the host does check that a request's `Host` is exactly the bound
/// address: a web page that rebinds its own name to 127.0.0.1 is refused. It
/// answers nothing once the run has ended.
///
/// Every request then goes to the presenter's
/// [`admit`](CredentialPresenter::admit) before any material is fetched for
/// it. Only an admitted one goes to [`serve`](CredentialPresenter::serve). A
/// presenter that needs a caller to prove it was handed the presentation
/// compares, in `admit`, the [`ListenerHandle::secret`] it rendered with what
/// the request carries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ListenerDecl {
    /// Request headers handed to `serve`, by name, compared with ASCII case
    /// folded. Every other header is dropped.
    #[serde(default)]
    pub headers: Vec<String>,
    /// Whether `serve` is handed the request body, at most
    /// [`LISTENER_BODY_MAX_BYTES`]. A larger one is refused (413) before the
    /// presenter is called. When unset, no body is read.
    #[serde(default)]
    pub body: bool,
    /// What to do when a consumer cannot reach the listener, in the
    /// presenter's own words (e.g. the option that presents without one).
    /// The host appends it to the refusal of a run whose runner says its
    /// process has no route to the listener
    /// (`HostRoute::route_to_client`). Empty: the refusal has no remedy to
    /// name.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub unreachable_hint: String,
}

impl ListenerDecl {
    pub fn with_headers(mut self, headers: Vec<String>) -> Self {
        self.headers = headers;
        self
    }

    pub fn with_body(mut self, body: bool) -> Self {
        self.body = body;
        self
    }

    pub fn with_unreachable_hint(mut self, unreachable_hint: impl Into<String>) -> Self {
        self.unreachable_hint = unreachable_hint.into();
        self
    }
}

/// The most bytes of a request body a listener reads ([`ListenerDecl::body`]).
pub const LISTENER_BODY_MAX_BYTES: usize = 64 * 1024;

/// The listener the host opened for one presentation
/// ([`PresenterDecl::listener`]), as [`present`](CredentialPresenter::present)
/// is handed it. Both values change on every run and are never part of any
/// hash. Its `Debug`, and that of a [`PresentRequest`] carrying it, prints the
/// secret's length and not the secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ListenerHandle {
    /// `127.0.0.1:<port>`.
    pub address: String,
    /// A random value the host made for this listener, the same in every
    /// [`ServeRequest`] it forwards ([`ServeRequest::secret`]). A presenter
    /// may render it into what the tool is handed, and refuse a request that
    /// does not carry it: no other local process can then get an answer. The
    /// host removes it from the run's log.
    pub secret: String,
}

impl ListenerHandle {
    pub fn new(address: impl Into<String>, secret: impl Into<String>) -> Self {
        Self {
            address: address.into(),
            secret: secret.into(),
        }
    }
}

impl std::fmt::Debug for ListenerHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ListenerHandle")
            .field("address", &self.address)
            .field("secret", &Redacted(self.secret.len()))
            .finish()
    }
}

/// A secret or a body in a `Debug`: its length, never its bytes.
struct Redacted(usize);

impl std::fmt::Debug for Redacted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "<redacted, {} bytes>", self.0)
    }
}

/// Named values in a `Debug`: every name, and of each value its length.
struct RedactedValues<I>(I);

impl<'a, V, I> std::fmt::Debug for RedactedValues<I>
where
    V: AsRef<[u8]> + 'a,
    I: Iterator<Item = (&'a String, &'a V)> + Clone,
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_map()
            .entries(self.0.clone().map(|(k, v)| (k, Redacted(v.as_ref().len()))))
            .finish()
    }
}

/// [`RedactedValues`] of a list of pairs.
fn redacted_pairs(pairs: &[(String, String)]) -> impl std::fmt::Debug + '_ {
    RedactedValues(pairs.iter().map(|(k, v)| (k, v)))
}

/// What a plugin declares about credentials as a whole, beside any presenter
/// it has: a plugin with no presenter may declare these. The host reads it
/// once, at registration, and refuses a clash with any registered plugin's,
/// whichever registered first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct PluginCredentialDecl {
    /// The CI systems the plugin recognizes, each named by a source's `when =
    /// "ci:<plugin>.<name>"` (or `ci:<plugin>`, for an empty name), the way
    /// every plugin component is named: each name once.
    #[serde(default)]
    pub ci_detectors: Vec<CiDetector>,
    /// The identity-token providers the plugin's functions mint for, each
    /// referenced as `<plugin>.<name>` (or `<plugin>`, for an empty name) by
    /// a source-constructing function (the auth plugin's
    /// `oidc("<plugin>.<name>")`, for example): each reference once, and each
    /// function one the plugin registers.
    #[serde(default)]
    pub id_token_providers: Vec<IdTokenProvider>,
}

impl PluginCredentialDecl {
    pub fn with_ci_detectors(mut self, ci_detectors: Vec<CiDetector>) -> Self {
        self.ci_detectors = ci_detectors;
        self
    }

    pub fn with_id_token_providers(mut self, id_token_providers: Vec<IdTokenProvider>) -> Self {
        self.id_token_providers = id_token_providers;
        self
    }

    /// Whether it declares nothing.
    pub fn is_empty(&self) -> bool {
        self.ci_detectors.is_empty() && self.id_token_providers.is_empty()
    }
}

/// A CI system a plugin recognizes by one environment variable the system
/// sets on every job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct CiDetector {
    /// As a plugin declares it, the local name: `when =
    /// "ci:<plugin>.<name>"` (`ci:<plugin>` when empty). As the host's
    /// registry ([`Reservations::ci_detectors`]) lists it, that whole
    /// `<plugin>.<name>`.
    pub name: String,
    /// The variable the system sets.
    pub env: String,
    /// The value it holds, compared with ASCII case folded; `None` accepts
    /// any non-empty value.
    #[serde(default)]
    pub value: Option<String>,
}

impl CiDetector {
    /// A detector matching any non-empty `env`.
    pub fn new(name: &str, env: &str) -> Self {
        Self {
            name: name.to_string(),
            env: env.to_string(),
            value: None,
        }
    }

    /// Match only when `env` holds `value`.
    #[must_use]
    pub fn value(mut self, value: &str) -> Self {
        self.value = Some(value.to_string());
        self
    }

    /// Whether this job runs in the system, reading the host environment
    /// through `env` (the context the caller was handed).
    pub fn detects(&self, env: &dyn Fn(&str) -> Option<String>) -> bool {
        env(&self.env).is_some_and(|v| match &self.value {
            Some(want) => v.eq_ignore_ascii_case(want),
            None => !v.is_empty(),
        })
    }
}

/// An identity-token provider: minted by `function`, a function of the
/// declaring plugin, called with the source constructor's arguments. A
/// source names it the way every plugin component is named: `<plugin>` when
/// `name` is empty, `<plugin>.<name>` otherwise
/// ([`component_name`](crate::function::component_name)), so
/// `heph.auth.oidc("<plugin>.<name>", …)`. There is no default provider: a
/// source always names one.
///
/// Decoding ignores fields it does not know, so the declaration of an older
/// plugin, which has an `available` field, still loads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct IdTokenProvider {
    /// The local name.
    pub name: String,
    /// The local name of the plugin function, `heph.<plugin>.<function>`.
    pub function: String,
}

impl IdTokenProvider {
    pub fn new(name: &str, function: &str) -> Self {
        Self {
            name: name.to_string(),
            function: function.to_string(),
        }
    }
}

/// A key a presentation claims of its presenter on a consumer: two
/// credentials of one consumer may not claim one key of one presenter. The
/// host compares keys and nothing else; the presenter says what a clash
/// means.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Claim {
    /// What is compared, byte for byte.
    pub key: String,
    /// How a message names it.
    pub label: String,
    /// The presenter's sentence for two credentials claiming it, read after
    /// "the consumer declares both A and B, and …".
    pub clash: String,
}

impl Claim {
    pub fn new(key: impl Into<String>, label: impl Into<String>, clash: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            label: label.into(),
            clash: clash.into(),
        }
    }
}

/// See [`PresenterDecl::env_claim`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct EnvClaim {
    /// The variables, byte for byte.
    pub names: Vec<String>,
    /// What a presentation setting one claims of the presenter, if anything.
    pub claim: Option<Claim>,
    /// Why one of `names` cannot sit beside a presentation through this
    /// presenter, the same credential's or another's.
    pub why: String,
}

impl EnvClaim {
    pub fn new(names: Vec<String>, why: impl Into<String>) -> Self {
        Self {
            names,
            claim: None,
            why: why.into(),
        }
    }

    pub fn with_claim(mut self, claim: Claim) -> Self {
        self.claim = Some(claim);
        self
    }
}

/// One presenter call's slice of a declaration, for the parse-time
/// [`check`](CredentialPresenter::check).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct CheckRequest {
    /// The credential's address, for messages.
    pub credential: String,
    /// The presenter's slice of the declaration, as `present` will get it.
    pub config: serde_json::Value,
    /// The same presentation's `env`: name → template, unrendered.
    pub env: BTreeMap<String, String>,
    /// The same presentation's `files`: name → template, unrendered.
    pub files: BTreeMap<String, String>,
}

impl CheckRequest {
    /// Of a presentation without `env` and `files`.
    pub fn new(credential: impl Into<String>, config: serde_json::Value) -> Self {
        Self {
            credential: credential.into(),
            config,
            env: BTreeMap::new(),
            files: BTreeMap::new(),
        }
    }
}

/// The argv a helper document names to call back into heph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct HelperCall {
    /// The heph binary.
    pub command: PathBuf,
    /// The argv tail that selects the presenter and this credential.
    pub args: Vec<String>,
}

impl HelperCall {
    pub fn new(command: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            command: command.into(),
            args,
        }
    }
}

/// What a host implements behind a [`CredentialHelper`].
#[async_trait::async_trait]
pub trait AnswerHelper: Send + Sync {
    /// See [`CredentialHelper::ask`].
    async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>>;
}

/// Lets a driver ask a credential's presenter for an answer during the run that
/// the credential was presented to
/// ([`CredentialMount::helper`](crate::driver::CredentialMount::helper)).
#[derive(Clone)]
pub struct CredentialHelper(std::sync::Arc<dyn AnswerHelper>);

impl CredentialHelper {
    pub fn new(answers: std::sync::Arc<dyn AnswerHelper>) -> Self {
        Self(answers)
    }

    /// Ask the presenter. `operation` is the word that a tool passes to its
    /// helper, such as git's `get`, at most [`HELPER_OPERATION_MAX`] bytes.
    /// `input` is what the tool writes to the helper's stdin, at most
    /// [`HELPER_STDIN_MAX`] bytes of UTF-8. The answer is at most
    /// [`HELPER_ANSWER_MAX`] bytes. It may hold a secret, so keep it out of
    /// errors, files and the run's output.
    ///
    /// The host refreshes the credential first when it has lapsed. To drop the
    /// future is to stop waiting. After the run has ended, this fails.
    ///
    /// The cache key does not say which identity ran the target. So a driver has
    /// these duties, which the host does not check:
    ///
    /// - Fail the run on an error, on a refusal, and where a credential that the
    ///   run needs has no helper. Never go on without the identity.
    /// - Let no answer select content. Refuse a header that does, such as
    ///   `Accept` or `Range`. Hash whatever else decides which bytes come back.
    /// - The bytes can depend on the identity. Such a target needs a pin, such as
    ///   a checksum, or `cache = False`.
    ///
    /// In a driver that is built into the host, an error of the presenter itself
    /// is a [`PresenterFailed`]. In the driver of a loaded plugin it is an error
    /// like any other.
    pub async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        self.0.ask(operation, input).await
    }
}

impl std::fmt::Debug for CredentialHelper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("CredentialHelper(..)")
    }
}

/// Two are equal when they are the same helper of the same run.
impl PartialEq for CredentialHelper {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(
            std::sync::Arc::as_ptr(&self.0),
            std::sync::Arc::as_ptr(&other.0),
        )
    }
}

impl Eq for CredentialHelper {}

/// The presenter's own error in [`CredentialHelper::ask`], as opposed to a
/// failure to get the credential. Only a driver that is built into the host can
/// find it. It shows the same text as the error it holds.
#[derive(Debug)]
pub struct PresenterFailed(pub anyhow::Error);

impl std::fmt::Display for PresenterFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:#}", self.0)
    }
}

impl std::error::Error for PresenterFailed {}

/// One presentation of one credential's material. Its `Debug` prints the names
/// of the deferred values, which may be secrets, and their lengths.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct PresentRequest {
    /// The credential's address, for messages.
    pub credential: String,
    /// The declaring package. A deferred reference in a presenter's config has
    /// to name its target in full: a relative one (`${read::x}`) fails the run.
    pub package: String,
    pub material: Material,
    /// This presenter's slice of the declaration.
    pub config: serde_json::Value,
    /// Deferred values (`${read://…}`) the host resolved, by full address.
    pub deferred: BTreeMap<String, String>,
    /// Where the host writes this credential's files.
    pub dir: PathBuf,
    /// The files already presented for this credential (material files and
    /// earlier presenters'), name → path.
    pub files: BTreeMap<String, PathBuf>,
    /// The callback argv, when the presentation has a helper. A presenter that
    /// declares nothing to render ([`PresenterDecl::renders_nothing`]) gets none
    /// when it is alone, because nothing could name it.
    pub helper: Option<HelperCall>,
    /// The listener the host opened for this presentation, when the presenter
    /// declares one ([`PresenterDecl::listener`]). Never part of any hash: it
    /// changes on every run. A presenter that declares a listener must refuse
    /// to present when this is `None`. The host then opens no listener (its
    /// ABI drops the field at decode), and the tool would get an address
    /// where nothing answers.
    #[serde(default)]
    pub listener: Option<ListenerHandle>,
    /// What heph named the executables of [`PresenterDecl::credential_shims`]
    /// for this credential, by the declared name. It may be empty:
    /// [`credential_shim`](Self::credential_shim) knows the name either way.
    #[serde(skip)]
    pub credential_shims: BTreeMap<String, String>,
}

impl PresentRequest {
    /// Without deferred values, files, a helper and a listener.
    pub fn new(
        credential: impl Into<String>,
        package: impl Into<String>,
        material: Material,
        config: serde_json::Value,
        dir: impl Into<PathBuf>,
    ) -> Self {
        Self {
            credential: credential.into(),
            package: package.into(),
            material,
            config,
            deferred: BTreeMap::new(),
            dir: dir.into(),
            files: BTreeMap::new(),
            helper: None,
            listener: None,
            credential_shims: BTreeMap::new(),
        }
    }

    /// What the executable that is declared as `name` in
    /// [`PresenterDecl::credential_shims`] is called for this credential.
    pub fn credential_shim(&self, name: &str) -> String {
        match self.credential_shims.get(name) {
            Some(made) => made.clone(),
            None => credential_shim(name, &self.credential),
        }
    }
}

impl std::fmt::Debug for PresentRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            credential,
            package,
            material,
            config,
            deferred,
            dir,
            files,
            helper,
            listener,
            credential_shims,
        } = self;
        f.debug_struct("PresentRequest")
            .field("credential", credential)
            .field("package", package)
            .field("material", material)
            .field("config", config)
            .field("deferred", &RedactedValues(deferred.iter()))
            .field("dir", dir)
            .field("files", files)
            .field("helper", helper)
            .field("listener", listener)
            .field("credential_shims", credential_shims)
            .finish()
    }
}

/// A section of a per-consumer document: the names it claims (a profile, a
/// machine) and its `key = value` entries. Its `Debug` prints the keys and
/// the values' lengths: a value is rendered from the material.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ConfigSection {
    pub claims: Vec<String>,
    pub entries: Vec<(String, String)>,
}

impl ConfigSection {
    pub fn new(claims: Vec<String>, entries: Vec<(String, String)>) -> Self {
        Self { claims, entries }
    }
}

impl std::fmt::Debug for ConfigSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { claims, entries } = self;
        f.debug_struct("ConfigSection")
            .field("claims", claims)
            .field("entries", &redacted_pairs(entries))
            .finish()
    }
}

/// What a presenter rendered for one credential. The host writes it. Its
/// `Debug` prints the names of the variables and files, and of each value its
/// length.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Rendered {
    pub env: BTreeMap<String, String>,
    /// File name → bytes, written at `0600` under the presentation directory
    /// (or its declared [`subdir`](PresenterDecl::subdir)).
    pub files: BTreeMap<String, Vec<u8>>,
    /// Shims to write, by declared name.
    pub shims: Vec<String>,
    /// Parts of the consumer's merged document, handed to
    /// [`merge`](CredentialPresenter::merge) with every other credential's.
    pub sections: Vec<ConfigSection>,
    /// One of `files` the mount names as this credential's own netrc
    /// (`CredentialMount::netrc`).
    pub netrc_file: Option<String>,
}

impl Rendered {
    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }

    pub fn with_files(mut self, files: BTreeMap<String, Vec<u8>>) -> Self {
        self.files = files;
        self
    }

    pub fn with_shims(mut self, shims: Vec<String>) -> Self {
        self.shims = shims;
        self
    }

    pub fn with_sections(mut self, sections: Vec<ConfigSection>) -> Self {
        self.sections = sections;
        self
    }
}

impl std::fmt::Debug for Rendered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            env,
            files,
            shims,
            sections,
            netrc_file,
        } = self;
        f.debug_struct("Rendered")
            .field("env", &RedactedValues(env.iter()))
            .field("files", &RedactedValues(files.iter()))
            .field("shims", shims)
            .field("sections", sections)
            .field("netrc_file", netrc_file)
            .finish()
    }
}

/// One credential's part of a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct MergePart {
    pub credential: String,
    pub sections: Vec<ConfigSection>,
}

impl MergePart {
    pub fn new(credential: impl Into<String>, sections: Vec<ConfigSection>) -> Self {
        Self {
            credential: credential.into(),
            sections,
        }
    }
}

/// Every part one presenter rendered for one consumer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct MergeRequest {
    /// The consumer's presentation directory, where merged files land.
    pub dir: PathBuf,
    pub parts: Vec<MergePart>,
}

impl MergeRequest {
    pub fn new(dir: impl Into<PathBuf>, parts: Vec<MergePart>) -> Self {
        Self {
            dir: dir.into(),
            parts,
        }
    }
}

/// A merge's result: files in the consumer's directory, and environment set
/// on every credential that contributed a part. Its `Debug` is as
/// [`Rendered`]'s.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Merged {
    pub files: BTreeMap<String, Vec<u8>>,
    pub env: BTreeMap<String, String>,
}

impl Merged {
    pub fn with_files(mut self, files: BTreeMap<String, Vec<u8>>) -> Self {
        self.files = files;
        self
    }

    pub fn with_env(mut self, env: BTreeMap<String, String>) -> Self {
        self.env = env;
        self
    }
}

impl std::fmt::Debug for Merged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { files, env } = self;
        f.debug_struct("Merged")
            .field("files", &RedactedValues(files.iter()))
            .field("env", &RedactedValues(env.iter()))
            .finish()
    }
}

/// A helper request from a calling tool. Its `Debug` prints the length of
/// `stdin`: a tool that stores a credential writes it there.
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RespondRequest {
    /// What the tool appended: `get`, `store`, `erase`.
    pub operation: Option<String>,
    /// The request body, already bounded and decoded by the host.
    pub stdin: String,
    pub material: Material,
    /// The presenter's slice of the declaration, when the host knows it. A
    /// presenter that matches requests matches against it.
    pub config: Option<serde_json::Value>,
}

impl RespondRequest {
    pub fn new(stdin: impl Into<String>, material: Material) -> Self {
        Self {
            operation: None,
            stdin: stdin.into(),
            material,
            config: None,
        }
    }
}

impl std::fmt::Debug for RespondRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            operation,
            stdin,
            material,
            config,
        } = self;
        f.debug_struct("RespondRequest")
            .field("operation", operation)
            .field("stdin", &Redacted(stdin.len()))
            .field("material", material)
            .field("config", config)
            .finish()
    }
}

/// One HTTP request the host's listener received for a presentation
/// ([`PresenterDecl::listener`]). Its `Debug` prints the lengths of the query,
/// the body and the secret, not their bytes, and of the headers the names: a
/// query or a body may carry the secret (a token request's `refresh_token`).
#[derive(Clone, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ServeRequest {
    /// The request method, as sent (`GET`).
    pub method: String,
    /// The path, percent-encoding left as sent.
    pub path: String,
    /// The query string, without its `?`.
    #[serde(default)]
    pub query: Option<String>,
    /// The headers the declaration names that the request carried, by
    /// lowercased name; a repeated header's values joined with `, `.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// The request body, when the declaration asks for it
    /// ([`ListenerDecl::body`]); empty otherwise.
    #[serde(default)]
    pub body: Vec<u8>,
    /// The listener's secret ([`ListenerHandle::secret`]), to compare with
    /// what the request carries.
    #[serde(default)]
    pub secret: String,
    /// The current material, refreshed from the chain when it had lapsed;
    /// `None` when that failed, with the reason in `material_error`. Always
    /// `None` in [`admit`](CredentialPresenter::admit), which runs before
    /// any is fetched.
    #[serde(default)]
    pub material: Option<Material>,
    /// Why there is no material: for the response, so the calling tool can
    /// say it.
    #[serde(default)]
    pub material_error: Option<String>,
    /// The presenter's slice of the declaration.
    #[serde(default)]
    pub config: serde_json::Value,
}

impl ServeRequest {
    pub fn new(method: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            method: method.into(),
            path: path.into(),
            query: None,
            headers: BTreeMap::new(),
            body: Vec::new(),
            secret: String::new(),
            material: None,
            material_error: None,
            config: serde_json::Value::Null,
        }
    }
}

impl std::fmt::Debug for ServeRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServeRequest")
            .field("method", &self.method)
            .field("path", &self.path)
            .field("query", &self.query.as_ref().map(|q| Redacted(q.len())))
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body", &Redacted(self.body.len()))
            .field("secret", &Redacted(self.secret.len()))
            .field("material", &self.material)
            .field("material_error", &self.material_error)
            .field("config", &self.config)
            .finish()
    }
}

/// The listener's answer to one [`ServeRequest`]. Its `Debug` prints the
/// headers' names, and the lengths of their values and of the body.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ServeResponse {
    /// The HTTP status code.
    pub status: u16,
    /// Response headers, in order.
    #[serde(default)]
    pub headers: Vec<(String, String)>,
    /// The body, at most [`RENDERED_MAX_BYTES`].
    #[serde(default)]
    pub body: Vec<u8>,
}

impl ServeResponse {
    /// An answer without headers and body.
    pub fn new(status: u16) -> Self {
        Self {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn with_headers(mut self, headers: Vec<(String, String)>) -> Self {
        self.headers = headers;
        self
    }

    pub fn with_body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }
}

impl std::fmt::Debug for ServeResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            status,
            headers,
            body,
        } = self;
        f.debug_struct("ServeResponse")
            .field("status", status)
            .field("headers", &redacted_pairs(headers))
            .field("body", &Redacted(body.len()))
            .finish()
    }
}

/// A presenter's judgement of one listener request, before the host fetches
/// any material for it ([`CredentialPresenter::admit`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Admission {
    /// The request may have the material: the host fetches it (refreshing
    /// it when it has lapsed) and hands the request to
    /// [`serve`](CredentialPresenter::serve).
    Admit,
    /// The request is refused with this answer. The host writes it back and
    /// fetches nothing: no refresh starts for it.
    Refuse(ServeResponse),
}

/// A presenter: one wire format, rendered from material.
///
/// Every call but [`name`](Self::name) and [`declaration`](Self::declaration)
/// is a future. The host may drop it at any await, when the run it renders for
/// is cancelled or ends, or when the connection it answers closes. So a call
/// must hold nothing that its own drop does not release.
///
/// The host sets no deadline for a run's first presentation: a presenter that
/// never answers holds it until the run is stopped. The rewrite of a run's
/// files with newer material has a deadline, and fails past it.
#[async_trait::async_trait]
pub trait CredentialPresenter: Send + Sync {
    /// The local name; the component is `<plugin>.<local>`.
    fn name(&self) -> &str;
    /// What it may produce. Called once, at registration.
    fn declaration(&self) -> PresenterDecl;
    /// Render one credential's presentation. Pure: writes nothing.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered>;
    /// The material fields one presentation with `config` reads. At parse, the
    /// host checks that the credential's kind yields them. The declaration's
    /// by default; a templated presenter answers from its templates.
    async fn requires(&self, _config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        Ok(self.declaration().accepts)
    }
    /// Check one presentation's slice of a declaration, at parse, before
    /// anything is acquired: refuse a config this presenter cannot render,
    /// and return the [`Claim`]s it makes on the consumer. None by default.
    ///
    /// A plugin that `plugin_sdk::export!` exports is asked this, and
    /// [`requires`](Self::requires), only once the config's names and types are
    /// those of its [`helper_fields`](PresenterDecl::helper_fields): what is
    /// left to refuse here is a setting that is missing, and what a type does
    /// not say.
    async fn check(&self, _req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        Ok(Vec::new())
    }
    /// Merge every credential's [`Rendered::sections`] for one consumer.
    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        if req.parts.is_empty() {
            return Ok(Merged::default());
        }
        anyhow::bail!("presenter `{}` merges nothing", self.name())
    }
    /// Answer a helper request: the bytes the calling tool reads on stdout.
    async fn respond(&self, _req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("presenter `{}` answers no helper request", self.name())
    }
    /// Judge one request to the presentation's HTTP listener
    /// ([`PresenterDecl::listener`]) before any material is fetched for it:
    /// whether the caller may have it at all. For example, the request must
    /// carry the [`secret`](ServeRequest::secret) the presentation rendered.
    /// The request is the one [`serve`](Self::serve) would be handed, the body
    /// included when declared, but `material` and `material_error` are always
    /// `None`. Pure: the host writes a refusal back itself.
    ///
    /// The host fetches the material only for a request this admits, and the
    /// fetch may run the credential's source to refresh it. So a local process
    /// that cannot prove it was handed the presentation starts no refresh, and
    /// holds none of the listener's connection slots while one runs.
    ///
    /// The default refuses every request, with an error the host answers as
    /// a 500: a presenter that declares a listener must say what it admits. A
    /// presenter whose protocol carries nothing to check returns
    /// [`Admission::Admit`] itself. Any local process may then make the run
    /// refresh.
    async fn admit(&self, _req: &ServeRequest) -> anyhow::Result<Admission> {
        anyhow::bail!(
            "presenter `{}` admits no listener request: it does not implement `admit`",
            self.name()
        )
    }
    /// Answer one request to the presentation's HTTP listener
    /// ([`PresenterDecl::listener`]) that [`admit`](Self::admit) admitted,
    /// with the current material. Pure: the host writes the response.
    ///
    /// An answer must never carry anything that selects content (a project,
    /// a region, an account to work in): those are the consumer's hashed
    /// inputs, and a presentation reaches no hash. The host cannot check
    /// what an answer means, so the presenter must keep this rule: answer
    /// what the protocol needs to hand over the material, and refuse
    /// everything else (404).
    async fn serve(&self, _req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        anyhow::bail!("presenter `{}` serves no listener", self.name())
    }
}

/// A template referred to something the presentation does not hold: a field
/// the source did not yield, a file not presented. Typed so the host can point
/// at the declaration rather than the consumer.
#[derive(Debug)]
pub struct UnknownPresentRef(pub String);

impl std::fmt::Display for UnknownPresentRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnknownPresentRef {}

/// A helper request no declared registry or host covers. Nothing is written
/// on stdout.
#[derive(Debug)]
pub struct UnmatchedRequest {
    /// What the request asked for, as the presenter reads it.
    pub asked: String,
    /// What the presentation declares.
    pub declared: Vec<String>,
}

impl std::fmt::Display for UnmatchedRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the request for {:?} matches none of the declared {}",
            self.asked,
            if self.declared.is_empty() {
                "nothing".to_string()
            } else {
                self.declared.join(", ")
            }
        )
    }
}

impl std::error::Error for UnmatchedRequest {}

/// The builtin template presenter: the only one whose names come from the
/// declaration.
pub const TEMPLATE_PRESENTER: &str = "auth.template";

/// The prefix of every variable that belongs to heph. No loaded plugin's
/// presenter may claim one, not even one that no heph uses yet.
pub const HEPH_ENV_PREFIX: &str = "HEPH_";

impl PresenterDecl {
    pub fn with_env(mut self, env: Vec<EnvName>) -> Self {
        self.env = env;
        self
    }

    pub fn with_files(mut self, files: Vec<String>) -> Self {
        self.files = files;
        self
    }

    pub fn with_subdir(mut self, subdir: impl Into<String>) -> Self {
        self.subdir = Some(subdir.into());
        self
    }

    pub fn with_config_keys(mut self, config_keys: Vec<String>) -> Self {
        self.config_keys = config_keys;
        self
    }

    pub fn with_merged_files(mut self, merged_files: Vec<String>) -> Self {
        self.merged_files = merged_files;
        self
    }

    pub fn with_merges(mut self, merges: bool) -> Self {
        self.merges = merges;
        self
    }

    pub fn with_shims(mut self, shims: Vec<String>) -> Self {
        self.shims = shims;
        self
    }

    pub fn with_credential_shims(mut self, credential_shims: Vec<String>) -> Self {
        self.credential_shims = credential_shims;
        self
    }

    pub fn with_accepts(mut self, accepts: Vec<AcceptedField>) -> Self {
        self.accepts = accepts;
        self
    }

    pub fn with_responds(mut self, responds: bool) -> Self {
        self.responds = responds;
        self
    }

    pub fn with_reads_request(mut self, reads_request: bool) -> Self {
        self.reads_request = reads_request;
        self
    }

    pub fn with_kinds(mut self, kinds: Vec<source::MaterialKindDecl>) -> Self {
        self.kinds = kinds;
        self
    }

    pub fn with_content_selectors(mut self, content_selectors: Vec<String>) -> Self {
        self.content_selectors = content_selectors;
        self
    }

    pub fn with_env_prefixes(mut self, env_prefixes: Vec<String>) -> Self {
        self.env_prefixes = env_prefixes;
        self
    }

    pub fn with_owned_names(mut self, owned_names: Vec<String>) -> Self {
        self.owned_names = owned_names;
        self
    }

    pub fn with_uniform_claims(mut self, uniform_claims: bool) -> Self {
        self.uniform_claims = uniform_claims;
        self
    }

    pub fn with_env_claim(mut self, env_claim: EnvClaim) -> Self {
        self.env_claim = Some(env_claim);
        self
    }

    pub fn with_helper_fields(mut self, helper_fields: Vec<HelperField>) -> Self {
        self.helper_fields = helper_fields;
        self
    }

    pub fn with_listener(mut self, listener: ListenerDecl) -> Self {
        self.listener = Some(listener);
        self
    }

    /// Whether the presenter can put nothing in a target's sandbox or
    /// environment. Only a driver can use such a credential, through
    /// [`CredentialMount::helper`](crate::driver::CredentialMount::helper).
    pub fn renders_nothing(&self) -> bool {
        !self.templated
            && self.env.is_empty()
            && self.files.is_empty()
            && self.shims.is_empty()
            && self.credential_shims.is_empty()
            && self.config_keys.is_empty()
            && self.merged_files.is_empty()
    }

    /// Whether the presenter declares the variable `name`, exactly or in an
    /// [`Indexed`](EnvName::Indexed) family.
    pub fn declares_env(&self, name: &str) -> bool {
        self.env.iter().any(|d| d.matches(name))
    }

    /// The first variable it claims that is heph's ([`HEPH_ENV_PREFIX`]), or
    /// `X*` for a prefix `X` that covers one.
    pub fn heph_variable(&self) -> Option<String> {
        let mut env = self.env.iter().map(EnvName::as_str);
        let covers = |prefix: &&String| {
            prefix.starts_with(HEPH_ENV_PREFIX)
                || (!prefix.is_empty() && HEPH_ENV_PREFIX.starts_with(prefix.as_str()))
        };
        env.find(|name| name.starts_with(HEPH_ENV_PREFIX))
            .map(str::to_owned)
            .or_else(|| {
                let prefix = self.env_prefixes.iter().find(covers)?;
                Some(format!("{prefix}*"))
            })
    }

    /// The first name of a file, a directory or an executable it claims that is
    /// one of [`HEPH_FILE_NAMES`], in any case.
    pub fn heph_file(&self) -> Option<&str> {
        let mut names = self.owned_names.iter().chain(self.rendered_names());
        let heph = |name: &&String| HEPH_FILE_NAMES.iter().any(|h| h.eq_ignore_ascii_case(name));
        names.find(heph).map(String::as_str)
    }

    /// The first kind of material it defines that is one of [`HEPH_KINDS`].
    pub fn heph_kind(&self) -> Option<&str> {
        let mut names = self.kinds.iter().map(|kind| kind.name.as_str());
        names.find(|name| HEPH_KINDS.contains(name))
    }

    /// The names it writes under in a presentation directory.
    fn rendered_names(&self) -> impl Iterator<Item = &String> {
        self.files
            .iter()
            .chain(&self.merged_files)
            .chain(&self.shims)
            .chain(&self.credential_shims)
            .chain(&self.subdir)
    }
}

/// Names in a presentation directory that heph's own presenters claim and no
/// loaded plugin's presenter may. Never add to this list: a plugin that is
/// already built may claim any other name. If heph's own presenter claims such
/// a name later, the plugin keeps it.
pub const HEPH_FILE_NAMES: &[&str] = &["netrc"];

/// The kinds of material that heph's own presenters define and no loaded
/// plugin's presenter may. Never add to this list, for the reason given at
/// [`HEPH_FILE_NAMES`].
pub const HEPH_KINDS: &[&str] = &["basic", "bearer", source::FILES_KIND, "id_token"];

/// Names the host uses in a presentation directory itself: the shim
/// directory. Never add to this list: a plugin that is already built may claim
/// any other name. `pin.json`, the helper pin an older heph wrote there, stays
/// reserved. Without that, heph would accept presentations that an older heph
/// refuses.
/// Every other reserved name is a presenter's own
/// ([`PresenterDecl::owned_names`]).
pub const HOST_FILE_NAMES: &[&str] = &["pin.json", "bin"];

/// The most bytes one rendered presentation may hold, files and environment
/// together.
pub const RENDERED_MAX_BYTES: usize = 1024 * 1024;

/// The most bytes a helper request body may hold. The host enforces it, not the
/// presenter.
pub const HELPER_STDIN_MAX: usize = 64 * 1024;

/// The most bytes of the word that a driver adds to a helper request.
pub const HELPER_OPERATION_MAX: usize = 256;

/// Refuses an `operation` over [`HELPER_OPERATION_MAX`]. The error does not quote
/// it.
pub fn check_helper_operation(operation: Option<&str>) -> anyhow::Result<()> {
    anyhow::ensure!(
        operation.is_none_or(|o| o.len() <= HELPER_OPERATION_MAX),
        "the operation of the helper request is over the {HELPER_OPERATION_MAX}-byte bound"
    );
    Ok(())
}

/// The most bytes that a presenter may answer a helper request with.
pub const HELPER_ANSWER_MAX: usize = 1024 * 1024;

/// The longest file name, in bytes, on every supported filesystem.
const FILE_NAME_MAX: usize = 255;

/// Environment variables no presenter may set: the run's own, and every name
/// that changes how a shell or the dynamic loader behaves. Never add to this
/// list: a plugin that is already built may claim any other name. A new
/// variable of heph's own must be named `HEPH_*`.
const RESERVED_ENV: &[&str] = &[
    "PATH",
    "HOME",
    "TMPDIR",
    "BASH_ENV",
    "ENV",
    "SHELLOPTS",
    "BASHOPTS",
    "PWD",
    "OLDPWD",
    "IFS",
    "SHELL",
    "USER",
    "LOGNAME",
];
const RESERVED_ENV_PREFIXES: &[&str] = &["LD_", "DYLD_", "BASH_FUNC_"];

/// Whether a presented environment variable would override what the host sets
/// for the run, or change how a shell or the loader behaves.
pub fn is_reserved_env_name(name: &str) -> bool {
    RESERVED_ENV.contains(&name) || RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

/// What the registered presenters reserved, each with the component that
/// declared it: the union of every declaration's
/// [`content_selectors`](PresenterDecl::content_selectors),
/// [`env_prefixes`](PresenterDecl::env_prefixes),
/// [`owned_names`](PresenterDecl::owned_names),
/// [`kinds`](PresenterDecl::kinds), and every plugin's
/// [`ci_detectors`](PluginCredentialDecl::ci_detectors). Identity-token
/// providers name plugin functions, so the function registry holds them
/// ([`FunctionRegistry::id_token_provider`](crate::function::FunctionRegistry::id_token_provider)).
///
/// Every check of a declaration or a render is against the whole set, so a
/// reservation binds a presenter registered before the one that declared it
/// as much as one registered after: the outcome does not depend on the order
/// plugins load in.
///
/// heph's own presenters ([`add_own`](Self::add_own)) and those of loaded
/// plugins may claim the same variables, names and kinds, since a later heph may
/// take one that a plugin has already. The plugin's claim then holds: its
/// presenter is not checked against heph's own claims, heph's own presenter is
/// refused where it renders the name, and the kind is as the plugin defines it.
/// No plugin may claim a name in [`HEPH_FILE_NAMES`] or a kind in
/// [`HEPH_KINDS`]. The host checks that before it adds a plugin's claims.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Reservations {
    loaded: Claims,
    own: Claims,
    /// The components that are heph's own.
    own_components: BTreeSet<String>,
    /// Every kind, sorted by name.
    kinds: Vec<source::MaterialKindDecl>,
    /// Kind name → the component that declared it.
    kind_owners: BTreeMap<String, String>,
    /// Every CI detector, named `<plugin>.<local>`, sorted by name.
    ci_detectors: Vec<CiDetector>,
    /// CI detector name → the plugin that declared it.
    ci_detector_owners: BTreeMap<String, String>,
}

/// The variables and names that presenters reserved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Claims {
    /// Uppercased → as declared.
    selectors: BTreeMap<String, String>,
    /// Prefix → owner.
    prefixes: BTreeMap<String, String>,
    /// Lowercased → (as declared, owner).
    names: BTreeMap<String, (String, String)>,
}

impl Reservations {
    /// The reservations of these declarations.
    pub fn of<'a>(
        decls: impl IntoIterator<Item = (&'a str, &'a PresenterDecl)>,
    ) -> anyhow::Result<Self> {
        let mut out = Self::default();
        for (component, decl) in decls {
            out.add(component, decl)?;
        }
        Ok(out)
    }

    /// Add the reservations of `component`, a loaded plugin's. A prefix
    /// overlapping another component's, a name another component owns (in any
    /// case) and a kind another component defines are refused.
    pub fn add(&mut self, component: &str, decl: &PresenterDecl) -> anyhow::Result<()> {
        self.loaded.add(component, decl)?;
        self.add_kinds(component, decl)
    }

    /// [`add`](Self::add), of a `component` that is heph's own.
    pub fn add_own(&mut self, component: &str, decl: &PresenterDecl) -> anyhow::Result<()> {
        self.own.add(component, decl)?;
        self.own_components.insert(component.to_string());
        self.add_kinds(component, decl)
    }

    /// What `component` may not clash with to be registered.
    fn beside(&self, component: &str) -> &Claims {
        match self.own_components.contains(component) {
            true => &self.own,
            false => &self.loaded,
        }
    }

    /// What `component` may not clash with where it renders.
    fn rendering(&self, component: &str) -> impl Iterator<Item = &Claims> + Clone {
        let own = self.own_components.contains(component);
        [&self.loaded].into_iter().chain(own.then_some(&self.own))
    }
}

impl Claims {
    fn add(&mut self, component: &str, decl: &PresenterDecl) -> anyhow::Result<()> {
        for sel in &decl.content_selectors {
            if sel.is_empty() {
                anyhow::bail!("presenter `{component}` declares an empty content selector");
            }
            self.selectors
                .entry(sel.to_ascii_uppercase())
                .or_insert_with(|| sel.clone());
        }
        for prefix in &decl.env_prefixes {
            if prefix.is_empty() || is_reserved_env_name(prefix) {
                anyhow::bail!(
                    "presenter `{component}` reserves the environment prefix {prefix:?}, which \
                     no presenter may own"
                );
            }
            if let Some((theirs, owner)) = self.prefixes.iter().find(|(p, o)| {
                o.as_str() != component
                    && (p.starts_with(prefix.as_str()) || prefix.starts_with(p.as_str()))
            }) {
                anyhow::bail!(
                    "presenter `{component}` reserves the environment prefix `{prefix}`, which \
                     overlaps `{theirs}`, reserved by `{owner}`"
                );
            }
            self.prefixes.insert(prefix.clone(), component.to_string());
        }
        for name in &decl.owned_names {
            validate_file_name(name)
                .with_context(|| format!("presenter `{component}` reserves the name {name:?}"))?;
            if let Some(host) = HOST_FILE_NAMES
                .iter()
                .find(|h| h.eq_ignore_ascii_case(name))
            {
                anyhow::bail!(
                    "presenter `{component}` reserves the name `{name}`, which the host uses as \
                     `{host}` in the presentation directory"
                );
            }
            let folded = name.to_ascii_lowercase();
            if let Some((theirs, owner)) = self.names.get(&folded)
                && owner != component
            {
                anyhow::bail!(
                    "presenter `{component}` reserves the name `{name}`, which `{owner}` \
                     reserves as `{theirs}`"
                );
            }
            self.names
                .insert(folded, (name.clone(), component.to_string()));
        }
        Ok(())
    }

    /// The content selector `name` is, as declared, compared with ASCII case
    /// folded.
    fn selector(&self, name: &str) -> Option<&str> {
        self.selectors
            .get(&name.to_ascii_uppercase())
            .map(String::as_str)
    }

    /// The reserved prefix `name` is under, and its owner.
    fn prefix_owner(&self, name: &str) -> Option<(&str, &str)> {
        self.prefixes
            .iter()
            .find(|(p, _)| name.starts_with(p.as_str()))
            .map(|(p, o)| (p.as_str(), o.as_str()))
    }

    /// The reserved name `name` equals with ASCII case folded, as declared,
    /// and its owner.
    fn name_owner(&self, name: &str) -> Option<(&str, &str)> {
        self.names
            .get(&name.to_ascii_lowercase())
            .map(|(n, o)| (n.as_str(), o.as_str()))
    }
}

impl Reservations {
    fn add_kinds(&mut self, component: &str, decl: &PresenterDecl) -> anyhow::Result<()> {
        for kind in &decl.kinds {
            if kind.name.is_empty() {
                anyhow::bail!("presenter `{component}` declares a material kind with no name");
            }
            // `check` and `infer` read a kind that requires no field as files,
            // so no other kind may require none.
            if kind.fields.is_empty() && kind.name != source::FILES_KIND {
                anyhow::bail!(
                    "presenter `{component}` declares the material kind `{}` with no required \
                     field; only `{}` requires none",
                    kind.name,
                    source::FILES_KIND
                );
            }
            let own = |component: &str| self.own_components.contains(component);
            if let Some(owner) = self.kind_owners.get(&kind.name) {
                match (own(owner), own(component)) {
                    (true, false) => self.kinds.retain(|k| k.name != kind.name),
                    (false, true) => continue,
                    _ => anyhow::bail!(
                        "presenter `{component}` declares the material kind `{}`, which \
                         `{owner}` already declares",
                        kind.name
                    ),
                }
            }
            self.kind_owners
                .insert(kind.name.clone(), component.to_string());
            let at = self.kinds.partition_point(|k| k.name < kind.name);
            self.kinds.insert(at, kind.clone());
        }
        Ok(())
    }

    /// Add what `plugin` declares as a whole. Each CI detector is registered
    /// under [`component_name`](crate::function::component_name)`(plugin,
    /// local)`, the way every plugin component is named, so `when =
    /// "ci:<plugin>.<local>"`. A local name breaking
    /// [`NAME_RULE`](crate::function::NAME_RULE), a detector with no
    /// variable, and one name registered twice are refused. Callers add to a
    /// copy and keep it only on success: an error leaves this half-added.
    pub fn add_plugin(&mut self, plugin: &str, decl: &PluginCredentialDecl) -> anyhow::Result<()> {
        use crate::function::{NAME_RULE, component_name, is_valid_name_segment};
        for d in &decl.ci_detectors {
            if !d.name.is_empty() && !is_valid_name_segment(&d.name) {
                anyhow::bail!(
                    "plugin `{plugin}` declares a CI detector with local name {:?}; a local name \
                     must match `{NAME_RULE}` (or be empty, to be reachable as `ci:{plugin}`)",
                    d.name
                );
            }
            let name = component_name(plugin, &d.name);
            if d.env.is_empty() {
                anyhow::bail!("plugin `{plugin}` declares the CI detector `{name}` on no variable");
            }
            if let Some(owner) = self.ci_detector_owners.get(&name) {
                anyhow::bail!(
                    "plugin `{plugin}` declares the CI detector `{name}`, which plugin `{owner}` \
                     already declares"
                );
            }
            self.ci_detector_owners
                .insert(name.clone(), plugin.to_string());
            let at = self.ci_detectors.partition_point(|c| c.name < name);
            self.ci_detectors
                .insert(at, CiDetector { name, ..d.clone() });
        }
        Ok(())
    }

    /// Every name that heph's own presenters claim, after what it is.
    pub fn own_claims(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let Claims {
            selectors,
            prefixes,
            names,
        } = &self.own;
        let kinds = self.kind_owners.iter();
        let kinds = kinds.filter(|(_, owner)| self.own_components.contains(*owner));
        let selectors = selectors.values().map(|name| ("content selector", name));
        let prefixes = prefixes.keys().map(|name| ("prefix of variables", name));
        let names = names.keys().map(|name| ("file name", name));
        let all = selectors.chain(prefixes).chain(names);
        all.chain(kinds.map(|(name, _)| ("material kind", name)))
            .map(|(what, name)| (what, name.as_str()))
    }

    /// Every registered material kind, sorted by name.
    pub fn kinds(&self) -> &[source::MaterialKindDecl] {
        &self.kinds
    }

    /// Every registered CI detector, sorted by name, each [`CiDetector::name`]
    /// the `<plugin>.<local>` that `when = "ci:<name>"` spells.
    pub fn ci_detectors(&self) -> &[CiDetector] {
        &self.ci_detectors
    }
}

fn check_env_name<'c>(
    component: &str,
    name: &str,
    claims: impl IntoIterator<Item = &'c Claims>,
) -> anyhow::Result<()> {
    if is_reserved_env_name(name) {
        anyhow::bail!(
            "presenter `{component}` sets `{name}`, which the host reserves: a presentation \
             carries material and handles, never the run's own environment"
        );
    }
    let mut owners = claims.into_iter().filter_map(|c| c.prefix_owner(name));
    if let Some((prefix, owner)) = owners.find(|(_, owner)| *owner != component) {
        anyhow::bail!(
            "presenter `{component}` sets `{name}`: `{prefix}*` is reserved to `{owner}`"
        );
    }
    if name.is_empty() || name.contains(['=', '\0']) {
        anyhow::bail!(
            "presenter `{component}` sets the environment variable {name:?}, which no environment can hold"
        );
    }
    Ok(())
}

/// A presented file name: one plain path component, at most 255 bytes, with
/// no NUL and no backslash, on every platform.
pub fn validate_file_name(name: &str) -> anyhow::Result<()> {
    if name.len() > FILE_NAME_MAX {
        anyhow::bail!(
            "credential file name of {} bytes is over the {FILE_NAME_MAX}-byte limit for one path \
             component",
            name.len()
        );
    }
    if name.contains(['\0', '\\']) {
        anyhow::bail!("credential file name {name:?} holds a NUL byte or a backslash");
    }
    let mut comps = std::path::Path::new(name).components();
    let plain = !name.ends_with('/')
        && matches!(comps.next(), Some(std::path::Component::Normal(_)))
        && comps.next().is_none();
    if !plain {
        anyhow::bail!(
            "credential file name {name:?} must be a plain name with no `/` and no `..` — it \
             becomes one path component under the run's credential directory, and that directory \
             is what gets deleted at run end"
        );
    }
    Ok(())
}

/// Refuse a name that equals a host name, a reserved name or another name of
/// the same set with ASCII case folded. APFS folds case, so `CFG` and `cfg` are
/// one file on macOS, and the rule is the same on Linux. `owner` may use the
/// names it reserved. With no `owner`, every reserved name is refused.
fn check_case_collisions<'a>(
    component: &str,
    names: impl IntoIterator<Item = &'a str>,
    claims: impl IntoIterator<Item = &'a Claims> + Clone,
    owner: Option<&str>,
) -> anyhow::Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for name in names {
        let folded = name.to_ascii_lowercase();
        if let Some(host) = HOST_FILE_NAMES
            .iter()
            .find(|h| h.eq_ignore_ascii_case(name))
        {
            anyhow::bail!(
                "presenter `{component}` names the file `{name}`, which the host uses as `{host}` \
                 in the presentation directory"
            );
        }
        let mut owners = claims
            .clone()
            .into_iter()
            .filter_map(|c| c.name_owner(name));
        if let Some((theirs, by)) = owners.find(|(_, by)| owner != Some(*by)) {
            anyhow::bail!(
                "presenter `{component}` names the file `{name}`, which `{by}` reserves as \
                 `{theirs}` in the presentation directory"
            );
        }
        if let Some(other) = seen.insert(folded, name)
            && other != name
        {
            anyhow::bail!(
                "presenter `{component}` names the files `{other}` and `{name}`, which differ \
                 only by case: one file on a case-insensitive filesystem"
            );
        }
    }
    Ok(())
}

/// The executable name a [`credential_shims`](PresenterDecl::credential_shims)
/// `name` takes for `credential` (its address): `<name>-<tag>`, the tag 12
/// hex digits of a hash of the address. Two credentials of one consumer get
/// two names, so a document merged across them can point each entry at its
/// own credential's shim. A function of the address alone: the presenter
/// renders it, the host checks it, and a driver may recompute it.
pub fn credential_shim(name: &str, credential: &str) -> String {
    let h = xxhash_rust::xxh3::xxh3_64(credential.as_bytes());
    format!("{name}-{:012x}", h >> 16)
}

/// An RFC 9110 field name: one or more `tchar`.
fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Check a presenter's declaration at registration, against every registered
/// presenter's reservations, its own included.
pub fn check_declaration(
    component: &str,
    decl: &PresenterDecl,
    res: &Reservations,
) -> anyhow::Result<()> {
    if decl.templated && component != TEMPLATE_PRESENTER {
        anyhow::bail!(
            "presenter `{component}` declares templated names, which only \
             `{TEMPLATE_PRESENTER}` may"
        );
    }
    if let Some(listener) = &decl.listener {
        if decl.templated {
            anyhow::bail!("presenter `{component}` is templated and declares a listener");
        }
        for name in &listener.headers {
            if !is_header_name(name) {
                anyhow::bail!(
                    "presenter `{component}` declares the listener header {name:?}, which is not \
                     an HTTP header name"
                );
            }
        }
    }
    let claims = res.beside(component);
    for name in &decl.env {
        if let EnvName::Indexed(prefix) = name
            && claims.prefix_owner(prefix).map(|(_, o)| o) != Some(component)
        {
            anyhow::bail!(
                "presenter `{component}` declares the indexed family `{prefix}<n>`, which is \
                 under no environment prefix it reserves"
            );
        }
        check_env_name(component, name.as_str(), [claims])?;
        if let Some(sel) = claims.selector(name.as_str()) {
            anyhow::bail!(
                "presenter `{component}` declares `{sel}`, which selects content rather than \
                 carrying material: it is an ordinary hashed input on the consumer"
            );
        }
    }
    for name in decl.rendered_names() {
        validate_file_name(name)
            .with_context(|| format!("presenter `{component}` declares the name {name:?}"))?;
    }
    if let Some(sub) = &decl.subdir
        && claims.name_owner(sub).map(|(_, o)| o) != Some(component)
    {
        anyhow::bail!(
            "presenter `{component}` declares the subdirectory `{sub}`, which is not a name it \
             reserves (`owned_names`)"
        );
    }
    check_case_collisions(
        component,
        decl.files
            .iter()
            .chain(&decl.merged_files)
            .map(String::as_str),
        [claims],
        Some(component),
    )?;
    check_case_collisions(
        component,
        decl.shims
            .iter()
            .chain(&decl.credential_shims)
            .map(String::as_str),
        [claims],
        None,
    )?;
    check_helper_fields(component, &decl.helper_fields)
}

/// A presenter's [`helper_fields`](PresenterDecl::helper_fields): each a
/// non-empty name, once, never [`HELPER_PRESENTER_KEY`] (which names the
/// presenter itself), and a `one_of` with at least one value.
fn check_helper_fields(component: &str, fields: &[HelperField]) -> anyhow::Result<()> {
    let mut seen = BTreeSet::new();
    for f in fields {
        if f.name.is_empty() {
            anyhow::bail!("presenter `{component}` declares a helper field with no name");
        }
        if f.name == HELPER_PRESENTER_KEY {
            anyhow::bail!(
                "presenter `{component}` declares the helper field `{HELPER_PRESENTER_KEY}`, \
                 which names the presenter itself"
            );
        }
        if !seen.insert(f.name.as_str()) {
            anyhow::bail!(
                "presenter `{component}` declares the helper field `{}` twice",
                f.name
            );
        }
        if matches!(&f.ty, HelperFieldType::OneOf(values) if values.is_empty()) {
            anyhow::bail!(
                "presenter `{component}` declares the helper field `{}` as one of no values",
                f.name
            );
        }
    }
    Ok(())
}

/// Check what a presenter rendered against its declaration, before anything
/// is written. A templated presenter's names are checked against the
/// reserved sets instead. No credential is known here, so a
/// [`credential_shims`](PresenterDecl::credential_shims) shim is refused:
/// [`check_presented`] checks a render for one credential.
pub fn check_rendered(
    component: &str,
    decl: &PresenterDecl,
    res: &Reservations,
    rendered: &Rendered,
) -> anyhow::Result<()> {
    check_rendered_as(component, decl, res, rendered, None)
}

/// [`check_rendered`] for a render of `credential` (its address): a
/// [`credential_shims`](PresenterDecl::credential_shims) shim must be the
/// one [`credential_shim`] names for it.
pub fn check_presented(
    component: &str,
    decl: &PresenterDecl,
    res: &Reservations,
    rendered: &Rendered,
    credential: &str,
) -> anyhow::Result<()> {
    check_rendered_as(component, decl, res, rendered, Some(credential))
}

fn check_rendered_as(
    component: &str,
    decl: &PresenterDecl,
    res: &Reservations,
    rendered: &Rendered,
    credential: Option<&str>,
) -> anyhow::Result<()> {
    let size: usize = rendered.files.values().map(Vec::len).sum::<usize>()
        + rendered
            .env
            .iter()
            .map(|(k, v)| k.len() + v.len())
            .sum::<usize>();
    if size > RENDERED_MAX_BYTES {
        anyhow::bail!(
            "presenter `{component}` rendered {size} bytes, over the host's \
             {RENDERED_MAX_BYTES}-byte bound for one presentation"
        );
    }
    for name in rendered.env.keys() {
        check_env_name(component, name, res.rendering(component))?;
        if !decl.templated && !decl.declares_env(name) {
            anyhow::bail!(
                "presenter `{component}` rendered the environment variable `{name}`, which it \
                 does not declare"
            );
        }
    }
    for name in rendered.files.keys() {
        validate_file_name(name)
            .with_context(|| format!("presenter `{component}` rendered the file {name:?}"))?;
        if !decl.templated && !decl.files.iter().any(|d| d == name) {
            anyhow::bail!(
                "presenter `{component}` rendered the file `{name}`, which it does not declare"
            );
        }
    }
    check_case_collisions(
        component,
        rendered.files.keys().map(String::as_str),
        res.rendering(component),
        Some(component),
    )?;
    for shim in &rendered.shims {
        let own = |name: &String| credential.is_some_and(|c| *shim == credential_shim(name, c));
        if !decl.shims.contains(shim) && !decl.credential_shims.iter().any(own) {
            anyhow::bail!(
                "presenter `{component}` asked for the helper shim `{shim}`, which it does not \
                 declare"
            );
        }
    }
    for section in &rendered.sections {
        for (key, _) in &section.entries {
            if !decl.config_keys.contains(key) {
                anyhow::bail!(
                    "presenter `{component}` rendered the config key `{key}`, which it does not \
                     declare"
                );
            }
        }
    }
    if let Some(n) = &rendered.netrc_file
        && !rendered.files.contains_key(n)
    {
        anyhow::bail!("presenter `{component}` names `{n}` as its netrc, a file it did not render");
    }
    Ok(())
}

/// Check what a merge produced against the declaration.
pub fn check_merged(
    component: &str,
    decl: &PresenterDecl,
    res: &Reservations,
    merged: &Merged,
) -> anyhow::Result<()> {
    for name in merged.env.keys() {
        check_env_name(component, name, res.rendering(component))?;
        if !decl.declares_env(name) {
            anyhow::bail!(
                "presenter `{component}` merged the environment variable `{name}`, which it does \
                 not declare"
            );
        }
    }
    for name in merged.files.keys() {
        validate_file_name(name)
            .with_context(|| format!("presenter `{component}` merged the file {name:?}"))?;
        if !decl.merged_files.contains(name) {
            anyhow::bail!(
                "presenter `{component}` merged the file `{name}`, which it does not declare"
            );
        }
    }
    Ok(())
}

/// Run one call into a presenter behind a panic guard: a panic fails the
/// presentation, naming the presenter, and the process goes on.
pub fn guarded<T>(component: &str, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => anyhow::bail!("presenter `{component}` panicked"),
    }
}

/// [`guarded`], for a call that is a future: a panic while `call` makes the
/// future, or at any of its polls, fails the presentation and not the task
/// that awaits it.
pub async fn guarded_async<T, Fut>(component: &str, call: impl FnOnce() -> Fut) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    caught(call)
        .await
        .unwrap_or_else(|| Err(anyhow::anyhow!("presenter `{component}` panicked")))
}

/// [`guarded_async`], for a call into a credential source.
pub async fn guarded_source<T, Fut>(
    component: &str,
    call: impl FnOnce() -> Fut,
) -> anyhow::Result<T>
where
    Fut: Future<Output = anyhow::Result<T>>,
{
    caught(call)
        .await
        .unwrap_or_else(|| Err(anyhow::anyhow!("credential source `{component}` panicked")))
}

/// What `call` answers, or `None` if it panicked.
async fn caught<Fut: Future>(call: impl FnOnce() -> Fut) -> Option<Fut::Output> {
    use futures::FutureExt as _;
    // `call` runs inside the guarded block, at its first poll.
    std::panic::AssertUnwindSafe(async move { call().await })
        .catch_unwind()
        .await
        .ok()
}

/// Read a helper request body, bounded to [`HELPER_STDIN_MAX`] bytes and
/// decoded as UTF-8. Both refusals say which.
pub fn read_request(r: impl std::io::Read) -> anyhow::Result<String> {
    use std::io::Read as _;
    let mut buf = Vec::new();
    let limit = u64::try_from(HELPER_STDIN_MAX).unwrap_or(u64::MAX) + 1;
    r.take(limit)
        .read_to_end(&mut buf)
        .context("read the calling tool's request from stdin")?;
    if buf.len() > HELPER_STDIN_MAX {
        anyhow::bail!("the helper request is over the {HELPER_STDIN_MAX}-byte bound");
    }
    String::from_utf8(buf).map_err(|_e| anyhow::anyhow!("the helper request is not UTF-8"))
}

/// Every name of `decl`, for a message.
pub fn declared_names(decl: &PresenterDecl) -> BTreeSet<String> {
    decl.env
        .iter()
        .map(|e| match e {
            EnvName::Exact(n) => n.clone(),
            EnvName::Indexed(p) => format!("{p}<n>"),
        })
        .chain(decl.files.iter().cloned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn usable_at_does_not_panic_on_a_huge_expiry() {
        let now = SystemTime::now();
        for expires_at in [u64::MAX, u64::MAX / 2] {
            let m = Material {
                expires_at: Some(expires_at),
                ..Material::default()
            };
            // Too far out for a `SystemTime`: no expiry, so usable.
            assert!(m.usable_at(now, now), "expires_at = {expires_at}");
        }
        // An ordinary expiry still works both ways.
        let soon = Material {
            expires_at: Some(10),
            ..Material::default()
        };
        assert!(!soon.usable_at(now, UNIX_EPOCH));
        assert!(soon.usable_at(UNIX_EPOCH, UNIX_EPOCH));
    }

    fn decl_env(names: &[&str]) -> PresenterDecl {
        PresenterDecl {
            env: names
                .iter()
                .map(|n| EnvName::Exact((*n).to_string()))
                .collect(),
            ..PresenterDecl::default()
        }
    }

    /// A fixture presenter that reserves one of each.
    const OWNER: &str = "acme.owner";

    fn owner_decl() -> PresenterDecl {
        PresenterDecl {
            env_prefixes: vec!["TOOL_CONFIG_".to_string()],
            owned_names: vec!["cfgdir".to_string()],
            content_selectors: vec!["TOOL_REGION".to_string()],
            kinds: vec![source::MaterialKindDecl::new(
                "pair",
                &["id", "secret"],
                &[],
            )],
            ..PresenterDecl::default()
        }
    }

    fn res() -> Reservations {
        Reservations::of([(OWNER, &owner_decl())]).expect("reservations")
    }

    fn decl_files(names: &[&str]) -> PresenterDecl {
        PresenterDecl {
            files: names.iter().map(|n| (*n).to_string()).collect(),
            ..PresenterDecl::default()
        }
    }

    fn files(names: &[&str]) -> Rendered {
        Rendered {
            files: names
                .iter()
                .map(|n| ((*n).to_string(), b"x".to_vec()))
                .collect(),
            ..Rendered::default()
        }
    }

    fn err_text<T>(r: anyhow::Result<T>) -> String {
        match r {
            Ok(_) => panic!("expected a refusal"),
            Err(e) => format!("{e:#}"),
        }
    }

    #[test]
    fn presentation_names() {
        // One relative component only.
        for bad in ["a/b", "a/", "/etc/x", "..", ".", "", "a\0b", "a\\b"] {
            assert!(validate_file_name(bad).is_err(), "{bad:?}");
        }
        let long = "a".repeat(256);
        assert!(err_text(validate_file_name(&long)).contains("255"));
        let huge = "a".repeat(4096);
        assert!(err_text(validate_file_name(&huge)).contains("255"));
        assert!(validate_file_name(&"a".repeat(255)).is_ok());

        // Names match byte-exact: never by prefix, case or Unicode folding.
        let decl = decl_files(&["config"]);
        assert!(check_rendered("p.x", &decl, &res(), &files(&["config"])).is_ok());
        for near in ["Config", "\u{441}onfig", "config ", "config.d"] {
            let e = err_text(check_rendered("p.x", &decl, &res(), &files(&[near])));
            assert!(e.contains("does not declare"), "{near:?}: {e}");
        }

        // Host names and reserved names, whatever their case.
        for host in ["pin.json", "bin", "cfgdir", "CfgDir", "BIN", "Pin.json"] {
            let decl = decl_files(&[host]);
            assert!(check_declaration("p.x", &decl, &res()).is_err(), "{host}");
        }

        // A reserved prefix from anyone but its owner.
        for name in ["TOOL_CONFIG_COUNT", "TOOL_CONFIG_VALUE_0"] {
            assert!(
                check_declaration("p.x", &decl_env(&[name]), &res()).is_err(),
                "{name}"
            );
            assert!(check_declaration(OWNER, &decl_env(&[name]), &res()).is_ok());
        }
        let indexed = PresenterDecl {
            env: vec![EnvName::Indexed("TOOL_CONFIG_KEY_".to_string())],
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &indexed, &res()).is_err());
        assert!(check_declaration(OWNER, &indexed, &res()).is_ok());
        // An indexed family under no reserved prefix is nobody's.
        let loose = PresenterDecl {
            env: vec![EnvName::Indexed("LOOSE_".to_string())],
            ..PresenterDecl::default()
        };
        assert!(check_declaration(OWNER, &loose, &res()).is_err());
        let r = Rendered {
            env: BTreeMap::from([("TOOL_CONFIG_KEY_12".to_string(), String::new())]),
            ..Rendered::default()
        };
        assert!(check_rendered(OWNER, &indexed, &res(), &r).is_ok());
        let r = Rendered {
            env: BTreeMap::from([("TOOL_CONFIG_KEY_x".to_string(), String::new())]),
            ..Rendered::default()
        };
        assert!(check_rendered(OWNER, &indexed, &res(), &r).is_err());

        // A presenter declaring nothing writes nothing.
        let none = PresenterDecl::default();
        let r = Rendered {
            env: BTreeMap::from([("TOKEN".to_string(), "v".to_string())]),
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &res(), &r).is_err());
        assert!(check_rendered("p.x", &none, &res(), &files(&["f"])).is_err());

        // A templated presenter may set any variable without declaring it.
        let templated = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        assert!(check_rendered("p.x", &templated, &res(), &r).is_ok());
        let r = Rendered {
            sections: vec![ConfigSection {
                claims: vec![],
                entries: vec![("k".to_string(), "v".to_string())],
            }],
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &res(), &r).is_err());
        let r = Rendered {
            shims: vec!["s".to_string()],
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &res(), &r).is_err());

        // Over the host's size bound, naming it.
        let decl = decl_files(&["big"]);
        let r = Rendered {
            files: BTreeMap::from([("big".to_string(), vec![0; RENDERED_MAX_BYTES + 1])]),
            ..Rendered::default()
        };
        assert!(
            err_text(check_rendered("p.x", &decl, &res(), &r))
                .contains(&RENDERED_MAX_BYTES.to_string())
        );
    }

    /// A per-credential shim is the one its name takes for the credential
    /// presented, and no other: not the bare name, not another credential's,
    /// not with no credential known.
    #[test]
    fn a_credential_shim_is_the_presented_credentials_own() {
        let decl = PresenterDecl {
            credential_shims: vec!["tool-helper".to_string()],
            ..PresenterDecl::default()
        };
        let shim = |name: String| Rendered {
            shims: vec![name],
            ..Rendered::default()
        };
        let a = credential_shim("tool-helper", "//auth:a");
        let b = credential_shim("tool-helper", "//auth:b");
        assert_ne!(a, b);
        assert!(a.starts_with("tool-helper-"), "{a}");
        assert_eq!(a.len(), "tool-helper-".len() + 12, "{a}");
        assert_eq!(a, credential_shim("tool-helper", "//auth:a"), "stable");
        assert!(check_presented("p.x", &decl, &res(), &shim(a.clone()), "//auth:a").is_ok());
        for (row, name, credential) in [
            ("another credential's", b.clone(), Some("//auth:a")),
            ("the bare name", "tool-helper".to_string(), Some("//auth:a")),
            ("no credential known", a.clone(), None),
        ] {
            let r = match credential {
                Some(c) => check_presented("p.x", &decl, &res(), &shim(name), c),
                None => check_rendered("p.x", &decl, &res(), &shim(name)),
            };
            assert!(err_text(r).contains("does not declare"), "{row}");
        }
        // Its name is a file name like any shim's.
        let bad = PresenterDecl {
            credential_shims: vec!["a/b".to_string()],
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &bad, &res()).is_err());
    }

    #[test]
    fn a_presenter_declaring_a_reserved_name_is_refused() {
        for name in [
            "PATH",
            "HOME",
            "TMPDIR",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "BASH_ENV",
            "ENV",
            "BASH_FUNC_x%%",
            "SHELLOPTS",
            "BASHOPTS",
        ] {
            let e = err_text(check_declaration("p.x", &decl_env(&[name]), &res()));
            assert!(e.contains("reserves"), "{name}: {e}");
        }
        assert!(check_declaration("p.x", &decl_env(&["TOKEN"]), &res()).is_ok());
        // Only the builtin template presenter may be templated.
        let templated = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &templated, &res()).is_err());
        assert!(check_declaration(TEMPLATE_PRESENTER, &templated, &res()).is_ok());
    }

    #[test]
    fn a_listener_header_that_is_no_header_name_is_refused() {
        let decl = |headers: &[&str]| PresenterDecl {
            listener: Some(ListenerDecl {
                headers: headers.iter().map(|h| (*h).to_string()).collect(),
                ..ListenerDecl::default()
            }),
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &decl(&["X-Flavor", "x_y"]), &res()).is_ok());
        for bad in ["", "a b", "a:b", "é", "a\nb"] {
            let e = err_text(check_declaration("p.x", &decl(&[bad]), &res()));
            assert!(e.contains("not an HTTP header name"), "{bad:?}: {e}");
        }
        // The template presenter's names are its declarations': it serves
        // nothing.
        let templated = PresenterDecl {
            templated: true,
            ..decl(&[])
        };
        assert!(check_declaration(TEMPLATE_PRESENTER, &templated, &res()).is_err());
    }

    #[test]
    fn a_template_rendering_a_reserved_name_is_refused() {
        let decl = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        for name in [
            "PATH",
            "LD_PRELOAD",
            "BASH_FUNC_f%%",
            "SHELLOPTS",
            "TOOL_CONFIG_COUNT",
        ] {
            let r = Rendered {
                env: BTreeMap::from([(name.to_string(), "v".to_string())]),
                ..Rendered::default()
            };
            assert!(
                check_rendered(TEMPLATE_PRESENTER, &decl, &res(), &r).is_err(),
                "{name}"
            );
        }
        // Anything else is the author's to name.
        let r = Rendered {
            env: BTreeMap::from([("TOOL_TOKEN".to_string(), "v".to_string())]),
            ..files(&["toolconfig"])
        };
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &res(), &r).is_ok());
        // Reserved names are refused at render too, in any case.
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &res(), &files(&["bin"])).is_err());
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &res(), &files(&["CfgDir"])).is_err());
    }

    #[test]
    fn names_differing_only_by_case_are_refused_on_every_platform() {
        let e = err_text(check_declaration(
            "p.x",
            &decl_files(&["CONF", "conf"]),
            &res(),
        ));
        assert!(e.contains("only by case"), "{e}");
        let decl = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        let e = err_text(check_rendered(
            TEMPLATE_PRESENTER,
            &decl,
            &res(),
            &files(&["Kc", "kc"]),
        ));
        assert!(e.contains("only by case"), "{e}");
        // A reserved name's owner may use it as its subdirectory; nobody else
        // may, in any case, and an unreserved name is nobody's subdirectory.
        let sub = |name: &str| PresenterDecl {
            subdir: Some(name.to_string()),
            ..PresenterDecl::default()
        };
        assert!(check_declaration(OWNER, &sub("cfgdir"), &res()).is_ok());
        assert!(check_declaration("p.x", &sub("cfgdir"), &res()).is_err());
        assert!(check_declaration("p.x", &sub("CFGDIR"), &res()).is_err());
        assert!(check_declaration(OWNER, &sub("elsewhere"), &res()).is_err());
    }

    #[test]
    fn content_selectors_are_refused_for_every_presenter() {
        // The declarer included: a selector is nobody's to present.
        for component in [OWNER, "p.x", "acme.thing"] {
            for sel in ["TOOL_REGION", "tool_region"] {
                let e = err_text(check_declaration(component, &decl_env(&[sel]), &res()));
                assert!(e.contains("selects content"), "{component} {sel}: {e}");
            }
        }
        // Nothing declared, nothing refused.
        assert!(
            check_declaration("p.x", &decl_env(&["TOOL_REGION"]), &Reservations::default()).is_ok()
        );
    }

    /// A reservation belongs to one presenter: a second claimer of a prefix,
    /// a name or a kind is refused, whichever registers first.
    #[test]
    fn a_reservation_has_one_owner() {
        let owner = owner_decl();
        let clash =
            |decl: PresenterDecl| err_text(Reservations::of([(OWNER, &owner), ("p.x", &decl)]));
        let e = clash(PresenterDecl {
            env_prefixes: vec!["TOOL_".to_string()],
            ..PresenterDecl::default()
        });
        assert!(e.contains("overlaps `TOOL_CONFIG_`"), "{e}");
        let e = clash(PresenterDecl {
            owned_names: vec!["CFGDIR".to_string()],
            ..PresenterDecl::default()
        });
        assert!(
            e.contains(&format!("`{OWNER}` reserves as `cfgdir`")),
            "{e}"
        );
        let e = clash(PresenterDecl {
            kinds: vec![source::MaterialKindDecl::new("pair", &["a"], &[])],
            ..PresenterDecl::default()
        });
        assert!(e.contains("material kind `pair`"), "{e}");
        // A kind requiring no field would be read as files: only files may.
        let e = clash(PresenterDecl {
            kinds: vec![source::MaterialKindDecl::new("empty", &[], &[])],
            ..PresenterDecl::default()
        });
        assert!(e.contains("`empty` with no required field"), "{e}");
        assert!(
            Reservations::of([(
                "p.x",
                &PresenterDecl {
                    kinds: vec![source::MaterialKindDecl::new(source::FILES_KIND, &[], &[])],
                    ..PresenterDecl::default()
                },
            )])
            .is_ok()
        );
        // A host name is nobody's to reserve.
        let e = err_text(Reservations::of([(
            "p.x",
            &PresenterDecl {
                owned_names: vec!["Bin".to_string()],
                ..PresenterDecl::default()
            },
        )]));
        assert!(e.contains("the host uses"), "{e}");
        // Selectors are shared, not owned.
        let again = PresenterDecl {
            content_selectors: vec!["TOOL_REGION".to_string()],
            ..PresenterDecl::default()
        };
        assert!(Reservations::of([(OWNER, &owner), ("p.x", &again)]).is_ok());
        // Kinds are listed by name, whoever declared them.
        let more = PresenterDecl {
            kinds: vec![source::MaterialKindDecl::new("a_kind", &["a"], &[])],
            ..PresenterDecl::default()
        };
        let r = Reservations::of([(OWNER, &owner), ("p.x", &more)]).expect("disjoint");
        let names: Vec<&str> = r.kinds().iter().map(|k| k.name.as_str()).collect();
        assert_eq!(names, ["a_kind", "pair"]);
    }

    fn detecting(detectors: Vec<CiDetector>) -> PluginCredentialDecl {
        PluginCredentialDecl {
            ci_detectors: detectors,
            ..PluginCredentialDecl::default()
        }
    }

    fn plugins(decls: &[(&str, &PluginCredentialDecl)]) -> anyhow::Result<Reservations> {
        let mut r = Reservations::default();
        for (plugin, decl) in decls {
            r.add_plugin(plugin, decl)?;
        }
        Ok(r)
    }

    /// A CI detector is named as every plugin component is,
    /// `<plugin>.<local>` (`<plugin>` for no local name), so the same local
    /// name in two plugins is two detectors. A plugin that names one twice, a
    /// local name that breaks the naming rule and a detector on no variable
    /// are refused. The registered ones are listed by that name. A plugin
    /// can declare them without a presenter.
    #[test]
    fn a_ci_detector_is_named_plugin_dot_local() {
        let a = detecting(vec![CiDetector::new("zeta", "ZETA").value("true")]);
        let r = plugins(&[
            ("a", &a),
            ("b", &detecting(vec![CiDetector::new("zeta", "OTHER")])),
            ("c", &detecting(vec![CiDetector::new("", "C_CI")])),
            ("d", &detecting(vec![CiDetector::new("d", "D_CI")])),
        ])
        .expect("one name each");
        let names: Vec<(&str, &str)> = r
            .ci_detectors()
            .iter()
            .map(|d| (d.name.as_str(), d.env.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                ("a.zeta", "ZETA"),
                ("b.zeta", "OTHER"),
                ("c", "C_CI"),
                ("d", "D_CI")
            ]
        );
        assert_eq!(r.ci_detectors()[0].value.as_deref(), Some("true"));

        for twice in [
            vec![
                CiDetector::new("zeta", "ZETA"),
                CiDetector::new("zeta", "Z"),
            ],
            // No local name and the plugin's own are one name.
            vec![CiDetector::new("", "ZETA"), CiDetector::new("a", "Z")],
        ] {
            let e = err_text(plugins(&[("a", &detecting(twice))]));
            assert!(e.contains("which plugin `a` already declares"), "{e}");
        }
        for (bad, want) in [
            (CiDetector::new("a:b", "X"), "local name \"a:b\""),
            (CiDetector::new("a.b", "X"), "local name \"a.b\""),
            (CiDetector::new("MyCi", "X"), "local name \"MyCi\""),
            (
                CiDetector::new("a_ci", ""),
                "the CI detector `x.a_ci` on no variable",
            ),
        ] {
            let e = err_text(plugins(&[("x", &detecting(vec![bad.clone()]))]));
            assert!(e.contains(want), "{bad:?}: {e}");
        }
    }

    /// A detector with a value matches it with ASCII case folded; one
    /// without matches any non-empty value.
    #[test]
    fn a_ci_detector_reads_its_variable() {
        let env = |v: Option<&'static str>| move |_: &str| v.map(str::to_string);
        let valued = CiDetector::new("x", "X").value("true");
        for (v, want) in [
            (Some("true"), true),
            (Some("TRUE"), true),
            (Some("1"), false),
            (Some(""), false),
            (None, false),
        ] {
            assert_eq!(valued.detects(&env(v)), want, "valued, {v:?}");
        }
        let any = CiDetector::new("x", "X");
        for (v, want) in [
            (Some("1"), true),
            (Some("false"), true),
            (Some(""), false),
            (None, false),
        ] {
            assert_eq!(any.detects(&env(v)), want, "any, {v:?}");
        }
    }

    struct Panics;

    #[async_trait::async_trait]
    impl CredentialPresenter for Panics {
        fn name(&self) -> &str {
            "panics"
        }
        fn declaration(&self) -> PresenterDecl {
            PresenterDecl::default()
        }
        async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
            panic!("boom")
        }
    }

    #[tokio::test]
    async fn a_presenter_panic_is_guarded() {
        let req = PresentRequest {
            credential: "//auth:c".to_string(),
            package: "auth".to_string(),
            material: Material::default(),
            config: serde_json::Value::Null,
            deferred: BTreeMap::new(),
            dir: PathBuf::from("/nonexistent"),
            files: BTreeMap::new(),
            helper: None,
            listener: None,
            credential_shims: BTreeMap::new(),
        };
        let e = err_text(guarded_async("t.panics", || Panics.present(&req)).await);
        assert!(e.contains("`t.panics` panicked"), "{e}");
        // The process went on: the same guard still returns values.
        assert_eq!(guarded("t.ok", || Ok(1)).expect("ok"), 1);
    }

    /// While the future is made, at its first poll, and at a later one after
    /// it was pending: each is the call's error, naming the presenter.
    #[tokio::test]
    async fn a_presenter_panic_is_guarded_at_every_poll() {
        async fn after(polls: usize) -> anyhow::Result<u8> {
            for _ in 0..polls {
                tokio::task::yield_now().await;
            }
            panic!("boom")
        }
        fn making() -> std::future::Ready<anyhow::Result<u8>> {
            panic!("boom")
        }
        let made = err_text(guarded_async("t.panics", making).await);
        assert!(made.contains("`t.panics` panicked"), "{made}");
        for polls in [0, 1, 2] {
            let e = err_text(guarded_async("t.panics", || after(polls)).await);
            assert!(e.contains("`t.panics` panicked"), "after {polls}: {e}");
        }
        let ok = guarded_async("t.ok", || async { Ok(1) }).await;
        assert_eq!(ok.expect("ok"), 1);
    }

    #[test]
    fn presenter_stdin_is_bounded_by_the_host() {
        let exact = "a".repeat(HELPER_STDIN_MAX);
        assert_eq!(
            read_request(exact.as_bytes()).expect("accepted").len(),
            HELPER_STDIN_MAX
        );
        let over = "a".repeat(HELPER_STDIN_MAX + 1);
        assert!(err_text(read_request(over.as_bytes())).contains("bound"));
        assert!(err_text(read_request(&[0xff, 0xfe][..])).contains("UTF-8"));
    }

    #[test]
    fn material_debug_shows_names_only() {
        let m = Material {
            fields: BTreeMap::from([("token".to_string(), "s3cr3t-value".to_string())]),
            files: BTreeMap::new(),
            expires_at: None,
            env_digest: None,
            expiry_note: None,
        };
        let text = format!("{m:?}");
        assert!(text.contains("token") && !text.contains("s3cr3t"), "{text}");
    }

    /// A declaration with `merges` unset is encoded without the field, as an
    /// older plugin encodes it, and one without the field decodes as unset.
    #[test]
    fn merges_is_encoded_only_when_set() {
        let plain = serde_json::to_value(PresenterDecl::default()).expect("serialize");
        assert!(plain.get("merges").is_none(), "{plain}");
        let decl = PresenterDecl {
            merges: true,
            ..PresenterDecl::default()
        };
        let mut json = serde_json::to_value(&decl).expect("serialize");
        assert_eq!(json["merges"], true);
        let back: PresenterDecl = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(back, decl);
        json.as_object_mut().expect("object").remove("merges");
        assert_eq!(json, plain);
        let old: PresenterDecl = serde_json::from_value(json).expect("deserialize");
        assert_eq!(old, PresenterDecl::default());
    }

    /// `helper_fields` crosses as JSON, an absent one reading as none (a
    /// plugin built before it), and each type keeps its spelling.
    #[test]
    fn helper_fields_serialize_by_name_and_default_to_none() {
        let decl = PresenterDecl {
            helper_fields: vec![
                HelperField::new("hosts", HelperFieldType::Strings),
                HelperField::new("mode", HelperFieldType::OneOf(vec!["a".into()])),
            ],
            ..PresenterDecl::default()
        };
        let json = serde_json::to_value(&decl).expect("serialize");
        assert_eq!(
            json["helper_fields"],
            serde_json::json!([
                {"name": "hosts", "ty": "strings"},
                {"name": "mode", "ty": {"one_of": ["a"]}},
            ])
        );
        let back: PresenterDecl = serde_json::from_value(json.clone()).expect("deserialize");
        assert_eq!(back, decl);
        let mut old = json;
        old.as_object_mut().expect("object").remove("helper_fields");
        let old: PresenterDecl = serde_json::from_value(old).expect("deserialize");
        assert!(old.helper_fields.is_empty());
    }

    #[test]
    fn a_helper_field_is_named_once_and_never_presenter() {
        let decl = |fields: Vec<HelperField>| PresenterDecl {
            helper_fields: fields,
            ..PresenterDecl::default()
        };
        let ok = decl(vec![
            HelperField::new("a", HelperFieldType::String),
            HelperField::new("b", HelperFieldType::Bool),
        ]);
        check_declaration("p.x", &ok, &res()).expect("distinct names");
        for (bad, why) in [
            (vec![HelperField::new("", HelperFieldType::Int)], "no name"),
            (
                vec![HelperField::new(
                    HELPER_PRESENTER_KEY,
                    HelperFieldType::String,
                )],
                "names the presenter itself",
            ),
            (
                vec![
                    HelperField::new("a", HelperFieldType::String),
                    HelperField::new("a", HelperFieldType::Bool),
                ],
                "twice",
            ),
            (
                vec![HelperField::new("a", HelperFieldType::OneOf(vec![]))],
                "one of no values",
            ),
        ] {
            let e = err_text(check_declaration("p.x", &decl(bad), &res()));
            assert!(e.contains(why), "{e}");
        }
    }

    /// One shorthand and one dict per presenter, sorted by component, each
    /// dict exactly its presenter's settings beside `presenter`; a helper
    /// naming any other component stays open, for the engine to name its
    /// plugin.
    #[test]
    fn the_helper_union_has_one_dict_per_presenter_with_exactly_its_fields() {
        let b = [HelperField::new("hosts", HelperFieldType::Strings)];
        let ty = helper_union([("p.b", &b[..]), ("p.a", &[][..])]);
        assert_eq!(
            ty,
            ParamType::union(vec![
                ParamType::literal("p.a"),
                ParamType::literal("p.b"),
                ParamType::strukt(vec![(HELPER_PRESENTER_KEY, ParamType::literal("p.a"))]),
                ParamType::strukt(vec![
                    (HELPER_PRESENTER_KEY, ParamType::literal("p.b")),
                    ("hosts", ParamType::list(ParamType::String)),
                ]),
                any_helper(),
            ])
        );
        assert_eq!(ty.literals(), ["p.a", "p.b"]);
        let m = |pairs: &[(&str, hcore::htvalue::Value)]| {
            hcore::htvalue::Value::Map(
                pairs
                    .iter()
                    .map(|(k, v)| (k.to_string(), v.clone()))
                    .collect(),
            )
        };
        let s = |v: &str| hcore::htvalue::Value::String(v.to_string());
        assert!(ty.matches(&s("p.b")));
        // A component of a plugin that is not registered, either shape.
        assert!(ty.matches(&s("q.c")));
        assert!(ty.matches(&m(&[("presenter", s("q.c")), ("any", s("x"))])));
        assert!(ty.matches(&m(&[
            ("presenter", s("p.b")),
            ("hosts", hcore::htvalue::Value::List(vec![s("h")]))
        ])));
        // `p.a` takes no setting; `p.b`'s is not `p.a`'s.
        assert!(!ty.matches(&m(&[
            ("presenter", s("p.a")),
            ("hosts", hcore::htvalue::Value::List(vec![]))
        ])));
        assert_eq!(
            ty.describe_mismatch(&m(&[("presenter", s("p.b")), ("user", s("u"))])),
            "map (`user`: unknown field)"
        );
        // The unresolved type is looser than any resolved one.
        assert!(helper_ty().matches(&m(&[("presenter", s("p.a")), ("x", s("y"))])));
    }

    /// It refuses what the type of an argument does, and says what is wrong
    /// without the value.
    #[test]
    fn a_helper_config_is_held_to_the_declared_settings_without_quoting_a_value() {
        let text = |s: &str| Value::String(s.to_owned());
        let list = |items: &[&str]| Value::List(items.iter().map(|s| text(s)).collect());
        let template = hcore::references::Template::of("${read://made:up}").expect("a template");
        let template = || Value::Template(Box::new(template.clone()));
        let fields = [
            HelperField::new("hosts", HelperFieldType::Strings),
            HelperField::new("mode", HelperFieldType::OneOf(vec!["a".into(), "b".into()])),
            HelperField::new("user", HelperFieldType::String),
        ];
        let takes = "it takes `hosts: list[string]`, `mode: \"a\" | \"b\"`, `user: string`";
        let no_setting = "is not a setting of the presenter `x`";
        let wrong = "has the wrong type for the presenter `x`: expected";
        for (name, value, why) in [
            ("user", text("made-up"), None),
            ("user", template(), None),
            ("mode", text("b"), None),
            ("hosts", list(&[]), None),
            (
                "usr",
                text("made-up"),
                Some(format!(
                    "`helper.usr` {no_setting} (did you mean `user`?): {takes}"
                )),
            ),
            (
                "\u{1b}[2J",
                text("made-up"),
                Some(format!("`helper.\\x1b[2J` {no_setting}: {takes}")),
            ),
            (
                "user",
                list(&["made-up"]),
                Some(format!("`helper.user` {wrong} string, got list")),
            ),
            (
                "user",
                Value::Null(),
                Some(format!("`helper.user` {wrong} string, got null")),
            ),
            (
                "mode",
                text("made-up"),
                Some(format!(
                    "`helper.mode` {wrong} \"a\" | \"b\", got another string"
                )),
            ),
            (
                "mode",
                template(),
                Some(format!("`helper.mode` {wrong} \"a\" | \"b\", got string")),
            ),
            (
                "hosts",
                Value::List(vec![text("made-up"), Value::Int(4711)]),
                Some(format!(
                    "`helper.hosts` {wrong} list[string], got list (`[1]`: int)"
                )),
            ),
        ] {
            let mut config = HashMap::from([(name.to_owned(), value)]);
            let checked = check_helper_config("x", &fields, &Value::Map(config.clone()));
            assert_eq!(checked.map_err(|e| e.to_string()).err(), why);
            config.insert(HELPER_PRESENTER_KEY.to_owned(), text("x"));
            let ty = helper_union([("x", &fields[..])]);
            assert_eq!(ty.matches(&Value::Map(config)), why.is_none(), "{name}");
        }
        let one = Value::Map(HashMap::from([("user".to_owned(), text("made-up"))]));
        assert_eq!(
            check_helper_config("x", &[], &one)
                .expect_err("none")
                .to_string(),
            format!("`helper.user` {no_setting}: it takes none")
        );
    }

    /// `expiry_note` keeps the disk format. Unset, material serializes to
    /// exactly the bytes an older heph writes, which has no such field. An
    /// entry from that heph loads with it unset. Set, it round-trips.
    #[test]
    fn expiry_note_unset_keeps_the_bytes_and_old_entries_load() {
        let encode = |m: &Material| serde_json::to_string(m).expect("encode");
        let decode = |s: &str| serde_json::from_str::<Material>(s).expect("decode");
        let m = Material {
            fields: BTreeMap::from([("token".to_owned(), "t".to_owned())]),
            files: BTreeMap::from([("key".to_owned(), PathBuf::from("/s/key"))]),
            expires_at: Some(1_900_000_000),
            env_digest: None,
            expiry_note: None,
        };
        let old = r#"{"fields":{"token":"t"},"files":{"key":"/s/key"},"expires_at":1900000000}"#;
        assert_eq!(encode(&m), old);

        let loaded = decode(old);
        assert_eq!(loaded.expiry_note, None);
        assert_eq!(loaded.expires_at, Some(1_900_000_000));

        for note in [
            ExpiryNote::Ttl,
            ExpiryNote::JwtExp,
            ExpiryNote::NoJwtExp(NoJwtExp::TooFar),
        ] {
            let with = Material {
                expiry_note: Some(note),
                ..m.clone()
            };
            assert_eq!(decode(&encode(&with)).expiry_note, Some(note));
        }
    }

    /// The closed-enum cost the `Material` doc records: a note an older heph
    /// does not know fails the decode rather than loading as something else.
    #[test]
    fn an_unknown_expiry_note_fails_the_decode() {
        let entry = r#"{"fields":{},"files":{},"expires_at":1,"expiry_note":"from_the_future"}"#;
        assert!(serde_json::from_str::<Material>(entry).is_err());
    }

    /// The declaration encodes as `{name, function}`. The declaration of an
    /// older plugin, which has `available` rules, still decodes: the rules are
    /// ignored, not refused.
    #[test]
    fn an_id_token_provider_decodes_with_or_without_availability_rules() {
        let json = r#"{"name":"x_ci","function":"mint"}"#;
        let p: IdTokenProvider = serde_json::from_str(json).expect("decode");
        assert_eq!(p, IdTokenProvider::new("x_ci", "mint"));
        assert_eq!(serde_json::to_string(&p).expect("encode"), json);
        let older = r#"{"name":"x_ci","function":"mint","available":[{"env":["A"],"files":[{"env":"F"}]}]}"#;
        let p: IdTokenProvider = serde_json::from_str(older).expect("decode");
        assert_eq!(p, IdTokenProvider::new("x_ci", "mint"));
        let decl: PluginCredentialDecl =
            serde_json::from_str(&format!(r#"{{"id_token_providers":[{older}]}}"#))
                .expect("decode the plugin declaration");
        assert_eq!(decl.id_token_providers, [p]);
    }

    /// A `?req` in a presenter's log line prints neither the listener's
    /// secret nor a request body (which may carry it), only their lengths.
    #[test]
    fn listener_types_debug_without_the_secret_or_the_body() {
        let secret = "s3cr3t-listener-value-0123456789abcdef";
        let handle = ListenerHandle {
            address: "127.0.0.1:1".to_string(),
            secret: secret.to_string(),
        };
        let serve = ServeRequest {
            method: "POST".to_string(),
            path: "/token".to_string(),
            query: None,
            headers: BTreeMap::new(),
            body: format!("refresh_token={secret}&body-marker").into_bytes(),
            secret: secret.to_string(),
            material: None,
            material_error: None,
            config: serde_json::Value::Null,
        };
        let present = PresentRequest {
            credential: "//a:b".to_string(),
            package: "a".to_string(),
            material: Material::default(),
            config: serde_json::Value::Null,
            deferred: BTreeMap::new(),
            dir: PathBuf::from("/d"),
            files: BTreeMap::new(),
            helper: None,
            listener: Some(handle.clone()),
            credential_shims: BTreeMap::new(),
        };
        for printed in [
            format!("{handle:?}"),
            format!("{serve:?}"),
            format!("{present:?}"),
        ] {
            assert!(!printed.contains(secret), "{printed}");
            assert!(!printed.contains("body-marker"), "{printed}");
            assert!(
                printed.contains(&format!("<redacted, {} bytes>", secret.len())),
                "{printed}"
            );
        }
        assert!(format!("{serve:?}").contains("/token"));
    }

    /// Every type that carries a secret prints the names around it and not
    /// the secret, on its own and inside the types that hold it.
    #[test]
    fn no_debug_prints_a_secret() {
        const SECRET: &str = "marker-0123456789";
        const HIDDEN: &str = "<redacted, 17 bytes>";
        let named = |name: &str| BTreeMap::from([(name.to_string(), SECRET.to_string())]);
        let bytes = |name: &str| BTreeMap::from([(name.to_string(), SECRET.as_bytes().to_vec())]);
        let material = || Material {
            fields: named("token"),
            ..Material::default()
        };
        let section = || ConfigSection {
            claims: vec!["a-claim".to_string()],
            entries: vec![("a-key".to_string(), SECRET.to_string())],
        };
        let response = || ServeResponse {
            status: 200,
            headers: vec![("x-header".to_string(), SECRET.to_string())],
            body: SECRET.as_bytes().to_vec(),
        };
        let present = PresentRequest {
            credential: "//a:b".to_string(),
            package: "a".to_string(),
            material: material(),
            config: serde_json::Value::Null,
            deferred: named("//a:deferred"),
            dir: PathBuf::from("/d"),
            files: BTreeMap::new(),
            helper: None,
            listener: None,
            credential_shims: BTreeMap::new(),
        };
        let rendered = Rendered {
            env: named("A_VAR"),
            files: bytes("a-file"),
            shims: Vec::new(),
            sections: vec![section()],
            netrc_file: None,
        };
        let merge = MergeRequest {
            dir: PathBuf::from("/d"),
            parts: vec![MergePart {
                credential: "//a:b".to_string(),
                sections: vec![section()],
            }],
        };
        let merged = Merged {
            files: bytes("a-file"),
            env: named("A_VAR"),
        };
        let respond = RespondRequest {
            operation: Some("store".to_string()),
            stdin: SECRET.to_string(),
            material: material(),
            config: None,
        };
        let serve = ServeRequest {
            method: "GET".to_string(),
            path: "/token".to_string(),
            query: Some(SECRET.to_string()),
            headers: named("x-header"),
            body: SECRET.as_bytes().to_vec(),
            secret: SECRET.to_string(),
            material: Some(material()),
            material_error: None,
            config: serde_json::Value::Null,
        };
        for (printed, names) in [
            (format!("{:?}", section()), &["a-claim", "a-key"][..]),
            (format!("{present:?}"), &["token", "//a:deferred"]),
            (
                format!(
                    "{:?}",
                    kit::RenderCtx {
                        material: &present.material,
                        helper: None,
                        deferred: &present.deferred,
                        pkg: &hmodel::htpkg::PkgBuf::from("a"),
                    }
                ),
                &["token", "//a:deferred"],
            ),
            (format!("{rendered:?}"), &["A_VAR", "a-file", "a-key"]),
            (format!("{:?}", merge.parts), &["//a:b", "a-key"]),
            (format!("{merge:?}"), &["//a:b", "a-key"]),
            (format!("{merged:?}"), &["A_VAR", "a-file"]),
            (format!("{respond:?}"), &["store", "token"]),
            (format!("{serve:?}"), &["/token", "x-header", "token"]),
            (format!("{:?}", response()), &["200", "x-header"]),
            (
                format!("{:?}", Admission::Refuse(response())),
                &["Refuse", "x-header"],
            ),
        ] {
            assert!(!printed.contains(SECRET), "{printed}");
            // `Vec<u8>`'s own form of it.
            assert!(!printed.contains("109, 97, 114"), "{printed}");
            assert!(printed.contains(HIDDEN), "{printed}");
            for name in names {
                assert!(printed.contains(name), "{name}: {printed}");
            }
        }
    }

    /// A presenter that does not implement `admit` admits nothing: the default
    /// fails, so the host fetches no material for the request. The test also
    /// pins the JSON form of an [`Admission`], which a plugin library sends.
    #[test]
    fn admit_refuses_by_default_and_keeps_its_wire_shape() {
        let req = ServeRequest {
            method: "GET".to_string(),
            path: "/".to_string(),
            query: None,
            headers: BTreeMap::new(),
            body: Vec::new(),
            secret: "s".to_string(),
            material: None,
            material_error: None,
            config: serde_json::Value::Null,
        };
        let e = err_text(hcore::blocking::block_on(Panics.admit(&req)));
        assert!(
            e.contains("presenter `panics` admits no listener request"),
            "{e}"
        );

        assert_eq!(
            serde_json::to_string(&Admission::Admit).expect("json"),
            r#""admit""#
        );
        let refuse = Admission::Refuse(ServeResponse {
            status: 401,
            headers: vec![("a".to_string(), "b".to_string())],
            body: b"no".to_vec(),
        });
        let json = serde_json::to_string(&refuse).expect("json");
        assert_eq!(
            json,
            r#"{"refuse":{"status":401,"headers":[["a","b"]],"body":[110,111]}}"#
        );
        assert_eq!(
            serde_json::from_str::<Admission>(&json).expect("decode"),
            refuse
        );
    }
}
