//! A credential source that does in each op what its config tells it, and answers with what heph said.
//!
//! `asks` lists its questions, each with its arguments: `["env", "HOME"]`. `do` is what it does after
//! them. With `quiet` it answers without what heph said.

use super::presenter::Alone;
use super::{Last, after_it, heard, write};
use anyhow::Context as _;
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, ChoiceFrom, ChoiceRequest, ChoiceSlot, Chosen, CommandRequest, CredentialSource,
    EnvLookup, LoginContext, LoginRequest, MaterialKindDecl, ProbeOutcome, SessionStatus, SignIn,
    SignInDecl, SignInReport, SignInStatus, SourceContext, Yield,
};
use hplugin::diagnostic::{Diagnostic, Stage};
use hplugin::error::{CancelledError, Exit, ProcessFailed};
use serde_json::Value as Json;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

#[derive(Default)]
pub(super) struct Does {
    signs_in: bool,
    alone: Mutex<Option<Alone>>,
    /// The variables of the call that was told to keep them.
    kept: Kept,
}

type Kept = Mutex<Option<Arc<dyn EnvLookup>>>;

impl Does {
    pub(super) fn new(signs_in: bool) -> Self {
        Self {
            signs_in,
            ..Self::default()
        }
    }

    fn asks<'c>(&'c self, source: &'c dyn SourceContext) -> Asked<'c> {
        Asked {
            source,
            login: None,
            kept: &self.kept,
        }
    }
}

/// Whom it can ask during one call.
#[derive(Clone, Copy)]
struct Asked<'c> {
    source: &'c dyn SourceContext,
    login: Option<&'c dyn LoginContext>,
    kept: &'c Kept,
}

impl<'c> Asked<'c> {
    fn login(self) -> anyhow::Result<&'c dyn LoginContext> {
        self.login.context("this is no login")
    }
}

fn arg(question: &Json, at: usize) -> anyhow::Result<&str> {
    let arg = question[at].as_str();
    arg.with_context(|| format!("{question} has no text at {at}"))
}

/// The command that `question` names: `["run_command", "<program>", "<runner>", "<value of K>"]`. A
/// script in place of the program, `{"sh": ".."}`, has all the time it wants.
fn command(question: &Json) -> anyhow::Result<CommandRequest> {
    let (argv, timeout) = match question.pointer("/1/sh").and_then(Json::as_str) {
        Some(script) => (vec!["/bin/sh", "-c", script], Duration::from_secs(600)),
        None => (
            vec![arg(question, 1)?, "--now"],
            Duration::from_millis(1500),
        ),
    };
    let value = question[3].as_str().unwrap_or("v");
    Ok(CommandRequest {
        argv: argv.into_iter().map(str::to_owned).collect(),
        env: vec![("K".to_owned(), value.to_owned())],
        runner: question[2].as_str().map(str::to_owned),
        timeout,
    })
}

async fn ask(asked: Asked<'_>, question: &Json) -> anyhow::Result<String> {
    let ctx = asked.source;
    Ok(match arg(question, 0)? {
        "run_interactive" => {
            let command = command(question)?;
            format!("{:?}", asked.login()?.run_interactive(command).await?)
        }
        "choose" => {
            let choice = ChoiceRequest {
                id: arg(question, 1)?.to_owned(),
                scope: arg(question, 2)?.to_owned(),
                subject: "the account".to_owned(),
                options: vec!["ops".to_owned(), "dév".to_owned()],
                hint: question[3].as_str().map(str::to_owned),
            };
            format!("{:?}", asked.login()?.choose(choice).await?)
        }
        "root" => ctx.root().display().to_string(),
        "state_dir" => format!("{:?}", ctx.state_dir()),
        "kinds" => format!("{:?}", ctx.kinds()),
        "env" => format!("{:?}", ctx.env(arg(question, 1)?)),
        // Keeps the lookup of this call, and asks the one that an earlier call has kept.
        "keeps_env" => {
            let mut kept = asked.kept.lock().unwrap_or_else(PoisonError::into_inner);
            *kept = Some(ctx.env_lookup());
            "kept".to_owned()
        }
        "kept_env" => {
            let kept = asked.kept.lock().unwrap_or_else(PoisonError::into_inner);
            let kept = kept.as_ref().context("it has kept none")?;
            format!("{:?}", kept.get(arg(question, 1)?))
        }
        // This one waits for the other thread, inside its own poll.
        "env_elsewhere" => {
            let (env, name) = (ctx.env_lookup(), arg(question, 1)?.to_owned());
            let asks = std::thread::spawn(move || env.get(&name));
            let value = asks.join().ok().context("the other thread")?;
            format!("{value:?}")
        }
        "resolves" => {
            let found = ctx
                .resolves(arg(question, 1)?, question[2].as_str())
                .await?;
            format!("{found:?}")
        }
        "run_command" => {
            let command = command(question)?;
            tracing::debug!(?command, "it runs a command");
            let output = ctx.run_command(command).await?;
            tracing::debug!(?output, "its command has ended");
            String::from_utf8(output.stdout).context("its output")?
        }
        // Lets go of its command once its file is there, or after a moment without one, and goes on.
        "gives_up_on" => {
            let enough = async {
                let Ok(file) = arg(question, 4) else {
                    return tokio::time::sleep(Duration::from_millis(20)).await;
                };
                while !Path::new(file).exists() {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            };
            let gave_up = tokio::select! {
                _ = ctx.run_command(command(question)?) => false,
                () = enough => true,
            };
            gave_up.to_string()
        }
        "state_read" => format!("{:?}", ctx.state_read(arg(question, 1)?).await?),
        "state_write" => {
            let bytes = arg(question, 2)?.as_bytes();
            format!("{:?}", ctx.state_write(arg(question, 1)?, bytes).await?)
        }
        "state_remove" => format!("{:?}", ctx.state_remove(arg(question, 1)?).await?),
        "choice" => {
            let chosen = ctx.choice(arg(question, 1)?, arg(question, 2)?).await?;
            format!("{chosen:?}")
        }
        other => anyhow::bail!("it can't ask {other:?}"),
    })
}

/// Does what it is told, and says what heph answered, a line for each question.
async fn act(ctx: Option<Asked<'_>>, told: &Json) -> anyhow::Result<String> {
    // Written when the call is over, however it ends.
    let _last = told["file"].as_str().map(|file| Last(file.into(), "end"));
    if let Some(file) = told["begins"].as_str() {
        write(Path::new(file), "begun");
    }
    let asks: &[Json] = told["asks"].as_array().map_or(&[], Vec::as_slice);
    let mut said = Vec::new();
    if let Some(ctx) = ctx {
        if let Some(file) = told["after_it"].as_str() {
            let asks = asks.iter().map(|question| heard(ask(ctx, question)));
            after_it(Path::new(file), || asks.collect());
        } else if told["at_once"] == true {
            let all = asks.iter().map(|question| ask(ctx, question));
            said = futures::future::try_join_all(all).await?;
        } else {
            for question in asks {
                said.push(match ask(ctx, question).await {
                    // It goes on as if nothing had happened.
                    Err(why) if told["ignores"] == true => format!("{why:#}"),
                    answer => answer?,
                });
            }
        }
    }
    if told["quiet"] == true {
        // It keeps to itself what heph said, as a source does with a credential.
        said.clear();
    }
    match told["do"].as_str() {
        None => Ok(said.join("\n")),
        Some("panics") => panic!("a panic in a source"),
        Some("fails") => {
            let exited = ProcessFailed::new("exit status: 3", Some(Exit::Code(3)));
            // More than an error may have.
            let long = "x".repeat(usize::from(told["long"] == true) << 20);
            Err(anyhow::Error::new(exited).context(format!("asking the tool{long}")))
        }
        Some("points") => {
            let said = Diagnostic::new(Stage::Run, "no such account");
            let long = "x".repeat(usize::from(told["long"] == true) << 20);
            Err(anyhow::Error::new(said).context(format!("asking the tool{long}")))
        }
        Some("says_cancelled") => {
            Err(anyhow::Error::new(CancelledError).context("it says that it was cancelled"))
        }
        Some("waits") => std::future::pending().await,
        Some(other) => anyhow::bail!("it can't do {other:?}"),
    }
}

#[async_trait::async_trait]
impl CredentialSource for Does {
    fn name(&self) -> &str {
        "does"
    }

    /// The names under `yields`, or else those of the kinds.
    async fn yields(&self, config: &Json, kinds: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        act(None, config).await?;
        Ok(match config["yields"].as_array() {
            Some(names) => Yield::Files(
                names
                    .iter()
                    .filter_map(Json::as_str)
                    .map(str::to_owned)
                    .collect(),
            ),
            None if kinds.is_empty() => Yield::Deferred,
            None => Yield::Fields(kinds.iter().map(|kind| kind.name.clone()).collect()),
        })
    }

    /// It applies if it has nothing to say, or by its config.
    async fn probe(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<ProbeOutcome> {
        if config["applies"] == true {
            return Ok(ProbeOutcome::Applies);
        }
        let said = act(Some(self.asks(ctx)), config).await?;
        if said.is_empty() {
            return Ok(ProbeOutcome::Applies);
        }
        Ok(ProbeOutcome::Skip {
            reason: said,
            sign_in_repairs: config["repairs"] == true,
        })
    }

    async fn acquire(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<Acquired> {
        if config["alone"] == true {
            let alone = Alone::new().await?;
            *self.alone.lock().unwrap_or_else(PoisonError::into_inner) = Some(alone);
        }
        let said = act(Some(self.asks(ctx)), config).await?;
        if let Some(program) = config["needs_login"].as_str() {
            return Ok(Acquired::NeedsLogin {
                argv: vec![vec![program.to_owned(), "login".to_owned()]],
                reason: Some(said),
            });
        }
        let mut fields = BTreeMap::from([("token".to_owned(), said)]);
        for (name, value) in config["fields"].as_object().into_iter().flatten() {
            fields.insert(name.clone(), value.as_str().context("a field")?.to_owned());
        }
        let mut files = BTreeMap::new();
        if config["path"] == "no text" {
            // No message can hold it.
            files.insert("key".to_owned(), OsStr::from_bytes(b"/k\xff").into());
        }
        let material = Material {
            fields,
            files,
            expires_at: config["expires"].as_u64(),
            env_digest: config["digest"].as_str().map(str::to_owned),
            ..Material::default()
        };
        tracing::debug!(?material, "it obtained a credential");
        Ok(Acquired::Material(material))
    }

    fn sign_in(&self) -> Option<&dyn SignIn> {
        self.signs_in.then_some(self as &dyn SignIn)
    }

    /// Not with every config: only with one that names its `state`.
    async fn sign_in_decl(&self, config: &Json) -> anyhow::Result<Option<SignInDecl>> {
        match config["state"].is_null() {
            true => act(None, config).await.map(|_| None),
            false => self.decl(config).await.map(Some),
        }
    }
}

const ENDS: &str = "2026-09-08T15:41:00+00:00";

#[async_trait::async_trait]
impl SignIn for Does {
    async fn decl(&self, config: &Json) -> anyhow::Result<SignInDecl> {
        act(None, config).await?;
        Ok(SignInDecl {
            state: vec![arg(&config["state"], 0)?.to_owned(), String::new()],
            pass_env: vec!["HTTPS_PROXY".to_owned()],
            scopes: vec!["s".to_owned()],
        })
    }

    /// Reports what heph said, and what it wanted of the login.
    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &Json,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        let asked = Asked {
            login: Some(ctx),
            ..self.asks(ctx)
        };
        let subject = act(Some(asked), config).await?;
        let LoginRequest { reauth, rechoose } = req;
        let chosen = |id: &str, value: bool, from| {
            let value = value.to_string();
            (id.to_owned(), Chosen { value, from })
        };
        Ok(SignInReport {
            subject,
            selections: vec![
                chosen("reauth", reauth, ChoiceFrom::Declared),
                chosen("rechoose", rechoose, ChoiceFrom::Other),
            ],
            session_expires: Some(config["ends"].as_str().unwrap_or(ENDS).to_owned()),
            refreshable: true,
            token_expires: None,
        })
    }

    async fn status(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<SignInStatus> {
        let subject = act(Some(self.asks(ctx)), config).await?;
        Ok(SignInStatus {
            subject,
            choices: vec![ChoiceSlot {
                id: "role".to_owned(),
                scope: "s".to_owned(),
                declared: Some("ops".to_owned()),
            }],
            session: SessionStatus {
                subject: "the portal".to_owned(),
                token_expires: Some(ENDS.to_owned()),
                session_expires: None,
                refreshable: false,
            },
        })
    }
}
