//! Host adapter: expose the engine's [`ProviderExecutor`] over the stable ABI so
//! a loaded plugin can call back via direct stabby vtable dispatch.

use crate::abi::{
    DynArtifact, DynExecutor, DynFunctionRegistry, DynLogSink, DynRead, DynRunnerHost,
    DynSupervisor, NoteDepOutcome, QueryOutcome, ResultOutcome, StableAddr, StableArtifactContent,
    StableExecutor, StableFunctionRegistry, StableLogSink, StableRead, StableRunnerHost,
    StableSupervisor, StatesOutcome,
};
use crate::library::Library;
use crate::seam::{encode_svec, panic_text};
use crate::vtable::dynify;
use anyhow::Context;
use hcore::hartifactcontent::Content;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::function::{FnArgs, FnCallContext, FunctionSlot};
use hplugin::provider::ProviderExecutor;
use hplugin_runtime::assets::{HostAssetTree, HostAssets};
use plugin_abi::pb::frame::Body;
use plugin_abi::states_prefix::{self, StatesPrefix};
use plugin_abi::{convert_stabby, error_body, pb};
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
/// plugin's module path, which the event keeps on the host (see
/// [`hplugin_runtime::logs`]).
pub struct HostLogSink;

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
        hplugin_runtime::logs::emit(level, target.as_str(), message.as_str());
    }
}

/// Host-side process-supervisor handle handed to a loaded plugin. Forwards onto
/// the host's tracker — the one that owns the socket to the sidecar — so children
/// a plugin spawns are reaped like any host-spawned child, and remembers them as
/// its library's, to end with it. See [`StableSupervisor`].
pub(crate) struct HostSupervisor(Arc<Library>);

impl HostSupervisor {
    /// Wrap as an ABI-stable [`DynSupervisor`] to pass over the seam.
    pub(crate) fn wrap(library: Arc<Library>) -> DynSupervisor {
        dynify(stabby::boxed::Box::new(HostSupervisor(library)))
    }
}

/// Encode a supervisor call's outcome for the seam: empty on success, else
/// the error as an encoded wire `Error`, which is never empty, so never read
/// as success. It is a host callback's error, sent as the executor
/// callbacks' are ([`callback_error_bytes`](convert_stabby::callback_error_bytes)):
/// the plugin's spawn fails with it, so it comes back to the host as the
/// plugin's error, and a host diagnostic in it must not come back as the
/// plugin's own.
fn sup_result(r: anyhow::Result<()>) -> SVec<u8> {
    match r {
        Ok(()) => SVec::new(),
        Err(e) => SVec::from(convert_stabby::callback_error_bytes(&e).as_slice()),
    }
}

impl StableSupervisor for HostSupervisor {
    extern "C" fn track(&self, pgid: i32) -> SVec<u8> {
        sup_result(self.0.track(pgid))
    }

    extern "C" fn untrack(&self, pgid: i32) -> SVec<u8> {
        sup_result(self.0.untrack(pgid))
    }

    extern "C" fn register_fuse_root(&self, root: SString) -> SVec<u8> {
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
        use convert_stabby::required;
        let req = plugin_abi::decode::<pb::CallRegisteredRequest>(bytes)
            .context("decoding CallRegisteredRequest")?;
        let plugin = required(req.plugin, "CallRegisteredRequest.plugin")?;
        let name = required(req.name, "CallRegisteredRequest.name")?;
        let args = convert_stabby::fn_args_from_pb(req.positional, req.named)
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
    /// What answers `asset` for this plugin; `None` for a plugin that ships
    /// no files (not loaded from a manifest).
    assets: Option<Arc<dyn HostAssets>>,
    /// The `asset` calls in flight by cancel key, and the cancels that came
    /// before their call.
    cancels: std::sync::Mutex<std::collections::HashMap<u64, AssetCancel>>,
}

/// An `asset` call's cancel state, by cancel key.
enum AssetCancel {
    /// The call is blocked on this token.
    Waiting(hcore::hasync::StdCancellationToken),
    /// The cancel came first: the call, when it arrives, returns `Cancelled`.
    Early,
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
        Self::wrap_with_assets(slot, handle, None)
    }

    /// [`Self::wrap`], with `assets` answering the plugin's `asset` calls.
    /// An `asset` call blocks its plugin thread on `handle` until `assets`
    /// answers or the call is cancelled.
    pub fn wrap_with_assets(
        slot: Arc<FunctionSlot>,
        handle: tokio::runtime::Handle,
        assets: Option<Arc<dyn HostAssets>>,
    ) -> DynFunctionRegistry {
        dynify(stabby::boxed::Box::new(HostFunctionRegistry {
            slot,
            seam: SeamSpawn::on(handle, Self::span()),
            assets,
            cancels: std::sync::Mutex::default(),
        }))
    }

    /// Runtime-less variant for in-process test harnesses: callback bodies run
    /// inline on the polling thread, which is the caller's own driver.
    pub fn wrap_inline(slot: Arc<FunctionSlot>) -> DynFunctionRegistry {
        Self::wrap_inline_with_assets(slot, None)
    }

    /// [`Self::wrap_inline`] with `assets`: an `asset` call drives the
    /// answer on its own thread with no runtime, so `assets` must need none.
    pub fn wrap_inline_with_assets(
        slot: Arc<FunctionSlot>,
        assets: Option<Arc<dyn HostAssets>>,
    ) -> DynFunctionRegistry {
        dynify(stabby::boxed::Box::new(HostFunctionRegistry {
            slot,
            seam: SeamSpawn::inline(Self::span()),
            assets,
            cancels: std::sync::Mutex::default(),
        }))
    }

    fn cancels(&self) -> std::sync::MutexGuard<'_, std::collections::HashMap<u64, AssetCancel>> {
        // Every update is one insert or remove: a panic leaves the map whole.
        self.cancels
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The body of `asset`: blocks until `assets` answers `name`, or the
    /// call named `cancel_key` is cancelled.
    fn asset_blocking(&self, name: &str, cancel_key: u64) -> anyhow::Result<HostAssetTree> {
        use hcore::hasync::Cancellable as _;
        let assets = self.assets.as_ref().with_context(|| {
            format!("reading asset {name:?}: this plugin was not loaded from a manifest, so it ships no files")
        })?;
        let token = {
            let mut cancels = self.cancels();
            if let Some(AssetCancel::Early) = cancels.remove(&cancel_key) {
                return Err(anyhow::Error::new(hplugin::error::CancelledError));
            }
            let token = hcore::hasync::StdCancellationToken::new();
            cancels.insert(cancel_key, AssetCancel::Waiting(token.clone()));
            token
        };
        let answer = assets.asset(name);
        let wait = async {
            let cancelled = token.cancelled();
            match futures::future::select(answer, cancelled).await {
                futures::future::Either::Left((got, _)) => got,
                futures::future::Either::Right(((), _)) => {
                    Err(anyhow::Error::new(hplugin::error::CancelledError))
                }
            }
        };
        let wait = tracing::Instrument::instrument(wait, self.seam.span.clone());
        let got =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match &self.seam.handle {
                Some(handle) => handle.block_on(wait),
                None => futures::executor::block_on(wait),
            }));
        self.cancels().remove(&cancel_key);
        got.unwrap_or_else(|panic| {
            Err(anyhow::anyhow!(
                "reading asset {name:?} panicked in the host: {}",
                panic_text(panic.as_ref())
            ))
        })
    }
}

/// What crosses the seam for `got`: the tree, or only its error.
fn asset_tree_to_stable(name: &str, got: anyhow::Result<HostAssetTree>) -> crate::abi::AssetTree {
    let tree = got.and_then(|tree| {
        let root = tree.root.to_str().with_context(|| {
            format!(
                "reading asset {name:?}: its path {} is not UTF-8",
                tree.root.display()
            )
        })?;
        Ok(crate::abi::AssetTree {
            root: root.into(),
            files: tree
                .files
                .iter()
                .map(|f| crate::abi::AssetFile {
                    relpath: f.relpath.as_str().into(),
                    sha256: f.sha256.as_str().into(),
                    executable: f.executable,
                })
                .collect(),
            error: SVec::new(),
        })
    });
    tree.unwrap_or_else(|e| crate::abi::AssetTree {
        root: SString::new(),
        files: SVec::new(),
        // Typed when it is a cancel or a diagnostic.
        error: encode_svec(&convert_stabby::error_to_pb(&e)),
    })
}

impl StableFunctionRegistry for HostFunctionRegistry {
    extern "C" fn call_registered<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>> {
        let req = match RegisteredCall::decode(&req[..]) {
            Ok(r) => r,
            Err(e) => {
                let body = frame_bytes(Body::from(convert_stabby::error_to_pb(
                    &e.context("call_registered decode"),
                )));
                return dynify(stabby::boxed::Box::new(async move { body }));
            }
        };
        let key = format!("{}.{}", req.plugin, req.name);
        let slot = Arc::clone(&self.slot);
        let fut = async move {
            let calling = || format!("calling `heph.{}.{}` from a plugin", req.plugin, req.name);
            let registry = match slot.get() {
                Ok(r) => r,
                Err(e) => {
                    return frame_bytes(Body::from(convert_stabby::error_to_pb(
                        &e.context(calling()),
                    )));
                }
            };
            let rf = match registry.resolve(&req.plugin, &req.name) {
                Ok(rf) => rf.clone(),
                Err(e) => {
                    return frame_bytes(Body::from(convert_stabby::error_to_pb(
                        &e.context(calling()),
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
            let called = hplugin::function_calls::call_between(
                &req.plugin,
                &req.name,
                &*rf.func,
                &ctx,
                req.args,
            );
            let res = match called.await {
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
                    convert_stabby::call_function_response(o, accepts).with_context(|| {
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
                // The wire `Error`, typed when it is a cancel, a cycle or a
                // diagnostic.
                Err(e) => frame_bytes(Body::from(convert_stabby::error_to_pb(&e))),
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "call_registered",
            key,
            fut,
            |m| frame_bytes(error_body(m)),
        )))
    }

    extern "C" fn asset(&self, name: SString, cancel_key: u64) -> crate::abi::AssetTree {
        let name = name.as_str();
        asset_tree_to_stable(name, self.asset_blocking(name, cancel_key))
    }

    extern "C" fn cancel_asset(&self, cancel_key: u64) {
        let mut cancels = self.cancels();
        match cancels.get(&cancel_key) {
            Some(AssetCancel::Waiting(token)) => token.cancel(),
            Some(AssetCancel::Early) => {}
            // Kept until its call arrives. A cancel racing a call that has
            // just returned leaves one such entry for the handle's life.
            None => {
                cancels.insert(cancel_key, AssetCancel::Early);
            }
        }
    }
}

/// The host end of the exec-runner seam, handed to a plugin as a
/// [`DynRunnerHost`].
///
/// It carries no state of its own: the registry it answers from is the one the
/// engine installed in *this* component, reached by run id. The plugin's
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
            let reply = prepare_reply(run_prepare(bytes).await);
            SVec::from(reply.encode().as_slice())
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "prepare_runner",
            "",
            fut,
            |m| {
                SVec::from(
                    hexecrunner::wire::PrepareReply::Err(text_error_bytes(m))
                        .encode()
                        .as_slice(),
                )
            },
        )))
    }
}

/// The reply to a plugin's `prepare`: the outcome, or the host's error sent
/// as an executor callback's is
/// ([`callback_error_bytes`](convert_stabby::callback_error_bytes)). The plugin's
/// run fails with it, so it comes back to the host as the plugin's error: a
/// cancel or a cycle crosses typed, but a host diagnostic crosses as its
/// frame, so the host does not read it back as the plugin's own diagnostic
/// and restamp it with the plugin's name and the run's stage.
fn prepare_reply(
    r: anyhow::Result<hexecrunner::PrepareOutcome>,
) -> hexecrunner::wire::PrepareReply {
    match r {
        Ok(outcome) => hexecrunner::wire::PrepareReply::ok(outcome),
        Err(e) => hexecrunner::wire::PrepareReply::Err(convert_stabby::callback_error_bytes(&e)),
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
    // A target ref, not a bare address: since ABI 0.26.1 the string may carry
    // the `|group` the target declared, which the host then refuses (D3).
    let addr = hplugin::driver::TargetAddr::parse(&req.addr, &hmodel::htpkg::PkgBuf::from(""))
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

/// An encoded wire `Error` of one frame, `text`: a callback's panic payload.
fn text_error_bytes(text: String) -> Vec<u8> {
    buffa::Message::encode_to_vec(&plugin_abi::wire_error(pb::error::Kind::Other, text))
}

/// An executor callback's error as its outcome carries it: the encoded wire
/// `Error` ([`callback_error_bytes`](convert_stabby::callback_error_bytes)).
fn callback_error(e: &anyhow::Error) -> SVec<u8> {
    SVec::from(convert_stabby::callback_error_bytes(e).as_slice())
}

/// A failed `result` outcome carrying `error`.
fn result_failed(error: SVec<u8>) -> ResultOutcome {
    ResultOutcome {
        ok: false,
        error,
        artifacts: SVec::new(),
    }
}

/// A failed `query` outcome carrying `error`.
fn query_failed(error: SVec<u8>) -> QueryOutcome {
    QueryOutcome {
        ok: false,
        error,
        addrs: SVec::new(),
    }
}

/// A failed `states_under` outcome carrying `error`.
fn states_failed(error: SVec<u8>) -> StatesOutcome {
    StatesOutcome {
        ok: false,
        error,
        states: SVec::new(),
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
                error: SVec::new(),
            },
            Err(e) => NoteDepOutcome {
                ok: false,
                error: callback_error(&e),
            },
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
                        error: SVec::new(),
                        artifacts,
                    }
                }
                Err(e) => result_failed(callback_error(&e)),
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "result",
            key,
            fut,
            |m| result_failed(SVec::from(text_error_bytes(m).as_slice())),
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
                .and_then(plugin_abi::convert_stabby::matcher_from_pb)
            {
                Ok(m) => m,
                Err(e) => return query_failed(callback_error(&e.context("matcher decode"))),
            };
            let skip: Vec<String> = extra_skip.iter().map(|s| s.to_string()).collect();
            match inner.query(&matcher, &skip).await {
                Ok(addrs) => QueryOutcome {
                    ok: true,
                    error: SVec::new(),
                    addrs: addrs.iter().map(|a| a.to_string().into()).collect(),
                },
                Err(e) => query_failed(callback_error(&e)),
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            "query",
            "",
            fut,
            |m| query_failed(SVec::from(text_error_bytes(m).as_slice())),
        )))
    }

    extern "C" fn states_under<'a>(&'a self, prefix: SString) -> DynFuture<'a, StatesOutcome> {
        // Decoded before `run`, whose panic text quotes the call's name and
        // key: they are the request's, never the raw prefix.
        let (at, pkg) = match states_prefix::decode(&prefix) {
            Ok(StatesPrefix::Under(pkg)) => (false, PkgBuf::from(pkg)),
            Ok(StatesPrefix::At(pkg)) => (true, PkgBuf::from(pkg)),
            Err(e) => {
                let failed = states_failed(callback_error(&e));
                return dynify(stabby::boxed::Box::new(std::future::ready(failed)));
            }
        };
        let method = if at { "states_at" } else { "states_under" };
        let key = pkg.clone();
        let inner = Arc::clone(&self.inner);
        let fut = async move {
            let answer = if at {
                inner.states_at(&pkg).await
            } else {
                inner.states_under(&pkg).await
            };
            match answer {
                Ok(states) => StatesOutcome {
                    ok: true,
                    error: SVec::new(),
                    states: states
                        .iter()
                        .map(|s| encode_svec(&convert_stabby::state_to_pb(s)))
                        .collect(),
                },
                Err(e) => states_failed(callback_error(&e)),
            }
        };
        dynify(stabby::boxed::Box::new(self.seam.run(
            method,
            key,
            fut,
            |m| states_failed(SVec::from(text_error_bytes(m).as_slice())),
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::{HostArtifactContent, HostLogSink, HostSupervisor};
    use crate::abi::{DynRead, StableArtifactContent, StableRead, StableReadDyn};
    use stabby::vec::Vec as SVec;

    /// A line that a plugin forwards over this interface is scrubbed of the
    /// one table the engine fills (`hplugin_runtime::logs`): a table of this
    /// interface's own would stay empty and print the credential.
    #[test]
    fn a_plugins_line_is_scrubbed_of_the_table_the_engine_fills() {
        use crate::abi::StableLogSink as _;
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Out(Arc<Mutex<Vec<u8>>>);
        impl Write for Out {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        hplugin_runtime::logs::add_log_redaction("seamtest", ["tok-seam-0123456789"]);
        let out = Out::default();
        let writer = out.clone();
        let sub = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        hcore::blocking::with_default(&tracing::Dispatch::new(sub), || {
            HostLogSink.log(3, "seamtest".into(), "sent tok-seam-0123456789 on".into());
        });
        let shown = String::from_utf8(out.0.lock().expect("lock").clone()).expect("utf-8");
        assert!(shown.contains("sent [redacted] on"), "{shown}");
        assert!(!shown.contains("tok-seam"), "{shown}");
    }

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
                // The refusal is the outermost frame, its own text.
                let frames = &e.frames;
                let msg = frames.first().map(String::as_str).unwrap_or_default();
                assert!(msg.contains("codegen.rule"), "{frames:?}");
                // The old side here is the plugin that called in, and the
                // remedy is the plugin author's, not the user's.
                assert!(
                    msg.contains("the calling plugin does not carry"),
                    "{frames:?}"
                );
                assert!(msg.contains("rebuild the plugin"), "{frames:?}");
                assert!(e.typed.is_none(), "{e:?}");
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
                Some(plugin_abi::pb::frame::Body::Error(e)) => {
                    assert!(e.typed.is_none(), "{e:?}");
                    e.frames
                }
                other => panic!("expected an error, got {other:?}"),
            }
        };
        // Whether any one frame says `needle`: each crosses as its own text.
        let says = |frames: &[String], needle: &str| frames.iter().any(|f| f.contains(needle));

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
                assert_eq!(
                    e.frames.first().map(String::as_str),
                    Some("call_registered decode")
                );
                assert!(
                    says(&e.frames, "missing field CallRegisteredRequest.root"),
                    "{:?}",
                    e.frames
                );
            }
            other => panic!("expected an error, got {other:?}"),
        }

        // Before the seal: an error, not an empty namespace.
        let slot = FunctionSlot::new();
        let host = super::HostFunctionRegistry::wrap_inline(Arc::clone(&slot));
        let frames = call(&host, "fs", "glob");
        assert_eq!(
            frames.first().map(String::as_str),
            Some("calling `heph.fs.glob` from a plugin")
        );
        assert!(
            says(&frames, "before every plugin was registered"),
            "{frames:?}"
        );

        // After: an unknown plugin and an unknown function each say so.
        let reg = Arc::new(FunctionRegistry::default());
        slot.seal(&reg);
        let frames = call(&host, "nope", "x");
        assert_eq!(
            frames.first().map(String::as_str),
            Some("calling `heph.nope.x` from a plugin")
        );
        assert!(says(&frames, "no plugin named \"nope\""), "{frames:?}");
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
    /// typed in the outcome's wire error as a `Cycle { path }` (as `query`'s
    /// and `states_under`'s do), the host's own frames above the cycle in
    /// `frames` and the cycle's cause below it in `causes`. Without the path
    /// the guest knew only the address it asked about.
    #[test]
    fn note_dep_and_result_outcomes_carry_the_cycles_ring() {
        use crate::abi::{NoteDepOutcome, ResultOutcome, StableAddr, StableExecutorDyn};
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
        let check = |ok: bool, error: &SVec<u8>, what: &str| {
            assert!(!ok, "{what}: expected the cycle");
            let e = wire(error);
            assert_eq!(cycle_path(&e, what), ring(), "{what}");
            assert_eq!(e.frames, ["host resolving //dep:x"], "{what}");
            assert_eq!(e.causes, ["io: refused"], "{what}");
        };

        let NoteDepOutcome { ok, error } = exec.note_dep(asked());
        check(ok, &error, "note_dep");
        let ResultOutcome { ok, error, .. } = futures::executor::block_on(exec.result(asked()));
        check(ok, &error, "result");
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
                            let _sup = HostSupervisor::wrap(Default::default());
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

    /// A `states_under` prefix in the reserved space is a request, by its exact
    /// bytes: `states_at` runs that method, under its own name and the package
    /// in a panic's text, and one this host does not know is an error, with
    /// nothing asked of the engine.
    #[test]
    fn a_reserved_states_under_prefix_is_a_request() {
        use crate::abi::{StableExecutorDyn, StatesOutcome};
        use futures::future::BoxFuture;
        use hmodel::htaddr::Addr;
        use hmodel::htpkg::PkgBuf;
        use hplugin::provider::{ProviderExecutor, State};
        use std::sync::Arc;

        /// Panics in either states method, so its error names what ran.
        struct Panics;
        impl ProviderExecutor for Panics {
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<hplugin::eresult::EResult>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
            fn query<'a>(
                &'a self,
                _m: &'a hmodel::htmatcher::Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                Box::pin(async { anyhow::bail!("unused") })
            }
            fn states_under<'a>(
                &'a self,
                prefix: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                Box::pin(async move { panic!("ran under {prefix}") })
            }
            fn states_at<'a>(
                &'a self,
                pkg: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                Box::pin(async move { panic!("ran at {pkg}") })
            }
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .build()
            .expect("runtime");
        let exec = super::HostExecutor::wrap(Arc::new(Panics), rt.handle().clone());
        let error = |prefix: &str| {
            let StatesOutcome { ok, error, states } =
                rt.block_on(async { exec.states_under(prefix.into()).await });
            assert!(!ok && states.is_empty(), "{prefix:?} must fail");
            format!("{:#}", rebuilt(&error))
        };

        assert_eq!(
            error("\0states_at\0a/b"),
            "host callback states_at(a/b) panicked: ran at a/b"
        );
        assert_eq!(
            error("a/b"),
            "host callback states_under(a/b) panicked: ran under a/b"
        );
        for unknown in ["\0", "\0a/b", "\0states_above\0a/b", "\0states_at\0a\0b"] {
            let err = error(unknown);
            assert!(
                err.starts_with(&format!(
                    "unknown request {unknown:?} in a states_under prefix"
                )),
                "{err:?}"
            );
        }
    }

    /// Each stable string, in order.
    fn strings(v: &SVec<stabby::string::String>) -> Vec<String> {
        v.iter().map(ToString::to_string).collect()
    }

    /// Each frame's own text, outermost first.
    fn chain_texts(e: &anyhow::Error) -> Vec<String> {
        hcore::hmemoizer::frames(e)
            .iter()
            .map(|f| f.error().to_string())
            .collect()
    }

    /// What a host callback fails with.
    #[derive(Debug, Clone, Copy)]
    enum Fail {
        Untyped,
        Cycle,
        Cancelled,
    }

    fn dep(name: &str) -> hmodel::htaddr::Addr {
        hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from("dep"),
            name.into(),
            Default::default(),
        )
    }

    fn ring() -> Vec<hmodel::htaddr::Addr> {
        vec![dep("x"), dep("y"), dep("x")]
    }

    /// `outer / a: b / "" / T / "" / io: refused`, with `T` the typed error
    /// (a plain `boom` frame when untyped): frames on both sides of it, an
    /// empty one on each, and one whose text has a `": "` in it.
    fn around(fail: Fail) -> anyhow::Error {
        let below = anyhow::anyhow!("io: refused").context("");
        let typed = match fail {
            Fail::Untyped => below.context("boom"),
            Fail::Cycle => below.context(hplugin::error::CycleError { path: ring() }),
            Fail::Cancelled => below.context(hplugin::error::CancelledError),
        };
        typed.context("").context("a: b").context("outer")
    }

    /// The wire `Error` an outcome's or a reply's `error` bytes encode.
    fn wire(error: &[u8]) -> plugin_abi::pb::Error {
        plugin_abi::decode(error).expect("the error decodes as a wire Error")
    }

    /// The path of the cycle `e` is typed as.
    fn cycle_path(e: &plugin_abi::pb::Error, what: &str) -> Vec<hmodel::htaddr::Addr> {
        match &e.typed {
            Some(plugin_abi::pb::error::Typed::Cycle(c)) => c
                .path
                .iter()
                .cloned()
                .map(|a| {
                    plugin_abi::convert_stabby::addr_from_pb(a).expect("a cycle's addr decodes")
                })
                .collect(),
            other => panic!("{what}: expected a cycle, got {other:?}"),
        }
    }

    /// The guest's side of an outcome's `error`: the typed error rebuilt as
    /// itself and the host's frames around it, one context each.
    fn rebuilt(error: &[u8]) -> anyhow::Error {
        plugin_abi::convert_stabby::error_from_bytes(
            error,
            hplugin::diagnostic::Stage::Spec,
            None,
            None,
        )
    }

    /// A callback's error crosses as `fail` typed, the frames above it and
    /// the causes below it each one for one (the empty ones included), and
    /// comes back as the same chain.
    fn check_failure(fail: Fail, what: &str, ok: bool, error: &[u8]) {
        use plugin_abi::pb::error::Typed;
        assert!(!ok, "{what}: expected {fail:?}");
        let sent = around(fail);
        let e = wire(error);
        match (fail, &e.typed) {
            (Fail::Untyped, None) => {
                assert_eq!(
                    e.frames,
                    ["outer", "a: b", "", "boom", "", "io: refused"],
                    "{what}"
                );
                assert!(e.causes.is_empty(), "{what}");
            }
            (Fail::Cycle, Some(Typed::Cycle(_))) => {
                assert_eq!(cycle_path(&e, what), ring(), "{what}");
            }
            (Fail::Cancelled, Some(Typed::Cancelled(_))) => {}
            (fail, _) => panic!("{what}: expected {fail:?}"),
        }
        if !matches!(fail, Fail::Untyped) {
            assert_eq!(e.frames, ["outer", "a: b", ""], "{what} {fail:?}");
            assert_eq!(e.causes, ["", "io: refused"], "{what} {fail:?}");
        }

        let back = rebuilt(error);
        assert_eq!(chain_texts(&back), chain_texts(&sent), "{what} {fail:?}");
        match fail {
            Fail::Untyped => {
                assert!(!plugin_abi::convert_stabby::is_cycle(&back), "{what}");
                assert!(!hplugin::error::is_cancelled(&back), "{what}");
            }
            Fail::Cycle => {
                let c = hcore::hmemoizer::downcast_chain_ref::<hplugin::error::CycleError>(&back)
                    .unwrap_or_else(|| panic!("{what}: the cycle is typed"));
                assert_eq!(c.path, ring(), "{what}");
            }
            Fail::Cancelled => assert!(hplugin::error::is_cancelled(&back), "{what}"),
        }
    }

    /// Every executor callback's outcome crosses the seam whole: each `Ok`
    /// arm with its payload, and each `Err` arm as an untyped chain, a cycle
    /// with its path or a cancel, its frames and causes one for one.
    #[test]
    fn every_callback_outcome_round_trips_ok_and_each_typed_err() {
        use crate::abi::{
            NoteDepOutcome, QueryOutcome, ResultOutcome, StableAddr, StableArtifactContentDyn,
            StableExecutorDyn, StatesOutcome,
        };
        use futures::executor::block_on;
        use futures::future::BoxFuture;
        use hmodel::htaddr::Addr;
        use hmodel::htmatcher::Matcher;
        use hmodel::htpkg::PkgBuf;
        use hplugin::eresult::EResult;
        use hplugin::provider::{ProviderExecutor, State};
        use std::sync::Arc;

        fn state() -> State {
            State {
                package: PkgBuf::from("dep"),
                provider: "fs".into(),
                state: [("k".to_string(), hcore::htvalue::Value::String("v".into()))].into(),
            }
        }

        /// Answers every callback, or fails every one with `around(fail)`.
        struct Exec(Option<Fail>);
        impl Exec {
            fn answer<T>(&self, ok: T) -> anyhow::Result<T> {
                match self.0 {
                    None => Ok(ok),
                    Some(fail) => Err(around(fail)),
                }
            }
        }
        impl ProviderExecutor for Exec {
            fn note_dep<'a>(&'a self, _addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
                Box::pin(async { self.answer(()) })
            }
            fn result<'a>(
                &'a self,
                _addr: &'a Addr,
            ) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
                Box::pin(async {
                    self.answer(Arc::new(EResult {
                        artifacts: vec![Arc::new(PathContent("/cache/out".into()))],
                        support_artifacts: Vec::new(),
                        artifacts_meta: Default::default(),
                    }))
                })
            }
            fn query<'a>(
                &'a self,
                _m: &'a Matcher,
                _s: &'a [String],
            ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
                Box::pin(async { self.answer(vec![dep("x"), dep("y")]) })
            }
            fn states_under<'a>(
                &'a self,
                _prefix: &'a PkgBuf,
            ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
                Box::pin(async { self.answer(vec![state()]) })
            }
        }

        let asked = || StableAddr::from(&dep("x"));
        let matcher = || {
            use buffa::Message;
            SVec::from(
                plugin_abi::convert_stabby::matcher_to_pb(&Matcher::Package(PkgBuf::from("dep")))
                    .encode_to_vec()
                    .as_slice(),
            )
        };

        // Ok: each outcome carries its payload, and no error.
        let exec = super::HostExecutor::wrap_inline(Arc::new(Exec(None)));
        let NoteDepOutcome { ok, error } = exec.note_dep(asked());
        assert!(ok && error.is_empty(), "note_dep: {:?}", rebuilt(&error));
        let ResultOutcome {
            ok,
            error,
            artifacts,
        } = block_on(exec.result(asked()));
        assert!(ok && error.is_empty(), "result: {:?}", rebuilt(&error));
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].hashout().to_string(), "h");
        assert_eq!(artifacts[0].path().to_string(), "/cache/out");
        let QueryOutcome { ok, error, addrs } = block_on(exec.query(matcher(), SVec::new()));
        assert!(ok && error.is_empty(), "query: {:?}", rebuilt(&error));
        assert_eq!(strings(&addrs), ["//dep:x", "//dep:y"]);
        let StatesOutcome { ok, error, states } = block_on(exec.states_under("dep".into()));
        assert!(
            ok && error.is_empty(),
            "states_under: {:?}",
            rebuilt(&error)
        );
        let back: Vec<plugin_abi::pb::State> = states
            .iter()
            .map(|b| plugin_abi::decode(&b[..]).expect("a state decodes"))
            .collect();
        assert_eq!(back, [plugin_abi::convert_stabby::state_to_pb(&state())]);

        // Err: each outcome, each typed error.
        for fail in [Fail::Untyped, Fail::Cycle, Fail::Cancelled] {
            let exec = super::HostExecutor::wrap_inline(Arc::new(Exec(Some(fail))));
            let NoteDepOutcome { ok, error } = exec.note_dep(asked());
            check_failure(fail, "note_dep", ok, &error);
            let ResultOutcome { ok, error, .. } = block_on(exec.result(asked()));
            check_failure(fail, "result", ok, &error);
            let QueryOutcome { ok, error, .. } = block_on(exec.query(matcher(), SVec::new()));
            check_failure(fail, "query", ok, &error);
            let StatesOutcome { ok, error, .. } = block_on(exec.states_under("dep".into()));
            check_failure(fail, "states_under", ok, &error);
        }
    }

    /// A supervisor call answers nothing on success, and on failure its
    /// error as an encoded wire `Error`: its frames one for one (the empty
    /// ones included), from which the guest rebuilds the same chain.
    #[test]
    fn a_supervisor_failure_crosses_as_its_frames() {
        assert!(super::sup_result(Ok(())).is_empty());

        let sent = around(Fail::Untyped);
        let reply = super::sup_result(Err(around(Fail::Untyped)));
        assert_eq!(
            wire(&reply).frames,
            ["outer", "a: b", "", "boom", "", "io: refused"]
        );
        assert_eq!(chain_texts(&rebuilt(&reply)), chain_texts(&sent));

        // An error with no text still answers bytes: an empty answer is
        // success, so an error must never be one.
        let reply = super::sup_result(Err(anyhow::anyhow!("")));
        assert!(!reply.is_empty(), "an Err is never read as success");
        assert_eq!(wire(&reply).frames, [""]);
    }

    /// A host `prepare` that fails answers a `PrepareReply::Err` of its
    /// error as an encoded wire `Error`, frame for frame, not one joined
    /// text.
    #[test]
    fn a_failed_runner_prepare_replies_its_frames() {
        use crate::abi::StableRunnerHostDyn;
        use hexecrunner::wire::{PrepareReply, PrepareRequest};

        let rewrite = || hexecrunner::SpecRewrite {
            program: "/bin/true".into(),
            args: Vec::new(),
            env: Vec::new(),
            cwd: "/".into(),
        };
        let addr = hplugin::driver::TargetAddr::from(dep("runner"));
        // No runner host owns this request: what the host's own prepare
        // fails with, computed here to compare the reply against.
        let expected = futures::executor::block_on(hexecrunner::prepare_for_plugin(
            "no-such-request",
            &addr,
            rewrite(),
            false,
            &hcore::hasync::StdCancellationToken::new(),
        ))
        .expect_err("no host owns the request");

        let req = PrepareRequest {
            request_id: "no-such-request".into(),
            addr: addr.to_string(),
            rewrite: rewrite(),
            tty: false,
        };
        let host = super::HostRunnerHost::wrap_inline();
        let reply = futures::executor::block_on(host.prepare(SVec::from(req.encode().as_slice())));
        match PrepareReply::decode(&reply).expect("the reply decodes") {
            PrepareReply::Err(error) => {
                assert_eq!(wire(&error).frames, chain_texts(&expected));
                assert_eq!(chain_texts(&rebuilt(&error)), chain_texts(&expected));
            }
            PrepareReply::Ok { .. } => panic!("expected the host's error"),
        }
    }

    /// A failed runner `prepare` and a failed supervisor call come back to
    /// the host as the plugin's error, so each is sent as an executor
    /// callback's is: a host diagnostic crosses as its frame, never typed,
    /// so the host cannot read it back as the plugin's own; a cancel and a
    /// cycle cross typed.
    #[test]
    fn a_runner_or_supervisor_failure_sends_no_host_diagnostic() {
        use hexecrunner::wire::PrepareReply;
        use hplugin::diagnostic::{Diagnostic, Stage, find_diagnostic};

        fn prepared(e: anyhow::Error) -> Vec<u8> {
            match super::prepare_reply(Err(e)) {
                PrepareReply::Err(error) => error,
                PrepareReply::Ok { .. } => panic!("expected the host's error"),
            }
        }
        fn supervised(e: anyhow::Error) -> Vec<u8> {
            super::sup_result(Err(e)).to_vec()
        }
        let diagnosed = || {
            anyhow::anyhow!("io: refused")
                .context(Diagnostic::new(Stage::Eval, "the runner's shell failed"))
                .context("preparing //tools:runner")
        };
        for (what, reply) in [
            ("prepare", prepared as fn(anyhow::Error) -> Vec<u8>),
            ("supervisor", supervised),
        ] {
            let error = reply(diagnosed());
            let e = wire(&error);
            assert!(e.typed.is_none(), "{what}: {:?}", e.typed);
            assert_eq!(e.frames, chain_texts(&diagnosed()), "{what}");
            assert!(e.causes.is_empty(), "{what}");
            let back = rebuilt(&error);
            assert!(find_diagnostic(&back).is_none(), "{what}: {back:#}");
            assert_eq!(chain_texts(&back), chain_texts(&diagnosed()), "{what}");

            for fail in [Fail::Cycle, Fail::Cancelled] {
                check_failure(fail, what, false, &reply(around(fail)));
            }
        }
    }
}
