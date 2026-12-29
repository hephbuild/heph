//! Host side of a cdylib's cache backends (ABI 0.26.0): each loaded handle
//! wrapped as the `hplugin::cache_backend` traits the engine dispatches a
//! cache scheme to, so a backend from a plugin is driven exactly as a
//! builtin one would be.
//!
//! Requests cross as serde-JSON of `hplugin::cache_backend::wire`; replies as
//! a [`backend_wire`](crate::backend_wire) envelope, whose failure kind comes
//! back as a [`BackendFailure`] marker. The context goes the other way: the
//! plugin owns it for the instance's life and asks it for the cache
//! credential's material, which the host fetches on its own runtime.

use crate::abi::{
    BACKEND_CLOSE, BACKEND_DECLARATION, BACKEND_EXISTS, BACKEND_GET_TO_FILE, BACKEND_LIST_NAMES,
    BACKEND_PUT_FROM_FILE, BACKEND_READ_SMALL, BACKEND_WRITE_SMALL, CONTEXT_MATERIAL,
    DynBackendContext, DynCacheBackend, StableBackendContext, StableCacheBackendDyn,
};
use crate::backend_wire::{self, KIND_AUTH, KIND_OTHER, KIND_SKIP, Reply};
use crate::seam::panic_text;
use crate::vtable::dynify;
use anyhow::Context as _;
use hcore::diagnostic::Stage;
use hplugin::cache_backend::wire::{
    FileRequest, InstanceRequest, KeyRequest, OpenReply, PrefixRequest,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, BackendFailure, CacheBackend, CacheBackendFactory, FailureKind,
    OpenRequest, Opened,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// `value` as a request body.
fn request<T: Serialize + ?Sized>(value: &T) -> anyhow::Result<SVec<u8>> {
    let json = serde_json::to_vec(value).context("encoding a cache backend request")?;
    Ok(SVec::from(json.as_slice()))
}

/// The error a failure reply carries, its kind re-attached as the marker.
fn failure(kind: u32, error: &[u8], plugin: Option<&str>) -> anyhow::Error {
    let err = plugin_abi::convert_stabby::error_from_bytes(error, Stage::Run, plugin, None);
    match kind {
        KIND_AUTH => BackendFailure::auth(err),
        KIND_SKIP => BackendFailure::skip(err),
        _ => err,
    }
}

/// A reply's answer body, or the error it carries.
fn ok_body<'r>(reply: &'r [u8], plugin: &str, what: &str) -> anyhow::Result<&'r [u8]> {
    match backend_wire::decode(reply) {
        Some(Reply::Ok(body)) => Ok(body),
        Some(Reply::Err { kind, error }) => Err(failure(kind, error, Some(plugin))),
        None => anyhow::bail!(
            "{what}: plugin `{plugin}` sent a malformed reply (built against another heph ABI?)"
        ),
    }
}

/// A reply's JSON answer as `T`, or the error it carries.
fn answer<T: DeserializeOwned>(reply: &[u8], plugin: &str, what: &str) -> anyhow::Result<T> {
    let body = ok_body(reply, plugin, what)?;
    serde_json::from_slice(body)
        .with_context(|| format!("decoding {what}'s answer from plugin `{plugin}`"))
}

/// The host's reply to a context call: its JSON, or its error and kind.
fn host_reply<T: Serialize>(out: anyhow::Result<T>) -> SVec<u8> {
    let encoded = out.and_then(|v| serde_json::to_vec(&v).context("encoding a context answer"));
    match encoded {
        Ok(json) => backend_wire::ok(&json),
        Err(e) => {
            let kind = match BackendFailure::kind_of(&e) {
                FailureKind::Auth => KIND_AUTH,
                FailureKind::Skip => KIND_SKIP,
                FailureKind::Other => KIND_OTHER,
            };
            backend_wire::err(kind, &plugin_abi::convert_stabby::callback_error_bytes(&e))
        }
    }
}

/// A call into the plugin, a panic on the host's side of it caught. It
/// cannot catch one in the plugin: a panic does not unwind out of an
/// `extern "C"` frame, it aborts the process there. The SDK catches a
/// plugin's panic on its own side, before that frame; a plugin built some
/// other way must do the same.
fn guarded<R>(component: &str, what: &str, f: impl FnOnce() -> R) -> anyhow::Result<R> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_err(|p| {
        anyhow::anyhow!(
            "cache backend `{component}` panicked during {what}: {}",
            panic_text(p.as_ref())
        )
    })
}

/// The plugin's handle, shared by the kind and every instance it opened.
struct Shared {
    plugin: String,
    /// The local name the plugin exported it under (`<plugin>.<name>`).
    name: String,
    handle: DynCacheBackend,
}

// SAFETY: the handle is an owned `Box<dyn StableCacheBackend + Send + Sync>`
// on the plugin side; the `dynptr!` wrapper does not carry the auto traits
// itself, so they are asserted here as for every other seam handle.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

impl Shared {
    fn component(&self) -> String {
        format!("{}.{}", self.plugin, self.name)
    }
}

/// A cdylib's cache backend kind, as the engine registers it.
pub struct PluginBackend {
    shared: Arc<Shared>,
    /// Read once, at load: a declaration is static.
    decl: BackendDecl,
}

impl PluginBackend {
    /// Wrap `handle`, reading its declaration. A plugin whose declaration
    /// does not decode fails its load.
    pub fn new(plugin: &str, name: String, handle: DynCacheBackend) -> anyhow::Result<Self> {
        let shared = Shared {
            plugin: plugin.to_owned(),
            name,
            handle,
        };
        let component = shared.component();
        let reply = guarded(&component, "declaration", || {
            shared.handle.call(BACKEND_DECLARATION, SVec::new())
        })?;
        let decl = answer(&reply, plugin, &component)
            .with_context(|| format!("reading the declaration of cache backend `{component}`"))?;
        Ok(Self {
            shared: Arc::new(shared),
            decl,
        })
    }
}

#[async_trait::async_trait]
impl CacheBackendFactory for PluginBackend {
    fn name(&self) -> &str {
        &self.shared.name
    }

    fn declaration(&self) -> BackendDecl {
        self.decl.clone()
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        let component = self.shared.component();
        let slot = Arc::new(CtxSlot(Mutex::new(Some(ctx))));
        // Closed unless the open succeeds: a failed or abandoned open leaves
        // the plugin holding a context that answers nothing.
        let mut unopened = CloseOnDrop(Some(Arc::clone(&slot)));
        let handle = HostBackendContext::wrap(
            Arc::clone(&slot),
            tokio::runtime::Handle::try_current().ok(),
        );
        let body = request(&req)?;
        let fut = guarded(&component, "open", || self.shared.handle.open(body, handle))?;
        let reply = fut.await;
        // An `Ok` reply the host cannot decode leaves the plugin's instance
        // open, unnamed: without its id the host cannot close it. Its context
        // is closed below (`unopened`), so it reaches nothing of the host's;
        // it lives until the plugin unloads. `OpenReply` reads a missing
        // field as its default, so only a malformed reply gets here.
        let OpenReply { id, remedy } = answer(&reply, &self.shared.plugin, &component)
            // Of the address only the scheme: the rest may hold a password.
            .with_context(|| {
                format!(
                    "cache backend `{component}` opening a `{}://` cache",
                    req.scheme()
                )
            })?;
        unopened.0 = None;
        Ok(Opened {
            backend: Arc::new(PluginInstance {
                shared: Arc::clone(&self.shared),
                id,
                ctx: slot,
            }),
            remedy,
        })
    }
}

/// One opened cache, its calls naming the plugin's instance. Dropping it
/// closes the instance and the context it was opened with.
struct PluginInstance {
    shared: Arc<Shared>,
    id: u64,
    ctx: Arc<CtxSlot>,
}

impl PluginInstance {
    async fn invoke(&self, method: u32, what: &str, req: SVec<u8>) -> anyhow::Result<SVec<u8>> {
        let component = self.shared.component();
        let fut = guarded(&component, what, || self.shared.handle.invoke(method, req))?;
        Ok(fut.await)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        method: u32,
        what: &str,
        req: SVec<u8>,
    ) -> anyhow::Result<T> {
        let reply = self.invoke(method, what, req).await?;
        answer(&reply, &self.shared.plugin, &self.during(what))
    }

    fn during(&self, what: &str) -> String {
        format!("cache backend `{}` during {what}", self.shared.component())
    }

    fn key(&self, key: &str) -> KeyRequest {
        KeyRequest {
            id: self.id,
            key: key.to_owned(),
        }
    }

    fn file(&self, key: &str, path: &Path) -> FileRequest {
        FileRequest {
            id: self.id,
            key: key.to_owned(),
            path: path.to_path_buf(),
        }
    }
}

#[async_trait::async_trait]
impl CacheBackend for PluginInstance {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let req = request(&self.file(key, dest))?;
        self.call(BACKEND_GET_TO_FILE, "get_to_file", req).await
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        let req = request(&self.file(key, src))?;
        self.call(BACKEND_PUT_FROM_FILE, "put_from_file", req).await
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let req = request(&self.key(key))?;
        let reply = self.invoke(BACKEND_READ_SMALL, "read_small", req).await?;
        let what = self.during("read_small");
        let body = ok_body(&reply, &self.shared.plugin, &what)?;
        let object = backend_wire::decode_small(body)
            .with_context(|| format!("{what}: a malformed answer"))?;
        Ok(object.map(<[u8]>::to_vec))
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let header = serde_json::to_vec(&self.key(key)).context("encoding write_small")?;
        let req = backend_wire::write_small_request(&header, bytes)
            .context("encoding write_small: header too long")?;
        self.call(BACKEND_WRITE_SMALL, "write_small", req).await
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        let req = request(&self.key(key))?;
        self.call(BACKEND_EXISTS, "exists", req).await
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let req = request(&PrefixRequest {
            id: self.id,
            prefix: prefix.to_owned(),
        })?;
        self.call(BACKEND_LIST_NAMES, "list_names", req).await
    }
}

impl Drop for PluginInstance {
    fn drop(&mut self) {
        self.ctx.close();
        let what = self.during("close");
        let closed = request(&InstanceRequest { id: self.id }).and_then(|req| {
            let reply = guarded(&self.shared.component(), "close", || {
                self.shared.handle.call(BACKEND_CLOSE, req)
            })?;
            answer::<()>(&reply, &self.shared.plugin, &what)
        });
        if let Err(e) = closed {
            tracing::debug!(error = format!("{e:#}"), "closing a cache backend instance");
        }
    }
}

/// The engine's context for one instance, until the instance closes.
struct CtxSlot(Mutex<Option<Arc<dyn BackendContext>>>);

impl CtxSlot {
    fn get(&self) -> Option<Arc<dyn BackendContext>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn close(&self) {
        // Released here, not when the plugin drops its handle: the engine's
        // context (its credential cell) outlives no instance.
        drop(self.0.lock().unwrap_or_else(|e| e.into_inner()).take());
    }
}

/// Closes a context on drop, unless emptied first.
struct CloseOnDrop(Option<Arc<CtxSlot>>);

impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        if let Some(slot) = self.0.take() {
            slot.close();
        }
    }
}

/// The host end of a backend's context, owned by the plugin.
struct HostBackendContext {
    slot: Arc<CtxSlot>,
    /// The runtime `open` ran on: the context's own work runs there, never
    /// on the plugin's runtime, which has no reactor of the host's.
    runtime: Option<tokio::runtime::Handle>,
}

impl HostBackendContext {
    fn wrap(slot: Arc<CtxSlot>, runtime: Option<tokio::runtime::Handle>) -> DynBackendContext {
        dynify(stabby::boxed::Box::new(Self { slot, runtime }))
    }
}

/// A spawned task, aborted when its waiter stops waiting.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Future for AbortOnDrop<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.0).poll(cx)
    }
}

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn closed() -> anyhow::Error {
    anyhow::anyhow!("a cache backend's context was used after its cache was closed")
}

impl StableBackendContext for HostBackendContext {
    extern "C" fn call(&self, method: u32, _: SVec<u8>) -> SVec<u8> {
        host_reply::<()>(Err(anyhow::anyhow!(
            "unknown cache backend context call {method}"
        )))
    }

    extern "C" fn invoke<'a>(&'a self, method: u32, _: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let ctx = match method {
            CONTEXT_MATERIAL => self.slot.get().ok_or_else(closed),
            other => Err(anyhow::anyhow!(
                "unknown cache backend context call {other}"
            )),
        };
        let runtime = self.runtime.clone();
        let fut = async move {
            let ctx = match ctx {
                Ok(ctx) => ctx,
                Err(e) => return host_reply::<()>(Err(e)),
            };
            let material = match runtime {
                // The plugin polls this from its own runtime; a `JoinHandle`
                // needs none to be polled.
                Some(rt) => AbortOnDrop(rt.spawn(async move { ctx.material().await }))
                    .await
                    .unwrap_or_else(|e| Err(anyhow::anyhow!("fetching the material: {e}"))),
                // No host runtime (a test harness): inline, as an executor
                // wrapped without one is.
                None => ctx.material().await,
            };
            host_reply(material)
        };
        dynify(stabby::boxed::Box::new(fut))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::abi::StableBackendContextDyn as _;
    use hplugin::credential::Material;
    use std::time::Duration;
    use tokio::sync::Notify;

    /// Tells `dropped` when the fetch holding it is gone.
    struct Guard(Arc<Notify>);

    impl Drop for Guard {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    /// A credential that never arrives.
    struct Pending {
        started: Arc<Notify>,
        dropped: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl BackendContext for Pending {
        async fn material(&self) -> anyhow::Result<Material> {
            let _guard = Guard(Arc::clone(&self.dropped));
            self.started.notify_one();
            std::future::pending().await
        }
    }

    /// The plugin dropping its material request (its own call was dropped)
    /// stops the fetch the host spawned for it, rather than leaving it
    /// running on the host's runtime.
    #[test]
    fn a_dropped_material_request_stops_the_hosts_fetch() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let (started, dropped) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let ctx: Arc<dyn BackendContext> = Arc::new(Pending {
            started: Arc::clone(&started),
            dropped: Arc::clone(&dropped),
        });
        let slot = Arc::new(CtxSlot(Mutex::new(Some(ctx))));
        let handle = HostBackendContext::wrap(slot, Some(rt.handle().clone()));
        rt.block_on(async {
            tokio::select! {
                _ = handle.invoke(CONTEXT_MATERIAL, SVec::new()) => {
                    panic!("a pending credential answered");
                }
                () = started.notified() => {}
            }
            tokio::time::timeout(Duration::from_secs(10), dropped.notified())
                .await
                .expect("the host's fetch outlived the request that wanted it");
        });
    }
}
