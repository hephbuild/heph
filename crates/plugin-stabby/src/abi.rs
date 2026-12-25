//! The stable wire-ABI surface: stabby-stable types + traits that cross the
//! cdylib boundary. Pure stabby — no domain deps but the model's `Addr` — so
//! both host and guest depend on the exact same layout. The one conversion
//! both ends share, `Addr` ↔ [`StableAddr`], is here, so the two ends of the
//! codec cannot drift apart; the others live with the side that needs them.
//!
//! Every `Dyn…` handle below must be built with [`crate::vtable::dynify`], never a
//! bare `.into()`: stabby's process-global vtable registry corrupts if one thread
//! registers a first-use vtable while another reads the registry.

// Engine futures are `Send` but not `Sync` (BoxFuture), so the ABI returns the
// Send-only stabby future (`DynFuture` would additionally require `Sync`).
use stabby::future::DynFutureUnsync as DynFuture;
use stabby::string::String as SString;
use stabby::vec::Vec as SVec;

/// One `Addr` arg (`key=value`).
#[stabby::stabby]
pub struct StableArg {
    pub key: SString,
    pub val: SString,
}

/// A target address crossing the seam as its already-parsed parts (package, name,
/// args), so neither side formats-to-string then re-parses (`//pkg:name`) per
/// callback. Args are preserved — they are part of the addr's interned identity.
#[stabby::stabby]
pub struct StableAddr {
    pub package: SString,
    pub name: SString,
    pub args: SVec<StableArg>,
}

/// The seam's parts of `a`, as they are: no `//pkg:name` format.
impl From<&hmodel::htaddr::Addr> for StableAddr {
    fn from(a: &hmodel::htaddr::Addr) -> Self {
        Self {
            package: a.package.as_str().into(),
            name: a.name.as_str().into(),
            args: a
                .args
                .iter()
                .map(|(k, v)| StableArg {
                    key: k.as_str().into(),
                    val: v.as_str().into(),
                })
                .collect(),
        }
    }
}

/// The `Addr` of the seam's parts, as they are: no `//pkg:name` parse.
impl From<&StableAddr> for hmodel::htaddr::Addr {
    fn from(a: &StableAddr) -> Self {
        let args = a
            .args
            .iter()
            .map(|arg| (arg.key.to_string(), arg.val.to_string()))
            .collect();
        Self::new(
            hmodel::htpkg::PkgBuf::from(a.package.to_string()),
            a.name.to_string(),
            args,
        )
    }
}

/// Outcome of a `note_dep` dep-edge registration.
///
/// Like every executor callback's outcome: `ok`, or the host's error in
/// `error` as a protobuf-encoded `plugin.v1.Error` (since 0.22.0), the one
/// shape every error crosses the seam in. The guest decodes it as it decodes
/// any wire error, so a cycle stays a cycle and a cancel a cancel. `error`
/// is empty when `ok`.
#[stabby::stabby]
pub struct NoteDepOutcome {
    pub ok: bool,
    pub error: SVec<u8>,
}

/// A streaming reader over an artifact's bytes. `read_chunk` returns up to an
/// internal chunk (empty `SVec` = EOF), so the guest pulls lazily and the whole
/// artifact is never buffered in memory at the seam.
#[stabby::stabby]
pub trait StableRead {
    /// `&self` (not `&mut`) so it dispatches over the stable vtable like the rest
    /// of the ABI; implementors use interior mutability for the read cursor.
    extern "C" fn read_chunk(&self) -> SVec<u8>;
}

/// An owned, ABI-stable streaming reader handle. Not `Send`: like
/// `hcore::Content::reader`, it is opened and consumed on one thread (the
/// `Send + Sync` artifact handle is what crosses threads).
pub type DynRead = stabby::dynptr!(stabby::boxed::Box<dyn StableRead>);

/// One result artifact as a lazy handle: `open` yields a FRESH streaming reader
/// (the guest's `reader()` and `walk()` each re-read), plus cheap metadata. The
/// handle owns the underlying `Content` (host-side), keeping its cache read-guard
/// alive while the guest streams.
#[stabby::stabby]
pub trait StableArtifactContent {
    extern "C" fn open(&self) -> DynRead;
    extern "C" fn hashout(&self) -> SString;
    /// Byte size hint; `u64::MAX` means unknown.
    extern "C" fn byte_size(&self) -> u64;
    /// The artifact's on-disk path when it is a real local file (e.g. an on-disk
    /// cache artifact). EMPTY means not file-backed (synthetic/in-memory). Since
    /// host and guest share the process and filesystem, a non-empty path lets the
    /// guest open the file directly instead of pulling its bytes chunk-by-chunk
    /// through [`open`](StableArtifactContent::open) — no per-chunk vtable hop.
    extern "C" fn path(&self) -> SString;
}

/// An owned, ABI-stable artifact handle.
pub type DynArtifact = stabby::dynptr!(stabby::boxed::Box<dyn StableArtifactContent + Send + Sync>);

/// Outcome of a `result` resolution: when `ok`, the `artifacts`; else the
/// host's `error`, an encoded `plugin.v1.Error` ([`NoteDepOutcome`]'s).
#[stabby::stabby]
pub struct ResultOutcome {
    pub ok: bool,
    pub error: SVec<u8>,
    pub artifacts: SVec<DynArtifact>,
}

/// Outcome of a `query`: when `ok`, the matching `addrs`; else the host's
/// `error`, an encoded `plugin.v1.Error` ([`NoteDepOutcome`]'s).
#[stabby::stabby]
pub struct QueryOutcome {
    pub ok: bool,
    pub error: SVec<u8>,
    /// Canonical `//pkg:name` addr strings.
    pub addrs: SVec<SString>,
}

/// Outcome of a `states_under` call: when `ok`, the `states`; else the
/// host's `error`, an encoded `plugin.v1.Error` ([`NoteDepOutcome`]'s).
/// `State` has no canonical string form, so each state crosses as
/// protobuf-encoded `pb::State` bytes — mirroring how `query`'s matcher
/// crosses as `SVec<u8>`.
#[stabby::stabby]
pub struct StatesOutcome {
    pub ok: bool,
    pub error: SVec<u8>,
    /// Each entry is a protobuf-encoded `pb::State`.
    pub states: SVec<SVec<u8>>,
}

/// The host callback surface, called by the plugin while serving `get`/`parse`.
/// Mirrors `hplugin::provider::ProviderExecutor`. Implemented host-side over the
/// real engine executor ([`crate::host`]); consumed guest-side wrapped back into
/// a `ProviderExecutor` ([`crate::guest`]). Calls are direct vtable dispatch —
/// no serialization, no message-passing.
///
/// `addr` is the canonical `//pkg:name` string; `query`'s matcher crosses as
/// protobuf bytes (query is rare/zero on the hot path).
#[stabby::stabby]
pub trait StableExecutor {
    /// Synchronous: registering a dep edge is a `DepDag` insert (no real await),
    /// so it skips the boxed-future + stabby future-vtable cost of the other
    /// callbacks. This is the highest-volume callback on the hot path.
    extern "C" fn note_dep(&self, addr: StableAddr) -> NoteDepOutcome;
    extern "C" fn result<'a>(&'a self, addr: StableAddr) -> DynFuture<'a, ResultOutcome>;
    extern "C" fn query<'a>(
        &'a self,
        matcher_pb: SVec<u8>,
        extra_skip: SVec<SString>,
    ) -> DynFuture<'a, QueryOutcome>;
    /// Fetch provider states for every package at or under `prefix` — the
    /// downward subtree (config lookup; no dep edge). `prefix` is a package path,
    /// or, if it starts with a NUL, a request encoded by
    /// `plugin_abi::states_prefix` (since 0.26.2).
    extern "C" fn states_under<'a>(&'a self, prefix: SString) -> DynFuture<'a, StatesOutcome>;
}

/// An owned, ABI-stable handle to a host executor — what the host passes into the
/// plugin's `get`/`parse`.
pub type DynExecutor = stabby::dynptr!(stabby::boxed::Box<dyn StableExecutor + Send + Sync>);

/// The engine's plugin-function registry, called by a plugin function that
/// calls **another** plugin's function by `(plugin, fn)`. Mirrors a lookup +
/// [`hplugin::function::PluginFn::call`] on the host side, resolved through the
/// engine's `FunctionSlot` on each call. `req` is raw `pb::CallRegisteredRequest`
/// bytes; the reply is a `pb::Frame` carrying `CallFunctionResp` — the returned
/// value, plus any targets / provider-state the host function declared, when
/// the calling plugin set `accepts_declarations` — or `Error` (also before the
/// registry is sealed, and for an unknown `(plugin, fn)`).
///
/// Since 0.27.0 it is also the plugin's way back into the host for its own
/// files (`ctx.asset`): [`asset`](Self::asset) blocks the calling plugin
/// thread until the named asset of the calling plugin is usable, and
/// [`cancel_asset`](Self::cancel_asset) releases a blocked call whose caller
/// was cancelled.
#[stabby::stabby]
pub trait StableFunctionRegistry {
    extern "C" fn call_registered<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
    /// The calling plugin's asset `name`, fetched if it is a lazy one: at
    /// most once per engine for a name, shared by concurrent callers, a
    /// failure not kept. **Blocks** the calling thread; never call it on an
    /// async worker. `cancel_key` names this call for
    /// [`cancel_asset`](Self::cancel_asset): unique among the plugin's calls
    /// in flight.
    extern "C" fn asset(&self, name: SString, cancel_key: u64) -> AssetTree;
    /// The caller of the `asset` call named `cancel_key` was cancelled: that
    /// call returns `Cancelled` (the fetch it waits on goes on while another
    /// caller waits, and is aborted when none does). A cancel that arrives
    /// before its call is kept, and that call returns `Cancelled` at once.
    extern "C" fn cancel_asset(&self, cancel_key: u64);
}

/// One regular file of an [`AssetTree`].
///
/// `relpath` is `/`-separated below the tree's root; for a file asset it is
/// the asset's name. `sha256` is 64 lowercase hex for a stored asset (from
/// the store's `<key>.files`), and EMPTY for a `local` asset, whose digests
/// the SDK computes on first request.
#[stabby::stabby]
pub struct AssetFile {
    pub relpath: SString,
    pub sha256: SString,
    pub executable: bool,
}

/// What [`StableFunctionRegistry::asset`] answers: the asset's root on disk
/// (a directory for an archive or a `local` tree; the file itself for a file
/// asset) and its regular files sorted by relpath bytes — or, when `error` is
/// not empty, an encoded `plugin.v1.Error` and nothing else.
#[stabby::stabby]
pub struct AssetTree {
    pub root: SString,
    pub files: SVec<AssetFile>,
    pub error: SVec<u8>,
}

/// An owned, ABI-stable handle to the engine's function registry — what the
/// host passes to each plugin instance's `heph_plugin_create`. Per instance,
/// never a process-global: two engines in one process never see each other's
/// functions.
pub type DynFunctionRegistry =
    stabby::dynptr!(stabby::boxed::Box<dyn StableFunctionRegistry + Send + Sync>);

/// A plugin's BUILD-file functions, behind ONE handle per plugin. `method` is a
/// `pb::FunctionMethod` (an unknown id answers `Error{Unimplemented}`), `name`
/// the function's bare name, `req` the method's protobuf request
/// (`FUNCTION_METHOD_CALL`: `pb::CallFunctionRequest`); the reply is a
/// `pb::Frame` (`CallFunctionResp` or `Error`). The guest runs each call on its
/// own runtime, so a function touching tokio works under a host `block_on`.
#[stabby::stabby]
pub trait StablePluginFunctions {
    extern "C" fn invoke<'a>(
        &'a self,
        method: u32,
        name: SString,
        req: SVec<u8>,
    ) -> DynFuture<'a, SVec<u8>>;
}

/// An owned, ABI-stable handle to a plugin's functions.
pub type DynPluginFunctions =
    stabby::dynptr!(stabby::boxed::Box<dyn StablePluginFunctions + Send + Sync>);

/// One function a plugin exports: its bare name (no `heph.<plugin>.` prefix)
/// and its metadata as protobuf `pb::FunctionDef` bytes (name, signature, doc),
/// decoded once at load. Undecodable metadata, or a missing signature, fails
/// the plugin's load. Called through [`PluginComponents::function_handle`].
#[stabby::stabby]
pub struct NamedFunction {
    pub name: SString,
    pub meta: SVec<u8>,
}

/// Static, request-less plugin metadata (config name, provider
/// `state_schema`, driver `schema`), kept in its OWN sync trait so the evolvable
/// RPC dispatch surface ([`StableProvider`] / [`StableManagedDriver`]) stays
/// purely the async method dispatch. Composed into both handle types. `kind` is a
/// `pb::ProviderMethod` / `pb::DriverMethod` selecting which metadatum; the reply
/// is that metadatum's protobuf bytes (an EMPTY `SVec` encodes "none", e.g. a
/// provider with no `state_schema`). Sync because it is read once during registry
/// wiring, never on a hot path. Same append-only contract as the async dispatch.
#[stabby::stabby]
pub trait StableMeta {
    extern "C" fn meta(&self, kind: u32) -> SVec<u8>;
}

/// A pull stream of items across the seam (the streaming counterpart of the unary
/// `SVec<u8>` reply). Each `next` yields one protobuf length-delimited `pb::Frame`
/// (`StreamItem` for an item, or `StreamEnd{error}` to end with failure); an EMPTY
/// `SVec` means the stream is exhausted cleanly. Used for BOTH directions — a
/// request stream (host → plugin) and a response stream (plugin → host). `&self`
/// (not `&mut`) so it dispatches over the stable vtable; implementors use interior
/// mutability for the cursor. Unlike [`DynRead`], the handle is `Send + Sync`
/// (`Mutex`-guarded cursor) because list results flow into the engine, which
/// requires `Send` iterators.
#[stabby::stabby]
pub trait StableItemStream {
    extern "C" fn next(&self) -> SVec<u8>;
}

/// An owned, ABI-stable item-stream handle (a request or response stream).
pub type DynItemStream = stabby::dynptr!(stabby::boxed::Box<dyn StableItemStream + Send + Sync>);

/// The cold provider surface as a FROZEN generic dispatch. The `method` id
/// (`pb::ProviderMethod`) selects an RPC; payloads cross as protobuf-encoded
/// `pb::Frame` bytes (cheap, low-volume, lenient via protobuf). Adding an RPC is a
/// new method id + a new guest match arm — the vtable is UNTOUCHED, so an older
/// plugin and a newer host still load (stabby's type report is unchanged) and the
/// old plugin answers an unknown id with `Error{Unimplemented}`. THIS is what
/// makes the cold surface evolvable without an ABI break (see ABI_VERSIONING.md).
///
/// The slots cover the four RPC cardinalities (request × response, each unary or
/// streaming) plus the native-handle carriers (a `DynExecutor` cannot ride protobuf
/// bytes, so the method carrying one gets its own frozen slot):
/// - [`invoke`](StableProvider::invoke) — unary → unary.
/// - [`invoke_server_stream`](StableProvider::invoke_server_stream) — unary →
///   stream (`list`, `list_packages`): the reply is pulled lazily, never buffered.
/// - [`invoke_client_stream`](StableProvider::invoke_client_stream) — stream → unary.
/// - [`invoke_bidi`](StableProvider::invoke_bidi) — stream → stream.
/// - [`invoke_exec`](StableProvider::invoke_exec) — unary → unary + native
///   [`DynExecutor`] (`get`, whose resolution makes hot callbacks).
#[stabby::stabby]
pub trait StableProvider {
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
    extern "C" fn invoke_server_stream<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
    ) -> DynFuture<'a, DynItemStream>;
    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>>;
    extern "C" fn invoke_bidi<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, DynItemStream>;
    extern "C" fn invoke_exec<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        exec: DynExecutor,
    ) -> DynFuture<'a, SVec<u8>>;
    /// Server-streaming **with** a native [`DynExecutor`] — for `list`, whose
    /// enumeration may call back (e.g. the go plugin gathering a module's variant
    /// universe via `states_under`). Combines the `invoke_server_stream` and
    /// `invoke_exec` cardinalities.
    extern "C" fn invoke_exec_server_stream<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        exec: DynExecutor,
    ) -> DynFuture<'a, DynItemStream>;
}

/// The cold managed-driver surface, same frozen-dispatch contract and the same
/// four cardinalities as [`StableProvider`]. `method` is a `pb::DriverMethod`.
/// `run` rides [`invoke_bidi`](StableManagedDriver::invoke_bidi): the request
/// stream carries the run request then live stdin (`pb::RunInFrame`), the response
/// stream carries live stdout/stderr then the result (`pb::RunOutFrame`). No
/// dedicated stdio slot — live IO is modeled as protobuf frames on the bidi stream,
/// so wiring stdin/stdout/stderr later is additive (see ABI_VERSIONING.md).
#[stabby::stabby]
pub trait StableManagedDriver {
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
    extern "C" fn invoke_server_stream<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
    ) -> DynFuture<'a, DynItemStream>;
    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>>;
    extern "C" fn invoke_bidi<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, DynItemStream>;
}

/// The cold hook surface: a single client-streaming RPC. A hook is a build-event
/// CONSUMER — the host streams the engine's `BuildEvent`s into the plugin
/// (`HOOK_METHOD_ON_EVENTS`: the request stream carries one event per
/// [`StableItemStream::next`], each an envelope `StreamItem` whose `item` is the
/// event's serde-JSON bytes), and the reply is a unary ack once the stream ends.
/// Same frozen-dispatch + append-only contract as [`StableProvider`]; new hook
/// RPCs are new method ids, the vtable is untouched.
#[stabby::stabby]
pub trait StableHook {
    extern "C" fn invoke_client_stream<'a>(
        &'a self,
        method: u32,
        req: DynItemStream,
    ) -> DynFuture<'a, SVec<u8>>;
}

/// Cooperative cancellation, in its OWN trait (composed into both handles like
/// [`StableMeta`]). The host calls `cancel(request_id)` when its own request token
/// fires; the plugin looks up the in-flight call by `request_id` and trips the
/// cancellation token it handed the provider/driver — so a long `get` or a running
/// subprocess (`run`) stops, exactly as for an in-process target. `request_id` is
/// the id carried in each request message; it must be unique per in-flight call.
///
/// `cancel_timed_out(cancel_key)` (ABI 0.21.0) is the same cancel for a run
/// the host stopped because it outlasted its `timeout`: the plugin cancels
/// that run's token as timed out, so the driver's
/// `Cancellable::timed_out` reads what the host's did. Only by a run's
/// `ManagedRunRequest.cancel_key`; anything else is a plain `cancel`.
#[stabby::stabby]
pub trait StableCancel {
    extern "C" fn cancel(&self, request_id: SString);
    extern "C" fn cancel_timed_out(&self, cancel_key: SString);
}

/// Owned ABI-stable handles to a loaded plugin's components. Each composes
/// [`StableMeta`] (static metadata) and [`StableCancel`] (cancellation) alongside
/// its dispatch surface.
pub type DynProvider = stabby::dynptr!(
    stabby::boxed::Box<dyn StableProvider + StableMeta + StableCancel + Send + Sync>
);
pub type DynManagedDriver = stabby::dynptr!(
    stabby::boxed::Box<dyn StableManagedDriver + StableMeta + StableCancel + Send + Sync>
);
/// A hook handle composes its dispatch surface with [`StableMeta`] (the hook name)
/// only — hooks have no per-request cancellation, so no [`StableCancel`].
pub type DynHook = stabby::dynptr!(stabby::boxed::Box<dyn StableHook + StableMeta + Send + Sync>);

/// A named managed driver in a plugin's component bundle.
#[stabby::stabby]
pub struct NamedDriver {
    pub name: SString,
    pub driver: DynManagedDriver,
}

/// A named hook in a plugin's component bundle.
#[stabby::stabby]
pub struct NamedHook {
    pub name: SString,
    pub hook: DynHook,
}

/// An exec runner a plugin implements, rather than one it merely names.
///
/// A plugin has two ways to run targets somewhere else, and they are for
/// different situations:
///
/// - **Name a builtin.** Emit a `runner.json` saying `"runner": "session"` with
///   the argv that enters your environment, and the descriptor passing,
///   pooling, cancellation and signal fidelity are shared. This is right
///   whenever "hold a process open inside the environment" describes the job —
///   it is what the devenv plugin does.
/// - **Export one of these.** For a lifecycle a held process cannot express: a
///   per-exec `exec` into a container carrying the target's own cwd, which a static wrap
///   prefix cannot produce, or a remote executor with a queue of its own.
///
/// A runner exported here is a *peer* of the builtins — same registry, same
/// by-name dispatch, same collision guard — which is what
/// `hexecrunner::registry` was built for and could not previously be handed.
#[stabby::stabby]
pub trait StableRunner {
    /// Rewrite the spec. `req` is an encoded `hexecrunner::wire::RunnerRequest`;
    /// the reply is an encoded `hexecrunner::wire::RunnerReply`, which carries
    /// an error as its frames rather than failing the call.
    extern "C" fn prepare<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;

    /// Whether this runner puts the target into an environment of its own —
    /// `hexecrunner::registry::ExecRunner::supplies_environment`. Sync and
    /// constant per runner, so it does not pay for a future.
    extern "C" fn supplies_environment(&self) -> bool;

    /// Whether a target run through this runner keeps the presented
    /// credential files it started with — a copy, or a single file
    /// bind-mounted — so a refresh ahead never reaches it (since 0.25.1):
    /// `hexecrunner::registry::ExecRunner::pins_presented_files`. Sync and
    /// constant per runner, like `supplies_environment`.
    extern "C" fn pins_presented_files(&self) -> bool;

    /// How a process inside a target run through this runner reaches an
    /// endpoint heph serves on this host (since 0.26.0):
    /// `hexecrunner::registry::ExecRunner::route_to_client`. `req` is an
    /// encoded `hexecrunner::wire::RouteRequest`; the reply an encoded
    /// `hexecrunner::client::ClientRoute` (`hexecrunner::wire::encode_route`).
    /// Asked per run, at run time, so it may query the runner's environment;
    /// a reply the host cannot read is taken as unreachable.
    extern "C" fn route_to_client<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;

    /// Release anything held open. Called from the engine's teardown, because a
    /// runner reachable from a process-global never has its destructor run.
    extern "C" fn shutdown(&self);
}

/// An owned, ABI-stable handle to a plugin-exported exec runner.
pub type DynRunner = stabby::dynptr!(stabby::boxed::Box<dyn StableRunner + Send + Sync>);

/// A named exec runner in a plugin's component bundle. The name is what a
/// `runner.json` selects it by.
#[stabby::stabby]
pub struct NamedRunner {
    pub name: SString,
    pub runner: DynRunner,
}

/// A credential presenter (`hplugin::credential::CredentialPresenter`) as a
/// FROZEN dispatch (since 0.25.0): `method` is one of the `PRESENTER_*` ids,
/// `req` the method's request as serde-JSON (the `hplugin::credential`
/// request types, already the shape the host checks), and the reply a
/// [`crate::credential_wire`] envelope: the JSON answer, or a
/// `plugin.v1.Error`. Synchronous, like the trait: a presenter is pure and
/// spawns nothing (D25), so a call pays no future. An unknown id answers an
/// error naming it; a new method is a new id, the vtable is untouched.
#[stabby::stabby]
pub trait StableCredentialPresenter {
    extern "C" fn invoke(&self, method: u32, req: SVec<u8>) -> SVec<u8>;
}

/// `declaration()`: empty request, a `PresenterDecl`. Read once, at load.
pub const PRESENTER_DECLARATION: u32 = 1;
/// `present(&PresentRequest)` → `Rendered`.
pub const PRESENTER_PRESENT: u32 = 2;
/// `requires(&config)` → `Vec<AcceptedField>`.
pub const PRESENTER_REQUIRES: u32 = 3;
/// `merge(&MergeRequest)` → `Merged`.
pub const PRESENTER_MERGE: u32 = 4;
/// `respond(&RespondRequest)` → the helper's stdout bytes, as a JSON array.
pub const PRESENTER_RESPOND: u32 = 5;
/// `check(&CheckRequest)` → `Vec<Claim>`.
pub const PRESENTER_CHECK: u32 = 6;
/// `serve(&ServeRequest)` → `ServeResponse` (since 0.26.0). Called only on
/// a presenter whose declaration has a `listener`, for a request
/// [`PRESENTER_ADMIT`] admitted.
pub const PRESENTER_SERVE: u32 = 7;
/// `admit(&ServeRequest)` (no material) → `Admission` (since 0.26.0).
/// Called on every listener request before the host fetches any material.
pub const PRESENTER_ADMIT: u32 = 8;

/// An owned, ABI-stable handle to a plugin's credential presenter.
pub type DynCredentialPresenter =
    stabby::dynptr!(stabby::boxed::Box<dyn StableCredentialPresenter + Send + Sync>);

/// A named credential presenter in a plugin's component bundle: reachable as
/// `<plugin>.<name>`.
#[stabby::stabby]
pub struct NamedPresenter {
    pub name: SString,
    pub presenter: DynCredentialPresenter,
}

/// What a credential source calls back into the host for (since 0.25.0),
/// `hplugin::credential::source::SourceContext` across the seam. Same frozen
/// dispatch as [`StableCredentialPresenter`]: `call` for the synchronous
/// lookups (`CONTEXT_ROOT`, `CONTEXT_ENV`, `CONTEXT_KINDS`), `invoke` for the ones that wait
/// (`CONTEXT_RESOLVES`, `CONTEXT_RUN_COMMAND`). A cdylib source never spawns a
/// process of its own and never reads the process environment: both come
/// from here, so a command runs through the host's exec runner (D25).
#[stabby::stabby]
pub trait StableSourceContext {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8>;
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
}

/// `root()`: empty request, the workspace root as a JSON string.
pub const CONTEXT_ROOT: u32 = 1;
/// `env(name)`: a JSON string, an optional JSON string.
pub const CONTEXT_ENV: u32 = 2;
/// `resolves(program, runner)`: a JSON `[program, runner]`, an optional path.
pub const CONTEXT_RESOLVES: u32 = 3;
/// `run_command(&CommandRequest)` → `CommandOutput`.
pub const CONTEXT_RUN_COMMAND: u32 = 4;
/// `kinds()`: empty request, every registered `MaterialKindDecl` as JSON.
pub const CONTEXT_KINDS: u32 = 5;
/// `state_dir()` (`call`, since 0.26.0): empty request, an optional path
/// string.
pub const CONTEXT_STATE_DIR: u32 = 6;
/// `state_read(rel)` (`invoke`): a JSON string, optional base64 bytes.
pub const CONTEXT_STATE_READ: u32 = 7;
/// `state_write(rel, bytes)` (`invoke`): a JSON `[rel, base64]`, `null`.
pub const CONTEXT_STATE_WRITE: u32 = 8;
/// `choice(id, scope)` (`invoke`): a JSON `[id, scope]`, an optional string.
pub const CONTEXT_CHOICE: u32 = 9;
/// `run_interactive(&CommandRequest)` (`invoke`) → `CommandExit`. Answers an
/// error outside `SOURCE_LOGIN`.
pub const CONTEXT_RUN_INTERACTIVE: u32 = 10;
/// `choose(&ChoiceRequest)` (`invoke`) → `Chosen`. Answers an error outside
/// `SOURCE_LOGIN`.
pub const CONTEXT_CHOOSE: u32 = 11;
/// `state_remove(rel)` (`invoke`): a JSON string, `null`.
pub const CONTEXT_STATE_REMOVE: u32 = 12;

/// An owned, ABI-stable handle to the host's source context, handed into
/// each `probe` / `acquire`.
pub type DynSourceContext =
    stabby::dynptr!(stabby::boxed::Box<dyn StableSourceContext + Send + Sync>);

/// A credential source kind (since 0.25.0),
/// `hplugin::credential::source::CredentialSource` across the seam. `call` for
/// `SOURCE_YIELDS` (synchronous, read at parse); `invoke` for `SOURCE_PROBE`
/// and `SOURCE_ACQUIRE`, which get the host's context. Requests are the
/// source's `config` as JSON (with the registered kinds, for `yields`);
/// replies a [`crate::credential_wire`] envelope.
#[stabby::stabby]
pub trait StableCredentialSource {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8>;
    extern "C" fn invoke<'a>(
        &'a self,
        method: u32,
        req: SVec<u8>,
        ctx: DynSourceContext,
    ) -> DynFuture<'a, SVec<u8>>;
}

/// `yields(&config, kinds)` → `Yield`. The request is a JSON
/// `[config, kinds]`, the registered kinds beside the config, never in it.
pub const SOURCE_YIELDS: u32 = 1;
/// `probe(ctx, &config)` → `ProbeOutcome`.
pub const SOURCE_PROBE: u32 = 2;
/// `acquire(ctx, &config)` → `Acquired`.
pub const SOURCE_ACQUIRE: u32 = 3;
/// `sign_in().map(|s| s.decl(&config))` (`call`, since 0.26.0, at parse):
/// the config, an optional `SignInDecl`. An error is the declaration's,
/// never read as "no sign-in".
pub const SOURCE_SIGN_IN: u32 = 4;
/// `sign_in()?.login(ctx, &config, req)` (`invoke`): a JSON
/// `[config, LoginRequest]` → `SignInReport`. The only call whose context
/// answers `CONTEXT_RUN_INTERACTIVE` and `CONTEXT_CHOOSE`.
pub const SOURCE_LOGIN: u32 = 5;
/// `sign_in()?.status(ctx, &config)` (`invoke`): the config →
/// `SignInStatus`. `heph auth status` calls it for a signed-in state; its
/// context answers the state reads and refuses the terminal calls, as
/// `SOURCE_PROBE`'s does.
pub const SOURCE_SIGN_IN_STATUS: u32 = 6;

/// An owned, ABI-stable handle to a plugin's credential source kind.
pub type DynCredentialSource =
    stabby::dynptr!(stabby::boxed::Box<dyn StableCredentialSource + Send + Sync>);

/// A named credential source kind in a plugin's component bundle: reachable
/// as `<plugin>.<name>`.
#[stabby::stabby]
pub struct NamedSource {
    pub name: SString,
    pub source: DynCredentialSource,
}

/// A remote cache backend kind (since 0.26.0),
/// `hplugin::cache_backend::CacheBackendFactory` and the instances it opens,
/// across the seam. Three FROZEN methods, each a dispatch on a method id:
/// - `call`, synchronous: `BACKEND_DECLARATION` (read once, at load) and
///   `BACKEND_CLOSE`, so the host's drop of an instance needs no executor.
/// - `open`: one cache, with the host's context, which the plugin owns from
///   then on and may keep for the instance's life. Answers an
///   `hplugin::cache_backend::wire::OpenReply` (the instance id and remedy).
/// - `invoke`: the per-instance operations, each naming its instance id.
///
/// Requests are serde-JSON of the `hplugin::cache_backend::wire` types,
/// except `BACKEND_WRITE_SMALL`'s, which is framed with its raw bytes; replies
/// a [`crate::backend_wire`] envelope whose failure carries a typed kind
/// (refused credential or not). An unknown id answers an error naming it; a
/// new method is a new id, the vtable is untouched.
#[stabby::stabby]
pub trait StableCacheBackend {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8>;
    extern "C" fn open<'a>(
        &'a self,
        req: SVec<u8>,
        ctx: DynBackendContext,
    ) -> DynFuture<'a, SVec<u8>>;
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
}

/// `call`: empty request, a `BackendDecl`.
pub const BACKEND_DECLARATION: u32 = 1;
/// `call`: an `InstanceRequest`; the instance is dropped, and a later call
/// naming it is an error.
pub const BACKEND_CLOSE: u32 = 2;
/// `invoke`: a `FileRequest` (the host-owned destination), the bytes written
/// as an optional JSON number (`null`: no such object).
pub const BACKEND_GET_TO_FILE: u32 = 3;
/// `invoke`: a `FileRequest` (the source).
pub const BACKEND_PUT_FROM_FILE: u32 = 4;
/// `invoke`: a `KeyRequest`; the answer body is `backend_wire::small_reply`'s.
pub const BACKEND_READ_SMALL: u32 = 5;
/// `invoke`: `backend_wire::write_small_request` of a `KeyRequest` and the
/// bytes.
pub const BACKEND_WRITE_SMALL: u32 = 6;
/// `invoke`: a `KeyRequest`, a JSON bool.
pub const BACKEND_EXISTS: u32 = 7;
/// `invoke`: a `PrefixRequest`, a JSON array of names.
pub const BACKEND_LIST_NAMES: u32 = 8;

/// An owned, ABI-stable handle to a plugin's cache backend kind.
pub type DynCacheBackend =
    stabby::dynptr!(stabby::boxed::Box<dyn StableCacheBackend + Send + Sync>);

/// A named cache backend kind in a plugin's component bundle: reachable as
/// `<plugin>.<name>`.
#[stabby::stabby]
pub struct NamedBackend {
    pub name: SString,
    pub backend: DynCacheBackend,
}

/// What a cache backend calls back into the host for (since 0.26.0),
/// `hplugin::cache_backend::BackendContext` across the seam. Same frozen
/// dispatch as [`StableSourceContext`]: `call` for synchronous lookups (none
/// yet), `invoke` for the ones that wait (`CONTEXT_MATERIAL`). Replies are a
/// [`crate::backend_wire`] envelope. Once the instance it was opened for is
/// closed, every call answers an error.
#[stabby::stabby]
pub trait StableBackendContext {
    extern "C" fn call(&self, method: u32, req: SVec<u8>) -> SVec<u8>;
    extern "C" fn invoke<'a>(&'a self, method: u32, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
}

/// `material()`: empty request, the cache credential's `Material` as JSON.
pub const CONTEXT_MATERIAL: u32 = 1;

/// An owned, ABI-stable handle to the host's backend context, handed into
/// `open` and owned by the plugin from then on.
pub type DynBackendContext =
    stabby::dynptr!(stabby::boxed::Box<dyn StableBackendContext + Send + Sync>);

/// What a cdylib's create entry returns: an optional provider + named drivers +
/// functions + named hooks + runners, all as owned ABI-stable handles that the
/// host wraps with [`crate::load_stable`]. A plugin populates only what it
/// exports — a hook-only (or function-only) bundle leaves `provider` `None`.
///
/// The plugin reports no name: its manifest names it, and every component is
/// reachable under that name (`heph.<name>.<fn>`, driver `<name>.<local>`).
///
/// `meta` is protobuf-encoded return-side metadata, a `pb::CreateMeta` (since
/// 0.22.0; empty bytes are a create that succeeded). A create that failed — an
/// error, or a panic the SDK's `create_entry` caught — reports it there, and
/// the host fails the plugin's load with it. Data rides protobuf so a plugin
/// can report more later without changing this struct's layout, which would
/// break loading of older plugins. The handle fields must stay stabby (they
/// carry the live native vtables).
#[stabby::stabby]
pub struct PluginComponents {
    /// The exported provider, or `None` for a plugin without one.
    pub provider: stabby::option::Option<DynProvider>,
    pub drivers: SVec<NamedDriver>,
    /// The BUILD-file functions the plugin exports, as metadata. Each is called
    /// through [`function_handle`](Self::function_handle), which must be `Some`
    /// whenever this is non-empty.
    pub functions: SVec<NamedFunction>,
    /// The one handle every function of this plugin is called through.
    pub function_handle: stabby::option::Option<DynPluginFunctions>,
    /// Named build-event hooks the plugin exports. Empty for plugins without
    /// hooks.
    pub hooks: SVec<NamedHook>,
    /// Exec runners the plugin *implements*. Empty for a plugin that only names
    /// a builtin in its `runner.json` — see [`StableRunner`] for which is which.
    pub runners: SVec<NamedRunner>,
    /// Credential presenters the plugin exports (since 0.25.0). The host
    /// holds each to the declaration it reads at load, as it does a builtin.
    pub presenters: SVec<NamedPresenter>,
    /// What the plugin declares about credentials as a whole, presenters or
    /// not: serde-JSON of a `hplugin::credential::PluginCredentialDecl` (CI
    /// detectors, identity-token providers), empty bytes for none (since
    /// 0.25.0). Undecodable bytes fail the plugin's load.
    pub credential_decl: SVec<u8>,
    /// Credential source kinds the plugin exports (since 0.25.0).
    pub sources: SVec<NamedSource>,
    /// Remote cache backend kinds the plugin exports (since 0.26.0).
    pub cache_backends: SVec<NamedBackend>,
    pub meta: SVec<u8>,
}

/// A host log sink the plugin forwards its `tracing` events through. A loaded
/// cdylib statically links its OWN `tracing`, whose global subscriber is never set
/// — so a plugin's `tracing::*` would be silently dropped. The host hands the
/// plugin this sink (via [`SET_LOG_SINK_SYMBOL`]); the plugin installs a tracing
/// subscriber that calls `log` for every event, and the host re-emits it on its
/// own `tracing`, so plugin logs appear in the host's output. `level` is the
/// `tracing::Level` as `1=ERROR .. 5=TRACE`; `target` is the event's target.
#[stabby::stabby]
pub trait StableLogSink {
    extern "C" fn log(&self, level: u8, target: SString, message: SString);
}

/// An owned, ABI-stable handle to the host's log sink.
pub type DynLogSink = stabby::dynptr!(stabby::boxed::Box<dyn StableLogSink + Send + Sync>);

/// The host's process-supervisor client, handed to a loaded plugin.
///
/// A cdylib statically links its OWN copy of the `proc` crate, so the supervisor
/// tracker the host initialised at startup is invisible to it — a plugin that
/// spawns children (plugin-go: every `go` compile) would register none of them,
/// and a hard kill of the host would orphan them. The host hands the plugin this
/// handle (via [`SET_SUPERVISOR_SYMBOL`]) and the plugin routes its own
/// `register_child` through it, into the host's socket to the sidecar.
///
/// Each method returns its error as a protobuf-encoded `plugin.v1.Error`
/// (since 0.22.0, the shape every seam error crosses in), empty on success;
/// an encoded error is never empty (it carries its kind). Small and rare
/// (once per spawned process), so the allocation is noise next to the
/// fork+exec.
#[stabby::stabby]
pub trait StableSupervisor {
    extern "C" fn track(&self, pgid: i32) -> SVec<u8>;
    extern "C" fn untrack(&self, pgid: i32) -> SVec<u8>;
    extern "C" fn register_fuse_root(&self, root: SString) -> SVec<u8>;
}

/// An owned, ABI-stable handle to the host's process supervisor.
pub type DynSupervisor = stabby::dynptr!(stabby::boxed::Box<dyn StableSupervisor + Send + Sync>);

/// The host's exec-runner registry, called by a plugin driver whose target names
/// a runner.
///
/// The third instance of the same problem as [`StableLogSink`] and
/// [`StableSupervisor`]: a cdylib links its own copy of `execrunner`, whose
/// host registry the engine's `install_exec_runner_host` never reached, so
/// without this a plugin driver under a runner fails with "no runner host is
/// installed in this component". It is not allowed to degrade to a local spawn
/// — that would run the target outside the environment its cache key claims.
///
/// One method, bytes in and bytes out: the payload is mostly `OsString`
/// (a program, argv, environment values, none of which need be UTF-8), and
/// `hexecrunner::wire` owns the shape so there is no struct to freeze here.
/// `req` is an encoded `wire::PrepareRequest`; the reply is an encoded
/// `wire::PrepareReply`, which carries the error as an encoded
/// `plugin.v1.Error` rather than failing the call.
///
/// Async, because resolving a runner *builds its target* — and, for a session
/// runner, may launch the environment.
#[stabby::stabby]
pub trait StableRunnerHost {
    extern "C" fn prepare<'a>(&'a self, req: SVec<u8>) -> DynFuture<'a, SVec<u8>>;
}

/// An owned, ABI-stable handle to the host's exec-runner registry.
pub type DynRunnerHost = stabby::dynptr!(stabby::boxed::Box<dyn StableRunnerHost + Send + Sync>);

/// The cdylib create-entry symbol name (exported with `#[stabby::export]`,
/// loaded host-side with `get_stabbied`).
pub const CREATE_SYMBOL: &[u8] = b"heph_plugin_create";

/// Required cdylib symbol (since 0.17.0): the plugin's `ABI_SEMVER`. The host
/// reads it before calling anything else in the plugin, and refuses a plugin
/// that lacks it or reports a version outside `MIN_PLUGIN_ABI..=ABI_SEMVER`.
///
/// Deliberately a plain C function, not a `#[stabby::export]`: the version is
/// what tells the host which layout to expect, so it must be readable whatever
/// stabby (and stabby version) the plugin was built with. It returns a pointer
/// to a NUL-terminated, `'static` string (`plugin_abi::ABI_SEMVER_C`); the host
/// copies it out at once. Never renamed or retyped.
pub const ABI_SEMVER_SYMBOL: &[u8] = b"heph_plugin_abi_semver";

/// The ABI-version entry's function-pointer type.
pub type AbiSemverFn = unsafe extern "C" fn() -> *const std::ffi::c_char;

/// Optional cdylib symbol: install a host [`DynLogSink`] so the plugin's `tracing`
/// events reach the host. The host calls it right after load if present; a plugin
/// that does not export it simply gets no log forwarding.
pub const SET_LOG_SINK_SYMBOL: &[u8] = b"heph_plugin_set_log_sink";

/// The set-log-sink entry's function-pointer type.
pub type SetLogSinkFn = extern "C" fn(DynLogSink);

/// Optional cdylib symbol: hand the plugin the host's log filter as protobuf-encoded
/// `pb::LogFilter` bytes, so it can drop events the host would discard instead of
/// forwarding every one over the [`DynLogSink`]. The semantics live in the proto
/// (`proto/plugin/v1/common.proto`), not in any Rust type, so a plugin in another
/// language implements the same contract. The host calls it right after the log
/// sink if present, and may call it again (latest wins); a plugin that does not
/// export it forwards everything, which the host still filters.
pub const SET_LOG_FILTER_SYMBOL: &[u8] = b"heph_plugin_set_log_filter";

/// The set-log-filter entry's function-pointer type.
pub type SetLogFilterFn = extern "C" fn(stabby::vec::Vec<u8>);

/// Optional cdylib symbol: install a host [`DynSupervisor`] so children the plugin
/// spawns are tracked by the host's supervisor sidecar. The host calls it right
/// after load if present; a plugin built against an older SDK does not export it
/// and keeps the previous (unregistered) behaviour.
pub const SET_SUPERVISOR_SYMBOL: &[u8] = b"heph_plugin_set_supervisor";

/// Optional cdylib symbol: install a host [`DynRunnerHost`] so a driver in this
/// plugin can run its target in an environment a runner describes. A plugin
/// built against an older SDK does not export it, and its targets can then only
/// run locally — which the exec-runner seam reports as an error rather than
/// silently doing.
pub const SET_RUNNER_HOST_SYMBOL: &[u8] = b"heph_plugin_set_runner_host";

/// The set-runner-host entry's function-pointer type.
pub type SetRunnerHostFn = extern "C" fn(DynRunnerHost);

/// The set-supervisor entry's function-pointer type.
pub type SetSupervisorFn = extern "C" fn(DynSupervisor);

/// The create entry's function-pointer type. The config crosses as protobuf-encoded
/// `pb::CreateConfig` bytes (not a stabby struct), so adding config fields is an
/// additive change that does not break older plugins. The second argument is
/// the engine's function registry for this instance — the only way the
/// plugin's functions reach another plugin's.
pub type CreateFn = extern "C" fn(SVec<u8>, DynFunctionRegistry) -> PluginComponents;
