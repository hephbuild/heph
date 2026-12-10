//! How material reaches a consumer.
//!
//! A presentation is the *shape* a credential arrives in, and nothing else. The
//! rule it exists to enforce is the sharpest one in the design:
//!
//! > A presentation may carry only **material** and the handles needed to use it
//! > — keys, tokens, a token-file path, a helper argv. Anything that **selects
//! > content** (a region, an account, a project, a profile in the ambient
//! > config) is an ordinary hashed input on the consumer.
//!
//! The AWS helper's `profile` is a handle, not one of those: it names the
//! section heph writes for this credential, and the consumer's own hashed
//! command selects it.
//!
//! heph cannot check that rule mechanically, and it is worth being precise about
//! how far the vocabulary gets. Three keys, a closed set of helper dialects and a
//! four-token template grammar mean a *key* like `region` is rejected outright —
//! there is nowhere to put it. A content-selecting **value** is not caught:
//! `{"env": {"AWS_REGION": "eu-west-1"}}` parses, because it is the same shape
//! `heph.auth.aws_web_identity` uses to carry a role ARN, which is a handle
//! rather than a selector. Nothing from the outside tells those apart.
//!
//! What keeps that sound is the contract rather than the parser: a target whose
//! *output* depends on which identity ran it is not cacheable and says so with
//! `cache = False`. That is a deliberate, recorded decision — making it
//! structural would cost CI its remote sharing on every private fetch — and the
//! audit it owes in exchange is `heph auth explain` plus a documented rule, not a
//! check. See `docs/CREDENTIALS.md`, "The rule that is easiest to get wrong".

use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hplugin::driver::Deferred;
use hplugin::htspec::{FromSpecValue, SpecStruct};
use std::collections::{BTreeMap, BTreeSet};

/// A callback protocol heph speaks on a tool's behalf.
///
/// Each of these is a **third-party wire format with exactly one correct
/// encoding**, which is the whole reason they are presets rather than something
/// an author hand-rolls: getting a field name wrong is a silent failure inside
/// somebody else's SDK. The set is closed because the number of such formats is
/// small and known.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Dialect {
    /// The AWS credential-process contract: a config file naming
    /// `heph __auth-helper aws <addr>` as a profile's `credential_process`.
    Aws,
    /// GCP executable-sourced external-account credentials.
    Gcp,
    /// The Docker credential-helper protocol, via a `docker-credential-heph`
    /// shim and a generated `DOCKER_CONFIG` directory.
    Docker,
    /// The git credential-helper protocol, injected through `GIT_CONFIG_*` so no
    /// gitconfig is written and the developer's own is never touched.
    Git,
    /// The client-go `ExecCredential` object. Unlike the others heph writes no
    /// document: the author templates the kubeconfig and places the argv with
    /// `${helper:command}` and `${helper:args}`.
    Kubernetes,
}

/// Decoded through [`Dialect::parse`] rather than `#[derive(SpecEnum)]`, so the
/// name table and its message exist once: the same string is also parsed out of
/// `heph __auth-helper <dialect>`'s argv, where there is no `Value` to decode.
impl FromSpecValue for Dialect {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        Self::parse(&String::from_spec_value(v)?)
    }

    /// The spellings [`Dialect::parse`] accepts, from the same table.
    fn spec_param_type() -> ParamType {
        ParamType::one_of(Self::ALL.map(Self::as_str))
    }
}

impl Dialect {
    /// Every dialect. [`parse`](Self::parse) matches a string against these
    /// [`as_str`](Self::as_str) spellings and the schema lists them, so the
    /// accepted set and the documented one are the same list.
    pub const ALL: [Self; 5] = [
        Self::Aws,
        Self::Gcp,
        Self::Docker,
        Self::Git,
        Self::Kubernetes,
    ];

    pub fn parse(s: &str) -> anyhow::Result<Self> {
        Self::ALL
            .into_iter()
            .find(|d| d.as_str() == s)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown credential helper dialect {s:?} — expected one of {}. A helper is a \
                     protocol heph speaks on a tool's behalf; for a tool that speaks none, use \
                     `env` or `files`",
                    Self::ALL.map(Self::as_str).join(", ")
                )
            })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Aws => "aws",
            Self::Gcp => "gcp",
            Self::Docker => "docker",
            Self::Git => "git",
            Self::Kubernetes => "kubernetes",
        }
    }

    /// Whether heph generates the tool's configuration document itself.
    ///
    /// False only for [`Kubernetes`](Self::Kubernetes): a kubeconfig is not
    /// purely a credential format — it also carries the cluster, which is the
    /// author's — so heph supplies only the callback argv.
    pub fn writes_a_document(self) -> bool {
        !matches!(self, Self::Kubernetes)
    }
}

/// A helper presentation: which dialect, and the handles that dialect needs.
///
/// Every field here is a *handle* — which registries this credential covers,
/// which git hosts, which workload-identity audience to present it as. None of
/// them selects content, which is the test §2 of the design applies to
/// everything on this side of the line.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default, SpecStruct)]
pub struct Helper {
    /// Which callback protocol heph speaks: `aws`, `gcp`, `docker`, `git` or
    /// `kubernetes`.
    pub dialect: Option<Dialect>,
    /// Docker: registries this credential authenticates. Empty is an error —
    /// a credHelpers map with no entries authenticates nothing.
    pub registries: Vec<String>,
    /// Git: hosts this credential authenticates.
    pub hosts: Vec<String>,
    /// GCP: the workload-identity-pool audience the token is presented for.
    pub audience: Option<String>,
    /// GCP: a service account to impersonate. Some Google services do not accept
    /// a federated identity directly, which is why this exists at all.
    pub impersonate: Option<String>,
    /// AWS: the profile this credential is presented as, `[profile <name>]` in
    /// the config file heph generates. Absent, it is `[default]`.
    ///
    /// A handle, not a selector: the consumer's own command names the profile
    /// (`aws --profile ecr …`), and that command is hashed. Which account the
    /// profile reaches is the credential's identity, which the contract already
    /// keeps off every key. Every AWS credential on one target shares one
    /// generated file, which is what lets a target use two accounts at once.
    ///
    /// This and the three fields below are left out of the serialization when
    /// unset, so a declaration that uses none of them keeps the resolution key
    /// (and the cached material) it had before they existed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// AWS: with `profile`, present this credential as `[default]` too, for a
    /// tool that names no profile.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub default: bool,
    /// AWS: present a web identity instead of a credential-process callback.
    /// The profile assumes this role with the presented `token` file. heph
    /// performs no token exchange; the AWS SDK does, and re-reads the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<Deferred<String>>,
    /// AWS: the web identity's session name. Only with `role`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
}

/// The section an AWS helper writes into the target's one generated config,
/// for a credential presented as `[default]`.
pub const AWS_DEFAULT_PROFILE: &str = "default";

/// `${netrc:<field>}`: a material field written as one netrc token, refused
/// at render when it is empty, holds whitespace or starts with `"`. What
/// `heph.auth.netrc` writes for its `login` and `password`.
pub const NETRC_KIND: &str = "netrc";

/// The presented file an AWS web-identity helper (`role`) reads its token
/// from: `files = {"token": …}`, which `heph.auth.aws_web_identity` writes.
pub const AWS_WEB_IDENTITY_TOKEN_FILE: &str = "token";

/// How a template error in the aws helper's `role` names the field.
const AWS_ROLE_FIELD: &str = "helper.role";

/// The variables through which an AWS SDK picks an identity, or the files it
/// finds one in.
///
/// A presentation whose `env` sets one presents an AWS identity as surely as
/// an `aws` helper does, and it counts as `[default]`: SDKs read
/// `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` before any profile, so
/// `aws --profile ecr` beside one still assumes the variables' role. Beside
/// an `aws` helper's own `env` each is refused, since the helper sets or
/// overrides what these name.
pub const AWS_IDENTITY_ENV: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_ROLE_ARN",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_PROFILE",
    "AWS_DEFAULT_PROFILE",
    "AWS_CONFIG_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
];

impl Helper {
    pub fn dialect(&self) -> anyhow::Result<Dialect> {
        self.dialect
            .ok_or_else(|| anyhow::anyhow!("credential `helper` needs a `dialect`"))
    }

    /// The AWS config sections this helper claims: its `profile` (or
    /// `default`), plus `default` when `default` is set. Empty for any other
    /// dialect.
    ///
    /// Two credentials on one target may not claim the same section, which the
    /// engine checks when it resolves the target's credentials.
    pub fn aws_profiles(&self) -> impl Iterator<Item = &str> {
        let aws = self.dialect == Some(Dialect::Aws);
        let named = aws.then(|| self.profile.as_deref().unwrap_or(AWS_DEFAULT_PROFILE));
        let also_default =
            (aws && self.profile.is_some() && self.default).then_some(AWS_DEFAULT_PROFILE);
        named.into_iter().chain(also_default)
    }

    /// The AWS-only fields, checked against the dialect and each other.
    fn validate_aws(&self, files: &BTreeMap<String, Deferred<String>>) -> anyhow::Result<()> {
        let set: Vec<&str> = [
            ("profile", self.profile.is_some()),
            ("default", self.default),
            ("role", self.role.is_some()),
            ("session_name", self.session_name.is_some()),
        ]
        .into_iter()
        .filter_map(|(k, on)| on.then_some(k))
        .collect();
        if self.dialect != Some(Dialect::Aws) {
            if let Some(k) = set.first() {
                anyhow::bail!(
                    "`{k}` is a field of the `aws` credential helper, and this helper speaks `{}`",
                    self.dialect.map(Dialect::as_str).unwrap_or("?")
                );
            }
            return Ok(());
        }
        if let Some(name) = &self.profile {
            validate_aws_profile_name(name)?;
        } else if self.default {
            anyhow::bail!(
                "the aws helper's `default = True` needs a `profile`: without one the credential \
                 is already presented as `[default]`"
            );
        }
        if let Some(session) = &self.session_name {
            if self.role.is_none() {
                anyhow::bail!(
                    "the aws helper's `session_name` names a web-identity session, so it needs a \
                     `role`"
                );
            }
            validate_aws_session_name(session)?;
        }
        if self.role.is_some() && !files.contains_key(AWS_WEB_IDENTITY_TOKEN_FILE) {
            anyhow::bail!(
                "an aws web-identity helper (`role`) reads its token from the presented file \
                 `{AWS_WEB_IDENTITY_TOKEN_FILE}` — add `files = {{\"{AWS_WEB_IDENTITY_TOKEN_FILE}\": \
                 \"${{id_token}}\"}}`, or use `heph.auth.aws_web_identity`"
            );
        }
        Ok(())
    }
}

/// An AWS profile name heph writes into a config section header.
///
/// Letters, digits, `-`, `_` and `.`: every name a team uses, and nothing that
/// could close the `[profile …]` header or start a new line in the generated
/// file. `default` is refused because `[profile default]` and `[default]` are
/// two spellings SDKs disagree about; the credential means `[default]`, which
/// is what leaving `profile` out (or `default = True`) says.
pub fn validate_aws_profile_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        anyhow::bail!(
            "AWS profile name {name:?} must be non-empty letters, digits, `-`, `_` or `.` — it \
             becomes a `[profile {name}]` section header in the config heph generates"
        );
    }
    if name == AWS_DEFAULT_PROFILE {
        anyhow::bail!(
            "AWS profile name `default`: leave `profile` out to present the credential as \
             `[default]`, or pass `default = True` beside a named profile"
        );
    }
    Ok(())
}

/// A web-identity session name, as STS accepts it: 2 to 64 ASCII letters,
/// digits and `_+=,.@-`. Checked on the declaration, so a bad one is reported
/// where it was written rather than by `AssumeRoleWithWebIdentity` inside a
/// target.
fn validate_aws_session_name(name: &str) -> anyhow::Result<()> {
    let ok = (2..=64).contains(&name.len())
        && name.chars().all(|c| {
            c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '=' | ',' | '.' | '@' | '-')
        });
    if !ok {
        anyhow::bail!(
            "the aws helper's `session_name` {name:?} must be 2 to 64 letters, digits or \
             `_+=,.@-` — STS refuses any other role session name"
        );
    }
    Ok(())
}

/// How material reaches the sandbox.
///
/// Three shapes, in preference order, and they compose: a kubernetes helper is a
/// `files` kubeconfig plus an `env` pointing at it plus the callback argv.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default, SpecStruct)]
pub struct Presentation {
    /// Name → template. Injected as **runtime** environment — never `env`, never
    /// `pass_env` — so it cannot reach a def hash by construction.
    pub env: BTreeMap<String, Deferred<String>>,
    /// Name → content template. Written by the host at `0600` under the sandbox
    /// root, beside the workspace directory and never inside it, and deleted at
    /// run end whatever the outcome. Reachable as `${file:<name>}`.
    pub files: BTreeMap<String, Deferred<String>>,
    /// A callback protocol. The only presentation that survives expiry.
    #[spec(parse = parse_helper, ty = super::functions::helper_ty())]
    pub helper: Option<Helper>,
    /// netrc entries, which the host renders and **merges** with every other
    /// netrc credential of the same target into the one file `NETRC` names.
    /// What `heph.auth.netrc` returns.
    ///
    /// Left out of the serialization when unset, so a declaration without it
    /// keeps the resolution key (and the cached material) it had before.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub netrc: Option<Netrc>,
}

/// A netrc presentation: one `machine <m> login <login> password <password>`
/// entry per machine.
///
/// Typed rather than a `files` template so the host can merge the entries of
/// every netrc credential a target holds into one file, refuse a machine two
/// of them cover, and still tell a driver which credential covers which host
/// (`CredentialMount::netrc`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, Default, SpecStruct)]
pub struct Netrc {
    /// The hosts this credential covers, one entry each.
    pub machines: Vec<String>,
    /// The `login` token: a template over material, `${netrc:<field>}`.
    pub login: Deferred<String>,
    /// The `password` token, likewise.
    pub password: Deferred<String>,
}

/// The variable a netrc presentation points at the consumer's merged netrc.
pub const NETRC_ENV: &str = "NETRC";

/// The name of a credential's own netrc file in its directory, which a
/// `files` entry beside a `netrc` presentation may not take.
pub const NETRC_FILE: &str = "netrc";

/// Why a value cannot be one netrc token: netrc splits on whitespace, and
/// curl reads a leading `"` as a quote. Its `Display` never quotes the value,
/// which may be material.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetrcTokenProblem {
    Empty,
    Whitespace,
    LeadingQuote,
}

impl NetrcTokenProblem {
    pub fn of(value: &str) -> Option<Self> {
        if value.is_empty() {
            Some(Self::Empty)
        } else if value.chars().any(char::is_whitespace) {
            Some(Self::Whitespace)
        } else if value.starts_with('"') {
            Some(Self::LeadingQuote)
        } else {
            None
        }
    }
}

impl std::fmt::Display for NetrcTokenProblem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "is empty",
            Self::Whitespace => "holds whitespace",
            Self::LeadingQuote => "starts with `\"`",
        })
    }
}

impl Netrc {
    /// The machines, lowercased: what two credentials are compared by, since
    /// a host name is case-insensitive.
    pub fn machine_keys(&self) -> impl Iterator<Item = String> + '_ {
        self.machines.iter().map(|m| m.to_ascii_lowercase())
    }
}

impl Presentation {
    pub fn is_empty(&self) -> bool {
        self.env.is_empty()
            && self.files.is_empty()
            && self.helper.is_none()
            && self.netrc.is_none()
    }

    /// The AWS config sections this presentation claims on a target: its aws
    /// helper's ([`Helper::aws_profiles`]), or `[default]` when its `env` sets
    /// any of [`AWS_IDENTITY_ENV`], or none.
    ///
    /// An identity in the environment is `[default]` because that is what a
    /// tool naming no profile uses, and what one naming a profile may still
    /// use: SDKs read the role variables before any profile.
    pub fn aws_profiles(&self) -> BTreeSet<&str> {
        let helper: BTreeSet<&str> = self
            .helper
            .as_ref()
            .map(|h| h.aws_profiles().collect())
            .unwrap_or_default();
        if !helper.is_empty() {
            return helper;
        }
        if self.aws_identity_env().is_some() {
            return BTreeSet::from([AWS_DEFAULT_PROFILE]);
        }
        BTreeSet::new()
    }

    /// The first variable of [`AWS_IDENTITY_ENV`] this presentation's `env`
    /// sets, if any.
    pub fn aws_identity_env(&self) -> Option<&str> {
        self.env
            .keys()
            .map(String::as_str)
            .find(|k| AWS_IDENTITY_ENV.contains(k))
    }

    /// The presenter calls this presentation is rendered by, in order: the
    /// template presenter for `env`/`files`, then `netrc`, then the helper's
    /// dialect (D7's legacy names, `auth.<dialect>` for now).
    ///
    /// Each call carries the presenter's slice of the declaration and the
    /// presentation's helper dialect, which the host turns into the callback
    /// argv every presenter of it renders `${helper:…}` from.
    pub fn calls(&self) -> anyhow::Result<Vec<PresenterCall>> {
        use anyhow::Context as _;
        let helper = self.helper.as_ref().map(Helper::dialect).transpose()?;
        let mut out = Vec::with_capacity(3);
        if !self.env.is_empty() || !self.files.is_empty() {
            out.push(PresenterCall {
                component: hplugin::credential::TEMPLATE_PRESENTER,
                config: serde_json::json!({ "env": self.env, "files": self.files }),
                helper,
            });
        }
        if let Some(n) = &self.netrc {
            out.push(PresenterCall {
                component: NETRC_PRESENTER,
                config: serde_json::to_value(n).context("serialize the netrc presentation")?,
                helper,
            });
        }
        if let (Some(h), Some(d)) = (&self.helper, helper) {
            out.push(PresenterCall {
                component: super::presenters::dialect_component(d),
                config: serde_json::to_value(h).context("serialize the helper presentation")?,
                helper,
            });
        }
        Ok(out)
    }
}

/// The builtin netrc presenter's component.
pub const NETRC_PRESENTER: &str = "auth.netrc";

/// One presenter call of a [`Presentation`]: which presenter, its slice of the
/// declaration, and the presentation's helper dialect.
#[derive(Debug, Clone, PartialEq)]
pub struct PresenterCall {
    /// `<plugin>.<local>`.
    pub component: &'static str,
    /// Handed to the presenter as `PresentRequest::config`.
    pub config: serde_json::Value,
    /// The presentation's helper dialect, if any: the host writes the pin and
    /// passes the callback argv (`PresentRequest::helper`) to every call.
    pub helper: Option<Dialect>,
}

impl Presentation {
    /// Parse a presentation from its BUILD-file value, then check it.
    ///
    /// Accepts the map form written by hand and the dicts the `heph.auth.*`
    /// presets return — which are the same thing, deliberately: a preset is a
    /// function returning a value the author could have typed.
    ///
    /// The parse is `#[derive(SpecStruct)]`: the key set, the per-field decoding
    /// and the unknown-key refusal all come from the field list, so the parser
    /// and the schema cannot drift. What stays here is the part that is not
    /// parsing — the emptiness rule and [`validate`](Self::validate).
    pub fn parse(v: &Value) -> anyhow::Result<Self> {
        use anyhow::Context as _;
        let out = Self::from_spec_value(v).context(
            "credential `present` takes `env` (name → template), `files` (name → content \
             template) and/or `helper` (a callback protocol). Configuration that selects content \
             (a region, an account, a project) is a hashed input on the consumer, not part of a \
             presentation",
        )?;
        if out.is_empty() {
            anyhow::bail!(
                "credential `present` is empty — a credential that presents nothing hands its \
                 consumer no identity"
            );
        }
        out.validate()?;
        Ok(out)
    }

    /// Reject a template referring to a kind that does not exist here.
    ///
    /// Done on the declaration so a typo is reported once, at the source, rather
    /// than once per consumer at acquisition time — and long before any material
    /// has been fetched, which is the point at which a mistake is cheapest.
    fn validate(&self) -> anyhow::Result<()> {
        // A presented file's name becomes one path component under the run's
        // credential directory. Anything else escapes it — and the teardown that
        // deletes those files only removes that directory, so an escaped `0600`
        // token would be left behind with nothing to collect it. Checked on the
        // declaration, where the author can see it.
        for name in self.files.keys() {
            validate_file_name(name)?;
        }
        // The aws helper's `role` is a template too: an ARN is configuration a
        // Terraform output may own, so `${read://…}` reaches it like any `env`.
        let role = self
            .helper
            .as_ref()
            .and_then(|h| h.role.as_ref())
            .map(|r| (AWS_ROLE_FIELD, r));
        let netrc = self
            .netrc
            .iter()
            .flat_map(|n| [("netrc.login", &n.login), ("netrc.password", &n.password)]);
        for (name, tmpl) in self
            .env
            .iter()
            .chain(self.files.iter())
            .map(|(k, v)| (k.as_str(), v))
            .chain(role)
            .chain(netrc)
        {
            for piece in hcore::template::parse(tmpl.raw())
                .with_context_name(name)?
                .iter()
            {
                let hcore::template::Piece::Ref(r) = piece else {
                    continue;
                };
                match r.kind {
                    // A bare `${name}` is a material field. Which fields exist
                    // depends on which source wins, so it can only be checked at
                    // acquisition — where the error names the credential, the
                    // field and the source that produced the material.
                    None => {}
                    // A material field as one netrc token: checked at render,
                    // like a bare `${name}`, plus its token rule.
                    Some(NETRC_KIND) => {}
                    Some("file") => {}
                    // A deferred value: an ARN, an audience, a registry —
                    // configuration whose owner is the Terraform that created it
                    // rather than this BUILD file. The host resolves it before the
                    // presentation is rendered, and folds the producer into *this
                    // credential's* key.
                    //
                    // Note this is the one kind here that is not material: it is
                    // read from a cached artifact, so it must be something you
                    // would commit. A token is not — that is what makes it a
                    // credential rather than configuration.
                    Some("read") => {}
                    Some("helper") => match r.arg {
                        "command" | "args" => {}
                        other => anyhow::bail!(
                            "unknown template token `${{helper:{other}}}` in `{name}` — expected \
                             `${{helper:command}}` (the heph binary) or `${{helper:args}}` (the \
                             argv tail that selects a dialect and this credential)"
                        ),
                    },
                    // `${src:}` is the sandbox path of an artifact, and a
                    // credential has no sandbox — it is a declaration the host
                    // reads, not a target that runs. Refused at the declaration
                    // rather than left to resolve to nothing.
                    // `${runtime_read:}` is kept out of the cache key, and what a
                    // credential presents selects what its consumer may reach:
                    // an identity is never a label.
                    Some(hcore::template::RUNTIME_READ_KIND) => anyhow::bail!(
                        "`{}` in `{name}`: a credential refuses `${{runtime_read://…}}`, which is \
                         kept out of the cache key. What a credential presents selects what its \
                         consumer reaches, and a runtime read is a label, never a selector: use \
                         `${{read://…}}`",
                        r.raw
                    ),
                    Some(hcore::template::SRC_KIND) => anyhow::bail!(
                        "`{}` in `{name}`: a credential has no sandbox, so there is no path for \
                         `${{src://…}}` to name. Use `${{read://…}}` for a producer's contents, \
                         or take the artifact as an ordinary dep on the consumer",
                        r.raw
                    ),
                    Some(other) => anyhow::bail!(
                        "unknown template kind {other:?} in `{name}` — a presentation understands \
                         `${{<field>}}` (material), `${{netrc:<field>}}` (material as one netrc \
                         token), `${{file:<name>}}`, `${{helper:command}}`, \
                         `${{helper:args}}` and `${{read://pkg:name}}` (a deferred value). Write a \
                         literal `$` as `$$`"
                    ),
                }
            }
        }
        if let Some(h) = &self.helper {
            let dialect = h.dialect()?;
            h.validate_aws(&self.files)?;
            if dialect == Dialect::Aws
                && let Some(var) = self.aws_identity_env()
            {
                anyhow::bail!(
                    "`{var}` in `env` beside the `aws` helper: the helper presents this \
                     credential as a section of the AWS config heph generates, and an SDK reads \
                     `{var}` before (or instead of) that section, so the two would disagree about \
                     the identity. Drop `{var}` from `env`"
                );
            }
            match dialect {
                Dialect::Docker if h.registries.is_empty() => anyhow::bail!(
                    "the docker credential helper needs at least one entry in `registries` — a \
                     credHelpers map with no entries authenticates nothing"
                ),
                Dialect::Git if h.hosts.is_empty() => anyhow::bail!(
                    "the git credential helper needs at least one entry in `hosts` — a credential \
                     config with no host matches no fetch"
                ),
                Dialect::Gcp if h.audience.is_none() => anyhow::bail!(
                    "the gcp credential helper needs an `audience` — the workload-identity pool \
                     provider this token is presented for"
                ),
                _ => {}
            }
            // The one dialect that writes no document is also the one that
            // cannot be reached without the author placing the callback: a
            // kubernetes helper with no `${helper:command}` anywhere is inert.
            if !dialect.writes_a_document()
                && !self
                    .files
                    .values()
                    .chain(self.env.values())
                    .any(|t| t.raw().contains("${helper:command}"))
            {
                anyhow::bail!(
                    "a `kubernetes` helper writes no document of its own, so nothing calls back \
                     into heph unless the kubeconfig you present places it — put \
                     `${{helper:command}}` and `${{helper:args}}` in the `exec` stanza of the \
                     user you present"
                );
            }
        }
        if let Some(n) = &self.netrc {
            n.validate()?;
            if self.env.contains_key(NETRC_ENV) {
                anyhow::bail!(
                    "`{NETRC_ENV}` in `env` beside `netrc`: heph points `{NETRC_ENV}` at the netrc \
                     it merges from every netrc credential of the target. Drop it from `env`"
                );
            }
            if self.files.contains_key(NETRC_FILE) {
                anyhow::bail!(
                    "a `files` entry named `{NETRC_FILE}` beside `netrc`: that name is the \
                     credential's own netrc file. Rename the entry"
                );
            }
        }
        Ok(())
    }
}

impl Netrc {
    /// Every machine one netrc token, and at least one: an entry with no
    /// machine covers nothing, and heph writes no `default` entry.
    fn validate(&self) -> anyhow::Result<()> {
        if self.machines.is_empty() {
            anyhow::bail!(
                "`netrc` needs at least one entry in `machines` — a netrc with no machine \
                 authenticates nothing"
            );
        }
        for m in &self.machines {
            // A host name, not material: quoting it is safe.
            if let Some(problem) = NetrcTokenProblem::of(m) {
                anyhow::bail!("netrc machine {m:?} {problem}, so it cannot be one netrc token");
            }
        }
        for (name, t) in [("login", &self.login), ("password", &self.password)] {
            if t.raw().is_empty() {
                anyhow::bail!("`netrc` needs a `{name}`");
            }
        }
        Ok(())
    }
}

/// `anyhow::Context` for a template parse, naming the field it came from.
trait ContextName<T> {
    fn with_context_name(self, name: &str) -> anyhow::Result<T>;
}

impl<T> ContextName<T> for anyhow::Result<T> {
    fn with_context_name(self, name: &str) -> anyhow::Result<T> {
        use anyhow::Context as _;
        self.with_context(|| format!("in `{name}`"))
    }
}

/// A presented file's name must be a single plain path component.
pub fn validate_file_name(name: &str) -> anyhow::Result<()> {
    let mut comps = std::path::Path::new(name).components();
    let plain =
        matches!(comps.next(), Some(std::path::Component::Normal(_))) && comps.next().is_none();
    if !plain {
        anyhow::bail!(
            "credential file name {name:?} must be a plain name with no `/` and no `..` — it \
             becomes one path component under the run's credential directory, and that directory \
             is what gets deleted at run end"
        );
    }
    Ok(())
}

/// `helper = "kubernetes"` — the shorthand for a dialect that needs no options —
/// or the full dict, whose keys [`Helper`]'s derive owns.
///
/// Shape dispatch rather than a union, for the reason `TargetSpecCache` gives:
/// a map *commits* to the dict arm, so an unknown key inside it reports itself
/// rather than being masked by a generic "expected string | map".
fn parse_helper(v: &Value) -> anyhow::Result<Option<Helper>> {
    let h = match v {
        Value::Null() => return Ok(None),
        Value::String(s) => Helper {
            dialect: Some(Dialect::parse(s)?),
            ..Helper::default()
        },
        other => Helper::from_spec_value(other)
            .map_err(|e| anyhow::anyhow!("{e:#}"))
            .map_err(|e| {
                anyhow::anyhow!("credential `present.helper` must be a dialect name or a dict: {e}")
            })?,
    };
    // A helper with no dialect is inert — nothing to speak.
    h.dialect()?;
    Ok(Some(h))
}

// `sources` is an ordered, heterogeneous list — a bare address or one of five
// inline kinds, discriminated by `kind` — which is the one shape the derive's
// field types cannot describe, so [`SourceDecl::parse`] dispatches by hand. The
// three helpers below exist only to carry the field name into the message; the
// decoding itself is the shared `FromSpecValue` every other driver uses, so
// "what is a string here" has exactly one answer workspace-wide.

pub(crate) fn string(v: &Value, what: &str) -> anyhow::Result<String> {
    use anyhow::Context as _;
    String::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

pub(crate) fn strings(v: &Value, what: &str) -> anyhow::Result<Vec<String>> {
    use anyhow::Context as _;
    Vec::<String>::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

pub(crate) fn str_map(v: &Value, what: &str) -> anyhow::Result<BTreeMap<String, String>> {
    use anyhow::Context as _;
    BTreeMap::<String, String>::from_spec_value(v).with_context(|| format!("credential `{what}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    /// The schema is the parser's table: every listed dialect decodes to
    /// itself, and a near-miss is refused by both.
    #[test]
    fn dialect_schema_is_exactly_the_parsed_spellings() {
        let ty = Dialect::spec_param_type();
        assert_eq!(
            ty,
            ParamType::one_of(["aws", "gcp", "docker", "git", "kubernetes"])
        );
        for l in ty.literals() {
            let d = Dialect::from_spec_value(&s(l)).expect("listed dialect parses");
            assert_eq!(d.as_str(), l);
        }
        for near_miss in ["k8s", "Docker", ""] {
            assert!(!ty.matches(&s(near_miss)));
            Dialect::parse(near_miss).expect_err("near-miss refused");
        }
    }

    /// D7: a presentation is the template presenter, then netrc, then its
    /// helper's `auth.<dialect>`, each with its slice of the declaration.
    #[test]
    fn a_presentation_maps_to_its_presenter_calls_in_order() {
        let p = Presentation {
            env: BTreeMap::from([("KUBECONFIG".to_string(), Deferred::new("${file:kc}"))]),
            netrc: Some(Netrc {
                machines: vec!["x.example".to_string()],
                login: Deferred::new("${netrc:u}"),
                password: Deferred::new("${netrc:p}"),
            }),
            helper: Some(Helper {
                dialect: Some(Dialect::Git),
                hosts: vec!["github.com".to_string()],
                ..Helper::default()
            }),
            ..Presentation::default()
        };
        let calls = p.calls().expect("calls");
        let names: Vec<&str> = calls.iter().map(|c| c.component).collect();
        assert_eq!(names, ["auth.template", "auth.netrc", "auth.git"]);
        assert!(calls.iter().all(|c| c.helper == Some(Dialect::Git)));
        assert_eq!(
            calls.first().map(|c| &c.config),
            Some(&serde_json::json!({"env": {"KUBECONFIG": "${file:kc}"}, "files": {}}))
        );
        assert_eq!(
            calls.get(1).map(|c| &c.config["login"]),
            Some(&serde_json::json!("${netrc:u}"))
        );
        assert_eq!(
            calls.get(2).map(|c| &c.config["hosts"]),
            Some(&serde_json::json!(["github.com"]))
        );

        // A helper alone is one call; nothing at all is none.
        let only = Presentation {
            helper: Some(Helper {
                dialect: Some(Dialect::Kubernetes),
                ..Helper::default()
            }),
            ..Presentation::default()
        };
        let calls = only.calls().expect("calls");
        assert_eq!(
            calls.iter().map(|c| c.component).collect::<Vec<_>>(),
            ["auth.kubernetes"]
        );
        assert!(Presentation::default().calls().expect("calls").is_empty());
    }

    #[test]
    fn an_env_presentation_parses() {
        let p = Presentation::parse(&map(&[(
            "env",
            map(&[("CLOUDFLARE_API_TOKEN", s("${token}"))]),
        )]))
        .expect("parse");
        assert_eq!(
            p.env.get("CLOUDFLARE_API_TOKEN").map(|d| d.raw()),
            Some("${token}")
        );
    }

    /// I3 / D16: a presentation refuses `${runtime_read://…}` in every template
    /// field, naming it, while `${read://…}` is accepted in the same place.
    #[test]
    fn runtime_read_allowed_or_refused_per_driver() {
        Presentation::parse(&map(&[(
            "env",
            map(&[("AWS_ROLE_ARN", s("${read://infra:role-arn}"))]),
        )]))
        .expect("a read is accepted");
        for field in ["env", "files"] {
            let err = Presentation::parse(&map(&[(
                field,
                map(&[("X", s("arn:${runtime_read://infra:role-arn}"))]),
            )]))
            .expect_err(field);
            let msg = format!("{err:#}");
            assert!(
                msg.contains("refuses `${runtime_read://…}`")
                    && msg.contains("a label, never a selector"),
                "{field}: {msg}"
            );
        }
    }

    /// A deferred value belongs in a presentation template, where heph
    /// substitutes it, and nowhere else in a credential — because nothing else in
    /// a credential is rendered, so the text would reach the tool verbatim.
    #[test]
    fn a_deferred_reference_outside_a_presentation_template_is_refused() {
        // The value of an `env`/`files` entry is a template: allowed.
        Presentation::parse(&map(&[(
            "env",
            map(&[("AWS_ROLE_ARN", s("${read://infra:role-arn}"))]),
        )]))
        .expect("a presentation template renders references");

        // Its *key* is not.
        let err = Presentation::parse(&map(&[("env", map(&[("${read://infra:name}", s("x"))]))]))
            .expect_err("a variable name is not a template");
        assert!(
            format!("{err:#}").contains("does not accept one"),
            "{err:#}"
        );

        // Nor is a helper handle.
        let err = Presentation::parse(&map(&[(
            "helper",
            map(&[
                ("dialect", s("gcp")),
                ("audience", s("${read://infra:wif}")),
            ]),
        )]))
        .expect_err("a helper handle is not a template");
        assert!(
            format!("{err:#}").contains("does not accept one"),
            "{err:#}"
        );
    }

    #[test]
    fn a_region_has_nowhere_to_go() {
        // The design's sharpest rule, enforced by the vocabulary rather than by
        // a check: there is no key a region fits in.
        let err = Presentation::parse(&map(&[("region", s("eu-west-1"))])).expect_err("must fail");
        let msg = format!("{err:#}");
        // The derive names the offending key; the context says where a region
        // does belong.
        assert!(msg.contains("region"), "{msg}");
        assert!(msg.contains("hashed input on the consumer"), "{msg}");
    }

    #[test]
    fn an_unknown_template_kind_is_rejected_at_the_declaration() {
        let err = Presentation::parse(&map(&[("env", map(&[("A", s("${secret:x}"))]))]))
            .expect_err("must fail");
        assert!(
            format!("{err:#}").contains("unknown template kind"),
            "{err:#}"
        );
    }

    #[test]
    fn a_bare_field_reference_is_accepted_because_only_a_source_knows_its_fields() {
        Presentation::parse(&map(&[("env", map(&[("A", s("${anything}"))]))])).expect("parse");
    }

    #[test]
    fn the_helper_shorthand_is_a_dialect_name() {
        let p = Presentation::parse(&map(&[
            ("helper", s("kubernetes")),
            (
                "files",
                map(&[("kubeconfig", s("command: ${helper:command}"))]),
            ),
        ]))
        .expect("parse");
        assert_eq!(p.helper.and_then(|h| h.dialect), Some(Dialect::Kubernetes));
    }

    #[test]
    fn a_kubernetes_helper_that_places_no_callback_is_inert_and_says_so() {
        let err = Presentation::parse(&map(&[("helper", s("kubernetes"))])).expect_err("must fail");
        assert!(format!("{err:#}").contains("${helper:command}"), "{err:#}");
    }

    #[test]
    fn a_docker_helper_with_no_registries_authenticates_nothing() {
        let err = Presentation::parse(&map(&[("helper", map(&[("dialect", s("docker"))]))]))
            .expect_err("must fail");
        assert!(format!("{err:#}").contains("registries"), "{err:#}");
    }

    #[test]
    fn a_file_name_that_escapes_the_credential_directory_is_rejected() {
        for bad in ["../leak", "a/b", "/tmp/leak", "..", "."] {
            let err = Presentation::parse(&map(&[("files", map(&[(bad, s("${token}"))]))]))
                .expect_err("must reject");
            assert!(format!("{err:#}").contains("plain name"), "{bad}: {err:#}");
        }
        Presentation::parse(&map(&[("files", map(&[("token", s("${token}"))]))])).expect("parse");
    }

    #[test]
    fn an_empty_presentation_is_rejected() {
        let err = Presentation::parse(&Value::Map(Default::default())).expect_err("must fail");
        assert!(format!("{err:#}").contains("presents nothing"), "{err:#}");
    }

    fn aws_helper(pairs: &[(&str, Value)]) -> Value {
        let mut h = vec![("dialect", s("aws"))];
        h.extend(pairs.iter().cloned());
        map(&[("helper", map(&h))])
    }

    fn profiles(p: &Presentation) -> Vec<&str> {
        p.helper
            .as_ref()
            .map(|h| h.aws_profiles().collect())
            .unwrap_or_default()
    }

    /// Which `[…]` sections an aws helper claims: the one it names, `default`
    /// when it names none, and `default` beside its own when asked. Two
    /// credentials on one target are refused for claiming the same one.
    #[test]
    fn an_aws_helper_claims_its_profile_or_default() {
        let bare = Presentation::parse(&map(&[("helper", s("aws"))])).expect("parse");
        assert_eq!(profiles(&bare), ["default"]);

        let named = Presentation::parse(&aws_helper(&[("profile", s("ecr"))])).expect("parse");
        assert_eq!(profiles(&named), ["ecr"]);

        let both = Presentation::parse(&aws_helper(&[
            ("profile", s("ecr")),
            ("default", Value::Bool(true)),
        ]))
        .expect("parse");
        assert_eq!(profiles(&both), ["ecr", "default"]);

        // Any other dialect claims none.
        let gcp = Presentation::parse(&map(&[(
            "helper",
            map(&[("dialect", s("gcp")), ("audience", s("//x"))]),
        )]))
        .expect("parse");
        assert!(profiles(&gcp).is_empty());
    }

    /// Each AWS field outside its rule is refused at the declaration, naming
    /// the field: a near-miss that parsed would surface as an SDK error inside
    /// someone's target instead.
    #[test]
    fn aws_helper_fields_are_checked_against_the_dialect_and_each_other() {
        let token = ("files", map(&[("token", s("${id_token}"))]));
        let cases: Vec<(&str, Value, &str)> = vec![
            (
                "profile on another dialect",
                map(&[(
                    "helper",
                    map(&[
                        ("dialect", s("git")),
                        ("hosts", Value::List(vec![s("github.com")])),
                        ("profile", s("ecr")),
                    ]),
                )]),
                "`profile` is a field of the `aws`",
            ),
            (
                "default without a profile",
                aws_helper(&[("default", Value::Bool(true))]),
                "needs a `profile`",
            ),
            (
                "session name without a role",
                aws_helper(&[("session_name", s("ci"))]),
                "needs a `role`",
            ),
            (
                "role without a token file",
                aws_helper(&[("role", s("arn:aws:iam::1:role/r"))]),
                "presented file `token`",
            ),
            (
                "the name `default`",
                aws_helper(&[("profile", s("default"))]),
                "leave `profile` out",
            ),
            (
                "a name that closes the header",
                aws_helper(&[("profile", s("a]\n[evil"))]),
                "section header",
            ),
            (
                "an empty name",
                aws_helper(&[("profile", s(""))]),
                "non-empty",
            ),
            (
                "a name with a space",
                aws_helper(&[("profile", s("my profile"))]),
                "section header",
            ),
            (
                "a non-ASCII name",
                aws_helper(&[("profile", s("prød"))]),
                "section header",
            ),
        ];
        for (what, v, want) in cases {
            let err = Presentation::parse(&v).expect_err(what);
            assert!(format!("{err:#}").contains(want), "{what}: {err:#}");
        }

        // The web-identity form parses with its token file, and its role is a
        // template like any `env` value: a Terraform output may own the ARN.
        let Value::Map(mut m) = aws_helper(&[
            ("profile", s("ecr")),
            ("role", s("${read://infra:role-arn}")),
            ("session_name", s("ci")),
        ]) else {
            panic!("a map");
        };
        m.insert(token.0.to_string(), token.1.clone());
        let p = Presentation::parse(&Value::Map(m)).expect("web identity parses");
        let h = p.helper.expect("helper");
        assert_eq!(
            h.role.as_ref().map(|r| r.raw()),
            Some("${read://infra:role-arn}")
        );

        // A typo'd template kind in the role is caught where `env`'s would be.
        let Value::Map(mut m) = aws_helper(&[("role", s("${fiel:token}"))]) else {
            panic!("a map");
        };
        m.insert(token.0.to_string(), token.1);
        let err = Presentation::parse(&Value::Map(m)).expect_err("unknown kind");
        assert!(format!("{err:#}").contains("helper.role"), "{err:#}");
    }

    /// An AWS identity in the environment is `[default]`: it is what a tool
    /// naming no profile uses, and SDKs read the role variables before any
    /// profile. A presentation of anything else claims no AWS section.
    #[test]
    fn an_aws_identity_in_the_environment_claims_default() {
        // `heph.auth.aws_web_identity()` without a profile.
        let web_identity = Presentation::parse(&map(&[
            ("files", map(&[("token", s("${id_token}"))])),
            (
                "env",
                map(&[
                    ("AWS_WEB_IDENTITY_TOKEN_FILE", s("${file:token}")),
                    ("AWS_ROLE_ARN", s("arn:aws:iam::1:role/r")),
                    ("AWS_ROLE_SESSION_NAME", s("heph")),
                ]),
            ),
        ]))
        .expect("parse");
        assert_eq!(
            web_identity.aws_profiles(),
            BTreeSet::from([AWS_DEFAULT_PROFILE])
        );

        let keys = Presentation::parse(&map(&[(
            "env",
            map(&[("AWS_ACCESS_KEY_ID", s("${access_key_id}"))]),
        )]))
        .expect("parse");
        assert_eq!(keys.aws_profiles(), BTreeSet::from([AWS_DEFAULT_PROFILE]));

        // A region selects content; it is no identity.
        let other = Presentation::parse(&map(&[(
            "env",
            map(&[("TOKEN", s("${token}")), ("AWS_REGION", s("eu-west-1"))]),
        )]))
        .expect("parse");
        assert!(other.aws_profiles().is_empty());

        // A helper's own claim is the presentation's.
        let named = Presentation::parse(&aws_helper(&[("profile", s("ecr"))])).expect("parse");
        assert_eq!(named.aws_profiles(), BTreeSet::from(["ecr"]));
    }

    /// An aws helper beside an AWS identity variable in its own `env` would
    /// present two identities the SDK picks between by its own precedence.
    #[test]
    fn an_aws_helper_beside_an_aws_identity_variable_is_refused() {
        for &var in AWS_IDENTITY_ENV {
            let Value::Map(mut m) = aws_helper(&[]) else {
                panic!("a map");
            };
            m.insert("env".to_string(), map(&[(var, s("x"))]));
            let err = Presentation::parse(&Value::Map(m)).expect_err(var);
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("`{var}` in `env` beside the `aws`")),
                "{msg}"
            );
        }
        // Configuration beside it is not an identity.
        let Value::Map(mut m) = aws_helper(&[]) else {
            panic!("a map");
        };
        m.insert("env".to_string(), map(&[("AWS_REGION", s("eu-west-1"))]));
        Presentation::parse(&Value::Map(m)).expect("a region beside the helper");
    }

    /// STS's role session name grammar, `[\w+=,.@-]{2,64}`, checked on the
    /// declaration.
    #[test]
    fn an_aws_session_name_is_checked_against_what_sts_accepts() {
        let with_session = |name: &str| {
            let Value::Map(mut m) = aws_helper(&[
                ("role", s("arn:aws:iam::1:role/r")),
                ("session_name", s(name)),
            ]) else {
                panic!("a map");
            };
            m.insert("files".to_string(), map(&[("token", s("${id_token}"))]));
            Presentation::parse(&Value::Map(m))
        };
        let too_long = "a".repeat(65);
        for bad in ["", "a", too_long.as_str(), "my session", "ci/main", "prød"] {
            let err = with_session(bad).expect_err(bad);
            assert!(
                format!("{err:#}").contains("`session_name`"),
                "{bad:?}: {err:#}"
            );
        }
        let longest = "a".repeat(64);
        for good in [
            "ci",
            "heph",
            "a_b+c=d,e.f@g-h",
            "GitHub-Run.42",
            longest.as_str(),
        ] {
            with_session(good).unwrap_or_else(|e| panic!("{good:?}: {e:#}"));
        }
    }
}
