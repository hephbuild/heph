//! The aws plugin's credential presenter: the AWS credential-process contract,
//! or a web identity. Each credential is one section of the one AWS config
//! generated for its consumer, and this presenter merges the sections.
//!
//! A credential presents it with `helper = {"presenter": "aws", ...}` (or
//! `heph.aws.process(...)`); the rest of that dict is this presenter's
//! config, which it checks itself. A workspace that does not configure the
//! `aws` plugin is refused at parse, naming the component.

use anyhow::Context as _;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::kit::{
    RenderCtx, accepts, check_template, decode_config, exact, helper_call, helper_fields,
    json_line, no_deferred, path_string, render, require, rfc3339, shell_join, strings,
    template_requires,
};
use hplugin::credential::source::MaterialKindDecl;
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, ConfigSection, CredentialPresenter, EnvClaim, HelperField,
    HelperFieldType, MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered, RespondRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub mod backend;
pub mod functions;
pub mod s3;
mod s3_object;
pub mod sso_account;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;

pub use backend::cache_backends;

/// Every credential source this plugin provides (`<plugin>.sso_account`),
/// for the plugin configured as `plugin`.
pub fn sources(plugin: &str) -> Vec<Arc<dyn hplugin::credential::source::CredentialSource>> {
    vec![Arc::new(sso_account::SsoAccountSource::new(plugin))]
}

/// This plugin's name. Its presenters are the components `aws` and `aws.s3`,
/// and its `s3://` cache backend is `aws.s3` too.
pub const PLUGIN: &str = "aws";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Aws), Arc::new(s3::S3Auth)]
}

/// The material that both presenters take: a key pair, and a session token if
/// the credentials are temporary.
pub(crate) fn aws_accepts() -> Vec<AcceptedField> {
    vec![
        accepts("access_key_id", AWS_ACCESS_KEY_ID, true),
        accepts("secret_access_key", AWS_SECRET_ACCESS_KEY, true),
        accepts("session_token", AWS_SESSION_TOKEN, false),
    ]
}

/// The section a credential presented with no `profile` claims.
pub const AWS_DEFAULT_PROFILE: &str = "default";

/// The presented file a web identity (`role`) reads its token from:
/// `files = {"token": …}`, which `heph.aws.web_identity` writes.
pub const AWS_WEB_IDENTITY_TOKEN_FILE: &str = "token";

/// The file name of a consumer's generated AWS config, directly under its
/// credential directory. A credential's own directory is its sanitized address,
/// which always starts with `__` (`//` sanitized), so the two cannot collide.
pub const AWS_CONFIG_NAME: &str = "aws-config";
/// The empty shared-credentials file beside [`AWS_CONFIG_NAME`], by the same
/// rule.
pub const AWS_CREDENTIALS_NAME: &str = "aws-credentials";

/// `AWS_PROFILE` on a target with several AWS credentials, none of them
/// `[default]`.
///
/// No section can have this name, because a profile name cannot hold `:`. A
/// tool that names no profile then fails with "profile (heph:no-default)
/// could not be found". Without it, the tool would fall through the SDK's
/// chain to an identity that nothing declared.
pub const AWS_NO_DEFAULT_PROFILE: &str = "heph:no-default";

/// The AWS config keys this presenter's sections may carry.
const AWS_KEYS: &[&str] = &[
    "credential_process",
    "role_arn",
    "web_identity_token_file",
    "role_session_name",
];

// The accepted spellings of each material field. The first one present wins:
// `access_key_id` is what an author writes in a `fields` map, and
// `AccessKeyId` is what the AWS CLI prints. The `aws` kind declares the same
// spellings as aliases, so the presenter, the cache backend and the host's
// kind check accept the same material.
pub(crate) const AWS_ACCESS_KEY_ID: &[&str] = &["access_key_id", "AccessKeyId"];
pub(crate) const AWS_SECRET_ACCESS_KEY: &[&str] = &["secret_access_key", "SecretAccessKey"];
pub(crate) const AWS_SESSION_TOKEN: &[&str] = &["session_token", "SessionToken"];

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation, minus its `presenter`). An unknown key is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct AwsConfig {
    profile: Option<String>,
    default: bool,
    role: Option<String>,
    session_name: Option<String>,
}

/// [`AwsConfig`]'s fields, as the declaration types them for a BUILD file,
/// and as the functions presenting through `aws` name them.
pub(crate) fn aws_helper_fields() -> Vec<HelperField> {
    use HelperFieldType as T;
    helper_fields(&[
        ("profile", T::String),
        ("default", T::Bool),
        ("role", T::String),
        ("session_name", T::String),
    ])
}

impl AwsConfig {
    /// The AWS config sections it claims: its `profile` (or `default`), plus
    /// `default` when `default` is set.
    fn aws_profiles(&self) -> Vec<String> {
        let named = self.profile.as_deref().unwrap_or(AWS_DEFAULT_PROFILE);
        let mut out = vec![named.to_string()];
        if self.profile.is_some() && self.default {
            out.push(AWS_DEFAULT_PROFILE.to_string());
        }
        out
    }
}

/// A profile name as it may appear in a `[profile <name>]` header. The parse
/// check ([`validate_profile_name`]) applies the same rule. The merge calls
/// this again where the name becomes a header, because nothing else stops a
/// name from closing the header.
fn check_profile_header(name: &str) -> anyhow::Result<()> {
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
    Ok(())
}

/// A `profile` as declared: [`check_profile_header`]'s rule, and not
/// `default`. SDKs disagree about whether `[profile default]` and `[default]`
/// are the same. An author who means `[default]` leaves `profile` out, or
/// sets `default = True`.
fn validate_profile_name(name: &str) -> anyhow::Result<()> {
    check_profile_header(name)?;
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
fn validate_session_name(name: &str) -> anyhow::Result<()> {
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

/// The variables through which an AWS SDK picks an identity, or the files it
/// finds one in.
///
/// A presentation whose `env` sets one presents an AWS identity as surely as
/// this presenter does, and it counts as `[default]`: SDKs read
/// `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` before any profile, so
/// `aws --profile ecr` beside one still assumes the variables' role.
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

/// Variables that pick the region an AWS tool works in. They select content,
/// so they are not credential material: no presenter may present one, and a
/// consumer sets them as ordinary hashed inputs.
const AWS_CONTENT_SELECTORS: &[&str] = &["AWS_REGION", "AWS_DEFAULT_REGION"];

/// The material kind this plugin defines: an access key pair, and the
/// session token of temporary credentials.
pub const AWS_KIND: &str = "aws";

/// The claim of one AWS config section: two credentials of one consumer may
/// not present one.
fn profile_claim(name: &str) -> Claim {
    Claim {
        key: name.to_string(),
        label: name.to_string(),
        clash: aws_profile_clash(name),
    }
}

/// The AWS credential-process contract, or a web identity: one section of
/// the consumer's one generated AWS config.
#[derive(Debug)]
pub struct Aws;

/// Why two credentials may not both present one AWS section, for a message.
pub fn aws_profile_clash(name: &str) -> String {
    if name == AWS_DEFAULT_PROFILE {
        "both present as `[default]` (a credential with no `profile`, one with `default = True`, \
         or one presenting AWS_* variables) — give one of them a `profile`"
            .to_string()
    } else {
        format!("both present the AWS profile `{name}` — give one of them another `profile`")
    }
}

/// One `key = value` line of an AWS config section.
///
/// A value that could end the line is refused. Each value is either heph's
/// own (a path, the helper argv) or a role ARN. An ARN with a line break in
/// it is a mistake, or an attempt to add a key that nobody declared.
fn ini_line(key: &str, value: &str) -> anyhow::Result<String> {
    if value.contains(['\n', '\r']) {
        anyhow::bail!("the AWS config value for `{key}` contains a line break");
    }
    Ok(format!("{key} = {value}\n"))
}

/// The parts that contribute a section, one per credential, so a merge can
/// tell one credential from several.
fn contributing_credentials(
    parts: &[hplugin::credential::MergePart],
) -> Vec<&hplugin::credential::MergePart> {
    let mut out: Vec<&hplugin::credential::MergePart> = Vec::new();
    for p in parts.iter().filter(|p| !p.sections.is_empty()) {
        if !out.iter().any(|o| o.credential == p.credential) {
            out.push(p);
        }
    }
    out
}

fn ini_entry(key: &str, value: String) -> anyhow::Result<(String, String)> {
    ini_line(key, &value)?;
    Ok((key.to_string(), value))
}

#[async_trait::async_trait]
impl CredentialPresenter for Aws {
    fn name(&self) -> &str {
        "aws"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&[
                "AWS_CONFIG_FILE",
                "AWS_SHARED_CREDENTIALS_FILE",
                "AWS_PROFILE",
            ]),
            config_keys: strings(AWS_KEYS),
            merged_files: strings(&[AWS_CONFIG_NAME, AWS_CREDENTIALS_NAME]),
            accepts: aws_accepts(),
            responds: true,
            // STS answers in PascalCase (`AccessKeyId`, …): the host's kind
            // check accepts material spelled either way, as this plugin reads it.
            kinds: vec![
                [AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN]
                    .into_iter()
                    .filter_map(<[&str]>::split_first)
                    .fold(
                        MaterialKindDecl::new(
                            AWS_KIND,
                            &["access_key_id", "secret_access_key"],
                            &["session_token"],
                        ),
                        |kind, (field, aliases)| kind.with_aliases(field, aliases),
                    ),
            ],
            content_selectors: strings(AWS_CONTENT_SELECTORS),
            // A target reaches whichever profile the winning source
            // presented, so every source presents the same ones.
            uniform_claims: true,
            env_claim: Some(EnvClaim {
                names: strings(AWS_IDENTITY_ENV),
                claim: Some(profile_claim(AWS_DEFAULT_PROFILE)),
                why: "an AWS SDK reads it before (or instead of) any section of the AWS config \
                      heph generates, so a tool selecting a profile would still use the \
                      variable's identity. Present every AWS credential of a target as a named \
                      profile — `profile = …` on each — rather than through AWS_* variables"
                    .to_string(),
            }),
            helper_fields: aws_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    /// The declaration's own rules, and the AWS config sections it claims:
    /// its `profile` (or `[default]`), plus `[default]` with `default`.
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: AwsConfig = decode_config(PLUGIN, &req.config)?;
        // `role` is the one field rendered as a template; a deferred value
        // anywhere else would reach the presenter unresolved.
        no_deferred(PLUGIN, &req.config, &["role"])?;
        if let Some(role) = &cfg.role {
            check_template("helper.role", role)?;
        }
        if let Some(name) = &cfg.profile {
            validate_profile_name(name)?;
        } else if cfg.default {
            anyhow::bail!(
                "the aws helper's `default = True` needs a `profile`: without one the credential \
                 is already presented as `[default]`"
            );
        }
        if let Some(session) = &cfg.session_name {
            if cfg.role.is_none() {
                anyhow::bail!(
                    "the aws helper's `session_name` names a web-identity session, so it needs a \
                     `role`"
                );
            }
            validate_session_name(session)?;
        }
        if cfg.role.is_some() && !req.files.contains_key(AWS_WEB_IDENTITY_TOKEN_FILE) {
            anyhow::bail!(
                "an aws web-identity helper (`role`) reads its token from the presented file \
                 `{AWS_WEB_IDENTITY_TOKEN_FILE}` — add `files = {{\"{AWS_WEB_IDENTITY_TOKEN_FILE}\": \
                 \"${{id_token}}\"}}`, or use `heph.aws.web_identity`"
            );
        }
        Ok(cfg
            .aws_profiles()
            .iter()
            .map(String::as_str)
            .map(profile_claim)
            .collect())
    }

    /// A web identity (`role`) reads no key pair: the SDK reads the token file
    /// the presentation's templates write, and only `role`'s own references.
    async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let cfg: AwsConfig = decode_config(PLUGIN, config)?;
        match &cfg.role {
            Some(role) => template_requires([role.as_str()]),
            None => Ok(self.declaration().accepts),
        }
    }

    /// A section, not a file: the consumer's other AWS credentials go in the
    /// same document, which [`merge`](Self::merge) writes.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: AwsConfig = decode_config(PLUGIN, &req.config)?;
        let entries = match &cfg.role {
            None => {
                let call = helper_call(req, "aws")?;
                vec![ini_entry(
                    "credential_process",
                    shell_join(&call.command, &call.args),
                )?]
            }
            // A web identity: the SDK assumes the role with the token file
            // itself, and re-reads it on refresh.
            Some(role) => {
                let pkg = PkgBuf::from(req.package.as_str());
                let ctx = RenderCtx {
                    material: &req.material,
                    helper: req.helper.as_ref(),
                    deferred: &req.deferred,
                    pkg: &pkg,
                };
                let role = render(role, &ctx, &req.files)
                    .with_context(|| format!("credential {}: the aws `role`", req.credential))?;
                let token = req.files.get(AWS_WEB_IDENTITY_TOKEN_FILE).ok_or_else(|| {
                    anyhow::anyhow!(
                        "credential {}: an aws web identity needs the presented file \
                         `{AWS_WEB_IDENTITY_TOKEN_FILE}`",
                        req.credential
                    )
                })?;
                let token = token.to_str().ok_or_else(|| {
                    anyhow::anyhow!(
                        "credential {}: the token file path {} is not UTF-8",
                        req.credential,
                        token.display()
                    )
                })?;
                let session = cfg.session_name.as_deref().unwrap_or("heph");
                vec![
                    ini_entry("role_arn", role)?,
                    ini_entry("web_identity_token_file", token.to_string())?,
                    ini_entry("role_session_name", session.to_string())?,
                ]
            }
        };
        Ok(Rendered {
            sections: vec![ConfigSection {
                claims: cfg.aws_profiles(),
                entries,
            }],
            ..Rendered::default()
        })
    }

    /// Write the AWS sections of one consumer's credentials into the one config
    /// it sees, and point every AWS credential at it.
    ///
    /// One file, because `AWS_CONFIG_FILE` names one file and AWS config has no
    /// include. Every contributing credential carries the same three values:
    ///
    /// - `AWS_CONFIG_FILE`, the generated config, each section under a comment
    ///   naming its credential;
    /// - `AWS_SHARED_CREDENTIALS_FILE`, an empty file beside it, so the user's
    ///   `~/.aws/credentials` (found through the passwd entry even without
    ///   `HOME`) cannot shadow a section;
    /// - `AWS_PROFILE`: `default` when some credential is `[default]` or the
    ///   consumer has one AWS credential (which is then `[default]` as well as
    ///   its own profile), and [`AWS_NO_DEFAULT_PROFILE`] otherwise, so a tool
    ///   that selects no profile fails rather than reach an ambient identity.
    ///
    /// Two sections claiming one profile are refused, naming both credentials.
    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let mut by_name: BTreeMap<&str, (&str, &ConfigSection)> = BTreeMap::new();
        for part in &req.parts {
            for s in &part.sections {
                for name in &s.claims {
                    if let Some((other, _)) = by_name.insert(name, (part.credential.as_str(), s)) {
                        anyhow::bail!(
                            "{other} and {} {}",
                            part.credential,
                            aws_profile_clash(name)
                        );
                    }
                }
            }
        }
        if by_name.is_empty() {
            return Ok(Merged::default());
        }
        // A consumer's one AWS credential is its default as well: a tool that
        // names no profile (`aws ecr get-login-password`, a kubeconfig's
        // `aws eks get-token`) has one identity to mean. With several, only the
        // one a declaration made `[default]` is.
        if !by_name.contains_key(AWS_DEFAULT_PROFILE)
            && let [only] = contributing_credentials(&req.parts)[..]
            && let Some(s) = only.sections.first()
        {
            by_name.insert(AWS_DEFAULT_PROFILE, (only.credential.as_str(), s));
        }
        // `[default]` first, then the named profiles in name order: the file is a
        // function of the declarations, whatever order the credentials came in.
        let has_default = by_name.contains_key(AWS_DEFAULT_PROFILE);
        let mut doc = String::new();
        for (name, (credential, s)) in by_name
            .get_key_value(AWS_DEFAULT_PROFILE)
            .into_iter()
            .chain(by_name.iter().filter(|(n, _)| **n != AWS_DEFAULT_PROFILE))
        {
            if credential.contains(['\n', '\r']) {
                anyhow::bail!(
                    "credential address {credential:?} cannot be one AWS config comment line"
                );
            }
            doc.push_str("# ");
            doc.push_str(credential);
            doc.push('\n');
            if *name == AWS_DEFAULT_PROFILE {
                doc.push_str("[default]\n");
            } else {
                // The declaration check covers this too. It is repeated here,
                // because nothing else stops a name from closing the header.
                check_profile_header(name)?;
                doc.push_str("[profile ");
                doc.push_str(name);
                doc.push_str("]\n");
            }
            for (key, value) in &s.entries {
                doc.push_str(&ini_line(key, value)?);
            }
        }
        let profile = if has_default {
            AWS_DEFAULT_PROFILE
        } else {
            AWS_NO_DEFAULT_PROFILE
        };
        Ok(Merged {
            files: BTreeMap::from([
                (AWS_CONFIG_NAME.to_string(), doc.into_bytes()),
                (AWS_CREDENTIALS_NAME.to_string(), Vec::new()),
            ]),
            env: BTreeMap::from([
                (
                    "AWS_CONFIG_FILE".to_string(),
                    path_string(&req.dir.join(AWS_CONFIG_NAME)),
                ),
                (
                    "AWS_SHARED_CREDENTIALS_FILE".to_string(),
                    path_string(&req.dir.join(AWS_CREDENTIALS_NAME)),
                ),
                ("AWS_PROFILE".to_string(), profile.to_string()),
            ]),
        })
    }

    /// The AWS credential-process contract.
    ///
    /// `Version` must be `1`, because the SDKs reject anything else.
    /// `Expiration` is RFC 3339, and the SDK runs the helper again by it.
    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let m = &req.material;
        let mut doc = serde_json::json!({
            "Version": 1,
            "AccessKeyId": require(m, AWS_ACCESS_KEY_ID, "access key id")?,
            "SecretAccessKey": require(m, AWS_SECRET_ACCESS_KEY, "secret access key")?,
        });
        if let Some(t) = m.field(AWS_SESSION_TOKEN)
            && let Some(o) = doc.as_object_mut()
        {
            o.insert(
                "SessionToken".to_string(),
                serde_json::Value::String(t.to_string()),
            );
        }
        if let Some(at) = m.expires_at.and_then(rfc3339)
            && let Some(o) = doc.as_object_mut()
        {
            o.insert("Expiration".to_string(), serde_json::Value::String(at));
        }
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
mod linked_tests;
#[cfg(test)]
mod tests;
