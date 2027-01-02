//! `gh.app_token`: a GitHub App's installation access token, minted by heph.
//!
//! Three requests to the REST API, and nothing kept between two acquires:
//!
//! 1. a JWT naming the app, signed RS256 with its private key, read from the
//!    host variable the declaration names;
//! 2. `GET /orgs/{owner}/installation`, else `GET /users/{owner}/installation`:
//!    the app's installation on the owner;
//! 3. `POST /app/installations/{id}/access_tokens` with the declared
//!    `repositories` and `permissions`.
//!
//! - **Probe**: the key's variable is set. No request, and no look at the key.
//! - **Expiry**: GitHub's `expires_at`, one hour after the mint. The host
//!   acquires again when it is near, which runs all of the above again.
//! - **Never in heph's credential store**: the material derives from a host
//!   variable, so it carries an [`env_digest`](Material::env_digest). The host
//!   refuses to persist material that has one. That is a digest of the key's
//!   *public* half: it tells two keys apart, and the private key is hashed
//!   nowhere.
//!
//! The network rules are the `auth.http` source's: no redirect, no proxy, a
//! bounded body, and no error quotes a header, a body or the key. A body is
//! GitHub's, but an error page can echo a request, and so its JWT.

use anyhow::Context as _;
use aws_lc_rs::signature::{KeyPair as _, RSA_PKCS1_SHA256, RsaKeyPair};
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::Material;
use hplugin::credential::declare::{
    self, common_params, opt_str_map, opt_strings, presentation_ty, pure_fn, req_string, strs,
};
use hplugin::credential::source::{
    Acquired, CredentialSource, MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
};
use hplugin::function::{FnArgs, PluginFnDef};
use percent_encoding::utf8_percent_encode;
use reqwest::StatusCode;
use rustls_pki_types::PrivateKeyDer;
use rustls_pki_types::pem::PemObject as _;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The source's local name: the component is `<plugin>.app_token`, and the
/// function `heph.<plugin>.app_token`.
pub const NAME: &str = "app_token";

/// The material field the token lands in: what kind `bearer` holds.
const TOKEN: &str = "token";

/// How far in the past a JWT is issued, for a clock ahead of GitHub's.
const JWT_BACKDATE_SECS: u64 = 60;
/// How far out a JWT expires. GitHub refuses one more than ten minutes out by
/// its own clock; the minute under that is for a clock ahead of it.
const JWT_LIFETIME_SECS: u64 = 9 * 60;

/// How long sending one request, or any one read of its answer, may take, as
/// an `auth.http` source's default. No read starts past it, so a server
/// trickling its answer holds a request for twice this at most.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

/// The largest response read. A token response carries the full object of
/// every repository it is scoped to (several KiB each, up to 500 of them), so
/// the 256 KiB an `auth.http` source reads would refuse a legitimate one.
const MAX_BODY: u64 = 8 * 1024 * 1024;

/// One declaration's config, as `heph.gh.app_token(...)` writes it and as every
/// entry point re-checks it (a hand-written component dict takes the same
/// checks).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppToken {
    pub app_id: String,
    pub private_key_env: String,
    pub owner: String,
    /// `None`: every repository the installation can access. Never empty once
    /// checked.
    #[serde(default)]
    pub repositories: Option<Vec<String>>,
    /// `None`: every permission the installation grants. Never empty once
    /// checked.
    #[serde(default)]
    pub permissions: Option<BTreeMap<String, Level>>,
    pub api_url: String,
}

/// A permission's access level, least first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Read,
    Write,
    Admin,
}

impl Level {
    fn parse(v: &str) -> Option<Self> {
        match v {
            "read" => Some(Self::Read),
            "write" => Some(Self::Write),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Admin => "admin",
        }
    }
}

impl AppToken {
    /// The config, decoded and checked.
    fn from_config(config: &serde_json::Value) -> anyhow::Result<Self> {
        Self::deserialize(config)
            .context("decode its configuration")
            .and_then(Self::checked)
            .with_context(|| format!("credential source `{NAME}`"))
    }

    /// Every field checked, `repositories` sorted and `api_url` trimmed. An
    /// error names the argument at fault.
    fn checked(mut self) -> anyhow::Result<Self> {
        if !is_name(&self.app_id) {
            anyhow::bail!(
                "`app_id` must be the app's id (`123456`) or its client id (`Iv23…`), got {:?}",
                self.app_id
            );
        }
        // The value is not quoted: the likely mistake is the key itself.
        let mut var = self.private_key_env.bytes();
        let is_var = var
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && var.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        if !is_var {
            anyhow::bail!(
                "`private_key_env` must be the name of the environment variable holding the \
                 app's private key ([A-Za-z_][A-Za-z0-9_]*), never the key itself"
            );
        }
        if !is_name(&self.owner) {
            anyhow::bail!(
                "`owner` must be the organization or user the app is installed on, got {:?}",
                self.owner
            );
        }
        // GitHub reads an empty scope as no scope, which is the widest token,
        // not the narrowest one the author may have meant.
        for (name, empty, all) in [
            (
                "repositories",
                self.repositories.as_ref().is_some_and(Vec::is_empty),
                "every repository the installation can access",
            ),
            (
                "permissions",
                self.permissions.as_ref().is_some_and(BTreeMap::is_empty),
                "every permission the installation has",
            ),
        ] {
            if empty {
                anyhow::bail!("`{name}` must not be empty; leave it out for {all}");
            }
        }
        for repo in self.repositories.iter().flatten() {
            if !is_name(repo) {
                anyhow::bail!(
                    "`repositories` holds {repo:?}: write each repository's name alone \
                     (`private-tool`); its owner is `owner`, {:?}",
                    self.owner
                );
            }
        }
        if let Some(repos) = &mut self.repositories {
            repos.sort_unstable();
            repos.dedup();
        }
        for name in self.permissions.iter().flat_map(BTreeMap::keys) {
            if name.is_empty() || !name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') {
                anyhow::bail!(
                    "`permissions` holds {name:?}, which is not a permission's API name \
                     (`contents`, `pull_requests`, …)"
                );
            }
        }
        self.api_url = crate::release::base_url("api_url", &self.api_url)?;
        // What is sent there is the app's signature, and what comes back a
        // token: never in clear, but for a server on this machine.
        if self.api_url.starts_with("http://") && !is_loopback(&self.api_url) {
            anyhow::bail!(
                "`api_url` {:?} must be https: the app's signature and its token cross it",
                self.api_url
            );
        }
        Ok(self)
    }

    /// What messages call the app.
    fn app(&self) -> String {
        format!("GitHub App `{}`", self.app_id)
    }

    /// `repositories`, for a message.
    fn repository_list(repositories: &[String]) -> String {
        repositories
            .iter()
            .map(|r| format!("`{r}`"))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// What a message adds when the answer may be another server's: the
    /// `api_url` GitHub Enterprise Server needs, unless it is written so.
    fn server_hint(&self) -> &'static str {
        if self.api_url == crate::release::GITHUB_API_URL {
            ". For an app on GitHub Enterprise Server, set `api_url` to \
             `https://<host>/api/v3`"
        } else if self.api_url.ends_with("/api/v3") {
            ""
        } else {
            ". On GitHub Enterprise Server, `api_url` is `https://<host>/api/v3`"
        }
    }
}

/// A GitHub login, repository name or app id: its own charset, and not a dot
/// segment, since each is one path segment of a URL.
fn is_name(v: &str) -> bool {
    !v.is_empty()
        && v != "."
        && v != ".."
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Whether a URL [`base_url`](crate::release::base_url) accepted names this
/// machine.
fn is_loopback(url: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(url) else {
        return false;
    };
    let host = url.host_str().unwrap_or_default();
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Seconds since the epoch.
fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// The app's private key. No `Debug`: nothing prints one.
struct AppKey(RsaKeyPair);

impl AppKey {
    /// The key in `pem`, the value of the variable `var`: PKCS#1, which GitHub
    /// hands out, or PKCS#8. A `\n` written out is read as a line break, as a
    /// secret store that keeps one line hands it over; no PEM holds a
    /// backslash of its own.
    ///
    /// No error quotes the parser's: it quotes the line it stopped at.
    fn from_pem(var: &str, pem: &str) -> anyhow::Result<Self> {
        let pem = pem.replace("\\n", "\n");
        let Ok(der) = PrivateKeyDer::from_pem_slice(pem.as_bytes()) else {
            anyhow::bail!(
                "`{var}` holds no PEM private key: set it to the whole file GitHub gave you, \
                 `-----BEGIN RSA PRIVATE KEY-----` and `-----END RSA PRIVATE KEY-----` \
                 included, with its line breaks (or `\\n` for each)"
            );
        };
        let pair = match &der {
            PrivateKeyDer::Pkcs1(k) => RsaKeyPair::from_der(k.secret_pkcs1_der()),
            PrivateKeyDer::Pkcs8(k) => RsaKeyPair::from_pkcs8(k.secret_pkcs8_der()),
            _ => anyhow::bail!(
                "`{var}` holds a private key that is not RSA: a GitHub App signs with the RSA \
                 key generated on its settings page"
            ),
        };
        match pair {
            Ok(pair) => Ok(Self(pair)),
            Err(_rejected) => anyhow::bail!(
                "`{var}` holds a PEM private key that does not decode as an RSA key of 2048 bits \
                 or more: it may be cut short, or not the app's key"
            ),
        }
    }

    /// The JWT that authenticates as `app_id` at `now` (Unix seconds).
    fn jwt(&self, app_id: &str, now: u64) -> anyhow::Result<String> {
        let claims = serde_json::json!({
            "iat": now.saturating_sub(JWT_BACKDATE_SECS),
            "exp": now.saturating_add(JWT_LIFETIME_SECS),
            "iss": app_id,
        });
        let mut jwt = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        jwt.push('.');
        URL_SAFE_NO_PAD.encode_string(claims.to_string(), &mut jwt);
        let mut signature = vec![0; self.0.public_modulus_len()];
        self.0
            .sign(
                &RSA_PKCS1_SHA256,
                &aws_lc_rs::rand::SystemRandom::new(),
                jwt.as_bytes(),
                &mut signature,
            )
            .context("sign the app's JWT")?;
        jwt.push('.');
        URL_SAFE_NO_PAD.encode_string(&signature, &mut jwt);
        Ok(jwt)
    }

    /// A digest of the public key: which key this is, and nothing about the
    /// private one.
    fn public_digest(&self) -> String {
        let public = self.0.public_key().as_ref();
        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(public))
    }
}

/// What is read of an installation. Every other field is ignored.
#[derive(Deserialize)]
struct Installation {
    id: u64,
    suspended_at: Option<String>,
    /// Permission → level, as granted.
    #[serde(default)]
    permissions: BTreeMap<String, String>,
}

/// What is read of a minted token. No `Debug`: it holds the token.
#[derive(Deserialize)]
struct Minted {
    token: String,
    expires_at: String,
}

/// The body of the mint request. A key left out asks for everything.
#[derive(Serialize)]
struct Scope<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    repositories: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permissions: Option<&'a BTreeMap<String, Level>>,
}

/// The GitHub API as the app, for one acquire.
struct Api<'a> {
    cfg: &'a AppToken,
    http: reqwest::blocking::Client,
    timeout: Duration,
    jwt: String,
}

impl<'a> Api<'a> {
    fn new(cfg: &'a AppToken, jwt: String, timeout: Duration) -> anyhow::Result<Self> {
        let http = reqwest::blocking::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .timeout(timeout)
            .tls_certs_merge(ca_roots::client::certificates())
            .build()
            .context("build the HTTP client")?;
        Ok(Self {
            cfg,
            http,
            timeout,
            jwt,
        })
    }

    /// One request, its status and bounded body. `what` names it in an error,
    /// which never holds a header or the body. A `401` and a redirect mean the
    /// same for every request, so they are refused here.
    fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<&Scope<'_>>,
    ) -> anyhow::Result<Answer> {
        use std::io::Read as _;
        let what = format!("{method} {}{path}", self.cfg.api_url);
        let timed_out = || {
            anyhow::anyhow!(
                "{what} did not answer within {}",
                hcore::units::format_duration(self.timeout)
            )
        };
        let started = std::time::Instant::now();
        let mut req = self
            .http
            .request(method, format!("{}{path}", self.cfg.api_url))
            .headers(crate::gh_headers(&self.jwt));
        if let Some(body) = body {
            req = req.json(body);
        }
        let resp = req.send().map_err(|e| {
            if e.is_timeout() {
                timed_out()
            } else {
                anyhow::Error::new(e.without_url()).context(format!("{what} failed"))
            }
        })?;
        let status = resp.status();
        if status == StatusCode::UNAUTHORIZED {
            anyhow::bail!(
                "{what} answered {status}: GitHub did not accept the app's signature. Check that \
                 `{}` holds a private key of the app whose id is `{}`, that the key was not \
                 deleted on its settings page, and this machine's clock{}",
                self.cfg.private_key_env,
                self.cfg.app_id,
                self.cfg.server_hint()
            );
        }
        if status.is_redirection() {
            anyhow::bail!(
                "{what} answered {status}: redirects are not followed, so the app's signature \
                 never reaches a host `api_url` does not name. If `{}` was renamed, use its new \
                 name{}",
                self.cfg.owner,
                self.cfg.server_hint()
            );
        }
        let mut body = Vec::new();
        let mut resp = resp.take(MAX_BODY.saturating_add(1));
        let mut chunk = vec![0; 64 * 1024];
        loop {
            // The client's timeout starts over at each read.
            if started.elapsed() > self.timeout {
                return Err(timed_out());
            }
            let n = resp.read(&mut chunk).map_err(|e| {
                let late = e
                    .get_ref()
                    .and_then(|i| i.downcast_ref::<reqwest::Error>())
                    .is_some_and(reqwest::Error::is_timeout);
                if late {
                    timed_out()
                } else {
                    anyhow::anyhow!("{what}: reading the response failed ({})", e.kind())
                }
            })?;
            if n == 0 {
                break;
            }
            body.extend(chunk.iter().take(n));
        }
        if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_BODY {
            anyhow::bail!("{what} answered with more than {MAX_BODY} bytes");
        }
        Ok(Answer { what, status, body })
    }

    /// The app's installation on the owner, an organization or a user: GitHub
    /// documents one endpoint for each, and a login does not say which it is.
    fn installation(&self) -> anyhow::Result<Installation> {
        let owner = utf8_percent_encode(&self.cfg.owner, crate::release::SEGMENT);
        for kind in ["orgs", "users"] {
            let answer = self.send(
                reqwest::Method::GET,
                &format!("/{kind}/{owner}/installation"),
                None,
            )?;
            if answer.status != StatusCode::NOT_FOUND {
                return answer.json();
            }
        }
        anyhow::bail!(
            "{} is not installed on `{}`: install it there from the app's settings page, or \
             check `owner` and `app_id` (asked {}){}",
            self.cfg.app(),
            self.cfg.owner,
            self.cfg.api_url,
            self.cfg.server_hint()
        )
    }

    /// A token of `installation`, with the declared scope.
    fn mint(&self, installation: &Installation) -> anyhow::Result<Minted> {
        let cfg = self.cfg;
        if installation.suspended_at.is_some() {
            anyhow::bail!(
                "{}'s installation on `{}` is suspended: unsuspend it in the owner's settings",
                cfg.app(),
                cfg.owner
            );
        }
        let answer = self.send(
            reqwest::Method::POST,
            &format!("/app/installations/{}/access_tokens", installation.id),
            Some(&Scope {
                repositories: cfg.repositories.as_deref(),
                permissions: cfg.permissions.as_ref(),
            }),
        )?;
        // GitHub answers one status for a permission and for a repository it
        // does not grant. The installation says which permissions it has, so
        // what those do not explain is a repository.
        if matches!(
            answer.status,
            StatusCode::FORBIDDEN | StatusCode::UNPROCESSABLE_ENTITY
        ) {
            let refused = self.refused_permissions(installation);
            if !refused.is_empty() {
                anyhow::bail!(
                    "{}'s installation on `{}` does not grant {}: add it to the app's \
                     permissions and have the owner accept the change, or ask for less in \
                     `permissions` ({} answered {})",
                    cfg.app(),
                    cfg.owner,
                    refused.join(", "),
                    answer.what,
                    answer.status
                );
            }
        }
        if answer.status == StatusCode::UNPROCESSABLE_ENTITY {
            let level = "a level in `permissions` may be one GitHub does not have for that \
                         permission (`workflows` is only ever `write`)";
            let Some(repositories) = &cfg.repositories else {
                anyhow::bail!(
                    "GitHub refused the scope asked of {} on `{}`: {level} ({} answered {})",
                    cfg.app(),
                    cfg.owner,
                    answer.what,
                    answer.status
                );
            };
            anyhow::bail!(
                "{}'s installation on `{}` most likely has no access to at least one of the \
                 `repositories` {}: check that each exists there, and give the installation \
                 access to it in the owner's settings{} ({} answered {})",
                cfg.app(),
                cfg.owner,
                AppToken::repository_list(repositories),
                match cfg.permissions {
                    Some(_) => format!(". Otherwise, {level}"),
                    None => String::new(),
                },
                answer.what,
                answer.status
            );
        }
        answer.json()
    }

    /// Each declared permission `installation` grants less of, with what it
    /// does grant.
    fn refused_permissions(&self, installation: &Installation) -> Vec<String> {
        self.cfg
            .permissions
            .iter()
            .flatten()
            .filter_map(|(name, want)| {
                let granted = installation.permissions.get(name);
                // A level heph does not know is not reported as too little.
                let enough =
                    granted.is_some_and(|g| Level::parse(g).is_none_or(|have| have >= *want));
                (!enough).then(|| {
                    let has = match granted.and_then(|g| Level::parse(g)) {
                        Some(have) => format!("it grants `{}`", have.as_str()),
                        None => "it grants none; check the name too".to_string(),
                    };
                    format!("`{name}: {}` ({has})", want.as_str())
                })
            })
            .collect()
    }
}

/// A response. No `Debug`: a body can hold a token.
struct Answer {
    what: String,
    status: StatusCode,
    body: Vec<u8>,
}

impl Answer {
    /// The body of a success as `T`. A decode error is dropped, since it
    /// quotes the value it stopped at.
    fn json<T: serde::de::DeserializeOwned>(self) -> anyhow::Result<T> {
        let Self { what, status, body } = self;
        if !status.is_success() {
            let why = match status {
                StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS => {
                    ": a rate limit, or an IP allow list this machine is not on"
                }
                _ => "",
            };
            anyhow::bail!("{what} answered {status}{why}");
        }
        serde_json::from_slice(&body).ok().with_context(|| {
            format!("{what} answered {status} with a body that is not GitHub's; check `api_url`")
        })
    }
}

/// One acquire, blocking: sign, find the installation, mint.
fn acquire(cfg: &AppToken, pem: &str) -> anyhow::Result<Material> {
    let key = AppKey::from_pem(&cfg.private_key_env, pem)?;
    let api = Api::new(cfg, key.jwt(&cfg.app_id, unix_now())?, REQUEST_TIMEOUT)?;
    let installation = api.installation()?;
    let minted = api.mint(&installation)?;
    // A token with no expiry would be served for the whole process, long past
    // its hour, so an answer without a usable one is refused.
    let expires_at = chrono::DateTime::parse_from_rfc3339(&minted.expires_at)
        .ok()
        .and_then(|t| u64::try_from(t.timestamp()).ok())
        .filter(|_| !minted.token.is_empty())
        .with_context(|| {
            format!(
                "{} answered with no token, or no expiry for it, for {}",
                cfg.api_url,
                cfg.app()
            )
        })?;
    tracing::debug!(
        app_id = %cfg.app_id,
        owner = %cfg.owner,
        installation = installation.id,
        expires_at,
        "minted a GitHub App installation token"
    );
    Ok(Material {
        fields: BTreeMap::from([(TOKEN.to_string(), minted.token)]),
        expires_at: Some(expires_at),
        env_digest: Some(key.public_digest()),
        ..Material::default()
    })
}

/// `gh.app_token`.
#[derive(Debug)]
pub struct AppTokenSource;

#[async_trait::async_trait]
impl CredentialSource for AppTokenSource {
    fn name(&self) -> &str {
        NAME
    }

    async fn yields(
        &self,
        config: &serde_json::Value,
        _kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        AppToken::from_config(config)?;
        Ok(Yield::Fields(BTreeSet::from([TOKEN.to_string()])))
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg = AppToken::from_config(config)?;
        Ok(match ctx.env(&cfg.private_key_env) {
            Some(_) => ProbeOutcome::Applies,
            None => ProbeOutcome::skip(format!("{} unset", cfg.private_key_env)),
        })
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg = AppToken::from_config(config)?;
        let pem = ctx
            .env(&cfg.private_key_env)
            .with_context(|| format!("`{}` is unset", cfg.private_key_env))?;
        hcore::blocking::run(move || acquire(&cfg, &pem))
            .await
            .map(Acquired::Material)
    }
}

/// What `heph.gh.app_token` returns: the component source dict.
fn source_ty(plugin: &str) -> ParamType {
    let s = || ParamType::String;
    ParamType::strukt(vec![
        ("kind", ParamType::literal(format!("{plugin}.{NAME}"))),
        (
            "config",
            ParamType::strukt(vec![
                ("app_id", s()),
                ("private_key_env", s()),
                ("owner", s()),
                ("repositories", ParamType::list(s())),
                ("permissions", ParamType::map(s())),
                ("api_url", s()),
            ]),
        ),
        ("when", s()),
        ("present", presentation_ty()),
        ("hint", s()),
    ])
}

/// `heph.gh.app_token(...)`: the `<plugin>.app_token` source, every argument
/// checked here so a bad one is reported where it was written.
fn app_token(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.{NAME}");
    let s = |v: String| Value::String(v);
    let given = |name: &str| !matches!(args.named.get(name), None | Some(Value::Null()));

    let repositories = opt_strings(args, &func, "repositories")?;
    let levels = opt_str_map(args, &func, "permissions")?;
    let permissions = levels
        .into_iter()
        .map(|(name, level)| match Level::parse(&level) {
            Some(l) => Ok((name, l)),
            None => anyhow::bail!(
                "{func}: `permissions` asks for `{name}: {level}`; a level is `read`, `write` or \
                 `admin`"
            ),
        })
        .collect::<anyhow::Result<_>>()?;
    let cfg = AppToken {
        app_id: req_string(args, &func, "app_id")?,
        private_key_env: req_string(args, &func, "private_key_env")?,
        owner: req_string(args, &func, "owner")?,
        repositories: given("repositories").then_some(repositories),
        permissions: given("permissions").then_some(permissions),
        api_url: req_string(args, &func, "api_url")?,
    }
    .checked()
    .with_context(|| func.clone())?;

    let hint = format!(
        "set {} to the GitHub App's private key (the PEM file from its settings page) in this \
         environment, or give the source a `when` that selects where it applies",
        cfg.private_key_env
    );
    let mut config = vec![
        ("app_id", s(cfg.app_id)),
        ("private_key_env", s(cfg.private_key_env)),
        ("owner", s(cfg.owner)),
        ("api_url", s(cfg.api_url)),
    ];
    if let Some(repos) = cfg.repositories {
        let repos = repos.into_iter().map(s).collect();
        config.push(("repositories", Value::List(repos)));
    }
    if let Some(levels) = cfg.permissions {
        let levels = levels
            .into_iter()
            .map(|(k, l)| (k, s(l.as_str().to_string())))
            .collect();
        config.push(("permissions", Value::Map(levels)));
    }
    let map = |pairs: Vec<(&str, Value)>| {
        Value::Map(pairs.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
    };
    let mut out = vec![
        ("kind", s(format!("{plugin}.{NAME}"))),
        ("config", map(config)),
    ];
    for key in declare::COMMON_KEYS {
        if let Some(v) = args.named.get(key).filter(|_| given(key)) {
            out.push((key, v.clone()));
        }
    }
    if !given("hint") {
        out.push(("hint", s(hint)));
    }
    Ok(map(out))
}

/// `heph.<plugin>.app_token`'s definition.
pub(crate) fn function(plugin: &str) -> PluginFnDef {
    let mut params = vec![
        Param::required("app_id", ParamType::String),
        Param::required("private_key_env", ParamType::String),
        Param::required("owner", ParamType::String),
        Param::optional("repositories", strs(), Value::Null()),
        Param::optional(
            "permissions",
            ParamType::map(ParamType::String),
            Value::Null(),
        ),
        Param::optional(
            "api_url",
            ParamType::String,
            Value::String(crate::release::GITHUB_API_URL.to_string()),
        ),
    ];
    // No `credentials`: they are presented to the commands a source runs, and
    // this one runs none, so they would be accepted and do nothing.
    params.extend(
        common_params()
            .into_iter()
            .filter(|p| p.name != "credentials"),
    );
    pure_fn(
        plugin,
        NAME,
        params,
        source_ty(plugin),
        "A source minting an installation access token of a GitHub App, a bearer `${token}` that \
         GitHub expires after an hour and heph mints again as it nears. `app_id` is the app's id \
         or client id. `private_key_env` names the host variable holding its private key, the PEM \
         file GitHub generates (its line breaks may be written `\\n`); the source applies only \
         where that variable is set. `owner` is the organization or user the app is installed on. \
         `repositories` (names, without the owner) and `permissions` (`{\"contents\": \
         \"read\"}`, each `read`, `write` or `admin`) narrow the token; leaving one out gives the \
         token everything the installation has. `api_url` is the REST API's base URL, \
         `https://<host>/api/v3` on GitHub Enterprise Server. The key, and the token made with \
         it, are never written to heph's credential store; a presentation may write the token \
         to a file for the run (`heph.gh.netrc`). See docs/plugins/gh.md.",
        app_token,
    )
}

#[cfg(any(test, feature = "test-support"))]
pub mod fake;

#[cfg(test)]
mod tests;
