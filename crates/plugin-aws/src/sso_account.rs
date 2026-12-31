//! `aws.sso_account`: an IAM Identity Center account, signed in to by heph
//! itself, with no profile in the user's `~/.aws/config`.
//!
//! The source keeps per-user state in the host's `~/.heph/auth-state/<digest>`,
//! keyed by the start URL, the SSO region and the session name. It runs the
//! declared AWS CLI with `HOME=<state>/home`, and with `AWS_CONFIG_FILE` at a
//! config it generates in the state. The CLI's SSO token cache
//! (`~/.aws/sso/cache`) and role-credential cache (`~/.aws/cli/cache`) are
//! then in the state, so deleting the state signs out. heph speaks no AWS
//! protocol: every token comes from the CLI.
//!
//! - **Login** (`heph auth login` only): `aws sso login --sso-session <s>
//!   --use-device-code` unless the cached access token has more than ten
//!   minutes left; then the role, the declared `role`, else one listed by
//!   `aws sso list-account-roles` and chosen through the host; then the
//!   account's config.
//! - **Acquire**: `aws configure export-credentials --profile heph --format
//!   process` against that config, mapped onto kind `aws`.
//! - **Probe**: no command. Signed out, a session that ended, or no role
//!   chosen skips with a reason the sign-in repairs.
//! - **Status** (`heph auth status`): no command. It reports this account and
//!   its role (declared, else the account's stored choice), and the shared
//!   session as the token file has it: the access token's `expiresAt`, and
//!   whether its refresh token can renew it. It never reports when the IAM
//!   Identity Center session ends, because the CLI is not told. The token
//!   file holds only the expiry of the access token and of the client
//!   registration (`registrationExpiresAt`).
//!
//! The CLI owns the token file and writes it in place, so a reader can see a
//! partly written file. The probe reads a file it cannot parse as "not signed
//! in". Login needs the token, so it fails on such a file and does not read it
//! as "no roles".

use anyhow::Context as _;
use hplugin::credential::source::{
    Acquired, ChoiceFrom, ChoiceRequest, ChoiceSlot, Chosen, CommandExit, CommandRequest,
    CredentialSource, LoginContext, LoginRequest, MaterialKindDecl, ProbeOutcome, SessionStatus,
    SignIn, SignInDecl, SignInReport, SignInStatus, SourceContext, Yield,
};
use hplugin::credential::{ExpiryNote, Material};
use serde::{Deserialize, Serialize};
use sha1::Digest as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The source's local name: the component is `<plugin>.sso_account`.
pub const NAME: &str = "sso_account";

/// The profile every generated config names.
pub const PROFILE: &str = "heph";

/// The choice the role is, among an account's roles.
pub const ROLE_CHOICE: &str = "role";

/// Host variables passed through to login and acquire: transport (a proxy, a
/// CA bundle), never identity. The user's `~/.aws/config` is not read, so
/// these are how a proxy or a TLS-inspecting CA reaches the CLI.
pub const PASS_ENV: &[&str] = &[
    "HTTPS_PROXY",
    "https_proxy",
    "HTTP_PROXY",
    "http_proxy",
    "NO_PROXY",
    "no_proxy",
    "AWS_CA_BUNDLE",
];

/// The CLI's role-credential cache, under the state. Keyed by role, account
/// and session, not by person, so a real sign-in clears it.
pub const ROLE_CACHE: &str = "home/.aws/cli/cache";

/// How long the human has to complete a device-code sign-in.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a non-interactive CLI command may take (the export may refresh
/// the SSO token first).
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A cached access token with less than this left is signed in again.
const FRESH_FOR_SECS: i64 = 10 * 60;
/// The aws CLI's exit status for a command line it does not accept.
const CLI_USAGE_EXIT: i32 = 252;
/// The oldest aws CLI that has `sso login --use-device-code` (2.22.0; the
/// session flag and `configure export-credentials` are 2.9.0).
pub const MIN_CLI: &str = "2.22.0";

/// One declaration's config, as `heph.aws.sso_account(...)` writes it and as
/// every entry point re-checks it (a hand-written component dict takes the
/// same checks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SsoAccount {
    pub account_id: String,
    pub start_url: String,
    pub sso_region: String,
    pub session: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    pub bin: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttl: Option<String>,
}

/// The checks each argument takes, shared by the BUILD function (which names
/// the argument) and the source (which names the config key). Each returns
/// why a value is refused, or, for `start_url`, its normal form.
pub mod check {
    /// Twelve digits.
    pub fn account_id(v: &str) -> Result<(), String> {
        if v.len() == 12 && v.bytes().all(|b| b.is_ascii_digit()) {
            Ok(())
        } else {
            Err(format!(
                "must be the 12-digit AWS account number, got {}",
                shown(v)
            ))
        }
    }

    /// An IAM Identity Center start URL, normalised: the scheme and host
    /// lowercased, then one trailing `#/` and one trailing `/` dropped, so
    /// the console's `…/start/#/` and `…/start` are one sign-in.
    pub fn start_url(v: &str) -> Result<String, String> {
        const MAX: usize = 2048;
        let refuse = |why: &str| Err(format!("{why}, got {}", shown(v)));
        if v.len() > MAX {
            return Err(format!("must be at most {MAX} bytes, got {}", v.len()));
        }
        let Some(rest) = v
            .get(..8)
            .filter(|s| s.eq_ignore_ascii_case("https://"))
            .and_then(|_| v.get(8..))
        else {
            return refuse("must start with `https://`");
        };
        if let Some(bad) = rest
            .chars()
            .find(|c| !c.is_ascii_graphic() || matches!(c, '?' | ';' | '[' | ']' | '\\' | '"'))
        {
            return refuse(&format!(
                "may not hold {}: an IAM Identity Center start URL is a plain https URL",
                describe(bad)
            ));
        }
        let rest = rest.strip_suffix("#/").unwrap_or(rest);
        if rest.contains('#') {
            return refuse("may not hold a `#` other than a trailing `#/`");
        }
        let (host, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        if host.contains('@') {
            return refuse("may not hold a user name (`user@`)");
        }
        let host_ok = !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':'));
        if !host_ok {
            return refuse("must name a host");
        }
        let path = path.strip_suffix('/').unwrap_or(path);
        Ok(format!("https://{}{path}", host.to_ascii_lowercase()))
    }

    /// An AWS region name, `[a-z0-9-]{1,32}`.
    pub fn sso_region(v: &str) -> Result<(), String> {
        let ok = (1..=32).contains(&v.len())
            && v.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if ok {
            Ok(())
        } else {
            Err(format!(
                "must be an AWS region such as `eu-west-1`, got {}",
                shown(v)
            ))
        }
    }

    /// A session name, `[A-Za-z0-9_-]{1,64}`: it becomes an
    /// `[sso-session <name>]` header.
    pub fn session(v: &str) -> Result<(), String> {
        let ok = (1..=64).contains(&v.len())
            && v.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'));
        if ok {
            Ok(())
        } else {
            Err(format!(
                "must be 1 to 64 letters, digits, `_` or `-`, got {}",
                shown(v)
            ))
        }
    }

    /// An IAM role name, `[A-Za-z0-9_+=,.@-]{1,64}`.
    pub fn role(v: &str) -> Result<(), String> {
        let ok = (1..=64).contains(&v.len())
            && v.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b'_' | b'+' | b'=' | b',' | b'.' | b'@' | b'-')
            });
        if ok {
            Ok(())
        } else {
            Err(format!(
                "must be an IAM role name (1 to 64 letters, digits or `_+=,.@-`), got {}",
                shown(v)
            ))
        }
    }

    /// The CLI's file name in the tools: a plain name.
    pub fn bin(v: &str) -> Result<(), String> {
        let ok = !v.is_empty() && !v.contains('/') && !v.chars().any(char::is_control);
        if ok {
            Ok(())
        } else {
            Err(format!(
                "must be the CLI's file name in the tools, got {}",
                shown(v)
            ))
        }
    }

    /// A duration of at least a second.
    pub fn ttl(v: &str) -> Result<(), String> {
        match hcore::units::parse_duration(v) {
            Ok(d) if d.as_secs() >= 1 => Ok(()),
            Ok(_) => Err("must be at least 1s".to_owned()),
            Err(e) => Err(format!("{e:#}")),
        }
    }

    /// `v` quoted, control characters escaped, and cut at 64 characters.
    fn shown(v: &str) -> String {
        let cut: String = v.chars().take(64).collect();
        let more = if cut.len() < v.len() { "…" } else { "" };
        format!(
            "\"{}{more}\"",
            hplugin::credential::sign_in::escape_control(&cut)
        )
    }

    fn describe(c: char) -> String {
        if c.is_whitespace() {
            "whitespace".to_owned()
        } else if c.is_control() {
            "a control character".to_owned()
        } else if c.is_ascii() {
            format!("`{c}`")
        } else {
            "a non-ASCII character".to_owned()
        }
    }
}

impl SsoAccount {
    /// The config, decoded and checked, `start_url` normalised.
    pub fn from_config(config: &serde_json::Value) -> anyhow::Result<Self> {
        let mut cfg = Self::deserialize(config)
            .with_context(|| format!("decode the configuration of source `aws.{NAME}`"))?;
        let at = |key: &str, why: String| anyhow::anyhow!("source `aws.{NAME}`: `{key}` {why}");
        check::account_id(&cfg.account_id).map_err(|w| at("account_id", w))?;
        cfg.start_url = check::start_url(&cfg.start_url).map_err(|w| at("start_url", w))?;
        check::sso_region(&cfg.sso_region).map_err(|w| at("sso_region", w))?;
        check::session(&cfg.session).map_err(|w| at("session", w))?;
        if let Some(role) = &cfg.role {
            check::role(role).map_err(|w| at("role", w))?;
        }
        check::bin(&cfg.bin).map_err(|w| at("bin", w))?;
        if let Some(ttl) = &cfg.ttl {
            check::ttl(ttl).map_err(|w| at("ttl", w))?;
        }
        Ok(cfg)
    }

    /// The parts the state is keyed by: one sign-in per session, which many
    /// accounts share.
    pub fn decl(&self) -> SignInDecl {
        SignInDecl {
            state: vec![
                self.start_url.clone(),
                self.sso_region.clone(),
                self.session.clone(),
            ],
            pass_env: PASS_ENV.iter().map(|s| (*s).to_owned()).collect(),
            // The role is chosen per account: a login re-keys the credentials
            // of this account, and not those of other accounts on the session.
            scopes: vec![self.account_id.clone()],
        }
    }

    /// What the choice and the messages call it.
    pub fn subject(&self) -> String {
        format!("account {} at {}", self.account_id, self.start_url)
    }

    /// What the state is: the session every account declared with the same
    /// start URL, SSO region and session name shares.
    pub fn session_subject(&self) -> String {
        format!(
            "SSO session `{}` at {} ({})",
            self.session, self.start_url, self.sso_region
        )
    }

    /// Where the CLI keeps the session's SSO token, under the state: its
    /// file name is the SHA-1 of the session name.
    pub fn token_rel(&self) -> String {
        let key = hex::encode(sha1::Sha1::digest(self.session.as_bytes()));
        format!("home/.aws/sso/cache/{key}.json")
    }

    /// The scratch file `list-account-roles` reads its input from. The state
    /// lock serialises logins, so one name per account is enough.
    pub fn list_input_rel(&self) -> String {
        format!("tmp/list-account-roles-{}.json", self.account_id)
    }

    /// The generated AWS config: the session, and with `role` the account's
    /// profile `heph`. Every value went through [`check`].
    pub fn config_text(&self, role: Option<&str>) -> String {
        let mut text = format!(
            "[sso-session {}]\nsso_start_url = {}\nsso_region = {}\n\
             sso_registration_scopes = sso:account:access\n",
            self.session, self.start_url, self.sso_region
        );
        if let Some(role) = role {
            text.push_str(&format!(
                "\n[profile {PROFILE}]\nsso_session = {}\nsso_account_id = {}\n\
                 sso_role_name = {role}\n",
                self.session, self.account_id
            ));
        }
        text
    }

    /// Where `text` is kept: content-addressed, so it is written once and
    /// two declarations never race on one file.
    pub fn config_rel(text: &str) -> String {
        let digest = hex::encode(sha2::Sha256::digest(text.as_bytes()));
        format!("config/{}", digest.get(..16).unwrap_or(&digest))
    }

    /// `text` in the state, unless it is there already; its path relative
    /// to the state.
    async fn ensure_config(ctx: &dyn SourceContext, text: &str) -> anyhow::Result<String> {
        let rel = Self::config_rel(text);
        if ctx.state_read(&rel).await?.is_none() {
            ctx.state_write(&rel, text.as_bytes()).await?;
        }
        Ok(rel)
    }

    /// A CLI command: `bin` and `args`, with the CLI's HOME in the state and
    /// its config at `config_rel`.
    fn command(
        &self,
        ctx: &dyn SourceContext,
        config_rel: &str,
        args: &[&str],
        timeout: Duration,
    ) -> anyhow::Result<CommandRequest> {
        let state = ctx
            .state_dir()
            .ok_or_else(|| anyhow::anyhow!("source `aws.{NAME}`: the host gave no state"))?;
        let path = |rel: &str| {
            state
                .join(rel)
                .to_str()
                .map(str::to_owned)
                .ok_or_else(|| anyhow::anyhow!("the state directory's path is not UTF-8"))
        };
        let mut argv = vec![self.bin.clone()];
        argv.extend(args.iter().map(|a| (*a).to_owned()));
        Ok(CommandRequest {
            argv,
            env: vec![
                ("HOME".to_owned(), path("home")?),
                ("AWS_CONFIG_FILE".to_owned(), path(config_rel)?),
                // Never a pager, whatever the CLI decides stdout is.
                ("AWS_PAGER".to_owned(), String::new()),
            ],
            runner: None,
            timeout,
        })
    }

    /// The role acquire uses: the declared one, else the stored choice.
    async fn role(&self, ctx: &dyn SourceContext) -> anyhow::Result<Option<(String, ChoiceFrom)>> {
        if let Some(role) = &self.role {
            return Ok(Some((role.clone(), ChoiceFrom::Declared)));
        }
        let stored = ctx.choice(ROLE_CHOICE, &self.account_id).await?;
        Ok(stored.map(|r| (r, ChoiceFrom::Stored)))
    }

    fn no_role(&self) -> String {
        format!("no role chosen for account {}", self.account_id)
    }
}

/// The SSO token the CLI cached, as far as heph reads it. Its `Debug` holds
/// no byte of the token.
pub struct SsoToken {
    access_token: String,
    /// Unix seconds.
    pub expires_at: i64,
    /// It holds a refresh token, so the CLI renews it until the session ends.
    pub refreshable: bool,
    /// When the CLI's client registration ends, which ends refreshing.
    pub registration_expires_at: Option<i64>,
}

impl std::fmt::Debug for SsoToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SsoToken")
            .field("expires_at", &self.expires_at)
            .field("refreshable", &self.refreshable)
            .field("registration_expires_at", &self.registration_expires_at)
            .finish_non_exhaustive()
    }
}

/// Why a token file is not one heph reads. Names a key and never a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenUnreadable {
    NotJson,
    NoAccessToken,
    BadExpiresAt,
    BadRegistrationExpiresAt,
}

impl std::fmt::Display for TokenUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::NotJson => "it is not a JSON object",
            Self::NoAccessToken => "`accessToken` is not a non-empty string",
            Self::BadExpiresAt => "`expiresAt` is not a timestamp",
            Self::BadRegistrationExpiresAt => "`registrationExpiresAt` is not a timestamp",
        })
    }
}

impl std::error::Error for TokenUnreadable {}

impl SsoToken {
    /// Read the CLI's token file strictly: an access token and an expiry it
    /// can parse, or an error. A torn or foreign file is never a token.
    pub fn parse(bytes: &[u8]) -> Result<Self, TokenUnreadable> {
        let doc: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_e| TokenUnreadable::NotJson)?;
        let obj = doc.as_object().ok_or(TokenUnreadable::NotJson)?;
        let access_token = obj
            .get("accessToken")
            .and_then(serde_json::Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or(TokenUnreadable::NoAccessToken)?
            .to_owned();
        let expires_at = obj
            .get("expiresAt")
            .and_then(serde_json::Value::as_str)
            .and_then(parse_time)
            .ok_or(TokenUnreadable::BadExpiresAt)?;
        let registration_expires_at = match obj.get("registrationExpiresAt") {
            None | Some(serde_json::Value::Null) => None,
            Some(v) => Some(
                v.as_str()
                    .and_then(parse_time)
                    .ok_or(TokenUnreadable::BadRegistrationExpiresAt)?,
            ),
        };
        let refreshable = obj
            .get("refreshToken")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|t| !t.is_empty());
        Ok(Self {
            access_token,
            expires_at,
            refreshable,
            registration_expires_at,
        })
    }

    /// Whether the access token itself is good for `secs` more.
    fn fresh_for(&self, now: i64, secs: i64) -> bool {
        self.expires_at - now > secs
    }

    /// Whether the CLI can still get an access token from it: the token is
    /// good, or it can be refreshed.
    fn session_alive(&self, now: i64) -> bool {
        self.expires_at > now || self.renewable(now)
    }

    /// Whether the CLI can renew the access token now: it holds a refresh
    /// token, and the client registration it belongs to has not ended.
    fn renewable(&self, now: i64) -> bool {
        self.refreshable && self.registration_expires_at.is_none_or(|r| r > now)
    }
}

/// A timestamp as the CLI writes one: RFC 3339 (`…Z`, `…+00:00`), or the
/// older `…UTC` suffix.
fn parse_time(s: &str) -> Option<i64> {
    let normal = s.strip_suffix("UTC").map(|t| format!("{t}Z"));
    chrono::DateTime::parse_from_rfc3339(normal.as_deref().unwrap_or(s))
        .ok()
        .map(|t| t.timestamp())
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn rfc3339(secs: i64) -> Option<String> {
    hplugin::credential::kit::rfc3339(u64::try_from(secs).ok()?)
}

/// The roles `aws sso list-account-roles` printed: `roleList[].roleName`,
/// each a role name, sorted and deduplicated. Anything else is an error
/// naming the command; an empty list is an empty list.
pub fn parse_roles(stdout: &[u8]) -> anyhow::Result<Vec<String>> {
    const CMD: &str = "`aws sso list-account-roles`";
    let doc: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|_e| anyhow::anyhow!("{CMD} printed something that is not JSON"))?;
    let list = doc
        .get("roleList")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow::anyhow!("{CMD} printed no `roleList` array"))?;
    let mut roles = list
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let name = r
                .get("roleName")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    anyhow::anyhow!("{CMD}: `roleList[{i}].roleName` is not a string")
                })?;
            check::role(name).map_err(|w| anyhow::anyhow!("{CMD}: a role name {w}"))?;
            Ok(name.to_owned())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    roles.sort_unstable();
    roles.dedup();
    Ok(roles)
}

/// The material `aws configure export-credentials --format process`
/// printed: kind `aws`, expiring at `Expiration`, else after `ttl`. No error
/// quotes the output: it is the credential.
pub fn parse_process_credentials(stdout: &[u8], ttl: Option<&str>) -> anyhow::Result<Material> {
    const CMD: &str = "`aws configure export-credentials`";
    let doc: serde_json::Value = serde_json::from_slice(stdout)
        .map_err(|_e| anyhow::anyhow!("{CMD} printed something that is not JSON"))?;
    let field = |key: &str, required: bool| -> anyhow::Result<Option<String>> {
        match doc.get(key) {
            Some(serde_json::Value::String(v)) if !v.is_empty() => Ok(Some(v.clone())),
            None | Some(serde_json::Value::Null) if !required => Ok(None),
            _ => anyhow::bail!("{CMD}: `{key}` is not a non-empty string"),
        }
    };
    let mut fields = std::collections::BTreeMap::new();
    for (canonical, key, required) in [
        ("access_key_id", "AccessKeyId", true),
        ("secret_access_key", "SecretAccessKey", true),
        ("session_token", "SessionToken", false),
    ] {
        if let Some(v) = field(key, required)? {
            fields.insert(canonical.to_owned(), v);
        }
    }
    let mut material = Material {
        fields,
        ..Material::default()
    };
    match field("Expiration", false)? {
        Some(at) => {
            let at = parse_time(&at)
                .ok_or_else(|| anyhow::anyhow!("{CMD}: `Expiration` is not a timestamp"))?;
            material.expires_at = Some(u64::try_from(at).unwrap_or(0));
        }
        None => {
            if let Some(ttl) = ttl {
                let ttl = hcore::units::parse_duration(ttl).context("the source's `ttl`")?;
                let now = u64::try_from(now_secs()).unwrap_or(0);
                material.expires_at = Some(now.saturating_add(ttl.as_secs()));
                material.expiry_note = Some(ExpiryNote::Ttl);
            }
        }
    }
    Ok(material)
}

/// The `sso_account` credential source.
#[derive(Debug)]
pub struct SsoAccountSource {
    /// The plugin's configured name, for the messages that name the BUILD
    /// function.
    plugin: String,
}

impl SsoAccountSource {
    pub fn new(plugin: &str) -> Self {
        Self {
            plugin: plugin.to_owned(),
        }
    }

    fn function(&self) -> String {
        format!("heph.{}.{NAME}(...)", self.plugin)
    }

    /// Sign in to the session, unless its token is good for ten more minutes
    /// and `reauth` is false. Returns the token the session then has.
    async fn sign_in(
        &self,
        ctx: &dyn LoginContext,
        cfg: &SsoAccount,
        reauth: bool,
    ) -> anyhow::Result<SsoToken> {
        let token_rel = cfg.token_rel();
        if !reauth
            && let Some(current) = ctx
                .state_read(&token_rel)
                .await?
                .and_then(|b| SsoToken::parse(&b).ok())
                .filter(|t| t.fresh_for(now_secs(), FRESH_FOR_SECS))
        {
            return Ok(current);
        }
        let session_rel = SsoAccount::ensure_config(ctx, &cfg.config_text(None)).await?;
        let req = cfg.command(
            ctx,
            &session_rel,
            &[
                "sso",
                "login",
                "--sso-session",
                &cfg.session,
                "--use-device-code",
            ],
            LOGIN_TIMEOUT,
        )?;
        let shown = format!(
            "`{} sso login --sso-session {} --use-device-code`",
            cfg.bin, cfg.session
        );
        match ctx.run_interactive(req).await? {
            CommandExit::Code(0) => {}
            CommandExit::TimedOut(_) => anyhow::bail!(
                "{shown}: the sign-in was not completed within {} minutes",
                LOGIN_TIMEOUT.as_secs() / 60
            ),
            CommandExit::Signal(sig) => {
                anyhow::bail!("{shown} was interrupted (signal {sig}); the sign-in is cancelled")
            }
            CommandExit::Code(CLI_USAGE_EXIT) => anyhow::bail!(
                "{shown} refused its command line (exit {CLI_USAGE_EXIT}): `--use-device-code` \
                 needs aws CLI {MIN_CLI} or later; check the version the tool provides"
            ),
            CommandExit::Code(code) => anyhow::bail!("{shown} failed (exit {code})"),
        }
        // The CLI's role cache is keyed by role, account and session, not by
        // person. Without this clear, the CLI could serve the credentials of
        // whoever signed in before.
        // An acquire runs without the state's lock, so one that overlaps this
        // login can write the old identity back after the clear. This is a
        // deliberate limitation: a lock on every acquire would make each
        // build on this state wait for an interactive login.
        ctx.state_remove(ROLE_CACHE).await?;
        let token = ctx.state_read(&token_rel).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "{shown} succeeded but wrote no SSO token where heph reads it ({token_rel} in \
                 the state); aws CLI {MIN_CLI} or later is expected"
            )
        })?;
        SsoToken::parse(&token).map_err(|e| unreadable(e, &token_rel))
    }

    /// The account's roles, listed with the session's access token. The
    /// token reaches the CLI through a `0600` file in the state's `tmp/`,
    /// never argv, and the file is removed whatever the command did.
    async fn list_roles(
        &self,
        ctx: &dyn LoginContext,
        cfg: &SsoAccount,
        token: &SsoToken,
    ) -> anyhow::Result<Vec<String>> {
        let session_rel = SsoAccount::ensure_config(ctx, &cfg.config_text(None)).await?;
        let input_rel = cfg.list_input_rel();
        let input = serde_json::json!({
            "accessToken": token.access_token,
            "accountId": cfg.account_id,
        });
        ctx.state_write(&input_rel, input.to_string().as_bytes())
            .await?;
        let state = ctx
            .state_dir()
            .ok_or_else(|| anyhow::anyhow!("source `aws.{NAME}`: the host gave no state"))?;
        let input_path = state.join(&input_rel);
        let input_arg = format!(
            "file://{}",
            input_path
                .to_str()
                .ok_or_else(|| anyhow::anyhow!("the state directory's path is not UTF-8"))?
        );
        let req = cfg.command(
            ctx,
            &session_rel,
            &[
                "sso",
                "list-account-roles",
                "--cli-input-json",
                &input_arg,
                "--region",
                &cfg.sso_region,
                "--output",
                "json",
            ],
            COMMAND_TIMEOUT,
        );
        let out = match req {
            Ok(req) => ctx.run_command(req).await,
            Err(e) => Err(e),
        };
        let removed = ctx.state_remove(&input_rel).await;
        let out = out.with_context(|| {
            format!(
                "listing your roles in {} (`aws sso list-account-roles`)",
                cfg.subject()
            )
        })?;
        removed?;
        parse_roles(&out.stdout)
    }
}

fn unreadable(e: TokenUnreadable, rel: &str) -> anyhow::Error {
    anyhow::Error::new(e).context(format!(
        "cannot read the SSO token the aws CLI wrote ({rel} in the state); aws CLI {MIN_CLI} or \
         later is expected"
    ))
}

#[async_trait::async_trait]
impl CredentialSource for SsoAccountSource {
    fn name(&self) -> &str {
        NAME
    }

    async fn yields(
        &self,
        config: &serde_json::Value,
        _kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        SsoAccount::from_config(config)?;
        Ok(Yield::Fields(
            ["access_key_id", "secret_access_key", "session_token"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        ))
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg = SsoAccount::from_config(config)?;
        if let Some(reason) = ctx.resolves(&cfg.bin, None).await? {
            return Ok(ProbeOutcome::skip(reason));
        }
        let repairs = |reason: String| ProbeOutcome::Skip {
            reason,
            sign_in_repairs: true,
        };
        let token = ctx
            .state_read(&cfg.token_rel())
            .await?
            .and_then(|b| SsoToken::parse(&b).ok());
        let Some(token) = token else {
            return Ok(repairs("not signed in (no SSO token)".to_owned()));
        };
        if !token.session_alive(now_secs()) {
            let at = rfc3339(token.expires_at).unwrap_or_else(|| token.expires_at.to_string());
            return Ok(repairs(format!(
                "the SSO access token expired at {at} and cannot be renewed"
            )));
        }
        if cfg.role(ctx).await?.is_none() {
            return Ok(repairs(cfg.no_role()));
        }
        Ok(ProbeOutcome::Applies)
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg = SsoAccount::from_config(config)?;
        let Some((role, from)) = cfg.role(ctx).await? else {
            return Ok(Acquired::NeedsLogin {
                argv: Vec::new(),
                reason: Some(cfg.no_role()),
            });
        };
        let config_rel = SsoAccount::ensure_config(ctx, &cfg.config_text(Some(&role))).await?;
        let req = cfg.command(
            ctx,
            &config_rel,
            &[
                "configure",
                "export-credentials",
                "--profile",
                PROFILE,
                "--format",
                "process",
            ],
            COMMAND_TIMEOUT,
        )?;
        let out = ctx.run_command(req).await.with_context(|| {
            let mut what = format!("role {role} in {}", cfg.subject());
            if from == ChoiceFrom::Stored {
                what.push_str(&format!(
                    " (the role chosen at an earlier login; if it was removed, run `heph auth \
                     login --rechoose` for this credential, or set `role` on {})",
                    self.function()
                ));
            }
            what
        })?;
        Ok(Acquired::Material(parse_process_credentials(
            &out.stdout,
            cfg.ttl.as_deref(),
        )?))
    }

    fn sign_in(&self) -> Option<&dyn SignIn> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl SignIn for SsoAccountSource {
    async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
        Ok(SsoAccount::from_config(config)?.decl())
    }

    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &serde_json::Value,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        let cfg = SsoAccount::from_config(config)?;
        let token = self.sign_in(ctx, &cfg, req.reauth).await?;
        let chosen = match &cfg.role {
            Some(role) => Chosen {
                value: role.clone(),
                from: ChoiceFrom::Declared,
            },
            None => {
                let roles = self.list_roles(ctx, &cfg, &token).await?;
                anyhow::ensure!(
                    !roles.is_empty(),
                    "you have no role in {}: `aws sso list-account-roles` listed none; check \
                     `account_id`, or ask your administrator for access",
                    cfg.subject()
                );
                ctx.choose(ChoiceRequest {
                    id: ROLE_CHOICE.to_owned(),
                    scope: cfg.account_id.clone(),
                    subject: cfg.subject(),
                    options: roles,
                    hint: Some(format!("set `role = \"<role>\"` on {}", self.function())),
                })
                .await?
            }
        };
        SsoAccount::ensure_config(ctx, &cfg.config_text(Some(&chosen.value))).await?;
        Ok(SignInReport {
            subject: cfg.subject(),
            selections: vec![(ROLE_CHOICE.to_owned(), chosen)],
            // `expiresAt` is the access token's; the session's end is not
            // in the token file (see the module docs).
            session_expires: None,
            refreshable: token.renewable(now_secs()),
            token_expires: rfc3339(token.expires_at),
        })
    }

    async fn status(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus> {
        let cfg = SsoAccount::from_config(config)?;
        // As the probe reads it: a torn or foreign file is no token.
        let token = ctx
            .state_read(&cfg.token_rel())
            .await?
            .and_then(|b| SsoToken::parse(&b).ok());
        let now = now_secs();
        Ok(SignInStatus {
            subject: cfg.subject(),
            choices: vec![ChoiceSlot {
                id: ROLE_CHOICE.to_owned(),
                scope: cfg.account_id.clone(),
                declared: cfg.role.clone(),
            }],
            session: SessionStatus {
                subject: cfg.session_subject(),
                token_expires: token.as_ref().and_then(|t| rfc3339(t.expires_at)),
                session_expires: None,
                refreshable: token.as_ref().is_some_and(|t| t.renewable(now)),
            },
        })
    }
}

#[cfg(test)]
mod tests;
