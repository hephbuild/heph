//! The auth plugin's builtin presenters: one [`CredentialPresenter`] per wire
//! format heph renders material into.
//!
//! Each is pure (D25): `present` returns what to write and the host writes it,
//! after checking every name against the presenter's `declaration` (D20).
//! `respond` answers a helper request with the bytes the calling tool reads,
//! which are third-party grammars heph must produce byte-exactly — each one
//! has a pinned conformance test below.
//!
//! The template renderer lives here too: the template presenter, the netrc
//! presenter's tokens and the aws presenter's `role` all render through it.

use super::present::{
    AWS_DEFAULT_PROFILE, AWS_WEB_IDENTITY_TOKEN_FILE, Dialect, NETRC_ENV, NETRC_FILE, NETRC_KIND,
    NetrcTokenProblem, validate_aws_profile_name,
};
use anyhow::Context as _;
use hcore::template::Ref;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::{
    AcceptedField, ConfigSection, CredentialPresenter, EnvName, HelperCall, Material, MergeRequest,
    Merged, PresentRequest, PresenterDecl, Rendered, RespondRequest, UnknownPresentRef,
    UnmatchedRequest,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The plugin the builtin presenters belong to: each is `auth.<local>`.
pub const AUTH_PLUGIN: &str = "auth";

/// The executable name Docker resolves `credHelpers: {…: "heph"}` to; the host
/// writes it as a shim that execs the helper argv.
pub const DOCKER_SHIM: &str = "docker-credential-heph";

/// The docker presenter's config file, under its `docker` subdirectory.
const DOCKER_CONFIG_FILE: &str = "config.json";
/// The subdirectory `DOCKER_CONFIG` names.
const DOCKER_SUBDIR: &str = "docker";
/// The gcp presenter's external-account document.
const GCP_ADC_FILE: &str = "gcp-adc.json";

/// The file name of a consumer's generated AWS config, directly under its
/// credential directory. A credential's own directory is its sanitized address,
/// which always starts with `__` (`//` sanitized), so the two cannot collide.
pub const AWS_CONFIG_NAME: &str = "aws-config";
/// The empty shared-credentials file beside [`AWS_CONFIG_NAME`], by the same
/// rule.
pub const AWS_CREDENTIALS_NAME: &str = "aws-credentials";
/// The file name of a consumer's merged netrc, by [`AWS_CONFIG_NAME`]'s rule.
pub const NETRC_MERGED_NAME: &str = "netrc";

/// `AWS_PROFILE` on a target none of whose credentials is `[default]`.
///
/// A name no section can have (`validate_aws_profile_name` refuses `:`), so a
/// tool that names no profile fails with "profile (heph:no-default) could not
/// be found" instead of falling through the SDK's chain to an identity
/// nothing declared.
pub const AWS_NO_DEFAULT_PROFILE: &str = "heph:no-default";

/// The AWS config keys the aws presenter's sections may carry.
const AWS_KEYS: &[&str] = &[
    "credential_process",
    "role_arn",
    "web_identity_token_file",
    "role_session_name",
];

/// The netrc presenter's section keys: one machine's entry.
const NETRC_KEYS: &[&str] = &["machine", "login", "password"];

// The material spellings each dialect accepts, first present wins. Vendors
// disagree about spelling for the same value — `AccessKeyId` from the AWS CLI,
// `access_key_id` from a `fields` map an author wrote — and a presentation
// should not have to normalize by hand. Declared from the same lists `respond`
// reads, so the declaration and the behaviour cannot drift.
const AWS_ACCESS_KEY_ID: &[&str] = &["access_key_id", "AccessKeyId"];
const AWS_SECRET_ACCESS_KEY: &[&str] = &["secret_access_key", "SecretAccessKey"];
const AWS_SESSION_TOKEN: &[&str] = &["session_token", "SessionToken"];
const GCP_TOKEN: &[&str] = &["id_token", "token", "value"];
const DOCKER_SECRET: &[&str] = &["token", "password", "secret", "value"];
const GIT_PASSWORD: &[&str] = &["token", "password", "value"];
const USERNAME: &[&str] = &["username", "user"];
const KUBERNETES_TOKEN: &[&str] = &["token", "id_token", "value"];

/// Every builtin presenter of the auth plugin, for the engine to register.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![
        Arc::new(Template),
        Arc::new(Netrc),
        Arc::new(Aws),
        Arc::new(Gcp),
        Arc::new(Docker),
        Arc::new(Git),
        Arc::new(Kubernetes),
    ]
}

/// The builtin presenter with this local name (a helper dialect's name is its
/// presenter's), or `None`.
pub fn presenter(local: &str) -> Option<Arc<dyn CredentialPresenter>> {
    presenters().into_iter().find(|p| p.name() == local)
}

/// The component a helper dialect is presented by: `auth.<dialect>` (D7's
/// legacy-name mapping, before the vendor presenters move to their plugins).
pub fn dialect_component(d: Dialect) -> &'static str {
    match d {
        Dialect::Aws => "auth.aws",
        Dialect::Gcp => "auth.gcp",
        Dialect::Docker => "auth.docker",
        Dialect::Git => "auth.git",
        Dialect::Kubernetes => "auth.kubernetes",
    }
}

// ---------------------------------------------------------------------------
// Templates
// ---------------------------------------------------------------------------

/// Everything a presentation template resolves against except the files, which
/// are still being rendered while the templates naming them render — so they
/// stay a separate argument rather than a borrow frozen into this.
#[derive(Debug, Clone, Copy)]
pub struct RenderCtx<'a> {
    pub material: &'a Material,
    /// The callback argv, when the presentation has a helper: what
    /// `${helper:command}` and `${helper:args}` render.
    pub helper: Option<&'a HelperCall>,
    /// Deferred values the host resolved, by full address.
    pub deferred: &'a BTreeMap<String, String>,
    /// The *declaring* package, which is what a relative `${read::v}` is
    /// normalized against.
    pub pkg: &'a PkgBuf,
}

/// Substitute a presentation template.
///
/// Single-pass by construction (see [`hcore::template`]): material containing
/// `${` is never re-interpreted. A reference to something the presentation
/// does not hold fails with [`UnknownPresentRef`].
pub fn render(
    tmpl: &str,
    ctx: &RenderCtx<'_>,
    files: &BTreeMap<String, PathBuf>,
) -> anyhow::Result<String> {
    let material = ctx.material;
    let unknown = |what: String| anyhow::Error::new(UnknownPresentRef(what));
    let field = |name: &str| {
        material.fields.get(name).ok_or_else(|| {
            unknown(format!(
                "no material field `{name}` — this source yields {}",
                render_names(material.fields.keys())
            ))
        })
    };
    hcore::template::render(tmpl, |r: &Ref<'_>| match r.kind {
        None => field(r.arg).cloned(),
        // A material field written as one netrc token. A netrc line is
        // whitespace-separated, so a value that is empty, holds whitespace or
        // opens with a quote changes what the line means to whichever reader
        // parses it — and that reader's error quotes its own copy of the file.
        // Refused here instead, naming the field and never the value.
        Some(NETRC_KIND) => {
            let value = field(r.arg)?;
            if let Some(problem) = NetrcTokenProblem::of(value) {
                anyhow::bail!(
                    "material field `{}` {problem}, so it cannot be written as a netrc token",
                    r.arg
                );
            }
            Ok(value.clone())
        }
        Some("file") => files
            .get(r.arg)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| {
                unknown(format!(
                    "no presented file `{}` — this credential presents {}",
                    r.arg,
                    render_names(files.keys())
                ))
            }),
        Some("helper") => {
            let helper = ctx.helper.ok_or_else(|| {
                unknown(format!(
                    "`${{helper:{}}}` needs a `helper` dialect on this presentation",
                    r.arg
                ))
            })?;
            match r.arg {
                "command" => Ok(helper.command.to_string_lossy().into_owned()),
                "args" => {
                    Ok(serde_json::to_string(&helper.args).unwrap_or_else(|_e| "[]".to_string()))
                }
                other => Err(unknown(format!("unknown `${{helper:{other}}}`"))),
            }
        }
        // A deferred value: an ARN, an audience — config whose owner is somewhere
        // else. Resolved by the host before this runs, so the lookup cannot fail
        // for a reference the walk found.
        //
        // The address is normalized against the *declaring* package, the same way
        // the walk normalized it when it keyed the map. Matching on the text
        // instead would resolve `${read::v}` in package `zzz` to whichever key
        // happened to end with `:v` — `//aaa:v`, in sort order — and hand the
        // author a different producer's bytes with no diagnostic.
        Some(hcore::template::READ_KIND) => {
            let want = hmodel::htaddr::parse_addr_with_base(r.arg, ctx.pkg)?;
            ctx.deferred.get(&want.format()).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "the host did not resolve `{}` — a deferred value is read before the \
                     presentation is rendered, so this is a bug in heph rather than in the \
                     target's definition",
                    r.raw
                )
            })
        }
        Some(other) => Err(unknown(format!("unknown template kind `{other}`"))),
    })
}

/// A list of names for a message: `a, b`, or `nothing`.
pub fn render_names<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let v: Vec<&str> = names.map(String::as_str).collect();
    if v.is_empty() {
        "nothing".to_string()
    } else {
        v.join(", ")
    }
}

/// Render an argv the way a config file that is parsed by a shell expects it.
pub fn shell_join(program: &Path, args: &[String]) -> String {
    std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
            {
                a
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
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
// Shared plumbing
// ---------------------------------------------------------------------------

/// A presenter's slice of the declaration, decoded.
fn config<T: serde::de::DeserializeOwned>(
    component: &str,
    v: &serde_json::Value,
) -> anyhow::Result<T> {
    T::deserialize(v)
        .with_context(|| format!("decode the configuration of presenter `{component}`"))
}

/// The helper fields a dialect reads; see `present::Helper`. Unknown keys
/// (its `dialect`, the other dialects' fields) are ignored.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(default)]
struct HelperConfig {
    registries: Vec<String>,
    hosts: Vec<String>,
    audience: Option<String>,
    impersonate: Option<String>,
    profile: Option<String>,
    default: bool,
    role: Option<String>,
    session_name: Option<String>,
}

impl HelperConfig {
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

fn helper_call<'a>(req: &'a PresentRequest, dialect: &str) -> anyhow::Result<&'a HelperCall> {
    req.helper.as_ref().ok_or_else(|| {
        anyhow::anyhow!(
            "credential {}: the `{dialect}` helper has no callback argv — the host passes one for \
             every helper presentation",
            req.credential
        )
    })
}

fn accepts(name: &str, spellings: &[&str], required: bool) -> AcceptedField {
    AcceptedField {
        name: name.to_string(),
        spellings: spellings.iter().map(|s| (*s).to_string()).collect(),
        required,
    }
}

/// The material fields some templates read, for a presenter's `requires`
/// (I14): every `${field}` and `${netrc:field}`, by its exact name, since a
/// template is case-sensitive. Each is required under that one spelling.
fn template_requires<'a>(
    templates: impl IntoIterator<Item = &'a str>,
) -> anyhow::Result<Vec<AcceptedField>> {
    let mut names = std::collections::BTreeSet::new();
    for tmpl in templates {
        hcore::template::render(tmpl, |r: &Ref<'_>| {
            if matches!(r.kind, None | Some(NETRC_KIND)) {
                names.insert(r.arg.to_string());
            }
            Ok(String::new())
        })?;
    }
    Ok(names
        .into_iter()
        .map(|n| AcceptedField {
            spellings: vec![n.clone()],
            name: n,
            required: true,
        })
        .collect())
}

fn exact(names: &[&str]) -> Vec<EnvName> {
    names
        .iter()
        .map(|n| EnvName::Exact((*n).to_string()))
        .collect()
}

fn strings(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_string()).collect()
}

fn path_string(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// `store` and `erase` are the write half of the Docker and git protocols.
/// heph's credential store is not a place a tool may write to — the material
/// comes from a declared chain, and accepting a write would let a tool
/// silently substitute an identity — so they succeed and do nothing, which is
/// what the protocols specify for a read-only helper.
fn is_write(req: &RespondRequest) -> bool {
    matches!(req.operation.as_deref(), Some("store" | "erase"))
}

fn require<'a>(m: &'a Material, names: &[&str], what: &str) -> anyhow::Result<&'a str> {
    m.field(names).ok_or_else(|| {
        anyhow::anyhow!(
            "this credential has no {what} — the {} dialect needs a field named one of {}; this \
             source yields {}",
            what,
            names.join(", "),
            if m.fields.is_empty() {
                "nothing".to_string()
            } else {
                m.fields.keys().cloned().collect::<Vec<_>>().join(", ")
            }
        )
    })
}

fn rfc3339(secs: u64) -> Option<String> {
    let secs = i64::try_from(secs).ok()?;
    chrono::DateTime::from_timestamp(secs, 0).map(|d| d.to_rfc3339())
}

fn json_line(doc: &serde_json::Value) -> Vec<u8> {
    format!("{doc}\n").into_bytes()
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
// auth.aws
// ---------------------------------------------------------------------------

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
        let cfg: HelperConfig = self::config("auth.aws", config)?;
        match &cfg.role {
            Some(role) => template_requires([role.as_str()]),
            None => Ok(self.declaration().accepts),
        }
    }

    /// A section, not a file: the consumer's other AWS credentials go in the
    /// same document, which [`merge`](Self::merge) writes.
    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: HelperConfig = config("auth.aws", &req.config)?;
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
                validate_aws_profile_name(name)?;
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

// ---------------------------------------------------------------------------
// auth.gcp
// ---------------------------------------------------------------------------

/// GCP executable-sourced external-account credentials.
#[derive(Debug)]
pub struct Gcp;

impl CredentialPresenter for Gcp {
    fn name(&self) -> &str {
        "gcp"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&[
                "GOOGLE_APPLICATION_CREDENTIALS",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
                "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES",
            ]),
            files: strings(&[GCP_ADC_FILE]),
            accepts: vec![accepts("token", GCP_TOKEN, true)],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: HelperConfig = config("auth.gcp", &req.config)?;
        let call = helper_call(req, "gcp")?;
        let mut doc = serde_json::json!({
            "type": "external_account",
            "audience": cfg.audience.unwrap_or_default(),
            "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
            "token_url": "https://sts.googleapis.com/v1/token",
            "credential_source": {
                "executable": {
                    "command": shell_join(&call.command, &call.args),
                    "timeout_millis": 30_000,
                }
            },
        });
        if let Some(sa) = &cfg.impersonate
            && let Some(obj) = doc.as_object_mut()
        {
            obj.insert(
                "service_account_impersonation_url".to_string(),
                serde_json::Value::String(format!(
                    "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{sa}:generateAccessToken"
                )),
            );
        }
        let p = path_string(&req.dir.join(GCP_ADC_FILE));
        Ok(Rendered {
            files: BTreeMap::from([(GCP_ADC_FILE.to_string(), doc.to_string().into_bytes())]),
            env: BTreeMap::from([
                ("GOOGLE_APPLICATION_CREDENTIALS".to_string(), p.clone()),
                ("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE".to_string(), p),
                // No Google SDK will run an executable credential source
                // unless this is set, and forgetting it by hand produces an
                // error from inside the SDK rather than from heph.
                (
                    "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES".to_string(),
                    "1".to_string(),
                ),
            ]),
            ..Rendered::default()
        })
    }

    /// `success` is a field rather than an exit status, and `expiration_time`
    /// is a Unix timestamp. A subject token is a JWT, which is what an OIDC
    /// source yields.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let m = &req.material;
        let token = require(m, GCP_TOKEN, "token")?;
        let mut doc = serde_json::json!({
            "version": 1,
            "success": true,
            "token_type": "urn:ietf:params:oauth:token-type:jwt",
            "id_token": token,
        });
        if let Some(at) = m.expires_at
            && let Some(o) = doc.as_object_mut()
        {
            o.insert("expiration_time".to_string(), serde_json::json!(at));
        }
        Ok(json_line(&doc))
    }
}

// ---------------------------------------------------------------------------
// auth.docker
// ---------------------------------------------------------------------------

/// The Docker credential-helper protocol, via a `docker-credential-heph` shim
/// and a generated `DOCKER_CONFIG` directory.
#[derive(Debug)]
pub struct Docker;

/// A registry as compared: trimmed, one `https://` or `http://` scheme and one
/// trailing `/` stripped, nothing else (T-P). The port is part of it; no IDNA
/// mapping.
fn registry_key(s: &str) -> &str {
    let s = s.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    s.strip_suffix('/').unwrap_or(s)
}

impl CredentialPresenter for Docker {
    fn name(&self) -> &str {
        "docker"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: exact(&["DOCKER_CONFIG"]),
            files: strings(&[DOCKER_CONFIG_FILE]),
            subdir: Some(DOCKER_SUBDIR.to_string()),
            shims: strings(&[DOCKER_SHIM]),
            accepts: vec![
                accepts("secret", DOCKER_SECRET, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            ..PresenterDecl::default()
        }
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: HelperConfig = config("auth.docker", &req.config)?;
        let cred_helpers: serde_json::Map<String, serde_json::Value> = cfg
            .registries
            .iter()
            .map(|r| (r.clone(), serde_json::Value::String("heph".to_string())))
            .collect();
        let doc = serde_json::json!({ "credHelpers": cred_helpers });
        Ok(Rendered {
            files: BTreeMap::from([(DOCKER_CONFIG_FILE.to_string(), doc.to_string().into_bytes())]),
            env: BTreeMap::from([(
                "DOCKER_CONFIG".to_string(),
                path_string(&req.dir.join(DOCKER_SUBDIR)),
            )]),
            // Docker resolves a helper by executable name, so the shim has to
            // exist under that exact name somewhere on PATH.
            shims: vec![DOCKER_SHIM.to_string()],
            ..Rendered::default()
        })
    }

    /// The bare registry URL arrives on stdin; the answer is three keys.
    /// `Username` is the literal `<token>` when the secret is an identity token
    /// rather than a password — that convention is what makes a registry accept
    /// a bearer token through a protocol that only speaks username/password.
    ///
    /// The protocol carries no expiry field, so the tool re-asks only on its
    /// next registry interaction.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        if is_write(req) {
            return Ok(Vec::new());
        }
        let server = req.stdin.trim();
        if let Some(cfg) = &req.config {
            let cfg: HelperConfig = config("auth.docker", cfg)?;
            let asked = registry_key(server);
            let hit = !asked.is_empty()
                && cfg
                    .registries
                    .iter()
                    .any(|r| registry_key(r).eq_ignore_ascii_case(asked));
            if !hit {
                return Err(UnmatchedRequest {
                    asked: server.to_string(),
                    declared: cfg.registries,
                }
                .into());
            }
        }
        let m = &req.material;
        let secret = require(m, DOCKER_SECRET, "token")?;
        let username = m.field(USERNAME).unwrap_or("<token>");
        let doc = serde_json::json!({
            "ServerURL": server,
            "Username": username,
            "Secret": secret,
        });
        Ok(json_line(&doc))
    }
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
        let cfg: HelperConfig = config("auth.git", &req.config)?;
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
            let cfg: HelperConfig = config("auth.git", cfg)?;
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

// ---------------------------------------------------------------------------
// auth.kubernetes
// ---------------------------------------------------------------------------

/// The client-go `ExecCredential` object. Unlike the others it renders no
/// document: a kubeconfig is not purely a credential format — it also carries
/// the cluster, which is the author's — so the author templates it and places
/// the callback with `${helper:command}` / `${helper:args}`.
#[derive(Debug)]
pub struct Kubernetes;

impl CredentialPresenter for Kubernetes {
    fn name(&self) -> &str {
        "kubernetes"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: vec![accepts("token", KUBERNETES_TOKEN, true)],
            responds: true,
            ..PresenterDecl::default()
        }
    }

    fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    /// Pure format: heph knows nothing about Kubernetes beyond this shape and
    /// the kubeconfig stanza that names it. kubectl caches the token until
    /// `expirationTimestamp` and then calls again.
    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let m = &req.material;
        let token = require(m, KUBERNETES_TOKEN, "token")?;
        let mut status = serde_json::json!({ "token": token });
        if let Some(at) = m.expires_at.and_then(rfc3339)
            && let Some(o) = status.as_object_mut()
        {
            o.insert(
                "expirationTimestamp".to_string(),
                serde_json::Value::String(at),
            );
        }
        let doc = serde_json::json!({
            "apiVersion": "client.authentication.k8s.io/v1beta1",
            "kind": "ExecCredential",
            "status": status,
        });
        Ok(json_line(&doc))
    }
}

#[cfg(test)]
mod tests;
