use crate::driver::sandbox::Sandbox;
use crate::eresult::EResult;
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::Matcher;
use hmodel::htpkg::PkgBuf;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;

pub struct ConfigRequest {}
pub struct ConfigResponse {
    pub name: String,
}

pub struct ListRequest {
    pub request_id: String,
    pub package: PkgBuf,
    pub states: Vec<State>,
    /// Engine callback surface, so `list` can gather config beyond the package's
    /// ancestry `states` — e.g. the go plugin fetching a module's variant universe
    /// via [`ProviderExecutor::states_under`] to enumerate library variants.
    /// Providers that don't need it ignore it; non-engine call sites (LSP, tests)
    /// pass [`NoopExecutor`].
    pub executor: Arc<dyn ProviderExecutor>,
}
/// A target's `doc`, `params`, `attach` and `endpoints`, carried beside its spec
/// in [`GetResponse::meta`] and never in a [`ParseRequest`](crate::driver::ParseRequest) (I1).
/// [`TargetMeta::check`] is the one check every provider's meta goes through (I11).
pub use hattach::{
    AttachDecl, AttachEntry, Checked as CheckedMeta, DocWarning, EndpointDecl, EndpointName,
    EndpointSpec, EntryKind, META_KEYS, MetaDecl, MetaError, ParamDecl, TargetMeta,
};
pub use hmodel::htmatcher::ListedFacts;

/// Built with [`ListResponse::addr_only`] or [`ListResponse::with_facts`];
/// non-exhaustive so the next field is not another source break for every
/// provider.
#[non_exhaustive]
pub struct ListResponse {
    pub addr: Addr,
    /// What `get` and `parse` will give this target, if it resolves — each
    /// field unknown or exact. See [`Provider::list`] for the contract.
    pub facts: ListedFacts,
}

impl ListResponse {
    /// A listing that says nothing about the target: every fact unknown, so
    /// any matcher that reads one resolves the spec, as it always did.
    pub fn addr_only(addr: Addr) -> Self {
        Self {
            addr,
            facts: ListedFacts::default(),
        }
    }

    /// A listing with what the provider knows about the target without `get`.
    pub fn with_facts(addr: Addr, facts: ListedFacts) -> Self {
        Self { addr, facts }
    }
}

pub struct ListPackagesRequest {
    pub prefix: PkgBuf,
}
#[derive(Clone)]
pub struct ListPackageResponse {
    pub pkg: PkgBuf,
}

#[derive(Clone, Debug)]
pub struct State {
    pub package: PkgBuf,
    pub provider: String,
    pub state: HashMap<String, Value>,
}

/// One frame of a target's source provenance: a call site on the Starlark call
/// stack at the moment `target(...)` ran. The innermost frame is the `target()`
/// call itself; outer frames are the user macros / loops that led to it. Lets
/// tooling (the BUILD-file LSP) map a source position back to every target that
/// originated from the symbol at that position. Lines/columns are 1-based.
#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProvenanceFrame {
    /// Name of the function whose body this call site is in (`<module>` at top level).
    pub fn_name: String,
    /// Absolute path of the BUILD file containing the call site.
    pub file: String,
    pub line_start: u32,
    pub line_end: u32,
    pub col_start: u32,
    pub col_end: u32,
}

/// Host-side approval gate for a target. When `required`, the engine pauses the
/// target's execution for an explicit user decision (interactive Y/N in the TUI,
/// a stdin prompt in non-TUI mode, or `--auto-approve`). `notice` lists input
/// group names (`origin_id`s) whose rendered contents are shown to the user
/// before they decide.
#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Approval {
    pub required: bool,
    pub notice: Vec<String>,
}

/// A retry policy as one source declares it: a target's `retry = …`, or the
/// default a driver advertises ([`TargetDef::retry`](crate::driver::TargetDef::retry)).
/// Every field is optional so the effective policy is resolved field by field
/// (target, then driver, then the engine's defaults;
/// [`RetryPolicy::resolve`](crate::retry::RetryPolicy::resolve)).
///
/// Owned by the engine, like [`Approval`]: **never part of a def hash, never
/// in a run**, and never in the parse request a driver receives (the host
/// leaves it out of the `ParseRequest` it sends a cdylib, as it leaves out
/// [`SpecSource`]). Crosses the plugin ABI as `TargetSpec.retry` (8),
/// `DeclaredTarget.retry` (12) and `TargetDef.retry` (15), since 0.24.1;
/// absent is no retry.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrySpec {
    /// `None` in a present spec reads as on: a map that leaves it out, and a
    /// driver that advertises a default, both turn retrying on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Retries after the first attempt: 0 never retries. At most
    /// [`RetrySpec::MAX_RETRIES`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_retries: Option<u32>,
    #[serde(default, skip_serializing_if = "RetryBackoff::is_empty")]
    pub backoff: RetryBackoff,
}

/// The waits between attempts, as one source declares them. Durations are
/// whole milliseconds, exactly what crosses the plugin ABI.
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct RetryBackoff {
    /// The wait before the first retry. Zero is allowed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_ms: Option<u64>,
    /// The longest any wait may be.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ms: Option<u64>,
    /// What each wait is multiplied by: finite and at least 1.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub multiplier: Option<f64>,
}

impl RetryBackoff {
    /// Whether no field is declared.
    pub fn is_empty(&self) -> bool {
        self.initial_ms.is_none() && self.max_ms.is_none() && self.multiplier.is_none()
    }

    pub fn initial(&self) -> Option<std::time::Duration> {
        self.initial_ms.map(std::time::Duration::from_millis)
    }

    pub fn max(&self) -> Option<std::time::Duration> {
        self.max_ms.map(std::time::Duration::from_millis)
    }
}

impl RetrySpec {
    /// The most retries a policy may ask for (D6).
    pub const MAX_RETRIES: u32 = 100;

    /// `retry = True`: on, every other field inherited.
    pub fn on() -> Self {
        Self {
            enabled: Some(true),
            ..Self::default()
        }
    }

    /// `retry = False`: off, even over a driver's default.
    pub fn off() -> Self {
        Self {
            enabled: Some(false),
            ..Self::default()
        }
    }

    /// `retry = n`, shorthand for `{"max_retries": n}`.
    pub fn retries(n: u32) -> Self {
        Self {
            enabled: Some(true),
            max_retries: Some(n),
            ..Self::default()
        }
    }

    /// The checks every declaration goes through, whoever declared it (a
    /// BUILD file, a plugin function, a cdylib provider or driver):
    /// `max_retries` at most [`MAX_RETRIES`](Self::MAX_RETRIES), a finite
    /// `multiplier` of at least 1, and `initial` no longer than `max` when
    /// both are declared.
    pub fn check(&self) -> anyhow::Result<()> {
        if let Some(n) = self.max_retries
            && n > Self::MAX_RETRIES
        {
            anyhow::bail!(
                "retry: `max_retries` must be at most {}, got {n}",
                Self::MAX_RETRIES
            );
        }
        if let Some(m) = self.backoff.multiplier
            && !(m.is_finite() && m >= 1.0)
        {
            anyhow::bail!(
                "retry: `backoff.multiplier` must be a finite number of at least 1, got {m}"
            );
        }
        if let (Some(initial), Some(max)) = (self.backoff.initial_ms, self.backoff.max_ms)
            && initial > max
        {
            anyhow::bail!(
                "retry: `backoff.initial` ({initial}ms) must not be longer than `backoff.max` ({max}ms)"
            );
        }
        Ok(())
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct TargetSpec {
    pub addr: Addr,
    pub driver: String,
    pub config: HashMap<String, Value>,
    pub labels: Vec<String>,
    pub transitive: Sandbox,
    pub approval: Approval,
    /// `target(retry = …)`: the target's own retry policy, `None` when it
    /// declares none. See [`RetrySpec`]: engine-owned, never hashed, never
    /// sent to a driver. The engine moves it out of the provider's spec
    /// before sharing it, so the spec an in-process driver's `parse` gets
    /// has `None` here, and the host leaves it out of a cdylib's
    /// `ParseRequest`. Serialized only when present, so `inspect spec
    /// --json` of every other target is unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<RetrySpec>,
    /// Where the provider declared the target, when it knows (e.g. the
    /// buildfile provider's `target()` call in `p/BUILD`).
    ///
    /// **Diagnostics only: never in a def, a run, an env, argv or outputs.**
    /// Moving a declaration down a line, or into a helper, must not change the
    /// moved target's `hashin` (I1); targets that read the edited file rebuild,
    /// as for any edit. It is skipped by serde, and [`SpecSource`] has no `Hash`,
    /// so a driver that hashes its spec cannot pick it up by accident. A
    /// cdylib driver never receives it: the host leaves it out of the
    /// `ParseRequest` it sends.
    #[serde(skip)]
    pub source: Option<SpecSource>,
}

/// Where a provider declared a target: a workspace-relative source file and
/// the span of the call that declared it (the buildfile provider's
/// `target(...)` call, say, in the `.bzl` file when a macro made it).
///
/// Only the file, the call and what the provider recorded of them at
/// evaluation ([`Evaluated`]) are kept, one `Arc`, four `u32`s and 17 bytes
/// per spec: a diagnostic that wants a finer span (one keyword argument) asks
/// the provider for it on the error path. No `Hash` (I1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpecSource {
    file: Arc<str>,
    call: hcore::diagnostic::Span,
    evaluated: Option<Evaluated>,
}

/// What the declaring provider recorded of a [`SpecSource`]'s file and call
/// when it evaluated them, for its own [`SourceIndex`] to check the file as
/// it is now against. A fact of that evaluation, never re-derived from the
/// text: with the content matching, the call at the source's span is the
/// call that declared the target.
///
/// In-process only: it does not cross the plugin ABI (a cdylib provider has
/// no [`SourceIndex`]), and like the rest of a `SpecSource` it reaches no
/// def, hash or run (I1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Evaluated {
    /// A digest of the whole file as it was evaluated. The provider picks
    /// the function, and only its own index compares it, with the same
    /// function over the file it reads then.
    pub content: [u8; 16],
    /// What the call's arguments are.
    pub args: CallArgs,
}

/// What the arguments of a [`SpecSource`]'s call are, as the provider saw
/// the call at evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallArgs {
    /// The target's options (the buildfile provider's `target()` call,
    /// whatever name it was reached by): an option is the keyword argument
    /// of its name, when the call spells it out.
    Options,
    /// Not the target's options: a function's own arguments (a plugin
    /// function that declared the target), so an option is not looked up
    /// among them.
    Other,
}

impl SpecSource {
    /// `file` and `call` as a source, or why not: `file` must be what a
    /// [`SourceLoc`](hcore::diagnostic::SourceLoc) accepts (workspace-relative,
    /// not climbing out with `..`, no control character, under the cap) and
    /// `call` a 1-based, ordered span.
    pub fn checked(file: Arc<str>, call: hcore::diagnostic::Span) -> Result<Self, String> {
        hcore::diagnostic::SourceLoc::check_file(&file)?;
        if !call.is_valid() {
            return Err(format!(
                "the call span {call:?} is not a 1-based, ordered span"
            ));
        }
        Ok(Self {
            file,
            call,
            evaluated: None,
        })
    }

    /// This source, with what its provider recorded at evaluation.
    #[must_use]
    pub fn with_evaluated(self, evaluated: Evaluated) -> Self {
        Self {
            evaluated: Some(evaluated),
            ..self
        }
    }

    /// What the provider recorded at evaluation, when it did: `None` for a
    /// source that crossed the plugin ABI, or one built without it.
    pub fn evaluated(&self) -> Option<Evaluated> {
        self.evaluated
    }

    /// The workspace-relative file the call is in.
    pub fn file(&self) -> &str {
        &self.file
    }

    /// The file, shared.
    pub fn file_arc(&self) -> &Arc<str> {
        &self.file
    }

    /// The declaring call's span.
    pub fn call(&self) -> hcore::diagnostic::Span {
        self.call
    }

    /// Where the declaring call starts: what a diagnostic points at when it
    /// has nothing finer.
    pub fn call_loc(&self) -> hcore::diagnostic::SourceLoc {
        self.call.start_in(&self.file)
    }
}

/// The name of a resource pool a target reserves from (`cpu`, `memory`, or a
/// custom pool such as `docker`): `[a-z][a-z0-9_]{0,63}`.
///
/// The one check of that syntax, shared by the BUILD-file parser
/// ([`Resources::from_config`](crate::driver::Resources::from_config)), the
/// config parser and the wire decoder, so a name one of them accepts is never
/// refused by another. Built only through [`TryFrom`], so holding one is proof
/// the name is well-formed.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct PoolName(String);

impl PoolName {
    /// The longest a pool name may be.
    pub const MAX_LEN: usize = hcore::capacity::MAX_POOL_NAME_LEN;
    /// The CPU pool, in micro-CPUs.
    pub const CPU: &'static str = hcore::capacity::CPU;
    /// The memory pool, in bytes.
    pub const MEMORY: &'static str = hcore::capacity::MEMORY;
    /// The sandbox pool, a count of build sandboxes on disk. The engine's
    /// own: no target declares or reads it.
    pub const SANDBOX: &'static str = hcore::capacity::SANDBOX;

    /// The `cpu` pool.
    pub fn cpu() -> Self {
        Self(Self::CPU.to_string())
    }

    /// The `memory` pool.
    pub fn memory() -> Self {
        Self(Self::MEMORY.to_string())
    }

    /// The `sandbox` pool.
    pub fn sandbox() -> Self {
        Self(Self::SANDBOX.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether `s` is a well-formed pool name, without allocating.
    pub fn is_valid(s: &str) -> bool {
        hcore::capacity::is_pool_name(s)
    }
}

impl TryFrom<String> for PoolName {
    type Error = anyhow::Error;

    fn try_from(s: String) -> anyhow::Result<Self> {
        if Self::is_valid(&s) {
            return Ok(Self(s));
        }
        anyhow::bail!(
            "{s:?} is not a valid pool name: a pool name is a lowercase ASCII letter followed by \
             at most {} lowercase letters, digits or `_`",
            Self::MAX_LEN - 1
        )
    }
}

impl TryFrom<&str> for PoolName {
    type Error = anyhow::Error;

    fn try_from(s: &str) -> anyhow::Result<Self> {
        Self::try_from(s.to_string())
    }
}

impl From<PoolName> for String {
    fn from(p: PoolName) -> Self {
        p.0
    }
}

impl std::fmt::Display for PoolName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::borrow::Borrow<str> for PoolName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

pub trait ProviderExecutor: Send + Sync {
    /// Resolve a target's result.
    ///
    /// Each call routes through `Engine::result_addr`, which adds a
    /// `parent → addr` edge to the request's `DepDag` before any await. That
    /// edge is the engine's sole synchronous cycle check — `DepDag::add_dep`
    /// returns `CycleError` the moment a closing edge is inserted.
    ///
    /// **Do not wrap this call in a provider-internal memoizer keyed on the
    /// `addr`.** A waiter that hits the cache would skip this call, never
    /// register its dep edge, and let a real target-dep cycle silently turn
    /// into a memoizer deadlock instead of a typed `CycleError`. Cache the
    /// parsed/derived output if needed; never the executor call itself.
    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>>;
    /// Resolve all targets matching `m`. `extra_skip` is unioned with the
    /// request's `skip_providers` for this iteration only — used to keep a
    /// provider-emitted target from re-entering its own provider while
    /// resolving query inputs (see `rewrite_query_inputs`).
    ///
    /// Same caveat as `result`: each call resolves matched addrs through
    /// `Engine::get_spec`, which registers `parent → addr` in the `DepDag`.
    /// Do not memoize this on the matcher in a provider — waiters would bypass
    /// the dep registration and a target-dep cycle would hide as a deadlock.
    ///
    /// **Do not call this from [`Provider::list`].** `ListRequest::executor`
    /// hands `list()` this same `query()`, but `list()` itself runs inside one
    /// of an already K-wide concurrent package fan-out; calling back into
    /// `query()` from there nests another K-wide walk under it. The engine's
    /// executor detects and rejects this reentrant call with an error rather
    /// than nesting silently — use [`ProviderExecutor::states_under`] instead,
    /// which is what `list()` implementations that need cross-package state
    /// (e.g. a Go module's variant universe) are for. The refusal is a property
    /// of the executor *instance*, for its entire lifetime — an executor
    /// received via `ListRequest` rejects `query()` even from a spawned task or
    /// after `list()` has returned, so do not retain it for later querying.
    fn query<'a>(
        &'a self,
        m: &'a Matcher,
        extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>>;

    /// Register a `parent → addr` dependency edge without resolving `addr`'s
    /// result. The cache-hit fast path: a provider that already has `addr`'s
    /// derived data still must register the edge (the synchronous cycle check),
    /// but needn't pay for a full `result`. Returns a [`crate::error::CycleError`]
    /// (in the error chain) when the edge closes a cycle.
    ///
    /// Default falls back to `result` (correct, just not cheap); the engine
    /// overrides it with a direct edge insert.
    fn note_dep<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async move { self.result(addr).await.map(|_| ()) })
    }

    /// Fetch the provider states declared for every package **at or under**
    /// `prefix` (each package's own `provider_state`s, all providers) — the
    /// downward subtree, not the upward ancestry that `GetRequest.states`
    /// carries.
    ///
    /// Unlike `result`/`query`, this registers **no** `DepDag` edge: states are
    /// build *configuration*, not a build dependency, so reading them must not
    /// couple the caller into a cycle. Used by a provider that needs config
    /// declared across a whole subtree — e.g. the go plugin gathering a Go
    /// module's variant *universe* (every `variants` declaration under the
    /// `go.mod` root, siblings included) to resolve/enumerate library variants,
    /// which `GetRequest.states` (ancestry-only) cannot supply.
    ///
    /// Default returns empty — real executors (engine, cdylib guest) override it;
    /// test mocks that never gather a subtree can keep the default.
    fn states_under<'a>(
        &'a self,
        _prefix: &'a PkgBuf,
    ) -> BoxFuture<'a, anyhow::Result<Vec<State>>> {
        Box::pin(async move { Ok(Vec::new()) })
    }
}

/// A [`ProviderExecutor`] that resolves nothing — for call sites that build a
/// [`ListRequest`] outside the engine (LSP, tests) where no real callback surface
/// exists. `result`/`query` error if reached; `note_dep`/`states_under` are no-ops.
#[derive(Debug, Default)]
pub struct NoopExecutor;

impl ProviderExecutor for NoopExecutor {
    fn result<'a>(&'a self, addr: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async move { anyhow::bail!("NoopExecutor: cannot resolve {}", addr.format()) })
    }
    fn query<'a>(
        &'a self,
        _m: &'a Matcher,
        _extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async move { anyhow::bail!("NoopExecutor: cannot query") })
    }
}

/// The [`ProviderExecutor`] callback surface, addressed by request scope id
/// instead of carrying the executor inline. Used to route a plugin's callbacks
/// back to the right per-request executor over a transport boundary where the
/// executor itself cannot cross (out-of-process, or a dylib): the host registers
/// each `get`'s executor under a scope id, the plugin's callbacks carry that id,
/// and this trait dispatches them. In-process the implementation is a direct
/// call into the engine executor (no serialization); across a cdylib it is the
/// stable-ABI mirror.
pub trait ScopedExecutor: Send + Sync {
    fn result<'a>(
        &'a self,
        request_id: &'a str,
        addr: &'a Addr,
    ) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>>;
    fn note_dep<'a>(
        &'a self,
        request_id: &'a str,
        addr: &'a Addr,
    ) -> BoxFuture<'a, anyhow::Result<()>>;
    fn query<'a>(
        &'a self,
        request_id: &'a str,
        m: &'a Matcher,
        extra_skip: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>>;
}

pub struct GetRequest {
    pub request_id: String,
    pub addr: Addr,
    pub states: Vec<State>,
    pub executor: Arc<dyn ProviderExecutor>,
}
pub struct GetResponse {
    pub target_spec: TargetSpec,
    /// The target's `doc`/`params`/`attach`/`debug`, beside the spec so no
    /// driver ever receives it (I1). `None` for a target that declares none
    /// of them, which costs no allocation.
    pub meta: Option<Arc<TargetMeta>>,
}

impl GetResponse {
    /// A response with no metadata.
    pub fn new(target_spec: TargetSpec) -> Self {
        Self {
            target_spec,
            meta: None,
        }
    }

    /// A response carrying `meta` beside the spec.
    pub fn with_meta(target_spec: TargetSpec, meta: Option<Arc<TargetMeta>>) -> Self {
        Self { target_spec, meta }
    }
}

pub struct ProbeRequest {
    pub request_id: String,
    pub package: PkgBuf,
}
pub struct ProbeResponse {
    pub states: Vec<State>,
}

pub enum GetError {
    NotFound,
    Other(anyhow::Error),
}

impl std::fmt::Debug for GetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GetError::NotFound => write!(f, "GetError::NotFound"),
            GetError::Other(e) => write!(f, "GetError::Other({:#})", e),
        }
    }
}

/// One keyword argument a provider accepts in a `provider_state(provider="X", …)`
/// call, with its type and docs. Consumed by the BUILD-file LSP for completion and
/// hover of provider-state args.
#[derive(Clone, Debug)]
pub struct StateField {
    pub name: String,
    pub ty: hcore::htvalue::signature::ParamType,
    pub doc: String,
    pub required: bool,
}

/// Declarative description of the state a provider accepts. Returned by
/// [`Provider::state_schema`]; `None` means the provider declares no state schema.
#[derive(Clone, Debug, Default)]
pub struct StateSchema {
    pub fields: Vec<StateField>,
}

pub trait Provider: Send + Sync {
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse>;
    /// The addrs this provider defines in `req.package`, in a **deterministic
    /// order**.
    ///
    /// Unlike [`Provider::list_packages`], this order is *not* canonicalized by
    /// the engine: `Engine::query` yields these addrs as it receives them, they
    /// become `pluginquery`'s `deps`, and they reach the sandbox as the line
    /// order of the staged `input_<origin>.list` / `dep_<group>.list` files.
    /// Returning `HashSet` iteration order — the natural shape when the addrs
    /// come off a filesystem walk — therefore gives the same tree a different
    /// build definition, and a different list-file order, on every run. Sort, or
    /// preserve a stable walk order.
    ///
    /// `req.executor` must not have [`ProviderExecutor::query`] called on it —
    /// not from here, not from a task spawned here, and not later via a retained
    /// copy: the refusal is for the executor instance's lifetime. See that
    /// method's doc for why. Use [`ProviderExecutor::states_under`] for
    /// cross-package state instead.
    ///
    /// Each entry may carry [`ListedFacts`], and the engine **trusts a listed
    /// No**: a candidate whose facts rule it out of a query is dropped without
    /// `get` — on selection walks and in the dep set of a query target alike. A
    /// listed Yes is only a candidate; its existence is confirmed as for any
    /// other entry. Two obligations follow:
    ///
    /// - **Exact means exact.** A known field equals what `get` (labels,
    ///   driver) or the def's `parse` (`has_codegen`) gives that addr under
    ///   `req.states`, if the addr resolves. Leave a field unknown rather than
    ///   guess; `heph validate` reports every difference.
    /// - **The provider that resolves an addr also lists its name, and agrees
    ///   with itself.** Every provider that lists an addr's name in the package
    ///   describes that addr: by its listing of that exact addr if it has one,
    ///   else by what all of its listings of that name agree on (its `get` may
    ///   answer the name whatever the args). A field decides only where every
    ///   such description knows it and they agree. So a provider whose `get`
    ///   answers a name it never listed lets another provider's facts decide
    ///   for its target, and an addr it resolves but does not list exactly must
    ///   agree with all of its listings of that name. `heph validate` reports
    ///   both.
    fn list<'a>(
        &'a self,
        req: ListRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>>;
    /// The packages this provider knows about.
    ///
    /// The order returned here is **not** observable: `Engine::packages` sorts
    /// each provider's block before merging it, so a `HashSet`-order listing is
    /// as good as a sorted one. That was not always true — this order reaches a
    /// def hash (`query` → `pluginquery`'s `deps` → `plugingroup` folds them in
    /// order) and the sandbox's list-file line order, so a per-process hash seed
    /// used to leak straight into a build definition. The engine now canonicalizes
    /// it centrally rather than trusting every provider, in-tree or third-party,
    /// to get it right.
    ///
    /// Notes for plugin authors:
    ///
    /// - The guarantee covers *this return value* and nothing else. A provider
    ///   that surfaces the same list through another channel that reaches a spec
    ///   or def — as the buildfile provider does via the `heph.core.packages()`
    ///   builtin, whose result lands in a target's config verbatim — still owns
    ///   the order on that channel. Do not drop a sort that is feeding one.
    /// - The guarantee is a property of the *host*, and there is no version
    ///   negotiation for it. A plugin that stops sorting because the host sorts
    ///   will behave nondeterministically again under a host older than this
    ///   change.
    fn list_packages<'a>(
        &'a self,
        req: ListPackagesRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<
        'a,
        anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
    >;
    fn get<'a>(
        &'a self,
        req: GetRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>>;
    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        ctoken: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>>;

    /// Optional: the keyword args this provider accepts in a
    /// `provider_state(provider="<name>", …)` call, so the BUILD-file LSP can
    /// complete and document them. Default: none.
    fn state_schema(&self) -> Option<StateSchema> {
        None
    }

    /// The address args this provider gives its own targets: the keys that
    /// name *which* of its targets an address means (plugin-go's `v`, fs's
    /// `f`), read by its `get` rather than bound by a caller. Read once, when
    /// the provider is registered.
    ///
    /// The engine checks every address against it at `get`, for every
    /// provider: an arg is accepted only when it is one of these, an arg the
    /// target is listed with ([`TargetMeta::listed_args`]), or a param the
    /// target declares. Anything else is refused, typed, naming what is
    /// accepted. Default: none, so a provider's targets take only their
    /// params.
    fn address_args(&self) -> Vec<String> {
        Vec::new()
    }

    /// Optional, on the error path only: an index of the workspace-relative
    /// source `file` that finds an option inside a call this provider
    /// reported as a [`SpecSource`] ([`SourceIndex::locate`]). The engine
    /// asks once per file per request, however many diagnostics point into
    /// it, so a provider may parse the file here and nowhere else.
    ///
    /// The engine calls it on its blocking pool, so it may block (read and
    /// parse the file). It must not call back into the engine: it runs
    /// while a diagnostic is being built, and other diagnostics about the
    /// same file wait for it.
    ///
    /// A file that no longer reads, or whose content is not what was
    /// evaluated, still gets an index, one whose
    /// [`locate`](SourceIndex::locate) is [`Located::Changed`]: `None` says
    /// the provider cannot index the file, not that it changed.
    ///
    /// Default: none, and diagnostics point at the call. An in-process seam:
    /// a cdylib provider keeps the default.
    fn source_index(&self, _file: &str) -> Option<Arc<dyn SourceIndex>> {
        None
    }
}

/// What [`Provider::source_index`] returns: one source file, read as it is
/// now. Diagnostics only (I1), like [`SpecSource`].
pub trait SourceIndex: Send + Sync {
    /// Where option `field` (a driver config key, `driver`, …) is in
    /// `source`, the call that declared the target: its span, or the call
    /// alone (`field` `None`, or an option the call does not spell out); or
    /// [`Located::Changed`] when the file is not the one evaluated, by the
    /// [`Evaluated`] facts the provider recorded then (its content differs,
    /// it is gone or no longer reads, or the source has no such record).
    /// The text is never what decides that the file is unchanged.
    fn locate(&self, source: &SpecSource, field: Option<&str>) -> Located;
}

/// What [`SourceIndex::locate`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Located {
    /// The option's span, in the call as evaluated.
    Field(hcore::diagnostic::Span),
    /// The call is there as evaluated, and nothing finer was found: a
    /// diagnostic points at the call.
    Call,
    /// The file changed since it was evaluated, under the call: a
    /// diagnostic points at the call as evaluated and says so.
    Changed,
}

/// Where a diagnostic about a declaration points: its option, else its
/// call, as the spec's [`SpecSource`] has it; and whether the file changed
/// since it was evaluated, so the location may no longer be where the text
/// is now ([`Located::Changed`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclAt {
    pub loc: hcore::diagnostic::SourceLoc,
    pub changed: bool,
}

impl DeclAt {
    /// What a message says of a location in a file that changed.
    pub const CHANGED: &'static str = "file changed since evaluation";

    /// The location a diagnostic about the declaration carries: `loc`,
    /// [`stale`](hcore::diagnostic::SourceLoc::stale) when the file changed.
    pub fn location(&self) -> hcore::diagnostic::SourceLoc {
        hcore::diagnostic::SourceLoc {
            stale: self.changed,
            ..self.loc.clone()
        }
    }

    /// Where `located` points in `source`'s file.
    pub fn new(source: &SpecSource, located: Located) -> Self {
        match located {
            Located::Field(span) => Self {
                loc: span.start_in(source.file()),
                changed: false,
            },
            Located::Call => Self {
                loc: source.call_loc(),
                changed: false,
            },
            Located::Changed => Self {
                loc: source.call_loc(),
                changed: true,
            },
        }
    }
}

impl std::fmt::Display for DeclAt {
    /// `c/BUILD:2:5`, and `, file changed since evaluation` after it when
    /// the file changed.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.loc)?;
        if self.changed {
            write!(f, ", {}", Self::CHANGED)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::diagnostic::Span;

    fn span(l: u32, c: u32, el: u32, ec: u32) -> Span {
        Span {
            start_line: l,
            start_col: c,
            end_line: el,
            end_col: ec,
        }
    }

    /// I1: serde never carries where a target was declared, so a driver that
    /// hashes its spec's serde form hashes the same bytes wherever the target
    /// moves; and a payload written without the field decodes.
    #[test]
    fn target_spec_serde_skips_source() {
        let mut spec = TargetSpec {
            addr: hmodel::htaddr::parse_addr("//p:t").unwrap(),
            driver: "exec".into(),
            ..Default::default()
        };
        let bare = serde_json::to_string(&spec).unwrap();
        spec.source = Some(SpecSource::checked("p/BUILD".into(), span(4, 1, 6, 2)).unwrap());
        let with = serde_json::to_string(&spec).unwrap();
        assert_eq!(bare, with, "the source is not serialized");
        assert!(!with.contains("p/BUILD"), "{with}");
        let back: TargetSpec = serde_json::from_str(&with).unwrap();
        assert!(back.source.is_none());
        assert_eq!(back.addr, spec.addr);
    }

    #[test]
    fn spec_source_refuses_what_a_location_refuses() {
        for file in ["", "/ws/p/BUILD", "../p/BUILD", "p/../../x", "p/\x1bBUILD"] {
            assert!(
                SpecSource::checked(file.into(), span(1, 1, 1, 2)).is_err(),
                "{file:?}"
            );
        }
        for bad in [
            span(0, 1, 1, 1),
            span(1, 0, 1, 1),
            span(2, 1, 1, 1),
            span(1, 5, 1, 4),
        ] {
            assert!(
                SpecSource::checked("p/BUILD".into(), bad).is_err(),
                "{bad:?}"
            );
        }
        let s = SpecSource::checked("p/BUILD".into(), span(3, 5, 3, 9)).unwrap();
        assert_eq!(s.call_loc().to_string(), "p/BUILD:3:5");
    }
}
