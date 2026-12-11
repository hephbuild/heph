//! The auth plugin's builtin presenters: template, netrc and git.
//!
//! Each is pure (D25): `present` returns what to write and the host writes it,
//! after checking every name against the presenter's `declaration` (D20).
//! `respond` answers a helper request with the bytes the calling tool reads,
//! which are third-party grammars heph must produce byte-exactly — each one
//! has a pinned conformance test below.
//!
//! The vendor wire formats are their plugins' (D7): `aws`, `gcp`,
//! `k8s.kubernetes` and `oci.docker`. The auth plugin keeps their legacy
//! dialect names and maps each to its component ([`dialect_component`]); the
//! template renderer they share is the SDK's (`hplugin::credential::kit`).

use super::present::{AWS_DEFAULT_PROFILE, Dialect, NETRC_ENV, NETRC_FILE};
use anyhow::Context as _;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::kit::{
    NetrcTokenProblem, RenderCtx, accepts, decode_config as config, exact, helper_call, is_write,
    path_string, render, require, shell_join, strings, template_requires,
};
use hplugin::credential::{
    AcceptedField, ConfigSection, CredentialPresenter, EnvName, HelperCall, MergeRequest, Merged,
    PresentRequest, PresenterDecl, Rendered, RespondRequest, UnmatchedRequest,
};
use std::collections::BTreeMap;
use std::sync::Arc;

/// The plugin the builtin presenters belong to: each is `auth.<local>`.
pub const AUTH_PLUGIN: &str = "auth";

/// The file name of a consumer's merged netrc, directly under its credential
/// directory. A credential's own directory is its sanitized address, which
/// always starts with `__` (`//` sanitized), so the two cannot collide.
pub const NETRC_MERGED_NAME: &str = "netrc";

/// The netrc presenter's section keys: one machine's entry.
const NETRC_KEYS: &[&str] = &["machine", "login", "password"];

// The material spellings the git dialect accepts, first present wins. Declared
// from the same lists `respond` reads, so the declaration and the behaviour
// cannot drift.
const GIT_PASSWORD: &[&str] = &["token", "password", "value"];
const USERNAME: &[&str] = &["username", "user"];

/// Every builtin presenter of the auth plugin, for the engine to register.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Template), Arc::new(Netrc), Arc::new(Git)]
}

/// The builtin presenter with this local name, or `None`.
pub fn presenter(local: &str) -> Option<Arc<dyn CredentialPresenter>> {
    presenters().into_iter().find(|p| p.name() == local)
}

/// The presenter component a helper dialect is rendered by (D7): the legacy
/// dialect names stay the BUILD surface, and each maps to the plugin that owns
/// the wire format. `git` is auth's own.
pub fn dialect_component(d: Dialect) -> &'static str {
    match d {
        Dialect::Aws => "aws",
        Dialect::Gcp => "gcp",
        Dialect::Docker => "oci.docker",
        Dialect::Git => "auth.git",
        Dialect::Kubernetes => "k8s.kubernetes",
    }
}

/// The helper fields the git dialect reads; see `present::Helper`. Unknown
/// keys (its `dialect`, the other dialects' fields) are ignored.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct GitConfig {
    hosts: Vec<String>,
}

/// The script the host writes for a declared helper shim: exec the callback.
pub fn shim_script(call: &HelperCall) -> String {
    format!(
        "#!/bin/sh\nexec {} \"$@\"\n",
        shell_join(&call.command, &call.args)
    )
}

/// Percent-encode an audience for the OIDC endpoint's query string.
pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// auth.template
// ---------------------------------------------------------------------------

/// `env` and `files` templates over material: names come from the
/// declaration, so the host checks them at render rather than at registration.
#[derive(Debug)]
pub struct Template;

#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct TemplateConfig {
    env: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

impl CredentialPresenter for Template {
    fn name(&self) -> &str {
        "template"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            templated: true,
            ..PresenterDecl::default()
        }
    }

    fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let cfg: TemplateConfig = self::config("auth.template", config)?;
        template_requires(
            cfg.env
                .values()
                .chain(cfg.files.values())
                .map(String::as_str),
        )
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: TemplateConfig = config("auth.template", &req.config)?;
        let pkg = PkgBuf::from(req.package.as_str());
        let ctx = RenderCtx {
            material: &req.material,
            helper: req.helper.as_ref(),
            deferred: &req.deferred,
            pkg: &pkg,
        };
        let mut paths = req.files.clone();
        let mut out = Rendered::default();

        // A file's *content* may name another presented file — `heph.auth.gcp`'s
        // `external_account` document points at `${file:token}` — so one pass in
        // map order is not enough. Retry until a round makes no progress, then
        // report the error from the file that is still stuck.
        //
        // Progress-bounded rather than depth-bounded: it terminates because every
        // round either resolves at least one file or stops, and it does not
        // silently cap how deep a legitimate chain may be. Refusing to iterate
        // further than that is what keeps this from becoming a template language.
        let mut pending: Vec<(&String, &String)> = cfg.files.iter().collect();
        let mut stuck: Option<(String, anyhow::Error)> = None;
        while !pending.is_empty() {
            let before = pending.len();
            let mut retry = Vec::with_capacity(before);
            stuck = None;
            for (name, tmpl) in pending {
                match render(tmpl, &ctx, &paths) {
                    Ok(body) => {
                        paths.insert(name.clone(), req.dir.join(name));
                        out.files.insert(name.clone(), body.into_bytes());
                    }
                    Err(e) => {
                        // Keep the first round's real error — "no material field
                        // `tokn`" is the message the author needs, not a generic
                        // "does not resolve".
                        if stuck.is_none() {
                            stuck = Some((name.clone(), e));
                        }
                        retry.push((name, tmpl));
                    }
                }
            }
            // No file resolved this round, so none ever will.
            if retry.len() == before {
                break;
            }
            pending = retry;
        }
        if let Some((name, err)) = stuck {
            return Err(err.context(format!(
                "credential {}: presented file `{name}`",
                req.credential
            )));
        }

        for (name, tmpl) in &cfg.env {
            let value = render(tmpl, &ctx, &paths).with_context(|| {
                format!(
                    "credential {}: environment variable `{name}`",
                    req.credential
                )
            })?;
            let max = hplugin::driver::CREDENTIAL_ENV_MAX_BYTES;
            if value.len() > max {
                anyhow::bail!(
                    "credential {}: `{name}` is {} bytes, over the {max}-byte limit for a \
                     presented environment value. Something that large is a document, not a \
                     token — present it as a `files` entry and point a variable at the path",
                    req.credential,
                    value.len()
                );
            }
            out.env.insert(name.clone(), value);
        }
        Ok(out)
    }
}

// ---------------------------------------------------------------------------
// auth.netrc
// ---------------------------------------------------------------------------

/// netrc entries: this credential's own file, for a driver that needs to know
/// which credential covers a host, and its part of the consumer's merged
/// netrc, which `NETRC` names.
#[derive(Debug)]
pub struct Netrc;

#[derive(Debug, serde::Deserialize)]
struct NetrcConfig {
    machines: Vec<String>,
    login: String,
    password: String,
}

/// Why two credentials may not both present one netrc machine.
pub fn netrc_machine_clash(machine: &str) -> String {
    format!(
        "both present the netrc machine `{machine}` — a request carries one identity, so drop \
         `{machine}` from one of them"
    )
}

fn section_entry<'a>(s: &'a ConfigSection, key: &str) -> anyhow::Result<&'a str> {
    s.entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("a netrc section has no `{key}`"))
}

impl CredentialPresenter for Netrc {
    fn name(&self) -> &str {
        "netrc"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&[NETRC_ENV]),
            files: strings(&[NETRC_FILE]),
            config_keys: strings(NETRC_KEYS),
            merged_files: strings(&[NETRC_MERGED_NAME]),
            ..PresenterDecl::default()
        }
    }

    fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        let cfg: NetrcConfig = self::config("auth.netrc", config)?;
        template_requires([cfg.login.as_str(), cfg.password.as_str()])
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: NetrcConfig = config("auth.netrc", &req.config)?;
        let pkg = PkgBuf::from(req.package.as_str());
        let ctx = RenderCtx {
            material: &req.material,
            helper: req.helper.as_ref(),
            deferred: &req.deferred,
            pkg: &pkg,
        };
        let token = |what: &str, tmpl: &str| -> anyhow::Result<String> {
            let value = render(tmpl, &ctx, &req.files)
                .with_context(|| format!("credential {}: the netrc `{what}`", req.credential))?;
            // `${netrc:<field>}` checked each field; the whole token is
            // checked too, for the literal text around them.
            if let Some(problem) = NetrcTokenProblem::of(&value) {
                anyhow::bail!(
                    "credential {}: the netrc `{what}` {problem}, so it cannot be one netrc token",
                    req.credential
                );
            }
            Ok(value)
        };
        let login = token("login", &cfg.login)?;
        let password = token("password", &cfg.password)?;
        let mut own = String::new();
        let mut sections = Vec::with_capacity(cfg.machines.len());
        for m in &cfg.machines {
            own.push_str(&format!("machine {m} login {login} password {password}\n"));
            sections.push(ConfigSection {
                // Lowercased: what two credentials are compared by, since a
                // host name is case-insensitive.
                claims: vec![m.to_ascii_lowercase()],
                entries: vec![
                    ("machine".to_string(), m.clone()),
                    ("login".to_string(), login.clone()),
                    ("password".to_string(), password.clone()),
                ],
            });
        }
        Ok(Rendered {
            files: BTreeMap::from([(NETRC_FILE.to_string(), own.into_bytes())]),
            sections,
            netrc_file: Some(NETRC_FILE.to_string()),
            ..Rendered::default()
        })
    }

    /// One netrc per consumer, because `NETRC` names one file: every netrc
    /// credential's entries, in machine order, and `NETRC` pointing at it.
    ///
    /// A machine two credentials present is refused, naming both: curl takes
    /// the first entry, so one identity would silently lose.
    fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let mut by_machine: BTreeMap<&str, (&str, String)> = BTreeMap::new();
        for part in &req.parts {
            for s in &part.sections {
                let Some(machine) = s.claims.first() else {
                    anyhow::bail!("a netrc section of {} claims no machine", part.credential);
                };
                let line = format!(
                    "machine {} login {} password {}\n",
                    section_entry(s, "machine")?,
                    section_entry(s, "login")?,
                    section_entry(s, "password")?
                );
                if let Some((other, _)) =
                    by_machine.insert(machine, (part.credential.as_str(), line))
                    && other != part.credential
                {
                    anyhow::bail!(
                        "{other} and {} {}",
                        part.credential,
                        netrc_machine_clash(machine)
                    );
                }
            }
        }
        if by_machine.is_empty() {
            return Ok(Merged::default());
        }
        // In machine order: the file is a function of the declarations, whatever
        // order the credentials came in.
        let doc: String = by_machine.values().map(|(_, line)| line.as_str()).collect();
        Ok(Merged {
            files: BTreeMap::from([(NETRC_MERGED_NAME.to_string(), doc.into_bytes())]),
            env: BTreeMap::from([(
                NETRC_ENV.to_string(),
                path_string(&req.dir.join(NETRC_MERGED_NAME)),
            )]),
        })
    }
}

// ---------------------------------------------------------------------------
// Declaration clashes
// ---------------------------------------------------------------------------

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

/// The netrc and AWS clashes between one consumer's credentials, refused on
/// the declarations: `creds` is each credential with every presentation it
/// could use (each source's override and its own), since which one wins is
/// not known until acquisition.
///
/// - one netrc machine in two credentials (compared lowercased);
/// - a hand-written `NETRC` beside another credential's netrc, which would
///   shadow the merged file;
/// - one AWS profile in two credentials (an identity in the environment
///   claims `[default]`);
/// - an AWS identity in the environment beside another AWS credential, which
///   an SDK reads before any profile.
pub fn check_presentation_clashes(
    consumer: &str,
    creds: &[(String, Vec<&super::present::Presentation>)],
) -> anyhow::Result<()> {
    use std::collections::BTreeSet;

    // netrc presentations merge into one file `NETRC` names, so they share
    // the variable; a machine is what two of them may not share.
    let mut machines: BTreeMap<String, &str> = BTreeMap::new();
    for (addr, presentations) in creds {
        let claimed: BTreeSet<String> = presentations
            .iter()
            .filter_map(|p| p.netrc.as_ref())
            .flat_map(|n| n.machine_keys())
            .collect();
        for m in claimed {
            if let Some(other) = machines.get(&m)
                && *other != addr.as_str()
            {
                anyhow::bail!(
                    "{consumer} declares both {other} and {addr}, and {}",
                    netrc_machine_clash(&m)
                );
            }
            machines.insert(m, addr);
        }
    }
    for (a, own) in creds {
        if !own.iter().any(|p| p.env.contains_key(NETRC_ENV)) {
            continue;
        }
        let merged = creds
            .iter()
            .find(|(o, ps)| o != a && ps.iter().any(|p| p.netrc.is_some()));
        if let Some((b, _)) = merged {
            anyhow::bail!(
                "{consumer} declares both {a} and {b}, and {a} presents `{NETRC_ENV}` itself, \
                 which would shadow the netrc heph merges for {b}. Present {a} with \
                 `heph.auth.netrc([...])` too, so the two merge"
            );
        }
    }

    // The AWS profiles each credential could claim, by the same rule: every
    // presentation, so a clash that only one environment's source would hit
    // is refused in all of them. One credential claiming a profile through
    // two sources (its CI web identity and its laptop callback) is the point.
    let mut profiles: BTreeMap<&str, &str> = BTreeMap::new();
    for (addr, presentations) in creds {
        let claimed: BTreeSet<&str> = presentations
            .iter()
            .flat_map(|p| p.aws_profiles())
            .collect();
        for name in claimed {
            if let Some(other) = profiles.insert(name, addr)
                && other != addr.as_str()
            {
                anyhow::bail!(
                    "{consumer} declares both {other} and {addr}, and {}",
                    aws_profile_clash(name)
                );
            }
        }
    }

    // An identity in the environment beside any other AWS credential. SDKs
    // read `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` before any
    // profile, so `aws --profile ecr` would assume the variables' role
    // instead of `ecr`'s, with nothing to say so.
    for (a, own) in creds {
        let Some(var) = own.iter().find_map(|p| p.aws_identity_env()) else {
            continue;
        };
        let other = creds
            .iter()
            .find(|(o, ps)| o != a && ps.iter().any(|p| !p.aws_profiles().is_empty()));
        if let Some((b, _)) = other {
            anyhow::bail!(
                "{consumer} declares both {a} and {b}, and {a} presents `{var}`, which an AWS SDK \
                 reads before any profile: a tool selecting {b}'s profile would still use {a}'s \
                 identity. Present both as named profiles — `profile = …` on each"
            );
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// auth.git
// ---------------------------------------------------------------------------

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
            accepts: vec![
                accepts("password", GIT_PASSWORD, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            ..PresenterDecl::default()
        }
    }

    /// Through the environment rather than a gitconfig: it avoids generating a
    /// file, avoids any chance of touching the developer's real one, and the
    /// settings vanish with the process.
    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: GitConfig = config("auth.git", &req.config)?;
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
    /// it passes — which is what makes this dialect survive an expiry
    /// mid-fetch.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        if is_write(req) {
            return Ok(Vec::new());
        }
        let asked = parse_git_request(&req.stdin)?;
        if let Some(cfg) = &req.config {
            let cfg: GitConfig = config("auth.git", cfg)?;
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
mod tests;
