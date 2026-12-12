//! The credential presenter seam: what a plugin implements to put acquired
//! material in front of a tool, and the rules the host holds every presenter
//! to.
//!
//! A presenter is **pure and synchronous**: [`CredentialPresenter::present`]
//! returns rendered values (environment variables, file bytes, helper shim
//! names, config sections) and never writes anything. The host writes the
//! files at `0600` into the presentation directory, writes the helper shims
//! into a directory it owns, and checks every name the presenter produced
//! against the presenter's static [`PresenterDecl`] (D20). Every call into a
//! presenter runs behind [`guarded`], so a panic fails the presentation and
//! not the process (D25).
//!
//! Every type that crosses the seam is plain data (`serde` both ways), so the
//! same calls can later be encoded across a cdylib boundary unchanged.

pub mod declare;
pub mod kit;
pub mod source;

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How long before its stated expiry material stops being handed out.
///
/// A credential whose *whole* life is shorter than this is still usable — see
/// [`Material::usable_at`] — because refusing to use a 30-second token would
/// make the feature unusable for exactly the case (Vault's Kubernetes secrets
/// engine) that most needs a callback presentation.
pub const SKEW_MARGIN: Duration = Duration::from_secs(60);

/// Acquired credential material.
///
/// The one type in heph that holds a secret. It is never hashed, never packed
/// into an artifact, never put on the event stream, never printed by `inspect`,
/// and its `Debug` deliberately shows only field *names*. Its serde form is the
/// credential store's disk format, and what a presenter plugin decodes across
/// the seam: it must not change.
///
/// A field is added only as `#[serde(default, skip_serializing_if = …)]`, as
/// `env_digest` and `expiry_note` are: an entry written before it still loads,
/// and material that leaves it unset serializes byte for byte as it did
/// before the field existed.
///
/// [`ExpiryNote`] and [`NoJwtExp`] are closed enums: a variant a newer heph
/// added does not decode in an older one. The cost was accepted, as each
/// reader fails safe: the store drops an entry it cannot decode, a miss that
/// acquires again, and a presenter plugin's decode fails loudly with an error
/// naming the request.
#[derive(Clone, Default, Serialize, Deserialize)]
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
    /// source's names, a `$VAR` in an http template; D22): a digest of those
    /// values. The `HOME` an acquire is handed and `~` expansion do not count.
    ///
    /// The host never persists such material to the disk tier, whatever its
    /// expiry: on a reused machine the next job's environment is another
    /// identity. It folds the digest into the key the material was acquired
    /// under, so a credential acquired through it keys apart when the values
    /// change, and strips it before the material goes anywhere else.
    ///
    /// Serde-defaulted and left out when unset: material from a source that
    /// predates it reads as derived from nothing, and the disk format of every
    /// entry the host may write is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_digest: Option<String>,
    /// Where `expires_at` came from, when it is not simply what the source
    /// reported, or why a source that reads one found none. `heph auth
    /// explain` names it (R-D13). It selects nothing and reaches no hash.
    ///
    /// Serde-defaulted and left out when unset, like `env_digest`: an entry
    /// written before it reads as "as reported", and every entry without one
    /// keeps its disk form byte for byte.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_note: Option<ExpiryNote>,
}

/// [`Material::expiry_note`]: what heph knows about where an expiry came
/// from. Absent means the source reported `expires_at` as it is (or reported
/// none and nothing filled one in).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpiryNote {
    /// A declared `ttl` (the source's or the credential's) filled it in.
    Ttl,
    /// The `exp` claim of the JWT the source's `expires = {"jwt_exp": …}`
    /// names (R-D11).
    JwtExp,
    /// The source names a JWT for its expiry and the JWT gave none usable, so
    /// the material has no expiry (R-D11).
    NoJwtExp(NoJwtExp),
}

/// Why a JWT gave no expiry (R-D11). Carries no byte of the token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// Names only. A `{material:?}` in a log line, a span field or a panic message
/// must never be the thing that leaks a token, and the only way to guarantee that
/// is for the formatting not to have the value in it.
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
    /// Whether this material may still be handed to a target at `now`.
    ///
    /// Material with no expiry is always usable — that is what "no expiry" means
    /// — and separately is never written to disk, so an unbounded credential is
    /// re-acquired once per process rather than trusted forever.
    ///
    /// The margin shrinks for genuinely short-lived material: a token whose total
    /// life is under a minute would otherwise be born unusable, and those are
    /// exactly the credentials a callback presentation exists to serve.
    ///
    /// An `expires_at` too far out for a `SystemTime` is no expiry (R-I15).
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
    /// `SystemTime` holds is treated as no expiry rather than a panic (R-I15).
    pub fn expiry(&self) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(Duration::from_secs(self.expires_at?))
    }

    /// Every secret string in this material, for the log redactor.
    ///
    /// Field values only: a file *path* is not a secret and redacting it would
    /// mangle ordinary output. What is in the file is the file's problem, and
    /// files are `0600` inside a sandbox that is deleted at run end.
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
pub enum EnvName {
    /// Exactly this name, compared byte for byte.
    Exact(String),
    /// `<prefix><n>` for a decimal `n`: an indexed family such as
    /// `GIT_CONFIG_KEY_<n>`. Reserved to the builtin git presenter
    /// ([`INDEXED_ENV_OWNER`]).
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
pub struct AcceptedField {
    pub name: String,
    pub spellings: Vec<String>,
    pub required: bool,
}

/// What a presenter may produce, declared once and checked by the host on
/// every render (D20). Anything it renders that is not declared here is
/// refused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PresenterDecl {
    /// Environment variables.
    pub env: Vec<EnvName>,
    /// Files in the credential's presentation directory: one plain component
    /// each.
    pub files: Vec<String>,
    /// A subdirectory of the presentation directory the presenter's files go
    /// into instead (Docker's `DOCKER_CONFIG` names a directory). Reserved to
    /// the first-party owner of that host name.
    pub subdir: Option<String>,
    /// Keys of the config sections it hands its [`merge`](CredentialPresenter::merge).
    pub config_keys: Vec<String>,
    /// Files its merge writes into the consumer's presentation directory.
    pub merged_files: Vec<String>,
    /// Helper shims the host writes for it, by executable name.
    pub shims: Vec<String>,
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
}

/// The argv a helper document names to call back into heph.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HelperCall {
    /// The heph binary.
    pub command: PathBuf,
    /// The argv tail that selects the presenter and this credential.
    pub args: Vec<String>,
}

/// One presentation of one credential's material.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PresentRequest {
    /// The credential's address, for messages.
    pub credential: String,
    /// The declaring package, which a relative deferred reference is
    /// normalized against.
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
    /// The callback argv, when the presentation has a helper.
    pub helper: Option<HelperCall>,
}

/// A section of a per-consumer document: the names it claims (a profile, a
/// machine) and its `key = value` entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSection {
    pub claims: Vec<String>,
    pub entries: Vec<(String, String)>,
}

/// What a presenter rendered for one credential. The host writes it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

/// One credential's part of a merge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergePart {
    pub credential: String,
    pub sections: Vec<ConfigSection>,
}

/// Every part one presenter rendered for one consumer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MergeRequest {
    /// The consumer's presentation directory, where merged files land.
    pub dir: PathBuf,
    pub parts: Vec<MergePart>,
}

/// A merge's result: files in the consumer's directory, and environment set
/// on every credential that contributed a part.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Merged {
    pub files: BTreeMap<String, Vec<u8>>,
    pub env: BTreeMap<String, String>,
}

/// A helper request from a calling tool.
#[derive(Debug, Clone, Serialize, Deserialize)]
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

/// A presenter: one wire format, rendered from material.
pub trait CredentialPresenter: Send + Sync {
    /// The local name; the component is `<plugin>.<local>`.
    fn name(&self) -> &str;
    /// What it may produce. Called once, at registration.
    fn declaration(&self) -> PresenterDecl;
    /// Render one credential's presentation. Pure: writes nothing.
    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered>;
    /// The material fields one presentation with `config` reads, for the
    /// parse-time kind check (I14). The declaration's by default; a templated
    /// presenter answers from its templates.
    fn requires(&self, _config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        Ok(self.declaration().accepts)
    }
    /// Merge every credential's [`Rendered::sections`] for one consumer.
    fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        if req.parts.is_empty() {
            return Ok(Merged::default());
        }
        anyhow::bail!("presenter `{}` merges nothing", self.name())
    }
    /// Answer a helper request: the bytes the calling tool reads on stdout.
    fn respond(&self, _req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        anyhow::bail!("presenter `{}` answers no helper request", self.name())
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
/// The builtin git presenter: the only one that may produce `GIT_CONFIG_*`.
pub const INDEXED_ENV_OWNER: &str = "auth.git";
/// The first-party owner of each host-reserved name it may declare: the
/// Docker config directory is the oci plugin's presenter's (D7), the merged
/// netrc the auth plugin's. Plugin names are unique, so the component name
/// identifies the plugin.
const HOST_NAME_OWNERS: &[(&str, &str)] = &[("docker", "oci.docker"), ("netrc", "auth.netrc")];

/// Names the host uses in a presentation directory itself: the shim
/// directory, Docker's config directory and the merged netrc. `pin.json`, the
/// helper pin an older heph wrote there, stays reserved: releasing it would
/// accept presentations an older heph refused.
pub const HOST_FILE_NAMES: &[&str] = &["pin.json", "bin", "docker", "netrc"];

/// The most bytes one rendered presentation may hold, files and environment
/// together.
pub const RENDERED_MAX_BYTES: usize = 1024 * 1024;

/// The most bytes a helper request body may hold. The host's bound, not the
/// presenter's (D25).
pub const HELPER_STDIN_MAX: usize = 64 * 1024;

/// The longest file name, in bytes, on every supported filesystem.
const FILE_NAME_MAX: usize = 255;

/// Environment variables no presenter may set: the run's own, and every name
/// that changes how a shell or the dynamic loader behaves.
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
/// Reserved to [`INDEXED_ENV_OWNER`].
const GIT_CONFIG_PREFIX: &str = "GIT_CONFIG_";

/// Names that select content rather than carry material (E7): refused from
/// every presenter's declaration.
pub const CONTENT_SELECTORS: &[&str] = &[
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "CLOUDSDK_CORE_PROJECT",
    "CLOUDSDK_COMPUTE_REGION",
    "CLOUDSDK_COMPUTE_ZONE",
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
    "AZURE_SUBSCRIPTION_ID",
];

/// Whether a presented environment variable would override what the host sets
/// for the run, or change how a shell or the loader behaves.
pub fn is_reserved_env_name(name: &str) -> bool {
    RESERVED_ENV.contains(&name) || RESERVED_ENV_PREFIXES.iter().any(|p| name.starts_with(p))
}

fn check_env_name(component: &str, name: &str) -> anyhow::Result<()> {
    if is_reserved_env_name(name) {
        anyhow::bail!(
            "presenter `{component}` sets `{name}`, which the host reserves: a presentation \
             carries material and handles, never the run's own environment"
        );
    }
    if name.starts_with(GIT_CONFIG_PREFIX) && component != INDEXED_ENV_OWNER {
        anyhow::bail!(
            "presenter `{component}` sets `{name}`: `{GIT_CONFIG_PREFIX}*` is reserved to \
             `{INDEXED_ENV_OWNER}`"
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

/// Refuse a name a host name or another name of the same set equals with ASCII
/// case folded: APFS folds case, so `AWS` and `aws` are one file on macOS, and
/// the rule is the same on Linux (O17).
fn check_case_collisions<'a>(
    component: &str,
    names: impl IntoIterator<Item = &'a str>,
    owned: &[&str],
) -> anyhow::Result<()> {
    let mut seen: BTreeMap<String, &str> = BTreeMap::new();
    for name in names {
        let folded = name.to_ascii_lowercase();
        if let Some(host) = HOST_FILE_NAMES
            .iter()
            .find(|h| h.eq_ignore_ascii_case(name) && !owned.contains(h))
        {
            anyhow::bail!(
                "presenter `{component}` names the file `{name}`, which the host uses as `{host}` \
                 in the presentation directory"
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

/// The host names `component` may use as its own.
fn owned_host_names(component: &str) -> Vec<&'static str> {
    HOST_NAME_OWNERS
        .iter()
        .filter(|(_, owner)| *owner == component)
        .map(|(name, _)| *name)
        .collect()
}

/// Check a presenter's declaration at registration (D20, E7).
pub fn check_declaration(component: &str, decl: &PresenterDecl) -> anyhow::Result<()> {
    if decl.templated && component != TEMPLATE_PRESENTER {
        anyhow::bail!(
            "presenter `{component}` declares templated names, which only \
             `{TEMPLATE_PRESENTER}` may"
        );
    }
    for name in &decl.env {
        if let EnvName::Indexed(prefix) = name
            && component != INDEXED_ENV_OWNER
        {
            anyhow::bail!(
                "presenter `{component}` declares the indexed family `{prefix}<n>`, which only \
                 `{INDEXED_ENV_OWNER}` may"
            );
        }
        check_env_name(component, name.as_str())?;
        if let Some(sel) = CONTENT_SELECTORS
            .iter()
            .find(|s| s.eq_ignore_ascii_case(name.as_str()))
        {
            anyhow::bail!(
                "presenter `{component}` declares `{sel}`, which selects content rather than \
                 carrying material: it is an ordinary hashed input on the consumer"
            );
        }
    }
    let owned = owned_host_names(component);
    for name in decl
        .files
        .iter()
        .chain(&decl.merged_files)
        .chain(&decl.shims)
        .chain(&decl.subdir)
    {
        validate_file_name(name)
            .with_context(|| format!("presenter `{component}` declares the name {name:?}"))?;
    }
    if let Some(sub) = &decl.subdir
        && !owned.contains(&sub.as_str())
    {
        anyhow::bail!(
            "presenter `{component}` declares the subdirectory `{sub}`; only the first-party \
             owner of a host name may"
        );
    }
    check_case_collisions(
        component,
        decl.files
            .iter()
            .chain(&decl.merged_files)
            .map(String::as_str),
        &owned,
    )?;
    check_case_collisions(component, decl.shims.iter().map(String::as_str), &[])?;
    Ok(())
}

/// Check what a presenter rendered against its declaration, before anything
/// is written (D20). A templated presenter's names are checked against the
/// reserved sets instead.
pub fn check_rendered(
    component: &str,
    decl: &PresenterDecl,
    rendered: &Rendered,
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
        check_env_name(component, name)?;
        if !decl.templated && !decl.env.iter().any(|d| d.matches(name)) {
            anyhow::bail!(
                "presenter `{component}` rendered the environment variable `{name}`, which it \
                 does not declare"
            );
        }
    }
    let owned = owned_host_names(component);
    for name in rendered.files.keys() {
        validate_file_name(name)
            .with_context(|| format!("presenter `{component}` rendered the file {name:?}"))?;
        if !decl.templated && !decl.files.iter().any(|d| d == name) {
            anyhow::bail!(
                "presenter `{component}` rendered the file `{name}`, which it does not declare"
            );
        }
    }
    check_case_collisions(component, rendered.files.keys().map(String::as_str), &owned)?;
    for shim in &rendered.shims {
        if !decl.shims.contains(shim) {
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
pub fn check_merged(component: &str, decl: &PresenterDecl, merged: &Merged) -> anyhow::Result<()> {
    for name in merged.env.keys() {
        check_env_name(component, name)?;
        if !decl.env.iter().any(|d| d.matches(name)) {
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
/// presentation, naming the presenter, and the process goes on (D25).
pub fn guarded<T>(component: &str, f: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
        Ok(r) => r,
        Err(_) => anyhow::bail!("presenter `{component}` panicked"),
    }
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

    /// Table T-D.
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
        assert!(check_rendered("p.x", &decl, &files(&["config"])).is_ok());
        for near in ["Config", "\u{441}onfig", "config ", "config.d"] {
            let e = err_text(check_rendered("p.x", &decl, &files(&[near])));
            assert!(e.contains("does not declare"), "{near:?}: {e}");
        }

        // Host names, whatever their case.
        for host in ["pin.json", "bin", "docker", "netrc", "BIN", "Pin.json"] {
            let decl = decl_files(&[host]);
            assert!(check_declaration("p.x", &decl).is_err(), "{host}");
        }

        // GIT_CONFIG_* from anyone but the builtin git presenter.
        for name in ["GIT_CONFIG_COUNT", "GIT_CONFIG_VALUE_0"] {
            assert!(
                check_declaration("p.x", &decl_env(&[name])).is_err(),
                "{name}"
            );
            assert!(check_declaration(INDEXED_ENV_OWNER, &decl_env(&[name])).is_ok());
        }
        let indexed = PresenterDecl {
            env: vec![EnvName::Indexed("GIT_CONFIG_KEY_".to_string())],
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &indexed).is_err());
        assert!(check_declaration(INDEXED_ENV_OWNER, &indexed).is_ok());
        let r = Rendered {
            env: BTreeMap::from([("GIT_CONFIG_KEY_12".to_string(), String::new())]),
            ..Rendered::default()
        };
        assert!(check_rendered(INDEXED_ENV_OWNER, &indexed, &r).is_ok());
        let r = Rendered {
            env: BTreeMap::from([("GIT_CONFIG_KEY_x".to_string(), String::new())]),
            ..Rendered::default()
        };
        assert!(check_rendered(INDEXED_ENV_OWNER, &indexed, &r).is_err());

        // A presenter declaring nothing writes nothing.
        let none = PresenterDecl::default();
        let r = Rendered {
            env: BTreeMap::from([("TOKEN".to_string(), "v".to_string())]),
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &r).is_err());
        assert!(check_rendered("p.x", &none, &files(&["f"])).is_err());
        let r = Rendered {
            sections: vec![ConfigSection {
                claims: vec![],
                entries: vec![("k".to_string(), "v".to_string())],
            }],
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &r).is_err());
        let r = Rendered {
            shims: vec!["s".to_string()],
            ..Rendered::default()
        };
        assert!(check_rendered("p.x", &none, &r).is_err());

        // Over the host's size bound, naming it.
        let decl = decl_files(&["big"]);
        let r = Rendered {
            files: BTreeMap::from([("big".to_string(), vec![0; RENDERED_MAX_BYTES + 1])]),
            ..Rendered::default()
        };
        assert!(
            err_text(check_rendered("p.x", &decl, &r)).contains(&RENDERED_MAX_BYTES.to_string())
        );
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
            let e = err_text(check_declaration("p.x", &decl_env(&[name])));
            assert!(e.contains("reserves"), "{name}: {e}");
        }
        assert!(check_declaration("p.x", &decl_env(&["TOKEN"])).is_ok());
        // Only the builtin template presenter may be templated.
        let templated = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        assert!(check_declaration("p.x", &templated).is_err());
        assert!(check_declaration(TEMPLATE_PRESENTER, &templated).is_ok());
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
            "GIT_CONFIG_COUNT",
        ] {
            let r = Rendered {
                env: BTreeMap::from([(name.to_string(), "v".to_string())]),
                ..Rendered::default()
            };
            assert!(
                check_rendered(TEMPLATE_PRESENTER, &decl, &r).is_err(),
                "{name}"
            );
        }
        // Anything else is the author's to name.
        let r = Rendered {
            env: BTreeMap::from([("GH_TOKEN".to_string(), "v".to_string())]),
            ..files(&["kubeconfig"])
        };
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &r).is_ok());
        // Host names are refused at render too.
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &files(&["netrc"])).is_err());
        assert!(check_rendered(TEMPLATE_PRESENTER, &decl, &files(&["Docker"])).is_err());
    }

    #[test]
    fn names_differing_only_by_case_are_refused_on_every_platform() {
        let e = err_text(check_declaration("p.x", &decl_files(&["AWS", "aws"])));
        assert!(e.contains("only by case"), "{e}");
        let decl = PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        };
        let e = err_text(check_rendered(
            TEMPLATE_PRESENTER,
            &decl,
            &files(&["Kc", "kc"]),
        ));
        assert!(e.contains("only by case"), "{e}");
        // A host name's owner may use it; nobody else may, in any case.
        let owner = PresenterDecl {
            subdir: Some("docker".to_string()),
            ..PresenterDecl::default()
        };
        assert!(check_declaration("oci.docker", &owner).is_ok());
        assert!(check_declaration("p.x", &owner).is_err());
        assert!(check_declaration("auth.docker", &owner).is_err());
    }

    #[test]
    fn content_selectors_are_refused_for_every_presenter() {
        for component in ["auth.aws", "auth.gcp", "acme.thing"] {
            for sel in CONTENT_SELECTORS {
                let e = err_text(check_declaration(component, &decl_env(&[sel])));
                assert!(e.contains("selects content"), "{component} {sel}: {e}");
            }
        }
    }

    struct Panics;

    impl CredentialPresenter for Panics {
        fn name(&self) -> &str {
            "panics"
        }
        fn declaration(&self) -> PresenterDecl {
            PresenterDecl::default()
        }
        #[expect(clippy::panic_in_result_fn, reason = "the test is of the guard")]
        fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
            panic!("boom")
        }
    }

    #[test]
    fn a_presenter_panic_is_guarded() {
        let req = PresentRequest {
            credential: "//auth:c".to_string(),
            package: "auth".to_string(),
            material: Material::default(),
            config: serde_json::Value::Null,
            deferred: BTreeMap::new(),
            dir: PathBuf::from("/nonexistent"),
            files: BTreeMap::new(),
            helper: None,
        };
        let e = err_text(guarded("t.panics", || Panics.present(&req)));
        assert!(e.contains("`t.panics` panicked"), "{e}");
        // The process went on: the same guard still returns values.
        assert_eq!(guarded("t.ok", || Ok(1)).expect("ok"), 1);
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

    /// FQ12: `expiry_note` keeps the disk format. Unset, material serializes
    /// to exactly the bytes it did before the field existed; an entry
    /// written then loads with it unset; set, it round-trips.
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
}
