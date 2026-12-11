//! The aws plugin's credential presenter: the AWS credential-process contract,
//! or a web identity, as one section of the consumer's one generated AWS config
//! (D5: the per-consumer merge is this presenter's).
//!
//! `heph.auth.aws(...)` and a `helper` with `dialect = "aws"` keep their names
//! (D7): the auth plugin maps the dialect to this presenter, and a workspace
//! that does not configure the `aws` plugin is refused at parse, naming it.

use anyhow::Context as _;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::kit::{
    RenderCtx, accepts, decode_config, exact, helper_call, json_line, path_string, render, require,
    rfc3339, shell_join, strings, template_requires,
};
use hplugin::credential::{
    AcceptedField, ConfigSection, CredentialPresenter, MergeRequest, Merged, PresentRequest,
    PresenterDecl, Rendered, RespondRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

pub mod backend;
pub mod functions;

pub use backend::backends;

/// This plugin's name: its presenter is the component `aws`, its `s3://`
/// cache backend `aws.s3`.
pub const PLUGIN: &str = "aws";

/// Every presenter this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Aws)]
}

/// The section a credential presented with no `profile` claims.
pub const AWS_DEFAULT_PROFILE: &str = "default";

/// The presented file a web identity (`role`) reads its token from:
/// `files = {"token": …}`, which `heph.auth.aws_web_identity` writes.
pub const AWS_WEB_IDENTITY_TOKEN_FILE: &str = "token";

/// The file name of a consumer's generated AWS config, directly under its
/// credential directory. A credential's own directory is its sanitized address,
/// which always starts with `__` (`//` sanitized), so the two cannot collide.
pub const AWS_CONFIG_NAME: &str = "aws-config";
/// The empty shared-credentials file beside [`AWS_CONFIG_NAME`], by the same
/// rule.
pub const AWS_CREDENTIALS_NAME: &str = "aws-credentials";

/// `AWS_PROFILE` on a target none of whose credentials is `[default]`.
///
/// A name no section can have (a profile name cannot hold `:`), so a tool
/// that names no profile fails with "profile (heph:no-default) could not be
/// found" instead of falling through the SDK's chain to an identity nothing
/// declared.
pub const AWS_NO_DEFAULT_PROFILE: &str = "heph:no-default";

/// The AWS config keys this presenter's sections may carry.
const AWS_KEYS: &[&str] = &[
    "credential_process",
    "role_arn",
    "web_identity_token_file",
    "role_session_name",
];

// The material spellings accepted, first present wins: `AccessKeyId` from
// the AWS CLI, `access_key_id` from a `fields` map an author wrote. Core's
// own, so the presenter, the cache backend and the host's kind check accept
// the same material.
const AWS_ACCESS_KEY_ID: &[&str] = hplugin::credential::source::MaterialKind::AWS_ACCESS_KEY_ID;
const AWS_SECRET_ACCESS_KEY: &[&str] =
    hplugin::credential::source::MaterialKind::AWS_SECRET_ACCESS_KEY;
const AWS_SESSION_TOKEN: &[&str] = hplugin::credential::source::MaterialKind::AWS_SESSION_TOKEN;

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation). Unknown keys — its `dialect`, other dialects' fields — are
/// ignored.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct AwsConfig {
    profile: Option<String>,
    default: bool,
    role: Option<String>,
    session_name: Option<String>,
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

/// A profile name as it may appear in a `[profile <name>]` header. The auth
/// plugin checks the declaration with the same rule; this is the check where
/// the name becomes a header, since nothing else stops it closing one.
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
/// A value that could end the line is refused: everything here is either
/// heph's own (a path, the helper argv) or a role ARN, and an ARN with a line
/// break in it is a mistake, or an attempt to add a key nobody declared.
fn ini_line(key: &str, value: &str) -> anyhow::Result<String> {
    if value.contains(['\n', '\r']) {
        anyhow::bail!("the AWS config value for `{key}` contains a line break");
    }
    Ok(format!("{key} = {value}\n"))
}

fn ini_entry(key: &str, value: String) -> anyhow::Result<(String, String)> {
    ini_line(key, &value)?;
    Ok((key.to_string(), value))
}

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
            accepts: vec![
                accepts("access_key_id", AWS_ACCESS_KEY_ID, true),
                accepts("secret_access_key", AWS_SECRET_ACCESS_KEY, true),
                accepts("session_token", AWS_SESSION_TOKEN, false),
            ],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    /// A web identity (`role`) reads no key pair: the SDK reads the token file
    /// the presentation's templates write, and only `role`'s own references.
    fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let cfg: AwsConfig = decode_config(PLUGIN, config)?;
        match &cfg.role {
            Some(role) => template_requires([role.as_str()]),
            None => Ok(self.declaration().accepts),
        }
    }

    /// A section, not a file: the consumer's other AWS credentials go in the
    /// same document, which [`merge`](Self::merge) writes.
    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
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
    /// - `AWS_PROFILE`: `default` when some credential is `[default]`, and
    ///   [`AWS_NO_DEFAULT_PROFILE`] otherwise, so a tool that selects no profile
    ///   fails rather than reach an ambient identity.
    ///
    /// Two sections claiming one profile are refused, naming both credentials.
    fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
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
                // Checked on the declaration already; checked again where it
                // becomes a header, since nothing else stops it closing one.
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
    /// `Version` must be `1` — the SDKs reject anything else outright — and
    /// `Expiration` is RFC 3339, which is what the SDK re-invokes against.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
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
mod tests;
