//! Guest side of the native (mux-free) stable transport: wrap an author's
//! `Provider` / `ManagedDriver` as [`StableProvider`] / [`StableManagedDriver`].
//!
//! Cold requests/responses cross as protobuf `pb::Frame` bytes (the response `Body`
//! the mux serve loop would have sent, returned directly instead). `get` receives
//! the host executor natively ([`DynExecutor`]) so the plugin's hot callbacks are
//! direct calls — no mux, no channels, no task spawn (see ai-docs/PERFORMANCE.md).

use crate::guest::GuestExecutor;
use crate::seam_panic::{self, SeamLabel};
use anyhow::{Context, Result};
use buffa::Message;
use hcore::hartifactcontent::tar::TarPacker;
use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
use hcore::hasync::StdCancellationToken;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunInput, ManagedRunRequest};
use hmodel::htpkg::PkgBuf;
use hplugin::driver::{
    ApplyTransitiveRequest, ConfigRequest as DriverConfigRequest, ParseRequest, RunInput,
    RunRequest, inputartifact,
};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, FunctionCaller, PluginFn, PluginFnDef};
use hplugin::hook::Hook;
use hplugin::provider::{
    ConfigRequest, GetError, GetRequest, ListPackagesRequest, ListRequest, ProbeRequest, Provider,
    ProviderExecutor,
};
use hplugin_stabby::abi::{
    DynExecutor, DynFunctionRegistry, DynItemStream, DynPluginFunctions, NamedFunction,
    StableCancel, StableFunctionRegistryDyn, StableHook, StableItemStreamDyn, StableManagedDriver,
    StableMeta, StablePluginFunctions, StableProvider,
};
use hplugin_stabby::seam::{encode_svec, item_stream, panic_text};
use hplugin_stabby::vtable::dynify;
use plugin_abi::convert;
use plugin_abi::convert::{absent_not_empty, required, required_msg};
use plugin_abi::pb;
use plugin_abi::pb::frame::Body;
use plugin_abi::{error_body, wire_error};
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::vec::Vec as SVec;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// The cdylib's own tokio runtime. A loaded cdylib's statically-linked tokio is a
/// separate instance from the host's, so async work that touches the reactor (a
/// driver `run` shelling out via `proc_exec`) must run here, not on the host
/// worker that polls our returned future. Sized like the engine's runtime
/// (plugin-go parks workers via `block_in_place` per subprocess chunk).
fn cdylib_runtime() -> &'static tokio::runtime::Runtime {
    use std::sync::OnceLock;
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        let n = std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(8);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(n)
            .max_blocking_threads(8 * n + 64)
            .thread_name("heph-plugin-worker")
            .enable_all()
            .build()
            .expect("build cdylib plugin runtime")
    })
}

/// The cdylib runtime's handle, for the plugin's own construction code: what
/// a plugin's memoizers spawn on (`Memoizer::with_tag_task`). Handed to
/// constructors at `create` time — the plugin never discovers a runtime, and
/// `heph_plugin_create` runs on a host thread where `Handle::current()` would
/// be wrong or absent.
pub fn cdylib_runtime_handle() -> tokio::runtime::Handle {
    cdylib_runtime().handle().clone()
}

/// Awaits a seam task's `JoinHandle` from the wrapper future the host polls.
///
/// **Abort-on-drop**: the host dropping the wrapper (rather than cancelling
/// cooperatively) is the only stop signal for entry points with no
/// `CancelRegistry` wiring (`list`, `list_packages`, `call_function`), so the
/// spawned body is aborted when the wrapper goes away. The cooperative path
/// (`await_with_cancel` host-side) cancels then keeps polling — it never
/// drops, so it is unaffected.
///
/// The completion wake crosses from a plugin-runtime worker to the host's
/// waker through the stabby seam — plain waker forwarding, which is trusted:
/// the dropped-wake hazard this wrapper used to insure with
/// `hcore::blocking::Backstop` failed to reproduce across ~40M wakes
/// (docs/CONCURRENCY_MEASUREMENTS.md §2), and that registry no longer exists.
///
/// `JoinHandle::poll` is runtime-free, so polling this from a host worker (or
/// a plain `futures::executor::block_on`) is sound — `hook_on_events` is the
/// in-tree precedent of a guest `JoinHandle` awaited across the seam.
struct SeamTask<T> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T> std::future::Future for SeamTask<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.get_mut().handle).poll(cx)
    }
}

impl<T> Drop for SeamTask<T> {
    fn drop(&mut self) {
        // No-op on a finished task; stops an abandoned body otherwise.
        self.handle.abort();
    }
}

/// Spawn an ABI entry point's body onto the plugin runtime and return the
/// wrapper future handed back across the seam.
///
/// **Seam invariant — eager start**: the body starts running the moment the
/// `extern "C"` entry point is called, *before* the host first polls the
/// returned future. Request decode, `CancelRegistry::enter`, `note_dep`
/// inserts — any prefix of the body — may already have happened by first poll.
/// `enter` stays INSIDE the spawned body so a cancel racing ahead of the spawn
/// is parked in `precancelled` and applied when the body enters, never lost.
///
/// A panicking body surfaces as `JoinError::is_panic` (tokio's task harness is
/// the `catch_unwind`) and is mapped to an error payload via `mk_err` — never
/// `resume_unwind`, since this wrapper's poll runs inside the host's
/// `extern "C"` shim where an unwind would abort the process. A
/// runtime-shutdown `JoinError` maps to an error the same way. The body is
/// [`seam_panic::guarded`], so its panic's text reaches the error and not std's
/// hook on stderr.
fn spawn_seam<T, F>(
    label: &Arc<SeamLabel>,
    method: &'static str,
    key: String,
    fut: F,
    mk_err: fn(String) -> T,
) -> impl Future<Output = T> + Send + 'static
where
    F: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let task = SeamTask {
        handle: hcore::hmemoizer::spawn_on_with_cycle_ctx(
            cdylib_runtime().handle(),
            seam_panic::guarded(fut),
        ),
    };
    let label = Arc::clone(label);
    async move {
        match task.await {
            Ok(v) => v,
            Err(e) if e.is_panic() => {
                let payload = e.into_panic();
                mk_err(label.panicked(method, &key, panic_text(payload.as_ref())))
            }
            Err(_) => mk_err(label.aborted(method, &key)),
        }
    }
}

/// A component's local name for seam diagnostics: what its `config()`
/// reports (empty for a component with no local name), `<unnamed>` when
/// `config()` failed or panicked.
fn seam_local(configured: Result<Result<String>, String>) -> String {
    match configured {
        Ok(Ok(n)) => n,
        _ => "<unnamed>".to_owned(),
    }
}

/// Render a pb addr for seam diagnostics (no full `Addr` reconstruction).
fn pb_addr_key(a: Option<&pb::Addr>) -> String {
    match a {
        Some(a) => format!(
            "//{}:{}",
            a.package.as_deref().unwrap_or_default(),
            a.name.as_deref().unwrap_or_default()
        ),
        None => String::new(),
    }
}

/// A dispatch method id as the generated enum. `None` for an id this build
/// does not know, which the dispatch answers with `Error{Unimplemented}`.
fn method_id<E: buffa::Enumeration>(method: u32) -> Option<E> {
    i32::try_from(method).ok().and_then(E::from_i32)
}

/// Decode a request, naming it on failure. A request that does not decode is
/// an error frame — never a defaulted request run as if the host had sent it.
fn decode_req<M: buffa::Message>(bytes: &[u8], what: &str) -> Result<M> {
    plugin_abi::decode::<M>(bytes).with_context(|| format!("decoding {what}"))
}

/// Encode `body` as the `pb::Frame` that crosses the seam: a unary reply, or
/// one item of a response stream.
fn frame_bytes(body: Body) -> SVec<u8> {
    encode_svec(&plugin_abi::frame(body))
}

/// A reply known before any plugin code runs (a request that does not decode,
/// an unimplemented method), as the future an entry point returns.
fn ready<'a, T>(value: T) -> DynFuture<'a, T>
where
    T: stabby::IStable + stabby::abi::IDeterminantProvider<()> + Send + 'a,
{
    dynify(stabby::boxed::Box::new(std::future::ready(value)))
}

/// Lazily map a provider's fallible item iterator into encoded `StreamItem` frames,
/// terminating with a `StreamEnd{error}` frame if an item errors. A clean end emits
/// no terminal frame (the empty `next` signals it).
fn frame_iter<T: 'static>(
    mut iter: Box<dyn Iterator<Item = Result<T>> + Send>,
    encode_item: fn(T) -> Vec<u8>,
) -> impl Iterator<Item = SVec<u8>> + Send + 'static {
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        match iter.next() {
            Some(Ok(t)) => Some(frame_bytes(Body::from(pb::StreamItem {
                item: Some(encode_item(t)),
                ..Default::default()
            }))),
            Some(Err(e)) => {
                done = true;
                Some(frame_bytes(stream_err(&e)))
            }
            None => {
                done = true;
                None
            }
        }
    })
}

/// A response stream that fails immediately with `msg` (one `StreamEnd{error}`):
/// a panic's text.
fn error_item_stream(msg: String) -> DynItemStream {
    item_stream(std::iter::once(frame_bytes(Body::from(pb::StreamEnd {
        error: wire_error(pb::error::Kind::Other, msg).into(),
        ..Default::default()
    }))))
}

/// A response stream that fails immediately with `e` (one `StreamEnd{error}`).
fn err_item_stream(e: &anyhow::Error) -> DynItemStream {
    item_stream(std::iter::once(frame_bytes(stream_err(e))))
}

/// A response stream for an unimplemented streaming method — the stream-shaped
/// counterpart of [`unimplemented`], carrying `Error{Unimplemented}` so a newer
/// host falls back instead of failing hard.
fn unimplemented_item_stream(method: u32) -> DynItemStream {
    let body = Body::from(pb::StreamEnd {
        error: wire_error(
            pb::error::Kind::Unimplemented,
            format!("dispatch method {method} not implemented"),
        )
        .into(),
        ..Default::default()
    });
    item_stream(std::iter::once(frame_bytes(body)))
}

/// Wrap a real provider as an ABI-stable [`hplugin_stabby::abi::DynProvider`] handle
/// (in-process; the cdylib entry produces the same handle across the boundary).
pub fn make_dyn_provider(provider: Arc<dyn Provider>) -> hplugin_stabby::abi::DynProvider {
    provider_handle(None, provider)
}

/// [`make_dyn_provider`] for a cdylib's provider: `plugin` (its
/// [`CreateConfig::name`](plugin_abi::convert::CreateConfig::name)) names it
/// in a seam diagnostic, `plugin `go` panicked in provider `go` during get(…)`.
pub fn make_dyn_plugin_provider(
    plugin: &str,
    provider: Arc<dyn Provider>,
) -> hplugin_stabby::abi::DynProvider {
    provider_handle(Some(plugin), provider)
}

fn provider_handle(
    plugin: Option<&str>,
    provider: Arc<dyn Provider>,
) -> hplugin_stabby::abi::DynProvider {
    // Captured once for seam diagnostics (panic messages) — `config` is static
    // metadata; calling it lazily on the error path would run author code
    // inside the extern shim's poll.
    let local = seam_local(seam_panic::catch(|| {
        provider.config(ConfigRequest {}).map(|r| r.name)
    }));
    dynify(stabby::boxed::Box::new(StableProviderImpl {
        provider,
        label: Arc::new(SeamLabel::new(plugin, "provider", &local)),
        cancels: Arc::new(CancelRegistry::default()),
    }))
}

/// Wrap a real managed driver as an ABI-stable [`hplugin_stabby::abi::DynManagedDriver`].
pub fn make_dyn_managed_driver(
    driver: Arc<dyn ManagedDriver>,
) -> hplugin_stabby::abi::DynManagedDriver {
    let local = seam_local(seam_panic::catch(|| {
        driver.config(DriverConfigRequest {}).map(|r| r.name)
    }));
    driver_handle(SeamLabel::new(None, "driver", &local), driver)
}

/// [`make_dyn_managed_driver`] for a cdylib's driver: `plugin` (its
/// [`CreateConfig::name`](plugin_abi::convert::CreateConfig::name)) names it
/// `<plugin>.<local>` in a seam diagnostic.
pub fn make_dyn_plugin_managed_driver(
    plugin: &str,
    driver: Arc<dyn ManagedDriver>,
) -> hplugin_stabby::abi::DynManagedDriver {
    let local = seam_local(seam_panic::catch(|| {
        driver.config(DriverConfigRequest {}).map(|r| r.name)
    }));
    driver_handle(SeamLabel::new(Some(plugin), "driver", &local), driver)
}

fn driver_handle(
    label: SeamLabel,
    driver: Arc<dyn ManagedDriver>,
) -> hplugin_stabby::abi::DynManagedDriver {
    dynify(stabby::boxed::Box::new(StableManagedDriverImpl {
        driver,
        label: Arc::new(label),
        cancels: Arc::new(CancelRegistry::default()),
    }))
}

/// Export a managed driver of `plugin` (its
/// [`CreateConfig::name`](plugin_abi::convert::CreateConfig::name)) for a
/// cdylib's `PluginComponents.drivers`, under the local name its own
/// `config()` reports — the name the host registers it by (prefixed with the
/// plugin's). The driver states its name once; a cdylib never repeats it as a
/// literal beside the driver.
///
/// Fails, naming the driver's type, when its `config()` does, or panics: the
/// panic is caught, so a create entry that reports the error instead of
/// aborting keeps the process alive.
pub fn named_managed_driver<D: ManagedDriver + 'static>(
    plugin: &str,
    driver: D,
) -> Result<hplugin_stabby::abi::NamedDriver> {
    let what = || format!("config of driver {}", std::any::type_name::<D>());
    named_driver(plugin, Arc::new(driver), what)
}

/// [`named_managed_driver`] for a driver already boxed, as a plugin's shared
/// driver list hands them out (one list for its cdylib and its in-process
/// tests).
pub fn named_boxed_managed_driver(
    plugin: &str,
    driver: Box<dyn ManagedDriver>,
) -> Result<hplugin_stabby::abi::NamedDriver> {
    named_driver(plugin, Arc::from(driver), || {
        "config of a boxed driver".to_owned()
    })
}

fn named_driver(
    plugin: &str,
    driver: Arc<dyn ManagedDriver>,
    what: impl Fn() -> String,
) -> Result<hplugin_stabby::abi::NamedDriver> {
    let name = match seam_panic::catch(|| driver.config(DriverConfigRequest {})) {
        Ok(config) => config.with_context(&what)?.name,
        Err(msg) => {
            let label = SeamLabel::new(Some(plugin), "driver", "<unnamed>");
            return Err(anyhow::anyhow!(label.panicked("config", "", &msg))).with_context(what);
        }
    };
    Ok(hplugin_stabby::abi::NamedDriver {
        name: name.as_str().into(),
        driver: driver_handle(SeamLabel::new(Some(plugin), "driver", &name), driver),
    })
}

/// In-flight calls keyed by `request_id`, so [`StableCancel::cancel`] can trip the
/// token a running call handed the provider/driver. A cancel that races ahead of
/// its call (arrives before the call registers) is parked in `precancelled` and
/// applied when the call enters — so it is never lost.
///
/// A request id names an engine *request* (`req-{n}`), not a single call — the
/// whole request subtree shares it — so multiple calls can be in flight under
/// one id concurrently. Each keeps its own token, in its own slot under the id;
/// `cancel` trips them all (a request cancel means the whole subtree stops),
/// and a call's guard removes only its own slot.
///
/// A run from a host at 0.19.1 or later is keyed by its own `cancel_key`
/// instead (in `calls`, through [`enter_call`](Self::enter_call)), so the host
/// can cancel that one run — its `timeout` — without stopping its siblings. It
/// is not registered under its request id: the host cancels it by its key when
/// the request is cancelled too, since the run's token is cancelled with the
/// request. A key is never parked (see [`cancel`](Self::cancel)).
#[derive(Default)]
struct CancelRegistry {
    /// Calls in flight by request id, each in its own slot.
    inflight: Mutex<HashMap<Arc<str>, HashMap<u64, StdCancellationToken>>>,
    /// The next slot [`enter`](Self::enter) hands out. Only unique, so it
    /// orders nothing.
    next_slot: AtomicU64,
    precancelled: Mutex<HashSet<String>>,
    /// Runs in flight by their cancel key. One token per key: a key names one
    /// call, and a second call under the same key is refused.
    calls: Mutex<HashMap<Arc<str>, StdCancellationToken>>,
}

impl CancelRegistry {
    /// Register a run under its own cancel key, and return a guard that
    /// deregisters it on drop. Called before the run's dispatch returns to the
    /// host, which sends a cancel for the key only after that, so no cancel for
    /// it can arrive first. A key already in flight is refused: the host mints
    /// each key once, and two calls sharing one would cancel each other.
    fn enter_call(self: &Arc<Self>, key: &str) -> Result<CancelGuard> {
        let token = StdCancellationToken::new();
        let mut calls = self.calls.lock().unwrap_or_else(|e| e.into_inner());
        if calls.contains_key(key) {
            anyhow::bail!("run: cancel key {key:?} is already in flight")
        }
        let key: Arc<str> = key.into();
        calls.insert(Arc::clone(&key), token.clone());
        drop(calls);
        Ok(CancelGuard {
            reg: Arc::clone(self),
            entry: Registered::Call(key),
            token,
        })
    }

    /// Register a fresh token for `id` and return a guard that deregisters on drop.
    /// An empty id (no cancellation wired for this call) is a no-op passthrough.
    ///
    /// Ordering pairs with [`cancel`](Self::cancel): each side *publishes* (the
    /// token into `inflight` / the id into `precancelled`) before it *checks*
    /// the other's map, so whichever side loses the race, at least one of the
    /// two checks observes the other's write — a cancel is applied by one of
    /// them (possibly both; `cancel()` on a token is idempotent), never
    /// dropped. Checking before publishing (the old order) had a window where
    /// `enter` saw no parked cancel and `cancel` saw no in-flight token, losing
    /// the cancel — the eager seam spawn makes that window hittable.
    fn enter(self: &Arc<Self>, id: &str) -> CancelGuard {
        let token = StdCancellationToken::new();
        if id.is_empty() {
            return CancelGuard {
                reg: Arc::clone(self),
                entry: Registered::Nothing,
                token,
            };
        }
        let slot = self.next_slot.fetch_add(1, Ordering::Relaxed);
        let id = {
            let mut map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
            // A sibling call under the same request shares its key; only the
            // first call under an id allocates one.
            let id = match map.get_key_value(id) {
                Some((k, _)) => Arc::clone(k),
                None => Arc::from(id),
            };
            map.entry(Arc::clone(&id))
                .or_default()
                .insert(slot, token.clone());
            id
        };
        if self
            .precancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&*id)
        {
            token.cancel();
        }
        CancelGuard {
            reg: Arc::clone(self),
            entry: Registered::Request { id, slot },
            token,
        }
    }

    /// See [`enter`](Self::enter) for the publish-then-check pairing. A parked
    /// id not consumed here is consumed (and applied) by the next `enter` under
    /// the same id — ids name an engine request, and a cancelled request stays
    /// cancelled, so applying it to that later call is correct.
    ///
    /// A run's cancel key ([`plugin_abi::CANCEL_KEY_PREFIX`]) trips that run
    /// alone, and is never parked: its run registered it before the host could
    /// send this, so a key not in flight names a run that already ended, and
    /// parking it would only leak it.
    fn cancel(&self, id: &str) {
        if id.is_empty() {
            return;
        }
        if id.starts_with(plugin_abi::CANCEL_KEY_PREFIX) {
            if let Some(t) = self.calls.lock().unwrap_or_else(|e| e.into_inner()).get(id) {
                t.cancel();
            }
            return;
        }
        self.precancelled
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string());
        let map = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(tokens) = map.get(id) {
            // Every call in flight under this request id, not just the latest.
            for t in tokens.values() {
                t.cancel();
            }
        }
    }

    /// [`cancel`](Self::cancel), for a run its host stopped at its `timeout`:
    /// the run's token is cancelled as timed out
    /// ([`Cancellable::timed_out`](hcore::hasync::Cancellable::timed_out)).
    /// Only a run's own cancel key names one run; any other id is a plain
    /// cancel, so the stop itself is never lost.
    fn cancel_timed_out(&self, key: &str) {
        if !key.starts_with(plugin_abi::CANCEL_KEY_PREFIX) {
            return self.cancel(key);
        }
        if let Some(t) = self
            .calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
        {
            t.cancel_timed_out();
        }
    }
}

/// Holds a call's cancellation token registered; deregisters on drop.
struct CancelGuard {
    reg: Arc<CancelRegistry>,
    entry: Registered,
    token: StdCancellationToken,
}

/// Where a [`CancelGuard`]'s token is registered.
enum Registered {
    /// An empty request id: no cancellation wired for this call.
    Nothing,
    /// In `inflight`, in its own slot under a request id.
    Request { id: Arc<str>, slot: u64 },
    /// In `calls`, under a run's cancel key.
    Call(Arc<str>),
}

impl Drop for CancelGuard {
    fn drop(&mut self) {
        match &self.entry {
            Registered::Nothing => {}
            Registered::Call(key) => {
                // The key is this guard's alone (`enter_call` refuses a
                // second), so nothing else can be under it; nothing was parked
                // for it either.
                self.reg
                    .calls
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(key);
            }
            Registered::Request { id, slot } => self.leave_request(id, *slot),
        }
    }
}

impl CancelGuard {
    fn token(&self) -> &StdCancellationToken {
        &self.token
    }

    fn leave_request(&self, id: &str, slot: u64) {
        {
            let mut map = self.reg.inflight.lock().unwrap_or_else(|e| e.into_inner());
            // By slot: a request id names an engine request, not a single
            // call, so sibling calls' tokens share this entry — a guard removes
            // only its OWN token, never a sibling's.
            if let Some(tokens) = map.get_mut(id) {
                tokens.remove(&slot);
                if tokens.is_empty() {
                    map.remove(id);
                }
            }
        }
        // A cancelled call consumes its request's parked pre-cancel marker, so
        // a cancelled request with no later `enter` doesn't park its id forever
        // (unbounded in a long-lived LSP/watch process). Safe to consume: every
        // token in flight under this id was already tripped by `cancel`, and
        // any *later* call under this (cancelled) request gets re-cancelled by
        // its own host-side `await_with_cancel`, which observes the
        // already-tripped request token on first poll and sends the cancel
        // again.
        if self.token.is_cancelled() {
            self.reg
                .precancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(id);
        }
    }
}

/// Wraps an author `Provider` as a [`StableProvider`].
pub struct StableProviderImpl {
    pub provider: Arc<dyn Provider>,
    /// What seam diagnostics (panic/abort error messages) call the provider.
    label: Arc<SeamLabel>,
    cancels: Arc<CancelRegistry>,
}

impl StableCancel for StableProviderImpl {
    extern "C" fn cancel(&self, request_id: stabby::string::String) {
        self.cancels.cancel(&request_id);
    }
    extern "C" fn cancel_timed_out(&self, cancel_key: stabby::string::String) {
        self.cancels.cancel_timed_out(&cancel_key);
    }
}

/// Unary reply for a dispatch method the plugin does not implement. A newer host
/// calling a method this (older) plugin predates gets this back and falls back —
/// the mechanism that keeps added dispatch methods additive (see ABI_VERSIONING.md).
fn unimplemented(method: u32) -> SVec<u8> {
    frame_bytes(Body::from(wire_error(
        pb::error::Kind::Unimplemented,
        format!("dispatch method {method} not implemented"),
    )))
}

// ---- Provider RPC bodies (moved verbatim out of the old per-method vtable slots
// into helpers; the dispatch impls below route method ids to them). Each takes
// its already-decoded request: the dispatch decodes eagerly (to derive the seam
// diagnostic key) before spawning the body onto the plugin runtime. ----

// Server-streaming: the provider's iterator is pulled lazily across the seam (one
// item per `StableItemStream::next`), never materialized into one blob.

async fn provider_list_stream(
    provider: Arc<dyn Provider>,
    req: pb::ListRequest,
    exec: DynExecutor,
    plugin: Option<Arc<str>>,
) -> DynItemStream {
    let tok = StdCancellationToken::new();
    let executor: Arc<dyn ProviderExecutor> = Arc::new(GuestExecutor::of_plugin(exec, plugin));
    let lreq = (|| -> Result<ListRequest> {
        Ok(ListRequest {
            request_id: required(req.request_id, "ListRequest.request_id")?,
            package: PkgBuf::from(required(req.package, "ListRequest.package")?),
            states: convert::states_from_pb(req.states)?,
            executor,
        })
    })();
    let lreq = match lreq {
        Ok(r) => r,
        Err(e) => return err_item_stream(&e),
    };
    match provider.list(lreq, &tok).await {
        Ok(iter) => item_stream(frame_iter(iter, |lr| {
            pb::ListResponse {
                addr: convert::addr_to_pb(&lr.addr).into(),
                facts: convert::listed_facts_to_pb(&lr.facts).into(),
                ..Default::default()
            }
            .encode_to_vec()
        })),
        Err(e) => err_item_stream(&e),
    }
}

async fn provider_list_packages_stream(
    provider: Arc<dyn Provider>,
    req: pb::ListPackagesRequest,
) -> DynItemStream {
    let tok = StdCancellationToken::new();
    let prefix = match required(req.prefix, "ListPackagesRequest.prefix") {
        Ok(p) => p,
        Err(e) => return err_item_stream(&e),
    };
    let lreq = ListPackagesRequest {
        prefix: PkgBuf::from(prefix),
    };
    match provider.list_packages(lreq, &tok).await {
        Ok(iter) => item_stream(frame_iter(iter, |lpr| {
            pb::ListPackageResponse {
                pkg: Some(lpr.pkg.as_str().to_string()),
                ..Default::default()
            }
            .encode_to_vec()
        })),
        Err(e) => err_item_stream(&e),
    }
}

async fn provider_get(
    provider: Arc<dyn Provider>,
    req: pb::GetRequest,
    exec: DynExecutor,
    plugin: Option<Arc<str>>,
    cancels: Arc<CancelRegistry>,
) -> SVec<u8> {
    let executor: Arc<dyn ProviderExecutor> = Arc::new(GuestExecutor::of_plugin(exec, plugin));
    let greq = (|| -> Result<GetRequest> {
        Ok(GetRequest {
            request_id: required(req.request_id, "GetRequest.request_id")?,
            addr: convert::addr_field(req.addr, "GetRequest.addr")?,
            states: convert::states_from_pb(req.states)?,
            executor,
        })
    })();
    let greq = match greq {
        Ok(r) => r,
        Err(e) => return frame_bytes(Body::from(convert::get_error_to_pb(&e))),
    };
    let guard = cancels.enter(&greq.request_id);
    let body = match provider.get(greq, guard.token()).await {
        Ok(gr) => Body::from(pb::GetResponse {
            target_spec: convert::target_spec_to_pb(&gr.target_spec).into(),
            meta: gr.meta.as_deref().map(convert::target_meta_to_pb).into(),
            ..Default::default()
        }),
        Err(GetError::NotFound) => Body::from(convert::get_not_found_pb()),
        Err(GetError::Other(e)) => Body::from(convert::get_error_to_pb(&e)),
    };
    frame_bytes(body)
}

/// The `GetError` reply failing a `get` with `text`, one frame: a panic's
/// payload, or a message the seam wrote itself.
fn get_err_text(text: String) -> Body {
    Body::from(pb::GetError {
        outcome: Some(pb::get_error::Outcome::Error(Box::new(wire_error(
            pb::error::Kind::Other,
            text,
        )))),
        ..Default::default()
    })
}

async fn provider_probe(
    provider: Arc<dyn Provider>,
    req: pb::ProbeRequest,
    cancels: Arc<CancelRegistry>,
) -> SVec<u8> {
    let preq = (|| -> Result<ProbeRequest> {
        Ok(ProbeRequest {
            request_id: required(req.request_id, "ProbeRequest.request_id")?,
            package: PkgBuf::from(required(req.package, "ProbeRequest.package")?),
        })
    })();
    let preq = match preq {
        Ok(r) => r,
        Err(e) => return frame_bytes(err_body(&e)),
    };
    let guard = cancels.enter(&preq.request_id);
    let body = match provider.probe(preq, guard.token()).await {
        Ok(pr) => Body::from(pb::ProbeResponse {
            states: pr.states.iter().map(convert::state_to_pb).collect(),
            ..Default::default()
        }),
        Err(e) => err_body(&e),
    };
    frame_bytes(body)
}

/// Serve one `FUNCTION_METHOD_CALL`: run the named handler guest-side (it is not
/// transmissible) and answer its outcome as a `CallFunctionResp` frame.
async fn plugin_call_function(
    func: Arc<dyn PluginFn>,
    name: String,
    req: pb::CallFunctionRequest,
) -> SVec<u8> {
    let call = match FunctionCall::from_pb(req) {
        Ok(c) => c,
        Err(e) => {
            return frame_bytes(err_body(
                &e.context(format!("the call of plugin function {name:?}")),
            ));
        }
    };
    let ctx = FnCallContext {
        pkg: &call.pkg,
        root: &call.root,
    };
    // Declarations ride back with the value when the host advertised that it
    // carries them; against an older host they are an error, never a silent
    // drop (see `CallFunctionRequest.accepts_declarations`).
    let res = match func.call(&ctx, call.args).await {
        Ok(o) => {
            let n = o.targets().len() + o.states().len();
            tracing::debug!(
                function = %name,
                pkg = %call.pkg,
                declarations = n,
                "plugin function answered"
            );
            // Only the refusal path errors here, so this context is about the
            // peer: name the side that is old and what fixes it.
            convert::call_function_response(o, call.accepts_declarations).with_context(|| {
                format!(
                    "plugin function {name:?}: the calling host does not carry declarations \
                     (heph older than plugin ABI 0.15.0) — upgrade heph"
                )
            })
        }
        Err(e) => Err(e).with_context(|| format!("plugin function {name:?}")),
    };
    let body = match res {
        Ok(resp) => Body::from(resp),
        Err(e) => err_body(&e),
    };
    frame_bytes(body)
}

/// A `CallFunctionRequest`, decoded. `pkg` and `root` are required — a
/// defaulted `""` root would resolve the function's paths against the plugin's
/// cwd. An absent `accepts_declarations` is an older host, which cannot carry
/// declarations: `false`.
struct FunctionCall {
    pkg: String,
    root: std::path::PathBuf,
    args: FnArgs,
    accepts_declarations: bool,
}

impl FunctionCall {
    fn from_pb(req: pb::CallFunctionRequest) -> Result<Self> {
        Ok(Self {
            pkg: required(req.pkg, "CallFunctionRequest.pkg")?,
            root: required(req.root, "CallFunctionRequest.root")?.into(),
            args: convert::fn_args_from_pb(req.positional, req.named)?,
            accepts_declarations: req.accepts_declarations.unwrap_or(false),
        })
    }
}

// Sync metadata helpers. Each returns the metadatum's RAW protobuf bytes (NOT a
// `Frame` — matching the prior `state_schema()`/`config()` wire).

/// A `ConfigResponse` whose `name` is absent when `config()` failed, rather
/// than an empty name that reads as one.
fn config_response(name: Result<String>) -> SVec<u8> {
    encode_svec(&pb::ConfigResponse {
        name: name.ok(),
        ..Default::default()
    })
}

/// [`config_response`] for a `config()` run under [`seam_panic::catch`]. A
/// panic is caught (this runs in the host's `extern "C"` call, where an unwind
/// aborts) and logged under `label`, since the response has no field for its
/// text; the name is absent, as for a failure.
fn caught_config_response(label: &SeamLabel, name: Result<Result<String>, String>) -> SVec<u8> {
    config_response(
        name.unwrap_or_else(|msg| Err(anyhow::anyhow!(log_meta_panic(label, "config", &msg)))),
    )
}

fn provider_config(label: &SeamLabel, provider: &Arc<dyn Provider>) -> SVec<u8> {
    caught_config_response(
        label,
        seam_panic::catch(|| provider.config(ConfigRequest {}).map(|r| r.name)),
    )
}

/// Logs a panic in a sync metadatum (`method`) under `label`, since its
/// response has no field for the text, and returns the text.
fn log_meta_panic(label: &SeamLabel, method: &str, msg: &str) -> String {
    let msg = label.panicked(method, "", msg);
    tracing::error!(
        plugin = label.plugin().unwrap_or_default(),
        component = label.component(),
        "{msg}"
    );
    msg
}

fn provider_state_schema(label: &SeamLabel, provider: &Arc<dyn Provider>) -> SVec<u8> {
    // Empty SVec == `None`; an encoded Schema == `Some` (see the ABI doc). A
    // panic (this runs in the host's `extern "C"` call, where an unwind
    // aborts) answers `None`, as a provider with no schema.
    match seam_panic::catch(|| provider.state_schema()) {
        Ok(Some(s)) => encode_svec(&convert::state_schema_to_pb(&s)),
        Ok(None) => SVec::new(),
        Err(msg) => {
            log_meta_panic(label, "state_schema", &msg);
            SVec::new()
        }
    }
}

fn provider_address_args(label: &SeamLabel, provider: &Arc<dyn Provider>) -> SVec<u8> {
    // Empty SVec == none. A panic answers none too, after logging it: every
    // address arg of the provider's targets is then refused at `get`, which
    // says what was refused.
    match seam_panic::catch(|| provider.address_args()) {
        Ok(args) if args.is_empty() => SVec::new(),
        Ok(args) => encode_svec(&pb::StringSet {
            values: args,
            ..Default::default()
        }),
        Err(msg) => {
            log_meta_panic(label, "address_args", &msg);
            SVec::new()
        }
    }
}

/// A plugin's functions as the ABI carries them: one [`NamedFunction`] per
/// function (its metadata as protobuf `pb::FunctionDef` bytes) and the one
/// [`DynPluginFunctions`] handle they are all called through — `None` when the
/// plugin has no functions. Goes into `PluginComponents.functions` /
/// `.function_handle`. `plugin` names the plugin in seam diagnostics.
///
/// Refuses a function name used twice: the host would refuse the plugin's
/// load anyway, and here the author sees it at build.
pub fn make_plugin_functions(
    plugin: &str,
    defs: Vec<PluginFnDef>,
) -> Result<(SVec<NamedFunction>, Option<DynPluginFunctions>)> {
    if defs.is_empty() {
        return Ok((SVec::new(), None));
    }
    let mut named = SVec::new();
    let mut fns: HashMap<String, Arc<dyn PluginFn>> = HashMap::with_capacity(defs.len());
    for def in defs {
        let meta = encode_svec(&pb::FunctionDef {
            name: Some(def.name.clone()),
            signature: convert::fn_signature_to_pb(&def.signature).into(),
            doc: Some(def.doc),
            ..Default::default()
        });
        named.push(NamedFunction {
            name: def.name.as_str().into(),
            meta,
        });
        if fns.insert(def.name.clone(), def.func).is_some() {
            anyhow::bail!(
                "plugin {plugin:?} exports two functions named {:?}",
                def.name
            );
        }
    }
    let handle: DynPluginFunctions = dynify(stabby::boxed::Box::new(StablePluginFunctionsImpl {
        fns: Arc::new(fns),
        plugin: plugin.into(),
    }));
    Ok((named, Some(handle)))
}

/// Serves a plugin's functions behind its one handle.
struct StablePluginFunctionsImpl {
    fns: Arc<HashMap<String, Arc<dyn PluginFn>>>,
    /// Plugin name, for seam diagnostics.
    plugin: Arc<str>,
}

// Each call runs through [`spawn_seam`], like `StableProviderImpl::invoke`: the
// host calls BUILD functions from a `block_on` inside Starlark evaluation, where
// no plugin reactor is current — a function touching tokio there would abort
// at the seam. On the plugin runtime it simply works.
impl StablePluginFunctions for StablePluginFunctionsImpl {
    extern "C" fn invoke<'a>(
        &'a self,
        method: u32,
        name: stabby::string::String,
        req: SVec<u8>,
    ) -> DynFuture<'a, SVec<u8>> {
        match method_id::<pb::FunctionMethod>(method) {
            Some(pb::FunctionMethod::Call) => {
                let name = name.to_string();
                let Some(func) = self.fns.get(&name).cloned() else {
                    let body = frame_bytes(error_body(format!(
                        "plugin {} has no function {name:?}",
                        self.plugin
                    )));
                    return ready(body);
                };
                let req =
                    match decode_req::<pb::CallFunctionRequest>(&req[..], "CallFunctionRequest") {
                        Ok(r) => r,
                        Err(e) => {
                            let e = e.context(format!("decoding the call of function {name:?}"));
                            let body = frame_bytes(Body::from(convert::error_to_pb(&e)));
                            return ready(body);
                        }
                    };
                let label = Arc::new(SeamLabel::new(Some(&self.plugin), "function", &name));
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &label,
                    "call_function",
                    String::new(),
                    plugin_call_function(func, name, req),
                    |m| frame_bytes(error_body(m)),
                )))
            }
            _ => ready(unimplemented(method)),
        }
    }
}

/// The registry handle a cdylib's create entry receives, as the
/// [`FunctionCaller`] the plugin's own functions use to call another plugin's
/// function by `(plugin, fn)`. Per instance: hand it to this instance's
/// functions, never to a process-global, or a second engine in the process
/// would call into the first one's functions.
pub fn guest_functions(reg: DynFunctionRegistry) -> Arc<dyn FunctionCaller> {
    Arc::new(GuestFunctions { reg })
}

impl StableMeta for StableProviderImpl {
    extern "C" fn meta(&self, kind: u32) -> SVec<u8> {
        match method_id::<pb::ProviderMethod>(kind) {
            Some(pb::ProviderMethod::Config) => provider_config(&self.label, &self.provider),
            Some(pb::ProviderMethod::StateSchema) => {
                provider_state_schema(&self.label, &self.provider)
            }
            Some(pb::ProviderMethod::AddressArgs) => {
                provider_address_args(&self.label, &self.provider)
            }
            // Unknown sync metadatum: empty == "none", never a hard failure.
            _ => SVec::new(),
        }
    }
}

// Entry-point dispatch. Every implemented method body is spawned onto the
// plugin's own runtime via [`spawn_seam`] — the returned future only awaits the
// `JoinHandle`, so the host worker polling it never executes plugin code (whose
// reactor/timer use would panic outside the plugin runtime), and a panicking
// body surfaces as an error instead of unwinding through the extern shim.
// Seam invariant (eager start): the body starts at `invoke*()` call time, before
// the host's first poll — see [`spawn_seam`].
impl StableProvider for StableProviderImpl {
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let provider = Arc::clone(&self.provider);
        match method_id::<pb::ProviderMethod>(method) {
            Some(pb::ProviderMethod::Probe) => {
                let req = match decode_req::<pb::ProbeRequest>(&req[..], "ProbeRequest") {
                    Ok(r) => r,
                    Err(e) => {
                        let body = frame_bytes(err_body(&e));
                        return ready(body);
                    }
                };
                let key = req.package.clone().unwrap_or_default();
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "probe",
                    key,
                    provider_probe(provider, req, Arc::clone(&self.cancels)),
                    |m| frame_bytes(error_body(m)),
                )))
            }
            _ => ready(unimplemented(method)),
        }
    }

    extern "C" fn invoke_server_stream<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
    ) -> DynFuture<'a, DynItemStream> {
        let provider = Arc::clone(&self.provider);
        match method_id::<pb::ProviderMethod>(method) {
            // `List` rides `invoke_exec_server_stream` (it needs an executor).
            Some(pb::ProviderMethod::ListPackages) => {
                let req =
                    match decode_req::<pb::ListPackagesRequest>(&req[..], "ListPackagesRequest") {
                        Ok(r) => r,
                        Err(e) => {
                            let stream = err_item_stream(&e);
                            return ready(stream);
                        }
                    };
                let key = req.prefix.clone().unwrap_or_default();
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "list_packages",
                    key,
                    provider_list_packages_stream(provider, req),
                    error_item_stream,
                )))
            }
            _ => ready(unimplemented_item_stream(method)),
        }
    }

    extern "C" fn invoke_exec_server_stream<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        exec: DynExecutor,
    ) -> DynFuture<'a, DynItemStream> {
        let provider = Arc::clone(&self.provider);
        match method_id::<pb::ProviderMethod>(method) {
            Some(pb::ProviderMethod::List) => {
                let req = match decode_req::<pb::ListRequest>(&req[..], "ListRequest") {
                    Ok(r) => r,
                    Err(e) => {
                        let stream = err_item_stream(&e);
                        return ready(stream);
                    }
                };
                let key = req.package.clone().unwrap_or_default();
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "list",
                    key,
                    provider_list_stream(provider, req, exec, self.label.plugin_shared()),
                    error_item_stream,
                )))
            }
            _ => ready(unimplemented_item_stream(method)),
        }
    }

    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        // No client-streaming provider RPC yet; the request stream is dropped.
        _req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>> {
        ready(unimplemented(method))
    }

    extern "C" fn invoke_bidi<'a>(
        &'a self,
        method: u32,
        _req: DynItemStream,
    ) -> DynFuture<'a, DynItemStream> {
        ready(unimplemented_item_stream(method))
    }

    extern "C" fn invoke_exec<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        exec: DynExecutor,
    ) -> DynFuture<'a, SVec<u8>> {
        let provider = Arc::clone(&self.provider);
        match method_id::<pb::ProviderMethod>(method) {
            Some(pb::ProviderMethod::Get) => {
                let req = match decode_req::<pb::GetRequest>(&req[..], "GetRequest") {
                    Ok(r) => r,
                    Err(e) => {
                        let body = frame_bytes(Body::from(convert::get_error_to_pb(&e)));
                        return ready(body);
                    }
                };
                let key = pb_addr_key(req.addr.as_option());
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "get",
                    key,
                    provider_get(
                        provider,
                        req,
                        exec,
                        self.label.plugin_shared(),
                        Arc::clone(&self.cancels),
                    ),
                    // A panic/abort is a GetErr (not a bare Error) so the host's
                    // `get` decode surfaces the message as-is.
                    |m| frame_bytes(get_err_text(m)),
                )))
            }
            _ => ready(unimplemented(method)),
        }
    }
}

/// Guest side of the engine's function registry: dispatches `call_registered`
/// back over the host callback, decoding the returned outcome.
struct GuestFunctions {
    reg: DynFunctionRegistry,
}

#[async_trait::async_trait]
impl FunctionCaller for GuestFunctions {
    async fn call(
        &self,
        plugin: &str,
        name: &str,
        ctx: &FnCallContext<'_>,
        args: FnArgs,
    ) -> Result<FnOutcome> {
        let (positional, named) = convert::fn_args_to_pb(&args);
        let pb_req = pb::CallRegisteredRequest {
            plugin: Some(plugin.to_string()),
            name: Some(name.to_string()),
            pkg: Some(ctx.pkg.to_string()),
            root: Some(ctx.root.to_string_lossy().into_owned()),
            positional,
            named,
            // This proxy hands the whole outcome back to its caller, so it can
            // carry declarations. Whether they reach the package is then up to
            // the calling function: it must `FnOutcome::absorb` them into its
            // own outcome, not read `.value` and drop the rest.
            accepts_declarations: Some(true),
            ..Default::default()
        };
        let bytes = self.reg.call_registered(encode_svec(&pb_req)).await;
        match decode_req::<pb::Frame>(&bytes[..], "the call_registered reply")?.body {
            Some(Body::CallFunctionResp(r)) => convert::fn_outcome_from_pb(*r),
            // The calling plugin is not known here: the registry proxy is
            // shared by every function of the cdylib.
            Some(Body::Error(e)) => Err(crate::guest::callback_error(
                &format!("{plugin}.{name}"),
                None,
                convert::error_from_pb_of(*e, hplugin::diagnostic::Stage::Eval, None),
            )),
            other => anyhow::bail!("unexpected call_registered response: {other:?}"),
        }
    }
}

fn stream_err(e: &anyhow::Error) -> Body {
    Body::from(pb::StreamEnd {
        error: convert::error_to_pb(e).into(),
        ..Default::default()
    })
}

/// The `Error` reply for `e` ([`convert::error_to_pb`]): a cancel, a cycle
/// (a host callback's included) or a
/// [`Diagnostic`](hplugin::diagnostic::Diagnostic) reaches the host typed,
/// with the rest of its chain as frames.
fn err_body(e: &anyhow::Error) -> Body {
    Body::from(convert::error_to_pb(e))
}

/// Wraps an author `ManagedDriver` as a [`StableManagedDriver`].
pub struct StableManagedDriverImpl {
    pub driver: Arc<dyn ManagedDriver>,
    /// What seam diagnostics (panic/abort error messages) call the driver.
    label: Arc<SeamLabel>,
    cancels: Arc<CancelRegistry>,
}

impl StableCancel for StableManagedDriverImpl {
    extern "C" fn cancel(&self, request_id: stabby::string::String) {
        self.cancels.cancel(&request_id);
    }
    extern "C" fn cancel_timed_out(&self, cancel_key: stabby::string::String) {
        self.cancels.cancel_timed_out(&cancel_key);
    }
}

fn driver_config(label: &SeamLabel, driver: &Arc<dyn ManagedDriver>) -> SVec<u8> {
    caught_config_response(
        label,
        seam_panic::catch(|| driver.config(DriverConfigRequest {}).map(|r| r.name)),
    )
}

/// The driver's schema; a panic in `schema()` (inside the host's `extern "C"`
/// call, where an unwind aborts) answers the empty schema.
fn driver_schema(label: &SeamLabel, driver: &Arc<dyn ManagedDriver>) -> SVec<u8> {
    let schema = seam_panic::catch(|| driver.schema()).unwrap_or_else(|msg| {
        log_meta_panic(label, "schema", &msg);
        hplugin::driver::DriverSchema::default()
    });
    encode_svec(&convert::driver_schema_to_pb(&schema))
}

/// A def a guest driver returned, encoded for the host — refused if it declares
/// an entrypoint the host cannot honour (R3), so an old host never builds and
/// caches one.
fn def_to_wire(def: &hplugin::driver::targetdef::TargetDef) -> Result<pb::TargetDef> {
    crate::capabilities::check_def(crate::capabilities::host_capabilities(), def)?;
    convert::target_def_to_pb(def)
}

async fn driver_parse(
    driver: Arc<dyn ManagedDriver>,
    req: pb::ParseRequest,
    cancels: Arc<CancelRegistry>,
) -> SVec<u8> {
    // `driver` is informational: each driver has its own handle.
    let preq = (|| -> Result<ParseRequest> {
        Ok(ParseRequest {
            request_id: required(req.request_id, "ParseRequest.request_id")?,
            target_spec: Arc::new(convert::target_spec_from_pb(required_msg(
                req.target_spec,
                "ParseRequest.target_spec",
            )?)?),
        })
    })();
    let preq = match preq {
        Ok(r) => r,
        Err(e) => return frame_bytes(err_body(&e)),
    };
    let guard = cancels.enter(&preq.request_id);
    let body = match driver.parse(preq, guard.token()).await {
        Ok(resp) => match def_to_wire(&resp.target_def) {
            Ok(td) => Body::from(pb::ParseResponse {
                target_def: td.into(),
                ..Default::default()
            }),
            Err(e) => err_body(&e),
        },
        Err(e) => err_body(&e),
    };
    frame_bytes(body)
}

async fn driver_apply_transitive(
    driver: Arc<dyn ManagedDriver>,
    req: pb::ApplyTransitiveRequest,
    cancels: Arc<CancelRegistry>,
) -> SVec<u8> {
    // `sandbox` is required too: an absent one would apply nothing and read as
    // success.
    let areq = (|| -> Result<ApplyTransitiveRequest> {
        Ok(ApplyTransitiveRequest {
            request_id: required(req.request_id, "ApplyTransitiveRequest.request_id")?,
            target_def: convert::target_def_from_pb(required_msg(
                req.target_def,
                "ApplyTransitiveRequest.target_def",
            )?)?,
            sandbox: convert::sandbox_from_pb(required_msg(
                req.sandbox,
                "ApplyTransitiveRequest.sandbox",
            )?)?,
        })
    })();
    let areq = match areq {
        Ok(r) => r,
        Err(e) => return frame_bytes(err_body(&e)),
    };
    let guard = cancels.enter(&areq.request_id);
    let body = match driver.apply_transitive(areq, guard.token()).await {
        Ok(resp) => match def_to_wire(&resp.target_def) {
            Ok(td) => Body::from(pb::ApplyTransitiveResponse {
                target_def: td.into(),
                ..Default::default()
            }),
            Err(e) => err_body(&e),
        },
        Err(e) => err_body(&e),
    };
    frame_bytes(body)
}

impl StableMeta for StableManagedDriverImpl {
    extern "C" fn meta(&self, kind: u32) -> SVec<u8> {
        match method_id::<pb::DriverMethod>(kind) {
            Some(pb::DriverMethod::Config) => driver_config(&self.label, &self.driver),
            Some(pb::DriverMethod::Schema) => driver_schema(&self.label, &self.driver),
            _ => SVec::new(),
        }
    }
}

// Same seam shape as [`StableProvider`]: bodies spawn onto the plugin runtime,
// the host polls only a `JoinHandle` await, panics become errors (never an
// unwind through the extern shim), and bodies start eagerly at call time.
//
// Running on the plugin runtime is what makes `parse` and `apply_transitive`
// safe to touch the reactor: the host polls the wrapper from its own worker,
// whose tokio thread-locals belong to the host's tokio, not this cdylib's, so a
// timer or a `proc_exec` spawn there would panic — an abort across the seam. A
// driver that probes its toolchain to build the cache key shells out from
// `parse` (`docker_build` asks buildx for its default platform).
impl StableManagedDriver for StableManagedDriverImpl {
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let driver = Arc::clone(&self.driver);
        match method_id::<pb::DriverMethod>(method) {
            Some(pb::DriverMethod::Parse) => {
                let req = match decode_req::<pb::ParseRequest>(&req[..], "ParseRequest") {
                    Ok(r) => r,
                    Err(e) => {
                        let body = frame_bytes(err_body(&e));
                        return ready(body);
                    }
                };
                let key = pb_addr_key(req.target_spec.as_option().and_then(|t| t.addr.as_option()));
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "parse",
                    key,
                    driver_parse(driver, req, Arc::clone(&self.cancels)),
                    |m| frame_bytes(error_body(m)),
                )))
            }
            Some(pb::DriverMethod::ApplyTransitive) => {
                let req = match decode_req::<pb::ApplyTransitiveRequest>(
                    &req[..],
                    "ApplyTransitiveRequest",
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let body = frame_bytes(err_body(&e));
                        return ready(body);
                    }
                };
                let key = pb_addr_key(req.target_def.as_option().and_then(|t| t.addr.as_option()));
                dynify(stabby::boxed::Box::new(spawn_seam(
                    &self.label,
                    "apply_transitive",
                    key,
                    driver_apply_transitive(driver, req, Arc::clone(&self.cancels)),
                    |m| frame_bytes(error_body(m)),
                )))
            }
            _ => ready(unimplemented(method)),
        }
    }

    // No unary->stream or stream->unary driver RPC yet; provisioned, Unimplemented.
    extern "C" fn invoke_server_stream<'a>(
        &'a self,
        method: u32,
        _req: SVec<u8>,
    ) -> DynFuture<'a, DynItemStream> {
        ready(unimplemented_item_stream(method))
    }

    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        _req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>> {
        ready(unimplemented(method))
    }

    // `run` is the one bidi RPC: request stream = RunInFrame (run request, then live
    // stdin), response stream = RunOutFrame (live stdout/stderr, then the result).
    extern "C" fn invoke_bidi<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, DynItemStream> {
        let driver = Arc::clone(&self.driver);
        let cancels = Arc::clone(&self.cancels);
        let label = Arc::clone(&self.label);
        dynify(stabby::boxed::Box::new(async move {
            match method_id::<pb::DriverMethod>(method) {
                Some(pb::DriverMethod::Run) => run_bidi(driver, label, req, cancels).await,
                _ => unimplemented_item_stream(method),
            }
        }))
    }
}

/// Guest-side response stream backed by an mpsc the run task feeds. `blocking_recv`
/// is sound because the host drains run output on a blocking task (it cannot ride
/// the host's async workers), matching how `run` already parks threads per chunk.
fn make_channel_item_stream(mut rx: tokio::sync::mpsc::Receiver<SVec<u8>>) -> DynItemStream {
    item_stream(std::iter::from_fn(move || rx.blocking_recv()))
}

/// A run's terminal failure frame of one text, `msg`: a panic's payload.
fn run_out_err(msg: String) -> pb::RunOutFrame {
    run_out_failure_frame(pb::RunFailure {
        error: wire_error(pb::error::Kind::Other, msg).into(),
        ..Default::default()
    })
}

fn run_out_failure_frame(failure: pb::RunFailure) -> pb::RunOutFrame {
    pb::RunOutFrame {
        msg: Some(pb::run_out_frame::Msg::Failure(Box::new(failure))),
        ..Default::default()
    }
}

/// A run response stream that fails immediately with `e` (one
/// `RunOutFrame{failure}`).
fn run_error_stream(e: &anyhow::Error) -> DynItemStream {
    item_stream(std::iter::once(encode_svec(&run_out_failure(e))))
}

/// The run request a run's start frame carries, with what names it.
#[derive(Debug)]
struct RunStartFrame {
    /// Required: the runner callback keys on it, and a host before 0.19.1
    /// cancels the run by it.
    request_id: String,
    /// The run's own cancel key (since 0.19.1); `None` from an older host.
    cancel_key: Option<String>,
    start: pb::ManagedRunRequest,
}

/// Pull the first request-stream item: the run request (`RunInFrame{start}`).
/// A `cancel_key` without [`plugin_abi::CANCEL_KEY_PREFIX`] is refused: a
/// cancel for it after the run ended would read as a request cancel.
fn pull_run_start(req: &DynItemStream) -> Result<RunStartFrame> {
    let bytes = req.next();
    if bytes.is_empty() {
        anyhow::bail!("run: missing start frame");
    }
    match decode_req::<pb::RunInFrame>(&bytes[..], "the run start frame")?.msg {
        Some(pb::run_in_frame::Msg::Start(mut s)) => {
            let request_id = required(s.request_id.take(), "ManagedRunRequest.request_id")?;
            let cancel_key = s.cancel_key.take();
            if let Some(key) = &cancel_key {
                anyhow::ensure!(
                    key.len() > plugin_abi::CANCEL_KEY_PREFIX.len()
                        && key.starts_with(plugin_abi::CANCEL_KEY_PREFIX),
                    "run: ManagedRunRequest.cancel_key {key:?} does not start with {:?}",
                    plugin_abi::CANCEL_KEY_PREFIX
                );
            }
            Ok(RunStartFrame {
                request_id,
                cancel_key,
                start: *s,
            })
        }
        // Named, not Debug-printed: a stdin chunk is the target's input bytes,
        // which have no place in an error message.
        Some(pb::run_in_frame::Msg::StdinChunk(c)) => anyhow::bail!(
            "run: the first frame is a stdin chunk ({} bytes), not a start frame",
            c.len()
        ),
        Some(pb::run_in_frame::Msg::StdinClose(_)) => {
            anyhow::bail!("run: the first frame is a stdin close, not a start frame")
        }
        Some(pb::run_in_frame::Msg::Signal(signo)) => {
            anyhow::bail!("run: the first frame is a signal ({signo}), not a start frame")
        }
        Some(pb::run_in_frame::Msg::Cont(_)) => {
            anyhow::bail!("run: the first frame is a continue, not a start frame")
        }
        None => anyhow::bail!("run: the first frame is empty, not a start frame"),
    }
}

async fn run_bidi(
    driver: Arc<dyn ManagedDriver>,
    label: Arc<SeamLabel>,
    req: DynItemStream,
    cancels: Arc<CancelRegistry>,
) -> DynItemStream {
    let RunStartFrame {
        request_id,
        cancel_key,
        start,
    } = match pull_run_start(&req) {
        Ok(s) => s,
        Err(e) => return run_error_stream(&e),
    };
    let mut start = match RunStart::from_pb(start) {
        Ok(s) => s,
        Err(e) => return run_error_stream(&e),
    };
    // A run with its own cancel key registers it HERE, before this dispatch
    // returns, not in the spawned body: the host sends a cancel for the key only
    // once `invoke_bidi` has resolved, so the key is always in flight by then
    // and the cancel is never early (nor parked, which a key must not be). A run
    // from a host before 0.19.1 has no key and registers its request id in the
    // body, where a cancel racing the spawn is parked as for every other call.
    let call_guard = match cancel_key.as_deref().map(|k| cancels.enter_call(k)) {
        None => None,
        Some(Ok(g)) => Some(g),
        Some(Err(e)) => return run_error_stream(&e),
    };
    // A run in the caller's terminal keeps reading the request stream for the
    // signals the host relays. Only that run: a captured one has nothing more to
    // read, and drops the stream here.
    if let Some(signals) = start.channels.signals.take() {
        spawn_signal_reader(req, signals, start.channels.continues.take());
    }
    let stops = start.channels.stops.take();
    // The run shells out via the reactor — execute on the cdylib's own runtime,
    // feeding RunOutFrames into a channel the host drains. (Live stdin/stdout will
    // ride `req` / the channel later; today only the terminal result is sent.)
    // `spawn_on_with_cycle_ctx` (not a bare `spawn`) so the run task inherits the
    // caller's memoizer frame chain for cycle detection.
    let (tx, rx) = tokio::sync::mpsc::channel::<SVec<u8>>(16);
    // The tool's exit rides the response stream as well, so the host marks it
    // where the driver's wait reaps it rather than when the run returns.
    if let Some(fg) = start.options.stdio.foreground_mut() {
        fg.on_exit = Some(exited_frame_hook(tx.clone()));
    }
    hcore::hmemoizer::spawn_on_with_cycle_ctx(cdylib_runtime().handle(), async move {
        let guard = call_guard.unwrap_or_else(|| cancels.enter(&request_id));
        // The tool's stops ride the response stream too, on a run with a PTY.
        // A task of its own: `run_once` holds the run's whole lifetime.
        let stop_forward = stops.map(|mut stops| {
            let tx = tx.clone();
            tokio::spawn(async move {
                while stops.recv().await.is_some() {
                    let frame = pb::RunOutFrame {
                        msg: Some(pb::run_out_frame::Msg::Stopped(true)),
                        ..Default::default()
                    };
                    drop(tx.send(encode_svec(&frame)).await);
                }
            })
        });
        // `tx` carries both the live output frames and the terminal one, in that
        // order, so the host sees the log before the result that ends the stream.
        // A panic in the driver's run is that frame's failure, naming the
        // plugin, the driver and the payload: uncaught, it killed this task and
        // the host read only "run stream ended without a result".
        let addr = start.target.addr.to_string();
        let ran = std::panic::AssertUnwindSafe(seam_panic::guarded(run_once(
            driver,
            request_id,
            start,
            &tx,
            guard.token(),
        )));
        let out = match futures::FutureExt::catch_unwind(ran).await {
            Ok(out) => out,
            Err(p) => run_out_err(label.panicked("run", &addr, panic_text(p.as_ref()))),
        };
        if let Some(stop_forward) = stop_forward {
            stop_forward.abort();
        }
        // Host gone => receiver dropped; ignore send failure.
        drop(tx.send(encode_svec(&out)).await);
    });
    make_channel_item_stream(rx)
}

/// A cdylib run's [`Foreground::on_exit`](hplugin::driver::Foreground::on_exit):
/// sends `RunOutFrame.exited` (0.22.0) on the run's response channel, so the
/// host fires its own hook. The foreground wait fires it synchronously at the
/// reap, so it never waits: a full channel hands the send to a task. Should
/// that send land after the run's result, the host has already marked the
/// exit at the run's return, as it does for a driver that never fires this.
fn exited_frame_hook(tx: tokio::sync::mpsc::Sender<SVec<u8>>) -> hplugin::driver::ToolExited {
    hplugin::driver::ToolExited::new(move || {
        let frame = encode_svec(&pb::RunOutFrame {
            msg: Some(pb::run_out_frame::Msg::Exited(true)),
            ..Default::default()
        });
        if let Err(tokio::sync::mpsc::error::TrySendError::Full(frame)) = tx.try_send(frame) {
            cdylib_runtime().handle().spawn(async move {
                // Host gone => receiver dropped; nothing to mark.
                drop(tx.send(frame).await);
            });
        }
    })
}

/// Feed every `RunInFrame.signal` on the rest of the request stream into the
/// run's [`Foreground::signals`](hplugin::driver::Foreground::signals), until
/// the stream ends.
///
/// The stream's `next` blocks, so this is its own thread, not a task: a task
/// would park a runtime worker for the whole run. It ends when the host ends
/// the stream, which a host does only after it read the run's terminal frame
/// (N11) — and an older host does right after `start`. Either way the end drops
/// the sender, which the driver reads as "no more signals", never a cancel. The
/// run's terminal frame never waits on this thread. On a PTY run it carries each
/// `RunInFrame.cont` into [`PtyStdio::continues`](hplugin::driver::PtyStdio::continues).
fn spawn_signal_reader(
    req: DynItemStream,
    signals: hplugin::driver::SignalSender,
    continues: Option<hplugin::driver::ContinueSender>,
) {
    let spawned = std::thread::Builder::new()
        .name("heph-run-signals".to_string())
        .spawn(move || read_signal_frames(&req, &signals, continues.as_ref()));
    if let Err(e) = spawned {
        // The run still goes ahead; it only loses the relay.
        tracing::warn!(error = %e, "could not start the run's signal reader; signals sent to heph will not reach the tool");
    }
}

fn read_signal_frames(
    req: &DynItemStream,
    signals: &hplugin::driver::SignalSender,
    continues: Option<&hplugin::driver::ContinueSender>,
) {
    loop {
        let bytes = req.next();
        if bytes.is_empty() {
            return;
        }
        let frame = match decode_req::<pb::RunInFrame>(&bytes[..], "a run request frame") {
            Ok(f) => f,
            Err(e) => {
                tracing::warn!(error = %e, "dropping an undecodable run request frame");
                continue;
            }
        };
        match frame.msg {
            Some(pb::run_in_frame::Msg::Signal(signo)) => {
                // The driver dropped its receiver: its child is gone, and
                // nothing left on the stream is for it.
                if signals
                    .send(hplugin::driver::Signal::from_raw(signo))
                    .is_err()
                {
                    return;
                }
            }
            Some(pb::run_in_frame::Msg::Cont(_)) => {
                if let Some(continues) = continues {
                    let _forwarded = continues.send(());
                }
            }
            // Live stdin is not wired; an inherited run reads the terminal itself.
            Some(pb::run_in_frame::Msg::StdinChunk(_) | pb::run_in_frame::Msg::StdinClose(_)) => {}
            Some(pb::run_in_frame::Msg::Start(_)) => {
                tracing::warn!("ignoring a second start frame on a run's request stream");
            }
            None => {}
        }
    }
}

/// A run's terminal failure frame ([`convert::run_failure_to_pb`]): the error,
/// plus the process's exit status when the failure is a process's exit
/// ([`hplugin::error::ProcessFailed`]) and the
/// [`hplugin::error::FailureArtifacts`] riding the error, whatever it is.
/// What failed after the exit crosses typed, in fields of its own.
fn run_out_failure(e: &anyhow::Error) -> pb::RunOutFrame {
    run_out_failure_frame(convert::run_failure_to_pb(e))
}

/// An `AsyncWrite` that turns everything written to it into `RunOutFrame`s on the
/// run's response channel — one frame per write, tagged stdout or stderr.
///
/// This is what makes a driver's subprocess output visible when the driver is a
/// cdylib. In-process, a driver writes straight to the sinks the engine handed
/// it; across the ABI seam there is nothing to hand it, so the bytes have to
/// travel as stream frames and be re-attached to the target's stdio on the host
/// side. Without it a `docker buildx build` prints its whole progress log into a
/// channel nobody reads, and the user watches an idle spinner for minutes.
struct FrameSink {
    tx: tokio_util::sync::PollSender<SVec<u8>>,
    stderr: bool,
}

impl FrameSink {
    fn new(tx: &tokio::sync::mpsc::Sender<SVec<u8>>, stderr: bool) -> Self {
        FrameSink {
            tx: tokio_util::sync::PollSender::new(tx.clone()),
            stderr,
        }
    }
}

impl tokio::io::AsyncWrite for FrameSink {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        // Reserving (rather than `try_send`) applies the channel's backpressure
        // to the child: a host that stops reading slows the writer instead of
        // dropping its output on the floor.
        match self.tx.poll_reserve(cx) {
            std::task::Poll::Pending => std::task::Poll::Pending,
            // Host gone. Report the write as done rather than erroring: losing
            // the log tail must not fail a build that otherwise succeeded.
            std::task::Poll::Ready(Err(_)) => std::task::Poll::Ready(Ok(buf.len())),
            std::task::Poll::Ready(Ok(())) => {
                let msg = if self.stderr {
                    pb::run_out_frame::Msg::StderrChunk(buf.to_vec())
                } else {
                    pb::run_out_frame::Msg::StdoutChunk(buf.to_vec())
                };
                let frame = encode_svec(&pb::RunOutFrame {
                    msg: Some(msg),
                    ..Default::default()
                });
                drop(self.tx.send_item(frame));
                std::task::Poll::Ready(Ok(buf.len()))
            }
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}

/// The decoded parts of a `ManagedRunRequest`. The target, `hashin` and every
/// path are required: a defaulted `""` sandbox dir would run the target in the
/// plugin's cwd, and a defaulted `hashin` would key it as nothing. `shell` is
/// off unless said. `driver` is informational (each driver has its own handle).
struct RunStart {
    shell: bool,
    target: hplugin::driver::targetdef::TargetDef,
    hashin: String,
    tree_root_path: PathBuf,
    sandbox_dir: PathBuf,
    sandbox_ws_dir: PathBuf,
    sandbox_pkg_dir: PathBuf,
    inputs: Vec<ManagedRunInput>,
    credentials: Vec<hplugin::driver::CredentialMount>,
    scratch: Vec<hplugin::driver::ScratchMount>,
    deferred: std::collections::BTreeMap<String, hplugin::driver::DeferredValue>,
    /// The run's caller-side options; default for every build.
    options: hplugin::driver::RunOptions,
    /// What the run's streams feed, for a run in the caller's terminal.
    channels: convert::RunChannels,
    /// What the host reserved for the run; `None` from a host before 0.17.4.
    allotment: Option<hplugin::driver::Allotment>,
    /// The run's stdout/stderr frames are its log (see
    /// [`RunRequest::log_capture`]); `false` from a host before 0.21.1.
    log_capture: bool,
}

impl RunStart {
    fn from_pb(req: pb::ManagedRunRequest) -> Result<Self> {
        let path = |v: Option<String>, field| required(v, field).map(PathBuf::from);
        // A cdylib shares the host's process, so a PTY slave's number is good.
        let (options, channels) = convert::run_options_from_pb(
            req.options.into_option(),
            convert::FdScope::SharedProcess,
        )
        .context("decoding the run's options")?;
        Ok(Self {
            options,
            channels,
            allotment: convert::allotment_from_pb(req.allotment)
                .context("decoding the run's allotment")?,
            shell: req.shell.unwrap_or(false),
            log_capture: req.log_capture.unwrap_or(false),
            target: convert::target_def_from_pb(required_msg(
                req.target,
                "ManagedRunRequest.target",
            )?)?,
            hashin: required(req.hashin, "ManagedRunRequest.hashin")?,
            tree_root_path: path(req.tree_root_path, "ManagedRunRequest.tree_root_path")?,
            sandbox_dir: path(req.sandbox_dir, "ManagedRunRequest.sandbox_dir")?,
            sandbox_ws_dir: path(req.sandbox_ws_dir, "ManagedRunRequest.sandbox_ws_dir")?,
            sandbox_pkg_dir: path(req.sandbox_pkg_dir, "ManagedRunRequest.sandbox_pkg_dir")?,
            inputs: managed_inputs_from_pb(req.inputs).context("decoding the run's inputs")?,
            // Fallible and never lossy: a credential dropped here would leave the
            // target with no identity, which fails much later somewhere else — or
            // succeeds against whatever ambient identity the host happened to have.
            credentials: req
                .credentials
                .into_iter()
                .map(convert::credential_mount_from_pb)
                .collect::<Result<_>>()?,
            scratch: req
                .scratch
                .into_iter()
                .filter_map(convert::scratch_mount_from_pb)
                .collect(),
            // The wire carries finished values and nothing else: a `NeedsSandbox`
            // is completed host-side before serialization, and `load_stable`
            // refuses to serialize one that is not. So every entry arriving here
            // is `Ready` by construction rather than by assumption.
            deferred: req
                .deferred
                .into_iter()
                .map(|(k, v)| (k, hplugin::driver::DeferredValue::Ready(v)))
                .collect(),
        })
    }
}

async fn run_once(
    driver: Arc<dyn ManagedDriver>,
    request_id: String,
    start: RunStart,
    out: &tokio::sync::mpsc::Sender<SVec<u8>>,
    ct: &StdCancellationToken,
) -> pb::RunOutFrame {
    // `shell` selects run_shell over run; it rides the request.
    let shell = start.shell;
    // The run request and the managed layer each own a handle on the same
    // on-disk content.
    let run_inputs: Vec<RunInput> = start.inputs.iter().map(|mi| mi.input.clone()).collect();
    // The driver's subprocess output rides the response stream back to the host,
    // which re-attaches it to the target's stdio. Handing it `None` here is what
    // made a cdylib driver's build log disappear.
    let mut stdout_sink = FrameSink::new(out, false);
    let mut stderr_sink = FrameSink::new(out, true);
    let mut rr = RunRequest::new(&request_id, &start.target, start.sandbox_dir.clone());
    rr.tree_root_path = start.tree_root_path;
    rr.inputs = run_inputs;
    rr.hashin = start.hashin.as_str();
    // A run in the caller's terminal has no output to carry: the process
    // writes to the fds it inherited.
    // `log_capture` says the writers are the log, so it holds only where there
    // are writers: a host that set it on a run in the caller's terminal would
    // otherwise have the driver drop its log into writers that do not exist.
    if matches!(start.options.stdio, hplugin::driver::RunStdio::Captured) {
        rr.stdout = Some(&mut stdout_sink);
        rr.stderr = Some(&mut stderr_sink);
        rr.log_capture = start.log_capture;
    }
    rr.scratch = start.scratch;
    rr.credentials = start.credentials;
    rr.deferred = start.deferred;
    rr.options = start.options;
    rr.allotment = start.allotment;
    let mrr = ManagedRunRequest {
        request: rr,
        sandbox_dir: start.sandbox_dir,
        sandbox_ws_dir: start.sandbox_ws_dir,
        sandbox_pkg_dir: start.sandbox_pkg_dir,
        inputs: start.inputs,
    };
    let result = if shell {
        driver.run_shell(mrr, ct).await
    } else {
        driver.run(mrr, ct).await
    };
    match result {
        Ok(resp) => match resp
            .artifacts
            .iter()
            .map(convert::output_artifact_to_pb)
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(artifacts) => pb::RunOutFrame {
                msg: Some(pb::run_out_frame::Msg::from(pb::ManagedRunResponse {
                    artifacts,
                    host_paths: resp
                        .host_paths
                        .into_iter()
                        .map(|p| p.into_string())
                        .collect(),
                    ..Default::default()
                })),
                ..Default::default()
            },
            Err(e) => run_out_failure(&e),
        },
        Err(e) => run_out_failure(&e),
    }
}

/// One managed input decoded on its own, as if no other input shared its list.
#[cfg(test)]
fn managed_input_from_pb(mi: pb::ManagedRunInput) -> Result<ManagedRunInput> {
    managed_input_sharing(mi, None)
}

/// A run's managed inputs, decoded. Inputs that name one list file (every
/// input of one origin does) see the same entries: each one's content
/// attributes staging links by the hashouts of all of them
/// ([`DiskInputContent::list_hashouts`]).
fn managed_inputs_from_pb(inputs: Vec<pb::ManagedRunInput>) -> Result<Vec<ManagedRunInput>> {
    let mut by_list: HashMap<&str, Vec<String>> = HashMap::new();
    for mi in &inputs {
        if let (Some(list), Some(hashout)) = (mi.list_path.as_deref(), mi.hashout.as_deref())
            && !hashout.is_empty()
        {
            by_list.entry(list).or_default().push(hashout.to_string());
        }
    }
    let by_list: HashMap<String, Arc<[String]>> = by_list
        .into_iter()
        .map(|(list, hashouts)| (list.to_string(), hashouts.into()))
        .collect();
    inputs
        .into_iter()
        .map(|mi| {
            let shared = mi
                .list_path
                .as_deref()
                .and_then(|list| by_list.get(list))
                .cloned();
            managed_input_sharing(mi, shared)
        })
        .collect()
}

/// A managed run input, decoded. `type`, `source_addr` and `unpack_root` are
/// required; an absent `list_path` is a Support input (which has none) and an
/// absent `hashout` is one the host could not read — the in-process content
/// reports that as `""`, as it always has. `list_hashouts` are those of every
/// input of its list file, its own included (`None`: its own only).
fn managed_input_sharing(
    mi: pb::ManagedRunInput,
    list_hashouts: Option<Arc<[String]>>,
) -> Result<ManagedRunInput> {
    let ty = match convert::required_enum(mi.r#type, "ManagedRunInput.type")? {
        pb::InputArtifactType::Dep => inputartifact::Type::Dep,
        pb::InputArtifactType::Support => inputartifact::Type::Support,
        pb::InputArtifactType::Unspecified => {
            anyhow::bail!("field ManagedRunInput.type is INPUT_ARTIFACT_TYPE_UNSPECIFIED")
        }
    };
    let unpack_root = PathBuf::from(required(mi.unpack_root, "ManagedRunInput.unpack_root")?);
    let list_path = absent_not_empty(mi.list_path, "ManagedRunInput.list_path")?.map(PathBuf::from);
    let origin_id = mi.origin_id.unwrap_or_default();
    let hashout = absent_not_empty(mi.hashout, "ManagedRunInput.hashout")?.unwrap_or_default();
    let list_hashouts = list_hashouts.unwrap_or_else(|| {
        if hashout.is_empty() {
            Arc::from([])
        } else {
            Arc::from([hashout.clone()])
        }
    });
    let input = RunInput {
        artifact: inputartifact::InputArtifact {
            r#type: ty,
            origin_id: origin_id.clone(),
            // The host already materialized this input onto the shared filesystem
            // before invoking the driver. Back the content by those on-disk files
            // so a driver may read it (`walk`/`reader`) just like in-process —
            // no bytes are re-shipped over the boundary.
            content: Arc::new(DiskInputContent {
                unpack_root: unpack_root.clone(),
                list_path: list_path.clone(),
                hashout,
                list_hashouts,
            }),
        },
        origin_id,
        source_addr: convert::addr_field(mi.source_addr, "ManagedRunInput.source_addr")?,
        filters: mi.filters,
        annotations: mi.annotations.into_iter().collect(),
    };
    Ok(ManagedRunInput {
        input,
        list_path,
        unpack_root,
    })
}

/// [`Content`] for a managed run input, backed by the files the host already
/// materialized onto the shared filesystem under `unpack_root`: `walk` reads
/// them from disk, `reader` re-tars them (artifacts are tar by convention).
///
/// `list_path` (Dep inputs) names this input's paths. A line is one of:
/// - a file, or one of the artifact's own symlinks (always relative);
/// - a **staging link**: an absolute symlink into the host's read-only stage
///   (`hdriver_support::stage`), for one file or for a whole subtree (an
///   unfiltered read-only input is linked as `<root>/bin`, not file by file);
/// - a real directory: a subtree link that a later input exploded to merge its
///   own entries in, so it holds both inputs' staging links.
///
/// Without a list (Support inputs) the whole `unpack_root` is walked.
///
/// Entries are the artifact's, as the in-process content reports them: a
/// staging link is never itself an entry (a subtree link stands for the files
/// under it, a file link for the file), and inside a directory other inputs
/// share, only links into the stage entries of this list's inputs count
/// ([`hdriver_support::stage::is_staged_from`]).
///
/// The unit is the list, not the artifact. Every input of one origin shares
/// one list (a group's outputs, a multi-output tool's), so each of them sees
/// all of them: the list cannot say which line is whose, and a directory one
/// of them exploded is read the same way so the answer does not depend on
/// which output asks or in which order they were staged. That matches the
/// FUSE runner, whose list holds every file of the origin; in-process, each
/// input is its own artifact.
struct DiskInputContent {
    unpack_root: PathBuf,
    list_path: Option<PathBuf>,
    /// As the host sent it. Not recomputed from the files here: that would hash
    /// the unpacked bytes, not the artifact the consumer's hashin folded in.
    hashout: String,
    /// The hashouts of every input that shares `list_path`, this one's
    /// included (only this one's for a Support input): whose staging links
    /// count inside an exploded directory.
    list_hashouts: Arc<[String]>,
}

/// One entry of a [`DiskInputContent`]: `path` where the sandbox shows it,
/// `source` what to read it from. They differ for a staging link, whose
/// `source` is the staged file it points at.
struct DiskEntry {
    path: PathBuf,
    source: PathBuf,
}

/// What a directory walk of [`DiskInputContent::descend`] keeps.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Under {
    /// Inside a stage entry: all of it is the artifact's, symlinks included.
    Staged,
    /// A directory a later input exploded: only this list's staging links.
    Exploded,
    /// A Support input's `unpack_root`: files, the artifact's own symlinks, and
    /// this input's staging links. A missing root is an empty input. Every real
    /// file there is taken as the input's, as before staging existed: the root
    /// is the input's own unless the host shares it, and then a copied input's
    /// files cannot be told apart from another's.
    Root,
}

impl DiskInputContent {
    /// This input's entries, sorted by path, each once. Lines repeat (an
    /// identical file two inputs placed, outputs of one origin sharing a list)
    /// and directory order is the filesystem's, so the sort is what makes the
    /// answer the same on every host.
    fn entries(&self) -> Result<Vec<DiskEntry>> {
        let mut out = Vec::new();
        if let Some(lp) = &self.list_path {
            let data = std::fs::read_to_string(lp)
                .with_context(|| format!("read input list file {}", lp.display()))?;
            for line in data.lines().filter(|l| !l.is_empty()) {
                self.listed(PathBuf::from(line), &mut out)?;
            }
        } else {
            self.descend(
                self.unpack_root.clone(),
                self.unpack_root.clone(),
                Under::Root,
                &mut out,
            )?;
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        out.dedup_by(|a, b| a.path == b.path);
        Ok(out)
    }

    /// The entries one list line stands for.
    fn listed(&self, path: PathBuf, out: &mut Vec<DiskEntry>) -> Result<()> {
        let md = std::fs::symlink_metadata(&path)
            .with_context(|| format!("stat listed input path {}", path.display()))?;
        if md.file_type().is_symlink() {
            let target = std::fs::read_link(&path)
                .with_context(|| format!("readlink {}", path.display()))?;
            if target.is_absolute() {
                // The host listed it for this list's inputs, so it is theirs
                // even when another input with the identical file placed the
                // link (it then points into that input's stage entry).
                return self.through_link(path, target, out);
            }
        } else if md.is_dir() {
            anyhow::ensure!(
                !self.list_hashouts.is_empty(),
                "listed input path {} is a directory, and the input has no hashout \
                 to tell its own entries there from another input's",
                path.display()
            );
            return self.descend(path.clone(), path, Under::Exploded, out);
        }
        out.push(DiskEntry {
            source: path.clone(),
            path,
        });
        Ok(())
    }

    /// The entries a staging link at `path` to `target` stands for.
    fn through_link(&self, path: PathBuf, target: PathBuf, out: &mut Vec<DiskEntry>) -> Result<()> {
        let md = std::fs::symlink_metadata(&target).with_context(|| {
            format!(
                "stat staged {} (linked at {})",
                target.display(),
                path.display()
            )
        })?;
        if md.is_dir() {
            return self.descend(path, target, Under::Staged, out);
        }
        out.push(DiskEntry {
            path,
            source: target,
        });
        Ok(())
    }

    /// Walk the directory at `source`, which the sandbox shows at `path`.
    fn descend(
        &self,
        path: PathBuf,
        source: PathBuf,
        under: Under,
        out: &mut Vec<DiskEntry>,
    ) -> Result<()> {
        let mut stack = vec![(path, source)];
        while let Some((dir, src_dir)) = stack.pop() {
            let rd = match std::fs::read_dir(&src_dir) {
                Ok(rd) => rd,
                Err(e) if under == Under::Root && e.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("read dir {}", src_dir.display()));
                }
            };
            for entry in rd {
                let entry =
                    entry.with_context(|| format!("read entry under {}", src_dir.display()))?;
                let source = entry.path();
                let ft = entry
                    .file_type()
                    .with_context(|| format!("file type of {}", source.display()))?;
                let path = dir.join(entry.file_name());
                if ft.is_dir() {
                    stack.push((path, source));
                    continue;
                }
                if ft.is_symlink() && under != Under::Staged {
                    let target = std::fs::read_link(&source)
                        .with_context(|| format!("readlink {}", source.display()))?;
                    if target.is_absolute() {
                        let own = path.strip_prefix(&self.unpack_root).is_ok_and(|rel| {
                            self.list_hashouts
                                .iter()
                                .any(|h| hdriver_support::stage::is_staged_from(&target, h, rel))
                        });
                        if own {
                            self.through_link(path, target, out)?;
                        }
                        continue;
                    }
                }
                if under != Under::Exploded {
                    out.push(DiskEntry { path, source });
                }
            }
        }
        Ok(())
    }

    /// `path` relative to `unpack_root`, as the artifact names it.
    fn rel<'p>(&self, path: &'p Path) -> &'p Path {
        path.strip_prefix(&self.unpack_root).unwrap_or(path)
    }
}

impl Content for DiskInputContent {
    fn reader(&self) -> Result<Box<dyn Read>> {
        let mut packer = TarPacker::new();
        for e in self.entries()? {
            packer.create_file(
                e.source.to_string_lossy().into_owned(),
                self.rel(&e.path).to_string_lossy().into_owned(),
            );
        }
        let mut buf = Vec::new();
        packer
            .pack(&mut buf)
            .context("pack managed input content")?;
        Ok(Box::new(std::io::Cursor::new(buf)))
    }

    fn walk(&self) -> Result<Box<dyn Iterator<Item = Result<WalkEntry>> + '_>> {
        let iter = self.entries()?.into_iter().map(move |e| {
            let rel = self.rel(&e.path).to_path_buf();
            let src = &e.source;
            let meta = std::fs::symlink_metadata(src)
                .with_context(|| format!("stat input file {}", src.display()))?;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(src)
                    .with_context(|| format!("readlink {}", src.display()))?;
                return Ok(WalkEntry {
                    path: rel,
                    kind: WalkEntryKind::Symlink { target },
                });
            }
            let x = {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    meta.permissions().mode() & 0o111 != 0
                }
                #[cfg(not(unix))]
                {
                    false
                }
            };
            let f = std::fs::File::open(src).with_context(|| format!("open {}", src.display()))?;
            Ok(WalkEntry {
                path: rel,
                kind: WalkEntryKind::File {
                    data: Box::new(f),
                    x,
                    size: meta.len(),
                },
            })
        });
        Ok(Box::new(iter))
    }

    /// Names only: no file is opened or read, unlike the default through `walk`
    /// (a staged Go SDK is ~11k files, and plugin-go only matches a name).
    fn entry_paths(&self) -> Result<Vec<PathBuf>> {
        Ok(self
            .entries()?
            .into_iter()
            .map(|e| self.rel(&e.path).to_path_buf())
            .collect())
    }

    fn hashout(&self) -> Result<String> {
        // Empty when the host could not read it, or predates the field.
        Ok(self.hashout.clone())
    }
}

// ---- Hook (build-event consumer) ----

/// Wrap an author `Hook` as an ABI-stable [`hplugin_stabby::abi::DynHook`].
pub fn make_dyn_hook(hook: Arc<dyn Hook>) -> hplugin_stabby::abi::DynHook {
    dynify(stabby::boxed::Box::new(StableHookImpl { hook }))
}

/// Wraps an author `Hook` as a [`StableHook`].
pub struct StableHookImpl {
    pub hook: Arc<dyn Hook>,
}

impl StableMeta for StableHookImpl {
    extern "C" fn meta(&self, kind: u32) -> SVec<u8> {
        match method_id::<pb::HookMethod>(kind) {
            Some(pb::HookMethod::Config) => config_response(Ok(self.hook.name())),
            // Unknown sync metadatum: empty == "none", never a hard failure.
            _ => SVec::new(),
        }
    }
}

impl StableHook for StableHookImpl {
    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>> {
        let hook = Arc::clone(&self.hook);
        dynify(stabby::boxed::Box::new(async move {
            match method_id::<pb::HookMethod>(method) {
                Some(pb::HookMethod::OnEvents) => hook_on_events(hook, req).await,
                _ => unimplemented(method),
            }
        }))
    }
}

/// Decode one host->plugin event frame into a `BuildEvent`. `None` ends the pull
/// loop (a `StreamEnd`, an error, or a non-item frame). Events ride as serde-JSON
/// inside `StreamItem.item` — the `BuildEvent` type is already serde, so there is
/// no parallel proto mirror to keep in lockstep.
fn decode_event_frame(bytes: &[u8]) -> Option<hcore::events::BuildEvent> {
    match plugin_abi::decode::<pb::Frame>(bytes).ok()?.body? {
        Body::StreamItem(si) => serde_json::from_slice(si.item.as_deref()?).ok(),
        _ => None,
    }
}

/// Consume the client-streamed events: pull each frame on a blocking thread (the
/// host's stream `next` blocks until the next event arrives), hand it to the
/// author hook, then signal end-of-stream. The reply is an empty ack — the host
/// only needs this future to resolve, which means the plugin drained the full
/// stream and ran its final flush.
async fn hook_on_events(hook: Arc<dyn Hook>, req: DynItemStream) -> SVec<u8> {
    let handle = cdylib_runtime().spawn_blocking(move || {
        loop {
            let bytes = req.next();
            // Empty == the host closed the stream (request finished).
            if bytes.is_empty() {
                break;
            }
            match decode_event_frame(&bytes) {
                Some(ev) => hook.on_event(&ev),
                None => break,
            }
        }
        hook.on_close();
    });
    // Wait for the blocking pull loop to finish (stream fully drained + the hook's
    // final flush done) before acking the host.
    drop(handle.await);
    SVec::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::io::Write as _;

    /// What the host makes of a run's wire failure, as `{:#}` renders it.
    fn failure_text(f: pb::RunFailure) -> String {
        format!("{:#}", convert::run_failure_from_pb(f))
    }

    /// What the host makes of a wire `Error` reply, as `{:#}` renders it.
    fn error_text(e: pb::Error) -> String {
        format!(
            "{:#}",
            convert::error_from_pb(e, hplugin::diagnostic::Stage::Eval)
        )
    }

    /// The frames of a run's wire failure, outermost first.
    fn failure_frames(f: &pb::RunFailure) -> Vec<String> {
        f.error
            .as_option()
            .map(|e| e.frames.clone())
            .unwrap_or_default()
    }

    /// `list_path` is absent for a Support input (which has none) and names
    /// the file list for a Dep one; a present-but-empty one is malformed, not a
    /// second spelling of "none".
    #[test]
    fn a_managed_input_list_path_is_absent_or_real_never_empty() {
        let base = |ty: pb::InputArtifactType| pb::ManagedRunInput {
            r#type: Some(ty.into()),
            source_addr: convert::addr_to_pb(
                &hmodel::htaddr::parse_addr("//app:img").expect("addr"),
            )
            .into(),
            unpack_root: Some("/u".into()),
            ..Default::default()
        };
        let support = managed_input_from_pb(base(pb::InputArtifactType::Support)).expect("support");
        assert_eq!(support.list_path, None);

        let mut dep = base(pb::InputArtifactType::Dep);
        dep.list_path = Some("/u/list".into());
        let dep = managed_input_from_pb(dep).expect("dep");
        assert_eq!(dep.list_path, Some(PathBuf::from("/u/list")));

        let mut empty = base(pb::InputArtifactType::Support);
        empty.list_path = Some(String::new());
        let err = managed_input_from_pb(empty)
            .err()
            .expect("present-empty list_path");
        assert!(
            format!("{err:#}").contains("ManagedRunInput.list_path is present but empty"),
            "{err:#}"
        );
    }

    /// The first run frame must be the start frame; a stdin chunk there is
    /// refused without its bytes reaching the error.
    #[test]
    fn a_stdin_chunk_before_the_start_frame_is_refused_without_its_bytes() {
        let frame = pb::RunInFrame {
            msg: Some(pb::run_in_frame::Msg::StdinChunk(b"s3cr3t".to_vec())),
            ..Default::default()
        };
        let stream = item_stream(std::iter::once(encode_svec(&frame)));
        let err = pull_run_start(&stream).expect_err("not a start frame");
        let msg = format!("{err:#}");
        assert!(msg.contains("stdin chunk (6 bytes)"), "{msg}");
        assert!(!msg.contains("s3cr3t") && !msg.contains("115"), "{msg}");
    }

    /// A target def with every required field, for tests that must get past
    /// decoding (an empty raw_def blob fails JSON parse, so a trivial `{}`).
    fn wire_target() -> pb::TargetDef {
        pb::TargetDef {
            addr: convert::addr_to_pb(&hmodel::htaddr::Addr::new(
                PkgBuf::from("p"),
                "t".into(),
                Default::default(),
            ))
            .into(),
            raw_def: pb::RawDefBlob {
                format: Some(pb::raw_def_blob::Format::Json.into()),
                data: Some(b"{}".to_vec()),
                ..Default::default()
            }
            .into(),
            cache: pb::CacheConfig {
                enabled: Some(true),
                remote_enabled: Some(false),
                history: Some(1),
                ..Default::default()
            }
            .into(),
            hash: Some(vec![1]),
            ..Default::default()
        }
    }

    /// A run request with every required field.
    fn wire_run(target: pb::TargetDef) -> pb::ManagedRunRequest {
        pb::ManagedRunRequest {
            request_id: Some("r".into()),
            target: target.into(),
            tree_root_path: Some("/ws".into()),
            hashin: Some("h".into()),
            sandbox_dir: Some("/sb".into()),
            sandbox_ws_dir: Some("/sb/ws".into()),
            sandbox_pkg_dir: Some("/sb/ws/p".into()),
            ..Default::default()
        }
    }

    /// `run_once` from the wire request, decoding it as `run_bidi` does.
    async fn run_once_wire(
        driver: Arc<dyn ManagedDriver>,
        request_id: String,
        req: pb::ManagedRunRequest,
        out: &tokio::sync::mpsc::Sender<SVec<u8>>,
        ct: &StdCancellationToken,
    ) -> pb::RunOutFrame {
        match RunStart::from_pb(req) {
            Ok(start) => run_once(driver, request_id, start, out, ct).await,
            Err(e) => run_out_failure(&e),
        }
    }

    fn start_frame(req: pb::ManagedRunRequest) -> SVec<u8> {
        encode_svec(&pb::RunInFrame {
            msg: Some(pb::run_in_frame::Msg::from(req)),
            ..Default::default()
        })
    }

    /// A run request missing a required field fails the run naming it — it
    /// used to default, and a `""` sandbox dir ran the target in the plugin's
    /// cwd.
    #[test]
    fn a_run_request_missing_a_path_is_refused() {
        use hcore::hasync::Cancellable;
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};

        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<SVec<u8>>(1);
        struct Unreached;
        #[async_trait::async_trait]
        impl ManagedDriver for Unreached {
            fn config(
                &self,
                _r: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                anyhow::bail!("unused")
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _r: hplugin::driver::ParseRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _r: hplugin::driver::ApplyTransitiveRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _r: ManagedRunRequest<'a, 'io>,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                panic!("a malformed request must not reach the driver")
            }
        }
        let mut req = wire_run(wire_target());
        req.sandbox_dir = None;
        let frame = futures::executor::block_on(run_once_wire(
            Arc::new(Unreached) as Arc<dyn ManagedDriver>,
            "r".into(),
            req,
            &out_tx,
            &StdCancellationToken::new(),
        ));
        match frame.msg {
            Some(pb::run_out_frame::Msg::Failure(f)) => {
                let msg = failure_text(*f);
                assert!(
                    msg.contains("missing field ManagedRunRequest.sandbox_dir"),
                    "{msg}"
                );
            }
            other => panic!("expected an error frame, got {other:?}"),
        }
    }

    // A managed input's content is readable from the files the host materialized
    // under unpack_root, scoped to this input's files via the list file.
    /// A guest driver reads the hashout the host sent, not an empty string:
    /// `oci_push`'s `${image_hashout}` runs on the far side of this seam.
    #[test]
    fn a_run_input_carries_the_hosts_hashout() {
        let wire = |hashout: Option<&str>| pb::ManagedRunInput {
            r#type: Some(pb::InputArtifactType::Dep.into()),
            origin_id: Some("image".to_string()),
            source_addr: convert::addr_to_pb(
                &hmodel::htaddr::parse_addr("//app:img").expect("addr"),
            )
            .into(),
            unpack_root: Some("/unused".to_string()),
            hashout: hashout.map(str::to_string),
            ..Default::default()
        };
        let input = managed_input_from_pb(wire(Some("abc123"))).expect("decode");
        assert_eq!(
            input.input.artifact.content.hashout().expect("hashout"),
            "abc123"
        );
        // Absent is "the host could not read one", which the content reports
        // as `""`; a present empty one is no longer a way to say that.
        let none = managed_input_from_pb(wire(None)).expect("decode");
        assert_eq!(none.input.artifact.content.hashout().expect("hashout"), "");
        assert!(managed_input_from_pb(wire(Some(""))).is_err());
        // A Dep input with no `source_addr` is malformed, not `//:`.
        let mut no_addr = wire(None);
        no_addr.source_addr = buffa::MessageField::none();
        let err = managed_input_from_pb(no_addr)
            .err()
            .expect("no source_addr");
        assert!(
            format!("{err:#}").contains("missing field ManagedRunInput.source_addr"),
            "{err:#}"
        );
    }

    #[test]
    fn disk_input_content_walks_and_tars_listed_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path().to_path_buf();
        std::fs::create_dir_all(root.join("sub")).expect("mkdir");
        std::fs::write(root.join("a.txt"), b"alpha").expect("write a");
        std::fs::write(root.join("sub/b.txt"), b"beta").expect("write b");
        // A sibling file NOT in the list must be excluded (proves per-input scoping).
        std::fs::write(root.join("other.txt"), b"nope").expect("write other");

        let list = root.join("input.list");
        {
            let mut f = std::fs::File::create(&list).expect("list");
            writeln!(f, "{}", root.join("a.txt").display()).expect("w");
            writeln!(f, "{}", root.join("sub/b.txt").display()).expect("w");
        }

        let content = disk_content(&root, Some(&list), &[]);

        // walk(): exactly the listed files, with their bytes, relative to root.
        let mut seen: BTreeMap<String, String> = BTreeMap::new();
        for e in content.walk().expect("walk") {
            let mut e = e.expect("entry");
            if let WalkEntryKind::File { data, .. } = &mut e.kind {
                let mut s = String::new();
                data.read_to_string(&mut s).expect("read");
                seen.insert(e.path.to_string_lossy().into_owned(), s);
            }
        }
        assert_eq!(seen.get("a.txt").map(String::as_str), Some("alpha"));
        assert_eq!(seen.get("sub/b.txt").map(String::as_str), Some("beta"));
        assert!(!seen.contains_key("other.txt"), "must scope to the list");

        // reader(): a tar of the same files.
        let mut buf = Vec::new();
        content
            .reader()
            .expect("reader")
            .read_to_end(&mut buf)
            .expect("read tar");
        let entries: BTreeMap<String, String> =
            hcore::hartifactcontent::tar::TarWalker::new(std::io::Cursor::new(buf))
                .expect("tar walker")
                .map(|e| {
                    let mut e = e.expect("tar entry");
                    let mut s = String::new();
                    if let WalkEntryKind::File { data, .. } = &mut e.kind {
                        data.read_to_string(&mut s).expect("read tar file");
                    }
                    (e.path.to_string_lossy().into_owned(), s)
                })
                .collect();
        assert_eq!(entries.get("a.txt").map(String::as_str), Some("alpha"));
        assert_eq!(entries.get("sub/b.txt").map(String::as_str), Some("beta"));
        assert!(!entries.contains_key("other.txt"));
    }

    /// A tar artifact held in memory, keyed for staging by `hash`.
    struct TarBytes {
        bytes: Vec<u8>,
        hash: String,
    }

    impl Content for TarBytes {
        fn reader(&self) -> Result<Box<dyn Read>> {
            Ok(Box::new(std::io::Cursor::new(self.bytes.clone())))
        }
        fn walk(&self) -> Result<Box<dyn Iterator<Item = Result<WalkEntry>> + '_>> {
            Ok(Box::new(hcore::hartifactcontent::tar::TarWalker::new(
                self.reader()?,
            )?))
        }
        fn hashout(&self) -> Result<String> {
            Ok(self.hash.clone())
        }
    }

    /// One file of a [`tar_artifact`]: its path, and what it is.
    enum Member {
        File(&'static str, &'static str, bool),
        /// A relative symlink to `target`.
        Link(&'static str, &'static str),
    }

    /// A tar artifact of `members`, hashout `hash`.
    fn tar_artifact(hash: &str, members: &[Member]) -> Arc<dyn Content> {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let mut packer = TarPacker::new();
        for m in members {
            match *m {
                Member::File(at, body, x) => packer.create_raw(body.as_bytes().to_vec(), at, x),
                Member::Link(at, target) => {
                    let src = dir.path().join(at.replace('/', "_"));
                    std::os::unix::fs::symlink(target, &src).expect("symlink");
                    packer.create_file(src.display().to_string(), at);
                }
            }
        }
        let mut bytes = Vec::new();
        packer.pack(&mut bytes).expect("pack");
        Arc::new(TarBytes {
            bytes,
            hash: hash.to_string(),
        })
    }

    /// Stage `content` read-only (not per file) into `root`, as the OS runner
    /// does, appending to the list at `list` when there is one.
    fn stage_read_only(content: &Arc<dyn Content>, stage: &Path, root: &Path, list: Option<&Path>) {
        let mut list = list.map(|p| hdriver_support::stage::ListFile::new(p.to_path_buf()));
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        rt.block_on(hdriver_support::stage::stage_and_link(
            content,
            stage,
            "//:tool",
            root,
            list.as_mut(),
            &[],
            false,
            &StdCancellationToken::new(),
        ))
        .expect("stage");
        // The hold only guards against a concurrent gc; the entry stays.
    }

    /// The content of the first of the inputs with `hashouts` that share the
    /// list at `list`.
    fn disk_content(root: &Path, list: Option<&Path>, hashouts: &[&str]) -> DiskInputContent {
        DiskInputContent {
            unpack_root: root.to_path_buf(),
            list_path: list.map(Path::to_path_buf),
            hashout: hashouts.first().map(|h| h.to_string()).unwrap_or_default(),
            list_hashouts: hashouts.iter().map(|h| h.to_string()).collect(),
        }
    }

    fn paths(c: &DiskInputContent) -> Vec<String> {
        c.entry_paths()
            .expect("entry paths")
            .into_iter()
            .map(|p| p.display().to_string())
            .collect()
    }

    /// `walk`, as `path -> "file:<bytes>:<x>"` or `"link:<target>"`.
    fn walked(c: &DiskInputContent) -> BTreeMap<String, String> {
        c.walk()
            .expect("walk")
            .map(|e| {
                let mut e = e.expect("entry");
                let v = match &mut e.kind {
                    WalkEntryKind::File { data, x, .. } => {
                        let mut s = String::new();
                        data.read_to_string(&mut s).expect("read");
                        format!("file:{s}:{x}")
                    }
                    WalkEntryKind::Symlink { target } => format!("link:{}", target.display()),
                };
                (e.path.display().to_string(), v)
            })
            .collect()
    }

    /// The members of `c.reader()`'s tar, as [`walked`] renders them.
    fn tarred(c: &DiskInputContent) -> BTreeMap<String, String> {
        let r = c.reader().expect("reader");
        hcore::hartifactcontent::tar::TarWalker::new(r)
            .expect("tar walker")
            .map(|e| {
                let mut e = e.expect("tar entry");
                let v = match &mut e.kind {
                    WalkEntryKind::File { data, x, .. } => {
                        let mut s = String::new();
                        data.read_to_string(&mut s).expect("read");
                        format!("file:{s}:{x}")
                    }
                    WalkEntryKind::Symlink { target } => format!("link:{}", target.display()),
                };
                (e.path.display().to_string(), v)
            })
            .collect()
    }

    /// The `gotool = "//pkg:go"` bug: a read-only dep is staged as subtree
    /// symlinks, so its list names a subtree's root, not the files under it. The
    /// guest must still see the artifact's entries, as the artifact itself
    /// shows them in-process: `go/bin/go` a file, the artifact's own symlink a
    /// symlink. The shape is a Go SDK's: a single-child chain (`toolchain`,
    /// kept a real directory) down to a branching root (`go`, one link).
    #[test]
    fn disk_input_content_reports_the_artifact_under_a_symlinked_subtree() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (stage, root) = (tmp.path().join("stage"), tmp.path().join("ws"));
        let list = tmp.path().join("input.list");
        let sdk = tar_artifact(
            "sdk",
            &[
                Member::File("toolchain/go/bin/go", "#!/bin/sh\n", true),
                Member::File("toolchain/go/VERSION", "go1.27", false),
                Member::Link("toolchain/go/gobin", "bin/go"),
            ],
        );
        stage_read_only(&sdk, &stage, &root, Some(&list));
        assert_eq!(
            std::fs::read_to_string(&list).expect("list"),
            format!("{}\n", root.join("toolchain/go").display()),
            "precondition: the list names the subtree's root, one link"
        );

        let disk = disk_content(&root, Some(&list), &["sdk"]);
        assert_eq!(
            paths(&disk),
            [
                "toolchain/go/VERSION",
                "toolchain/go/bin/go",
                "toolchain/go/gobin"
            ]
        );
        let expected = BTreeMap::from([
            (
                "toolchain/go/VERSION".to_string(),
                "file:go1.27:false".to_string(),
            ),
            (
                "toolchain/go/bin/go".to_string(),
                "file:#!/bin/sh\n:true".to_string(),
            ),
            ("toolchain/go/gobin".to_string(), "link:bin/go".to_string()),
        ]);
        assert_eq!(walked(&disk), expected);
        assert_eq!(tarred(&disk), expected, "reader() packs the same entries");
    }

    /// A file content root is staged as one link to the file: the guest sees
    /// the file, never a link into the stage (which `reader()` would refuse
    /// to pack, being absolute).
    #[test]
    fn disk_input_content_reads_a_staged_file_through_its_link() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (stage, root) = (tmp.path().join("stage"), tmp.path().join("ws"));
        let list = tmp.path().join("input.list");
        let go = tar_artifact("go", &[Member::File("go", "#!/bin/sh\n", true)]);
        stage_read_only(&go, &stage, &root, Some(&list));

        let disk = disk_content(&root, Some(&list), &["go"]);
        let expected = BTreeMap::from([("go".to_string(), "file:#!/bin/sh\n:true".to_string())]);
        assert_eq!(walked(&disk), expected);
        assert_eq!(tarred(&disk), expected);
    }

    /// A later input exploding the earlier one's subtree link into a real
    /// directory: each input still sees only its own files, not the other's,
    /// nor a file something else wrote there.
    #[test]
    fn disk_input_content_keeps_its_own_files_in_an_exploded_directory() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (stage, root) = (tmp.path().join("stage"), tmp.path().join("ws"));
        let (list_a, list_b) = (tmp.path().join("a.list"), tmp.path().join("b.list"));
        let a = tar_artifact(
            "hash-a",
            &[
                Member::File("lib/a.txt", "a", false),
                Member::File("lib/sub/x.txt", "x", false),
                Member::File("lib/sub/y.txt", "y", false),
                Member::Link("lib/latest", "a.txt"),
            ],
        );
        let b = tar_artifact("hash-b", &[Member::File("lib/b.txt", "b", false)]);
        stage_read_only(&a, &stage, &root, Some(&list_a));
        stage_read_only(&b, &stage, &root, Some(&list_b));
        assert!(
            std::fs::symlink_metadata(root.join("lib"))
                .expect("lstat")
                .is_dir(),
            "precondition: `lib` was exploded into a real directory"
        );
        std::fs::write(root.join("lib/source_map.json"), "{}").expect("a consumer's own file");

        let disk_a = disk_content(&root, Some(&list_a), &["hash-a"]);
        assert_eq!(
            paths(&disk_a),
            ["lib/a.txt", "lib/latest", "lib/sub/x.txt", "lib/sub/y.txt"]
        );
        let walked_a = walked(&disk_a);
        assert_eq!(
            walked_a.get("lib/sub/x.txt").map(String::as_str),
            Some("file:x:false")
        );
        assert_eq!(
            walked_a.get("lib/latest").map(String::as_str),
            Some("link:a.txt"),
            "the artifact's own link stays one, read through the re-linked staging link"
        );
        assert_eq!(
            paths(&disk_content(&root, Some(&list_b), &["hash-b"])),
            ["lib/b.txt"]
        );
    }

    /// Inputs of one origin share one list. Each of them sees all of them,
    /// whichever asks and whichever was staged first, also once a later one
    /// exploded an earlier one's link (the list cannot say which line is whose).
    #[test]
    fn disk_input_content_inputs_sharing_a_list_see_the_same_entries() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (stage, root) = (tmp.path().join("stage"), tmp.path().join("ws"));
        let list = tmp.path().join("origin.list");
        let o1 = tar_artifact(
            "hash-1",
            &[
                Member::File("lib/a.txt", "a", false),
                Member::File("lib/c.txt", "c", false),
            ],
        );
        let o2 = tar_artifact("hash-2", &[Member::File("lib/b.txt", "b", false)]);
        stage_read_only(&o1, &stage, &root, Some(&list));
        stage_read_only(&o2, &stage, &root, Some(&list));

        let all = ["lib/a.txt", "lib/b.txt", "lib/c.txt"];
        let wire = |hashout: &str| pb::ManagedRunInput {
            r#type: Some(pb::InputArtifactType::Dep.into()),
            origin_id: Some("dep|tool|0".into()),
            source_addr: convert::addr_to_pb(&hmodel::htaddr::parse_addr("//:tool").expect("addr"))
                .into(),
            unpack_root: Some(root.display().to_string()),
            list_path: Some(list.display().to_string()),
            hashout: Some(hashout.into()),
            ..Default::default()
        };
        let inputs = managed_inputs_from_pb(vec![wire("hash-1"), wire("hash-2")]).expect("decode");
        for input in &inputs {
            assert_eq!(
                input
                    .input
                    .artifact
                    .content
                    .entry_paths()
                    .expect("entry paths")
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>(),
                all
            );
        }
    }

    /// The failures a staged input's view cannot paper over: a staging link
    /// whose entry is gone (a cleared stage), and a listed directory with no
    /// hashout to tell whose links in it are whose.
    #[test]
    fn disk_input_content_fails_on_what_it_cannot_attribute() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("d")).expect("mkdir");
        std::os::unix::fs::symlink(dir.path().join("stage/gone/x"), root.join("x"))
            .expect("symlink");
        let list = dir.path().join("input.list");

        std::fs::write(&list, format!("{}\n", root.join("x").display())).expect("list");
        let err = disk_content(&root, Some(&list), &["h"])
            .entry_paths()
            .expect_err("dangling staging link");
        assert!(format!("{err:#}").contains("stat staged"), "{err:#}");

        std::fs::write(&list, format!("{}\n", root.join("d").display())).expect("list");
        let err = disk_content(&root, Some(&list), &[])
            .entry_paths()
            .expect_err("a directory with no hashout");
        assert!(format!("{err:#}").contains("no hashout"), "{err:#}");
    }

    /// Lines the copy path writes: files and the artifact's own symlinks, which
    /// stay symlinks even when they point at a directory, are reported once
    /// however often they are listed, and are named without being opened.
    #[test]
    fn disk_input_content_takes_listed_files_and_links_as_they_are() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let root = dir.path().join("ws");
        std::fs::create_dir_all(root.join("d")).expect("mkdir");
        std::fs::write(root.join("d/f.txt"), "f").expect("write");
        std::os::unix::fs::symlink("d", root.join("l")).expect("symlink");
        let list = dir.path().join("input.list");
        let (f, l) = (root.join("d/f.txt"), root.join("l"));
        std::fs::write(
            &list,
            format!("{}\n{}\n{}\n", f.display(), l.display(), f.display()),
        )
        .expect("list");

        let disk = disk_content(&root, Some(&list), &[]);
        assert_eq!(paths(&disk), ["d/f.txt", "l"]);
        assert_eq!(
            walked(&disk),
            BTreeMap::from([
                ("d/f.txt".to_string(), "file:f:false".to_string()),
                ("l".to_string(), "link:d".to_string()),
            ])
        );

        // `entry_paths` only names: an unreadable file is still listed.
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o000)).expect("chmod");
        assert_eq!(paths(&disk), ["d/f.txt", "l"]);
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    }

    /// A Support input has no list: its `unpack_root` is walked, through this
    /// input's subtree links. A root that was never created is an empty input.
    #[test]
    fn disk_input_content_walks_a_support_root_through_its_links() {
        let tmp = hcore::fsutil::tempdir().expect("tempdir");
        let (stage, root) = (tmp.path().join("stage"), tmp.path().join("ws"));
        let sdk = tar_artifact(
            "support",
            &[
                Member::File("sdk/bin/tool", "t", true),
                Member::File("sdk/lib/data", "d", false),
            ],
        );
        stage_read_only(&sdk, &stage, &root, None);

        assert_eq!(
            paths(&disk_content(&root, None, &["support"])),
            ["sdk/bin/tool", "sdk/lib/data"]
        );
        assert!(
            paths(&disk_content(
                &tmp.path().join("absent"),
                None,
                &["support"]
            ))
            .is_empty()
        );
    }

    use hcore::hasync::Cancellable;
    use hcore::htvalue::Value;
    use hcore::htvalue::signature::{FnSignature, Param, ParamType};
    use hplugin::function::{DeclaredState, DeclaredTarget, FunctionRegistry, FunctionSlot};
    use hplugin::provider::{
        ConfigResponse, GetResponse, ListPackageResponse, ListResponse, ProbeResponse,
    };
    use hplugin_stabby::load_stable::decode_functions;
    use std::path::Path;

    // A provider with a state schema and no functions: functions are the
    // plugin's, not the provider's.
    struct FnProvider;

    /// `echo(msg, times=1)`, whose handler reads the call context's `pkg` — so
    /// the tests prove both the call arguments and the FnCallContext cross the
    /// seam, not just the metadata.
    fn echo_def() -> PluginFnDef {
        PluginFnDef {
            name: "echo".into(),
            signature: FnSignature {
                positional: vec![Param::required("msg", ParamType::String)],
                named: vec![Param::optional("times", ParamType::Int, Value::Int(1))],
                variadic: None,
                returns: ParamType::String,
            },
            doc: "Echo `msg` `times` times, prefixed by the calling package.".into(),
            func: Arc::new(EchoFn),
        }
    }

    /// A plugin's functions through the seam and back, as the loader sees
    /// them: metadata crossed as `NamedFunction` bytes, decoded once, each
    /// calling through the plugin's one handle.
    fn through_the_seam(plugin: &str, defs: Vec<PluginFnDef>) -> Vec<PluginFnDef> {
        let (named, handle) = make_plugin_functions(plugin, defs).expect("export");
        decode_functions(plugin, named.into_iter().collect(), handle).expect("load")
    }

    fn call(def: &PluginFnDef, pkg: &str, positional: Vec<Value>) -> Result<FnOutcome> {
        let root = std::path::PathBuf::from("/ws");
        let ctx = FnCallContext {
            pkg,
            root: Path::new(&root),
        };
        futures::executor::block_on(def.func.call(
            &ctx,
            FnArgs {
                positional,
                named: Default::default(),
            },
        ))
    }

    /// Fails with a [`Diagnostic`](hplugin::diagnostic::Diagnostic) under a
    /// context, as a plugin's error chains.
    struct DiagnosticFn;
    #[async_trait::async_trait]
    impl PluginFn for DiagnosticFn {
        async fn call(&self, _ctx: &FnCallContext<'_>, _args: FnArgs) -> Result<FnOutcome> {
            use hplugin::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc, Stage};
            // It claims another stage and another plugin: the host keeps
            // neither.
            let mut d = Diagnostic::new(Stage::Run, "no image named `bse`")
                .with_plugin("impostor")
                .with_location(
                    SourceLoc::checked("p/BUILD".into(), 3, 9).map_err(anyhow::Error::msg)?,
                )
                .with_snippet("  3 | image(\"bse\")")
                .with_hint(Hint::new(HintKind::DidYouMean, "base"));
            d.truncated = true;
            Err(anyhow::Error::new(d).context("resolving the image"))
        }
    }

    /// D2 (0.22.0): the diagnostic a plugin's error carries crosses the seam
    /// on the plugin's side (`Error.diagnostic`) and comes back on the host's
    /// error chain, where `find_diagnostic` finds it, while the error's text
    /// stays the plugin's chain with the diagnostic's text once.
    #[test]
    fn a_plugin_error_diagnostic_crosses_the_seam() {
        use hplugin::diagnostic::{HintKind, SourceLoc, Stage, find_diagnostic};
        let defs = through_the_seam(
            "mock",
            vec![PluginFnDef {
                name: "fail".into(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(DiagnosticFn),
            }],
        );
        let err = call(&defs[0], "p", vec![]).expect_err("the call fails");
        let d = find_diagnostic(&err).expect("the diagnostic crossed");
        // The loader names the stage of the call (a function: Eval) and the
        // plugin it loaded, whatever the plugin wrote.
        assert_eq!(d.stage, Stage::Eval);
        assert_eq!(d.plugin.as_deref(), Some("mock"));
        assert_eq!(d.message, "no image named `bse`");
        assert_eq!(
            d.location,
            Some(SourceLoc::checked("p/BUILD".into(), 3, 9).expect("relative"))
        );
        assert_eq!(d.snippet.as_deref(), Some("  3 | image(\"bse\")"));
        assert_eq!(
            d.hints,
            vec![hplugin::diagnostic::Hint::new(HintKind::DidYouMean, "base")]
        );
        assert!(d.truncated);
        let text = hcore::hmemoizer::chain_message(&err);
        assert!(text.contains("resolving the image"), "{text}");
        assert_eq!(text.matches("no image named").count(), 1, "{text}");
    }

    /// The error every [`DiagProvider`] and [`DiagDriver`] call fails with: a
    /// [`Diagnostic`](hplugin::diagnostic::Diagnostic) for `method` under a
    /// context, as a plugin's error chains. Every field is set, and two are
    /// set wrong on purpose: another call's stage and another plugin, which
    /// the host replaces with its own.
    fn diag_err(method: &str) -> anyhow::Error {
        use hplugin::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc, Stage};
        let loc = SourceLoc::checked("p/BUILD".into(), 4, 2).expect("relative");
        let mut d = Diagnostic::new(Stage::Eval, format!("{method} refused `x`"))
            .with_location(loc)
            .with_snippet("  4 | x()")
            .with_hint(Hint::new(HintKind::DidYouMean, "y"))
            .with_hint(Hint::new(HintKind::SeeLog, "see p/log.txt"))
            .with_plugin("impostor");
        d.truncated = true;
        anyhow::Error::new(d).context(format!("in {method}"))
    }

    /// The stage the host gives a failure of `method`'s call.
    fn call_stage(method: &str) -> hplugin::diagnostic::Stage {
        use hplugin::diagnostic::Stage;
        match method {
            "parse" => Stage::Parse,
            "apply_transitive" => Stage::Link,
            "run" => Stage::Run,
            _ => Stage::Spec,
        }
    }

    /// `err`, as the host decoded it, carries [`diag_err`]'s diagnostic for
    /// `method` on its chain, whole: the stage of the call, `plugin` (the
    /// name the host loaded it under) as its blame, the location, snippet,
    /// both hints and the truncation flag; its context in the text, and the
    /// diagnostic's text once.
    fn assert_diag_crossed(err: &anyhow::Error, method: &str, plugin: &str) {
        use hplugin::diagnostic::{Hint, HintKind, SourceLoc, find_diagnostic};
        let d = find_diagnostic(err).unwrap_or_else(|| panic!("{method}: no diagnostic: {err:#}"));
        assert_eq!(d.stage, call_stage(method), "{method}");
        assert_eq!(d.plugin.as_deref(), Some(plugin), "{method}");
        assert_eq!(d.message, format!("{method} refused `x`"));
        assert_eq!(
            d.location,
            Some(SourceLoc::checked("p/BUILD".into(), 4, 2).expect("relative")),
            "{method}"
        );
        assert_eq!(d.snippet.as_deref(), Some("  4 | x()"), "{method}");
        assert_eq!(
            d.hints,
            vec![
                Hint::new(HintKind::DidYouMean, "y"),
                Hint::new(HintKind::SeeLog, "see p/log.txt"),
            ],
            "{method}"
        );
        assert!(d.truncated, "{method}");
        let text = hcore::hmemoizer::chain_message(err);
        assert!(text.contains(&format!("in {method}")), "{method}: {text}");
        assert_eq!(text.matches("refused `x`").count(), 1, "{method}: {text}");
    }

    /// A provider whose every call fails with [`diag_err`].
    struct DiagProvider;
    impl Provider for DiagProvider {
        fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "diag".into(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            Box::pin(async { Err(diag_err("list")) })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                let items: Vec<Result<ListPackageResponse>> = vec![
                    Ok(ListPackageResponse {
                        pkg: PkgBuf::from("p"),
                    }),
                    Err(diag_err("list_packages")),
                ];
                Ok(Box::new(items.into_iter()) as Box<_>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::Other(diag_err("get"))) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Box::pin(async { Err(diag_err("probe")) })
        }
    }

    /// The name [`diag_provider_host`] loads [`DiagProvider`] under, which
    /// the host blames its diagnostics on.
    const DIAG_PROVIDER: &str = "diag";

    fn diag_provider_host() -> hplugin_stabby::load_stable::StableRemoteProvider {
        let dynp = make_dyn_provider(Arc::new(DiagProvider) as Arc<dyn Provider>);
        hplugin_stabby::load_stable::StableRemoteProvider::new(dynp, DIAG_PROVIDER).expect("load")
    }

    /// D2: a provider's `list` that fails crosses with its diagnostic (the
    /// host's `StreamEnd` decode).
    #[test]
    fn a_list_error_diagnostic_crosses_the_seam() {
        let host = diag_provider_host();
        let ct = StdCancellationToken::new();
        let listed = futures::executor::block_on(host.list(
            ListRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ));
        let err = match listed {
            Err(e) => e,
            Ok(mut iter) => match iter.next() {
                Some(Err(e)) => e,
                Some(Ok(_)) => panic!("list yields no item"),
                None => panic!("list ends with its error"),
            },
        };
        assert_diag_crossed(&err, "list", DIAG_PROVIDER);
    }

    /// D2: a `list_packages` item that fails mid-stream crosses with its
    /// diagnostic, after the package before it.
    #[test]
    fn a_list_packages_error_diagnostic_crosses_the_seam() {
        let host = diag_provider_host();
        let ct = StdCancellationToken::new();
        let mut iter = futures::executor::block_on(host.list_packages(
            ListPackagesRequest {
                prefix: PkgBuf::from(""),
            },
            &ct,
        ))
        .expect("the stream opens");
        let first = iter.next().expect("one package").expect("ok package");
        assert_eq!(first.pkg, PkgBuf::from("p"));
        let err = match iter.next() {
            Some(Err(e)) => e,
            _ => panic!("the second item is the error"),
        };
        assert_diag_crossed(&err, "list_packages", DIAG_PROVIDER);
    }

    /// D2: a `get` that fails crosses as a `GetError` with its diagnostic.
    #[test]
    fn a_get_error_diagnostic_crosses_the_seam() {
        let host = diag_provider_host();
        let ct = StdCancellationToken::new();
        let got = futures::executor::block_on(host.get(
            GetRequest {
                request_id: String::new(),
                addr: hmodel::htaddr::Addr::new(PkgBuf::from("p"), "t".into(), Default::default()),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ));
        match got {
            Err(GetError::Other(e)) => assert_diag_crossed(&e, "get", DIAG_PROVIDER),
            Err(GetError::NotFound) => panic!("get fails with its error, not NotFound"),
            Ok(_) => panic!("get fails"),
        }
    }

    /// A provider that lists one family with its facts and answers `get`
    /// with a meta: `:bad`'s is invalid, as a plugin that builds a
    /// `TargetMeta` by hand could make it.
    struct MetaProvider;

    fn meta_fixture() -> hplugin::provider::TargetMeta {
        use hplugin::provider::{AttachDecl, MetaDecl, TargetMeta};
        TargetMeta::check(&MetaDecl {
            doc: Some("Run one test\n\nUncached.".into()),
            params: vec![("test".into(), None), ("port".into(), Some("1".into()))],
            attach: vec![AttachDecl {
                files: vec!["*_test.go".into()],
                pattern: Some(r"^func (Test\w*)\(".into()),
                bind: [("test".to_owned(), "^{symbol}$".to_owned())].into(),
                ..AttachDecl::default()
            }],
            endpoints: vec![hplugin::provider::EndpointDecl {
                name: "debug".into(),
                protocol: "delve".into(),
                port: 2345,
                program: None,
            }],
            listed_args: vec!["v".into()],
        })
        .expect("valid")
        .meta
        .expect("declares something")
    }

    fn meta_facts() -> hmodel::htmatcher::ListedFacts {
        hmodel::htmatcher::ListedFacts::default()
            .with_attach_hint(["*_test.go"])
            .with_family(true)
    }

    impl Provider for MetaProvider {
        fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "metap".into(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            Box::pin(async {
                let items: Vec<Result<ListResponse>> = vec![Ok(ListResponse::with_facts(
                    hmodel::htaddr::Addr::new(PkgBuf::from("p"), "t".into(), Default::default()),
                    meta_facts(),
                ))];
                Ok(Box::new(items.into_iter()) as Box<_>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Box::pin(async move {
                let mut meta = meta_fixture();
                if req.addr.name == "bad" {
                    // A param that shares a listed arg's name (I3).
                    meta.listed_args.insert("test".into());
                }
                let spec = hplugin::provider::TargetSpec {
                    addr: req.addr.clone(),
                    driver: "exec".into(),
                    // `retry` (0.24.1) rides the spec, provider to host.
                    retry: (req.addr.name == "retry")
                        .then(|| hplugin::provider::RetrySpec::retries(4)),
                    ..Default::default()
                };
                Ok(GetResponse::with_meta(spec, Some(Arc::new(meta))))
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    fn meta_get(
        host: &hplugin_stabby::load_stable::StableRemoteProvider,
        name: &str,
    ) -> std::result::Result<GetResponse, GetError> {
        let ct = StdCancellationToken::new();
        futures::executor::block_on(host.get(
            GetRequest {
                request_id: String::new(),
                addr: hmodel::htaddr::Addr::new(PkgBuf::from("p"), name.into(), Default::default()),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ))
    }

    /// `abi_meta_roundtrip` (0.24.0): a cdylib provider's `get` meta and its
    /// listed `attach_hint`/`family` facts reach the host through the real
    /// seam, the meta checked into the same `TargetMeta` the plugin built. (A
    /// declaring function's metadata crosses in
    /// `plugin_functions_roundtrip`'s `declare` call.)
    #[test]
    fn abi_meta_roundtrip() {
        let dynp = make_dyn_provider(Arc::new(MetaProvider) as Arc<dyn Provider>);
        let host =
            hplugin_stabby::load_stable::StableRemoteProvider::new(dynp, "metap").expect("load");
        let ct = StdCancellationToken::new();
        let listed: Vec<ListResponse> = futures::executor::block_on(host.list(
            ListRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ))
        .expect("list")
        .collect::<Result<_>>()
        .expect("items");
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].facts, meta_facts());

        let got = meta_get(&host, "t").unwrap_or_else(|_| panic!("get t"));
        assert_eq!(got.meta.as_deref(), Some(&meta_fixture()));
        assert_eq!(got.target_spec.driver, "exec");
    }

    /// D11, through the stabby seam: a cdylib provider's `TargetSpec.retry`
    /// reaches the host; a spec that declares none reads as none.
    #[test]
    fn retry_target_spec_crosses_the_stabby_seam() {
        let dynp = make_dyn_provider(Arc::new(MetaProvider) as Arc<dyn Provider>);
        let host =
            hplugin_stabby::load_stable::StableRemoteProvider::new(dynp, "metap").expect("load");
        let got = meta_get(&host, "retry").unwrap_or_else(|_| panic!("get retry"));
        assert_eq!(
            got.target_spec.retry,
            Some(hplugin::provider::RetrySpec::retries(4))
        );
        let got = meta_get(&host, "t").unwrap_or_else(|_| panic!("get t"));
        assert_eq!(got.target_spec.retry, None);
    }

    /// `abi_invalid_meta_refused` through the seam (I11): a meta the check
    /// refuses fails the `get` at the host's decode, naming the target.
    #[test]
    fn an_invalid_meta_is_refused_at_decode() {
        let dynp = make_dyn_provider(Arc::new(MetaProvider) as Arc<dyn Provider>);
        let host =
            hplugin_stabby::load_stable::StableRemoteProvider::new(dynp, "metap").expect("load");
        match meta_get(&host, "bad") {
            Err(GetError::Other(e)) => {
                let msg = format!("{e:#}");
                assert!(msg.contains("//p:bad"), "{msg}");
                assert!(
                    e.chain()
                        .any(|c| c.downcast_ref::<hplugin::provider::MetaError>().is_some()),
                    "{msg}"
                );
            }
            Err(GetError::NotFound) => panic!("refused, not NotFound"),
            Ok(_) => panic!("an invalid meta must be refused"),
        }
    }

    /// D2: a `probe` that fails crosses with its diagnostic.
    #[test]
    fn a_probe_error_diagnostic_crosses_the_seam() {
        let host = diag_provider_host();
        let ct = StdCancellationToken::new();
        let probed = futures::executor::block_on(host.probe(
            ProbeRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
            },
            &ct,
        ));
        match probed {
            Err(e) => assert_diag_crossed(&e, "probe", DIAG_PROVIDER),
            Ok(_) => panic!("probe fails"),
        }
    }

    /// A managed driver whose `parse` and `apply_transitive` fail with
    /// [`diag_err`].
    struct DiagDriver;
    #[async_trait::async_trait]
    impl ManagedDriver for DiagDriver {
        fn config(
            &self,
            _r: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "diagdrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _r: hplugin::driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            Err(diag_err("parse"))
        }
        async fn apply_transitive(
            &self,
            _r: hplugin::driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            Err(diag_err("apply_transitive"))
        }
        /// A run whose `hashin` is `exit` fails as a process exiting 3, the
        /// diagnostic under it; any other fails with the diagnostic alone.
        async fn run<'a, 'io>(
            &self,
            r: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            let err = diag_err("run");
            if r.request.hashin == "exit" {
                let exit = hcore::process::Exit::Code(3);
                return Err(err.context(hplugin::error::ProcessFailed::new(
                    "exit status: 3".to_string(),
                    Some(exit),
                )));
            }
            Err(err)
        }
    }

    /// The plugin [`diag_driver_host`] loads [`DiagDriver`] under.
    const DIAG_PLUGIN: &str = "diagplug";

    fn diag_driver_host() -> hplugin_stabby::load_stable::StableRemoteManagedDriver {
        let dynd = make_dyn_managed_driver(Arc::new(DiagDriver) as Arc<dyn ManagedDriver>);
        hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "diagdrv")
            .expect("load")
            .with_plugin(DIAG_PLUGIN)
    }

    /// D2: a driver's `parse` that fails crosses with its diagnostic.
    #[test]
    fn a_parse_error_diagnostic_crosses_the_seam() {
        let host = diag_driver_host();
        let ct = StdCancellationToken::new();
        match futures::executor::block_on(host.parse(parse_request(), &ct)) {
            Err(e) => assert_diag_crossed(&e, "parse", DIAG_PLUGIN),
            Ok(_) => panic!("parse fails"),
        }
    }

    /// D2: a driver's `run` that fails crosses with its diagnostic in the
    /// `RunFailure` (field 6), with no exit and under a process's exit alike.
    #[test]
    fn a_run_error_diagnostic_crosses_the_seam() {
        let host = diag_driver_host();
        let ct = StdCancellationToken::new();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "r".to_string();
        for (hashin, exit) in [("h", None), ("exit", Some(hcore::process::Exit::Code(3)))] {
            let mut rr = RunRequest::new(&id, &target, "/sb");
            rr.hashin = hashin;
            let req = hdriver_support::driver_managed::ManagedRunRequest {
                request: rr,
                sandbox_dir: "/sb".into(),
                sandbox_ws_dir: "/sb/ws".into(),
                sandbox_pkg_dir: "/sb/ws/p".into(),
                inputs: vec![],
            };
            match futures::executor::block_on(host.run(req, &ct)) {
                Err(e) => {
                    assert_eq!(hplugin::error::process_exit(&e), exit, "{hashin}: {e:#}");
                    assert_diag_crossed(&e, "run", DIAG_PLUGIN);
                }
                Ok(_) => panic!("{hashin}: run fails"),
            }
        }
    }

    /// A managed driver that advertises a retry default on every def, and
    /// whose `run` fails marked by `mark`.
    struct RetryDriver {
        mark: fn(anyhow::Error) -> anyhow::Error,
    }

    fn mark_retryable(err: anyhow::Error) -> anyhow::Error {
        hplugin::error::Retryable::new(hplugin::error::RetryableKind::HttpStatus, "503").mark(err)
    }

    fn mark_still_running(err: anyhow::Error) -> anyhow::Error {
        hplugin::error::StillRunning::new("group not confirmed empty").mark(err)
    }

    fn advertised_retry() -> hplugin::provider::RetrySpec {
        hplugin::provider::RetrySpec {
            enabled: None,
            max_retries: Some(5),
            backoff: hplugin::provider::RetryBackoff {
                initial_ms: Some(500),
                max_ms: Some(8_000),
                multiplier: None,
            },
        }
    }

    #[async_trait::async_trait]
    impl ManagedDriver for RetryDriver {
        fn config(
            &self,
            _r: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "retrydrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        /// I1: the spec it is sent has no `retry`, whatever the target
        /// declared; a def that says otherwise fails the parse.
        async fn parse(
            &self,
            r: hplugin::driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            anyhow::ensure!(
                r.target_spec.retry.is_none(),
                "the driver was sent the target's retry"
            );
            let mut target_def = convert::target_def_from_pb(wire_target())?;
            target_def.retry = Some(Arc::new(advertised_retry()));
            Ok(hplugin::driver::ParseResponse { target_def })
        }
        async fn apply_transitive(
            &self,
            _r: hplugin::driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            anyhow::bail!("unused")
        }
        async fn run<'a, 'io>(
            &self,
            _r: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            let err = anyhow::anyhow!("registry answered 503").context("push manifest");
            Err((self.mark)(err))
        }
    }

    fn retry_driver_host() -> hplugin_stabby::load_stable::StableRemoteManagedDriver {
        retry_driver_host_marking(mark_retryable)
    }

    fn retry_driver_host_marking(
        mark: fn(anyhow::Error) -> anyhow::Error,
    ) -> hplugin_stabby::load_stable::StableRemoteManagedDriver {
        let dynd =
            make_dyn_managed_driver(Arc::new(RetryDriver { mark }) as Arc<dyn ManagedDriver>);
        hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "retrydrv")
            .expect("load")
            .with_plugin("retryplug")
    }

    /// D11, through the stabby seam: the driver's advertised default
    /// (`TargetDef.retry`) comes back with its def, and the target's own
    /// `retry` is never sent to the driver (I1).
    #[test]
    fn retry_driver_default_crosses_the_stabby_seam() {
        let host = retry_driver_host();
        let ct = StdCancellationToken::new();
        let mut req = parse_request();
        req.target_spec = Arc::new(hplugin::provider::TargetSpec {
            retry: Some(hplugin::provider::RetrySpec::retries(9)),
            ..(*req.target_spec).clone()
        });
        let parsed = futures::executor::block_on(host.parse(req, &ct)).expect("parse");
        assert_eq!(
            parsed.target_def.retry.as_deref(),
            Some(&advertised_retry())
        );
    }

    /// I3/D11, through the stabby seam: a run's `Retryable` mark comes back
    /// typed on the host's error, and adds no words to it.
    #[test]
    fn retry_mark_crosses_the_stabby_seam() {
        let err = run_retry_driver(retry_driver_host());
        assert_eq!(
            hplugin::error::retryable(&err),
            Some(&hplugin::error::Retryable::new(
                hplugin::error::RetryableKind::HttpStatus,
                "503"
            )),
            "{err:#}"
        );
        assert!(hplugin::error::still_running(&err).is_none(), "{err:#}");
        mark_is_no_frame(&err);
    }

    /// I6 case b, through the stabby seam: a run's `StillRunning` mark comes
    /// back typed on the host's error, alone, and adds no words to it.
    #[test]
    fn still_running_mark_crosses_the_stabby_seam() {
        let err = run_retry_driver(retry_driver_host_marking(mark_still_running));
        assert_eq!(
            hplugin::error::still_running(&err),
            Some(&hplugin::error::StillRunning::new(
                "group not confirmed empty"
            )),
            "{err:#}"
        );
        assert!(hplugin::error::retryable(&err).is_none(), "{err:#}");
        mark_is_no_frame(&err);
    }

    fn mark_is_no_frame(err: &anyhow::Error) {
        let frames = hplugin::diagnostic::cause_frames(err);
        assert!(
            frames.iter().all(|f| !f.is_empty()),
            "the mark is no frame: {frames:?}"
        );
        assert!(
            frames.iter().any(|f| f.contains("registry answered 503")),
            "{frames:?}"
        );
    }

    /// The error a [`RetryDriver`]'s run fails with, as the host sees it.
    fn run_retry_driver(
        host: hplugin_stabby::load_stable::StableRemoteManagedDriver,
    ) -> anyhow::Error {
        let ct = StdCancellationToken::new();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "r".to_string();
        let req = hdriver_support::driver_managed::ManagedRunRequest {
            request: RunRequest::new(&id, &target, "/sb"),
            sandbox_dir: "/sb".into(),
            sandbox_ws_dir: "/sb/ws".into(),
            sandbox_pkg_dir: "/sb/ws/p".into(),
            inputs: vec![],
        };
        match futures::executor::block_on(host.run(req, &ct)) {
            Err(e) => e,
            Ok(_) => panic!("run fails"),
        }
    }

    /// D2: a driver's `apply_transitive` that fails crosses with its
    /// diagnostic.
    #[test]
    fn an_apply_transitive_error_diagnostic_crosses_the_seam() {
        let host = diag_driver_host();
        let ct = StdCancellationToken::new();
        let req = hplugin::driver::ApplyTransitiveRequest {
            request_id: "r".into(),
            target_def: convert::target_def_from_pb(wire_target()).expect("def"),
            sandbox: Default::default(),
        };
        match futures::executor::block_on(host.apply_transitive(req, &ct)) {
            Err(e) => assert_diag_crossed(&e, "apply_transitive", DIAG_PLUGIN),
            Ok(_) => panic!("apply_transitive fails"),
        }
    }

    /// The cycle every [`CycleProvider`], [`CycleDriver`] and [`CycleFn`]
    /// call fails with, `//a:x → //b:x → //a:x`.
    fn cycle_path() -> Vec<hmodel::htaddr::Addr> {
        ["a", "b", "a"]
            .map(|p| hmodel::htaddr::Addr::new(PkgBuf::from(p), "x".into(), Default::default()))
            .to_vec()
    }

    /// A [`CycleError`](hplugin::error::CycleError) of [`cycle_path`] under
    /// a context, as a plugin's call that hit one chains it.
    fn cycle_err(method: &str) -> anyhow::Error {
        anyhow::Error::new(hplugin::error::CycleError { path: cycle_path() })
            .context(format!("in {method}"))
    }

    /// `err`, as the other side decoded it, is a typed cycle of `path` (read
    /// from the wire `Error.path`, never from text), under its sender's
    /// context, saying "cyclic dependency detected" once.
    fn assert_cycle_crossed(err: &anyhow::Error, method: &str, path: &[hmodel::htaddr::Addr]) {
        let cycle = hcore::hmemoizer::downcast_chain_ref::<hplugin::error::CycleError>(err)
            .unwrap_or_else(|| panic!("{method}: no typed cycle: {err:#}"));
        assert_eq!(cycle.path, path, "{method}: {err:#}");
        let text = hcore::hmemoizer::chain_message(err);
        assert!(text.contains(&format!("in {method}")), "{method}: {text}");
        assert_eq!(
            text.matches("cyclic dependency detected").count(),
            1,
            "{method}: {text}"
        );
    }

    /// A provider whose every call fails with [`cycle_err`].
    struct CycleProvider;
    impl Provider for CycleProvider {
        fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "cycle".into(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            Box::pin(async { Err(cycle_err("list")) })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async {
                let items: Vec<Result<ListPackageResponse>> = vec![Err(cycle_err("list_packages"))];
                Ok(Box::new(items.into_iter()) as Box<_>)
            })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::Other(cycle_err("get"))) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Box::pin(async { Err(cycle_err("probe")) })
        }
    }

    fn cycle_provider_host() -> hplugin_stabby::load_stable::StableRemoteProvider {
        let dynp = make_dyn_provider(Arc::new(CycleProvider) as Arc<dyn Provider>);
        hplugin_stabby::load_stable::StableRemoteProvider::new(dynp, "cycle").expect("load")
    }

    /// U44: a provider's `list` that cycles crosses typed with its path (the
    /// host's `StreamEnd` decode).
    #[test]
    fn a_list_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_provider_host();
        let ct = StdCancellationToken::new();
        let listed = futures::executor::block_on(host.list(
            ListRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ));
        let err = match listed {
            Err(e) => e,
            Ok(mut iter) => match iter.next() {
                Some(Err(e)) => e,
                Some(Ok(_)) => panic!("list yields no item"),
                None => panic!("list ends with its error"),
            },
        };
        assert_cycle_crossed(&err, "list", &cycle_path());
    }

    /// U44: a `list_packages` item that cycles crosses typed with its path.
    #[test]
    fn a_list_packages_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_provider_host();
        let ct = StdCancellationToken::new();
        let mut iter = futures::executor::block_on(host.list_packages(
            ListPackagesRequest {
                prefix: PkgBuf::from(""),
            },
            &ct,
        ))
        .expect("the stream opens");
        let err = match iter.next() {
            Some(Err(e)) => e,
            _ => panic!("the first item is the error"),
        };
        assert_cycle_crossed(&err, "list_packages", &cycle_path());
    }

    /// U44: a `get` that cycles crosses as `GetError` `KIND_CYCLE` with its
    /// path (`GetError.path`, since 0.22.0) and the plugin's context, not as
    /// a cycle known only to pass through the address the host asked for.
    #[test]
    fn a_get_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_provider_host();
        let ct = StdCancellationToken::new();
        let got = futures::executor::block_on(host.get(
            GetRequest {
                request_id: String::new(),
                addr: hmodel::htaddr::Addr::new(PkgBuf::from("p"), "t".into(), Default::default()),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &ct,
        ));
        let err = match got {
            Err(GetError::Other(e)) => e,
            Err(GetError::NotFound) => panic!("get cycles, not NotFound"),
            Ok(_) => panic!("get fails"),
        };
        assert_cycle_crossed(&err, "get", &cycle_path());
    }

    /// U44: a `probe` that cycles crosses typed with its path.
    #[test]
    fn a_probe_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_provider_host();
        let ct = StdCancellationToken::new();
        let probed = futures::executor::block_on(host.probe(
            ProbeRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
            },
            &ct,
        ));
        match probed {
            Err(e) => assert_cycle_crossed(&e, "probe", &cycle_path()),
            Ok(_) => panic!("probe fails"),
        }
    }

    /// A managed driver whose `parse` and `apply_transitive` fail with
    /// [`cycle_err`].
    struct CycleDriver;
    #[async_trait::async_trait]
    impl ManagedDriver for CycleDriver {
        fn config(
            &self,
            _r: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "cycledrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _r: hplugin::driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            Err(cycle_err("parse"))
        }
        async fn apply_transitive(
            &self,
            _r: hplugin::driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            Err(cycle_err("apply_transitive"))
        }
        async fn run<'a, 'io>(
            &self,
            _r: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            anyhow::bail!("unused")
        }
    }

    fn cycle_driver_host() -> hplugin_stabby::load_stable::StableRemoteManagedDriver {
        let dynd = make_dyn_managed_driver(Arc::new(CycleDriver) as Arc<dyn ManagedDriver>);
        hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "cycledrv").expect("load")
    }

    /// U44: a driver's `parse` that cycles crosses typed with its path.
    #[test]
    fn a_parse_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_driver_host();
        let ct = StdCancellationToken::new();
        match futures::executor::block_on(host.parse(parse_request(), &ct)) {
            Err(e) => assert_cycle_crossed(&e, "parse", &cycle_path()),
            Ok(_) => panic!("parse fails"),
        }
    }

    /// U44: a driver's `apply_transitive` that cycles crosses typed with its
    /// path.
    #[test]
    fn an_apply_transitive_cycle_crosses_the_seam_with_its_path() {
        let host = cycle_driver_host();
        let ct = StdCancellationToken::new();
        let req = hplugin::driver::ApplyTransitiveRequest {
            request_id: "r".into(),
            target_def: convert::target_def_from_pb(wire_target()).expect("def"),
            sandbox: Default::default(),
        };
        match futures::executor::block_on(host.apply_transitive(req, &ct)) {
            Err(e) => assert_cycle_crossed(&e, "apply_transitive", &cycle_path()),
            Ok(_) => panic!("apply_transitive fails"),
        }
    }

    /// Fails with [`cycle_err`] when its one argument is `cycle`, else with
    /// a host diagnostic carrying every field ([`host_diag_err`]).
    struct FailFn;
    #[async_trait::async_trait]
    impl PluginFn for FailFn {
        async fn call(&self, _ctx: &FnCallContext<'_>, args: FnArgs) -> Result<FnOutcome> {
            match args.positional.first() {
                Some(Value::String(s)) if s == "cycle" => Err(cycle_err("call_function")),
                Some(Value::String(s)) if s == "restating" => Err(host_restating_err()),
                _ => Err(host_diag_err()),
            }
        }
    }

    fn fail_def() -> PluginFnDef {
        PluginFnDef {
            name: "fail".into(),
            signature: FnSignature {
                positional: vec![Param::required("how", ParamType::String)],
                named: vec![],
                variadic: None,
                returns: ParamType::String,
            },
            doc: String::new(),
            func: Arc::new(FailFn),
        }
    }

    /// The host's error for a function a plugin calls back into: a
    /// diagnostic with a location, snippet and hint, under a context.
    fn host_diag_err() -> anyhow::Error {
        use hplugin::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc, Stage};
        let d = Diagnostic::new(Stage::Eval, "no file matches `*.c`")
            .with_location(SourceLoc::checked("p/BUILD".into(), 7, 3).expect("relative"))
            .with_snippet("  7 | glob(\"*.c\")")
            .with_hint(Hint::new(HintKind::ValidValues, "*.h"));
        anyhow::Error::new(d).context("globbing")
    }

    /// The host's error as a diagnostic that restates its source: what is
    /// under it is said in its message already.
    fn host_restating_err() -> anyhow::Error {
        use hplugin::diagnostic::{Diagnostic, Stage};
        let mut d = Diagnostic::new(Stage::Eval, "bad pattern `[`: unclosed class");
        d.restates_source = true;
        anyhow::anyhow!("unclosed class")
            .context(d)
            .context("globbing")
    }

    /// U44: a plugin function that cycles crosses typed with its path
    /// (`call_function`'s `Error`).
    #[test]
    fn a_function_cycle_crosses_the_seam_with_its_path() {
        let defs = through_the_seam("mock", vec![fail_def()]);
        let err =
            call(&defs[0], "p", vec![Value::String("cycle".into())]).expect_err("the call fails");
        assert_cycle_crossed(&err, "call_function", &cycle_path());
    }

    /// `call_registered` the other way: a host function a plugin calls fails,
    /// and the plugin gets the host's diagnostic back typed (location,
    /// snippet, hints, with heph blamed in a hint of its own), with the
    /// host's chain under it as its causes, or the host's cycle with its
    /// path.
    #[test]
    fn a_host_functions_diagnostic_and_cycle_reach_the_plugin() {
        use hplugin::diagnostic::{Hint, HintKind, SourceLoc, Stage, find_diagnostic};
        let mut reg = FunctionRegistry::default();
        reg.insert("host", vec![fail_def()]).expect("insert");
        let reg = Arc::new(reg);
        let guest = guest_functions(hplugin_stabby::host::HostFunctionRegistry::wrap_inline(
            FunctionSlot::sealed(&reg),
        ));
        let root = std::path::PathBuf::from("/ws");
        let ctx = FnCallContext {
            pkg: "p",
            root: Path::new(&root),
        };
        let call_with = |how: &str| {
            futures::executor::block_on(guest.call(
                "host",
                "fail",
                &ctx,
                FnArgs {
                    positional: vec![Value::String(how.into())],
                    named: Default::default(),
                },
            ))
            .expect_err("the host function fails")
        };

        let err = call_with("diag");
        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("no diagnostic: {err:#}"));
        assert_eq!(d.stage, Stage::Eval);
        // The guest's diagnostic names the callback alone; the host's chain
        // is under it, frame for frame, as its causes, the host diagnostic's
        // place in it its message alone (its location is on the guest's).
        assert_eq!(d.message, "host callback `host.fail` failed");
        let chain = convert::chain_frames(&err, Some(convert::Typed::Diagnostic));
        assert_eq!(
            chain,
            convert::ChainFrames {
                frames: vec![],
                causes: vec![
                    "host function `host.fail` called from a plugin".into(),
                    "globbing".into(),
                    "no file matches `*.c`".into(),
                ],
            }
        );
        assert_eq!(
            d.location,
            Some(SourceLoc::checked("p/BUILD".into(), 7, 3).expect("relative"))
        );
        assert_eq!(d.snippet.as_deref(), Some("  7 | glob(\"*.c\")"));
        assert_eq!(
            d.hints,
            vec![
                Hint::new(HintKind::ValidValues, "*.h"),
                Hint::new(HintKind::Other, crate::guest::CALLBACK_HINT),
            ]
        );

        // A host diagnostic that restates its source: its message moves into
        // the causes, so the guest's diagnostic restates nothing and shows
        // it; the frames under it, which it said already, are not causes.
        let err = call_with("restating");
        let d = find_diagnostic(&err).unwrap_or_else(|| panic!("no diagnostic: {err:#}"));
        assert_eq!(d.message, "host callback `host.fail` failed");
        assert!(!d.restates_source);
        assert_eq!(
            hplugin::diagnostic::diagnostic_causes(&err),
            vec![
                "host function `host.fail` called from a plugin".to_string(),
                "globbing".into(),
                "bad pattern `[`: unclosed class".into(),
            ]
        );

        let err = call_with("cycle");
        assert_cycle_crossed(&err, "call_function", &cycle_path());
    }

    fn gen_endpoint() -> hplugin::provider::EndpointDecl {
        hplugin::provider::EndpointDecl {
            name: "debug".into(),
            protocol: "gdb-remote".into(),
            port: 41234,
            program: Some("//gen:bin".into()),
        }
    }

    struct EchoFn;
    #[async_trait::async_trait]
    impl PluginFn for EchoFn {
        async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> Result<FnOutcome> {
            let msg = match args.positional.first() {
                Some(Value::String(s)) => s.clone(),
                _ => anyhow::bail!("echo: `msg` must be a string"),
            };
            // A declaring call: every field of a declaration must survive the
            // seam, and against a caller that cannot carry them it must fail.
            if msg == "declare" {
                let mut out = FnOutcome::from(Value::String("//mypkg:t".into()));
                out.declare_target(DeclaredTarget {
                    name: "t".into(),
                    driver: "exec".into(),
                    labels: vec!["gen".into()],
                    transitive: Value::Map(
                        [(
                            "deps".to_string(),
                            Value::Map(
                                [(
                                    "g".to_string(),
                                    Value::List(vec![Value::String(":sib".into())]),
                                )]
                                .into(),
                            ),
                        )]
                        .into(),
                    ),
                    approval: hplugin::provider::Approval {
                        required: true,
                        notice: vec!["sec".into()],
                    },
                    retry: Some(hplugin::provider::RetrySpec::retries(7)),
                    config: [("run".to_string(), Value::String("gen".into()))].into(),
                    doc: Some("Generate\n\nThe codegen step.".into()),
                    params: vec![("port".into(), Some("41234".into()))],
                    attach: vec![hplugin::provider::AttachDecl::file("gen.go")],
                    endpoints: vec![gen_endpoint()],
                })
                .declare_state(DeclaredState {
                    provider: "codegen".into(),
                    args: [("toolchain".to_string(), Value::String("v1".into()))].into(),
                });
                return Ok(out);
            }
            let times = match args.named.get("times") {
                Some(Value::Int(n)) => *n,
                _ => 1,
            };
            Ok(Value::String(format!(
                "{}:{}",
                ctx.pkg,
                msg.repeat(usize::try_from(times).unwrap_or(0))
            ))
            .into())
        }
    }

    impl Provider for FnProvider {
        fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "mock".into(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
        fn state_schema(&self) -> Option<hplugin::provider::StateSchema> {
            use hplugin::provider::{StateField, StateSchema};
            Some(StateSchema {
                fields: vec![StateField {
                    name: "verbose".into(),
                    ty: ParamType::Bool,
                    doc: "Enable verbose output for this package.".into(),
                    required: false,
                }],
            })
        }
        fn address_args(&self) -> Vec<String> {
            vec!["v".into(), "f".into()]
        }
    }

    /// A provider's address args reach the host as it declared them, and a
    /// provider that declares none answers none.
    #[test]
    fn address_args_cross_the_seam() {
        use hplugin_stabby::load_stable::StableRemoteProvider;
        let host = StableRemoteProvider::new(
            make_dyn_plugin_provider("args", Arc::new(FnProvider)),
            "args",
        )
        .expect("load");
        assert_eq!(host.address_args(), ["v", "f"]);
        let none = StableRemoteProvider::new(
            make_dyn_plugin_provider("none", Arc::new(CycleProvider)),
            "none",
        )
        .expect("load");
        assert!(none.address_args().is_empty());
    }

    // The additive-compat contract: a dispatch method id this plugin does not
    // know (a newer host calling a method this build predates) returns
    // Error{Unimplemented} rather than crashing. This is what lets the host add
    // RPC methods without an ABI break — the frozen vtable still loads, and the
    // old guest answers unknown ids gracefully.
    #[test]
    fn unknown_dispatch_method_is_unimplemented() {
        use hplugin_stabby::abi::StableProviderDyn;

        let dynp = make_dyn_provider(Arc::new(FnProvider) as Arc<dyn Provider>);
        // 9999 is not a ProviderMethod value (none assigned).
        let bytes = futures::executor::block_on(dynp.invoke(9999, SVec::new()));
        match pb::Frame::decode_from_slice(&bytes[..])
            .expect("frame")
            .body
        {
            Some(Body::Error(e)) => assert_eq!(
                e.kind,
                Some(pb::error::Kind::Unimplemented.into()),
                "unknown method must report Unimplemented"
            ),
            other => panic!("expected Unimplemented error, got {other:?}"),
        }
    }

    // Cancellation propagates host -> plugin: a `probe` that blocks until its token
    // trips returns only once the host's request token is cancelled. The host wires
    // `ct` -> StableCancel::cancel(request_id) -> the guest token the provider holds.
    // (If the wiring were missing the provider would block forever and this hangs.)
    #[test]
    fn cancellation_propagates_to_plugin() {
        use hcore::hasync::StdCancellationToken;
        use hplugin_stabby::load_stable::StableRemoteProvider;

        struct BlockingProbe;
        impl Provider for BlockingProbe {
            fn config(&self, _r: ConfigRequest) -> Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: "blocker".into(),
                })
            }
            fn list<'a>(
                &'a self,
                _r: ListRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<
                'a,
                Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
            fn list_packages<'a>(
                &'a self,
                _r: ListPackagesRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<
                'a,
                Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
            fn get<'a>(
                &'a self,
                _r: GetRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>>
            {
                Box::pin(async { Err(GetError::NotFound) })
            }
            // Blocks until the (guest) token trips, then returns — proving the host
            // cancel reached the token this provider was handed.
            fn probe<'a>(
                &'a self,
                _r: ProbeRequest,
                ct: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
                Box::pin(async move {
                    ct.cancelled().await;
                    Ok(ProbeResponse { states: vec![] })
                })
            }
        }

        let host = StableRemoteProvider::new(make_dyn_provider(Arc::new(BlockingProbe)), "blocker")
            .expect("load");
        let ct = StdCancellationToken::new();
        let preq = ProbeRequest {
            request_id: "rq-1".into(),
            package: PkgBuf::from("p"),
        };
        // Drive the probe and the cancel concurrently; completing at all proves the
        // cancel unblocked the provider.
        let out = futures::executor::block_on(async {
            let probe = host.probe(preq, &ct);
            let cancel = async { ct.cancel() };
            let (r, ()) = futures::future::join(probe, cancel).await;
            r
        });
        out.expect("probe returns after cancellation");
    }

    // A provider whose `list` yields a scripted sequence of items (Ok) and an
    // optional terminal error — used to prove server-streaming delivers every item
    // and surfaces a mid-stream error across the seam.
    struct ListProvider {
        items: Vec<std::result::Result<&'static str, &'static str>>,
    }
    impl Provider for ListProvider {
        fn config(&self, _req: ConfigRequest) -> Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "lister".into(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            let items: Vec<Result<ListResponse>> = self
                .items
                .iter()
                .map(|it| match it {
                    Ok(name) => Ok(ListResponse::addr_only(hmodel::htaddr::Addr::new(
                        PkgBuf::from("p"),
                        (*name).to_string(),
                        Default::default(),
                    ))),
                    Err(msg) => Err(anyhow::anyhow!("{msg}")),
                })
                .collect();
            Box::pin(async move { Ok(Box::new(items.into_iter()) as Box<_>) })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
        }
        fn get<'a>(
            &'a self,
            _req: GetRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Box::pin(async { Err(GetError::NotFound) })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    fn list_all(
        items: Vec<std::result::Result<&'static str, &'static str>>,
    ) -> Vec<Result<String>> {
        use hcore::hasync::StdCancellationToken;
        use hplugin_stabby::load_stable::StableRemoteProvider;

        let dynp = make_dyn_provider(Arc::new(ListProvider { items }) as Arc<dyn Provider>);
        let host = StableRemoteProvider::new(dynp, "lister").expect("load");
        let tok = StdCancellationToken::new();
        let iter = futures::executor::block_on(host.list(
            ListRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
                states: vec![],
                executor: Arc::new(hplugin::provider::NoopExecutor),
            },
            &tok,
        ))
        .expect("list ok");
        iter.map(|r| r.map(|lr| lr.addr.to_string())).collect()
    }

    // Server-streaming list delivers every item across the seam, in order.
    #[test]
    fn list_streams_all_items() {
        let got = list_all(vec![Ok("x"), Ok("y"), Ok("z")]);
        let names: Vec<String> = got.into_iter().map(|r| r.expect("item")).collect();
        assert_eq!(names.len(), 3, "all three items must arrive");
        assert!(names[0].ends_with("x"));
        assert!(names[2].ends_with("z"));
    }

    // A mid-stream provider error surfaces as a failed item, and the stream ends.
    #[test]
    fn list_stream_propagates_midstream_error() {
        let got = list_all(vec![Ok("x"), Err("boom")]);
        assert_eq!(got.len(), 2, "the ok item then the error");
        got[0].as_ref().expect("first item is ok");
        let err = got[1].as_ref().expect_err("second item is the error");
        assert!(err.to_string().contains("boom"));
    }

    // A driver error crossing the proto seam must carry its FULL anyhow cause
    // chain, not just the top context. Serializing with `e.to_string()` dropped
    // the deepest cause (e.g. a driver wrapping `compute embedcfg` over a real
    // `//go:embed matched no files` bail surfaced as a useless one-liner). The
    // message must be the `{:#}` chain so the host re-renders the root cause.
    #[test]
    fn run_error_message_carries_full_cause_chain() {
        use hcore::hasync::Cancellable;
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};

        struct FailDriver;
        #[async_trait::async_trait]
        impl ManagedDriver for FailDriver {
            fn config(
                &self,
                _r: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "fail".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _r: hplugin::driver::ParseRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _r: hplugin::driver::ApplyTransitiveRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _r: ManagedRunRequest<'a, 'io>,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                Err(anyhow::anyhow!("//go:embed matched no files").context("compute embedcfg"))
            }
        }

        // A valid request so run_once gets past decoding and actually invokes
        // the driver. The output channel goes nowhere here: this test is about
        // the terminal error frame, not about live output.
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel::<SVec<u8>>(1);
        let frame = futures::executor::block_on(run_once_wire(
            Arc::new(FailDriver) as Arc<dyn ManagedDriver>,
            "r".into(),
            wire_run(wire_target()),
            &out_tx,
            &StdCancellationToken::new(),
        ));
        match frame.msg {
            Some(pb::run_out_frame::Msg::Failure(f)) => {
                // Each frame crosses as itself, the deepest cause included.
                assert_eq!(
                    failure_frames(&f),
                    ["compute embedcfg", "//go:embed matched no files"]
                );
                let msg = failure_text(*f);
                assert_eq!(msg, "compute embedcfg: //go:embed matched no files");
            }
            other => panic!("expected error frame, got {other:?}"),
        }
    }

    // `run` over invoke_bidi: the request stream (RunInFrame) is consumed and the
    // response stream yields exactly one terminal RunOutFrame. Proves the bidi
    // plumbing — request pulled, run spawned, result delivered over the channel.
    #[test]
    fn run_bidi_yields_one_terminal_frame() {
        use hcore::hasync::Cancellable;
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin_stabby::abi::{StableItemStreamDyn, StableManagedDriverDyn};

        struct NoopDriver;
        #[async_trait::async_trait]
        impl ManagedDriver for NoopDriver {
            fn config(
                &self,
                _r: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "noop".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _r: hplugin::driver::ParseRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _r: hplugin::driver::ApplyTransitiveRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _r: ManagedRunRequest<'a, 'io>,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                Ok(ManagedRunResponse::default())
            }
        }

        let dynd = make_dyn_managed_driver(Arc::new(NoopDriver) as Arc<dyn ManagedDriver>);
        let start = start_frame(wire_run(wire_target()));
        let req_stream = item_stream(std::iter::once(start));

        let resp =
            futures::executor::block_on(dynd.invoke_bidi(pb::DriverMethod::Run as u32, req_stream));
        // `next` blocks on the run task; drain on a thread.
        let frames = std::thread::spawn(move || {
            let mut out: Vec<Vec<u8>> = Vec::new();
            loop {
                let b = resp.next();
                if b.is_empty() {
                    break;
                }
                out.push(b.to_vec());
            }
            out
        })
        .join()
        .expect("drain thread");

        assert_eq!(frames.len(), 1, "exactly one terminal RunOutFrame then end");
        let frame = pb::RunOutFrame::decode_from_slice(&frames[0][..]).expect("decode RunOutFrame");
        // A terminal frame (Response or Failure) — proves the request was consumed and
        // the run task's output crossed the response stream; the plumbing is the point.
        assert!(
            matches!(
                frame.msg,
                Some(pb::run_out_frame::Msg::Response(_))
                    | Some(pb::run_out_frame::Msg::Failure(_))
            ),
            "expected a terminal RunOutFrame, got {:?}",
            frame.msg
        );
    }

    // Regression: a driver error's FULL anyhow cause chain must cross the seam,
    // not just the outermost context. The host reconstructs a single-message
    // error from the transmitted string, so serializing with a bare
    // `to_string()` would drop every underlying cause — e.g. surfacing
    // `compute embedcfg` with no `//go:embed pattern(s) matched no files: …` to
    // explain it. We serialize with `{:#}` so the explanation rides along.
    #[test]
    fn run_error_carries_full_cause_chain() {
        use anyhow::Context as _;
        use hcore::hasync::Cancellable;
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin_stabby::abi::{StableItemStreamDyn, StableManagedDriverDyn};

        struct ChainErrDriver;
        #[async_trait::async_trait]
        impl ManagedDriver for ChainErrDriver {
            fn config(
                &self,
                _r: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "chainerr".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _r: hplugin::driver::ParseRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _r: hplugin::driver::ApplyTransitiveRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _r: ManagedRunRequest<'a, 'io>,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                Err(anyhow::anyhow!(
                    "//go:embed pattern(s) matched no files: ui_dist/*"
                ))
                .context("compute embedcfg")
            }
        }

        let dynd = make_dyn_managed_driver(Arc::new(ChainErrDriver) as Arc<dyn ManagedDriver>);
        // A valid request so decoding succeeds and `driver.run` is reached.
        let start = start_frame(wire_run(wire_target()));
        let req_stream = item_stream(std::iter::once(start));

        let resp =
            futures::executor::block_on(dynd.invoke_bidi(pb::DriverMethod::Run as u32, req_stream));
        let frames = std::thread::spawn(move || {
            let mut out: Vec<Vec<u8>> = Vec::new();
            loop {
                let b = resp.next();
                if b.is_empty() {
                    break;
                }
                out.push(b.to_vec());
            }
            out
        })
        .join()
        .expect("drain thread");

        let frame = pb::RunOutFrame::decode_from_slice(&frames[0][..]).expect("decode RunOutFrame");
        let msg = match frame.msg {
            Some(pb::run_out_frame::Msg::Failure(f)) => {
                assert_eq!(
                    failure_frames(&f),
                    [
                        "compute embedcfg",
                        "//go:embed pattern(s) matched no files: ui_dist/*"
                    ]
                );
                failure_text(*f)
            }
            other => panic!("expected a Failure frame, got {other:?}"),
        };
        // Both the outermost context AND the underlying cause must be present.
        assert!(
            msg.contains("compute embedcfg"),
            "outermost context missing: {msg}"
        );
        assert!(
            msg.contains("//go:embed pattern(s) matched no files: ui_dist/*"),
            "underlying cause dropped — only the top frame crossed: {msg}"
        );
    }

    // A hook receives every client-streamed event in order across the seam, then
    // `on_close` fires when the host ends the stream. Exercises the full
    // host→guest client-stream path: StableRemoteHook (host) → make_dyn_hook
    // (guest) → author Hook.
    #[test]
    fn hook_client_stream_roundtrip() {
        use hcore::events::{BuildEvent, BuildEventKind};
        use hplugin::hook::Hook;
        use hplugin_stabby::load_stable::StableRemoteHook;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicBool, Ordering};

        #[derive(Default)]
        struct Recorder {
            seen: Mutex<Vec<u64>>,
            closed: AtomicBool,
        }
        impl Hook for Recorder {
            fn name(&self) -> String {
                "rec".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(ev.at_unix_ms);
            }
            fn on_close(&self) {
                self.closed.store(true, Ordering::Release);
            }
        }

        let rec = Arc::new(Recorder::default());
        let remote = StableRemoteHook::new(make_dyn_hook(Arc::clone(&rec) as Arc<dyn Hook>), "rec");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let mk = |at| BuildEvent {
                at_unix_ms: at,
                kind: BuildEventKind::ResultStart {
                    addr: "//a:b".into(),
                },
            };
            remote.on_event(&mk(1));
            remote.on_event(&mk(2));
            remote.on_event(&mk(3));
            // Closes the stream and awaits the plugin's ack (its full drain).
            remote.drain().await;
        });

        let seen = rec.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        assert_eq!(
            seen,
            vec![1, 2, 3],
            "all events arrive in order across the seam"
        );
        assert!(
            rec.closed.load(Ordering::Acquire),
            "on_close fires when the host ends the stream"
        );
    }

    // The event stream is one-shot. `StableRemoteHook` is registered on the
    // *engine* but `on_close` fires per *request*, so in a long-lived host every
    // event after the first request ends reaches a closed stream. Those events
    // must be dropped — never resurrect the stream, never reach the plugin — and
    // must not pay for a frame encode on the way out.
    #[test]
    fn hook_events_after_close_are_dropped_and_never_reopen_the_stream() {
        use hcore::events::{BuildEvent, BuildEventKind};
        use hplugin::hook::Hook;
        use hplugin_stabby::load_stable::StableRemoteHook;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Recorder {
            seen: Mutex<Vec<u64>>,
            closes: AtomicUsize,
        }
        impl Hook for Recorder {
            fn name(&self) -> String {
                "rec".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(ev.at_unix_ms);
            }
            fn on_close(&self) {
                self.closes.fetch_add(1, Ordering::Release);
            }
        }

        let rec = Arc::new(Recorder::default());
        let remote = StableRemoteHook::new(make_dyn_hook(Arc::clone(&rec) as Arc<dyn Hook>), "rec");

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            let mk = |at| BuildEvent {
                at_unix_ms: at,
                kind: BuildEventKind::ResultStart {
                    addr: "//a:b".into(),
                },
            };
            remote.on_event(&mk(1));
            remote.drain().await;
            // Second request's worth of events, arriving after the close.
            remote.on_event(&mk(2));
            remote.on_event(&mk(3));
            // A second drain must be a no-op, not a second stream.
            remote.drain().await;
        });

        assert_eq!(
            rec.seen.lock().unwrap_or_else(|e| e.into_inner()).clone(),
            vec![1],
            "events emitted after the stream closed must not reach the plugin"
        );
        assert_eq!(
            rec.closes.load(Ordering::Acquire),
            1,
            "the stream is one-shot: no second stream is opened, so on_close fires once"
        );
    }

    // Concurrent emitters all deliver. Guards the encode-outside-the-lock change
    // in `StableRemoteHook::on_event`: the state mutex guards only the lazily
    // opened stream handle, so exactly one stream must still be opened and every
    // frame must arrive, regardless of how many threads race the first event.
    #[test]
    fn hook_concurrent_emitters_open_one_stream_and_lose_nothing() {
        use hcore::events::{BuildEvent, BuildEventKind};
        use hplugin::hook::Hook;
        use hplugin_stabby::load_stable::StableRemoteHook;
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Default)]
        struct Recorder {
            seen: Mutex<Vec<u64>>,
            closes: AtomicUsize,
        }
        impl Hook for Recorder {
            fn name(&self) -> String {
                "rec".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                self.seen
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(ev.at_unix_ms);
            }
            fn on_close(&self) {
                self.closes.fetch_add(1, Ordering::Release);
            }
        }

        const EMITTERS: u64 = 8;
        const PER_EMITTER: u64 = 32;

        let rec = Arc::new(Recorder::default());
        let remote = Arc::new(StableRemoteHook::new(
            make_dyn_hook(Arc::clone(&rec) as Arc<dyn Hook>),
            "rec",
        ));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .expect("rt");
        rt.block_on(async {
            // `on_event` lazily `tokio::spawn`s the stream driver, so every
            // emitter needs runtime context — the engine always emits from one.
            let handle = tokio::runtime::Handle::current();
            std::thread::scope(|scope| {
                for t in 0..EMITTERS {
                    let remote = Arc::clone(&remote);
                    let handle = handle.clone();
                    scope.spawn(move || {
                        let _guard = handle.enter();
                        for i in 0..PER_EMITTER {
                            remote.on_event(&BuildEvent {
                                at_unix_ms: t * PER_EMITTER + i,
                                kind: BuildEventKind::ResultStart {
                                    addr: "//a:b".into(),
                                },
                            });
                        }
                    });
                }
            });
            remote.drain().await;
        });

        let mut seen = rec.seen.lock().unwrap_or_else(|e| e.into_inner()).clone();
        seen.sort_unstable();
        assert_eq!(
            seen,
            (0..EMITTERS * PER_EMITTER).collect::<Vec<_>>(),
            "every concurrently emitted event must cross the seam exactly once"
        );
        assert_eq!(
            rec.closes.load(Ordering::Acquire),
            1,
            "racing emitters must open exactly one stream"
        );
    }

    // Plugin functions survive the guest→host stable-ABI round trip as
    // `NamedFunction` metadata decoded once at load: the host sees the same
    // name/signature/doc, and invoking the proxied handler carries both the
    // arguments and the FnCallContext through the plugin's one handle (D4).
    #[test]
    fn plugin_functions_roundtrip() {
        use hplugin_stabby::load_stable::StableRemoteProvider;

        let dynp = make_dyn_provider(Arc::new(FnProvider) as Arc<dyn Provider>);
        let host = StableRemoteProvider::new(dynp, "mock").expect("load");

        // Metadata crosses: exactly one function, rendered as declared.
        let defs = through_the_seam("mock", vec![echo_def()]);
        assert_eq!(defs.len(), 1);
        let def = &defs[0];
        assert_eq!(def.name, "echo");
        assert_eq!(
            def.signature.render("echo"),
            "echo(msg: string, times?: int) -> string"
        );
        assert!(def.doc.contains("Echo `msg`"));

        let root = std::path::PathBuf::from("/ws");
        let ctx = FnCallContext {
            pkg: "mypkg",
            root: Path::new(&root),
        };
        // Default `times` (omitted) → 1; the handler reads ctx.pkg.
        let out = futures::executor::block_on(def.func.call(
            &ctx,
            FnArgs {
                positional: vec![Value::String("hi".into())],
                named: Default::default(),
            },
        ))
        .expect("call echo");
        assert_eq!(out.value(), &Value::String("mypkg:hi".into()));

        // Named arg crosses and is honored.
        let mut named = std::collections::HashMap::new();
        named.insert("times".to_string(), Value::Int(3));
        let out = futures::executor::block_on(def.func.call(
            &ctx,
            FnArgs {
                positional: vec![Value::String("ab".into())],
                named,
            },
        ))
        .expect("call echo times=3");
        assert_eq!(out.value(), &Value::String("mypkg:ababab".into()));

        // A declaring plugin function: the declaration crosses the seam whole,
        // so the host can merge it into the package being evaluated.
        let out = futures::executor::block_on(def.func.call(
            &ctx,
            FnArgs {
                positional: vec![Value::String("declare".into())],
                named: Default::default(),
            },
        ))
        .expect("call declaring echo");
        assert_eq!(out.value(), &Value::String("//mypkg:t".into()));
        assert_eq!(out.targets().len(), 1);
        let t = &out.targets()[0];
        assert_eq!((t.name.as_str(), t.driver.as_str()), ("t", "exec"));
        assert_eq!(t.labels, ["gen"]);
        assert_eq!(t.config.get("run"), Some(&Value::String("gen".into())));
        assert!(t.approval.required);
        assert_eq!(t.approval.notice, ["sec"]);
        // `retry` crosses typed (0.24.1), for the host to check as a BUILD
        // file's.
        assert_eq!(t.retry, Some(hplugin::provider::RetrySpec::retries(7)));
        // The metadata crosses raw (0.24.0), for the host to check with the
        // BUILD file's own code.
        assert_eq!(t.doc.as_deref(), Some("Generate\n\nThe codegen step."));
        assert_eq!(t.params, [("port".to_owned(), Some("41234".to_owned()))]);
        assert_eq!(t.attach, [hplugin::provider::AttachDecl::file("gen.go")]);
        assert_eq!(t.endpoints, [gen_endpoint()]);
        // `transitive` crosses unparsed — the host parses it as it parses the
        // `target()` argument, so a declaration can't carry a sandbox a BUILD
        // file could not.
        assert_eq!(
            t.transitive,
            Value::Map(
                [(
                    "deps".to_string(),
                    Value::Map(
                        [(
                            "g".to_string(),
                            Value::List(vec![Value::String(":sib".into())]),
                        )]
                        .into(),
                    ),
                )]
                .into(),
            )
        );
        assert_eq!(out.states().len(), 1);
        assert_eq!(out.states()[0].provider, "codegen");
        assert_eq!(
            out.states()[0].args.get("toolchain"),
            Some(&Value::String("v1".into()))
        );

        // The provider's state schema crosses too (Some, with its one field).
        let schema = host.state_schema().expect("state schema crosses as Some");
        assert_eq!(schema.fields.len(), 1);
        assert_eq!(schema.fields[0].name, "verbose");
        assert_eq!(schema.fields[0].ty, ParamType::Bool);
        assert!(schema.fields[0].doc.contains("verbose output"));
        assert!(!schema.fields[0].required);
    }

    // A caller that predates the capability (ABI < 0.15.0) sends no
    // `accepts_declarations`, which reads as false. A declaring function must
    // then fail the call: the old caller would skip the declaration fields, and
    // build a target-less package from a source file that asked for one. The
    // plugin's functions handle is driven directly, since the host-side proxy
    // always advertises support.
    #[test]
    fn declarations_to_a_caller_that_cannot_carry_them_fail() {
        use hplugin_stabby::abi::StablePluginFunctionsDyn;

        let (_, handle) = make_plugin_functions("mock", vec![echo_def()]).expect("export");
        let handle = handle.expect("a plugin with functions has a handle");
        let invoke = |req: pb::CallFunctionRequest| {
            futures::executor::block_on(handle.invoke(
                pb::FunctionMethod::Call as u32,
                "echo".into(),
                SVec::from(req.encode_to_vec().as_slice()),
            ))
        };
        // An older caller: no `accepts_declarations` on the wire at all.
        let call = |arg: &str| pb::CallFunctionRequest {
            name: Some("echo".into()),
            pkg: Some("mypkg".into()),
            root: Some("/ws".into()),
            positional: vec![convert::value_to_pb(&Value::String(arg.into()))],
            ..Default::default()
        };
        let bytes = invoke(call("declare"));
        match pb::Frame::decode_from_slice(&bytes[..])
            .expect("decode frame")
            .body
        {
            Some(Body::Error(e)) => {
                let msg = error_text(*e);
                // Names what was about to be lost, which side is old, and the
                // remedy — the plugin author cannot fix the host's version.
                assert!(msg.contains("declared 1 target"), "{msg}");
                assert!(
                    msg.contains("the calling host does not carry declarations"),
                    "{msg}"
                );
                assert!(msg.contains("upgrade heph"), "{msg}");
            }
            other => panic!("expected an error, got {other:?}"),
        }

        // The same function, same caller, not declaring: unaffected.
        let bytes = invoke(call("hi"));
        match pb::Frame::decode_from_slice(&bytes[..])
            .expect("decode frame")
            .body
        {
            Some(Body::CallFunctionResp(r)) => assert_eq!(
                convert::value_from_pb(r.value.into_option().expect("a value")).expect("decode"),
                Value::String("mypkg:hi".into())
            ),
            other => panic!("expected a value, got {other:?}"),
        }

        // A call that does not say its root is refused, naming the field.
        let mut no_root = call("hi");
        no_root.root = None;
        match pb::Frame::decode_from_slice(&invoke(no_root)[..])
            .expect("decode frame")
            .body
        {
            Some(Body::Error(e)) => {
                let msg = error_text(*e);
                assert!(
                    msg.contains("missing field CallFunctionRequest.root"),
                    "{msg}"
                );
            }
            other => panic!("expected an error, got {other:?}"),
        }

        // An unknown method id on the handle is Unimplemented, not a crash —
        // the same additive contract as the provider's dispatch.
        let bytes = futures::executor::block_on(handle.invoke(9999, "echo".into(), SVec::new()));
        match pb::Frame::decode_from_slice(&bytes[..])
            .expect("frame")
            .body
        {
            Some(Body::Error(e)) => {
                assert_eq!(e.kind, Some(pb::error::Kind::Unimplemented.into()));
            }
            other => panic!("expected Unimplemented, got {other:?}"),
        }
    }

    // D4 / D13: a guest function that touches tokio (here a timer) works when
    // the host calls it from a plain `block_on` — exactly how Starlark
    // evaluation calls `heph.<plugin>.<fn>`, with no plugin reactor current on
    // the calling thread. The handle runs each call through `spawn_seam`, on
    // the plugin's own runtime; without that, the sleep panics ("there is no
    // reactor running") inside the extern shim and the process aborts.
    #[test]
    fn a_plugin_fn_touching_tokio_runs_on_the_seam() {
        struct SleepFn;
        #[async_trait::async_trait]
        impl PluginFn for SleepFn {
            async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> Result<FnOutcome> {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                Ok(Value::String("slept".into()).into())
            }
        }
        let defs = through_the_seam(
            "sleepy",
            vec![PluginFnDef {
                name: "nap".into(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(SleepFn),
            }],
        );
        let out = call(&defs[0], "p", vec![]).expect("a tokio-touching function answers");
        assert_eq!(out.value(), &Value::String("slept".into()));
    }

    // A plugin with functions and no provider at all: its function still
    // round-trips across the seam (the codegen-wrapper-around-`exec` shape).
    #[test]
    fn function_only_plugin_is_callable_from_build() {
        let (named, handle) = make_plugin_functions("gen", vec![echo_def()]).expect("export");
        // What a function-only cdylib's create entry returns: no provider.
        let comps = hplugin_stabby::abi::PluginComponents {
            provider: stabby::option::Option::None(),
            drivers: SVec::new(),
            functions: named,
            function_handle: handle.into(),
            hooks: SVec::new(),
            runners: SVec::new(),
            meta: SVec::new(),
        };
        let provider: Option<hplugin_stabby::abi::DynProvider> = comps.provider.into();
        assert!(provider.is_none());
        let defs = decode_functions(
            "gen",
            comps.functions.into_iter().collect(),
            comps.function_handle.into(),
        )
        .expect("load");
        assert_eq!(defs.len(), 1);
        let out = call(&defs[0], "pkg", vec![Value::String("x".into())]).expect("call");
        assert_eq!(out.value(), &Value::String("pkg:x".into()));
    }

    // I5: two plugin instances created in one process, each handed its own
    // engine's registry, resolve their own `fs` — never the other engine's.
    // A process-global registry export would make the second instance see the
    // first engine's functions.
    #[test]
    fn two_engines_never_share_a_registry() {
        struct ConstFn(&'static str);
        #[async_trait::async_trait]
        impl PluginFn for ConstFn {
            async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> Result<FnOutcome> {
                Ok(Value::String(self.0.into()).into())
            }
        }
        let engine = |answer: &'static str| {
            let mut reg = FunctionRegistry::default();
            reg.insert(
                "fs",
                vec![PluginFnDef {
                    name: "glob".into(),
                    signature: FnSignature {
                        positional: vec![],
                        named: vec![],
                        variadic: None,
                        returns: ParamType::String,
                    },
                    doc: String::new(),
                    func: Arc::new(ConstFn(answer)),
                }],
            )
            .expect("insert");
            Arc::new(reg)
        };
        let (reg_a, reg_b) = (engine("a"), engine("b"));
        let plugin_in = |reg: &Arc<FunctionRegistry>| {
            guest_functions(hplugin_stabby::host::HostFunctionRegistry::wrap_inline(
                FunctionSlot::sealed(reg),
            ))
        };
        let (a, b) = (plugin_in(&reg_a), plugin_in(&reg_b));
        let root = std::path::PathBuf::from("/ws");
        let ctx = FnCallContext {
            pkg: "p",
            root: Path::new(&root),
        };
        let glob = |f: &Arc<dyn FunctionCaller>| {
            futures::executor::block_on(f.call("fs", "glob", &ctx, FnArgs::default()))
                .expect("call fs.glob")
                .into_value_only()
                .expect("value")
        };
        assert_eq!(glob(&a), Value::String("a".into()));
        assert_eq!(glob(&b), Value::String("b".into()));

        // The handle holds its engine's registry weakly: once that engine is
        // gone, the call says so instead of reaching anything else.
        drop(reg_a);
        let err = futures::executor::block_on(a.call("fs", "glob", &ctx, FnArgs::default()))
            .expect_err("engine gone");
        assert!(format!("{err:#}").contains("is gone"), "{err:#}");
    }

    /// Plugin A's `relay` function: calls `greeter.echo("declare")` through
    /// the registry handle its create entry received, and passes the
    /// declarations on with `absorb`.
    struct RelayFn {
        functions: Arc<dyn FunctionCaller>,
    }

    #[async_trait::async_trait]
    impl PluginFn for RelayFn {
        async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> Result<FnOutcome> {
            let mut out = FnOutcome::from(Value::Null());
            let value = out.absorb(self.functions.call("greeter", "echo", ctx, args).await?);
            out.set_value(value);
            Ok(out)
        }
    }

    /// What a function-only cdylib's create entry does with the registry it is
    /// passed: hand it to its own functions, then export them.
    fn create_relay_plugin(
        reg: DynFunctionRegistry,
    ) -> (SVec<NamedFunction>, Option<DynPluginFunctions>) {
        make_plugin_functions(
            "a",
            vec![PluginFnDef {
                name: "relay".into(),
                signature: FnSignature {
                    positional: vec![Param::required("msg", ParamType::String)],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: "Relay to greeter.echo.".into(),
                func: Arc::new(RelayFn {
                    functions: guest_functions(reg),
                }),
            }],
        )
        .expect("export")
    }

    /// The host side of the hop: an engine registry with `greeter.echo`.
    fn greeter_registry() -> Arc<FunctionRegistry> {
        let mut reg = FunctionRegistry::default();
        reg.insert("greeter", vec![echo_def()]).expect("insert");
        Arc::new(reg)
    }

    // The registry passed to `create` reaches a function-only plugin, and its
    // function calls another plugin's function by `(plugin, fn)` back over the
    // seam — args, FnCallContext and declarations included.
    #[test]
    fn function_registry_injection_roundtrip() {
        let reg = greeter_registry();
        let slot = FunctionSlot::sealed(&reg);
        let (named, handle) = create_relay_plugin(
            hplugin_stabby::host::HostFunctionRegistry::wrap_inline(slot),
        );
        let defs = decode_functions("a", named.into_iter().collect(), handle).expect("load");

        let out = call(&defs[0], "callerpkg", vec![Value::String("yo".into())])
            .expect("call relay → greeter.echo");
        assert_eq!(out.value(), &Value::String("callerpkg:yo".into()));
    }

    /// The chain the capability exists for: the host calls plugin A's function,
    /// which calls plugin B's function (through the registry handle, i.e. back
    /// over the seam), and B's declared target reaches the host.
    ///
    /// A's obligation is the one thing no guard can enforce for it — it must
    /// `absorb` the inner outcome instead of reading `.value`, or the
    /// declarations stop at that hop. Here it absorbs, and the target arrives.
    #[test]
    fn declarations_cross_a_plugin_to_plugin_chain() {
        let reg = greeter_registry();
        let (named, handle) = create_relay_plugin(
            hplugin_stabby::host::HostFunctionRegistry::wrap_inline(FunctionSlot::sealed(&reg)),
        );
        let defs = decode_functions("a", named.into_iter().collect(), handle).expect("load");

        let out =
            call(&defs[0], "mypkg", vec![Value::String("declare".into())]).expect("call relay");

        // Two seam crossings later, B's target is here for the host to merge.
        assert_eq!(out.value(), &Value::String("//mypkg:t".into()));
        assert_eq!(out.targets().len(), 1, "B's target survived A relaying it");
        assert_eq!(out.targets()[0].name, "t");
        assert_eq!(out.targets()[0].driver, "exec");
        assert_eq!(out.states().len(), 1, "B's provider_state survived too");
    }

    // A managed driver's config schema survives the round trip (LSP kwargs).
    /// E19 through the real seam (host proxy → stable ABI → SDK guest): an
    /// entrypoint run's options reach a cdylib driver, a signal the host queued
    /// before the run reaches its receiver over the live request stream (R5),
    /// and the driver's structured exit status comes back beside its unchanged
    /// message. A def without an entrypoint is never sent options (N9).
    #[test]
    fn entrypoint_run_crosses_the_seam() {
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin::driver::targetdef::{Entrypoint, Workdir};
        use hplugin::driver::{Foreground, RunOptions, RunStdio, Signal};
        use hplugin::error::{Exit, ProcessFailed, process_exit};
        use hplugin_stabby::load_stable::StableRemoteManagedDriver;

        let log_dir = tempfile::tempdir().expect("tempdir");
        let log_path = log_dir.path().join("log.txt");
        std::fs::write(&log_path, "the tool's output\n").expect("write log");

        struct SignalDriver(std::path::PathBuf);
        #[async_trait::async_trait]
        impl ManagedDriver for SignalDriver {
            fn config(
                &self,
                _req: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "sigdrv".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _req: hplugin::driver::ParseRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _req: hplugin::driver::ApplyTransitiveRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                req: ManagedRunRequest<'a, 'io>,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                let r = req.request;
                anyhow::ensure!(
                    r.stdout.is_none() && r.stderr.is_none(),
                    "inherit has no sinks"
                );
                anyhow::ensure!(
                    r.options.cwd.as_deref() == Some(std::path::Path::new("/caller")),
                    "cwd: {:?}",
                    r.options.cwd
                );
                let log = hplugin::error::log_file_artifact(&self.0).context("utf-8 log path")?;
                // Any failure carries its artifacts, not only a process's exit.
                if r.options.args == Some(vec!["no exit".into()]) {
                    return Err(hplugin::error::with_failure_artifacts(
                        anyhow::anyhow!("setup failed"),
                        vec![log],
                    ));
                }
                anyhow::ensure!(
                    r.options.args == Some(vec!["a b".into()]),
                    "args: {:?}",
                    r.options.args
                );
                let RunStdio::Inherit(mut fg) = r.options.stdio else {
                    anyhow::bail!("stdio: {:?}", r.options.stdio);
                };
                let sig = fg.signals.recv().await.context("the relay closed empty")?;
                Err(hplugin::error::with_failure_artifacts(
                    ProcessFailed::new(
                        format!("signal: {}", sig.as_raw()),
                        Some(Exit::Signal(sig.as_raw())),
                    )
                    .into(),
                    vec![log],
                ))
            }
        }

        let dynd = make_dyn_managed_driver(
            Arc::new(SignalDriver(log_path.clone())) as Arc<dyn ManagedDriver>
        );
        let host = StableRemoteManagedDriver::new(dynd, "sigdrv").expect("load");
        let ct = StdCancellationToken::new();
        let id = "r".to_string();
        let mreq = |request| ManagedRunRequest {
            request,
            sandbox_dir: "/sb".into(),
            sandbox_ws_dir: "/sb/ws".into(),
            sandbox_pkg_dir: "/sb/ws/p".into(),
            inputs: vec![],
        };

        let mut target = convert::target_def_from_pb(wire_target()).expect("def");
        target.entrypoint = Some(Entrypoint::new(true, Workdir::Caller));
        let (tx, rx) = hplugin::driver::signal_channel();
        // Queued before the run exists: it waits in the stream for the driver.
        tx.send(Signal::from_raw(15)).expect("queue");
        let mut rr = RunRequest::new(&id, &target, "/sb");
        rr.hashin = "h";
        rr.options = RunOptions::default()
            .with_cwd("/caller")
            .with_args(vec!["a b".into()])
            .with_stdio(RunStdio::Inherit(Foreground::new(rx, vec![])));
        let err = match futures::executor::block_on(host.run(mreq(rr), &ct)) {
            Ok(_) => panic!("the driver fails with the signal it received"),
            Err(e) => e,
        };
        assert_eq!(process_exit(&err), Some(Exit::Signal(15)), "{err:#}");
        // The log crosses as the same artifact (0.18.0), path and type, so the
        // host's failure box renders its tail as for an in-process driver.
        let crossed_log = |err: &anyhow::Error| {
            let log = hplugin::error::failure_log(err).expect("the log crossed");
            assert_eq!(log.name, "log.txt");
            assert_eq!(log.r#type, hplugin::driver::outputartifact::Type::Log);
            match &log.content {
                hplugin::driver::outputartifact::Content::File(f) => {
                    std::path::PathBuf::from(&f.source_path)
                }
                _ => std::path::PathBuf::new(),
            }
        };
        assert_eq!(crossed_log(&err), log_path, "{err:#}");
        let msg = hcore::hmemoizer::chain_message(&err);
        assert!(
            msg.contains("process exited with status: signal: 15") && !msg.contains(": :"),
            "{msg}"
        );
        drop(tx);

        // A failure with no exit carries its artifacts across just the same.
        let (_tx, rx) = hplugin::driver::signal_channel();
        let mut rr = RunRequest::new(&id, &target, "/sb");
        rr.hashin = "h";
        rr.options = RunOptions::default()
            .with_cwd("/caller")
            .with_args(vec!["no exit".into()])
            .with_stdio(RunStdio::Inherit(Foreground::new(rx, vec![])));
        let err = match futures::executor::block_on(host.run(mreq(rr), &ct)) {
            Ok(_) => panic!("the driver fails"),
            Err(e) => e,
        };
        assert_eq!(process_exit(&err), None, "{err:#}");
        assert_eq!(crossed_log(&err), log_path, "{err:#}");
        assert_eq!(hcore::hmemoizer::chain_message(&err), "setup failed");

        // N9: the same options for a def that declared no entrypoint are
        // refused at the seam, before the plugin sees anything.
        let plain = convert::target_def_from_pb(wire_target()).expect("def");
        let mut rr = RunRequest::new(&id, &plain, "/sb");
        rr.hashin = "h";
        rr.options = RunOptions::default().with_cwd("/caller");
        let err = match futures::executor::block_on(host.run(mreq(rr), &ct)) {
            Ok(_) => panic!("options for a plain def are refused"),
            Err(e) => e,
        };
        assert!(
            format!("{err:#}").contains("declared no entrypoint"),
            "{err:#}"
        );
    }

    /// R27 through the real seam: a cdylib driver that spawns its tool through
    /// `plugin_sdk::foreground` with `with_foreground(&fg)` marks the tool
    /// exited on the host right where its wait reaps it — after the reap, and
    /// before the run returns — with no code of its own (`RunOutFrame.exited`,
    /// 0.22.0). The driver holds its run open until the host's hook has run,
    /// so a frame that only arrived with the run's result would never return.
    #[test]
    fn a_cdylib_tool_exit_reaches_the_host_hook_before_the_run_returns() {
        use crate::foreground::{ForegroundCommand, PathPolicy, RunnerRef, spawn_foreground};
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin::driver::targetdef::{Entrypoint, Workdir};
        use hplugin::driver::{Foreground, RunOptions, RunStdio, ToolExited};
        use hplugin::error::Exit;
        use hplugin_stabby::load_stable::StableRemoteManagedDriver;
        use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

        /// What the host's hook saw, shared with the guest driver (one process
        /// in this test): the tool's pid, set by the guest at spawn, and the
        /// hook's verdict, which the guest waits on before its run returns.
        #[derive(Default)]
        struct Seen {
            pid: AtomicI32,
            reaped_when_fired: AtomicBool,
            fired: tokio::sync::Notify,
        }

        struct ExitDriver(Arc<Seen>);
        #[async_trait::async_trait]
        impl ManagedDriver for ExitDriver {
            fn config(
                &self,
                _req: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "exitdrv".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _req: hplugin::driver::ParseRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _req: hplugin::driver::ApplyTransitiveRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                req: ManagedRunRequest<'a, 'io>,
                ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                let RunStdio::Inherit(fg) = req.request.options.stdio else {
                    anyhow::bail!("stdio: {:?}", req.request.options.stdio);
                };
                // The test cdylib's shape: nothing about the hook in the driver.
                let cmd = ForegroundCommand::new(
                    "/bin/sh",
                    vec!["-c".into(), "exit 3".into()],
                    vec![],
                    std::env::temp_dir(),
                )
                .with_foreground(&fg);
                let (child, _) =
                    spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), ct).await?;
                let child = child.context("spawn")?;
                let pid = i32::try_from(child.id()).context("pid")?;
                self.0.pid.store(pid, Ordering::SeqCst);
                let exit = child.wait(fg.signals, ct).await.context("wait")?;
                anyhow::ensure!(exit == Exit::Code(3), "exit: {exit:?}");
                // Still inside the run: only a frame sent at the reap gets here.
                self.0.fired.notified().await;
                Ok(ManagedRunResponse::default())
            }
        }

        let seen = Arc::new(Seen::default());
        let dynd = make_dyn_managed_driver(
            Arc::new(ExitDriver(Arc::clone(&seen))) as Arc<dyn ManagedDriver>
        );
        let host = StableRemoteManagedDriver::new(dynd, "exitdrv").expect("load");
        let ct = StdCancellationToken::new();
        let id = "r".to_string();
        let mut target = convert::target_def_from_pb(wire_target()).expect("def");
        target.entrypoint = Some(Entrypoint::new(true, Workdir::Caller));
        let (_tx, rx) = hplugin::driver::signal_channel();
        let mut fg = Foreground::new(rx, vec![]);
        let hook_seen = Arc::clone(&seen);
        let fires = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hook_fires = Arc::clone(&fires);
        fg.on_exit = Some(ToolExited::new(move || {
            let pid = hook_seen.pid.load(Ordering::SeqCst);
            hook_seen
                .reaped_when_fired
                .store(pid > 0 && !hproc::pid_alive(pid), Ordering::SeqCst);
            hook_fires.fetch_add(1, Ordering::SeqCst);
            hook_seen.fired.notify_one();
        }));
        let mut rr = RunRequest::new(&id, &target, "/sb");
        rr.hashin = "h";
        rr.options = RunOptions::default()
            .with_cwd("/caller")
            .with_stdio(RunStdio::Inherit(fg));
        let mreq = ManagedRunRequest {
            request: rr,
            sandbox_dir: "/sb".into(),
            sandbox_ws_dir: "/sb/ws".into(),
            sandbox_pkg_dir: "/sb/ws/p".into(),
            inputs: vec![],
        };
        let ran = host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(30), host.run(mreq, &ct)).await
        });
        let ran = ran.expect("the host's hook never ran while the run was open");
        if let Err(e) = ran {
            panic!("the run fails: {e:#}");
        }
        assert!(
            seen.reaped_when_fired.load(Ordering::SeqCst),
            "the hook fired before the wait reaped the tool"
        );
        assert_eq!(fires.load(Ordering::SeqCst), 1, "the hook fires once");
    }

    #[test]
    fn driver_schema_roundtrip() {
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin::driver::{DriverField, DriverSchema};
        use hplugin_stabby::load_stable::StableRemoteManagedDriver;

        struct SchemaDriver;
        #[async_trait::async_trait]
        impl ManagedDriver for SchemaDriver {
            fn config(
                &self,
                _req: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "mockdrv".into(),
                })
            }
            fn schema(&self) -> DriverSchema {
                DriverSchema {
                    fields: vec![DriverField {
                        name: "args".into(),
                        ty: ParamType::list(ParamType::String),
                        doc: "Command arguments.".into(),
                        required: true,
                        deferred: false,
                    }],
                    accepts_deferred: false,
                }
            }
            async fn parse(
                &self,
                _req: hplugin::driver::ParseRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                anyhow::bail!("unused")
            }
            async fn apply_transitive(
                &self,
                _req: hplugin::driver::ApplyTransitiveRequest,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _req: ManagedRunRequest<'a, 'io>,
                _ct: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                anyhow::bail!("unused")
            }
        }

        let dynd = make_dyn_managed_driver(Arc::new(SchemaDriver) as Arc<dyn ManagedDriver>);
        let host = StableRemoteManagedDriver::new(dynd, "mockdrv").expect("load");
        let schema = host.schema();
        assert_eq!(schema.fields.len(), 1);
        assert_eq!(schema.fields[0].name, "args");
        assert_eq!(schema.fields[0].ty, ParamType::list(ParamType::String));
        assert!(schema.fields[0].required);
        assert!(schema.fields[0].doc.contains("Command arguments"));
    }

    // The remote managed-driver proxy must report no native shell, so the host's
    // ManagedDriverBridge dispatches `--shell` to its pluginexec fallback rather
    // than forwarding run_shell across the ABI (which would hit the driver's
    // default run_shell and bail). Regression: this used to hardcode `true`, so
    // `--shell` on any external managed driver (e.g. go_compile) failed.
    #[test]
    fn remote_managed_driver_reports_no_native_shell() {
        use hplugin_stabby::load_stable::StableRemoteManagedDriver;

        let dynd =
            make_dyn_managed_driver(Arc::new(BareDriver(Some("bare"))) as Arc<dyn ManagedDriver>);
        let host = StableRemoteManagedDriver::new(dynd, "bare").expect("load");
        assert!(
            !host.supports_shell(),
            "remote proxy must defer --shell to the host pluginexec fallback"
        );
    }

    /// A managed driver whose `config()` reports `.0` as its name, or fails
    /// when it is `None`. Every other method is unused.
    struct BareDriver(Option<&'static str>);

    #[async_trait::async_trait]
    impl ManagedDriver for BareDriver {
        fn config(
            &self,
            _req: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            let name = self.0.context("config deliberately fails")?;
            Ok(hplugin::driver::ConfigResponse { name: name.into() })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _req: hplugin::driver::ParseRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            anyhow::bail!("unused")
        }
        async fn apply_transitive(
            &self,
            _req: hplugin::driver::ApplyTransitiveRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            anyhow::bail!("unused")
        }
        async fn run<'a, 'io>(
            &self,
            _req: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            anyhow::bail!("unused")
        }
    }

    /// A cdylib states a driver's local name once, in its `config()`: what the
    /// host registers is that name, carried by the exported `NamedDriver`.
    #[test]
    fn an_exported_driver_is_registered_under_its_config_name() {
        let nd = named_managed_driver("p", BareDriver(Some("layer"))).expect("export");
        let mut host = hplugin_stabby::load_stable::decode_drivers([nd]).expect("load");
        assert_eq!(host.len(), 1);
        let (local, drv) = host.remove(0);
        assert_eq!(local, "layer");
        let name = drv
            .config(hplugin::driver::ConfigRequest {})
            .expect("host config")
            .name;
        assert_eq!(
            name, "layer",
            "the host-side driver reports the exported name"
        );
    }

    /// A driver whose `config()` fails is not exported under some placeholder:
    /// the export fails, naming the driver's type so the cdylib's log says which.
    #[test]
    fn exporting_a_driver_whose_config_fails_names_the_driver() {
        let Err(err) = named_managed_driver("p", BareDriver(None)) else {
            panic!("a failing config must fail the export");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("BareDriver"), "{msg}");
        assert!(msg.contains("config deliberately fails"), "{msg}");
    }

    /// A driver whose `config()` and `schema()` panic when `.0`, and whose
    /// `run` always does.
    struct PanicDriver(bool);

    #[async_trait::async_trait]
    impl ManagedDriver for PanicDriver {
        fn config(
            &self,
            _r: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            if self.0 {
                std::panic::panic_any("config exploded");
            }
            Ok(hplugin::driver::ConfigResponse { name: "drv".into() })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            if self.0 {
                std::panic::panic_any("schema exploded");
            }
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _r: hplugin::driver::ParseRequest,
            _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            anyhow::bail!("unused")
        }
        async fn apply_transitive(
            &self,
            _r: hplugin::driver::ApplyTransitiveRequest,
            _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            anyhow::bail!("unused")
        }
        async fn run<'a, 'io>(
            &self,
            _r: ManagedRunRequest<'a, 'io>,
            _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            std::panic::panic_any("run exploded")
        }
    }

    /// A `config()` that panics while a cdylib exports its driver is the
    /// export's error, never an unwind out of the create entry (an abort).
    #[test]
    fn exporting_a_driver_whose_config_panics_is_an_error() {
        let Err(err) = named_managed_driver("fault", PanicDriver(true)) else {
            panic!("a panicking config must fail the export");
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("PanicDriver"), "names the type: {msg}");
        assert!(
            msg.contains("plugin `fault` panicked in driver"),
            "names the plugin: {msg}"
        );
        assert!(
            msg.contains("config exploded"),
            "carries the payload: {msg}"
        );
    }

    /// The host's sync `config` call into a driver whose `config()` panics
    /// answers "no name" instead of unwinding through the extern shim.
    #[test]
    fn a_panicking_config_meta_answers_no_name() {
        use hplugin_stabby::abi::StableMetaDyn;
        let dynd = make_dyn_plugin_managed_driver("fault", Arc::new(PanicDriver(true)));
        let bytes = dynd.meta(pb::DriverMethod::Config as u32);
        let resp = pb::ConfigResponse::decode_from_slice(&bytes[..]).expect("decode");
        assert_eq!(resp.name, None);
    }

    /// The host's sync `schema` call into a driver whose `schema()` panics
    /// answers the empty schema instead of unwinding through the extern shim.
    #[test]
    fn a_panicking_schema_meta_answers_the_empty_schema() {
        use hplugin_stabby::abi::StableMetaDyn;
        let dynd = make_dyn_plugin_managed_driver("fault", Arc::new(PanicDriver(true)));
        let bytes = dynd.meta(pb::DriverMethod::Schema as u32);
        assert_eq!(
            pb::Schema::decode_from_slice(&bytes[..]).expect("decode"),
            convert::driver_schema_to_pb(&hplugin::driver::DriverSchema::default())
        );
    }

    /// A provider whose `state_schema()` panics; everything else is
    /// [`FnProvider`]'s.
    struct PanicSchemaProvider;

    impl Provider for PanicSchemaProvider {
        fn config(&self, req: ConfigRequest) -> Result<ConfigResponse> {
            FnProvider.config(req)
        }
        fn list<'a>(
            &'a self,
            req: ListRequest,
            ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
        > {
            Provider::list(&FnProvider, req, ct)
        }
        fn list_packages<'a>(
            &'a self,
            req: ListPackagesRequest,
            ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<
            'a,
            Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
        > {
            Provider::list_packages(&FnProvider, req, ct)
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>> {
            Provider::get(&FnProvider, req, ct)
        }
        fn probe<'a>(
            &'a self,
            req: ProbeRequest,
            ct: &'a (dyn Cancellable + Send + Sync),
        ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
            Provider::probe(&FnProvider, req, ct)
        }
        fn state_schema(&self) -> Option<hplugin::provider::StateSchema> {
            std::panic::panic_any("state schema exploded")
        }
    }

    /// The host's sync `state_schema` call into a provider whose
    /// `state_schema()` panics answers "no schema" (empty) instead of
    /// unwinding through the extern shim.
    #[test]
    fn a_panicking_state_schema_meta_answers_none() {
        use hplugin_stabby::abi::StableMetaDyn;
        let dynp = make_dyn_plugin_provider("fault", Arc::new(PanicSchemaProvider));
        let bytes = dynp.meta(pb::ProviderMethod::StateSchema as u32);
        assert!(bytes.is_empty(), "a panic answers no schema");
    }

    /// A `run` that panics ends the run stream with one failure frame naming
    /// the plugin, the driver as `<plugin>.<local>`, the target and the
    /// payload — not a stream that ends with no result.
    #[test]
    fn a_panicking_run_is_the_terminal_failure_naming_plugin_and_driver() {
        use hplugin_stabby::abi::{StableItemStreamDyn, StableManagedDriverDyn};
        let nd = named_managed_driver("fault", PanicDriver(false)).expect("export");
        let req_stream = item_stream(std::iter::once(start_frame(wire_run(wire_target()))));
        let resp = futures::executor::block_on(
            nd.driver
                .invoke_bidi(pb::DriverMethod::Run as u32, req_stream),
        );
        let frames = std::thread::spawn(move || {
            std::iter::from_fn(|| Some(resp.next()).filter(|b| !b.is_empty()))
                .map(|b| b.to_vec())
                .collect::<Vec<_>>()
        })
        .join()
        .expect("drain thread");
        let last = frames.last().expect("a terminal frame");
        let frame = pb::RunOutFrame::decode_from_slice(&last[..]).expect("decode RunOutFrame");
        let Some(pb::run_out_frame::Msg::Failure(f)) = frame.msg else {
            panic!("expected a failure frame, got {:?}", frame.msg);
        };
        let msg = failure_text(*f);
        assert!(
            msg.starts_with("plugin `fault` panicked in driver `fault.drv` during run(//"),
            "{msg}"
        );
        assert!(
            msg.ends_with(
                ": run exploded (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)"
            ),
            "{msg}"
        );
    }

    // ---- CancelRegistry: deterministic coverage of the enter/cancel/drop
    // contract. The race-loop test below exercises the concurrent interleaving;
    // these pin each ordering on its own. ----

    // (a) A cancel that arrives before its call registers is parked and applied
    // at enter — the token starts cancelled.
    #[test]
    fn registry_cancel_before_enter_starts_cancelled() {
        let reg = Arc::new(CancelRegistry::default());
        reg.cancel("x");
        let g = reg.enter("x");
        assert!(
            g.token().is_cancelled(),
            "parked pre-cancel must apply at enter"
        );
    }

    // (b) The plain order: enter, then cancel trips the registered token.
    #[test]
    fn registry_cancel_after_enter_trips_the_token() {
        let reg = Arc::new(CancelRegistry::default());
        let g = reg.enter("x");
        reg.cancel("x");
        assert!(g.token().is_cancelled(), "cancel must trip the live token");
    }

    // (c) Request ids are shared by the whole request subtree, so a stale
    // guard's late drop must not deregister a successor call's token. With the
    // old unconditional `remove(&self.id)` this goes red: g1's drop removed the
    // entry g2 re-registered, and the cancel found nothing to trip.
    #[test]
    fn registry_stale_guard_drop_does_not_deregister_successor() {
        let reg = Arc::new(CancelRegistry::default());
        let g1 = reg.enter("x");
        let g2 = reg.enter("x");
        drop(g1);
        reg.cancel("x");
        assert!(
            g2.token().is_cancelled(),
            "g1's late drop must not have deregistered g2's token"
        );
    }

    // Sibling calls under one id leave in any order, each taking only its own
    // slot, and the id goes with the last of them.
    #[test]
    fn registry_sibling_guards_leave_in_any_order() {
        let reg = Arc::new(CancelRegistry::default());
        let slots = |reg: &CancelRegistry| {
            reg.inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get("x")
                .map_or(0, HashMap::len)
        };
        let g1 = reg.enter("x");
        let g2 = reg.enter("x");
        let g3 = reg.enter("x");
        assert_eq!(slots(&reg), 3);
        drop(g2);
        assert_eq!(slots(&reg), 2);
        drop(g1);
        assert_eq!(slots(&reg), 1);
        reg.cancel("x");
        assert!(g3.token().is_cancelled(), "the last sibling still trips");
        drop(g3);
        assert!(
            reg.inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
    }

    // Concurrent calls under ONE request id each keep their own token, and a
    // request cancel trips them ALL. With the old single-slot map this goes
    // red: the second enter replaced the first's token, so the cancel tripped
    // only the last registrant while the first call ran to completion.
    #[test]
    fn registry_cancel_trips_every_concurrent_call_under_one_id() {
        let reg = Arc::new(CancelRegistry::default());
        let g1 = reg.enter("x");
        let g2 = reg.enter("x");
        reg.cancel("x");
        assert!(g1.token().is_cancelled(), "first call's token must trip");
        assert!(g2.token().is_cancelled(), "second call's token must trip");
    }

    // A cancelled guard's drop consumes the parked pre-cancel marker and its
    // own inflight slot, so a long-lived process (LSP/watch) doesn't accumulate
    // one parked id per cancelled request.
    #[test]
    fn registry_cancelled_guard_drop_leaves_no_state_behind() {
        let reg = Arc::new(CancelRegistry::default());
        let g = reg.enter("x");
        reg.cancel("x");
        drop(g);
        assert!(
            reg.precancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "the parked marker must be consumed by the cancelled guard's drop"
        );
        assert!(
            reg.inflight
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "the guard's token (and the emptied entry) must be gone"
        );
    }

    // ---- Per-run cancel keys (0.19.1): a run keyed by its own cancel key is
    // cancelled alone, never through its request id, and a key is never
    // parked. ----

    fn cancel_key(n: u32) -> String {
        format!("{}{n}", plugin_abi::CANCEL_KEY_PREFIX)
    }

    // B2: cancelling one run's key trips that run alone — not a sibling run of
    // the same request, not another call (a parse) under its request id. With
    // a request-id-only registry, cancelling one run tripped all three.
    #[test]
    fn registry_a_cancel_key_trips_its_own_run_only() {
        let reg = Arc::new(CancelRegistry::default());
        let a = reg.enter_call(&cancel_key(1)).expect("enter a");
        let b = reg.enter_call(&cancel_key(2)).expect("enter b");
        let parse = reg.enter("req-1");
        reg.cancel(&cancel_key(1));
        assert!(a.token().is_cancelled(), "the keyed run must trip");
        assert!(!b.token().is_cancelled(), "its sibling run must not");
        assert!(
            !parse.token().is_cancelled(),
            "a call under the request id must not"
        );
        assert!(
            reg.precancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "a key cancel parks nothing"
        );
    }

    // A timeout cancel trips its run as timed out, and that run alone; a plain
    // key cancel is not a timeout; a timeout cancel by a request id (no host
    // sends one) still stops the request, as a plain cancel.
    #[test]
    fn registry_a_timeout_cancel_says_so_on_its_own_run_only() {
        let reg = Arc::new(CancelRegistry::default());
        let timed = reg.enter_call(&cancel_key(1)).expect("enter timed");
        let plain = reg.enter_call(&cancel_key(2)).expect("enter plain");
        let sibling = reg.enter_call(&cancel_key(3)).expect("enter sibling");
        reg.cancel_timed_out(&cancel_key(1));
        reg.cancel(&cancel_key(2));
        assert!(timed.token().is_cancelled() && timed.token().timed_out());
        assert!(plain.token().is_cancelled() && !plain.token().timed_out());
        assert!(!sibling.token().is_cancelled());

        let parse = reg.enter("req-1");
        reg.cancel_timed_out("req-1");
        assert!(parse.token().is_cancelled() && !parse.token().timed_out());
    }

    // A request cancel by id does not reach a keyed run: the host cancels a
    // keyed run by its key, the run's token being cancelled with the request.
    // A parked request id therefore cannot poison a later keyed run either.
    #[test]
    fn registry_a_request_id_cancel_leaves_keyed_runs_alone() {
        let reg = Arc::new(CancelRegistry::default());
        reg.cancel("req-1");
        let run = reg.enter_call(&cancel_key(1)).expect("enter");
        reg.cancel("req-1");
        assert!(!run.token().is_cancelled());
    }

    // A cancel for a key that is not in flight names a run that already ended
    // (the run registers before the host can send one). It is dropped: nothing
    // is parked, so nothing leaks and no later call starts cancelled.
    #[test]
    fn registry_a_late_key_cancel_leaves_no_state_behind() {
        let reg = Arc::new(CancelRegistry::default());
        let run = reg.enter_call(&cancel_key(1)).expect("enter");
        drop(run);
        reg.cancel(&cancel_key(1));
        reg.cancel(&cancel_key(2));
        assert!(
            reg.precancelled
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        assert!(
            reg.calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
        );
        let next = reg.enter_call(&cancel_key(2)).expect("enter");
        assert!(!next.token().is_cancelled(), "a stale key poisons nothing");
    }

    // Two calls sharing a key would cancel each other; the second is refused.
    #[test]
    fn registry_refuses_a_key_already_in_flight() {
        let reg = Arc::new(CancelRegistry::default());
        let _first = reg.enter_call(&cancel_key(1)).expect("enter");
        let Err(err) = reg.enter_call(&cancel_key(1)) else {
            panic!("a duplicate key must be refused");
        };
        assert!(format!("{err:#}").contains("already in flight"), "{err:#}");
    }

    // The key crosses in the run's start frame; absent (a host before 0.19.1)
    // reads as none, and one without the reserved prefix is refused — a late
    // cancel for it would read as a request cancel and be parked.
    #[test]
    fn the_cancel_key_crosses_in_the_start_frame() {
        let pull = |key: Option<String>| {
            let mut req = wire_run(wire_target());
            req.cancel_key = key;
            let frame = start_frame(req);
            pull_run_start(&item_stream(std::iter::once(frame)))
        };
        let got = pull(Some(cancel_key(7))).expect("keyed");
        assert_eq!(got.request_id, "r");
        assert_eq!(got.cancel_key, Some(cancel_key(7)));
        assert_eq!(got.start.cancel_key, None, "taken out of the request");

        let got = pull(None).expect("unkeyed");
        assert_eq!(got.cancel_key, None);

        for bad in ["req-1", "", plugin_abi::CANCEL_KEY_PREFIX] {
            let err = pull(Some(bad.into())).expect_err(bad);
            assert!(
                format!("{err:#}").contains("cancel_key"),
                "{bad:?}: {err:#}"
            );
        }
    }

    /// A cdylib driver whose run `a` ends only when cancelled, and run `b`
    /// when cancelled (an error) or released (a success), whichever its token
    /// says first. Each run reports its `hashin` on `entered` once inside.
    struct WaitDriver {
        release_b: Arc<tokio::sync::Notify>,
        entered: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait::async_trait]
    impl ManagedDriver for WaitDriver {
        fn config(
            &self,
            _req: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "waitdrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _req: hplugin::driver::ParseRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            anyhow::bail!("unused")
        }
        async fn apply_transitive(
            &self,
            _req: hplugin::driver::ApplyTransitiveRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            anyhow::bail!("unused")
        }
        async fn run<'a, 'io>(
            &self,
            req: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            let which = req.request.hashin.to_string();
            drop(self.entered.send(which.clone()));
            if which == "b" {
                tokio::select! {
                    biased;
                    () = ct.cancelled() => {}
                    () = self.release_b.notified() => {
                        return Ok(hdriver_support::driver_managed::ManagedRunResponse::default());
                    }
                }
            } else {
                ct.cancelled().await;
            }
            // What the plugin's token says of why: the seam carries it.
            let why = if ct.timed_out() { " (timed out)" } else { "" };
            anyhow::bail!("run {which} cancelled{why}")
        }
    }

    type WaitHarness = (
        hplugin_stabby::load_stable::StableRemoteManagedDriver,
        Arc<tokio::sync::Notify>,
        tokio::sync::mpsc::UnboundedReceiver<String>,
    );

    /// The host proxy over [`WaitDriver`] through the real stable seam.
    fn wait_harness() -> WaitHarness {
        let release_b = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dynd = make_dyn_managed_driver(Arc::new(WaitDriver {
            release_b: Arc::clone(&release_b),
            entered: tx,
        }) as Arc<dyn ManagedDriver>);
        let host = hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "waitdrv")
            .expect("load");
        (host, release_b, rx)
    }

    /// A run of `target` under request `id`, told apart in the driver by
    /// `which` (its hashin).
    fn wait_run<'a>(
        id: &'a String,
        target: &'a hplugin::driver::targetdef::TargetDef,
        which: &'a str,
    ) -> hdriver_support::driver_managed::ManagedRunRequest<'a, 'a> {
        let mut rr = RunRequest::new(id, target, "/sb");
        rr.hashin = which;
        hdriver_support::driver_managed::ManagedRunRequest {
            request: rr,
            sandbox_dir: "/sb".into(),
            sandbox_ws_dir: "/sb/ws".into(),
            sandbox_pkg_dir: "/sb/ws/p".into(),
            inputs: vec![],
        }
    }

    fn host_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt")
    }

    /// B2 through the seam: two runs of one cdylib driver under ONE request id,
    /// each with its own token (a timed run's). Cancelling the first's token
    /// stops it and leaves the second running, which then finishes uncancelled:
    /// every run is cancelled by its own `cancel_key`, never by its request id.
    #[test]
    fn cancelling_one_run_leaves_its_sibling_running() {
        let (host, release_b, mut entered) = wait_harness();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let (ct_a, ct_b) = (StdCancellationToken::new(), StdCancellationToken::new());
        host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let fa = host.run(wait_run(&id, &target, "a"), &ct_a);
                let fb = host.run(wait_run(&id, &target, "b"), &ct_b);
                tokio::pin!(fa, fb);
                let both_in = async {
                    entered.recv().await;
                    entered.recv().await;
                };
                tokio::select! {
                    () = both_in => {}
                    r = &mut fa => panic!("a ended before any cancel: ok={}", r.is_ok()),
                    r = &mut fb => panic!("b ended before any cancel: ok={}", r.is_ok()),
                }
                ct_a.cancel();
                let ra = tokio::select! {
                    r = &mut fa => r,
                    r = &mut fb => panic!("b ended on a's cancel: ok={}", r.is_ok()),
                };
                let err = ra.err().expect("a is cancelled");
                assert!(format!("{err:#}").contains("run a cancelled"), "{err:#}");
                // `b`'s token was not tripped: released, its biased select
                // still finds it uncancelled and returns success.
                release_b.notify_one();
                if let Err(e) = fb.await {
                    panic!("b must run to completion uncancelled: {e:#}");
                }
            })
            .await
            .expect("runs ended in time");
        });
    }

    /// A run the host's token stopped as timed out reads timed out on the
    /// plugin's side of the seam too (`StableCancel::cancel_timed_out`), and
    /// its sibling, cancelled plainly a moment later, does not.
    #[test]
    fn a_timeout_crosses_the_seam_as_a_timeout() {
        let (host, _release_b, mut entered) = wait_harness();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let (ct_a, ct_b) = (StdCancellationToken::new(), StdCancellationToken::new());
        host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let fa = host.run(wait_run(&id, &target, "a"), &ct_a);
                let fb = host.run(wait_run(&id, &target, "b"), &ct_b);
                let cancel = async {
                    entered.recv().await;
                    entered.recv().await;
                    ct_a.cancel_timed_out();
                    ct_b.cancel();
                };
                let (ra, rb, ()) = tokio::join!(fa, fb, cancel);
                let err = ra.err().expect("a is cancelled");
                assert!(
                    format!("{err:#}").contains("run a cancelled (timed out)"),
                    "{err:#}"
                );
                let err = format!("{:#}", rb.err().expect("b is cancelled"));
                assert!(
                    err.contains("run b cancelled") && !err.contains("timed out"),
                    "{err}"
                );
            })
            .await
            .expect("runs ended in time");
        });
    }

    /// A request cancel still reaches every run: an untimed run is handed the
    /// request's token itself (a timed one has it forwarded into its own), so
    /// each run's cancel fires and each is cancelled by its own key.
    #[test]
    fn a_request_cancel_reaches_every_run() {
        let (host, _release_b, mut entered) = wait_harness();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let request = StdCancellationToken::new();
        host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(30), async {
                let fa = host.run(wait_run(&id, &target, "a"), &request);
                let fb = host.run(wait_run(&id, &target, "b"), &request);
                let cancel = async {
                    entered.recv().await;
                    entered.recv().await;
                    request.cancel();
                };
                let (ra, rb, ()) = tokio::join!(fa, fb, cancel);
                for (which, r) in [("a", ra), ("b", rb)] {
                    let err = r.err().unwrap_or_else(|| panic!("{which} is cancelled"));
                    let err = format!("{err:#}");
                    assert!(
                        err.contains(&format!("run {which} cancelled"))
                            && !err.contains("timed out"),
                        "a request cancel is not a timeout: {err}"
                    );
                }
            })
            .await
            .expect("runs ended in time");
        });
    }

    /// A cancel racing the run's entry is not lost: the token is cancelled
    /// before the run starts, or from another thread while it is starting.
    /// The key is registered before the dispatch returns, and the host sends
    /// its cancel only after, so whichever side wins, the run stops.
    #[test]
    fn a_cancel_racing_the_runs_entry_is_not_lost() {
        let (host, _release_b, _entered) = wait_harness();
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let rt = host_runtime();
        for i in 0..50 {
            let ct = StdCancellationToken::new();
            let canceller = (i > 0).then(|| {
                let ct = ct.clone();
                std::thread::spawn(move || ct.cancel())
            });
            if canceller.is_none() {
                ct.cancel();
            }
            let r = rt.block_on(async {
                tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    host.run(wait_run(&id, &target, "a"), &ct),
                )
                .await
                .unwrap_or_else(|_| panic!("cancel lost on iteration {i}"))
            });
            assert!(r.is_err(), "iteration {i}: the run is cancelled");
            if let Some(t) = canceller {
                t.join().expect("canceller");
            }
        }
    }

    /// A cdylib driver that reports the `log_capture` it was handed, then
    /// writes `chunks` numbered lines to each stream (stdout and stderr
    /// interleaved) and returns at once.
    struct LogDriver {
        chunks: usize,
        saw_log_capture: tokio::sync::mpsc::UnboundedSender<bool>,
    }

    #[async_trait::async_trait]
    impl ManagedDriver for LogDriver {
        fn config(
            &self,
            _req: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "logdrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _req: hplugin::driver::ParseRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            anyhow::bail!("unused")
        }
        async fn apply_transitive(
            &self,
            _req: hplugin::driver::ApplyTransitiveRequest,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            anyhow::bail!("unused")
        }
        async fn run<'a, 'io>(
            &self,
            mut req: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _ct: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            use tokio::io::AsyncWriteExt as _;
            let _reported = self.saw_log_capture.send(req.request.log_capture);
            for i in 0..self.chunks {
                for (w, name) in [
                    (req.request.stdout.as_deref_mut(), "out"),
                    (req.request.stderr.as_deref_mut(), "err"),
                ] {
                    let w = w.context("a captured run has writers")?;
                    w.write_all(format!("{name} {i}\n").as_bytes()).await?;
                    w.flush().await?;
                }
            }
            Ok(hdriver_support::driver_managed::ManagedRunResponse::default())
        }
    }

    /// The host proxy over [`LogDriver`] through the real stable seam.
    fn log_harness(
        chunks: usize,
    ) -> (
        hplugin_stabby::load_stable::StableRemoteManagedDriver,
        tokio::sync::mpsc::UnboundedReceiver<bool>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let dynd = make_dyn_managed_driver(Arc::new(LogDriver {
            chunks,
            saw_log_capture: tx,
        }) as Arc<dyn ManagedDriver>);
        let host = hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "logdrv")
            .expect("load");
        (host, rx)
    }

    /// The lines [`LogDriver`] writes to stream `name`, in order.
    fn log_lines(name: &str, chunks: usize) -> Vec<u8> {
        (0..chunks)
            .flat_map(|i| format!("{name} {i}\n").into_bytes())
            .collect()
    }

    /// A host sink that yields before every write, so the relay falls behind
    /// the plugin and chunks are still queued when the terminal frame arrives.
    #[derive(Default)]
    struct SlowSink {
        bytes: Vec<u8>,
        yielded: bool,
    }

    impl tokio::io::AsyncWrite for SlowSink {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            if !std::mem::replace(&mut self.yielded, true) {
                cx.waker().wake_by_ref();
                return std::task::Poll::Pending;
            }
            self.yielded = false;
            self.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// `log_capture` crosses the seam exactly as the host set it.
    #[test]
    fn log_capture_crosses_the_seam_as_the_host_set_it() {
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        for set in [true, false] {
            let (host, mut saw) = log_harness(1);
            let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
            let mut req = wait_run(&id, &target, "a");
            req.request.stdout = Some(&mut out);
            req.request.stderr = Some(&mut err);
            req.request.log_capture = set;
            let ct = StdCancellationToken::new();
            host_runtime().block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(30), host.run(req, &ct))
                    .await
                    .expect("run ended in time")
                    .expect("run succeeds");
            });
            assert_eq!(saw.try_recv().ok(), Some(set), "set {set}");
        }
    }

    /// The guest driver as the host loads it, keeping the first frame of each
    /// run's request stream (its start frame) before handing the guest the
    /// stream unchanged.
    struct FirstFrame {
        inner: StableManagedDriverImpl,
        first: Arc<Mutex<Option<SVec<u8>>>>,
    }

    impl StableMeta for FirstFrame {
        extern "C" fn meta(&self, kind: u32) -> SVec<u8> {
            self.inner.meta(kind)
        }
    }

    impl StableCancel for FirstFrame {
        extern "C" fn cancel(&self, request_id: stabby::string::String) {
            self.inner.cancel(request_id);
        }
        extern "C" fn cancel_timed_out(&self, cancel_key: stabby::string::String) {
            self.inner.cancel_timed_out(cancel_key);
        }
    }

    impl StableManagedDriver for FirstFrame {
        extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
            self.inner.invoke(method, req)
        }
        extern "C" fn invoke_server_stream<'a>(
            &'a self,
            method: u32,
            req: SVec<u8>,
        ) -> DynFuture<'a, DynItemStream> {
            self.inner.invoke_server_stream(method, req)
        }
        extern "C" fn invoke_client_stream<'a>(
            &'a self,
            method: u32,
            req: DynItemStream,
        ) -> DynFuture<'a, SVec<u8>> {
            self.inner.invoke_client_stream(method, req)
        }
        extern "C" fn invoke_bidi<'a>(
            &'a self,
            method: u32,
            req: DynItemStream,
        ) -> DynFuture<'a, DynItemStream> {
            let first = req.next();
            *self.first.lock().expect("first frame") = Some(first.clone());
            let rest = std::iter::from_fn(move || Some(req.next()).filter(|f| !f.is_empty()));
            self.inner
                .invoke_bidi(method, item_stream(std::iter::once(first).chain(rest)))
        }
    }

    /// R6-1: every cdylib run sends a cancel key and streams its log. The
    /// host proxy is built with no ABI version as input, so lowering the
    /// minimum plugin ABI cannot make either conditional again without this
    /// failing.
    #[test]
    fn every_cdylib_run_sends_a_cancel_key_and_streams_its_log() {
        let (tx, _saw) = tokio::sync::mpsc::unbounded_channel();
        let first = Arc::new(Mutex::new(None));
        let shim = FirstFrame {
            inner: StableManagedDriverImpl {
                driver: Arc::new(LogDriver {
                    chunks: 0,
                    saw_log_capture: tx,
                }),
                label: Arc::new(SeamLabel::new(None, "driver", "logdrv")),
                cancels: Arc::new(CancelRegistry::default()),
            },
            first: Arc::clone(&first),
        };
        let host = hplugin_stabby::load_stable::StableRemoteManagedDriver::new(
            dynify(stabby::boxed::Box::new(shim)),
            "logdrv",
        )
        .expect("load");
        assert!(host.streams_log(), "every cdylib run streams its log");

        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let ct = StdCancellationToken::new();
        host_runtime().block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_secs(30),
                host.run(wait_run(&id, &target, "a"), &ct),
            )
            .await
            .expect("run ended in time")
            .expect("run succeeds");
        });

        let bytes = first
            .lock()
            .expect("first frame")
            .take()
            .expect("the run sent a request stream");
        let start = match decode_req::<pb::RunInFrame>(&bytes[..], "start")
            .expect("decode")
            .msg
        {
            Some(pb::run_in_frame::Msg::Start(s)) => s,
            other => panic!("the first frame is not a start frame: {other:?}"),
        };
        let key = start.cancel_key.expect("every run sends a cancel key");
        assert!(
            key.starts_with(plugin_abi::CANCEL_KEY_PREFIX)
                && key.len() > plugin_abi::CANCEL_KEY_PREFIX.len(),
            "{key:?}"
        );
    }

    /// Every chunk the plugin wrote before its terminal frame reaches the
    /// host's sinks before `run` returns, in order per stream — including the
    /// ones still queued behind a slow sink when the result arrived.
    #[test]
    fn the_relay_delivers_every_chunk_before_the_run_returns() {
        const CHUNKS: usize = 2_000;
        let (host, _saw) = log_harness(CHUNKS);
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let (mut out, mut err) = (SlowSink::default(), SlowSink::default());
        let mut req = wait_run(&id, &target, "a");
        req.request.stdout = Some(&mut out);
        req.request.stderr = Some(&mut err);
        let ct = StdCancellationToken::new();
        host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(60), host.run(req, &ct))
                .await
                .expect("run ended in time")
                .expect("run succeeds");
        });
        assert_eq!(
            String::from_utf8_lossy(&out.bytes),
            String::from_utf8_lossy(&log_lines("out", CHUNKS))
        );
        assert_eq!(
            String::from_utf8_lossy(&err.bytes),
            String::from_utf8_lossy(&log_lines("err", CHUNKS))
        );
    }

    /// A host sink that fails does not fail the run or starve the other
    /// stream: the relay keeps the error to warn about and keeps draining.
    #[test]
    fn a_failing_sink_neither_fails_the_run_nor_starves_the_other_stream() {
        struct Broken;
        impl tokio::io::AsyncWrite for Broken {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Ready(Err(std::io::ErrorKind::StorageFull.into()))
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        const CHUNKS: usize = 200;
        let (host, _saw) = log_harness(CHUNKS);
        let target = convert::target_def_from_pb(wire_target()).expect("def");
        let id = "req-1".to_string();
        let (mut out, mut err) = (Vec::<u8>::new(), Broken);
        let mut req = wait_run(&id, &target, "a");
        req.request.stdout = Some(&mut out);
        req.request.stderr = Some(&mut err);
        let ct = StdCancellationToken::new();
        host_runtime().block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(60), host.run(req, &ct))
                .await
                .expect("run ended in time")
                .expect("a sink error does not fail the run");
        });
        assert_eq!(out, log_lines("out", CHUNKS));
    }

    /// Base provider for the seam tests below: every method is a benign stub;
    /// individual tests override the one they exercise.
    macro_rules! stub_provider_boilerplate {
        ($name:literal) => {
            fn config(&self, _r: ConfigRequest) -> Result<ConfigResponse> {
                Ok(ConfigResponse { name: $name.into() })
            }
            fn list<'a>(
                &'a self,
                _r: ListRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<
                'a,
                Result<Box<dyn Iterator<Item = Result<ListResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
            fn list_packages<'a>(
                &'a self,
                _r: ListPackagesRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<
                'a,
                Result<Box<dyn Iterator<Item = Result<ListPackageResponse>> + Send>>,
            > {
                Box::pin(async { Ok(Box::new(std::iter::empty()) as Box<_>) })
            }
        };
    }

    // A panicking provider body must surface as an actionable seam error —
    // plugin name, method, key, payload — never unwind through the extern shim
    // (which would abort the process). Tokio's task harness is the catch_unwind;
    // the wrapper maps JoinError::is_panic to the error body.
    #[test]
    fn panicking_provider_body_is_contained_as_error() {
        use hplugin_stabby::load_stable::StableRemoteProvider;

        struct Boomer;
        impl Provider for Boomer {
            stub_provider_boilerplate!("boomer");
            fn get<'a>(
                &'a self,
                _r: GetRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>>
            {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                _r: ProbeRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
                Box::pin(async { panic!("probe exploded") })
            }
        }

        let host = StableRemoteProvider::new(
            make_dyn_plugin_provider("fault", Arc::new(Boomer)),
            "boomer",
        )
        .expect("load");
        let ct = StdCancellationToken::new();
        let msg = match futures::executor::block_on(host.probe(
            ProbeRequest {
                request_id: String::new(),
                package: PkgBuf::from("p"),
            },
            &ct,
        )) {
            Ok(_) => panic!("panic must surface as an error, not success"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            msg.contains(
                "plugin `fault` panicked in provider `fault.boomer` during probe(p): probe exploded \
                 (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)"
            ),
            "names the plugin, the provider, method + key, the payload \
             and how to log where it panicked: {msg}"
        );
    }

    // Abort-on-drop: dropping the seam wrapper without a cooperative cancel is
    // the only stop signal for entry points with no CancelRegistry wiring — the
    // spawned guest body must provably stop, not leak on the plugin runtime.
    #[test]
    fn dropped_seam_future_aborts_the_spawned_body() {
        use hplugin_stabby::abi::StableProviderDyn;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        struct Hanger {
            started: Arc<AtomicBool>,
            stopped: Arc<AtomicBool>,
        }
        impl Provider for Hanger {
            stub_provider_boilerplate!("hanger");
            fn get<'a>(
                &'a self,
                _r: GetRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>>
            {
                Box::pin(async { Err(GetError::NotFound) })
            }
            fn probe<'a>(
                &'a self,
                _r: ProbeRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
                let started = Arc::clone(&self.started);
                let stopped = Arc::clone(&self.stopped);
                Box::pin(async move {
                    // Dropped only when this future is dropped — i.e. when the
                    // spawned task is aborted (it never completes on its own).
                    let _guard = SetOnDrop(stopped);
                    started.store(true, Ordering::SeqCst);
                    futures::future::pending::<()>().await;
                    Ok(ProbeResponse { states: vec![] })
                })
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let dynp = make_dyn_provider(Arc::new(Hanger {
            started: Arc::clone(&started),
            stopped: Arc::clone(&stopped),
        }) as Arc<dyn Provider>);

        let req = pb::ProbeRequest {
            request_id: Some(String::new()),
            package: Some("p".into()),
            ..Default::default()
        }
        .encode_to_vec();
        let fut = dynp.invoke(pb::ProviderMethod::Probe as u32, SVec::from(req.as_slice()));

        // Eager start: the body begins without the wrapper ever being polled.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "spawned body never started");
            std::thread::sleep(Duration::from_millis(5));
        }

        // Host abandons the call: drop without polling to completion.
        drop(fut);

        while !stopped.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "spawned body still running after the wrapper was dropped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // Abort-on-drop holds for a driver's `parse` too: the body runs in the one
    // task `spawn_seam` started, so dropping the wrapper stops the driver's
    // future (and releases its cancel-registry entry), rather than leaving it
    // running in a second task nobody holds.
    #[test]
    fn dropped_parse_future_aborts_the_driver() {
        use hcore::hasync::Cancellable;
        use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
        use hplugin_stabby::abi::StableManagedDriverDyn;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        struct SetOnDrop(Arc<AtomicBool>);
        impl Drop for SetOnDrop {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        struct HangingParse {
            started: Arc<AtomicBool>,
            stopped: Arc<AtomicBool>,
        }
        #[async_trait::async_trait]
        impl ManagedDriver for HangingParse {
            fn config(
                &self,
                _r: hplugin::driver::ConfigRequest,
            ) -> Result<hplugin::driver::ConfigResponse> {
                Ok(hplugin::driver::ConfigResponse {
                    name: "hang".into(),
                })
            }
            fn schema(&self) -> hplugin::driver::DriverSchema {
                hplugin::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                _r: hplugin::driver::ParseRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ParseResponse> {
                // Dropped only when this future is dropped: it never completes.
                let _guard = SetOnDrop(Arc::clone(&self.stopped));
                self.started.store(true, Ordering::SeqCst);
                futures::future::pending::<()>().await;
                anyhow::bail!("unreachable")
            }
            async fn apply_transitive(
                &self,
                _r: hplugin::driver::ApplyTransitiveRequest,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
                anyhow::bail!("unused")
            }
            async fn run<'a, 'io>(
                &self,
                _r: ManagedRunRequest<'a, 'io>,
                _c: &(dyn Cancellable + Send + Sync),
            ) -> Result<ManagedRunResponse> {
                anyhow::bail!("unused")
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let dynd = make_dyn_managed_driver(Arc::new(HangingParse {
            started: Arc::clone(&started),
            stopped: Arc::clone(&stopped),
        }) as Arc<dyn ManagedDriver>);

        let req = pb::ParseRequest {
            request_id: Some("r".into()),
            target_spec: pb::TargetSpec {
                addr: wire_target().addr,
                driver: Some("hang".into()),
                ..Default::default()
            }
            .into(),
            ..Default::default()
        }
        .encode_to_vec();
        let fut = dynd.invoke(pb::DriverMethod::Parse as u32, SVec::from(req.as_slice()));

        let deadline = Instant::now() + Duration::from_secs(10);
        while !started.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "parse never started");
            std::thread::sleep(Duration::from_millis(5));
        }

        drop(fut);

        while !stopped.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "the driver's parse still running after the wrapper was dropped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A managed driver whose `parse` and `apply_transitive` touch tokio (a
    /// timer) before answering — or panic, when `.0` is set. `run` is unused.
    struct TokioTouchingDriver(bool);

    #[async_trait::async_trait]
    impl ManagedDriver for TokioTouchingDriver {
        fn config(
            &self,
            _r: hplugin::driver::ConfigRequest,
        ) -> Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "tokiodrv".into(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _r: hplugin::driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ParseResponse> {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            assert!(!self.0, "parse exploded");
            Ok(hplugin::driver::ParseResponse {
                target_def: convert::target_def_from_pb(wire_target())?,
            })
        }
        async fn apply_transitive(
            &self,
            r: hplugin::driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hplugin::driver::ApplyTransitiveResponse> {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            Ok(hplugin::driver::ApplyTransitiveResponse {
                target_def: r.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _r: ManagedRunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<hdriver_support::driver_managed::ManagedRunResponse> {
            anyhow::bail!("unused")
        }
    }

    /// The host side of a [`TokioTouchingDriver`], reached through the real seam.
    fn tokio_touching_host(panics: bool) -> hplugin_stabby::load_stable::StableRemoteManagedDriver {
        let dynd = make_dyn_managed_driver(
            Arc::new(TokioTouchingDriver(panics)) as Arc<dyn ManagedDriver>
        );
        hplugin_stabby::load_stable::StableRemoteManagedDriver::new(dynd, "tokiodrv").expect("load")
    }

    fn parse_request() -> hplugin::driver::ParseRequest {
        hplugin::driver::ParseRequest {
            request_id: "r".into(),
            target_spec: Arc::new(hplugin::provider::TargetSpec {
                addr: hmodel::htaddr::Addr::new(PkgBuf::from("p"), "t".into(), Default::default()),
                driver: "tokiodrv".into(),
                ..Default::default()
            }),
        }
    }

    // A driver's `parse` that touches tokio works when the host polls it from a
    // plain `block_on`, with no plugin reactor current on the calling thread:
    // the body runs in the seam task on the plugin's own runtime. Off it, the
    // timer panics ("there is no reactor running") — in a real cdylib, inside
    // the extern shim, aborting the process. A driver that probes its toolchain
    // to build the cache key shells out from `parse`.
    #[test]
    fn a_driver_parse_touching_tokio_runs_on_the_seam() {
        let host = tokio_touching_host(false);
        let ct = StdCancellationToken::new();
        let resp = futures::executor::block_on(host.parse(parse_request(), &ct))
            .expect("a tokio-touching parse answers");
        assert_eq!(resp.target_def.addr.name, "t");
    }

    // The same for `apply_transitive`, the other driver call made before `run`.
    #[test]
    fn a_driver_apply_transitive_touching_tokio_runs_on_the_seam() {
        let host = tokio_touching_host(false);
        let ct = StdCancellationToken::new();
        let req = hplugin::driver::ApplyTransitiveRequest {
            request_id: "r".into(),
            target_def: convert::target_def_from_pb(wire_target()).expect("def"),
            sandbox: Default::default(),
        };
        let resp = futures::executor::block_on(host.apply_transitive(req, &ct))
            .expect("a tokio-touching apply_transitive answers");
        assert_eq!(resp.target_def.addr.name, "t");
    }

    // A panicking `parse` surfaces as the seam's usual error — plugin name,
    // method, the target's addr and the payload — never an unwind through the
    // extern shim, and never the opaque "plugin task dropped before completing"
    // the second spawn used to report.
    #[test]
    fn a_panicking_driver_parse_is_contained_as_error() {
        let host = tokio_touching_host(true);
        let ct = StdCancellationToken::new();
        let msg = match futures::executor::block_on(host.parse(parse_request(), &ct)) {
            Ok(_) => panic!("a panic must surface as an error, not success"),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            msg.contains("driver `tokiodrv` panicked during parse(//p:t)"),
            "names the driver, method and addr: {msg}"
        );
        assert!(msg.contains("parse exploded"), "carries the payload: {msg}");
    }

    // Pre-cancel race loop: a cancel issued through the extern cancel path may
    // arrive before the (eagerly spawned) body reaches CancelRegistry::enter.
    // The registry parks it in `precancelled` and applies it at enter — the
    // cancel must never be lost, whichever side wins the race.
    #[test]
    fn precancel_racing_the_spawn_is_never_lost() {
        use hplugin_stabby::abi::{StableCancelDyn, StableProviderDyn};
        use std::time::Duration;

        struct CancelWait;
        impl Provider for CancelWait {
            stub_provider_boilerplate!("cancelwait");
            fn get<'a>(
                &'a self,
                _r: GetRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>>
            {
                Box::pin(async { Err(GetError::NotFound) })
            }
            // Returns only once the token this call was handed trips.
            fn probe<'a>(
                &'a self,
                _r: ProbeRequest,
                ct: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
                Box::pin(async move {
                    ct.cancelled().await;
                    Ok(ProbeResponse { states: vec![] })
                })
            }
        }

        let dynp = make_dyn_provider(Arc::new(CancelWait) as Arc<dyn Provider>);
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");

        for i in 0..100 {
            let id = format!("rq-{i}");
            let req = pb::ProbeRequest {
                request_id: Some(id.clone()),
                package: Some("p".into()),
                ..Default::default()
            }
            .encode_to_vec();
            // Spawn (eager) ...
            let fut = dynp.invoke(pb::ProviderMethod::Probe as u32, SVec::from(req.as_slice()));
            // ... and race the cancel against the body reaching `enter`.
            dynp.cancel(id.into());
            rt.block_on(async {
                tokio::time::timeout(Duration::from_secs(10), fut)
                    .await
                    .unwrap_or_else(|_| panic!("cancel lost on iteration {i}: probe never woke"));
            });
        }
    }

    // Reentrancy through the seam: a provider `get` whose body calls the host
    // executor's `result`, whose resolution issues a SECOND provider `get` —
    // a second spawn into the same plugin runtime while the first body is
    // parked on the callback. Must complete, not deadlock. (Also exercises the
    // host-side mirror: the executor body is spawned onto the host runtime
    // captured at wrap() time, not run inline on a guest worker.)
    #[test]
    fn nested_seam_get_completes_without_deadlock() {
        use hmodel::htaddr::Addr;
        use hplugin::provider::{NoopExecutor, ProviderExecutor};
        use hplugin_stabby::load_stable::StableRemoteProvider;
        use std::sync::OnceLock;
        use std::time::Duration;

        struct Nester;
        impl Provider for Nester {
            stub_provider_boilerplate!("nester");
            fn probe<'a>(
                &'a self,
                _r: ProbeRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, Result<ProbeResponse>> {
                Box::pin(async { Ok(ProbeResponse { states: vec![] }) })
            }
            fn get<'a>(
                &'a self,
                req: GetRequest,
                _c: &'a (dyn Cancellable + Send + Sync),
            ) -> futures::future::BoxFuture<'a, std::result::Result<GetResponse, GetError>>
            {
                Box::pin(async move {
                    if req.addr.name != "top" {
                        return Err(GetError::NotFound);
                    }
                    let dep = Addr::new(PkgBuf::from("p"), "dep".into(), Default::default());
                    match req.executor.result(&dep).await {
                        // The nested chain completed; surface a recognizable
                        // marker instead of fabricating a TargetSpec.
                        Ok(_) => Err(GetError::Other(anyhow::anyhow!("nested-complete"))),
                        Err(e) => Err(GetError::Other(e.context("nested result failed"))),
                    }
                })
            }
        }

        /// Host-side executor whose `result` resolves by issuing a second `get`
        /// through the real seam.
        struct NestedExec {
            host: OnceLock<StableRemoteProvider>,
        }
        impl ProviderExecutor for NestedExec {
            fn result<'a>(
                &'a self,
                addr: &'a Addr,
            ) -> futures::future::BoxFuture<'a, Result<Arc<hplugin::eresult::EResult>>>
            {
                Box::pin(async move {
                    let host = self.host.get().expect("host handle wired");
                    let ct = StdCancellationToken::new();
                    let req = GetRequest {
                        request_id: String::new(),
                        addr: addr.clone(),
                        states: vec![],
                        executor: Arc::new(NoopExecutor),
                    };
                    match host.get(req, &ct).await {
                        Err(GetError::NotFound) => Ok(Arc::new(hplugin::eresult::EResult {
                            artifacts: vec![],
                            support_artifacts: vec![],
                            artifacts_meta: vec![],
                        })),
                        Ok(_) => anyhow::bail!("dep get unexpectedly found a spec"),
                        Err(GetError::Other(e)) => Err(e.context("nested dep get")),
                    }
                })
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> futures::future::BoxFuture<'a, Result<Vec<Addr>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
        }

        let host = StableRemoteProvider::new(
            make_dyn_provider(Arc::new(Nester) as Arc<dyn Provider>),
            "nester",
        )
        .expect("load");
        let exec = Arc::new(NestedExec {
            host: OnceLock::new(),
        });
        exec.host
            .set(host.clone())
            .unwrap_or_else(|_| panic!("set host"));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let out = rt
            .block_on(async {
                let ct = StdCancellationToken::new();
                tokio::time::timeout(
                    Duration::from_secs(30),
                    host.get(
                        GetRequest {
                            request_id: "rq-top".into(),
                            addr: Addr::new(PkgBuf::from("p"), "top".into(), Default::default()),
                            states: vec![],
                            executor: exec.clone() as Arc<dyn ProviderExecutor>,
                        },
                        &ct,
                    ),
                )
                .await
            })
            .expect("deadlock: nested seam get did not complete");
        match out {
            Err(GetError::Other(e)) => {
                let msg = format!("{e:#}");
                assert!(
                    msg.contains("nested-complete"),
                    "nested chain must have completed: {msg}"
                );
            }
            Err(GetError::NotFound) => panic!("top get must run the nested body"),
            Ok(_) => panic!("top get returns the marker error"),
        }
    }
}
