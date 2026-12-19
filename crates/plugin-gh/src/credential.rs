//! The gh plugin's credential presenter: the git credential-helper protocol,
//! `gh.git`.
//!
//! A credential presents it with `helper = {"presenter": "gh.git", "hosts":
//! [...]}` (or `heph.auth.git(...)` / `heph.auth.github(...)`); a workspace
//! that does not configure the `gh` plugin is refused at parse, naming the
//! component.

use hplugin::credential::kit::{
    accepts, decode_config, helper_call, helper_fields, is_write, no_deferred, require, shell_join,
    strings,
};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, EnvName, HelperFieldType, PresentRequest,
    PresenterDecl, Rendered, RespondRequest, UnmatchedRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Every presenter the gh plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Git)]
}

/// The component name a decode error names.
const COMPONENT: &str = "gh.git";

// The material spellings accepted, first present wins. Declared from the same
// lists `respond` reads, so the declaration and the behaviour cannot drift.
const GIT_PASSWORD: &[&str] = &["token", "password", "value"];
const USERNAME: &[&str] = &["username", "user"];

/// The helper fields this presenter reads (the auth plugin's `helper`
/// presentation, minus its `presenter`). An unknown key is refused.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct GitConfig {
    hosts: Vec<String>,
}

/// The git credential-helper protocol, injected through `GIT_CONFIG_*` so no
/// gitconfig is written and the developer's own is never touched.
#[derive(Debug)]
pub struct Git;

/// The `protocol` and `host` of a git credential request, which is `key=value`
/// lines up to a blank line or EOF, each ended by LF or CRLF.
#[derive(Debug, Default)]
struct GitRequest<'a> {
    protocol: Option<&'a str>,
    host: Option<&'a str>,
}

fn parse_git_request(stdin: &str) -> anyhow::Result<GitRequest<'_>> {
    if stdin.contains('\0') {
        anyhow::bail!("the git credential request holds a NUL byte");
    }
    let mut out = GitRequest::default();
    for (i, line) in stdin.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            break;
        }
        // The line itself is not quoted: a request may carry a password.
        let Some((k, v)) = line.split_once('=') else {
            anyhow::bail!(
                "line {} of the git credential request has no `=`",
                i.saturating_add(1)
            );
        };
        let slot = match k {
            "protocol" => &mut out.protocol,
            "host" => &mut out.host,
            // `path`, `wwwauth[]`, `capability[]`, …: not what a helper is
            // scoped by.
            _ => continue,
        };
        if slot.replace(v).is_some() {
            anyhow::bail!("the git credential request names `{k}` twice");
        }
    }
    Ok(out)
}

impl CredentialPresenter for Git {
    fn name(&self) -> &str {
        "git"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: vec![
                EnvName::Exact("GIT_CONFIG_COUNT".to_string()),
                EnvName::Indexed("GIT_CONFIG_KEY_".to_string()),
                EnvName::Indexed("GIT_CONFIG_VALUE_".to_string()),
            ],
            env_prefixes: strings(&["GIT_CONFIG_"]),
            accepts: vec![
                accepts("password", GIT_PASSWORD, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            helper_fields: helper_fields(&[("hosts", HelperFieldType::Strings)]),
            ..PresenterDecl::default()
        }
    }

    /// A helper with no host matches no fetch; no field renders a template.
    fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: GitConfig = decode_config(COMPONENT, &req.config)?;
        no_deferred(COMPONENT, &req.config, &[])?;
        if cfg.hosts.is_empty() {
            anyhow::bail!(
                "the git credential helper needs at least one entry in `hosts` — a credential \
                 config with no host matches no fetch"
            );
        }
        Ok(Vec::new())
    }

    /// Through the environment rather than a gitconfig: it avoids generating a
    /// file, avoids any chance of touching the developer's real one, and the
    /// settings vanish with the process.
    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: GitConfig = decode_config(COMPONENT, &req.config)?;
        let call = helper_call(req, "git")?;
        let helper_value = format!("!{}", shell_join(&call.command, &call.args));
        let mut env =
            BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), cfg.hosts.len().to_string())]);
        for (i, host) in cfg.hosts.iter().enumerate() {
            env.insert(
                format!("GIT_CONFIG_KEY_{i}"),
                format!("credential.https://{host}.helper"),
            );
            env.insert(format!("GIT_CONFIG_VALUE_{i}"), helper_value.clone());
        }
        Ok(Rendered {
            env,
            ..Rendered::default()
        })
    }

    /// `key=value` lines terminated by a blank line, in both directions.
    /// `password_expiry_utc` is a Unix timestamp git honours by re-asking once
    /// it passes — which is what makes this presenter survive an expiry
    /// mid-fetch.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        if is_write(req) {
            return Ok(Vec::new());
        }
        let asked = parse_git_request(&req.stdin)?;
        if let Some(cfg) = &req.config {
            let cfg: GitConfig = decode_config(COMPONENT, cfg)?;
            let host = asked.host.unwrap_or_default();
            let hit = asked.protocol == Some("https")
                && !host.is_empty()
                && cfg.hosts.iter().any(|h| h.eq_ignore_ascii_case(host));
            if !hit {
                return Err(UnmatchedRequest {
                    asked: format!("{}://{host}", asked.protocol.unwrap_or_default()),
                    declared: cfg.hosts,
                }
                .into());
            }
        }
        let m = &req.material;
        let password = require(m, GIT_PASSWORD, "token")?;
        // Not `<token>` here: git sends the username as basic-auth, and GitHub
        // (the dominant case) accepts any non-empty username with a token as
        // the password.
        let username = m.field(USERNAME).unwrap_or("x-access-token");
        let mut out = String::new();
        // Echo back the protocol/host git asked about. Git tolerates their
        // absence, but returning them is what lets a helper be scoped to one
        // host in a config that also has others.
        if let Some(p) = asked.protocol {
            out.push_str(&format!("protocol={p}\n"));
        }
        if let Some(h) = asked.host {
            out.push_str(&format!("host={h}\n"));
        }
        out.push_str(&format!("username={username}\n"));
        out.push_str(&format!("password={password}\n"));
        if let Some(at) = m.expires_at {
            out.push_str(&format!("password_expiry_utc={at}\n"));
        }
        out.push('\n');
        Ok(out.into_bytes())
    }
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;
