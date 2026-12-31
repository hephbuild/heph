//! Credential presenters and sources, and the remote cache backends.

use crate::plain::{Plain, choice, field, object, record};
use crate::script::{Core, Port};
use anyhow::Context as _;
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackend, CacheBackendFactory, HostRewrite, HttpsHost,
    OpenRequest, Opened,
};
use hplugin::credential::sign_in::{
    ChoiceFrom, ChoiceRequest, ChoiceSlot, ChoiceUnavailable, Chosen, CommandExit, HostRefusal,
    LoginContext, LoginRequest, SessionStatus, SignIn, SignInDecl, SignInReport, SignInStatus,
};
use hplugin::credential::source::{
    Acquired, CommandOutput, CommandRequest, CredentialSource, MaterialKindDecl, ProbeOutcome,
    SourceContext, Yield,
};
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, CiDetector, Claim, ConfigSection, CredentialPresenter,
    EnvClaim, EnvName, ExpiryNote, HelperCall, HelperField, HelperFieldType, IdTokenProvider,
    ListenerDecl, ListenerHandle, Material, MergePart, MergeRequest, Merged, NoJwtExp,
    PluginCredentialDecl, PresentRequest, PresenterDecl, Rendered, RespondRequest, ServeRequest,
    ServeResponse,
};
use serde_json::{Value as Json, json};
use std::path::Path;
use std::sync::Arc;

choice!(NoJwtExp {
    NotAString, NotAJwt, TooLarge, NotBase64, NotJson, NoExp, NotAnInteger, Past, TooFar;;
});
choice!(ExpiryNote { Ttl, JwtExp; NoJwtExp; });
record!(Material {
    fields,
    files,
    expires_at,
    env_digest,
    expiry_note
});
choice!(EnvName { ; Exact, Indexed; });
record!(AcceptedField {
    name,
    spellings,
    required,
    hint
});
choice!(HelperFieldType { String, Bool, Int, Strings; OneOf; });
record!(HelperField { name, ty });
record!(ListenerDecl {
    headers,
    body,
    unreachable_hint
});
record!(ListenerHandle { address, secret });
record!(Claim { key, label, clash });
record!(EnvClaim { names, claim, why });
record!(MaterialKindDecl {
    name,
    fields,
    optional,
    aliases
});
record!(PresenterDecl {
    env,
    files,
    subdir,
    config_keys,
    merged_files,
    merges,
    shims,
    credential_shims,
    accepts,
    responds,
    reads_request,
    templated,
    kinds,
    content_selectors,
    env_prefixes,
    owned_names,
    uniform_claims,
    env_claim,
    helper_fields,
    listener,
});
record!(CiDetector { name, env, value });
record!(IdTokenProvider { name, function });
record!(PluginCredentialDecl {
    ci_detectors,
    id_token_providers
});
record!(CheckRequest {
    credential,
    config,
    env,
    files
});
record!(HelperCall { command, args });
record!(PresentRequest {
    credential,
    package,
    material,
    config,
    deferred,
    dir,
    files,
    helper,
    listener,
    credential_shims
});
record!(ConfigSection { claims, entries });
record!(Rendered {
    env,
    files,
    shims,
    sections,
    netrc_file
});
record!(MergePart {
    credential,
    sections
});
record!(MergeRequest { dir, parts });
record!(Merged { files, env });
record!(RespondRequest {
    operation,
    stdin,
    material,
    config
});
record!(ServeRequest {
    method,
    path,
    query,
    headers,
    body,
    secret,
    material,
    material_error,
    config
});
record!(ServeResponse {
    status,
    headers,
    body
});
choice!(Admission { Admit; Refuse; });
choice!(Yield { Deferred; Fields, Files; });
choice!(ProbeOutcome { Applies;; Skip { reason, sign_in_repairs } });
choice!(Acquired { ; Material; NeedsLogin { argv, reason } });
record!(CommandRequest {
    argv,
    env,
    runner,
    timeout
});
record!(CommandOutput { stdout });
record!(SignInDecl {
    state,
    pass_env,
    scopes
});
record!(LoginRequest { reauth, rechoose });
record!(ChoiceRequest {
    id,
    scope,
    subject,
    options,
    hint
});
choice!(ChoiceFrom { Declared, Env, Stored, Only, Prompt, Other;; });
record!(Chosen { value, from });
record!(SignInReport {
    subject,
    selections,
    session_expires,
    refreshable,
    token_expires
});
record!(ChoiceSlot {
    id,
    scope,
    declared
});
record!(SessionStatus {
    subject,
    token_expires,
    session_expires,
    refreshable
});
record!(SignInStatus {
    subject,
    choices,
    session
});
choice!(CommandExit { ; Code, Signal, TimedOut; });
record!(ChoiceUnavailable {
    addr,
    subject,
    id,
    options,
    var,
    hint
});
choice!(HostRefusal {
    ;
    ChoiceUnavailable;
    Choice { reason },
    State { reason },
    OutsideLogin { what }
});
record!(HostRewrite { host, uri, options });
record!(HttpsHost { suffix, rewrites });
record!(BackendDecl {
    schemes,
    accepts,
    env_namespace,
    kind_label,
    https_hosts
});
record!(OpenRequest {
    uri,
    concurrency,
    options,
    cache_env_prefix,
    env,
    credentialed
});

/// The declaration of the presenter or backend `name`. The script holds either
/// the declaration or the steps to play for it, for example a panic. A
/// declaration cannot fail, so a wrong one in the script becomes an empty one,
/// which the recording shows.
fn declared<T: Plain + Default>(core: &Core, kind: &str, name: &str) -> T {
    let says = core.at(&[kind, name, "declaration"]);
    let decl = if says.is_array() {
        core.play_now(&format!("{kind}.declaration {name}"), says)
    } else {
        Ok(says.clone())
    };
    decl.and_then(|d| T::from_plain(&d)).unwrap_or_default()
}

pub struct Presents(pub Arc<Core>, pub String);

impl Presents {
    /// Records `req` and answers it, or `None` where the script says nothing.
    fn answer<T: Plain>(&self, op: &str, req: Json) -> anyhow::Result<Option<T>> {
        let at = format!("presenter.{op} {}", self.1);
        self.0.note(&at, "req", req);
        let reply = self
            .0
            .play_now(&at, self.0.at(&["presenters", &self.1, op]))?;
        Option::from_plain(&reply)
    }
}

#[async_trait::async_trait]
impl CredentialPresenter for Presents {
    fn name(&self) -> &str {
        &self.1
    }

    fn declaration(&self) -> PresenterDecl {
        declared(&self.0, "presenters", &self.1)
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(self.answer("present", req.to_plain())?.unwrap_or_default())
    }

    async fn requires(&self, config: &Json) -> anyhow::Result<Vec<AcceptedField>> {
        Ok(self.answer("requires", config.clone())?.unwrap_or_default())
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        Ok(self.answer("check", req.to_plain())?.unwrap_or_default())
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        Ok(self.answer("merge", req.to_plain())?.unwrap_or_default())
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        Ok(self.answer("respond", req.to_plain())?.unwrap_or_default())
    }

    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        Ok(self
            .answer("admit", req.to_plain())?
            .unwrap_or(Admission::Admit))
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        self.answer("serve", req.to_plain())?
            .context("the script does not say what `serve` answers")
    }
}

/// The callbacks of a source. In a `login` there are two more.
struct Asks<'a> {
    ctx: &'a dyn SourceContext,
    login: Option<&'a dyn LoginContext>,
}

#[async_trait::async_trait]
impl Port for Asks<'_> {
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        self.ask(name, body).await.transpose()
    }
}

impl Asks<'_> {
    async fn ask(&self, name: &str, body: &Json) -> anyhow::Result<Option<Json>> {
        let ctx = self.ctx;
        Ok(Some(match (name, self.login) {
            ("env", _) => ctx.env(&String::from_plain(body)?).to_plain(),
            ("resolves", _) => {
                let o = object(body, "resolves", &["program", "runner"])?;
                let runner: Option<String> = field(o, "runner")?;
                let program: String = field(o, "program")?;
                ctx.resolves(&program, runner.as_deref()).await?.to_plain()
            }
            ("run_command", _) => ctx.run_command(Plain::from_plain(body)?).await?.to_plain(),
            ("choice", _) => {
                let (id, scope) = <(String, String)>::from_plain(body)?;
                ctx.choice(&id, &scope).await?.to_plain()
            }
            ("state_read", _) => ctx.state_read(&String::from_plain(body)?).await?.to_plain(),
            ("state_write", _) => {
                let (rel, bytes) = <(String, Vec<u8>)>::from_plain(body)?;
                ctx.state_write(&rel, &bytes).await?;
                Json::Null
            }
            ("state_remove", _) => {
                ctx.state_remove(&String::from_plain(body)?).await?;
                Json::Null
            }
            ("run_interactive", Some(l)) => l
                .run_interactive(Plain::from_plain(body)?)
                .await?
                .to_plain(),
            ("choose", Some(l)) => l.choose(Plain::from_plain(body)?).await?.to_plain(),
            _ => return Ok(None),
        }))
    }
}

pub struct Sources(pub Arc<Core>, pub String);

impl Sources {
    async fn answer<T: Plain>(
        &self,
        op: &str,
        mut port: Asks<'_>,
        config: &Json,
        more: Json,
    ) -> anyhow::Result<T> {
        let at = format!("source.{op} {}", self.1);
        self.0.note(
            &at,
            "req",
            json!({
                "config": config,
                "root": port.ctx.root().to_path_buf().to_plain(),
                "state_dir": port.ctx.state_dir().map(Path::to_path_buf).to_plain(),
                "kinds": MaterialKindDecl::list_to_plain(port.ctx.kinds()),
                "of": more,
            }),
        );
        let steps = self.0.at(&["sources", &self.1, op]);
        T::from_plain(&self.0.play(&at, steps, &mut port, None).await?)
    }
}

#[async_trait::async_trait]
impl CredentialSource for Sources {
    fn name(&self) -> &str {
        &self.1
    }

    async fn yields(&self, config: &Json, kinds: &[MaterialKindDecl]) -> anyhow::Result<Yield> {
        let at = format!("source.yields {}", self.1);
        let kinds = MaterialKindDecl::list_to_plain(kinds);
        self.0
            .note(&at, "req", json!({"config": config, "kinds": kinds}));
        let steps = self.0.at(&["sources", &self.1, "yields"]);
        Plain::from_plain(&self.0.play_now(&at, steps)?)
    }

    async fn probe(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<ProbeOutcome> {
        self.answer("probe", Asks { ctx, login: None }, config, Json::Null)
            .await
    }

    async fn acquire(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<Acquired> {
        self.answer("acquire", Asks { ctx, login: None }, config, Json::Null)
            .await
    }

    fn sign_in(&self) -> Option<&dyn SignIn> {
        (!self.0.at(&["sources", &self.1, "sign_in"]).is_null()).then_some(self as _)
    }
}

#[async_trait::async_trait]
impl SignIn for Sources {
    async fn decl(&self, config: &Json) -> anyhow::Result<SignInDecl> {
        let at = format!("source.sign_in {}", self.1);
        self.0.note(&at, "req", json!({"config": config}));
        let steps = self.0.at(&["sources", &self.1, "sign_in"]);
        Plain::from_plain(&self.0.play_now(&at, steps)?)
    }

    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &Json,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        let port = Asks {
            ctx,
            login: Some(ctx),
        };
        self.answer("login", port, config, req.to_plain()).await
    }

    async fn status(&self, ctx: &dyn SourceContext, config: &Json) -> anyhow::Result<SignInStatus> {
        self.answer(
            "sign_in_status",
            Asks { ctx, login: None },
            config,
            Json::Null,
        )
        .await
    }
}

pub struct Backends(pub Arc<Core>, pub String);

#[async_trait::async_trait]
impl CacheBackendFactory for Backends {
    fn name(&self) -> &str {
        &self.1
    }

    fn declaration(&self) -> BackendDecl {
        declared(&self.0, "backends", &self.1)
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        let store = Store {
            core: Arc::clone(&self.0),
            name: self.1.clone(),
            ctx,
        };
        let reply = store.answer::<Json>("open", None, req.to_plain()).await?;
        Ok(Opened {
            remedy: Plain::from_plain(&reply["remedy"])?,
            backend: Arc::new(store),
        })
    }
}

/// An open backend: it can ask for its credential's material in any call.
struct Store {
    core: Arc<Core>,
    name: String,
    ctx: Arc<dyn BackendContext>,
}

/// What a backend's call can do: ask heph for `material`, and `read` or `write`
/// the object's file, where the call has one.
struct Works<'a> {
    ctx: &'a dyn BackendContext,
    file: Option<&'a Path>,
}

#[async_trait::async_trait]
impl Port for Works<'_> {
    async fn step(&mut self, name: &str, body: &Json) -> Option<anyhow::Result<Json>> {
        Some(match (name, self.file) {
            ("material", _) => self.ctx.material().await.map(|m| m.to_plain()),
            ("read", Some(src)) => std::fs::read(src)
                .context("reading the object")
                .map(|b| b.to_plain()),
            ("write", Some(dest)) => Vec::<u8>::from_plain(body)
                .and_then(|b| std::fs::write(dest, b).context("writing the object"))
                .map(|()| Json::Null),
            _ => return None,
        })
    }
}

impl Store {
    async fn answer<T: Plain>(
        &self,
        op: &str,
        file: Option<&Path>,
        req: Json,
    ) -> anyhow::Result<T> {
        let at = format!("backend.{op} {}", self.name);
        self.core.note(&at, "req", req);
        let steps = self.core.at(&["backends", &self.name, op]);
        let ctx = &*self.ctx;
        let mut port = Works { ctx, file };
        T::from_plain(&self.core.play(&at, steps, &mut port, None).await?)
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let at = format!("backend.close {}", self.name);
        self.core.note(&at, "req", Json::Null);
        // A second panic would end the process.
        if !std::thread::panicking() {
            let steps = self.core.at(&["backends", &self.name, "close"]);
            if let Err(error) = self.core.play_now(&at, steps) {
                tracing::error!(%error, "a close cannot fail");
            }
        }
    }
}

/// A key, which may be long.
fn text(key: &str) -> Json {
    key.to_owned().to_plain()
}

#[async_trait::async_trait]
impl CacheBackend for Store {
    /// The script's reply is the size, whatever the script wrote to the file.
    /// `null` means that there is no object.
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let req = json!({"key": text(key), "dest": dest.to_path_buf().to_plain()});
        self.answer("get_to_file", Some(dest), req).await
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        let req = json!({"key": text(key), "src": src.to_path_buf().to_plain()});
        let done: anyhow::Result<Json> = self.answer("put_from_file", Some(src), req).await;
        done.map(drop)
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.answer("read_small", None, json!({"key": text(key)}))
            .await
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let req = json!({"key": text(key), "bytes": u8::list_to_plain(bytes)});
        let done: anyhow::Result<Json> = self.answer("write_small", None, req).await;
        done.map(drop)
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.answer("exists", None, json!({"key": text(key)})).await
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.answer("list_names", None, json!({"prefix": text(prefix)}))
            .await
    }
}
