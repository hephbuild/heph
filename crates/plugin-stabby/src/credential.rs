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
    CONTEXT_ENV, CONTEXT_RESOLVES, CONTEXT_ROOT, CONTEXT_RUN_COMMAND, DynCredentialPresenter,
    DynCredentialSource, DynSourceContext, PRESENTER_DECLARATION, PRESENTER_MERGE,
    PRESENTER_PRESENT, PRESENTER_REQUIRES, PRESENTER_RESPOND, SOURCE_ACQUIRE, SOURCE_PROBE,
    SOURCE_YIELDS, StableCredentialPresenterDyn, StableCredentialSourceDyn, StableSourceContext,
};
use crate::credential_wire::{self, ERR, OK, Reply};
use crate::seam::panic_text;
use crate::vtable::dynify;
use anyhow::Context as _;
use futures::StreamExt as _;
use hcore::diagnostic::Stage;
use hplugin::credential::source::{
    Acquired, CommandRequest, CredentialSource, ProbeOutcome, SourceContext, Yield,
};
use hplugin::credential::{
    AcceptedField, CredentialPresenter, MergeRequest, Merged, PresentRequest, PresenterDecl,
    Rendered, RespondRequest,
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
        Some(Reply::Err(err)) => Err(plugin_abi::convert::error_from_bytes(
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

impl CredentialPresenter for PluginPresenter {
    fn name(&self) -> &str {
        &self.name
    }

    fn declaration(&self) -> PresenterDecl {
        self.decl.clone()
    }

    fn present(&self, req: &PresentRequest) -> anyhow::Result<Rendered> {
        self.call(PRESENTER_PRESENT, "present", Stage::Run, request(req)?)
    }

    fn requires(&self, config: &serde_json::Value) -> anyhow::Result<Vec<AcceptedField>> {
        self.call(
            PRESENTER_REQUIRES,
            "requires",
            Stage::Parse,
            request(config)?,
        )
    }

    fn merge(&self, req: &MergeRequest) -> anyhow::Result<Merged> {
        self.call(PRESENTER_MERGE, "merge", Stage::Run, request(req)?)
    }

    fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        self.call(PRESENTER_RESPOND, "respond", Stage::Run, request(req)?)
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
    /// one answers its context calls from `ctx`, which it borrows for no
    /// longer than this call.
    async fn invoke<T: DeserializeOwned>(
        &self,
        method: u32,
        what: &str,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<T> {
        let component = self.component();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<CtxCall>();
        let env = Arc::new(EnvSlot::default());
        // Declared before the plugin's future, so it drops after it: the
        // pointer it holds is never read once this call is over.
        let _clear = env.fill(ctx);
        let handle = HostSourceContext::wrap(ctx.root().to_path_buf(), Arc::clone(&env), tx);
        let body = request(config)?;
        let fut = self.handle.invoke(method, body, handle);
        let mut fut = std::pin::pin!(fut);
        let mut serving = futures::stream::FuturesUnordered::new();
        let reply = loop {
            tokio::select! {
                reply = &mut fut => break reply,
                Some(call) = rx.recv() => serving.push(serve(ctx, call)),
                Some(()) = serving.next(), if !serving.is_empty() => {}
            }
        };
        answer(&reply, Stage::Run, &self.plugin, &component)
            .with_context(|| format!("credential source `{component}` during {what}"))
    }
}

#[async_trait::async_trait]
impl CredentialSource for PluginSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn yields(&self, config: &serde_json::Value) -> anyhow::Result<Yield> {
        let component = self.component();
        let body = request(config)?;
        let reply = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.handle.call(SOURCE_YIELDS, body)
        }))
        .map_err(|p| {
            anyhow::anyhow!(
                "credential source `{component}` panicked during yields: {}",
                panic_text(p.as_ref())
            )
        })?;
        answer(&reply, Stage::Parse, &self.plugin, &component)
    }

    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        self.invoke(SOURCE_PROBE, "probe", ctx, config).await
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        self.invoke(SOURCE_ACQUIRE, "acquire", ctx, config).await
    }
}

/// A context call the plugin made that waits, answered by the source call
/// that handed the context out.
enum CtxCall {
    Resolves {
        program: String,
        runner: Option<String>,
        reply: tokio::sync::oneshot::Sender<SVec<u8>>,
    },
    RunCommand {
        req: CommandRequest,
        reply: tokio::sync::oneshot::Sender<SVec<u8>>,
    },
}

/// `call` answered from `ctx`. A failure is the host's, sent back as a
/// callback's is. A plugin that stopped waiting gets nothing: its call is
/// over, so the answer has nowhere to go.
async fn serve(ctx: &dyn SourceContext, call: CtxCall) {
    let (answer, reply) = match call {
        CtxCall::Resolves {
            program,
            runner,
            reply,
        } => (
            host_reply(ctx.resolves(&program, runner.as_deref()).await),
            reply,
        ),
        CtxCall::RunCommand { req, reply } => (host_reply(ctx.run_command(req).await), reply),
    };
    if reply.send(answer).is_err() {
        tracing::debug!("a credential source stopped waiting for its context call");
    }
}

/// The host's answer to a context call.
fn host_reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| serde_json::to_vec(&v).context("encoding a context answer"));
    match encoded {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => credential_wire::reply(ERR, &plugin_abi::convert::callback_error_bytes(&e)),
    }
}

/// The engine's context, for the synchronous `env` lookup, for exactly as
/// long as the source call that handed it out.
#[derive(Default)]
struct EnvSlot(Mutex<Option<CtxPtr>>);

/// A lifetime-erased pointer to the call's context.
struct CtxPtr(*const (dyn SourceContext + 'static));

// SAFETY: the pointee is `Send + Sync` (`SourceContext`'s bounds); the pointer
// is only dereferenced under `EnvSlot`'s lock, while it is valid.
unsafe impl Send for CtxPtr {}

/// Clears the slot when the call ends, however it ends.
struct ClearOnDrop(Arc<EnvSlot>);

impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        *self.0.0.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

impl EnvSlot {
    fn fill(self: &Arc<Self>, ctx: &dyn SourceContext) -> ClearOnDrop {
        let ptr: *const (dyn SourceContext + '_) = ctx;
        // SAFETY: only the trait object's lifetime bound changes. The pointer
        // is read under the lock (`env`), and the guard returned here empties
        // the slot, under the same lock, before `ctx`'s borrow ends.
        let ptr: *const (dyn SourceContext + 'static) = unsafe { std::mem::transmute(ptr) };
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(CtxPtr(ptr));
        ClearOnDrop(Arc::clone(self))
    }

    fn env(&self, name: &str) -> anyhow::Result<Option<String>> {
        let slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ptr) = slot.as_ref() else {
            anyhow::bail!("a credential source's context was used after its call ended");
        };
        // SAFETY: the slot holds the pointer only while the borrow it came
        // from is alive (`fill`), and the lock is held for this read.
        Ok(unsafe { &*ptr.0 }.env(name))
    }
}

/// The host end of a source's context, handed to the plugin for one call.
struct HostSourceContext {
    root: PathBuf,
    env: Arc<EnvSlot>,
    calls: tokio::sync::mpsc::UnboundedSender<CtxCall>,
}

impl HostSourceContext {
    fn wrap(
        root: PathBuf,
        env: Arc<EnvSlot>,
        calls: tokio::sync::mpsc::UnboundedSender<CtxCall>,
    ) -> DynSourceContext {
        dynify(stabby::boxed::Box::new(Self { root, env, calls }))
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
            CONTEXT_ENV => {
                host_reply(decode_req::<String>(&req).and_then(|name| self.env.env(&name)))
            }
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
