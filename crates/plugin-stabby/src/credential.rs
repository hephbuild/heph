//! Host side of a cdylib's credential presenters and sources (ABI 0.25.0):
//! each loaded handle wrapped as the `hplugin::credential` trait the engine
//! registers, so a presenter from a plugin is held to its declaration exactly
//! as a builtin is (the engine's registry runs the same checks on both).
//!
//! Requests cross as serde-JSON of the trait's own request types; replies
//! as a [`credential_wire`](crate::credential_wire) envelope. A source's
//! context goes the other way: the plugin calls back for the environment, a
//! program lookup and a command, and the host answers from the context the
//! engine handed this call, never from anything the plugin could reach
//! itself.

use crate::abi::{
    CONTEXT_CHOICE, CONTEXT_CHOOSE, CONTEXT_ENV, CONTEXT_KINDS, CONTEXT_RESOLVES, CONTEXT_ROOT,
    CONTEXT_RUN_COMMAND, CONTEXT_RUN_INTERACTIVE, CONTEXT_STATE_DIR, CONTEXT_STATE_READ,
    CONTEXT_STATE_REMOVE, CONTEXT_STATE_WRITE, DynCredentialPresenter, DynCredentialSource,
    DynSourceContext, PRESENTER_ADMIT, PRESENTER_CHECK, PRESENTER_DECLARATION, PRESENTER_MERGE,
    PRESENTER_PRESENT, PRESENTER_REQUIRES, PRESENTER_RESPOND, PRESENTER_SERVE, SOURCE_ACQUIRE,
    SOURCE_LOGIN, SOURCE_PROBE, SOURCE_SIGN_IN, SOURCE_SIGN_IN_STATUS, SOURCE_YIELDS,
    StableCredentialPresenterDyn, StableCredentialSourceDyn, StableSourceContext,
};
use crate::credential_wire::{self, ERR, OK, Reply};
use crate::seam::panic_text;
use crate::vtable::dynify;
use anyhow::Context as _;
use futures::StreamExt as _;
use hcore::diagnostic::Stage;
use hplugin::credential::sign_in::state_bytes;
use hplugin::credential::source::{
    Acquired, ChoiceRequest, CommandRequest, CredentialSource, HostRefusal, LoginContext,
    LoginRequest, MaterialKindDecl, ProbeOutcome, SignIn, SignInDecl, SignInReport, SignInStatus,
    SourceContext, Yield,
};
use hplugin::credential::{
    AcceptedField, Admission, CheckRequest, Claim, CredentialPresenter, MergeRequest, Merged,
    PresentRequest, PresenterDecl, Rendered, RespondRequest, ServeRequest, ServeResponse,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// `value` as a request body.
fn request<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<SVec<u8>> {
    let json = serde_json::to_vec(value).context("encoding a credential request")?;
    Ok(SVec::from(json.as_slice()))
}

/// A reply's answer, or the error it carries, as `T`.
fn answer<T: DeserializeOwned>(
    reply: &[u8],
    stage: Stage,
    plugin: &str,
    what: &str,
) -> anyhow::Result<T> {
    match credential_wire::decode(reply) {
        Some(Reply::Ok(json)) => serde_json::from_slice(json)
            .with_context(|| format!("decoding {what}'s answer from plugin `{plugin}`")),
        Some(Reply::Err(err)) => Err(plugin_abi::convert_stabby::error_from_bytes(
            err,
            stage,
            Some(plugin),
            None,
        )),
        None => anyhow::bail!(
            "{what}: plugin `{plugin}` sent a malformed reply (built against another heph ABI?)"
        ),
    }
}

/// A call into the plugin, a panic on the host's side of it caught. A panic
/// inside the plugin cannot reach here: it would have to unwind out of an
/// `extern "C"` frame, which aborts the process in the plugin, so the SDK's
/// own catch (which turns one into an error reply) is the guard for that.
/// This one only keeps a host-side panic in the call's glue from unwinding
/// through the engine.
fn guarded(component: &str, what: &str, f: impl FnOnce() -> SVec<u8>) -> anyhow::Result<SVec<u8>> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        anyhow::anyhow!(
            "credential presenter `{component}` panicked during {what}: {}",
            panic_text(p.as_ref())
        )
    })
}

/// A cdylib's credential presenter, as the engine registers it.
pub struct PluginPresenter {
    plugin: String,
    /// The local name the plugin exported it under (`<plugin>.<name>`).
    name: String,
    /// Read once, at load: a declaration is static (D20), and asking across
    /// the seam on every check would pay a call for what cannot change.
    decl: PresenterDecl,
    handle: DynCredentialPresenter,
}

// SAFETY: the handle is an owned `Box<dyn StableCredentialPresenter + Send +
// Sync>` on the plugin side; the `dynptr!` wrapper does not carry the auto
// traits itself, so they are asserted here as for every other seam handle.
unsafe impl Send for PluginPresenter {}
// SAFETY: as above.
unsafe impl Sync for PluginPresenter {}

impl PluginPresenter {
    /// Wrap `handle`, reading its declaration. A plugin whose declaration
    /// does not decode fails its load.
    pub fn new(plugin: &str, name: String, handle: DynCredentialPresenter) -> anyhow::Result<Self> {
        let component = format!("{plugin}.{name}");
        let reply = guarded(&component, "declaration", || {
            handle.invoke(PRESENTER_DECLARATION, SVec::new())
        })?;
        let decl = answer(&reply, Stage::Parse, plugin, &component)
            .with_context(|| format!("reading the declaration of presenter `{component}`"))?;
        Ok(Self {
            plugin: plugin.to_owned(),
            name,
            decl,
            handle,
        })
    }

    fn call<T: DeserializeOwned>(
        &self,
        method: u32,
        what: &str,
        stage: Stage,
        req: SVec<u8>,
    ) -> anyhow::Result<T> {
        let component = format!("{}.{}", self.plugin, self.name);
        let reply = guarded(&component, what, || self.handle.invoke(method, req))?;
        answer(&reply, stage, &self.plugin, &component)
    }
}

/// Each call is synchronous on this seam (`StableCredentialPresenter`), so
/// its future is ready at its first poll and holds the polling thread until
/// the plugin answers, as the synchronous trait did.
#[async_trait::async_trait]
impl CredentialPresenter for PluginPresenter {
    fn name(&self) -> &str {
        &self.name
    }

    fn declaration(&self) -> PresenterDecl {
        self.decl.clone()
    }

    async fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        self.call(PRESENTER_PRESENT, "present", Stage::Run, request(req)?)
    }

    async fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        self.call(
            PRESENTER_REQUIRES,
            "requires",
            Stage::Parse,
            request(config)?,
        )
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        self.call(PRESENTER_CHECK, "check", Stage::Parse, request(req)?)
    }

    async fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        self.call(PRESENTER_MERGE, "merge", Stage::Run, request(req)?)
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        self.call(PRESENTER_RESPOND, "respond", Stage::Run, request(req)?)
    }

    async fn admit(&self, req: &ServeRequest) -> anyhow::Result<Admission> {
        self.call(PRESENTER_ADMIT, "admit", Stage::Run, request(req)?)
    }

    async fn serve(&self, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        self.call(PRESENTER_SERVE, "serve", Stage::Run, request(req)?)
    }
}

/// A cdylib's credential source kind, as the engine registers it.
pub struct PluginSource {
    plugin: String,
    name: String,
    handle: DynCredentialSource,
}

// SAFETY: as for `PluginPresenter`.
unsafe impl Send for PluginSource {}
// SAFETY: as above.
unsafe impl Sync for PluginSource {}

impl PluginSource {
    pub fn new(plugin: &str, name: String, handle: DynCredentialSource) -> Self {
        Self {
            plugin: plugin.to_owned(),
            name,
            handle,
        }
    }

    fn component(&self) -> String {
        format!("{}.{}", self.plugin, self.name)
    }

    /// `method` with the host's context: the plugin's future runs while this
    /// one answers its context calls from `lent`, which it borrows for no
    /// longer than this call. A [`HostRefusal`] from a context call ends the
    /// call with that error (I-S10): the plugin's future is dropped, and its
    /// later context calls answer "used after its call ended".
    async fn invoke<T: DeserializeOwned>(
        &self,
        method: u32,
        what: &str,
        lent: Lent<'_>,
        body: SVec<u8>,
    ) -> anyhow::Result<T> {
        let component = self.component();
        let ctx = lent.source();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CtxCall>();
        let env = Arc::new(EnvSlot::default());
        let handle = HostSourceContext::wrap(
            ctx.root().to_path_buf(),
            ctx.kinds().to_vec(),
            ctx.state_dir().and_then(|p| p.to_str()).map(str::to_owned),
            Arc::clone(&env),
            tx,
        );
        // `ctx` is lent to the slot only inside these two calls (the entry
        // point and each poll), never across an await: see `EnvSlot`.
        let fut = env.lend(ctx, || self.handle.invoke(method, body, handle));
        let mut fut = std::pin::pin!(fut);
        let guest = std::future::poll_fn(|cx| env.lend(ctx, || fut.as_mut().poll(cx)));
        let mut guest = std::pin::pin!(guest);
        let mut serving = futures::stream::FuturesUnordered::new();
        let reply = loop {
            tokio::select! {
                reply = &mut guest => break Ok(reply),
                Some(call) = rx.recv() => serving.push(serve(lent, call)),
                Some(refused) = serving.next(), if !serving.is_empty() => {
                    if let Some(refusal) = refused {
                        break Err(refusal);
                    }
                }
            }
        };
        let reply =
            reply.with_context(|| format!("credential source `{component}` during {what}"))?;
        answer(&reply, Stage::Run, &self.plugin, &component)
            .with_context(|| format!("credential source `{component}` during {what}"))
    }

    /// A synchronous call into the plugin, at parse.
    fn call_sync<T: DeserializeOwned>(
        &self,
        method: u32,
        what: &str,
        body: SVec<u8>,
    ) -> anyhow::Result<T> {
        let component = self.component();
        // Host-side only, as in `guarded`: a panic in the plugin aborts in
        // the plugin, and the SDK's catch turns it into an error reply.
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.handle.call(method, body)
        }))
        .map_err(|p| {
            anyhow::anyhow!(
                "credential source `{component}` panicked during {what}: {}",
                panic_text(p.as_ref())
            )
        })?;
        answer(&reply, Stage::Parse, &self.plugin, &component)
    }
}

#[async_trait::async_trait]
impl CredentialSource for PluginSource {
    fn name(&self) -> &str {
        &self.name
    }

    /// Waited on in place: this seam answers it in one synchronous call, so
    /// a cancel is seen only once the plugin has answered.
    async fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        self.call_sync(SOURCE_YIELDS, "yields", request(&(config, kinds))?)
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        self.invoke(SOURCE_PROBE, "probe", Lent::Source(ctx), request(config)?)
            .await
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        self.invoke(
            SOURCE_ACQUIRE,
            "acquire",
            Lent::Source(ctx),
            request(config)?,
        )
        .await
    }

    /// Always `Some`: whether the plugin's source signs in is its answer to
    /// [`sign_in_decl`](CredentialSource::sign_in_decl), which the host asks
    /// first.
    fn sign_in(&self) -> Option<&dyn SignIn> {
        Some(self)
    }

    /// The plugin's answer to `SOURCE_SIGN_IN`. An error is an error, never
    /// read as "no sign-in" (D-S2). Waited on in place, as `yields` is.
    async fn sign_in_decl(&self, config: &serde_json::Value) -> anyhow::Result<Option<SignInDecl>> {
        self.call_sync(SOURCE_SIGN_IN, "sign_in", request(config)?)
    }
}

#[async_trait::async_trait]
impl SignIn for PluginSource {
    async fn decl(&self, config: &serde_json::Value) -> anyhow::Result<SignInDecl> {
        self.sign_in_decl(config).await?.ok_or_else(|| {
            anyhow::anyhow!(
                "credential source `{}` does not sign in itself",
                self.component()
            )
        })
    }

    async fn login(
        &self,
        ctx: &dyn LoginContext,
        config: &serde_json::Value,
        req: LoginRequest,
    ) -> anyhow::Result<SignInReport> {
        self.invoke(
            SOURCE_LOGIN,
            "login",
            Lent::Login(ctx),
            request(&(config, req))?,
        )
        .await
    }

    async fn status(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<SignInStatus> {
        self.invoke(
            SOURCE_SIGN_IN_STATUS,
            "sign-in status",
            Lent::Source(ctx),
            request(config)?,
        )
        .await
    }
}

/// The context one source call was handed: a build's, or `heph auth
/// login`'s, the only one that answers the terminal calls (I-S1).
#[derive(Clone, Copy)]
enum Lent<'c> {
    Source(&'c dyn SourceContext),
    Login(&'c dyn LoginContext),
}

impl<'c> Lent<'c> {
    fn source(self) -> &'c dyn SourceContext {
        match self {
            Self::Source(ctx) => ctx,
            Self::Login(ctx) => ctx,
        }
    }

    fn login(self, what: &str) -> anyhow::Result<&'c dyn LoginContext> {
        match self {
            Self::Login(ctx) => Ok(ctx),
            Self::Source(_) => Err(HostRefusal::OutsideLogin {
                what: what.to_owned(),
            }
            .into()),
        }
    }
}

/// Where a context call's answer goes.
type AnswerTo = tokio::sync::oneshot::Sender<SVec<u8>>;

/// A context call the plugin made that waits, answered by the source call
/// that handed the context out.
enum CtxCall {
    /// An `env` lookup made outside the host's poll (`EnvSlot`).
    Env {
        name: String,
        reply: AnswerTo,
    },
    Resolves {
        program: String,
        runner: Option<String>,
        reply: AnswerTo,
    },
    RunCommand {
        req: CommandRequest,
        reply: AnswerTo,
    },
    StateRead {
        rel: String,
        reply: AnswerTo,
    },
    StateWrite {
        rel: String,
        bytes: Vec<u8>,
        reply: AnswerTo,
    },
    StateRemove {
        rel: String,
        reply: AnswerTo,
    },
    Choice {
        id: String,
        scope: String,
        reply: AnswerTo,
    },
    RunInteractive {
        req: CommandRequest,
        reply: AnswerTo,
    },
    Choose {
        req: ChoiceRequest,
        reply: AnswerTo,
    },
}

/// `out` as a context answer's JSON.
fn json<T: Serialize>(out: anyhow::Result<T>) -> anyhow::Result<Vec<u8>> {
    out.and_then(|v| serde_json::to_vec(&v).context("encoding a context answer"))
}

/// `call` answered from `lent`. A failure is the host's, sent back as a
/// callback's is, except a [`HostRefusal`], which is returned: it ends the
/// source call (I-S10). A plugin that stopped waiting gets nothing: its
/// call is over, so the answer has nowhere to go.
async fn serve(lent: Lent<'_>, call: CtxCall) -> Option<anyhow::Error> {
    let ctx = lent.source();
    let (out, reply) = match call {
        CtxCall::Env { name, reply } => (json(Ok(ctx.env(&name))), reply),
        CtxCall::Resolves {
            program,
            runner,
            reply,
        } => (json(ctx.resolves(&program, runner.as_deref()).await), reply),
        CtxCall::RunCommand { req, reply } => (json(ctx.run_command(req).await), reply),
        CtxCall::StateRead { rel, reply } => (
            json(
                ctx.state_read(&rel)
                    .await
                    .map(|b| b.map(|b| state_bytes::encode(&b))),
            ),
            reply,
        ),
        CtxCall::StateWrite { rel, bytes, reply } => {
            (json(ctx.state_write(&rel, &bytes).await), reply)
        }
        CtxCall::StateRemove { rel, reply } => (json(ctx.state_remove(&rel).await), reply),
        CtxCall::Choice { id, scope, reply } => (json(ctx.choice(&id, &scope).await), reply),
        CtxCall::RunInteractive { req, reply } => {
            let out = match lent.login("run_interactive") {
                Ok(login) => login.run_interactive(req).await,
                Err(e) => Err(e),
            };
            (json(out), reply)
        }
        CtxCall::Choose { req, reply } => {
            let out = match lent.login("choose") {
                Ok(login) => login.choose(req).await,
                Err(e) => Err(e),
            };
            (json(out), reply)
        }
    };
    let answer = match out {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) if e.chain().any(|c| c.is::<HostRefusal>()) => return Some(e),
        Err(e) => {
            credential_wire::reply(ERR, &plugin_abi::convert_stabby::callback_error_bytes(&e))
        }
    };
    if reply.send(answer).is_err() {
        tracing::debug!("a credential source stopped waiting for its context call");
    }
    None
}

/// The host's answer to a context call.
fn host_reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| serde_json::to_vec(&v).context("encoding a context answer"));
    match encoded {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => {
            credential_wire::reply(ERR, &plugin_abi::convert_stabby::callback_error_bytes(&e))
        }
    }
}

/// The engine's context, lent for the synchronous `env` lookup while the host
/// is inside the plugin's entry point or a poll of its future, and only then.
///
/// The lend is scoped to a stack frame (`lend`), not to the call's future: a
/// guard owned by the future would be skipped if that future were leaked
/// (`mem::forget`, a leaked box), which safe code may do, and a plugin task
/// still holding the context would then read a dangling pointer. A stack
/// frame's guard runs on return and on unwind alike, and no poll is in
/// progress once the future is leaked.
///
/// A lookup made outside a lend (the SDK runs a source on the plugin's own
/// runtime, so most are) goes to the loop serving the call instead
/// (`CtxCall::Env`), and waits for it.
#[derive(Default)]
struct EnvSlot(Mutex<Option<CtxPtr>>);

/// A lifetime-erased pointer to the call's context.
struct CtxPtr(*const (dyn SourceContext + 'static));

// SAFETY: the pointee is `Send + Sync` (`SourceContext`'s bounds); the pointer
// is only dereferenced under `EnvSlot`'s lock, while it is valid.
unsafe impl Send for CtxPtr {}

/// Empties the slot when `EnvSlot::lend`'s frame ends, by return or unwind.
struct Unlend<'s>(&'s EnvSlot);

impl Drop for Unlend<'_> {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl EnvSlot {
    /// `f`, with `ctx` lent to the slot for exactly its duration.
    fn lend<R>(&self, ctx: &dyn SourceContext, f: impl FnOnce() -> R) -> R {
        let ptr: *const (dyn SourceContext + '_) = ctx;
        // SAFETY: only the trait object's lifetime bound changes. `ctx` is
        // borrowed for this whole frame; the pointer is read only under the
        // lock (`env`), and `Unlend`, a local of this frame that nothing can
        // forget, empties the slot under the same lock before the frame ends,
        // waiting out a read in progress on another thread.
        let ptr: *const (dyn SourceContext + 'static) = unsafe { std::mem::transmute(ptr) };
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(CtxPtr(ptr));
        let _unlend = Unlend(self);
        f()
    }

    /// The lent context's answer for `name`; `None` when nothing is lent.
    fn env(&self, name: &str) -> Option<Option<String>> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the slot holds the pointer only inside `lend`, while the
        // borrow it came from is alive, and the lock is held for this read.
        slot.as_ref().map(|ptr| unsafe { &*ptr.0 }.env(name))
    }
}

/// The host end of a source's context, handed to the plugin for one call.
struct HostSourceContext {
    root: PathBuf,
    kinds: Vec<MaterialKindDecl>,
    state_dir: Option<String>,
    env: Arc<EnvSlot>,
    calls: tokio::sync::mpsc::UnboundedSender<CtxCall>,
}

// The guest SDK marks the handle it receives (`HostCtx` in
// `crates/plugin-sdk/src/credential.rs`) `Send` and `Sync` with `unsafe impl`s,
// because the type behind the ABI-stable pointer is invisible from the guest's
// side of the seam. Those impls are sound only while this type is `Send +
// Sync`, so it is asserted here, where the compiler can see its fields: a field
// that is not makes this a compile error rather than a data race in a plugin.
// `wrap`'s `dynify` into a `+ Send + Sync` pointer requires it today too; this
// holds whatever the pointer type or the constructor becomes.
const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<HostSourceContext>();
};

impl HostSourceContext {
    fn wrap(
        root: PathBuf,
        kinds: Vec<MaterialKindDecl>,
        state_dir: Option<String>,
        env: Arc<EnvSlot>,
        calls: tokio::sync::mpsc::UnboundedSender<CtxCall>,
    ) -> DynSourceContext {
        dynify(stabby::boxed::Box::new(Self {
            root,
            kinds,
            state_dir,
            env,
            calls,
        }))
    }

    fn ask(&self, call: impl FnOnce(tokio::sync::oneshot::Sender<SVec<u8>>) -> CtxCall) -> Waiting {
        let (tx, rx) = tokio::sync::oneshot::channel();
        Waiting(self.calls.send(call(tx)).ok().map(|()| rx))
    }
}

/// A context call on its way to the source call serving it.
struct Waiting(Option<tokio::sync::oneshot::Receiver<SVec<u8>>>);

impl Waiting {
    async fn reply(self) -> SVec<u8> {
        let gone = || {
            host_reply::<()>(Err(anyhow::anyhow!(
                "a credential source's context was used after its call ended"
            )))
        };
        match self.0 {
            Some(rx) => rx.await.unwrap_or_else(|_| gone()),
            None => gone(),
        }
    }
}

fn decode_req<T: DeserializeOwned>(req: &[u8]) -> anyhow::Result<T> {
    serde_json::from_slice(req).context("decoding a credential context request")
}

impl StableSourceContext for HostSourceContext {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        match method {
            CONTEXT_ROOT => host_reply(Ok(self.root.to_string_lossy().into_owned())),
            CONTEXT_KINDS => host_reply(Ok(&self.kinds)),
            CONTEXT_STATE_DIR => host_reply(Ok(&self.state_dir)),
            CONTEXT_ENV => match decode_req::<String>(&req) {
                Err(e) => host_reply::<()>(Err(e)),
                Ok(name) => match self.env.env(&name) {
                    Some(value) => host_reply(Ok(value)),
                    // Not inside the host's poll: wait for the loop serving
                    // the call. A lookup from the thread that loop polls on
                    // is inside a lend, so this wait is always on another
                    // thread (the SDK's runtime) and cannot block the loop
                    // it waits for. A call already over answers at once
                    // (`Waiting::reply`).
                    None => futures::executor::block_on(
                        self.ask(|reply| CtxCall::Env { name, reply }).reply(),
                    ),
                },
            },
            other => host_reply::<()>(Err(anyhow::anyhow!(
                "unknown credential context call {other}"
            ))),
        }
    }

    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let waiting = match method {
            CONTEXT_RESOLVES => {
                decode_req::<(String, Option<String>)>(&req).map(|(program, runner)| {
                    self.ask(|reply| CtxCall::Resolves {
                        program,
                        runner,
                        reply,
                    })
                })
            }
            CONTEXT_RUN_COMMAND => decode_req::<CommandRequest>(&req)
                .map(|req| self.ask(|reply| CtxCall::RunCommand { req, reply })),
            CONTEXT_STATE_READ => decode_req::<String>(&req)
                .map(|rel| self.ask(|reply| CtxCall::StateRead { rel, reply })),
            CONTEXT_STATE_WRITE => decode_req::<(String, String)>(&req)
                .and_then(|(rel, b64)| Ok((rel, state_bytes::decode(&b64)?)))
                .map(|(rel, bytes)| self.ask(|reply| CtxCall::StateWrite { rel, bytes, reply })),
            CONTEXT_STATE_REMOVE => decode_req::<String>(&req)
                .map(|rel| self.ask(|reply| CtxCall::StateRemove { rel, reply })),
            CONTEXT_CHOICE => decode_req::<(String, String)>(&req)
                .map(|(id, scope)| self.ask(|reply| CtxCall::Choice { id, scope, reply })),
            CONTEXT_RUN_INTERACTIVE => decode_req::<CommandRequest>(&req)
                .map(|req| self.ask(|reply| CtxCall::RunInteractive { req, reply })),
            CONTEXT_CHOOSE => decode_req::<ChoiceRequest>(&req)
                .map(|req| self.ask(|reply| CtxCall::Choose { req, reply })),
            other => Err(anyhow::anyhow!("unknown credential context call {other}")),
        };
        let fut = async move {
            match waiting {
                Ok(w) => w.reply().await,
                Err(e) => host_reply::<()>(Err(e)),
            }
        };
        dynify(stabby::boxed::Box::new(fut))
    }
}

#[cfg(test)]
mod tests {
    //! The host end of a source's context, against a hand-written guest: the
    //! SDK's guest (`hplugin_sdk`'s round-trip tests) always runs its body on
    //! its own runtime, so a lookup inside the host's poll and a handle kept
    //! past its call are only reachable from here.
    use super::*;
    use crate::abi::{StableCredentialSource, StableSourceContextDyn as _};
    use hplugin::credential::source::{CommandOutput, EnvLookup};
    use std::collections::BTreeMap;
    use std::path::Path;

    struct FakeCtx {
        root: PathBuf,
        env: BTreeMap<String, String>,
    }

    #[async_trait::async_trait]
    impl SourceContext for FakeCtx {
        fn root(&self) -> &Path {
            &self.root
        }
        fn env_lookup(&self) -> Arc<dyn EnvLookup> {
            let env = self.env.clone();
            Arc::new(move |name: &str| env.get(name).cloned())
        }
        fn kinds(&self) -> &[MaterialKindDecl] {
            &[]
        }
        async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
            Ok(None)
        }
        async fn run_command(&self, _: CommandRequest) -> anyhow::Result<CommandOutput> {
            anyhow::bail!("no commands here")
        }
    }

    fn fake_ctx() -> FakeCtx {
        FakeCtx {
            root: PathBuf::from("/ws"),
            env: BTreeMap::from([("TOKEN".to_owned(), "t0k".to_owned())]),
        }
    }

    /// The host's context handle as a test guest holds it.
    struct Kept(DynSourceContext);
    // SAFETY: as for `PluginSource`: an owned `Send + Sync` box on the far side.
    unsafe impl Send for Kept {}
    // SAFETY: as above.
    unsafe impl Sync for Kept {}

    impl Kept {
        fn env(&self, name: &str) -> anyhow::Result<Option<String>> {
            let reply = self.0.call(CONTEXT_ENV, request(name)?);
            answer(&reply, Stage::Run, "test", "env")
        }
    }

    /// Where a test guest makes its `env` lookup.
    #[derive(Clone, Copy)]
    enum Mode {
        /// Synchronously, inside the host's poll of its future.
        InPoll,
        /// From a thread of its own while its future is pending: the SDK's
        /// shape (a body on the plugin's runtime).
        OtherThread,
        /// Not at all: it keeps the handle past the call.
        Keep,
        /// It asks the host to `choose`, which only a login may.
        Choose,
    }

    struct TestSource {
        mode: Mode,
        kept: Arc<Mutex<Option<Kept>>>,
    }

    /// `env`'s answer as a probe's reply, so the test reads it back.
    fn probe_reply(env: anyhow::Result<Option<String>>) -> SVec<u8> {
        host_reply(env.map(|v| ProbeOutcome::skip(v.unwrap_or_else(|| "<unset>".to_owned()))))
    }

    impl StableCredentialSource for TestSource {
        extern "C" fn call(&self, method: u32, _: SVec<u8>) -> SVec<u8> {
            host_reply::<()>(Err(anyhow::anyhow!("no sync method {method}")))
        }

        extern "C" fn invoke<'a>(
            &'a self,
            _: u32,
            _: SVec<u8>,
            ctx: DynSourceContext,
        ) -> DynFuture<'a, SVec<u8>> {
            let ctx = Kept(ctx);
            match self.mode {
                Mode::InPoll => dynify(stabby::boxed::Box::new(async move {
                    probe_reply(ctx.env("TOKEN"))
                })),
                Mode::OtherThread => {
                    let (tx, rx) = futures::channel::oneshot::channel();
                    std::thread::spawn(move || {
                        // A probe already over has no one to answer.
                        let _sent = tx.send(ctx.env("TOKEN"));
                    });
                    dynify(stabby::boxed::Box::new(async move {
                        probe_reply(rx.await.unwrap_or_else(|e| Err(e.into())))
                    }))
                }
                Mode::Keep => {
                    *self.kept.lock().unwrap() = Some(ctx);
                    // Never ready: the host decides when the call ends.
                    dynify(stabby::boxed::Box::new(futures::future::pending()))
                }
                Mode::Choose => dynify(stabby::boxed::Box::new(async move {
                    let req = ChoiceRequest {
                        id: "role".into(),
                        scope: "1".into(),
                        subject: "s".into(),
                        options: vec!["a".into(), "b".into()],
                        hint: None,
                    };
                    // The host's answer, whatever it is, as the probe's.
                    let _answer = ctx
                        .0
                        .invoke(CONTEXT_CHOOSE, request(&req).unwrap_or_default())
                        .await;
                    probe_reply(Ok(Some("chose anyway".to_owned())))
                })),
            }
        }
    }

    fn source(mode: Mode) -> (PluginSource, Arc<Mutex<Option<Kept>>>) {
        let kept = Arc::new(Mutex::new(None));
        let handle: DynCredentialSource = dynify(stabby::boxed::Box::new(TestSource {
            mode,
            kept: Arc::clone(&kept),
        }));
        (PluginSource::new("test", "src".to_owned(), handle), kept)
    }

    /// Starts a `Keep` source's call, polls it once (the guest keeps its
    /// handle and stays pending), and returns the call, still in flight.
    fn started<'a>(
        src: &'a PluginSource,
        ctx: &'a FakeCtx,
    ) -> std::pin::Pin<Box<dyn Future<Output = anyhow::Result<ProbeOutcome>> + Send + 'a>> {
        let mut call = src.probe(ctx, &serde_json::Value::Null);
        let waker = futures::task::noop_waker();
        let pending = call
            .as_mut()
            .poll(&mut std::task::Context::from_waker(&waker))
            .is_pending();
        assert!(pending, "a `Keep` guest never answers");
        call
    }

    fn assert_ended(err: &anyhow::Error) {
        assert!(
            format!("{err:#}").contains("after its call ended"),
            "{err:#}"
        );
    }

    /// I-S1, I-S10: a build's context answers `choose` with a typed refusal,
    /// which ends the call; the guest's later answer never arrives.
    #[tokio::test]
    async fn choose_unavailable_outside_login_ends_the_call_typed() {
        let (src, _) = source(Mode::Choose);
        let err = src
            .probe(&fake_ctx(), &serde_json::Value::Null)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<HostRefusal>(),
                Some(HostRefusal::OutsideLogin { what }) if what == "choose"
            ),
            "{err:#}"
        );
        assert!(!format!("{err:#}").contains("chose anyway"), "{err:#}");
    }

    #[tokio::test]
    async fn env_inside_the_hosts_poll_is_answered_from_the_lent_context() {
        let (src, _) = source(Mode::InPoll);
        let out = src.probe(&fake_ctx(), &serde_json::Value::Null).await;
        assert_eq!(out.unwrap(), ProbeOutcome::skip("t0k"));
    }

    #[tokio::test]
    async fn env_from_another_thread_is_answered_by_the_serving_loop() {
        let (src, _) = source(Mode::OtherThread);
        let out = src.probe(&fake_ctx(), &serde_json::Value::Null).await;
        assert_eq!(out.unwrap(), ProbeOutcome::skip("t0k"));
    }

    #[tokio::test]
    async fn a_context_used_after_its_call_was_dropped_is_an_error() {
        let (src, kept) = source(Mode::Keep);
        let ctx = fake_ctx();
        drop(started(&src, &ctx));
        drop(ctx);
        let kept = kept
            .lock()
            .unwrap()
            .take()
            .expect("the guest kept its context");
        assert_ended(&kept.env("TOKEN").unwrap_err());
        let req = request(&CommandRequest {
            argv: vec!["true".to_owned()],
            env: Vec::new(),
            runner: None,
            timeout: std::time::Duration::from_secs(1),
        })
        .unwrap();
        let reply = kept.0.invoke(CONTEXT_RUN_COMMAND, req).await;
        assert_ended(
            &answer::<CommandOutput>(&reply, Stage::Run, "test", "run_command").unwrap_err(),
        );
    }

    /// The soundness case a guard owned by the call's future misses: the
    /// call leaked (safe code may `mem::forget` it), so no destructor runs,
    /// and its context freed under it. With the guard, the slot still held
    /// the pointer and this lookup read freed memory. Now nothing is lent
    /// outside a poll, so the lookup goes to the leaked call's loop and waits
    /// on it for good: a leak's hang, which is safe, never a dangling read.
    #[tokio::test]
    async fn a_context_used_after_its_call_was_leaked_never_reads_it() {
        let (src, kept) = source(Mode::Keep);
        let ctx = fake_ctx();
        let _leaked: &mut _ = Box::leak(Box::new(started(&src, &ctx)));
        drop(ctx);
        let kept = kept
            .lock()
            .unwrap()
            .take()
            .expect("the guest kept its context");
        let lookup = std::thread::spawn(move || kept.env("TOKEN"));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(
            !lookup.is_finished(),
            "the lookup answered: {:?}",
            lookup.join().map(|r| r.map_err(|e| format!("{e:#}")))
        );
        // The thread stays parked on the leaked call; the process ends it.
    }

    #[tokio::test]
    async fn an_unknown_context_call_is_an_error_naming_it() {
        let (src, kept) = source(Mode::Keep);
        let ctx = fake_ctx();
        let _call = started(&src, &ctx);
        let kept = kept
            .lock()
            .unwrap()
            .take()
            .expect("the guest kept its context");
        let handle = &kept.0;
        let sync = answer::<()>(&handle.call(99, SVec::new()), Stage::Run, "t", "x").unwrap_err();
        assert!(
            format!("{sync:#}").contains("unknown credential context call 99"),
            "{sync:#}"
        );
        let reply = handle.invoke(98, SVec::new()).await;
        let waiting = answer::<()>(&reply, Stage::Run, "t", "x").unwrap_err();
        assert!(
            format!("{waiting:#}").contains("unknown credential context call 98"),
            "{waiting:#}"
        );
    }
}
