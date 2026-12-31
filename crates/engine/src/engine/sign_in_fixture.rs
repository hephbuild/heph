//! A credential source that signs in itself, for tests, and a scripted
//! [`LoginTerminal`]. The source has what a vendor's source would have, with no
//! vendor in it: a session shared by accounts, a per-account choice and an
//! optional CLI.
//!
//! Register it with [`plugin`] as plugin `fake`; a declaration names it as
//! `{"kind": "fake.account", "config": {...}}`. Its config:
//! - `session` (string): the state's one part; accounts naming the same
//!   session share one sign-in.
//! - `account` (string, `[a-z0-9]`): the choice's scope, and the one scope
//!   its sign-in declares.
//! - `ask_scope` (string, optional): the scope `login` chooses in and
//!   `acquire` reads the role in instead, as a source asking outside what it
//!   declared would.
//! - `roles` (list of strings): the options of the `role` choice.
//! - `pass_env` (list of strings): passed through to its commands.
//! - `cli` (string, optional): a program run as `<cli> login` by `login`
//!   (interactive) and `<cli> acquire` by `acquire`, with
//!   `HOME=<state>/home`; a non-zero exit fails either.
//! - `role` (string, optional): the declaration's own answer to `role`, so
//!   no choice is asked (`ChoiceFrom::Declared`).
//! - `fail_after_choice` (bool): `login` fails once the role is stored.
//! - `swallow_refusal` (bool): `login` ignores a refused `choose`.
//!
//! Its token is `home/token` in the state, written by a login as
//! `tok-<n>` (the `n`th login of the [`Control`]), so a test sees which
//! login minted the material it is served.

use crate::engine::PluginParts;
use crate::engine::credential_state::{Answer, ChoicePrompt, Hold, LoginTerminal};
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, ChoiceFrom, ChoiceRequest, ChoiceSlot, Chosen, CommandRequest, CredentialSource,
    LoginContext, LoginRequest, MaterialKindDecl, ProbeOutcome, SessionStatus, SignIn, SignInDecl,
    SignInReport, SignInStatus, SourceContext, Yield,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// What a test watches and steers.
#[derive(Debug, Default)]
pub struct Control {
    /// Times the source was asked what its sign-in is.
    pub decls: AtomicUsize,
    /// The source fails to say what its sign-in is.
    pub decl_fails: std::sync::atomic::AtomicBool,
    /// Logins entered.
    pub logins: AtomicUsize,
    /// What each login was asked, in order.
    pub requests: parking_lot::Mutex<Vec<LoginRequest>>,
    /// Acquires run.
    pub acquires: AtomicUsize,
    /// Told each time a login has written its scratch file and is about to
    /// wait on [`hold`](Self::hold), when one is set.
    pub entered: tokio::sync::Notify,
    /// When set, a login waits for a permit here after writing its scratch
    /// file and before its choice.
    pub hold: parking_lot::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Every login fails once its role is stored, as the config's
    /// `fail_after_choice` does for one declaration.
    pub fail_after_choice: std::sync::atomic::AtomicBool,
    /// Every acquire hands back material that expired in 1970, as a CLI
    /// serving its cached token does once its session cannot renew it. A
    /// login that re-authenticates clears it, unless
    /// [`lapse_survives_reauth`](Self::lapse_survives_reauth).
    pub lapsed: std::sync::atomic::AtomicBool,
    /// A re-authenticating login leaves [`lapsed`](Self::lapsed) set: a
    /// session the sign-in does not repair.
    pub lapse_survives_reauth: std::sync::atomic::AtomicBool,
    /// When the session's access token expires (RFC 3339), as a login's
    /// report and `status` say it; unknown when unset.
    pub token_expires: parking_lot::Mutex<Option<String>>,
    /// The session's tool cannot renew its token on use: a login's report
    /// and `status` say `refreshable: false`.
    pub not_refreshable: std::sync::atomic::AtomicBool,
    /// `status` fails, as a state whose files cannot be read does.
    pub status_fails: std::sync::atomic::AtomicBool,
    /// Told each time a probe of [`probe_hold`](Self::probe_hold)'s account
    /// is about to wait on it.
    pub probe_entered: tokio::sync::Notify,
    /// When set to `(account, permits)`, a probe of that account waits for
    /// a permit first and uses it up: one permit lets one probe through. A
    /// sign-in's re-check probes once per round, so a test pauses each
    /// round here.
    pub probe_hold: parking_lot::Mutex<Option<(String, Arc<tokio::sync::Semaphore>)>>,
}

impl Control {
    fn refreshable(&self) -> bool {
        !self.not_refreshable.load(Ordering::SeqCst)
    }
}

/// The declaration's own `role`, when it names one.
fn declared_role(config: &serde_json::Value) -> Option<String> {
    config
        .get("role")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// The scope the role is asked and read in: `ask_scope`, else the account.
fn role_scope<'a>(config: &'a serde_json::Value, account: &'a str) -> &'a str {
    config
        .get("ask_scope")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(account)
}

/// Plugin `fake`, serving component `fake.account`.
pub fn plugin(control: Arc<Control>) -> PluginParts {
    PluginParts::default().with_sources(vec![source(control)])
}

/// The source alone (local name `account`), for a test that serves it
/// another way (across the plugin seam).
pub fn source(control: Arc<Control>) -> Arc<dyn CredentialSource> {
    Arc::new(FakeAccount { control })
}

struct FakeAccount {
    control: Arc<Control>,
}

fn text<'c>(config: &'c serde_json::Value, key: &str) -> anyhow::Result<&'c str> {
    config
        .get(key)
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| anyhow::anyhow!("fake.account: `{key}` is required"))
}

fn flag(config: &serde_json::Value, key: &str) -> bool {
    config
        .get(key)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

fn strings(config: &serde_json::Value, key: &str) -> Vec<String> {
    config
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|v| {
            v.iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// `<cli> <verb>` with the CLI's HOME in the state.
fn cli_request(
    ctx: &dyn SourceContext,
    config: &serde_json::Value,
    verb: &str,
) -> anyhow::Result<Option<CommandRequest>> {
    let Some(cli) = config.get("cli").and_then(serde_json::Value::as_str) else {
        return Ok(None);
    };
    let state = ctx
        .state_dir()
        .ok_or_else(|| anyhow::anyhow!("fake.account: no state"))?;
    let home = state
        .join("home")
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("fake.account: state path is not UTF-8"))?
        .to_owned();
    Ok(Some(CommandRequest {
        argv: vec![cli.to_owned(), verb.to_owned()],
        env: vec![("HOME".to_owned(), home)],
        runner: None,
        timeout: Duration::from_secs(60),
    }))
}

#[async_trait::async_trait]
impl CredentialSource for FakeAccount {
    fn name(&self) -> &str {
        "account"
    }

    async fn yields(
        &self,
        _config: &serde_json::Value,
        _kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        Ok(Yield::Fields(
            ["token", "role"].into_iter().map(str::to_owned).collect(),
        ))
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let hold = self.control.probe_hold.lock().clone();
        if let Some((account, hold)) = hold
            && text(config, "account")? == account
        {
            self.control.probe_entered.notify_one();
            hold.acquire().await?.forget();
        }
        Ok(match ctx.state_read("home/token").await? {
            Some(_) => ProbeOutcome::Applies,
            None => ProbeOutcome::Skip {
                reason: "no session token".to_owned(),
                sign_in_repairs: true,
            },
        })
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        self.control.acquires.fetch_add(1, Ordering::SeqCst);
        let account = text(config, "account")?;
        let Some(token) = ctx.state_read("home/token").await? else {
            return Ok(Acquired::NeedsLogin {
                argv: Vec::new(),
                reason: Some("no session token".to_owned()),
            });
        };
        let role = match declared_role(config) {
            Some(role) => Some(role),
            None => ctx.choice("role", role_scope(config, account)).await?,
        };
        let Some(role) = role else {
            return Ok(Acquired::NeedsLogin {
                argv: Vec::new(),
                reason: Some(format!("no role chosen for account {account}")),
            });
        };
        if let Some(req) = cli_request(ctx, config, "acquire")? {
            ctx.run_command(req).await?;
        }
        let expires = if self.control.lapsed.load(Ordering::SeqCst) {
            1
        } else {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                + 3600
        };
        Ok(Acquired::Material(Material {
            fields: [
                (
                    "token".to_owned(),
                    String::from_utf8_lossy(&token).into_owned(),
                ),
                ("role".to_owned(), role),
            ]
            .into_iter()
            .collect(),
            expires_at: Some(expires),
            ..Material::default()
        }))
    }

    fn sign_in(&self) -> Option<&dyn SignIn> {
        Some(self)
    }
}

#[async_trait::async_trait]
impl SignIn for FakeAccount {
    async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
        self.control.decls.fetch_add(1, Ordering::SeqCst);
        anyhow::ensure!(
            !self.control.decl_fails.load(Ordering::SeqCst),
            "fake.account: no answer now"
        );
        Ok(SignInDecl {
            state: vec![text(config, "session")?.to_owned()],
            pass_env: strings(config, "pass_env"),
            scopes: vec![text(config, "account")?.to_owned()],
        })
    }

    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &serde_json::Value,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        let n = self.control.logins.fetch_add(1, Ordering::SeqCst) + 1;
        self.control.requests.lock().push(req);
        let account = text(config, "account")?;
        if let Some(cli) = cli_request(ctx, config, "login")? {
            let exit = ctx.run_interactive(cli).await?;
            anyhow::ensure!(
                exit.success(),
                "fake.account: the CLI's login ended {exit:?}"
            );
        }
        // What a vendor's flow keeps in its scratch while it lists roles.
        ctx.state_write("tmp/scratch-token", b"scratch").await?;
        let hold = self.control.hold.lock().clone();
        if let Some(hold) = hold {
            self.control.entered.notify_one();
            let _permit = hold.acquire().await?;
        }
        if req.reauth || ctx.state_read("home/token").await?.is_none() {
            ctx.state_write("home/token", format!("tok-{n}").as_bytes())
                .await?;
        }
        if req.reauth && !self.control.lapse_survives_reauth.load(Ordering::SeqCst) {
            self.control.lapsed.store(false, Ordering::SeqCst);
        }
        let chosen = match declared_role(config) {
            Some(value) => Ok(Chosen {
                value,
                from: ChoiceFrom::Declared,
            }),
            None => {
                ctx.choose(ChoiceRequest {
                    id: "role".to_owned(),
                    scope: role_scope(config, account).to_owned(),
                    subject: format!("account {account}"),
                    options: strings(config, "roles"),
                    hint: Some("set `role` on the declaration".to_owned()),
                })
                .await
            }
        };
        let chosen = match chosen {
            // No source should ignore the host's refusal. When one does, the
            // host still ends the login with that refusal.
            Err(_) if flag(config, "swallow_refusal") => Chosen {
                value: "swallowed".to_owned(),
                from: ChoiceFrom::Declared,
            },
            other => other?,
        };
        if self.control.fail_after_choice.load(Ordering::SeqCst)
            || flag(config, "fail_after_choice")
        {
            anyhow::bail!("fake.account: listing failed after the choice");
        }
        Ok(SignInReport {
            subject: format!("account {account}"),
            selections: vec![("role".to_owned(), chosen)],
            session_expires: None,
            refreshable: self.control.refreshable(),
            token_expires: self.control.token_expires.lock().clone(),
        })
    }

    async fn status(
        &self,
        _ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus> {
        anyhow::ensure!(
            !self.control.status_fails.load(Ordering::SeqCst),
            "fake.account: the session file is torn"
        );
        let account = text(config, "account")?;
        Ok(SignInStatus {
            subject: format!("account {account}"),
            choices: vec![ChoiceSlot {
                id: "role".to_owned(),
                scope: account.to_owned(),
                declared: declared_role(config),
            }],
            session: SessionStatus {
                subject: format!("session {}", text(config, "session")?),
                token_expires: self.control.token_expires.lock().clone(),
                session_expires: None,
                refreshable: self.control.refreshable(),
            },
        })
    }
}

/// A terminal a test scripts: whether it is one, the lines it answers (in
/// order; none left blocks forever, as a human who never types), and what
/// it was told.
#[derive(Debug, Default)]
pub struct ScriptedTerminal {
    pub tty: bool,
    pub answers: parking_lot::Mutex<VecDeque<String>>,
    pub notices: parking_lot::Mutex<Vec<String>>,
    pub holds: parking_lot::Mutex<Vec<Hold>>,
    /// Holds not yet given back (each `hold`'s guard not yet dropped).
    pub held: Arc<AtomicUsize>,
    /// Told when an `ask` finds no answer left and blocks.
    pub asking: tokio::sync::Notify,
}

/// What [`ScriptedTerminal::hold`] returns: the hold, given back on drop.
struct HoldGuard(Arc<AtomicUsize>);

impl Drop for HoldGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ScriptedTerminal {
    /// A terminal answering `answers` in order.
    pub fn tty(answers: &[&str]) -> Self {
        Self {
            tty: true,
            answers: parking_lot::Mutex::new(answers.iter().map(|a| (*a).to_owned()).collect()),
            ..Self::default()
        }
    }

    /// No terminal at all.
    pub fn none() -> Self {
        Self::default()
    }
}

#[async_trait::async_trait]
impl LoginTerminal for ScriptedTerminal {
    fn is_terminal(&self) -> bool {
        self.tty
    }

    async fn hold(&self, why: Hold) -> Box<dyn Send> {
        self.holds.lock().push(why);
        self.held.fetch_add(1, Ordering::SeqCst);
        Box::new(HoldGuard(Arc::clone(&self.held)))
    }

    async fn ask(&self, _prompt: ChoicePrompt) -> anyhow::Result<Answer> {
        let next = self.answers.lock().pop_front();
        match next {
            Some(line) => Ok(Answer::Line(line)),
            None => {
                self.asking.notify_one();
                std::future::pending().await
            }
        }
    }

    fn notice(&self, line: &str) {
        self.notices.lock().push(line.to_owned());
    }
}
