//! Host adapter: expose the engine's [`ProviderExecutor`] over the stable ABI so
//! a loaded plugin can call back via direct stabby vtable dispatch.

use crate::abi::{
    DynArtifact, DynExecutor, DynFunctionRegistry, DynLogSink, DynRead, DynRunnerHost,
    DynSupervisor, NoteDepOutcome, QueryOutcome, ResultOutcome, StableAddr, StableArtifactContent,
    StableExecutor, StableFunctionRegistry, StableLogSink, StableRead, StableRunnerHost,
    StableSupervisor, StatesOutcome,
};
use crate::seam::{encode_svec, panic_text};
use crate::vtable::dynify;
use anyhow::Context;
use hcore::hartifactcontent::Content;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::function::{FnArgs, FnCallContext, FunctionSlot};
use hplugin::provider::ProviderExecutor;
use plugin_abi::pb::frame::Body;
use plugin_abi::{convert, error_body, pb};
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::string::String as SString;
use stabby::vec::Vec as SVec;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

/// Chunk size for streaming an artifact across the seam — bounds peak memory per
/// in-flight read regardless of artifact size.
const READ_CHUNK: usize = 64 * 1024;

/// Host-side streaming reader: pulls ≤`READ_CHUNK` bytes from the artifact's
/// `Content` reader on each `read_chunk`, returning an empty `SVec` at EOF.
/// `RefCell` because the ABI method is `&self` (vtable dispatch); the reader is
/// consumed on one thread. The scratch `buf` is allocated once per reader and
/// reused across chunks (incl. the EOF read), not re-allocated per call.
struct HostRead {
    inner: std::cell::RefCell<Box<dyn Read>>,
    buf: std::cell::RefCell<Vec<u8>>,
}

impl StableRead for HostRead {
    extern "C" fn read_chunk(&self) -> SVec<u8> {
        let mut inner = self.inner.borrow_mut();
        let mut buf = self.buf.borrow_mut();
        // Read a single chunk into the reused buffer; partial reads are fine
        // (the guest loops until EOF). Only the `n` read bytes are copied out.
        match inner.read(&mut buf) {
            Ok(0) | Err(_) => SVec::new(),
            Ok(n) => SVec::from(buf.get(..n).unwrap_or_default()),
        }
    }
}

/// Host-side artifact handle. Owns the `Arc<dyn Content>` (keeping its cache
/// read-guard alive while the guest streams) and opens a fresh reader on demand.
struct HostArtifactContent {
    content: Arc<dyn Content>,
}

impl StableArtifactContent for HostArtifactContent {
    extern "C" fn open(&self) -> DynRead {
        // A reader that errors immediately yields empty (EOF) chunks — the guest
        // then sees a truncated/empty stream rather than a hang.
        let inner: Box<dyn Read> = self
            .content
            .reader()
            .unwrap_or_else(|_| Box::new(std::io::empty()));
        dynify(stabby::boxed::Box::new(HostRead {
            inner: std::cell::RefCell::new(inner),
            buf: std::cell::RefCell::new(vec![0u8; READ_CHUNK]),
        }))
    }

    extern "C" fn hashout(&self) -> SString {
        self.content.hashout().unwrap_or_default().into()
    }

    extern "C" fn byte_size(&self) -> u64 {
        self.content.byte_size().unwrap_or(u64::MAX)
    }

    extern "C" fn path(&self) -> SString {
        // Non-empty only when the content is a real on-disk file (e.g. cache
        // artifact); the guest then reads it directly instead of streaming.
        //
        // `to_str`, not `to_string_lossy`: the guest opens whatever it is handed
        // and does NOT fall back to the stream on failure, so a path mangled by
        // U+FFFD substitution is a hard read error where streaming would have
        // worked. A non-UTF-8 cache path (reachable on Linux, where the cache
        // root derives from an arbitrary `PathBuf`; APFS rejects invalid UTF-8)
        // therefore reports "not file-backed" and takes the slower-but-correct
        // route. `SString` is UTF-8, so carrying the raw bytes would mean an ABI
        // change — not worth it for a case whose only cost is a stream.
        match self.content.file_path().as_deref().and_then(Path::to_str) {
            Some(p) => SString::from(p),
            None => SString::new(),
        }
    }
}

/// Host-side log sink handed to a loaded plugin. A cdylib statically links its
/// OWN `tracing`, whose global subscriber is never set, so a plugin's
/// `tracing::*` events would be dropped on the floor. The plugin installs a
/// subscriber that funnels every event here; this re-emits it on the *host's*
/// `tracing`, so plugin logs land in the host's output like any other span.
/// `level` is the `tracing::Level` as `1=ERROR .. 5=TRACE`; `target` carries the
/// plugin's module path, which the event keeps on the host (see `hostlog`).
pub struct HostLogSink;

pub use crate::hostlog::set_plugin_log_filter;

impl HostLogSink {
    /// Wrap as an ABI-stable [`DynLogSink`] to pass over the seam.
    pub fn wrap() -> DynLogSink {
        dynify(stabby::boxed::Box::new(HostLogSink))
    }
}

impl StableLogSink for HostLogSink {
    extern "C" fn log(&self, level: u8, target: SString, message: SString) {
        let level = match level {
            1 => tracing::Level::ERROR,
            2 => tracing::Level::WARN,
            3 => tracing::Level::INFO,
            4 => tracing::Level::DEBUG,
            _ => tracing::Level::TRACE,
        };
        // Under the plugin's own target, so `HEPH_LOG=<crate>=debug` reaches a
        // crate linked into the plugin exactly as it would one linked into heph.
        crate::hostlog::emit(level, target.as_str(), message.as_str());
    }
}

/// Host-side process-supervisor handle handed to a loaded plugin. Forwards onto
/// the host's tracker — the one that owns the socket to the sidecar — so children
/// a plugin spawns are reaped like any host-spawned child. See [`StableSupervisor`].
pub struct HostSupervisor;

impl HostSupervisor {
    /// Wrap as an ABI-stable [`DynSupervisor`] to pass over the seam.
    pub fn wrap() -> DynSupervisor {
        dynify(stabby::boxed::Box::new(HostSupervisor))
    }
}

/// Encode a supervisor call's outcome for the seam: empty on success, else the
/// full error chain.
fn sup_result(r: anyhow::Result<()>) -> SString {
    match r {
        Ok(()) => SString::new(),
        Err(e) => SString::from(format!("{e:#}").as_str()),
    }
}

impl StableSupervisor for HostSupervisor {
    extern "C" fn track(&self, pgid: i32) -> SString {
        sup_result(hproc::process_supervisor::tracker().track(pgid))
    }

    extern "C" fn untrack(&self, pgid: i32) -> SString {
        sup_result(hproc::process_supervisor::tracker().untrack(pgid))
    }

    extern "C" fn register_fuse_root(&self, root: SString) -> SString {
        sup_result(
            hproc::process_supervisor::tracker()
                .register_fuse_root(std::path::PathBuf::from(root.to_string())),
        )
    }
}

/// Encode a unary `pb::Frame` reply carrying `body`.
fn frame_bytes(body: Body) -> SVec<u8> {
    encode_svec(&plugin_abi::frame(body))
}

/// A `CallRegisteredRequest`, decoded. Every addressing field is required —
/// a defaulted `""` plugin or root would resolve some other function, or the
/// right one against the host's cwd. `accepts_declarations` reads absent as
/// `false`: an older plugin cannot carry declarations, and a declaring function
/// then fails rather than dropping them.
struct RegisteredCall {
    plugin: String,
    name: String,
    pkg: String,
    root: std::path::PathBuf,
    args: FnArgs,
    accepts_declarations: bool,
}

impl RegisteredCall {
    fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        use convert::required;
        let req = plugin_abi::decode::<pb::CallRegisteredRequest>(bytes)
            .context("decoding CallRegisteredRequest")?;
        let plugin = required(req.plugin, "CallRegisteredRequest.plugin")?;
        let name = required(req.name, "CallRegisteredRequest.name")?;
        let args = convert::fn_args_from_pb(req.positional, req.named)
            .with_context(|| format!("the arguments of `heph.{plugin}.{name}`"))?;
        Ok(Self {
            pkg: required(req.pkg, "CallRegisteredRequest.pkg")?,
            root: required(req.root, "CallRegisteredRequest.root")?.into(),
            accepts_declarations: req.accepts_declarations.unwrap_or(false),
            args,
            plugin,
            name,
        })
    }
}

/// The host-side mirror of the guest's spawn-at-the-seam shape.
///
/// A `DynFuture` a host callback returns is polled by a *guest* runtime worker
/// (the plugin body that awaits it runs on the plugin's own runtime). Running
/// the callback body inline in that poll would execute engine futures — which
/// touch the host reactor and timer wheel — on a thread with no host runtime
/// context, which panics ("there is no reactor running") and then aborts at the
/// extern seam. So the body is spawned onto the host runtime handed in at
/// `wrap()` time, and the returned future only awaits the `JoinHandle`
/// (runtime-free to poll). Symmetric with `plugin-sdk::serve`.
///
/// The two constructors make the mode an explicit caller decision rather than
/// a silent runtime probe: [`SeamSpawn::on`] for production (the caller passes
/// the runtime it is on), [`SeamSpawn::inline`] for runtime-less in-process
/// harnesses (`futures::executor`-driven tests), where the caller drives the
/// future itself and there is no host reactor to protect.
struct SeamSpawn {
    handle: Option<tokio::runtime::Handle>,
    /// Span re-entered by the spawned body so engine logs from plugin
    /// callbacks keep their tracing context.
    span: tracing::Span,
}

impl SeamSpawn {
    /// Spawn callback bodies on `handle`, instrumented with `span`.
    fn on(handle: tokio::runtime::Handle, span: tracing::Span) -> Self {
        Self {
            handle: Some(handle),
            span,
        }
    }

    /// Run callback bodies inline on the polling thread. Only sound where the
    /// caller drives the future itself (in-process test harnesses).
    fn inline(span: tracing::Span) -> Self {
        Self { handle: None, span }
    }
}

/// Abort-on-drop await of a host-side callback task: dropping the wrapper
/// (the guest abandoned the call — e.g. its own seam task was aborted) stops
/// the spawned body instead of leaking it.
///
/// This future is polled by a *guest* worker, so the completion wake (host
/// task → guest worker) crosses the stabby waker seam — plain waker
/// forwarding, which is trusted: the dropped-wake hazard this wrapper used to
/// insure with `hcore::blocking::Backstop` failed to reproduce across ~40M
/// wakes (docs/CONCURRENCY_MEASUREMENTS.md §2), and that registry no longer
/// exists.
struct HostTask<T> {
    handle: tokio::task::JoinHandle<T>,
}

impl<T> std::future::Future for HostTask<T> {
    type Output = Result<T, tokio::task::JoinError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        std::pin::Pin::new(&mut self.get_mut().handle).poll(cx)
    }
}

impl<T> Drop for HostTask<T> {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

impl SeamSpawn {
    /// Run `fut` (a host callback body) to a future safe to hand across the
    /// seam: spawned on the runtime this wrapper was constructed with, inline
    /// otherwise. A panicking body maps to `mk_err` (host-side bug, surfaced to
    /// the guest as an error) — never an unwind out of the wrapper's poll,
    /// which runs inside the extern shim. `key` names the call in that error,
    /// and is formatted only then.
    async fn run<T, F>(
        &self,
        method: &'static str,
        key: impl std::fmt::Display + Send,
        fut: F,
        mk_err: fn(String) -> T,
    ) -> T
    where
        F: std::future::Future<Output = T> + Send + 'static,
        T: Send + 'static,
    {
        use tracing::Instrument;
        let Some(handle) = &self.handle else {
            return fut.instrument(self.span.clone()).await;
        };
        let task = HostTask {
            handle: hcore::hmemoizer::spawn_on_with_cycle_ctx(
                handle,
                fut.instrument(self.span.clone()),
            ),
        };
        match task.await {
            Ok(v) => v,
            Err(e) if e.is_panic() => {
                let payload = e.into_panic();
                mk_err(format!(
                    "host callback {method}({key}) panicked: {}",
                    panic_text(payload.as_ref())
                ))
            }
            Err(_) => mk_err(format!(
                "host callback {method}({key}) aborted: host runtime shut down"
            )),
        }
    }
}

/// The engine's function registry, handed to one plugin instance's create entry
/// as a [`DynFunctionRegistry`] so its functions can call any other plugin's.
///
/// It holds the engine's [`FunctionSlot`], not a registry: the slot is resolved
/// on each call (an error before the engine seals it), and holds the registry
/// weakly, so this handle — which lives inside the plugin — keeps no registry
/// and no plugin alive. One per instance: a second engine in the same process
/// gets its own slot, and so its own functions.
pub struct HostFunctionRegistry {
    slot: Arc<FunctionSlot>,
    seam: SeamSpawn,
}

impl HostFunctionRegistry {
    /// The span callback bodies run under. Purpose-made rather than
    /// `Span::current()`: the handle is built once per plugin load, so capturing
    /// the ambient span would attribute every later call to whichever request
    /// happened to load it — and pin that span for the process lifetime.
    fn span() -> tracing::Span {
        tracing::info_span!("plugin_functions")
    }

    /// Wrap the engine's slot as an ABI-stable [`DynFunctionRegistry`],
    /// spawning callback bodies on `handle` (the engine's runtime) — see
    /// [`SeamSpawn`].
    pub fn wrap(slot: Arc<FunctionSlot>, handle: tokio::runtime::Handle) -> DynFunctionRegistry {
        dynify(stabby::boxed::Box::new(HostFunctionRegistry {
            slot,
            seam: SeamSpawn::on(handle, Self::span()),
        }))
    }

    /// Runtime-less variant for in-process test harnesses: callback bodies run
    /// inline on the polling thread, which is the caller's own driver.
    pub fn wrap_inline(slot: Arc<FunctionSlot>) -> DynFunctionRegistry {
        dynify(stabby::boxed::Box::new(HostFunctionRegistry {
            slot,
            seam: SeamSpawn::inline(Self::span()),
        }))
    }
}

impl StableFunctionRegistry for HostFunctionRegistry {
    extern "C" fn call_registered<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let req = match RegisteredCall::decode(&req[..]) {
            Ok(r) => r,
            Err(e) => {
                let body = frame_bytes(error_body(format!("call_registered decode: {e:#}")));
                return dynify(stabby::boxed::Box::new(async move { body }));
            }
        };
        let key = format!("{}.{}", req.plugin, req.name);
        let slot = Arc::clone(&self.slot);
        let fut = async move {
            let registry = match slot.get() {
                Ok(r) => r,
                Err(e) => {
                    return frame_bytes(error_body(format!(
                        "calling `heph.{}.{}` from a plugin: {e:#}",
                        req.plugin, req.name
                    )));
                }
            };
            let rf = match registry.resolve(&req.plugin, &req.name) {
                Ok(rf) => rf.clone(),
                Err(e) => {
                    return frame_bytes(error_body(format!(
                        "calling `heph.{}.{}` from a plugin: {e:#}",
                        req.plugin, req.name
                    )));
                }
            };
            // Released before the call: a function holding the registry across
            // its own await would keep it alive past its engine.
            drop(registry);
            let ctx = FnCallContext {
                pkg: &req.pkg,
                root: Path::new(&req.root),
            };
            // A plugin called this host function. Its declarations ride back in
            // the reply when the calling plugin says it carries them; otherwise
            // they are an error, not a drop.
            let accepts = req.accepts_declarations;
            let res = match rf.func.call(&ctx, req.args).await {
                Ok(o) => {
                    tracing::debug!(
                        plugin = %req.plugin,
                        function = %req.name,
                        pkg = %req.pkg,
                        declarations = o.targets().len() + o.states().len(),
                        "host function answered a plugin"
                    );
                    // Only the refusal path errors here, and there the old side
                    // is the plugin that called in.
                    convert::call_function_response(o, accepts).with_context(|| {
                        format!(
                            "host function `{}.{}`: the calling plugin does not carry \
                             declarations (built against plugin ABI older than 0.15.0) \
                             — rebuild the plugin",
                            req.plugin, req.name
                        )
                    })
                }
                Err(e) => Err(e).with_context(|| {
                    format!(
                        "host function `{}.{}` called from a plugin",
                        req.plugin, req.name
                    )
                }),
            };
            match res {
                Ok(resp) => frame_bytes(Body::from(resp)),
                // Typed when it is a cancel or a cycle, like an executor
                // callback's (`CallbackFailure`).
                Err(e) => frame_bytes(Body::from(convert::error_to_pb_classified(&e))),
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "call_registered",
            key,
            fut,
            |m| frame_bytes(error_body(m)),
        )))
    }
}

/// The host end of the exec-runner seam, handed to a plugin as a
/// [`DynRunnerHost`].
///
/// It carries no state of its own: the registry it answers from is the one the
/// engine installed in *this* component, reached by request id. The plugin's
/// copy is empty, which is the whole reason this handle exists.
pub struct HostRunnerHost {
    seam: SeamSpawn,
}

impl HostRunnerHost {
    /// Wrap as an ABI-stable [`DynRunnerHost`], running `prepare` bodies on
    /// `handle` rather than on the guest worker that polls them.
    pub fn wrap(handle: tokio::runtime::Handle) -> DynRunnerHost {
        dynify(stabby::boxed::Box::new(HostRunnerHost {
            seam: SeamSpawn::on(handle, tracing::Span::current()),
        }))
    }

    /// Run `prepare` bodies inline on the polling thread. For the in-process
    /// harnesses that drive futures themselves and have no tokio runtime — the
    /// same fork [`wrap_executor`](crate::load_stable) makes, for the same
    /// reason.
    pub fn wrap_inline() -> DynRunnerHost {
        dynify(stabby::boxed::Box::new(HostRunnerHost {
            seam: SeamSpawn::inline(tracing::Span::current()),
        }))
    }
}

impl StableRunnerHost for HostRunnerHost {
    extern "C" fn prepare<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let bytes = req.to_vec();
        let fut = async move {
            let reply = match run_prepare(bytes).await {
                Ok(outcome) => hexecrunner::wire::PrepareReply::ok(outcome),
                Err(e) => hexecrunner::wire::PrepareReply::Err(format!("{e:#}")),
            };
            SVec::from(reply.encode().as_slice())
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "prepare_runner",
            "",
            fut,
            |m| SVec::from(hexecrunner::wire::PrepareReply::Err(m).encode().as_slice()),
        )))
    }
}

/// Decode, resolve against this component's registry, and hand back the
/// rewritten spec.
///
/// Cancellation is deliberately not forwarded across the seam. The guest holds
/// the only handle to this future, so abandoning the call drops it and
/// `HostTask` aborts the spawned body — which is the same effect a token would
/// have had, without a second cancellation path to keep in sync.
async fn run_prepare(bytes: Vec<u8>) -> anyhow::Result<hexecrunner::PrepareOutcome> {
    let req = hexecrunner::wire::PrepareRequest::decode(&bytes)?;
    let addr = hmodel::htaddr::parse_addr(&req.addr)
        .map_err(|e| anyhow::anyhow!("exec-runner seam: bad runner address {:?}: {e}", req.addr))?;
    let ctoken = hcore::hasync::StdCancellationToken::new();
    hexecrunner::prepare_for_plugin(&req.request_id, &addr, req.rewrite, req.tty, &ctoken).await
}

/// Wraps the per-request engine executor; handed to the plugin as a [`DynExecutor`].
pub struct HostExecutor {
    inner: Arc<dyn ProviderExecutor>,
    seam: SeamSpawn,
}

impl HostExecutor {
    /// Wrap a per-request engine executor as an ABI-stable [`DynExecutor`],
    /// spawning callback bodies on `handle` (instrumented with the caller's
    /// current span) so they run on the host runtime, not on the guest worker
    /// polling them — see [`SeamSpawn`].
    pub fn wrap(inner: Arc<dyn ProviderExecutor>, handle: tokio::runtime::Handle) -> DynExecutor {
        dynify(stabby::boxed::Box::new(HostExecutor {
            inner,
            seam: SeamSpawn::on(handle, tracing::Span::current()),
        }))
    }

    /// Runtime-less variant for in-process test harnesses: callback bodies run
    /// inline on the polling thread, which is the caller's own driver.
    pub fn wrap_inline(inner: Arc<dyn ProviderExecutor>) -> DynExecutor {
        dynify(stabby::boxed::Box::new(HostExecutor {
            inner,
            seam: SeamSpawn::inline(tracing::Span::current()),
        }))
    }
}

impl StableExecutor for HostExecutor {
    extern "C" fn note_dep(&self, addr: StableAddr) -> NoteDepOutcome {
        let parsed = Addr::from(&addr);
        // The engine's note_dep is a synchronous DepDag insert wrapped in a
        // ready future; drive it to completion without boxing a stabby future.
        match futures::executor::block_on(self.inner.note_dep(&parsed)) {
            Ok(()) => NoteDepOutcome {
                ok: true,
                cycle: false,
                cancelled: false,
                message: SString::new(),
                cycle_path: SVec::new(),
                context: SString::new(),
            },
            Err(e) => {
                let f = CallbackFailure::of(&e);
                NoteDepOutcome {
                    ok: false,
                    cycle: f.cycle,
                    cancelled: f.cancelled,
                    message: f.message,
                    cycle_path: f.cycle_path,
                    context: f.context,
                }
            }
        }
    }

    extern "C" fn result<'a>(&'a self, addr: StableAddr) -> DynFuture<'a, ResultOutcome> {
        let parsed = Addr::from(&addr);
        // An `Addr` clone is a refcount bump; its text is needed only if the
        // callback panics.
        let key = parsed.clone();
        let inner = Arc::clone(&self.inner);
        let fut = async move {
            match inner.result(&parsed).await {
                Ok(eres) => {
                    // Hand each artifact across as a lazy streaming handle — the
                    // Arc<dyn Content> moves into the handle (keeping its cache
                    // read-guard alive), and bytes are pulled chunk-by-chunk by the
                    // guest. Nothing is buffered whole here.
                    let mut artifacts: SVec<DynArtifact> = SVec::new();
                    for art in eres.artifacts.iter() {
                        let handle: DynArtifact =
                            dynify(stabby::boxed::Box::new(HostArtifactContent {
                                content: Arc::clone(art),
                            }));
                        artifacts.push(handle);
                    }
                    ResultOutcome {
                        ok: true,
                        cycle: false,
                        cancelled: false,
                        message: SString::new(),
                        cycle_path: SVec::new(),
                        context: SString::new(),
                        artifacts,
                    }
                }
                Err(e) => {
                    let f = CallbackFailure::of(&e);
                    ResultOutcome {
                        ok: false,
                        cycle: f.cycle,
                        cancelled: f.cancelled,
                        message: f.message,
                        cycle_path: f.cycle_path,
                        context: f.context,
                        artifacts: SVec::new(),
                    }
                }
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "result",
            key,
            fut,
            |m| ResultOutcome {
                ok: false,
                cycle: false,
                cancelled: false,
                message: m.into(),
                cycle_path: SVec::new(),
                context: SString::new(),
                artifacts: SVec::new(),
            },
        )))
    }

    extern "C" fn query<'a>(
        &'a self,
        matcher_pb: SVec<u8>,
        extra_skip: SVec<SString>,
    ) -> DynFuture<'a, QueryOutcome> {
        let inner = Arc::clone(&self.inner);
        let fut = async move {
            let matcher = match plugin_abi::decode::<plugin_abi::pb::Matcher>(&matcher_pb[..])
                .map_err(anyhow::Error::from)
                .and_then(plugin_abi::convert::matcher_from_pb)
            {
                Ok(m) => m,
                Err(e) => {
                    return QueryOutcome {
                        ok: false,
                        cycle: false,
                        cancelled: false,
                        message: format!("matcher decode: {e:#}").into(),
                        cycle_path: SVec::new(),
                        context: SString::new(),
                        addrs: SVec::new(),
                    };
                }
            };
            let skip: Vec<String> = extra_skip.iter().map(|s| s.to_string()).collect();
            match inner.query(&matcher, &skip).await {
                Ok(addrs) => QueryOutcome {
                    ok: true,
                    cycle: false,
                    cancelled: false,
                    message: SString::new(),
                    cycle_path: SVec::new(),
                    context: SString::new(),
                    addrs: addrs.iter().map(|a| a.to_string().into()).collect(),
                },
                Err(e) => {
                    let f = CallbackFailure::of(&e);
                    QueryOutcome {
                        ok: false,
                        cycle: f.cycle,
                        cancelled: f.cancelled,
                        message: f.message,
                        cycle_path: f.cycle_path,
                        context: f.context,
                        addrs: SVec::new(),
                    }
                }
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "query",
            "",
            fut,
            |m| QueryOutcome {
                ok: false,
                cycle: false,
                cancelled: false,
                message: m.into(),
                cycle_path: SVec::new(),
                context: SString::new(),
                addrs: SVec::new(),
            },
        )))
    }

    extern "C" fn states_under<'a>(&'a self, prefix: SString) -> DynFuture<'a, StatesOutcome> {
        let pkg = PkgBuf::from(prefix.to_string());
        let inner = Arc::clone(&self.inner);
        let fut = async move {
            match inner.states_under(&pkg).await {
                Ok(states) => StatesOutcome {
                    ok: true,
                    cycle: false,
                    cancelled: false,
                    message: SString::new(),
                    cycle_path: SVec::new(),
                    context: SString::new(),
                    states: states
                        .iter()
                        .map(|s| encode_svec(&convert::state_to_pb(s)))
                        .collect(),
                },
                Err(e) => {
                    let f = CallbackFailure::of(&e);
                    StatesOutcome {
                        ok: false,
                        cycle: f.cycle,
                        cancelled: f.cancelled,
                        message: f.message,
                        cycle_path: f.cycle_path,
                        context: f.context,
                        states: SVec::new(),
                    }
                }
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "states_under",
            prefix,
            fut,
            |m| StatesOutcome {
                ok: false,
                cycle: false,
                cancelled: false,
                message: m.into(),
                cycle_path: SVec::new(),
                context: SString::new(),
                states: SVec::new(),
            },
        )))
    }
}

/// How an executor callback's error crosses back to the guest: typed as a
/// cycle or a cancellation when it is one (so the plugin returns it as
/// `KIND_CYCLE` / `KIND_CANCELLED`, never as text), and otherwise its whole
/// chain as the message (the host's own words; the guest names the callback).
/// A cycle's path crosses typed in `cycle_path`, on every outcome, and the
/// host's own context above the cycle in `context`
/// ([`own_context`](plugin_abi::convert::own_context): each frame's own
/// text, untrimmed), so the guest never cuts it out of `message`.
struct CallbackFailure {
    cycle: bool,
    cancelled: bool,
    message: SString,
    cycle_path: SVec<StableAddr>,
    context: SString,
}

impl CallbackFailure {
    fn of(e: &anyhow::Error) -> Self {
        let cycle = hcore::hmemoizer::downcast_chain_ref::<hplugin::error::CycleError>(e);
        Self {
            cycle: cycle.is_some(),
            cancelled: hplugin::error::is_cancelled(e),
            message: hcore::hmemoizer::chain_message(e).into(),
            cycle_path: cycle
                .map(|c| c.path.iter().map(StableAddr::from).collect())
                .unwrap_or_default(),
            context: cycle
                .and_then(|_| {
                    plugin_abi::convert::own_context(e, plugin_abi::convert::Typed::Cycle)
                })
                .unwrap_or_default()
                .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{HostArtifactContent, HostLogSink, HostSupervisor};
    use crate::abi::{DynRead, StableArtifactContent, StableRead, StableReadDyn};
    use stabby::vec::Vec as SVec;

    /// The plugin→host direction of the declaration capability, at the wire.
    ///
    /// A host function that declares answers a plugin which said it carries
    /// declarations; one that did not say so (a plugin older than ABI 0.15.0,
    /// which cannot send the flag) gets an error rather than a reply it would
    /// read as "declared nothing".
    #[test]
    fn a_host_functions_declarations_need_the_callers_say_so() {
        use crate::abi::StableFunctionRegistryDyn;
        use buffa::Message;
        use hcore::htvalue::Value;
        use hcore::htvalue::signature::{FnSignature, ParamType};
        use hplugin::function::{
            DeclaredTarget, FnArgs, FnCallContext, FnOutcome, FunctionRegistry, FunctionSlot,
            PluginFn, PluginFnDef,
        };
        use std::sync::Arc;

        struct DeclaringFn;
        #[async_trait::async_trait]
        impl PluginFn for DeclaringFn {
            async fn call(
                &self,
                _ctx: &FnCallContext<'_>,
                _args: FnArgs,
            ) -> anyhow::Result<FnOutcome> {
                let mut out = FnOutcome::from(Value::String("//p:t".into()));
                out.declare_target(DeclaredTarget {
                    name: "t".into(),
                    driver: "exec".into(),
                    ..Default::default()
                });
                Ok(out)
            }
        }

        let mut reg = FunctionRegistry::default();
        reg.insert(
            "codegen",
            vec![PluginFnDef {
                name: "rule".into(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(DeclaringFn),
            }],
        )
        .expect("insert");
        let reg = Arc::new(reg);
        let host = super::HostFunctionRegistry::wrap_inline(FunctionSlot::sealed(&reg));

        let request = |accepts_declarations: bool| {
            SVec::from(
                plugin_abi::pb::CallRegisteredRequest {
                    plugin: Some("codegen".into()),
                    name: Some("rule".into()),
                    pkg: Some("p".into()),
                    root: Some("/ws".into()),
                    // An older plugin sends no flag at all.
                    accepts_declarations: accepts_declarations.then_some(true),
                    ..Default::default()
                }
                .encode_to_vec()
                .as_slice(),
            )
        };
        let body = |bytes: SVec<u8>| {
            plugin_abi::pb::Frame::decode_from_slice(&bytes[..])
                .expect("decode frame")
                .body
        };

        // A plugin that carries declarations gets them.
        let bytes = futures::executor::block_on(host.call_registered(request(true)));
        match body(bytes) {
            Some(plugin_abi::pb::frame::Body::CallFunctionResp(r)) => {
                assert_eq!(r.declared_targets.len(), 1);
                assert_eq!(r.declared_targets[0].name.as_deref(), Some("t"));
            }
            other => panic!("expected a reply with declarations, got {other:?}"),
        }

        // One that does not gets an error, not a declaration-less reply.
        let bytes = futures::executor::block_on(host.call_registered(request(false)));
        match body(bytes) {
            Some(plugin_abi::pb::frame::Body::Error(e)) => {
                let msg = e.message.unwrap_or_default();
                assert!(msg.contains("codegen.rule"), "{msg}");
                // The old side here is the plugin that called in, and the
                // remedy is the plugin author's, not the user's.
                assert!(msg.contains("the calling plugin does not carry"), "{msg}");
                assert!(msg.contains("rebuild the plugin"), "{msg}");
            }
            other => panic!("expected an error, got {other:?}"),
        }
    }

    /// `call_registered` for an unknown `(plugin, fn)` — and before the engine
    /// sealed its registry — answers an error frame naming the call, never a
    /// panic across the seam and never an empty value.
    #[test]
    fn unknown_registered_function_is_an_error() {
        use crate::abi::StableFunctionRegistryDyn;
        use buffa::Message;
        use hplugin::function::{FunctionRegistry, FunctionSlot};
        use std::sync::Arc;

        let call = |host: &crate::abi::DynFunctionRegistry, plugin: &str, name: &str| {
            let req = plugin_abi::pb::CallRegisteredRequest {
                plugin: Some(plugin.into()),
                name: Some(name.into()),
                pkg: Some("p".into()),
                root: Some("/ws".into()),
                ..Default::default()
            }
            .encode_to_vec();
            let bytes = futures::executor::block_on(host.call_registered(SVec::from(&req[..])));
            match plugin_abi::pb::Frame::decode_from_slice(&bytes[..])
                .expect("decode frame")
                .body
            {
                Some(plugin_abi::pb::frame::Body::Error(e)) => e.message.unwrap_or_default(),
                other => panic!("expected an error, got {other:?}"),
            }
        };

        // A request that does not say which root to call against is refused
        // at decode, naming the field — not run against the host's cwd.
        let unsealed = super::HostFunctionRegistry::wrap_inline(FunctionSlot::new());
        let req = plugin_abi::pb::CallRegisteredRequest {
            plugin: Some("fs".into()),
            name: Some("glob".into()),
            pkg: Some("p".into()),
            ..Default::default()
        }
        .encode_to_vec();
        let bytes = futures::executor::block_on(unsealed.call_registered(SVec::from(&req[..])));
        match plugin_abi::pb::Frame::decode_from_slice(&bytes[..])
            .expect("decode frame")
            .body
        {
            Some(plugin_abi::pb::frame::Body::Error(e)) => {
                let msg = e.message.unwrap_or_default();
                assert!(
                    msg.contains("missing field CallRegisteredRequest.root"),
                    "{msg}"
                );
            }
            other => panic!("expected an error, got {other:?}"),
        }

        // Before the seal: an error, not an empty namespace.
        let slot = FunctionSlot::new();
        let host = super::HostFunctionRegistry::wrap_inline(Arc::clone(&slot));
        let msg = call(&host, "fs", "glob");
        assert!(msg.contains("heph.fs.glob"), "{msg}");
        assert!(msg.contains("before every plugin was registered"), "{msg}");

        // After: an unknown plugin and an unknown function each say so.
        let reg = Arc::new(FunctionRegistry::default());
        slot.seal(&reg);
        let msg = call(&host, "nope", "x");
        assert!(msg.contains("heph.nope.x"), "{msg}");
        assert!(msg.contains("no plugin named \"nope\""), "{msg}");
    }

    /// `Content` naming a path the seam has to render as a `SString`.
    struct PathContent(std::path::PathBuf);

    impl hcore::hartifactcontent::Content for PathContent {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            Ok(Box::new(std::io::empty()))
        }
        fn walk(
            &self,
        ) -> anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hcore::hartifactcontent::WalkEntry>> + '_>,
        > {
            Ok(Box::new(std::iter::empty()))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok("h".to_string())
        }
        fn file_path(&self) -> Option<std::path::PathBuf> {
            Some(self.0.clone())
        }
    }

    /// A UTF-8 cache path crosses intact — the ordinary case.
    #[test]
    fn path_carries_a_utf8_cache_path() {
        let h = HostArtifactContent {
            content: std::sync::Arc::new(PathContent("/cache/blobs/out.tar".into())),
        };
        assert_eq!(h.path().to_string(), "/cache/blobs/out.tar");
    }

    /// A non-UTF-8 cache path must report "not file-backed" (empty), so the guest
    /// streams. `SString` is UTF-8, and the guest opens whatever it is handed
    /// with no fallback — so lossy conversion would substitute U+FFFD and turn a
    /// working read into `ENOENT`. Correct-and-slower beats wrong.
    ///
    /// Unix-only: the byte sequence has no `OsString` equivalent elsewhere. It is
    /// reachable on Linux (ext4/xfs accept arbitrary bytes) and not on macOS
    /// (APFS rejects invalid UTF-8), which is exactly why it needs a test rather
    /// than a green CI run.
    #[cfg(unix)]
    #[test]
    fn path_refuses_a_non_utf8_cache_path_instead_of_mangling_it() {
        use std::os::unix::ffi::OsStrExt;
        let raw = std::ffi::OsStr::from_bytes(b"/cache/blobs/\xff\xfe/out.tar");
        let h = HostArtifactContent {
            content: std::sync::Arc::new(PathContent(std::path::PathBuf::from(raw))),
        };
        assert_eq!(
            h.path().to_string(),
            "",
            "a path that cannot round-trip must read as 'not file-backed'"
        );
    }

    /// A distinct `StableRead` implementor per `N`: each monomorphization is its
    /// own source type, so each construction is a FIRST-USE insert into stabby's
    /// process-global vtable registry. This is the mutation side of the race.
    struct Churn<const N: usize>;

    impl<const N: usize> StableRead for Churn<N> {
        extern "C" fn read_chunk(&self) -> SVec<u8> {
            SVec::from([N as u8].as_slice())
        }
    }

    /// Keep the registry mutating while other threads read it.
    macro_rules! churn {
        ($($n:literal),* $(,)?) => {
            $({
                let handle: DynRead = crate::vtable::dynify(stabby::boxed::Box::new(Churn::<$n>));
                let got = handle.read_chunk();
                assert_eq!(got.as_slice(), [$n as u8], "vtable dispatched to the wrong impl");
            })*
        };
    }

    /// Abort-on-drop on the host mirror: the guest abandoning a callback future
    /// (dropping it — e.g. its own seam task was aborted) must stop the spawned
    /// host body, not leak it on the engine runtime. Same shape as the guest's
    /// `dropped_seam_future_aborts_the_spawned_body`: side-effect flag +
    /// deadline poll. The host spawn is lazy (first poll of the returned
    /// future), so the future is polled once before the drop.
    #[test]
    fn dropped_callback_future_aborts_the_spawned_host_body() {
        use crate::abi::{StableAddr, StableExecutorDyn};
        use futures::future::BoxFuture;
        use hmodel::htaddr::Addr;
        use hplugin::provider::ProviderExecutor;
        use std::future::Future as _;
        use std::sync::Arc;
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
        impl ProviderExecutor for Hanger {
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<hplugin::eresult::EResult>>> {
                let started = Arc::clone(&self.started);
                let stopped = Arc::clone(&self.stopped);
                Box::pin(async move {
                    // Dropped only when this body's future is dropped — i.e.
                    // when the spawned host task is aborted.
                    let _guard = SetOnDrop(stopped);
                    started.store(true, Ordering::SeqCst);
                    futures::future::pending::<()>().await;
                    anyhow::bail!("unreachable: pending never resolves")
                })
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
        }

        let started = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("rt");
        let dynexec = super::HostExecutor::wrap(
            Arc::new(Hanger {
                started: Arc::clone(&started),
                stopped: Arc::clone(&stopped),
            }) as Arc<dyn ProviderExecutor>,
            rt.handle().clone(),
        );

        let deadline = Instant::now() + Duration::from_secs(10);
        {
            let fut = dynexec.result(StableAddr {
                package: "p".into(),
                name: "t".into(),
                args: stabby::vec::Vec::new(),
            });
            futures::pin_mut!(fut);
            let waker = futures::task::noop_waker();
            let mut cx = std::task::Context::from_waker(&waker);
            assert!(
                fut.as_mut().poll(&mut cx).is_pending(),
                "callback body must still be running"
            );
            while !started.load(Ordering::SeqCst) {
                assert!(Instant::now() < deadline, "spawned host body never started");
                std::thread::sleep(Duration::from_millis(5));
            }
            // The guest abandons the call: the future drops at end of scope.
        }
        while !stopped.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "host body still running after the callback future was dropped"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A host cycle in `note_dep` or `result` answers with its whole ring,
    /// typed in the outcome's `cycle_path` (as `query`'s and
    /// `states_under`'s do), the host's chain as its text, and the host's own
    /// context above the cycle in `context`, apart from the cycle's cause
    /// below it. Without the field the guest knew only the address it asked
    /// about.
    #[test]
    fn note_dep_and_result_outcomes_carry_the_cycles_ring() {
        use crate::abi::{StableAddr, StableExecutorDyn};
        use futures::future::BoxFuture;
        use hmodel::htaddr::Addr;
        use hmodel::htpkg::PkgBuf;
        use hplugin::error::CycleError;
        use hplugin::provider::ProviderExecutor;
        use std::sync::Arc;

        fn addr(name: &str) -> Addr {
            Addr::new(PkgBuf::from("dep"), name.into(), Default::default())
        }
        fn ring() -> Vec<Addr> {
            vec![addr("x"), addr("y"), addr("x")]
        }
        fn cycle() -> anyhow::Error {
            anyhow::anyhow!("io: refused")
                .context(CycleError { path: ring() })
                .context("host resolving //dep:x")
        }
        struct Cyclic;
        impl ProviderExecutor for Cyclic {
            fn note_dep<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
                Box::pin(async { Err(cycle()) })
            }
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<hplugin::eresult::EResult>>> {
                Box::pin(async { Err(cycle()) })
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
        }

        let exec = super::HostExecutor::wrap_inline(Arc::new(Cyclic));
        let asked = || StableAddr::from(&addr("x"));
        let text = "host resolving //dep:x: cyclic dependency detected: //dep:x → //dep:y → //dep:x: io: refused";
        let context = "host resolving //dep:x";

        let n = exec.note_dep(asked());
        assert!(!n.ok && n.cycle && !n.cancelled);
        let path: Vec<Addr> = n.cycle_path.iter().map(Addr::from).collect();
        assert_eq!(path, ring(), "note_dep");
        assert_eq!(&*n.message, text, "note_dep");
        assert_eq!(&*n.context, context, "note_dep");

        let r = futures::executor::block_on(exec.result(asked()));
        assert!(!r.ok && r.cycle && !r.cancelled);
        let path: Vec<Addr> = r.cycle_path.iter().map(Addr::from).collect();
        assert_eq!(path, ring(), "result");
        assert_eq!(&*r.message, text, "result");
        assert_eq!(&*r.context, context, "result");
        assert!(r.artifacts.is_empty());
    }

    /// The host's `wrap` constructors run on the plugin-load path, which is driven
    /// under `rayon::into_par_iter` — so they race sibling first-use vtable inserts
    /// coming from other plugins loading concurrently. Built with a bare `.into()`
    /// a `wrap` reads the registry root without the guard and can clone a node
    /// another thread just freed, coming back with a null vtable slice and
    /// aborting the process (non-unwinding, so it is not catchable). Every one of
    /// them must go through `dynify`.
    #[test]
    fn host_wrap_constructors_are_registry_safe_under_concurrent_first_use() {
        std::thread::scope(|scope| {
            for i in 0..16 {
                scope.spawn(move || {
                    if i % 2 == 0 {
                        // Reader side: repeated lookups of an already-registered
                        // vtable, which is what a freed root corrupts.
                        for _ in 0..256 {
                            let _sup = HostSupervisor::wrap();
                            let _sink = HostLogSink::wrap();
                        }
                    } else {
                        churn!(
                            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19,
                            20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31,
                        );
                    }
                });
            }
        });
    }

    /// A host callback that panics reaches the guest as an error naming the
    /// call by its key. The key is formatted only on that path, and reads
    /// exactly as the eagerly built `addr.to_string()` key it replaced.
    #[test]
    fn a_panicking_host_callback_is_an_error_naming_its_call() {
        use hmodel::htaddr::Addr;
        use hmodel::htpkg::PkgBuf;

        fn boom() -> String {
            panic!("boom")
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        let seam = super::SeamSpawn::on(rt.handle().clone(), tracing::Span::none());
        let addr = Addr::new(
            PkgBuf::from("some/pkg"),
            "t".into(),
            [("k".to_string(), "v".to_string())].into(),
        );
        let eager_key = addr.to_string();
        let expected = format!("host callback result({eager_key}) panicked: boom");

        let got = rt.block_on(seam.run("result", addr, async { boom() }, |m| m));
        assert_eq!(got, expected);
    }
}
