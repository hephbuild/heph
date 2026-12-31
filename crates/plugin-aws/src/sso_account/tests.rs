#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use hplugin::credential::source::{ChoiceUnavailable, CommandOutput, EnvLookup, HostRefusal};
use parking_lot::Mutex;
use serde_json::json;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

const ACCOUNT: &str = "123456789012";
const URL: &str = "https://acme.awsapps.com/start";
const ACCESS_TOKEN: &str = "ACCESS-TOKEN-SECRET";

fn config(extra: serde_json::Value) -> serde_json::Value {
    let mut c = json!({
        "account_id": ACCOUNT,
        "start_url": URL,
        "sso_region": "eu-west-1",
        "session": "heph",
        "bin": "aws",
    });
    if let (Some(c), Some(extra)) = (c.as_object_mut(), extra.as_object()) {
        for (k, v) in extra {
            c.insert(k.clone(), v.clone());
        }
    }
    c
}

fn cfg(extra: serde_json::Value) -> SsoAccount {
    SsoAccount::from_config(&config(extra)).expect("a valid config")
}

/// A token file as the CLI writes one, expiring `in_secs` from now.
fn token_file(in_secs: i64, refresh: bool) -> Vec<u8> {
    let at = |s: i64| {
        chrono::DateTime::from_timestamp(now_secs() + s, 0)
            .expect("time")
            .format("%Y-%m-%dT%H:%M:%SZ")
            .to_string()
    };
    let mut doc = json!({
        "startUrl": URL,
        "region": "eu-west-1",
        "accessToken": ACCESS_TOKEN,
        "expiresAt": at(in_secs),
        "clientId": "cid",
        "clientSecret": "csecret",
        "registrationExpiresAt": at(90 * 86_400),
    });
    if refresh && let Some(o) = doc.as_object_mut() {
        o.insert("refreshToken".into(), json!("REFRESH"));
    }
    doc.to_string().into_bytes()
}

const EXPORT_OK: &str = r#"{"Version": 1, "AccessKeyId": "AKIA", "SecretAccessKey": "sk",
  "SessionToken": "st", "Expiration": "2099-01-01T00:00:00+00:00"}"#;

/// A host and an aws CLI, in memory. The state is a map, and `sso login`
/// writes `login_token` to the token file. `list-account-roles` and
/// `export-credentials` answer what the test set. `choose` follows the host's
/// policy for the cases these tests need.
struct Fake {
    state: Mutex<BTreeMap<String, Vec<u8>>>,
    stored: Mutex<BTreeMap<String, String>>,
    commands: Mutex<Vec<CommandRequest>>,
    interactive: Mutex<Vec<CommandRequest>>,
    chooses: Mutex<Vec<ChoiceRequest>>,
    /// What `list-account-roles` read from its input file.
    list_input: Mutex<Option<Vec<u8>>>,
    login_exit: Mutex<CommandExit>,
    login_token: Mutex<Option<Vec<u8>>>,
    token_rel: String,
    roles_out: Mutex<Result<String, String>>,
    export_out: Mutex<Result<String, String>>,
    answer: Mutex<Option<String>>,
    missing_bin: Mutex<Option<String>>,
}

impl Fake {
    fn new(cfg: &SsoAccount) -> Self {
        Self {
            state: Mutex::default(),
            stored: Mutex::default(),
            commands: Mutex::default(),
            interactive: Mutex::default(),
            chooses: Mutex::default(),
            list_input: Mutex::default(),
            login_exit: Mutex::new(CommandExit::Code(0)),
            login_token: Mutex::new(Some(token_file(3600, true))),
            token_rel: cfg.token_rel(),
            roles_out: Mutex::new(Ok(r#"{"roleList": [{"roleName": "Developer",
                "accountId": "123456789012"}]}"#
                .to_owned())),
            export_out: Mutex::new(Ok(EXPORT_OK.to_owned())),
            answer: Mutex::default(),
            missing_bin: Mutex::default(),
        }
    }

    fn signed_in(self, token: Vec<u8>) -> Self {
        self.state.lock().insert(self.token_rel.clone(), token);
        self
    }

    fn with_roles(self, roles: &[&str]) -> Self {
        let list: Vec<serde_json::Value> = roles
            .iter()
            .map(|r| json!({"roleName": r, "accountId": ACCOUNT}))
            .collect();
        *self.roles_out.lock() = Ok(json!({ "roleList": list }).to_string());
        self
    }

    fn file(&self, rel: &str) -> Option<String> {
        self.state
            .lock()
            .get(rel)
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }

    /// Every argv and env value any command was given.
    fn everything_passed(&self) -> String {
        let mut out = String::new();
        for req in self
            .commands
            .lock()
            .iter()
            .chain(self.interactive.lock().iter())
        {
            out.push_str(&req.argv.join(" "));
            for (k, v) in &req.env {
                out.push_str(&format!(" {k}={v}"));
            }
            out.push('\n');
        }
        out
    }

    fn verbs(&self) -> Vec<String> {
        self.commands
            .lock()
            .iter()
            .chain(self.interactive.lock().iter())
            .map(|r| r.argv.get(1..3).unwrap_or_default().join(" "))
            .collect()
    }
}

fn state_root() -> &'static Path {
    Path::new("/state")
}

#[async_trait::async_trait]
impl SourceContext for Fake {
    fn root(&self) -> &Path {
        Path::new("/ws")
    }
    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        Arc::new(|_: &str| None)
    }
    fn kinds(&self) -> &[MaterialKindDecl] {
        &[]
    }
    async fn resolves(
        &self,
        program: &str,
        _runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        Ok(self
            .missing_bin
            .lock()
            .clone()
            .map(|why| format!("{program}: {why}")))
    }
    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        self.commands.lock().push(req.clone());
        let verb = req.argv.get(1..3).unwrap_or_default().join(" ");
        let out = match verb.as_str() {
            "sso list-account-roles" => {
                let input = req
                    .argv
                    .iter()
                    .find_map(|a| a.strip_prefix("file:///state/"))
                    .and_then(|rel| self.state.lock().get(rel).cloned());
                *self.list_input.lock() = input;
                self.roles_out.lock().clone()
            }
            "configure export-credentials" => self.export_out.lock().clone(),
            other => Err(format!("unexpected command {other}")),
        };
        out.map(|s| CommandOutput {
            stdout: s.into_bytes(),
        })
        .map_err(|e| anyhow::anyhow!("command failed: {e}"))
    }
    fn state_dir(&self) -> Option<&Path> {
        Some(state_root())
    }
    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        Ok(self.state.lock().get(rel).cloned())
    }
    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.state.lock().insert(rel.to_owned(), bytes.to_vec());
        Ok(())
    }
    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        let prefix = format!("{rel}/");
        self.state
            .lock()
            .retain(|k, _| k != rel && !k.starts_with(&prefix));
        Ok(())
    }
    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        Ok(self.stored.lock().get(&format!("{id}/{scope}")).cloned())
    }
}

#[async_trait::async_trait]
impl LoginContext for Fake {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        self.interactive.lock().push(req);
        let exit = *self.login_exit.lock();
        if exit.success()
            && let Some(token) = self.login_token.lock().clone()
        {
            self.state.lock().insert(self.token_rel.clone(), token);
        }
        Ok(exit)
    }
    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        self.chooses.lock().push(req.clone());
        let chosen = match (req.options.as_slice(), self.answer.lock().clone()) {
            ([only], _) => Chosen {
                value: only.clone(),
                from: ChoiceFrom::Only,
            },
            (_, Some(value)) => Chosen {
                value,
                from: ChoiceFrom::Prompt,
            },
            (options, None) => {
                return Err(HostRefusal::ChoiceUnavailable(ChoiceUnavailable {
                    addr: "//auth:aws".into(),
                    subject: req.subject.clone(),
                    id: req.id.clone(),
                    options: options.to_vec(),
                    var: format!("HEPH_AWS_ROLE_{}", req.scope),
                    hint: req.hint.clone(),
                })
                .into());
            }
        };
        self.stored
            .lock()
            .insert(format!("{}/{}", req.id, req.scope), chosen.value.clone());
        Ok(chosen)
    }
}

/// The source as heph has it, over the plugin interface. The host's state, a
/// token and an error have all crossed that interface when a test sees them.
fn source() -> Arc<dyn CredentialSource> {
    let mut sources = crate::linked_tests::linked().sources;
    sources.pop().expect("the plugin's one source")
}

async fn login(
    fake: &Fake,
    config: &serde_json::Value,
    reauth: bool,
) -> anyhow::Result<SignInReport> {
    let source = source();
    let sign_in = source.sign_in().expect("a sign-in");
    sign_in
        .login(
            fake,
            config,
            LoginRequest {
                reauth,
                rechoose: false,
            },
        )
        .await
}

async fn acquire(fake: &Fake, config: &serde_json::Value) -> anyhow::Result<Acquired> {
    source().acquire(fake, config).await
}

async fn probe(fake: &Fake, config: &serde_json::Value) -> anyhow::Result<ProbeOutcome> {
    source().probe(fake, config).await
}

#[test]
fn sso_account_validates_args() {
    let long = format!("https://acme.awsapps.com/{}", "a".repeat(8 * 1024));
    let table: &[(&str, serde_json::Value, &str)] = &[
        ("account_id", json!("1234567890123"), "12-digit"),
        ("account_id", json!("12345678901a"), "12-digit"),
        (
            "start_url",
            json!("http://acme.awsapps.com/start"),
            "https://",
        ),
        ("start_url", json!("https://acme.awsapps.com/st[art"), "`[`"),
        ("start_url", json!("https://acme.awsapps.com/st]art"), "`]`"),
        (
            "start_url",
            json!("https://acme.awsapps.com/start;x"),
            "`;`",
        ),
        (
            "start_url",
            json!("https://acme.awsapps.com/start?x=1"),
            "`?`",
        ),
        (
            "start_url",
            json!("https://acme.awsapps.com/#/start"),
            "trailing `#/`",
        ),
        (
            "start_url",
            json!("https://user@acme.awsapps.com/start"),
            "user name",
        ),
        ("start_url", json!(long), "at most 2048"),
        (
            "start_url",
            json!("https://acme.awsapps.com/start\r\n[x]"),
            "whitespace",
        ),
        (
            "start_url",
            json!("https://acme.awsapps.com/st art"),
            "whitespace",
        ),
        (
            "start_url",
            json!("https://acmé.awsapps.com/start"),
            "non-ASCII",
        ),
        ("start_url", json!("https:///start"), "host"),
        ("sso_region", json!("EU-WEST-1"), "region"),
        ("sso_region", json!("eu west"), "region"),
        ("session", json!("a b"), "letters"),
        ("session", json!("x]\n[profile y"), "letters"),
        ("role", json!("Dev\nsso_role_name = Admin"), "IAM role name"),
        ("role", json!(""), "IAM role name"),
        ("bin", json!("/usr/bin/aws"), "file name"),
        ("ttl", json!("soon"), "duration"),
    ];
    for (key, value, want) in table {
        let mut c = config(json!({}));
        c[*key] = value.clone();
        let err = SsoAccount::from_config(&c)
            .map(|_| ())
            .expect_err(&format!("{key} = {value} must be refused"));
        let msg = format!("{err:#}");
        assert!(msg.contains(&format!("`{key}`")), "{key}: {msg}");
        assert!(
            msg.contains(want),
            "{key} = {value}: want {want:?} in {msg}"
        );
        assert!(!msg.contains('\n'), "{key}: the message escapes: {msg}");
    }
    let mut unknown = config(json!({}));
    unknown["region"] = json!("eu-west-1");
    let msg = format!(
        "{:#}",
        SsoAccount::from_config(&unknown).expect_err("no `region`")
    );
    assert!(msg.contains("region"), "{msg}");
}

#[test]
fn sso_account_start_url_normalised() {
    for spelled in [
        "https://acme.awsapps.com/start",
        "https://acme.awsapps.com/start/",
        "https://acme.awsapps.com/start#/",
        "https://acme.awsapps.com/start/#/",
        "HTTPS://ACME.awsapps.com/start",
    ] {
        let c = cfg(json!({ "start_url": spelled }));
        assert_eq!(c.start_url, URL, "{spelled}");
        assert_eq!(c.decl().state, [URL, "eu-west-1", "heph"], "{spelled}");
    }
    // The path keeps its case: it is the directory's alias.
    assert_eq!(
        check::start_url("https://d-123.awsapps.com/Start").as_deref(),
        Ok("https://d-123.awsapps.com/Start")
    );
}

#[test]
fn sso_account_decl_keys_the_session_and_passes_transport() {
    let d = cfg(json!({"role": "Dev"})).decl();
    // The account and the role are not the state: one sign-in serves them.
    assert_eq!(d.state, [URL, "eu-west-1", "heph"]);
    // The account is its choice scope: a login re-keys this account only.
    let c = cfg(json!({"role": "Dev"}));
    assert_eq!(d.scopes, std::slice::from_ref(&c.account_id));
    for name in ["HTTPS_PROXY", "https_proxy", "NO_PROXY", "AWS_CA_BUNDLE"] {
        assert!(d.pass_env.iter().any(|n| n == name), "{name}");
    }
    assert!(!d.pass_env.iter().any(|n| n.starts_with("AWS_PROFILE")));
}

#[test]
fn sso_account_config_content_addressed() {
    let c = cfg(json!({}));
    let with_role = c.config_text(Some("Developer"));
    assert_eq!(
        with_role,
        "[sso-session heph]\n\
         sso_start_url = https://acme.awsapps.com/start\n\
         sso_region = eu-west-1\n\
         sso_registration_scopes = sso:account:access\n\
         \n\
         [profile heph]\n\
         sso_session = heph\n\
         sso_account_id = 123456789012\n\
         sso_role_name = Developer\n"
    );
    let session_only = c.config_text(None);
    assert!(with_role.starts_with(&session_only));
    let rel = SsoAccount::config_rel(&with_role);
    assert_eq!(
        rel,
        SsoAccount::config_rel(&c.config_text(Some("Developer")))
    );
    assert_ne!(rel, SsoAccount::config_rel(&c.config_text(Some("Admin"))));
    assert_ne!(rel, SsoAccount::config_rel(&session_only));
    assert_eq!(rel.len(), "config/".len() + 16);
    // The CLI's token file name: the SHA-1 hex of the session name
    // (botocore `SSOTokenLoader._generate_cache_key`).
    assert_eq!(
        c.token_rel(),
        "home/.aws/sso/cache/39f307a29c1bcb154f32e14670a56e0208beefa7.json"
    );
}

#[test]
fn sso_account_token_file_strict() {
    let good = token_file(3600, true);
    let t = SsoToken::parse(&good).expect("the CLI's own file");
    assert!(t.refreshable);
    assert!(
        !format!("{t:?}").contains(ACCESS_TOKEN),
        "Debug holds no token"
    );
    let older = br#"{"accessToken": "t", "expiresAt": "2099-01-01T00:00:00UTC"}"#;
    assert!(SsoToken::parse(older).is_ok_and(|t| !t.refreshable));
    let table: &[(&[u8], TokenUnreadable)] = &[
        (b"", TokenUnreadable::NotJson),
        (br#"{"accessToken": "t", "expiresAt": "#, TokenUnreadable::NotJson),
        (b"[]", TokenUnreadable::NotJson),
        (b"null", TokenUnreadable::NotJson),
        (br#"{"expiresAt": "2099-01-01T00:00:00Z"}"#, TokenUnreadable::NoAccessToken),
        (br#"{"accessToken": "", "expiresAt": "2099-01-01T00:00:00Z"}"#, TokenUnreadable::NoAccessToken),
        (br#"{"accessToken": 5, "expiresAt": "2099-01-01T00:00:00Z"}"#, TokenUnreadable::NoAccessToken),
        (br#"{"accessToken": "t"}"#, TokenUnreadable::BadExpiresAt),
        (br#"{"accessToken": "t", "expiresAt": "tomorrow"}"#, TokenUnreadable::BadExpiresAt),
        (br#"{"accessToken": "t", "expiresAt": 1700000000}"#, TokenUnreadable::BadExpiresAt),
        (
            br#"{"accessToken": "t", "expiresAt": "2099-01-01T00:00:00Z", "registrationExpiresAt": "x"}"#,
            TokenUnreadable::BadRegistrationExpiresAt,
        ),
    ];
    for (bytes, want) in table {
        let got = SsoToken::parse(bytes).map(|_| ()).expect_err("refused");
        assert_eq!(got, *want, "{}", String::from_utf8_lossy(bytes));
    }
}

/// An unreadable token is never read as "no roles": login fails naming the
/// file, and never lists.
#[tokio::test]
async fn sso_account_unreadable_token_fails_login_not_zero_roles() -> anyhow::Result<()> {
    let c = config(json!({}));
    let fake = Fake::new(&cfg(json!({})));
    *fake.login_token.lock() = Some(br#"{"accessToken": "t", "expiresAt": "#.to_vec());
    let err = login(&fake, &c, false).await.expect_err("torn token");
    let msg = format!("{err:#}");
    assert!(msg.contains("cannot read the SSO token"), "{msg}");
    assert!(!msg.contains("no role"), "{msg}");
    assert!(!fake.verbs().iter().any(|v| v == "sso list-account-roles"));
    // And a sign-in that wrote none says so.
    let fake = Fake::new(&cfg(json!({})));
    *fake.login_token.lock() = None;
    let msg = format!("{:#}", login(&fake, &c, false).await.expect_err("no token"));
    assert!(msg.contains("wrote no SSO token"), "{msg}");
    Ok(())
}

#[tokio::test]
async fn sso_account_one_role_chosen() -> anyhow::Result<()> {
    let c = config(json!({}));
    let fake = Fake::new(&cfg(json!({})));
    let report = login(&fake, &c, false).await?;
    assert_eq!(report.subject, format!("account {ACCOUNT} at {URL}"));
    assert_eq!(
        report.selections,
        [(
            "role".to_owned(),
            Chosen {
                value: "Developer".into(),
                from: ChoiceFrom::Only
            }
        )]
    );
    assert!(report.refreshable);
    // `expiresAt` is the access token's expiry, not the session's end.
    assert!(report.token_expires.is_some());
    assert_eq!(report.session_expires, None);
    assert_eq!(
        fake.verbs(),
        ["sso list-account-roles", "sso login"],
        "lists (a command) and signs in (interactive)"
    );
    let login_req = fake.interactive.lock()[0].clone();
    assert_eq!(
        login_req.argv,
        [
            "aws",
            "sso",
            "login",
            "--sso-session",
            "heph",
            "--use-device-code"
        ]
    );
    let env: BTreeMap<_, _> = login_req.env.into_iter().collect();
    assert_eq!(env["HOME"], "/state/home");
    assert!(env["AWS_CONFIG_FILE"].starts_with("/state/config/"));
    // The account's config is written, so acquire finds it.
    let account_config = cfg(json!({})).config_text(Some("Developer"));
    assert_eq!(
        fake.file(&SsoAccount::config_rel(&account_config))
            .as_deref(),
        Some(account_config.as_str())
    );
    Ok(())
}

#[tokio::test]
async fn sso_account_many_roles_choose() -> anyhow::Result<()> {
    let c = config(json!({}));
    let fake = Fake::new(&cfg(json!({}))).with_roles(&["ReadOnly", "Admin", "Developer"]);
    *fake.answer.lock() = Some("Developer".into());
    let report = login(&fake, &c, false).await?;
    let asked = fake.chooses.lock()[0].clone();
    assert_eq!(asked.id, "role");
    assert_eq!(asked.scope, ACCOUNT);
    assert_eq!(asked.subject, format!("account {ACCOUNT} at {URL}"));
    assert_eq!(asked.options, ["Admin", "Developer", "ReadOnly"], "sorted");
    assert_eq!(
        asked.hint.as_deref(),
        Some("set `role = \"<role>\"` on heph.aws.sso_account(...)")
    );
    assert_eq!(report.selections[0].1.from, ChoiceFrom::Prompt);

    // No terminal: the host's refusal ends the login, typed.
    let fake = Fake::new(&cfg(json!({}))).with_roles(&["Admin", "Developer"]);
    let err = login(&fake, &c, false).await.expect_err("no terminal");
    let refusal = err
        .downcast_ref::<HostRefusal>()
        .expect("the host's refusal, unwrapped");
    assert!(
        matches!(refusal, HostRefusal::ChoiceUnavailable(u) if u.var == "HEPH_AWS_ROLE_123456789012")
    );
    Ok(())
}

#[tokio::test]
async fn sso_account_zero_roles_message() -> anyhow::Result<()> {
    let c = config(json!({}));
    let fake = Fake::new(&cfg(json!({}))).with_roles(&[]);
    let msg = format!("{:#}", login(&fake, &c, false).await.expect_err("no roles"));
    assert!(
        msg.contains(&format!("you have no role in account {ACCOUNT}")),
        "{msg}"
    );
    assert!(fake.chooses.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn sso_account_explicit_role_skips_list() -> anyhow::Result<()> {
    let c = config(json!({"role": "Admin"}));
    let fake = Fake::new(&cfg(json!({})));
    let report = login(&fake, &c, false).await?;
    assert_eq!(report.selections[0].1.from, ChoiceFrom::Declared);
    assert_eq!(fake.verbs(), ["sso login"]);
    assert!(fake.chooses.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn sso_account_token_never_in_argv() -> anyhow::Result<()> {
    let c = config(json!({}));
    let fake = Fake::new(&cfg(json!({})));
    login(&fake, &c, false).await?;
    let passed = fake.everything_passed();
    assert!(!passed.contains(ACCESS_TOKEN), "{passed}");
    let input: serde_json::Value =
        serde_json::from_slice(&fake.list_input.lock().clone().expect("the input file"))?;
    assert_eq!(
        input,
        json!({"accessToken": ACCESS_TOKEN, "accountId": ACCOUNT})
    );
    let list = fake.commands.lock()[0].argv.clone();
    assert_eq!(
        list,
        [
            "aws",
            "sso",
            "list-account-roles",
            "--cli-input-json",
            "file:///state/tmp/list-account-roles-123456789012.json",
            "--region",
            "eu-west-1",
            "--output",
            "json"
        ]
    );
    assert!(
        !fake.state.lock().keys().any(|k| k.starts_with("tmp/")),
        "the input file is removed"
    );
    Ok(())
}

#[tokio::test]
async fn sso_account_list_roles_nonzero_non_json_missing_rolelist() -> anyhow::Result<()> {
    let c = config(json!({}));
    for (out, want) in [
        (
            Err("AccessDenied".to_owned()),
            "listing your roles in account",
        ),
        (Ok("not json".to_owned()), "not JSON"),
        (Ok(r#"{"roles": []}"#.to_owned()), "no `roleList` array"),
        (Ok(r#"{"roleList": {}}"#.to_owned()), "no `roleList` array"),
        (
            Ok(r#"{"roleList": [{"roleName": 5}]}"#.to_owned()),
            "roleName` is not a string",
        ),
        (
            Ok(r#"{"roleList": [{"roleName": "a\u001b[2Jb"}]}"#.to_owned()),
            "a role name must be an IAM role name",
        ),
    ] {
        let fake = Fake::new(&cfg(json!({})));
        *fake.roles_out.lock() = out.clone();
        let msg = format!("{:#}", login(&fake, &c, false).await.expect_err("refused"));
        assert!(msg.contains(want), "{out:?}: {msg}");
        assert!(!msg.contains('\x1b'), "escaped: {msg}");
        assert!(!fake.state.lock().keys().any(|k| k.starts_with("tmp/")));
    }
    Ok(())
}

#[tokio::test]
async fn sso_account_sso_login_nonzero() -> anyhow::Result<()> {
    let c = config(json!({}));
    for (exit, want) in [
        (CommandExit::Code(1), "failed (exit 1)"),
        (CommandExit::Code(252), "aws CLI 2.22.0 or later"),
        (CommandExit::Signal(2), "interrupted"),
        (
            CommandExit::TimedOut(Duration::from_secs(900)),
            "not completed within 15 minutes",
        ),
    ] {
        let fake = Fake::new(&cfg(json!({})));
        *fake.login_exit.lock() = exit;
        let msg = format!("{:#}", login(&fake, &c, false).await.expect_err("failed"));
        assert!(msg.contains(want), "{exit:?}: {msg}");
        assert!(
            msg.contains("aws sso login --sso-session heph --use-device-code"),
            "{msg}"
        );
        assert_eq!(
            fake.verbs(),
            ["sso login"],
            "nothing after a failed sign-in"
        );
    }
    Ok(())
}

/// A token good for more than ten minutes is not signed in again, and the
/// CLI's role cache is kept; a sign-in (a near expiry, or `reauth`) clears
/// it.
#[tokio::test]
async fn sso_account_relogin_clears_cli_role_cache() -> anyhow::Result<()> {
    let c = config(json!({"role": "Admin"}));
    let cached = format!("{ROLE_CACHE}/abc.json");
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, true));
    fake.state.lock().insert(cached.clone(), b"{}".to_vec());
    login(&fake, &c, false).await?;
    assert!(fake.interactive.lock().is_empty(), "a fresh token is used");
    assert!(fake.file(&cached).is_some(), "kept without a sign-in");

    login(&fake, &c, true).await?;
    assert_eq!(fake.interactive.lock().len(), 1, "reauth signs in");
    assert!(fake.file(&cached).is_none(), "cleared after a sign-in");

    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(5 * 60, true));
    fake.state.lock().insert(cached.clone(), b"{}".to_vec());
    login(&fake, &c, false).await?;
    assert_eq!(
        fake.interactive.lock().len(),
        1,
        "five minutes left signs in"
    );
    assert!(fake.file(&cached).is_none());
    Ok(())
}

/// `status` runs no command. It reports this account, its role (declared or
/// not), and the shared session as the token file has it. The access token's
/// `expiresAt` is the token's expiry and never the session's end, which the
/// file does not hold. The token is renewable only with a refresh token and a
/// client registration that has not ended.
#[tokio::test]
async fn sso_account_status_reports_the_token_not_a_session_end() -> anyhow::Result<()> {
    async fn status(fake: &Fake, config: &serde_json::Value) -> anyhow::Result<SignInStatus> {
        let source = source();
        let sign_in = source.sign_in().expect("a sign-in");
        sign_in.status(fake, config).await
    }
    let c = config(json!({}));
    // An access token past its expiry, with a refresh token and a client
    // registration that has not ended. Fixed times: the expiry is read, not
    // computed.
    let past_token = json!({
        "startUrl": URL,
        "region": "eu-west-1",
        "accessToken": ACCESS_TOKEN,
        "expiresAt": "2001-06-01T12:00:00Z",
        "refreshToken": "REFRESH",
        "clientId": "cid",
        "clientSecret": "csecret",
        "registrationExpiresAt": "2999-01-01T00:00:00Z",
    });
    let fake = Fake::new(&cfg(json!({}))).signed_in(past_token.to_string().into_bytes());
    let s = status(&fake, &c).await?;
    assert_eq!(s.subject, format!("account {ACCOUNT} at {URL}"));
    assert_eq!(
        s.choices,
        [ChoiceSlot {
            id: "role".into(),
            scope: ACCOUNT.into(),
            declared: None,
        }]
    );
    assert_eq!(
        s.session.subject,
        format!("SSO session `heph` at {URL} (eu-west-1)")
    );
    assert_eq!(
        s.session.token_expires.as_deref(),
        Some("2001-06-01T12:00:00+00:00")
    );
    assert_eq!(s.session.session_expires, None);
    assert!(s.session.refreshable);
    assert!(fake.verbs().is_empty(), "{:?}", fake.verbs());

    // A declared role is the declaration's, not a stored choice.
    let s = status(&fake, &config(json!({"role": "Dev"}))).await?;
    assert_eq!(s.choices[0].declared.as_deref(), Some("Dev"));

    // No refresh token, or a client registration that ended: not renewable.
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, false));
    assert!(!status(&fake, &c).await?.session.refreshable);
    let ended = json!({
        "accessToken": ACCESS_TOKEN,
        "expiresAt": "2001-01-01T00:00:00Z",
        "refreshToken": "REFRESH",
        "registrationExpiresAt": "2001-01-02T00:00:00Z",
    });
    let fake = Fake::new(&cfg(json!({}))).signed_in(ended.to_string().into_bytes());
    let s = status(&fake, &c).await?;
    assert!(!s.session.refreshable);
    assert_eq!(
        s.session.token_expires.as_deref(),
        Some("2001-01-01T00:00:00+00:00")
    );
    assert_eq!(s.session.session_expires, None);

    // No token file: nothing to report of the session but what it is.
    let fake = Fake::new(&cfg(json!({})));
    let s = status(&fake, &c).await?;
    assert_eq!(s.session.token_expires, None);
    assert!(!s.session.refreshable);

    // Neither a torn file nor a foreign one is a token: no expiry is reported
    // from them, and nothing is renewable. A torn file is a write cut short.
    // The foreign one is the client registration's: it has an `expiresAt` and
    // a refresh token, but no access token.
    let torn = br#"{"accessToken": "t", "expiresAt": "2099-01-01T00:00:00Z", "refreshTo"#;
    let foreign = json!({
        "clientId": "cid",
        "clientSecret": "csecret",
        "expiresAt": "2099-01-01T00:00:00Z",
        "refreshToken": "REFRESH",
    });
    for (what, bytes) in [
        ("torn", torn.to_vec()),
        ("foreign", foreign.to_string().into_bytes()),
    ] {
        let fake = Fake::new(&cfg(json!({}))).signed_in(bytes);
        let s = status(&fake, &c).await?;
        assert_eq!(s.session.token_expires, None, "{what}");
        assert!(!s.session.refreshable, "{what}");
        assert_eq!(s.subject, format!("account {ACCOUNT} at {URL}"), "{what}");
    }
    Ok(())
}

#[tokio::test]
async fn sso_account_probe_reasons_distinct() -> anyhow::Result<()> {
    let c = config(json!({}));
    let skip = |o: ProbeOutcome| match o {
        ProbeOutcome::Skip {
            reason,
            sign_in_repairs,
        } => (reason, sign_in_repairs),
        ProbeOutcome::Applies => ("applies".to_owned(), false),
    };
    let fake = Fake::new(&cfg(json!({})));
    *fake.missing_bin.lock() = Some("not provided by the tools".into());
    let (why, repairs) = skip(probe(&fake, &c).await?);
    assert!(
        why.contains("not provided by the tools") && !repairs,
        "{why}"
    );

    let fake = Fake::new(&cfg(json!({})));
    assert_eq!(
        skip(probe(&fake, &c).await?),
        ("not signed in (no SSO token)".to_owned(), true)
    );
    let fake = Fake::new(&cfg(json!({}))).signed_in(b"{\"accessToken\": ".to_vec());
    assert_eq!(
        skip(probe(&fake, &c).await?).0,
        "not signed in (no SSO token)"
    );

    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(-60, false));
    let (why, repairs) = skip(probe(&fake, &c).await?);
    assert!(
        why.starts_with("the SSO access token expired at ")
            && why.ends_with(" and cannot be renewed")
            && repairs,
        "{why}"
    );
    // An expired access token the CLI can refresh is still a session.
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(-60, true));
    assert_eq!(
        skip(probe(&fake, &c).await?),
        (format!("no role chosen for account {ACCOUNT}"), true)
    );
    fake.stored
        .lock()
        .insert(format!("role/{ACCOUNT}"), "Dev".into());
    assert_eq!(probe(&fake, &c).await?, ProbeOutcome::Applies);
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, true));
    assert_eq!(
        probe(&fake, &config(json!({"role": "Dev"}))).await?,
        ProbeOutcome::Applies
    );
    Ok(())
}

#[tokio::test]
async fn sso_account_no_role_acquire_needs_login() -> anyhow::Result<()> {
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, true));
    match acquire(&fake, &config(json!({}))).await? {
        Acquired::NeedsLogin { argv, reason } => {
            assert!(argv.is_empty());
            assert_eq!(
                reason,
                Some(format!("no role chosen for account {ACCOUNT}"))
            );
        }
        Acquired::Material(_) => panic!("material with no role"),
    }
    assert!(fake.commands.lock().is_empty());
    Ok(())
}

#[tokio::test]
async fn sso_account_acquire_exports_the_profile() -> anyhow::Result<()> {
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, true));
    fake.stored
        .lock()
        .insert(format!("role/{ACCOUNT}"), "Developer".into());
    let Acquired::Material(m) = acquire(&fake, &config(json!({}))).await? else {
        panic!("needs login")
    };
    assert_eq!(m.fields["access_key_id"], "AKIA");
    assert_eq!(m.fields["secret_access_key"], "sk");
    assert_eq!(m.fields["session_token"], "st");
    assert_eq!(m.expires_at, Some(4_070_908_800));
    let req = fake.commands.lock()[0].clone();
    assert_eq!(
        req.argv,
        [
            "aws",
            "configure",
            "export-credentials",
            "--profile",
            "heph",
            "--format",
            "process"
        ]
    );
    let env: BTreeMap<_, _> = req.env.into_iter().collect();
    assert_eq!(env["HOME"], "/state/home");
    let rel = env["AWS_CONFIG_FILE"]
        .strip_prefix("/state/")
        .expect("the config is in the state");
    assert!(
        fake.file(rel)
            .is_some_and(|t| t.contains("sso_role_name = Developer")),
        "acquire writes the account's config when it is missing"
    );
    Ok(())
}

/// The refresh token and the access token of the SSO session never become
/// material, because heph's credential store writes material to disk. The
/// material is the role credentials that the export printed. An allowlist of
/// keys selects them, even when the export also prints a refresh token.
#[tokio::test]
async fn sso_account_material_never_holds_the_sso_refresh_token() -> anyhow::Result<()> {
    let fake = Fake::new(&cfg(json!({}))).signed_in(token_file(3600, true));
    *fake.export_out.lock() = Ok(r#"{"Version": 1, "AccessKeyId": "AKIA",
  "SecretAccessKey": "sk", "SessionToken": "st", "refreshToken": "REFRESH",
  "RefreshToken": "REFRESH", "Expiration": "2099-01-01T00:00:00+00:00"}"#
        .to_owned());
    let Acquired::Material(m) = acquire(&fake, &config(json!({"role": "Dev"}))).await? else {
        panic!("needs login")
    };
    assert_eq!(
        m.fields.keys().map(String::as_str).collect::<Vec<_>>(),
        ["access_key_id", "secret_access_key", "session_token"]
    );
    assert!(m.files.is_empty(), "{:?}", m.files.keys());
    for (k, v) in &m.fields {
        assert!(!v.contains("REFRESH"), "{k} holds the refresh token");
        assert!(!v.contains(ACCESS_TOKEN), "{k} holds the SSO access token");
    }
    Ok(())
}

#[tokio::test]
async fn sso_account_export_malformed() -> anyhow::Result<()> {
    let c = config(json!({"role": "Dev"}));
    for (out, want) in [
        ("SECRET-not-json", "not JSON"),
        (r#"{"SecretAccessKey": "SECRET"}"#, "`AccessKeyId` is not"),
        (
            r#"{"AccessKeyId": 5, "SecretAccessKey": "SECRET"}"#,
            "`AccessKeyId` is not",
        ),
        (
            r#"{"AccessKeyId": "A", "SecretAccessKey": "SECRET", "Expiration": "SECRET"}"#,
            "`Expiration` is not a timestamp",
        ),
    ] {
        let fake = Fake::new(&cfg(json!({})));
        *fake.export_out.lock() = Ok(out.to_owned());
        let msg = format!("{:#}", acquire(&fake, &c).await.expect_err("malformed"));
        assert!(msg.contains(want), "{out}: {msg}");
        assert!(msg.contains("aws configure export-credentials"), "{msg}");
        assert!(!msg.contains("SECRET"), "never quotes the output: {msg}");
    }
    Ok(())
}

#[tokio::test]
async fn sso_account_expiration_absent_uses_ttl() -> anyhow::Result<()> {
    let fake = Fake::new(&cfg(json!({})));
    *fake.export_out.lock() =
        Ok(r#"{"Version": 1, "AccessKeyId": "A", "SecretAccessKey": "S"}"#.to_owned());
    let Acquired::Material(m) =
        acquire(&fake, &config(json!({"role": "Dev", "ttl": "30m"}))).await?
    else {
        panic!("needs login")
    };
    let now = u64::try_from(now_secs())?;
    let at = m.expires_at.expect("the ttl fills it in");
    assert!((now + 1790..=now + 1810).contains(&at), "{at} vs {now}");
    assert_eq!(m.expiry_note, Some(ExpiryNote::Ttl));
    assert!(!m.fields.contains_key("session_token"));
    // Without a ttl, no expiry.
    let Acquired::Material(m) = acquire(&fake, &config(json!({"role": "Dev"}))).await? else {
        panic!("needs login")
    };
    assert_eq!(m.expires_at, None);
    Ok(())
}

#[tokio::test]
async fn sso_account_acquire_with_revoked_stored_role_names_rechoose() -> anyhow::Result<()> {
    let fake = Fake::new(&cfg(json!({})));
    fake.stored
        .lock()
        .insert(format!("role/{ACCOUNT}"), "Gone".into());
    *fake.export_out.lock() = Err("ForbiddenException".into());
    let msg = format!(
        "{:#}",
        acquire(&fake, &config(json!({})))
            .await
            .expect_err("revoked")
    );
    assert!(
        msg.contains(&format!("role Gone in account {ACCOUNT}")),
        "{msg}"
    );
    assert!(msg.contains("heph auth login --rechoose"), "{msg}");
    // A declared role has nothing to rechoose.
    let msg = format!(
        "{:#}",
        acquire(&fake, &config(json!({"role": "Gone"})))
            .await
            .expect_err("revoked")
    );
    assert!(!msg.contains("--rechoose"), "{msg}");
    Ok(())
}

#[tokio::test]
async fn sso_account_yields_kind_aws_fields() -> anyhow::Result<()> {
    let y = source().yields(&config(json!({})), &[]).await?;
    assert_eq!(
        y,
        Yield::Fields(
            ["access_key_id", "secret_access_key", "session_token"]
                .into_iter()
                .map(str::to_owned)
                .collect()
        )
    );
    source()
        .yields(&json!({}), &[])
        .await
        .expect_err("an empty config is refused");
    Ok(())
}
