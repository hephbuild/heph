//! The auth plugin's builtin presenters: template and netrc, the generic
//! formats.
//!
//! Each is pure (D25): `present` returns what to write and the host writes it,
//! after checking every name against the presenter's `declaration` (D20).
//!
//! The helper wire formats are their plugins' (D7): `aws`, `gcp`,
//! `k8s.kubernetes`, `oci.docker` and `gh.git`. A helper presentation names
//! the component; the template renderer they share is the SDK's
//! (`hplugin::credential::kit`).

use super::present::{NETRC_ENV, NETRC_FILE};
use anyhow::Context as _;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::kit::{
    NetrcTokenProblem, RenderCtx, decode_config as config, exact, path_string, render, shell_join,
    strings, template_requires,
};
use hplugin::credential::source::{FILES_KIND, MaterialKindDecl};
use hplugin::credential::{
    AcceptedField, CheckRequest, Claim, ConfigSection, CredentialPresenter, EnvClaim, HelperCall,
    MergeRequest, Merged, PresentRequest, PresenterDecl, Rendered,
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

/// Every builtin presenter of the auth plugin, for the engine to register.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Template), Arc::new(Netrc)]
}

/// The builtin presenter with this local name, or `None`.
pub fn presenter(local: &str) -> Option<Arc<dyn CredentialPresenter>> {
    presenters().into_iter().find(|p| p.name() == local)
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
            // The generic kinds: what a template, a netrc or a git helper
            // reads. A vendor's kind is its plugin's.
            kinds: vec![
                MaterialKindDecl::new("bearer", &["token"], &[]),
                MaterialKindDecl::new("id_token", &["id_token"], &[]),
                MaterialKindDecl::new("basic", &["username", "password"], &[]),
                MaterialKindDecl::new(FILES_KIND, &[], &[]),
            ],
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
            owned_names: strings(&[NETRC_FILE]),
            // A hand-written `NETRC` would shadow the merged file.
            env_claim: Some(EnvClaim {
                names: strings(&[NETRC_ENV]),
                claim: None,
                why: format!(
                    "it would shadow the netrc heph merges from every netrc credential of the \
                     target. Present it with `heph.auth.netrc([...])` too, so the two merge, \
                     instead of setting `{NETRC_ENV}`"
                ),
            }),
            ..PresenterDecl::default()
        }
    }

    /// Each machine, lowercased (a host name is case-insensitive): two
    /// credentials of one consumer may not present one.
    fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: NetrcConfig = config("auth.netrc", &req.config)?;
        Ok(cfg
            .machines
            .iter()
            .map(|m| {
                let key = m.to_ascii_lowercase();
                Claim {
                    clash: netrc_machine_clash(&key),
                    label: key.clone(),
                    key,
                }
            })
            .collect())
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

#[cfg(test)]
mod tests;
