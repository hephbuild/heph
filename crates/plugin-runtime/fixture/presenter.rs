//! A credential presenter with every ability, which does in each op what it is told: in the op's config,
//! or for a merge in the value of the first entry, as JSON.

use super::{Last, write};
use anyhow::Context as _;
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, Claim, ConfigSection, CredentialPresenter, EnvName,
    HelperField, HelperFieldType, ListenerDecl, MergeRequest, Merged, PresentRequest,
    PresenterDecl, Rendered, RespondRequest, ServeRequest, ServeResponse,
};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionCaller};
use serde_json::Value as Json;
use std::net::TcpListener;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};

pub(super) struct Acts {
    functions: Arc<dyn FunctionCaller>,
    alone: Mutex<Option<Alone>>,
}

/// Has a listener and is no helper. Its setting `realm` is the first word of what it answers, before
/// the token. It has no `check` of its own, and reads `one` where it says which fields it reads.
pub(super) struct Listens;

/// As an author reads a config: an error of serde's quotes what is wrong.
#[derive(serde::Deserialize)]
struct ListensConfig {
    #[expect(dead_code, reason = "only read")]
    one: Option<One>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
enum One {
    A,
    B,
}

#[async_trait::async_trait]
impl CredentialPresenter for Listens {
    fn name(&self) -> &str {
        "listens"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: ["LISTENS_AT", "LISTENS_SECRET"]
                .map(|name| EnvName::Exact(name.to_owned()))
                .into(),
            accepts: vec![accepted("token")],
            helper_fields: vec![
                HelperField::new("realm", HelperFieldType::String),
                HelperField::new("flag", HelperFieldType::Bool),
                HelperField::new("number", HelperFieldType::Int),
                HelperField::new("texts", HelperFieldType::Strings),
                HelperField::new("one", HelperFieldType::OneOf(vec!["a".into(), "b".into()])),
            ],
            listener: Some(ListenerDecl {
                headers: vec!["secret".to_owned()],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        let at = req.listener.as_ref().context("no listener")?;
        let env = [
            ("LISTENS_AT".to_owned(), at.address.clone()),
            ("LISTENS_SECRET".to_owned(), at.secret.clone()),
        ];
        Ok(Rendered {
            env: env.into(),
            ..Default::default()
        })
    }

    async fn requires(&self, config: &Json) -> anyhow::Result<Vec<AcceptedField>> {
        let _read: ListensConfig = serde_json::from_value(config.clone())?;
        Ok(self.declaration().accepts)
    }

    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        anyhow::ensure!(req.headers.get("secret") == Some(&req.secret), "a stranger");
        Ok(Admission::Admit)
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        let realm = req.config.get("realm").and_then(Json::as_str);
        let realm = realm.context("no realm")?;
        let material = req.material.as_ref().context("no material")?;
        let token = material.fields.get("token").context("no token")?;
        Ok(ServeResponse {
            status: 200,
            headers: Vec::new(),
            body: format!("{realm} {token}").into_bytes(),
        })
    }
}

/// The library has its threads once, for all its plugins: two of them that each keep all but one would
/// keep all.
static ONE_ALONE: Semaphore = Semaphore::const_new(1);

/// Keeps every thread of the library busy but one, until it is dropped.
pub(super) struct Alone {
    #[expect(dead_code, reason = "its drop lets the threads go")]
    threads: Vec<Sender<()>>,
    // After the threads.
    _only: SemaphorePermit<'static>,
}

impl Alone {
    /// Keeps the caller's thread too until it is done, so that one is left. The others are taken from
    /// outside the runtime: what one of its threads spawns, that thread may keep for itself.
    pub(super) async fn new() -> anyhow::Result<Self> {
        let _only = ONE_ALONE.acquire().await?;
        let runtime = tokio::runtime::Handle::current();
        let take_all = move || {
            let others = (1..runtime.metrics().num_workers()).map(|_| {
                let (keeps, goes) = channel();
                let (busy, is_busy) = channel::<()>();
                runtime.spawn(async move {
                    drop(busy);
                    // It ends when the other half is dropped.
                    while goes.recv().is_ok() {}
                });
                let _taken = is_busy.recv();
                keeps
            });
            others.collect()
        };
        let threads = std::thread::spawn(take_all).join();
        let threads =
            threads.map_err(|_shown| anyhow::anyhow!("a panic as it took the threads"))?;
        Ok(Self { threads, _only })
    }
}

/// What a call may have open while it works.
struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        // It may have ended by itself.
        drop(self.0.kill());
        drop(self.0.wait());
    }
}

struct Listed(std::path::PathBuf);

impl Drop for Listed {
    fn drop(&mut self) {
        drop(std::fs::remove_file(&self.0));
    }
}

impl Acts {
    pub(super) fn new(functions: Arc<dyn FunctionCaller>) -> Self {
        Self {
            functions,
            alone: Mutex::default(),
        }
    }

    async fn call(&self, name: &str, op: &str) -> anyhow::Result<FnOutcome> {
        let ctx = FnCallContext {
            pkg: op,
            root: Path::new("/workspace"),
        };
        self.functions
            .call("x", name, &ctx, FnArgs::default())
            .await
    }

    /// Does in `op` what it is told.
    async fn act(&self, op: &str, told: &Json) -> anyhow::Result<()> {
        match told["do"].as_str() {
            None => {}
            Some("keeps_threads") => {
                let alone = Alone::new().await?;
                *self.alone.lock().unwrap_or_else(PoisonError::into_inner) = Some(alone);
            }
            Some("asks") => drop(self.call("asked", op).await?),
            Some("panics") => panic!("a panic in a presenter"),
            Some("panics_later") => {
                tokio::time::sleep(Duration::from_millis(1)).await;
                panic!("a panic in a presenter")
            }
            Some("fails") => anyhow::bail!("no such tool"),
            // Holds a port, a socket, a file and a process, says so in the file `held`, and never answers.
            Some("waits") => {
                let dir = Path::new(told["dir"].as_str().context("no dir")?);
                let _last = Last(dir.join("ended"), "end");
                let port = TcpListener::bind(("127.0.0.1", 0)).context("a port")?;
                let socket = Listed(dir.join("socket"));
                let _socket = UnixListener::bind(&socket.0).context("a socket")?;
                let file = Listed(dir.join("file"));
                std::fs::write(&file.0, "").context("a file")?;
                let helper = Command::new("/bin/sh")
                    .args(["-c", "exec sleep 600"])
                    .stdin(Stdio::null())
                    .spawn();
                let helper = Helper(helper.context("a process")?);
                let at = port.local_addr().context("the port")?.port();
                write(&dir.join("held"), &format!("{at} {}", helper.0.id()));
                let _outcome = self.call("asked", op).await?;
                std::future::pending().await
            }
            Some(other) => anyhow::bail!("it can't do {other:?}"),
        }
        Ok(())
    }
}

fn accepted(name: &str) -> AcceptedField {
    AcceptedField {
        name: name.to_owned(),
        spellings: vec![name.to_owned()],
        required: false,
        hint: None,
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for Acts {
    fn name(&self) -> &str {
        "acts"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            env: ["TOKEN", "MERGED"]
                .map(|name| EnvName::Exact(name.to_owned()))
                .into(),
            files: vec!["rendered".to_owned()],
            config_keys: vec!["told".to_owned(), "token".to_owned()],
            merged_files: vec!["merged".to_owned()],
            shims: vec!["tool".to_owned()],
            credential_shims: vec!["own".to_owned()],
            accepts: vec![accepted("token"), accepted("user")],
            helper_fields: vec![
                HelperField::new("do", HelperFieldType::String),
                HelperField::new("dir", HelperFieldType::String),
                HelperField::new("shims", HelperFieldType::Strings),
            ],
            responds: true,
            reads_request: true,
            listener: Some(ListenerDecl {
                headers: vec!["h".to_owned()],
                body: true,
                unreachable_hint: String::new(),
            }),
            ..Default::default()
        }
    }

    /// The shims are what its config says under `shims`.
    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        self.act("present", &req.config).await?;
        let field = |name: &str| req.material.fields.get(name).cloned().unwrap_or_default();
        let listed = req.config.get("shims").and_then(Json::as_array);
        let shims = listed.into_iter().flatten().filter_map(Json::as_str);
        Ok(Rendered {
            env: [("TOKEN".to_owned(), field("token"))].into(),
            files: [("rendered".to_owned(), field("user").into_bytes())].into(),
            shims: shims.map(str::to_owned).collect(),
            sections: vec![ConfigSection {
                claims: vec![req.credential.clone()],
                entries: vec![
                    ("told".to_owned(), "{}".to_owned()),
                    ("token".to_owned(), field("token")),
                ],
            }],
            ..Default::default()
        })
    }

    async fn requires(&self, config: &Json) -> anyhow::Result<Vec<AcceptedField>> {
        self.act("requires", config).await?;
        Ok(Vec::new())
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        self.act("check", &req.config).await?;
        Ok(Vec::new())
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        let sections = req.parts.iter().flat_map(|part| &part.sections);
        let mut entries = sections.flat_map(|section| &section.entries);
        let (_, told) = entries.next().context("no entry")?;
        let told = serde_json::from_str(told).context("the first entry")?;
        self.act("merge", &told).await?;
        let rest = entries.filter(|(name, _)| name != "told");
        let rest: Vec<&str> = rest.map(|(_, value)| &**value).collect();
        let at = req.dir.join("merged").display().to_string();
        Ok(Merged {
            files: [("merged".to_owned(), rest.join("\n").into_bytes())].into(),
            env: [("MERGED".to_owned(), at)].into(),
        })
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        let told = req.config.as_ref().context("no config")?;
        self.act("respond", told).await?;
        Ok(req.stdin.clone().into_bytes())
    }

    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        self.act("admit", &req.config).await?;
        Ok(Admission::Admit)
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        self.act("serve", &req.config).await?;
        Ok(ServeResponse {
            status: 200,
            headers: Vec::new(),
            body: req.body.clone(),
        })
    }
}
