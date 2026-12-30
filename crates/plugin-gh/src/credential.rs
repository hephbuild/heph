//! The gh plugin's credentials: its presenter and its `heph.gh.*` functions.
//!
//! The presenter speaks the git credential-helper protocol, `gh.git`. A
//! credential presents it with `helper = {"presenter": "gh.git", "hosts":
//! [...]}` (or `heph.gh.git(...)` / `heph.gh.present(...)`); a workspace
//! that does not configure the `gh` plugin is refused at parse, naming the
//! component.
//!
//! The functions are GitHub's sources and presentations, as pure functions.
//! All but one expand to the builtin `auth` plugin's sources (D3, D21), whose
//! token comes from a user-declared
//! tool (`cli_token`), the job's environment (`job_token`), or one HTTP
//! request to the Actions OIDC endpoint (`actions_id_token`, I11, I16).
//! `app_token` declares this plugin's own source, `gh.app_token`
//! ([`crate::app_token`]): signing a JWT is beyond every generic source.
//! The plugin registers GitHub Actions as a CI detector and as an
//! identity-token provider (G8), so `when = "ci:gh.actions"` and
//! `heph.auth.oidc("gh.actions", …)` (which calls `actions_id_token`)
//! work with this plugin configured, and nowhere else.
//!
//! Each returns the same dict the matching `heph.auth.*` constructor returns
//! for the same declaration, so it keys exactly like a hand-written source.
//! They are built with the SDK's vendor kit (`hplugin::credential::declare`),
//! as the aws, gcp and k8s plugins' are.

use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{
    self, ExecSource, common_params, exec_source_ty, opt_string, presentation_ty,
    presentation_ty_with, pure_fn,
};
use hplugin::credential::kit::{
    accepts, decode_config, helper_call, helper_fields, is_write, no_deferred, require, shell_join,
    strings,
};
use hplugin::credential::{
    CheckRequest, CiDetector, Claim, ConfigSection, CredentialPresenter, EnvName, HelperField,
    HelperFieldType, IdTokenProvider, MergeRequest, Merged, PluginCredentialDecl, PresentRequest,
    PresenterDecl, Rendered, RespondRequest, UnmatchedRequest, helper_dict_ty,
};
use hplugin::function::{FnArgs, PluginFnDef};
use percent_encoding::utf8_percent_encode;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;

/// Every presenter the gh plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Git)]
}

/// Every credential source the gh plugin provides (`gh.app_token`).
pub fn sources() -> Vec<Arc<dyn hplugin::credential::source::CredentialSource>> {
    vec![Arc::new(crate::app_token::AppTokenSource)]
}

/// What the gh plugin declares as a whole (G8): GitHub Actions sets
/// `GITHUB_ACTIONS=true` in every job, so `when = "ci:gh.actions"` (the
/// detector [`ACTIONS_NAME`], named as every component is) detects it, and `heph.auth.oidc("gh.actions")` (the plugin's provider
/// [`ACTIONS_PROVIDER`], named as every component is) is `actions_id_token`.
pub fn credential_decl() -> PluginCredentialDecl {
    PluginCredentialDecl {
        ci_detectors: vec![CiDetector::new(ACTIONS_NAME, ACTIONS_ENV).value("true")],
        id_token_providers: vec![IdTokenProvider::new(ACTIONS_PROVIDER, ACTIONS_ID_TOKEN_FN)],
    }
}

/// The local name of the gh plugin's identity-token provider:
/// `heph.auth.oidc("gh.actions")`.
pub const ACTIONS_PROVIDER: &str = "actions";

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

/// [`GitConfig`]'s fields, as the declaration types them for a BUILD file,
/// and as the functions presenting through `gh.git` name them.
fn git_helper_fields() -> Vec<HelperField> {
    helper_fields(&[("hosts", HelperFieldType::Strings)])
}

/// What a function presenting through `gh.git` returns.
fn git_presentation_ty() -> ParamType {
    presentation_ty_with(helper_dict_ty(COMPONENT, &git_helper_fields()))
}

/// The git credential-helper protocol, injected through `GIT_CONFIG_*` so no
/// gitconfig is written and the developer's own is never touched. The set is
/// merged across one consumer's `gh.git` credentials, since git reads one
/// `GIT_CONFIG_COUNT`.
#[derive(Debug)]
pub struct Git;

/// A section's entries: the host as listed, and the helper value it names.
const HOST_ENTRY: &str = "host";
const HELPER_ENTRY: &str = "helper";

/// What two credentials of one consumer are compared by: the host, lowercased,
/// since a host name is case-insensitive (and `respond` matches it so).
fn host_claim(host: &str) -> String {
    host.to_ascii_lowercase()
}

/// The sentence for one host presented by two credentials, read after
/// "… declares both A and B, and".
fn host_clash(host: &str) -> String {
    format!(
        "both present the git host `{host}` — git asks one helper per host, so drop `{host}` \
         from one of them"
    )
}

fn section_entry<'a>(s: &'a ConfigSection, key: &str) -> anyhow::Result<&'a str> {
    s.entries
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("a git config section has no `{key}`"))
}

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

#[async_trait::async_trait]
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
            config_keys: strings(&[HOST_ENTRY, HELPER_ENTRY]),
            accepts: vec![
                accepts("password", GIT_PASSWORD, true),
                accepts("username", USERNAME, false),
            ],
            responds: true,
            reads_request: true,
            helper_fields: git_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    /// A helper with no host matches no fetch; no field renders a template.
    /// Each host is claimed: two credentials of one consumer presenting one
    /// host are refused, naming both, since git asks one helper per host.
    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        let cfg: GitConfig = decode_config(COMPONENT, &req.config)?;
        no_deferred(COMPONENT, &req.config, &[])?;
        if cfg.hosts.is_empty() {
            anyhow::bail!(
                "the git credential helper needs at least one entry in `hosts` — a credential \
                 config with no host matches no fetch"
            );
        }
        Ok(cfg
            .hosts
            .iter()
            .map(|h| {
                let key = host_claim(h);
                Claim {
                    clash: host_clash(&key),
                    label: key.clone(),
                    key,
                }
            })
            .collect())
    }

    /// One section per host, naming this credential's helper; the
    /// `GIT_CONFIG_*` set itself is the merge's.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let cfg: GitConfig = decode_config(COMPONENT, &req.config)?;
        let call = helper_call(req, "git")?;
        let helper_value = format!("!{}", shell_join(&call.command, &call.args));
        let sections = cfg
            .hosts
            .iter()
            .map(|h| ConfigSection {
                claims: vec![host_claim(h)],
                entries: vec![
                    (HOST_ENTRY.to_string(), h.clone()),
                    (HELPER_ENTRY.to_string(), helper_value.clone()),
                ],
            })
            .collect();
        Ok(Rendered {
            sections,
            ..Rendered::default()
        })
    }

    /// One indexed `GIT_CONFIG_*` set per consumer, because git reads one
    /// `GIT_CONFIG_COUNT`: every `gh.git` credential's hosts, in host order,
    /// each pointing at its own credential's helper. Through the environment
    /// rather than a gitconfig: it avoids generating a file, avoids any chance
    /// of touching the developer's real one, and the settings vanish with the
    /// process.
    ///
    /// A host two credentials present is refused, naming both: git asks one
    /// helper per host, so one identity would silently lose.
    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let mut by_host: BTreeMap<&str, (&str, &str, &str)> = BTreeMap::new();
        for part in &req.parts {
            for s in &part.sections {
                let Some(claim) = s.claims.first() else {
                    anyhow::bail!("a git config section of {} claims no host", part.credential);
                };
                let entry = (
                    part.credential.as_str(),
                    section_entry(s, HOST_ENTRY)?,
                    section_entry(s, HELPER_ENTRY)?,
                );
                match by_host.get(claim.as_str()) {
                    Some((other, ..)) if *other != part.credential => {
                        anyhow::bail!("{other} and {} {}", part.credential, host_clash(claim))
                    }
                    // One credential listing a host twice: the first spelling.
                    Some(_) => {}
                    None => {
                        by_host.insert(claim, entry);
                    }
                }
            }
        }
        if by_host.is_empty() {
            return Ok(Merged::default());
        }
        let mut env = BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), by_host.len().to_string())]);
        for (i, (_, host, helper)) in by_host.values().enumerate() {
            env.insert(
                format!("GIT_CONFIG_KEY_{i}"),
                format!("credential.https://{host}.helper"),
            );
            env.insert(format!("GIT_CONFIG_VALUE_{i}"), (*helper).to_string());
        }
        Ok(Merged {
            env,
            ..Merged::default()
        })
    }

    /// `key=value` lines terminated by a blank line, in both directions.
    /// `password_expiry_utc` is a Unix timestamp git honours by re-asking once
    /// it passes — which is what makes this presenter survive an expiry
    /// mid-fetch.
    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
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
        let username = m.field(USERNAME).unwrap_or(TOKEN_LOGIN);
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

/// The variable GitHub Actions sets in every job, and what each function's
/// default `when` names.
pub const ACTIONS_ENV: &str = "GITHUB_ACTIONS";

/// GitHub Actions' local name as a CI detector, G8: named as every plugin
/// component is, so `when = "ci:gh.actions"`. Its identity-token provider,
/// [`ACTIONS_PROVIDER`], has the same local name.
pub const ACTIONS_NAME: &str = "actions";

/// The function minting the Actions identity token.
pub const ACTIONS_ID_TOKEN_FN: &str = "actions_id_token";

/// The job's token variable.
pub const JOB_TOKEN_ENV: &str = "GITHUB_TOKEN";

/// The Actions OIDC endpoint's URL and its bearer, set when the job has
/// `permissions: { id-token: write }`.
pub const ID_TOKEN_URL_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
pub const ID_TOKEN_BEARER_ENV: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";

/// The hint an `actions_id_token` source shows when it does not apply.
pub const ID_TOKEN_HINT: &str = "add `permissions: { id-token: write }` to the job";

fn s(v: impl Into<String>) -> Value {
    Value::String(v.into())
}

/// The fields `job_token`'s `env` and `actions_id_token`'s `http` sources
/// hold: a subset of the auth plugin's source shape. `cli_token`'s is the
/// kit's [`exec_source_ty`].
fn source_ty() -> ParamType {
    ParamType::strukt(vec![
        ("kind", ParamType::one_of(["env", "http"])),
        ("when", ParamType::String),
        ("credentials", declare::strs()),
        ("present", presentation_ty()),
        ("hint", ParamType::String),
        ("names", declare::strs()),
        ("yields", ParamType::one_of(["bearer", "id_token"])),
        ("url", ParamType::String),
        ("headers", ParamType::map(ParamType::String)),
        ("fields", ParamType::map(ParamType::String)),
        (
            "expires",
            ParamType::strukt(vec![("jwt_exp", ParamType::String)]),
        ),
    ])
}

/// The common fields set on a call, onto `out` (as [`ExecSource::common`]
/// copies them); `when` defaults to `env:GITHUB_ACTIONS`, and `hint` to
/// `hint`.
fn apply_actions_common(out: &mut HashMap<String, Value>, args: &FnArgs, hint: Option<&str>) {
    for key in declare::COMMON_KEYS {
        if let Some(v) = args.named.get(key)
            && !matches!(v, Value::Null())
        {
            out.insert(key.to_string(), v.clone());
        }
    }
    out.entry("when".to_string())
        .or_insert_with(|| s(format!("env:{ACTIONS_ENV}")));
    if let Some(h) = hint {
        out.entry("hint".to_string()).or_insert_with(|| s(h));
    }
}

/// `cli_token`'s default `pass_env`: the variables that choose which login
/// `gh auth token` prints. `GH_CONFIG_DIR` moves the directory gh keeps its
/// logins in, and `GH_HOST` picks the server when `hostname` is not given
/// (with it, the flag wins). The token variables (`GH_TOKEN`,
/// `GH_ENTERPRISE_TOKEN`) hold a secret and are never passed: a token in a
/// variable is read with `heph.auth.env`.
pub const CLI_TOKEN_PASS_ENV: [&str; 2] = ["GH_CONFIG_DIR", "GH_HOST"];

/// `heph.gh.cli_token`: `gh auth token`, run from `tools`.
pub fn cli_token(args: &FnArgs) -> anyhow::Result<Value> {
    const F: &str = "heph.gh.cli_token";
    let tools = declare::req_strings(args, F, "tools")?;
    let bin = opt_string(args, F, "bin")?.unwrap_or_else(|| "gh".to_string());
    let host = opt_string(args, F, "hostname")?;
    let pass_env = declare::opt_pass_env(args, F)?;
    let argv = |verb: &str| {
        [bin.as_str(), "auth", verb]
            .into_iter()
            .chain(host.as_deref().into_iter().flat_map(|h| ["--hostname", h]))
            .map(str::to_string)
            .collect::<Vec<_>>()
    };
    Ok(ExecSource::new(argv("token"))
        .tools(tools)
        .login(argv("login"))
        .pass_env(pass_env)
        .kind("bearer")
        .common(args)
        .build())
}

/// `heph.gh.job_token`: the job's `GITHUB_TOKEN`, inside Actions.
pub fn job_token(args: &FnArgs) -> anyhow::Result<Value> {
    let mut out = HashMap::from([
        ("kind".to_string(), s("env")),
        ("names".to_string(), Value::List(vec![s(JOB_TOKEN_ENV)])),
        ("yields".to_string(), s("bearer")),
    ]);
    apply_actions_common(&mut out, args, None);
    Ok(Value::Map(out))
}

/// The OIDC request's URL template: the endpoint the job was handed, with
/// the audience percent-encoded into its query (GitHub's URL always carries
/// one), as the auth plugin's minting did before it moved here.
pub fn id_token_url(audience: Option<&str>) -> String {
    match audience {
        None => format!("${ID_TOKEN_URL_ENV}"),
        Some(a) => format!(
            "${ID_TOKEN_URL_ENV}&audience={}",
            utf8_percent_encode(a, crate::release::SEGMENT)
        ),
    }
}

/// `heph.gh.actions_id_token`: one `heph.auth.http` request to the Actions
/// OIDC endpoint. It reads `$ACTIONS_ID_TOKEN_REQUEST_*`, so its material is
/// never persisted (D22).
///
/// The response's `value` is a JWT, and its `exp` claim (parsed, not
/// verified) is the material's expiry (R-D11): the one source declared to
/// read one, so an `exec` printing an id_token gains no expiry from it.
pub fn actions_id_token(args: &FnArgs) -> anyhow::Result<Value> {
    let audience = opt_string(args, "heph.gh.actions_id_token", "audience")?;
    let mut out = HashMap::from([
        ("kind".to_string(), s("http")),
        ("url".to_string(), s(id_token_url(audience.as_deref()))),
        (
            "headers".to_string(),
            Value::Map(HashMap::from([(
                "Authorization".to_string(),
                s(format!("Bearer ${ID_TOKEN_BEARER_ENV}")),
            )])),
        ),
        (
            "fields".to_string(),
            Value::Map(HashMap::from([("id_token".to_string(), s("value"))])),
        ),
        (
            "expires".to_string(),
            Value::Map(HashMap::from([("jwt_exp".to_string(), s("value"))])),
        ),
        ("yields".to_string(), s("id_token")),
    ]);
    apply_actions_common(&mut out, args, Some(ID_TOKEN_HINT));
    Ok(Value::Map(out))
}

/// `heph.gh.present`: `GH_TOKEN` plus a git credential helper for `hosts`.
/// It replaced `heph.auth.github`, whose presentation it always was (G7).
pub fn present(args: &FnArgs) -> anyhow::Result<Value> {
    let hosts = match args.named.get("hosts") {
        None | Some(Value::Null()) => vec![s("github.com")],
        Some(Value::String(h)) => vec![s(h.clone())],
        Some(Value::List(hs)) => hs.clone(),
        Some(other) => anyhow::bail!("heph.gh.present: `hosts` must be strings, got {other:?}"),
    };
    Ok(Value::Map(HashMap::from([
        (
            "env".to_string(),
            Value::Map(HashMap::from([("GH_TOKEN".to_string(), s("${token}"))])),
        ),
        (
            "helper".to_string(),
            Value::Map(HashMap::from([
                ("presenter".to_string(), s(COMPONENT)),
                ("hosts".to_string(), Value::List(hosts)),
            ])),
        ),
    ])))
}

/// The credential functions of `plugin` (`gh` as configured), `heph.gh.<name>`.
/// They declare no target.
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    let with_common = |own: Vec<Param>| {
        let mut p = own;
        p.extend(common_params());
        p
    };
    vec![
        pure_fn(
            plugin,
            "cli_token",
            with_common(vec![
                Param::required("tools", declare::strs()),
                Param::optional("bin", ParamType::String, s("gh")),
                Param::optional("hostname", ParamType::String, Value::Null()),
                declare::pass_env_param(&CLI_TOKEN_PASS_ENV),
            ]),
            exec_source_ty(),
            "A source running `gh auth token` from its `tools` (one tool target or a list \
             of them, in order, one providing `gh`; `bin` if it names it otherwise), yielding a bearer `${token}`. The token \
             reports no expiry, so it is never written to disk. `heph auth login` runs \
             `gh auth login`. `hostname` selects a GitHub Enterprise server. `pass_env` \
             names host variables handed to the command, as `heph.auth.exec`'s `pass_env` \
             does: by default `GH_CONFIG_DIR` and `GH_HOST`, the ones that choose which \
             login gh reads (never `GH_TOKEN`). A list replaces the default, `[]` passes \
             none.",
            |_, args| cli_token(args),
        ),
        pure_fn(
            plugin,
            "job_token",
            with_common(vec![]),
            source_ty(),
            "A source reading the job's `GITHUB_TOKEN` as a bearer `${token}`, applying \
             only inside GitHub Actions (`when = \"env:GITHUB_ACTIONS\"` unless given).",
            |_, args| job_token(args),
        ),
        pure_fn(
            plugin,
            ACTIONS_ID_TOKEN_FN,
            with_common(vec![Param::optional(
                "audience",
                ParamType::String,
                Value::Null(),
            )]),
            source_ty(),
            "A source minting a GitHub Actions OIDC token for `audience`: one \
             `heph.auth.http` request to `$ACTIONS_ID_TOKEN_REQUEST_URL` with the bearer \
             `$ACTIONS_ID_TOKEN_REQUEST_TOKEN`, yielding `${id_token}`. Applies only \
             inside GitHub Actions; the job needs `permissions: { id-token: write }`. \
             It reads the job's environment, so its material is never written to disk. \
             This plugin declares it as the `gh.actions` identity-token provider, so \
             `heph.auth.oidc(\"gh.actions\", …)` calls it with the same arguments.",
            |_, args| actions_id_token(args),
        ),
        crate::app_token::function(plugin),
        pure_fn(
            plugin,
            "present",
            vec![Param::optional("hosts", declare::strs(), s("github.com"))],
            git_presentation_ty(),
            "Present a GitHub token as both `GH_TOKEN` and a git credential helper for \
             `hosts`, so `gh`, `git` and `go mod download` over HTTPS all authenticate \
             without any further wiring. The git half is what gives private Go modules a \
             credential path at all.",
            |_, args| present(args),
        ),
        declare::pure_fn_positional(
            plugin,
            "git",
            vec![Param::required("hosts", declare::strs())],
            vec![],
            git_presentation_ty(),
            "Present the credential through the **git credential-helper** protocol, \
             injected via `GIT_CONFIG_COUNT` / `GIT_CONFIG_KEY_n` / \
             `GIT_CONFIG_VALUE_n`. No gitconfig is written and the developer's own is \
             never touched.",
            git,
        ),
        declare::pure_fn_positional(
            plugin,
            "netrc",
            vec![Param::optional("hosts", declare::strs(), s(API_HOST))],
            vec![],
            presentation_ty(),
            "Present a GitHub token as netrc entries for `hosts` (one host or a list), which is \
             what `http_fetch`, and so a `heph.gh.release_asset` with `credentials`, reads. The \
             default is the API's host, `api.github.com`, not `github.com`; on GitHub Enterprise \
             Server give the server's. It is exactly `heph.auth.netrc(hosts, login = \
             \"x-access-token\")`: the source must yield a `token`.",
            netrc,
        ),
    ]
}

/// The host of [`GITHUB_API_URL`](crate::release::GITHUB_API_URL).
const API_HOST: &str = "api.github.com";

/// The login GitHub's convention pairs with a token over basic auth. It
/// ignores the login, but netrc needs one.
const TOKEN_LOGIN: &str = "x-access-token";

/// Whether `v` is more than the bare host a netrc entry is looked up by: a
/// URL, a user, or a port. An IPv6 host keeps its colons.
fn is_more_than_a_host(v: &str) -> bool {
    let port = if v.starts_with('[') {
        !v.ends_with(']')
    } else {
        v.bytes().filter(|b| *b == b':').count() == 1
    };
    port || v.contains(['/', '@'])
}

/// `heph.gh.netrc(hosts)`: exactly what `heph.auth.netrc(hosts, login =
/// "x-access-token")` returns (held by an e2e test), so the two key alike.
fn netrc(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.netrc");
    let hosts = declare::positional_strings(args, &func, "`hosts`")?;
    // Such an entry would match no request, and each fetch would fail for a
    // host no credential covers.
    if let Some(bad) = hosts.iter().find(|h| is_more_than_a_host(h)) {
        // What precedes an `@` may be a password.
        let shown = match bad.contains('@') {
            true => "a value with a user".to_string(),
            false => format!("{bad:?}"),
        };
        anyhow::bail!(
            "{func}: `hosts` holds {shown}: write the host alone, with no port, as `api.github.com`"
        );
    }
    Ok(Value::Map(HashMap::from([(
        "netrc".to_string(),
        Value::Map(HashMap::from([
            (
                "machines".to_string(),
                Value::List(hosts.into_iter().map(Value::String).collect()),
            ),
            ("login".to_string(), s(TOKEN_LOGIN)),
            ("password".to_string(), s("${netrc:token}")),
        ])),
    )])))
}

/// `heph.gh.git(hosts)`: the `gh.git` helper for `hosts`, and nothing else.
fn git(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let hosts = declare::positional_strings(args, &format!("heph.{plugin}.git"), "`hosts`")?;
    Ok(Value::Map(HashMap::from([(
        "helper".to_string(),
        Value::Map(HashMap::from([
            ("presenter".to_string(), s(COMPONENT)),
            (
                "hosts".to_string(),
                Value::List(hosts.into_iter().map(Value::String).collect()),
            ),
        ])),
    )])))
}

#[cfg(test)]
#[path = "credential_tests.rs"]
mod tests;

#[cfg(test)]
mod function_tests {
    use super::*;
    use hplugin::function::FnCallContext;

    fn args(named: &[(&str, Value)]) -> FnArgs {
        FnArgs {
            positional: vec![],
            named: named
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        }
    }

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    /// `heph.gh.cli_token` called as the host calls it: through its
    /// signature, which fills in `pass_env`'s default.
    fn call_cli_token(named: &[(&str, Value)]) -> anyhow::Result<Value> {
        let def = functions("gh")
            .into_iter()
            .find(|d| d.name == "cli_token")
            .expect("heph.gh.cli_token");
        hplugin::credential::declare::testing::call(&def, named)
    }

    /// G8: the plugin's declaration registers `gh.actions` as a CI detector
    /// (`GITHUB_ACTIONS=true`) and as an identity-token provider, both named
    /// as every component is, and the provider's function is one this plugin
    /// exports, so the host's registries take them.
    #[test]
    fn gh_actions_is_registered_as_a_ci_detector_and_an_id_token_provider() {
        let decl = credential_decl();
        assert_eq!(
            decl.ci_detectors,
            [CiDetector::new("actions", "GITHUB_ACTIONS").value("true")]
        );
        let mut res = hplugin::credential::Reservations::default();
        res.add_plugin("gh", &decl).expect("the detector registers");
        let names: Vec<&str> = res.ci_detectors().iter().map(|d| d.name.as_str()).collect();
        assert_eq!(names, ["gh.actions"]);
        assert_eq!(
            decl.id_token_providers,
            [IdTokenProvider::new("actions", "actions_id_token")]
        );
        let mut reg = hplugin::function::FunctionRegistry::default();
        reg.insert_with("gh", functions("gh"), &decl.id_token_providers)
            .expect("the provider's function is exported");
        assert_eq!(
            reg.id_token_provider("gh.actions"),
            Some(("gh", "actions_id_token"))
        );
        assert_eq!(reg.id_token_provider("github_actions"), None);
    }

    #[test]
    fn actions_id_token_expands_to_the_documented_http_source() {
        let got = actions_id_token(&args(&[("audience", s("sts.amazonaws.com"))])).expect("call");
        let want = map(&[
            ("kind", s("http")),
            (
                "url",
                s("$ACTIONS_ID_TOKEN_REQUEST_URL&audience=sts.amazonaws.com"),
            ),
            (
                "headers",
                map(&[("Authorization", s("Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"))]),
            ),
            ("fields", map(&[("id_token", s("value"))])),
            ("expires", map(&[("jwt_exp", s("value"))])),
            ("yields", s("id_token")),
            ("when", s("env:GITHUB_ACTIONS")),
            ("hint", s(ID_TOKEN_HINT)),
        ]);
        assert_eq!(got, want);
    }

    #[test]
    fn the_audience_is_percent_encoded_as_the_old_minting_did() {
        // Unreserved bytes stay; everything else, `$` included, is %XX.
        assert_eq!(
            id_token_url(Some("api://a b/$x~._-")),
            "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=api%3A%2F%2Fa%20b%2F%24x~._-"
        );
        assert_eq!(id_token_url(None), "$ACTIONS_ID_TOKEN_REQUEST_URL");
    }

    #[test]
    fn a_given_when_and_hint_are_kept() {
        let got = actions_id_token(&args(&[("when", s("ci")), ("hint", s("h"))])).expect("call");
        let Value::Map(m) = got else { panic!("map") };
        assert_eq!(m.get("when"), Some(&s("ci")));
        assert_eq!(m.get("hint"), Some(&s("h")));
    }

    #[test]
    fn job_token_is_a_bearer_over_github_token_inside_actions() {
        let got = job_token(&args(&[])).expect("call");
        assert_eq!(
            got,
            map(&[
                ("kind", s("env")),
                ("names", Value::List(vec![s("GITHUB_TOKEN")])),
                ("yields", s("bearer")),
                ("when", s("env:GITHUB_ACTIONS")),
            ])
        );
    }

    #[test]
    fn cli_token_runs_gh_auth_token_from_its_tools() {
        let got = call_cli_token(&[("tools", s("//tools:gh"))]).expect("call");
        assert_eq!(
            got,
            map(&[
                ("kind", s("exec")),
                ("run", Value::List(vec![s("gh"), s("auth"), s("token")])),
                ("tools", Value::List(vec![s("//tools:gh")])),
                (
                    "login",
                    Value::List(vec![Value::List(vec![s("gh"), s("auth"), s("login")])])
                ),
                (
                    "pass_env",
                    Value::List(vec![s("GH_CONFIG_DIR"), s("GH_HOST")])
                ),
                ("yields", s("bearer")),
            ])
        );
        // One target or a list of one: the same declaration.
        let listed =
            call_cli_token(&[("tools", Value::List(vec![s("//tools:gh")]))]).expect("call");
        assert_eq!(listed, got);
        // A list keeps its order.
        let two = call_cli_token(&[(
            "tools",
            Value::List(vec![s("//tools:gh"), s("//tools:wrap")]),
        )])
        .expect("call");
        let Value::Map(two) = two else { panic!("map") };
        assert_eq!(
            two.get("tools"),
            Some(&Value::List(vec![s("//tools:gh"), s("//tools:wrap")]))
        );
        let ghe = call_cli_token(&[
            ("tools", s("//tools:gh")),
            ("bin", s("gh2")),
            ("hostname", s("ghe.example")),
        ])
        .expect("call");
        let Value::Map(m) = ghe else { panic!("map") };
        assert_eq!(
            m.get("run"),
            Some(&Value::List(vec![
                s("gh2"),
                s("auth"),
                s("token"),
                s("--hostname"),
                s("ghe.example")
            ]))
        );
        let missing = cli_token(&args(&[])).expect_err("tools is required");
        assert!(
            format!("{missing:#}").contains("heph.gh.cli_token: `tools` is required"),
            "{missing:#}"
        );
        let empty = call_cli_token(&[("tools", Value::List(vec![]))]).expect_err("empty");
        assert!(
            format!("{empty:#}").contains("heph.gh.cli_token: `tools` must not be empty"),
            "{empty:#}"
        );
    }

    /// `cli_token`'s `pass_env` defaults to the variables that choose gh's
    /// login (never `GH_TOKEN`); a list replaces it, sorted; `[]` writes
    /// none; a name that is not a variable, or `PATH`, is refused naming
    /// the function.
    #[test]
    fn cli_token_pass_env_defaults_to_the_config_selecting_variables() {
        let pass = |v: Option<Value>| {
            let mut a = vec![("tools", s("//tools:gh"))];
            a.extend(v.map(|v| ("pass_env", v)));
            call_cli_token(&a)
        };
        let get = |v: Value| {
            let Value::Map(m) = v else { panic!("map") };
            m.get("pass_env").cloned()
        };
        assert_eq!(
            get(pass(None).expect("default")),
            Some(Value::List(vec![s("GH_CONFIG_DIR"), s("GH_HOST")]))
        );
        assert_eq!(
            get(pass(Some(Value::List(vec![
                s("GH_HOST"),
                s("GH_CONFIG_DIR"),
                s("XDG_CONFIG_HOME")
            ])))
            .expect("explicit")),
            Some(Value::List(vec![
                s("GH_CONFIG_DIR"),
                s("GH_HOST"),
                s("XDG_CONFIG_HOME")
            ]))
        );
        assert_eq!(get(pass(Some(Value::List(vec![]))).expect("none")), None);
        for bad in ["GH-HOST", "PATH"] {
            let err = pass(Some(Value::List(vec![s(bad)]))).expect_err(bad);
            assert!(
                format!("{err:#}").contains("heph.gh.cli_token: `pass_env`"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn present_is_gh_token_plus_the_git_helper() {
        let got = present(&args(&[])).expect("call");
        assert_eq!(
            got,
            map(&[
                ("env", map(&[("GH_TOKEN", s("${token}"))])),
                (
                    "helper",
                    map(&[
                        ("presenter", s("gh.git")),
                        ("hosts", Value::List(vec![s("github.com")]))
                    ])
                ),
            ])
        );
    }

    /// Moved here from `heph.auth.git` (G7), unchanged but for the name: the
    /// `gh.git` helper for the hosts, which the presenter's own check takes.
    #[test]
    fn git_is_the_git_helper_for_its_hosts() {
        use hplugin::credential::declare::testing::{call_with, canonical};
        let def = functions("gh")
            .into_iter()
            .find(|d| d.name == "git")
            .expect("heph.gh.git");
        let got = call_with(&def, vec![s("git.corp.example")], &[]).expect("call");
        assert_eq!(
            canonical(&got),
            serde_json::json!({"helper": {"presenter": "gh.git", "hosts": ["git.corp.example"]}})
        );
        hplugin::credential::kit::testing::check(
            &Git,
            serde_json::json!({"hosts": ["git.corp.example"]}),
            &[],
            &[],
        )
        .expect("the presenter takes it");

        let missing = call_with(&def, vec![], &[]).expect_err("hosts is required");
        assert!(format!("{missing:#}").contains("hosts"), "{missing:#}");
        let empty = call_with(&def, vec![Value::List(vec![])], &[]).expect_err("empty hosts");
        assert!(
            format!("{empty:#}").contains("must not be empty"),
            "{empty:#}"
        );
    }

    /// The API host by default, one host or a list of them, and the login
    /// GitHub's convention names. That it is `heph.auth.netrc`'s own dict is
    /// `credential_vendor_keys::gh_netrc_is_auth_netrc` in `crates/e2e`.
    #[test]
    fn netrc_is_the_api_host_unless_given_others() {
        use hplugin::credential::declare::testing::{call_with, canonical};
        let def = functions("gh")
            .into_iter()
            .find(|d| d.name == "netrc")
            .expect("heph.gh.netrc");
        let ghe = "github.acme.com";
        for (hosts, want) in [
            (vec![], vec!["api.github.com"]),
            (vec![s(ghe)], vec![ghe]),
            (
                vec![Value::List(vec![s("api.github.com"), s(ghe)])],
                vec!["api.github.com", ghe],
            ),
        ] {
            let got = call_with(&def, hosts, &[]).expect("call");
            assert_eq!(
                canonical(&got),
                serde_json::json!({"netrc": {
                    "machines": want,
                    "login": "x-access-token",
                    "password": "${netrc:token}",
                }})
            );
        }
        for (bad, want) in [
            (Value::List(vec![]), "must not be empty"),
            (s("https://github.acme.com/api/v3"), "write the host alone"),
            (s("github.acme.com:8443"), "write the host alone"),
            (s("[::1]:8443"), "write the host alone"),
            (s("me:hunter2@github.acme.com"), "write the host alone"),
        ] {
            let err = call_with(&def, vec![bad], &[]).expect_err(want);
            let text = format!("{err:#}");
            assert!(text.contains(want), "{text}");
            assert!(!text.contains("hunter2"), "{text}");
        }
        for ok in ["127.0.0.1", "::1", "[::1]"] {
            call_with(&def, vec![s(ok)], &[]).expect(ok);
        }
    }

    #[test]
    fn every_return_matches_its_declared_type() {
        let cases: [(&str, FnArgs); 6] = [
            ("netrc", args(&[])),
            ("cli_token", args(&[("tools", s("//t:gh"))])),
            ("job_token", args(&[])),
            ("actions_id_token", args(&[("audience", s("a"))])),
            ("present", args(&[])),
            (
                "git",
                FnArgs {
                    positional: vec![s("github.com")],
                    named: HashMap::new(),
                },
            ),
        ];
        let defs = functions("gh");
        for (name, a) in cases {
            let d = defs.iter().find(|d| d.name == name).expect("defined");
            // Through the signature, as the host calls it: defaults filled in.
            let (positional, named) = d
                .signature
                .validate_args(name, a.positional, a.named)
                .expect("args");
            let v = futures_lite_block_on(d.func.call(
                &FnCallContext {
                    pkg: "p",
                    root: std::path::Path::new("/ws"),
                },
                FnArgs { positional, named },
            ))
            .expect("call")
            .into_value_only()
            .expect("value");
            assert!(d.signature.returns.matches(&v), "{name}: {v:?}");
            assert!(!d.doc.is_empty(), "{name} has no doc");
        }
    }

    fn futures_lite_block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime")
            .block_on(f)
    }

    /// The `$NAME`s stay templates: the request is expanded by the auth
    /// plugin at acquire, never by the function at evaluation.
    #[test]
    fn the_job_environment_is_named_never_read() {
        let Value::Map(m) = actions_id_token(&args(&[])).expect("call") else {
            panic!("map")
        };
        assert_eq!(m.get("url"), Some(&s("$ACTIONS_ID_TOKEN_REQUEST_URL")));
    }
}
