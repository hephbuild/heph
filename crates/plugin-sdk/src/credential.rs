//! Guest side of the credential seam (ABI 0.25.0): a plugin's presenters and
//! source kinds wrapped as ABI-stable handles for its `PluginComponents`, and
//! the host's source context wrapped back into the `SourceContext` a source
//! is written against.
//!
//! ```ignore
//! PluginComponents {
//!     presenters: named_presenters(my_plugin::presenters()),
//!     ..PluginComponents::empty()
//! }
//! ```
//!
//! Every call is guarded: a panic in plugin code is the call's error, never
//! an unwind across the `extern "C"` frame (an abort of the host). A source's
//! `probe` and `acquire` run on this cdylib's own runtime; whatever they ask
//! of the context (a program lookup, a command) is answered by the host,
//! which runs the command through its exec runner. A source here spawns
//! nothing and reads no environment of its own.

use crate::seam_panic;
use hplugin::credential::source::{CommandOutput, CommandRequest, CredentialSource, SourceContext};
use hplugin::credential::{CredentialPresenter, MergeRequest, PresentRequest, RespondRequest};
use hplugin_stabby::abi::{
    CONTEXT_ENV, CONTEXT_RESOLVES, CONTEXT_ROOT, CONTEXT_RUN_COMMAND, DynCredentialPresenter,
    DynCredentialSource, DynSourceContext, NamedPresenter, NamedSource, PRESENTER_DECLARATION,
    PRESENTER_MERGE, PRESENTER_PRESENT, PRESENTER_REQUIRES, PRESENTER_RESPOND, SOURCE_ACQUIRE,
    SOURCE_PROBE, SOURCE_YIELDS, StableCredentialPresenter, StableCredentialSource,
    StableSourceContextDyn as _,
};
use hplugin_stabby::credential_wire::{self, ERR, OK, Reply};
use hplugin_stabby::vtable::dynify;
use serde::Serialize;
use serde::de::DeserializeOwned;
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// `out` as a seam reply: its JSON, or its error.
fn reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| {
        serde_json::to_vec(&v).map_err(|e| anyhow::anyhow!("encoding a credential answer: {e}"))
    });
    match encoded {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => credential_wire::reply(ERR, &plugin_abi::convert::error_bytes(&e)),
    }
}

fn decode<T: DeserializeOwned>(req: &[u8], what: &str) -> anyhow::Result<T> {
    serde_json::from_slice(req).map_err(|e| anyhow::anyhow!("decoding {what}'s request: {e}"))
}

/// The plugin's presenters, each under the local name it reports.
pub fn named_presenters(
    presenters: impl IntoIterator<Item = Arc<dyn CredentialPresenter>>,
) -> SVec<NamedPresenter> {
    presenters
        .into_iter()
        .map(|p| NamedPresenter {
            name: p.name().into(),
            presenter: make_dyn_presenter(p),
        })
        .collect()
}

/// The plugin's source kinds, each under the local name it reports.
pub fn named_sources(
    sources: impl IntoIterator<Item = Arc<dyn CredentialSource>>,
) -> SVec<NamedSource> {
    sources
        .into_iter()
        .map(|s| NamedSource {
            name: s.name().into(),
            source: make_dyn_source(s),
        })
        .collect()
}

/// One presenter as an ABI-stable handle.
pub fn make_dyn_presenter(presenter: Arc<dyn CredentialPresenter>) -> DynCredentialPresenter {
    dynify(stabby::boxed::Box::new(GuestPresenter { presenter }))
}

/// One source kind as an ABI-stable handle.
pub fn make_dyn_source(source: Arc<dyn CredentialSource>) -> DynCredentialSource {
    dynify(stabby::boxed::Box::new(GuestSource { source }))
}

struct GuestPresenter {
    presenter: Arc<dyn CredentialPresenter>,
}

impl GuestPresenter {
    fn dispatch(&self, method: u32, req: &[u8]) -> SVec<u8> {
        let p = &self.presenter;
        match method {
            PRESENTER_DECLARATION => reply(Ok(p.declaration())),
            PRESENTER_PRESENT => {
                reply(decode::<PresentRequest>(req, "present").and_then(|r| p.present(&r)))
            }
            PRESENTER_REQUIRES => {
                reply(decode::<serde_json::Value>(req, "requires").and_then(|c| p.requires(&c)))
            }
            PRESENTER_MERGE => {
                reply(decode::<MergeRequest>(req, "merge").and_then(|r| p.merge(&r)))
            }
            PRESENTER_RESPOND => {
                reply(decode::<RespondRequest>(req, "respond").and_then(|r| p.respond(&r)))
            }
            other => reply::<()>(Err(anyhow::anyhow!(
                "presenter `{}` has no method {other} (a host from a newer ABI?)",
                p.name()
            ))),
        }
    }
}

impl StableCredentialPresenter for GuestPresenter {
    extern "C" fn invoke(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        seam_panic::catch(|| self.dispatch(method, &req)).unwrap_or_else(|panic| {
            reply::<()>(Err(anyhow::anyhow!(
                "credential presenter `{}` panicked: {panic}",
                self.presenter.name()
            )))
        })
    }
}

struct GuestSource {
    source: Arc<dyn CredentialSource>,
}

/// The host's context handle, owned by one call's future.
struct HostCtx(DynSourceContext);

// SAFETY: the handle is an owned `Box<dyn StableSourceContext + Send + Sync>`
// on the host side; `dynptr!` does not carry the auto traits itself.
unsafe impl Send for HostCtx {}
// SAFETY: as above.
unsafe impl Sync for HostCtx {}

/// The host's context, as the `SourceContext` a source is written against.
struct GuestSourceContext {
    host: HostCtx,
    root: PathBuf,
}

fn host_answer<T: DeserializeOwned>(bytes: &[u8], what: &str) -> anyhow::Result<T> {
    match credential_wire::decode(bytes) {
        Some(Reply::Ok(json)) => serde_json::from_slice(json)
            .map_err(|e| anyhow::anyhow!("decoding the host's answer to {what}: {e}")),
        Some(Reply::Err(err)) => Err(plugin_abi::convert::error_from_bytes(
            err,
            hplugin::diagnostic::Stage::Run,
            None,
            None,
        )),
        None => anyhow::bail!("the host sent a malformed answer to {what}"),
    }
}

fn encode<T: Serialize + ?Sized>(value: &T) -> SVec<u8> {
    // Plain data (strings and a duration): encoding it cannot fail.
    SVec::from(serde_json::to_vec(value).unwrap_or_default().as_slice())
}

impl GuestSourceContext {
    fn new(host: DynSourceContext) -> anyhow::Result<Self> {
        let root: String = host_answer(&host.call(CONTEXT_ROOT, SVec::new()), "root")?;
        Ok(Self {
            host: HostCtx(host),
            root: PathBuf::from(root),
        })
    }
}

#[async_trait::async_trait]
impl SourceContext for GuestSourceContext {
    fn root(&self) -> &Path {
        &self.root
    }

    fn env(&self, name: &str) -> Option<String> {
        // The host's answer, or nothing: a lookup the host could not make
        // reads as unset, as a variable it does not have would.
        host_answer(&self.host.0.call(CONTEXT_ENV, encode(name)), "env")
            .ok()
            .flatten()
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let bytes = self
            .host
            .0
            .invoke(CONTEXT_RESOLVES, encode(&(program, runner)))
            .await;
        host_answer(&bytes, "resolves")
    }

    async fn run_command(&self, req: CommandRequest) -> anyhow::Result<CommandOutput> {
        let bytes = self.host.0.invoke(CONTEXT_RUN_COMMAND, encode(&req)).await;
        host_answer(&bytes, "run_command")
    }
}

impl StableCredentialSource for GuestSource {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8> {
        let s = &self.source;
        seam_panic::catch(|| match method {
            SOURCE_YIELDS => {
                reply(decode::<serde_json::Value>(&req, "yields").and_then(|c| s.yields(&c)))
            }
            other => reply::<()>(Err(anyhow::anyhow!(
                "source `{}` has no synchronous method {other}",
                s.name()
            ))),
        })
        .unwrap_or_else(|panic| {
            reply::<()>(Err(anyhow::anyhow!(
                "credential source `{}` panicked: {panic}",
                s.name()
            )))
        })
    }

    extern "C" fn invoke<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        ctx: DynSourceContext,
    ) -> DynFuture<'a, SVec<u8>> {
        let source = Arc::clone(&self.source);
        let ctx = HostCtx(ctx);
        let body = async move {
            let ctx = GuestSourceContext::new(ctx.0)?;
            let config = decode::<serde_json::Value>(&req, "a source call")?;
            match method {
                SOURCE_PROBE => serde_json::to_vec(&source.probe(&ctx, &config).await?)
                    .map_err(anyhow::Error::from),
                SOURCE_ACQUIRE => serde_json::to_vec(&source.acquire(&ctx, &config).await?)
                    .map_err(anyhow::Error::from),
                other => anyhow::bail!("source `{}` has no method {other}", source.name()),
            }
        };
        let name = self.source.name().to_owned();
        let fut = crate::serve::spawn_credential_call(body, name);
        dynify(stabby::boxed::Box::new(fut))
    }
}

/// The reply of a finished source call, its answer already JSON.
pub(crate) fn source_reply(out: anyhow::Result<Vec<u8>>) -> SVec<u8> {
    match out {
        Ok(json) => credential_wire::reply(OK, &json),
        Err(e) => credential_wire::reply(ERR, &plugin_abi::convert::error_bytes(&e)),
    }
}
