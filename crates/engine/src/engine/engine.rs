use crate::engine::config::Config;
use crate::engine::config_yaml::{FuseConfig, Options};
use crate::engine::driver::Driver as SDKDriver;
use crate::engine::driver_managed::ManagedDriver as SDKManagedDriver;
use crate::engine::hook::Hook as SDKHook;
use crate::engine::local_cache::LocalCache;
use crate::engine::local_cache_mem::LocalCacheMem;
use crate::engine::local_cache_sqlite::LocalCacheSQLite;
use crate::engine::plugin_claims::Claimant;
use crate::engine::provider::Provider as SDKProvider;
use crate::engine::request_state::RequestState;
use crate::engine::result_lock::ResultLock;
use crate::engine::{driver, provider};
use anyhow::Context;
use hlock::hlock::{FLock, FWriteGuard, Lock};
use hmodel::htpkg::{PkgBuf, join_rel_checked_pkg};
use hplugin::function::{FunctionRegistry, FunctionSlot, PluginFnDef};
use hplugin_host::connection::PluginConnection;
use hsandboxfuse as sandboxfuse;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tracing::{error, warn};

/// Context the engine injects when constructing any plugin (provider, driver, or
/// managed driver — whether registered directly or through a factory): the
/// workspace root plus the filesystem-skip config every tree walk must honor.
/// `fs.skip` entries are split by the engine into literal directories ([`skip_dirs`])
/// and glob patterns ([`skip_globs`]).
///
/// [`skip_dirs`]: PluginInit::skip_dirs
/// [`skip_globs`]: PluginInit::skip_globs
pub struct PluginInit {
    /// The plugin's name: its registration key (a builtin) or its manifest's
    /// `name` (a cdylib). Its `heph.<name>` namespace and the prefix of every
    /// component's name — handed over for a plugin that wants it in messages.
    pub name: String,
    pub root: PathBuf,
    /// The resolved heph home — the in-process counterpart of the cdylib
    /// `CreateConfig.home`.
    pub home: crate::engine::HomeDir,
    /// Absolute directories to prune by exact path: the heph home plus the
    /// literal (non-glob) `fs.skip` entries, resolved relative to the repo root.
    pub skip_dirs: Vec<PathBuf>,
    /// Workspace-relative `fs.skip` glob patterns (e.g. `**/node_modules/**`),
    /// matched against entry paths.
    pub skip_globs: Vec<String>,
    /// Shared cross-run filesystem-walk cache for tree-walking plugins.
    pub walker: Arc<hwalk::CachedWalker>,
    /// This checkout's codegen file index, the engine's one strong `Arc`.
    /// Built before any plugin (nothing opened, no disk access); the engine
    /// opens its db, if one exists, in the opening step at the start of the
    /// first request that can reach a reader, before any provider evaluates a
    /// source file and before any target runs, so a lookup finds it open. A lookup that somehow ran first
    /// would open it itself (`CodegenIndex::snapshot` opens a db that
    /// appeared), so the order is a cost, never a correctness, matter.
    pub codegen_index: Arc<hwalk::codegen_index::CodegenIndex>,
    /// The engine's runtime — what an in-process plugin's memoizers spawn
    /// their computations on. Handed to the plugin, never discovered by it
    /// (a cdylib plugin uses its own runtime instead; this field serves the
    /// in-process construction path).
    pub runtime: tokio::runtime::Handle,
    /// This engine's function registry, for a plugin whose functions call
    /// another plugin's (`heph.<plugin>.<fn>` by `(plugin, fn)`). Unsealed while
    /// plugins register — reading it then is an error — and sealed before any
    /// provider evaluates a source file. Per engine: never share it across
    /// engines.
    pub functions: Arc<FunctionSlot>,
    /// Every registered driver's schema, sealed with [`Self::functions`]: an
    /// error to read before. A provider may expose it to its source files;
    /// the buildfile plugin, for example, builds `heph.types.<driver>.Kwargs`
    /// from it.
    ///
    /// **A plugin must never fold it into a def hash**, nor into anything an
    /// ordinary target's def is built from: every def would then move when any
    /// plugin adds, drops or retypes a driver field. Only a target whose output
    /// is a verdict over the schemas (the buildfile lint check) may key on a
    /// digest of what it reads from them.
    pub drivers: Arc<hplugin::driver::DriverSchemaSlot>,
}

/// True if `entry` contains wax glob metacharacters — used to split `fs.skip`
/// into literal directories vs glob patterns.
pub(crate) fn is_skip_glob(entry: &str) -> bool {
    entry.contains(['*', '?', '[', ']', '{', '}'])
}

/// Normalizes a `fs.skip` entry to a root-relative path: a leading `./` (the
/// "current dir" form, e.g. `./node_modules`) is dropped so it resolves the same
/// as the bare form.
pub(crate) fn normalize_skip(entry: &str) -> &str {
    entry.strip_prefix("./").unwrap_or(entry)
}

/// What [`Engine::skip_dirs`] answers, readable before the engine exists.
fn skip_dirs(cfg: &Config, home: &Path) -> Vec<PathBuf> {
    let mut dirs = vec![home.to_path_buf()];
    dirs.extend(
        cfg.fs_skip
            .iter()
            .filter(|e| !is_skip_glob(e))
            .map(|rel| cfg.root.join(normalize_skip(rel))),
    );
    dirs
}

/// What [`Engine::skip_globs`] answers, readable before the engine exists.
fn skip_globs(cfg: &Config) -> Vec<String> {
    std::iter::once(hwalk::GIT_SKIP_GLOB.to_string())
        .chain(
            cfg.fs_skip
                .iter()
                .filter(|e| is_skip_glob(e))
                .map(|e| normalize_skip(e).to_string()),
        )
        .collect()
}

/// One driver a plugin ships: a plain [`SDKDriver`], or a [`SDKManagedDriver`]
/// the engine wraps in its sandbox bridge.
pub enum PluginDriver {
    Plain(Box<dyn SDKDriver>),
    Managed(Box<dyn SDKManagedDriver>),
}

/// Everything one plugin contributes. It carries no name: the engine supplies
/// it from the registration key (a builtin) or the manifest (a cdylib), and
/// names each component after it — `<plugin>` for a component that reports no
/// local name (or one equal to the plugin's), `<plugin>.<local>` otherwise.
#[derive(Default)]
pub struct PluginParts {
    pub provider: Option<Box<dyn SDKProvider>>,
    pub drivers: Vec<PluginDriver>,
    /// The functions providers expose to the source files they evaluate,
    /// `heph.<plugin>.<fn>` (e.g. in the buildfile provider's BUILD file). A
    /// plugin may have
    /// functions and no provider at all.
    pub functions: Vec<PluginFnDef>,
    pub hooks: Vec<Arc<dyn SDKHook>>,
    pub runners: Vec<Arc<dyn hexecrunner::registry::ExecRunner>>,
    /// Credential presenters, each reachable as `<plugin>.<local>`.
    pub presenters: Vec<Arc<dyn hplugin::credential::CredentialPresenter>>,
    /// What the plugin declares about credentials as a whole (CI detectors,
    /// identity-token providers), presenters or not.
    pub credential_decl: hplugin::credential::PluginCredentialDecl,
    /// Credential source kinds, each reachable as `<plugin>.<local>`.
    pub sources: Vec<Arc<dyn hplugin::credential::source::CredentialSource>>,
    /// Remote cache backends, each serving the URI schemes it declares.
    pub cache_backends: Vec<Arc<dyn hplugin::cache_backend::CacheBackendFactory>>,
    /// Hosts that run manifest plugins' entries, each reachable as
    /// `<plugin>.<local>`. Only a builtin may return them: a plugin loaded
    /// from a manifest that does is refused.
    pub hosts: Vec<crate::engine::plugin_host::HostDef>,
    /// What has to live for as long as the engine may use the plugin, opaque
    /// to it. Dropped once the engine has ended, after its runners' shutdowns:
    /// a native library's ends the processes the library started.
    pub holds: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    /// The kinds of which this heph and the plugin cannot share components,
    /// each once, and why: whoever names such a component is told.
    pub left_out: Vec<(crate::engine::plugin_host::ComponentKind, String)>,
    /// What a manifest plugin and this heph have between them, each with the
    /// host that made it, by its full name. A host that has nothing to agree
    /// on with a plugin gives none.
    pub connections: Vec<(String, PluginConnection)>,
}

/// The plugin of a component named `<plugin>[.<local>]`.
pub(crate) fn plugin_of(component: &str) -> &str {
    component
        .split_once('.')
        .map_or(component, |(plugin, _)| plugin)
}

impl PluginParts {
    pub fn with_cache_backends(
        mut self,
        cache_backends: Vec<Arc<dyn hplugin::cache_backend::CacheBackendFactory>>,
    ) -> Self {
        self.cache_backends.extend(cache_backends);
        self
    }

    pub fn with_sources(
        mut self,
        sources: Vec<Arc<dyn hplugin::credential::source::CredentialSource>>,
    ) -> Self {
        self.sources.extend(sources);
        self
    }

    pub fn with_presenters(
        mut self,
        presenters: Vec<Arc<dyn hplugin::credential::CredentialPresenter>>,
    ) -> Self {
        self.presenters.extend(presenters);
        self
    }

    pub fn with_credential_decl(mut self, decl: hplugin::credential::PluginCredentialDecl) -> Self {
        self.credential_decl = decl;
        self
    }

    pub fn with_functions(mut self, functions: Vec<PluginFnDef>) -> Self {
        self.functions.extend(functions);
        self
    }

    pub fn with_provider(mut self, provider: Box<dyn SDKProvider>) -> Self {
        self.provider = Some(provider);
        self
    }

    pub fn with_driver(mut self, driver: Box<dyn SDKDriver>) -> Self {
        self.drivers.push(PluginDriver::Plain(driver));
        self
    }

    pub fn with_managed_driver(mut self, driver: Box<dyn SDKManagedDriver>) -> Self {
        self.drivers.push(PluginDriver::Managed(driver));
        self
    }
}

/// A YAML-selected builtin: built from the [`PluginInit`] context and the
/// plugin's `options:` when a `plugins: - { builtin: <name> }` entry names it.
pub type PluginFactory =
    Box<dyn FnOnce(&PluginInit, &Options) -> anyhow::Result<PluginParts> + Send + Sync>;

/// One registered plugin and the full name of each component it contributed —
/// what `heph tool plugin list` lists.
#[derive(Debug, Clone, serde::Serialize)]
pub struct PluginInfo {
    pub name: String,
    /// Where it came from: `builtin plugin "fs"`, or a cdylib's path and manifest.
    pub source: String,
    pub provider: Option<String>,
    pub drivers: Vec<String>,
    /// As a source file calls them: `heph.<plugin>.<fn>`.
    pub functions: Vec<String>,
    pub runners: Vec<String>,
    pub hooks: usize,
    /// The remote cache backends it serves, sorted by name.
    pub cache_backends: Vec<CacheBackendInfo>,
    /// The full name of each credential presenter it contributed.
    pub presenters: Vec<String>,
    /// The full name of each credential source it contributed.
    pub sources: Vec<String>,
    /// The hosts it registered, as manifests name them: `<plugin>.<local>`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub hosts: Vec<String>,
    /// As [`PluginParts::connections`]. Whoever prints them says them in its
    /// own form.
    #[serde(skip)]
    pub connections: Vec<(String, PluginConnection)>,
}

/// One remote cache backend in [`PluginInfo::cache_backends`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct CacheBackendInfo {
    /// `<plugin>` or `<plugin>.<local>`.
    pub name: String,
    /// The URI schemes it serves, without `://`, as it declared them.
    pub schemes: Vec<String>,
    /// The `https://` hosts it claims, as it declared them: a cache on one
    /// is refused, naming the URI on [`schemes`](Self::schemes).
    pub https_hosts: Vec<HttpsHostInfo>,
}

/// One `https://` host suffix in [`CacheBackendInfo::https_hosts`].
#[derive(Debug, Clone, serde::Serialize)]
pub struct HttpsHostInfo {
    /// The host suffix, lower case, matched on a label boundary.
    pub suffix: String,
    /// The patterns of the hosts under [`suffix`](Self::suffix) it claims,
    /// over the whole host: `*` is a run within one label, `**` any run,
    /// `{name}` a non-empty one. A host
    /// under the suffix that none matches is not claimed.
    pub hosts: Vec<String>,
}

/// The name every provider/driver is reachable under: `<plugin>` when the
/// component reports no local name (or its plugin's own), `<plugin>.<local>`
/// otherwise. One rule for every component, identity-token providers
/// included, so it lives beside the function registry.
pub use hplugin::function::component_name;

/// The rule a plugin name follows: it is the `heph.<name>` namespace source
/// files call its functions under, so it must be an identifier segment in
/// the languages providers evaluate (the buildfile plugin's, for example).
pub const PLUGIN_NAME_RULE: &str = hplugin::function::NAME_RULE;

/// `PluginInit.name` for the test-only bare registrations, whose plugin is
/// named after the component they construct — so not known until it exists.
const BARE_PLUGIN_NAME: &str = "";

/// Names no plugin may take: heph's own static `heph.<name>` namespaces
/// (`core`, `types`), which a plugin's namespace would collide with.
const RESERVED_PLUGIN_NAMES: &[&str] = hplugin::function::STATIC_NAMESPACES;

use hplugin::function::is_valid_name_segment;

/// The full name of a component `kind` ("provider"/"driver") reporting the
/// local name `local`, inside plugin `plugin`. A local name follows the same
/// character rule as a plugin name, so `<plugin>.<local>` stays unambiguous.
fn resolve_component_name(plugin: &str, local: &str, kind: &str) -> anyhow::Result<String> {
    if !local.is_empty() && !is_valid_name_segment(local) {
        anyhow::bail!(
            "plugin {plugin:?} has a {kind} with local name {local:?}; a local name must match \
             `{PLUGIN_NAME_RULE}` (or be empty, to be reachable as {plugin:?})"
        );
    }
    Ok(component_name(plugin, local))
}

/// Names no plugin may take that are not `heph.<name>` namespaces of a BUILD
/// file, so they stay out of [`RESERVED_PLUGIN_NAMES`] (which the LSP offers
/// as completions and the function-ref check skips), each with its reason:
/// `plugin` is a plugin module's own handle, `heph.plugin`; `heph` keeps a
/// packed plugin's files apart from heph's own `heph-<name>-plugin…`
/// release files.
const RESERVED_OTHER_PLUGIN_NAMES: &[(&str, &str)] = &[
    (
        "plugin",
        "it is `heph.plugin`, a plugin module's handle on its own plugin",
    ),
    (
        "heph",
        "a packed plugin's files would collide with heph's own `heph-<name>-plugin` release files",
    ),
];

/// Checks a plugin name against the naming rule and the reserved set.
pub fn validate_plugin_name(name: &str) -> anyhow::Result<()> {
    if RESERVED_PLUGIN_NAMES.contains(&name) {
        anyhow::bail!(
            "plugin name {name:?} is reserved (it is the built-in `heph.{name}` namespace); \
             choose another name"
        );
    }
    if let Some((_, why)) = RESERVED_OTHER_PLUGIN_NAMES.iter().find(|(n, _)| *n == name) {
        anyhow::bail!("plugin name {name:?} is reserved ({why}); choose another name");
    }
    if !is_valid_name_segment(name) {
        anyhow::bail!(
            "invalid plugin name {name:?}: a plugin name must match `{PLUGIN_NAME_RULE}`, \
             because it is the plugin's `heph.<name>` namespace"
        );
    }
    Ok(())
}

pub struct Engine {
    pub(crate) cfg: Config,
    pub(crate) local_cache: Arc<dyn LocalCache>,
    /// Mem-only store for `tmp`/uncacheable revisions. Small entries live in
    /// memory and never touch the SQLite WAL; entries over the per-entry cap
    /// spill to `local_cache`. See [`LocalCacheTmp`]. Concrete, for the
    /// approval gate's [`LocalCacheTmp::persist_revision`].
    pub(crate) local_cache_tmp: Arc<crate::engine::local_cache_tmp::LocalCacheTmp>,
    /// The durable tier's sqlite store, also inside `local_cache`, kept by its
    /// concrete type so [`Engine::invoke`] can drain its write-behind queue
    /// before an entrypoint's tool starts (D43).
    pub(crate) sqlite_writes: Arc<LocalCacheSQLite>,
    /// The clock a root request's start and a local entry's `written_at` are
    /// both read off (D27); shared with the sqlite tier.
    pub(crate) wall_clock: Arc<crate::engine::wall_clock::WallClock>,
    /// The brake on the durable sqlite tier's writer thread, for
    /// [`hold_local_cache_writes`](Self::hold_local_cache_writes).
    #[cfg(any(test, feature = "test-support"))]
    sqlite_writer_gate: Arc<crate::engine::local_cache_sqlite::WriterGate>,
    /// Test-only: runs after every non-frozen codegen write-back, before the
    /// fixpoint recompute re-reads the tree, for
    /// [`set_codegen_written_hook`](Self::set_codegen_written_hook).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) codegen_written_hook: Option<CodegenWrittenHook>,
    /// Test-only: package listings reconciled by walks
    /// ([`listing_merges`](Self::listing_merges)).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) listing_merges: std::sync::atomic::AtomicU64,
    /// Shared cross-run filesystem-walk cache (separate `fswalk.db`), handed to
    /// tree-walking plugins via [`PluginInit`].
    pub(crate) walker: Arc<hwalk::CachedWalker>,
    /// This checkout's codegen file index (see [`PluginInit::codegen_index`]).
    pub(crate) codegen_index: Arc<hwalk::codegen_index::CodegenIndex>,
    /// Set once the opening step has run: [`Engine::open_codegen_index`].
    pub(crate) codegen_index_opened: tokio::sync::OnceCell<()>,
    /// The engine-wide skip set ([`Engine::skip_dirs`], [`Engine::skip_globs`]),
    /// shared with the `fs` plugin. Its matchers compile on first use.
    ignore: Arc<hwalk::Ignore>,
    /// The one way this engine's commands read the provenance xattr an older
    /// heph stamped: [`Engine::xattr_probe`].
    pub(crate) xattr_probe: Arc<dyn hwalk::codegen_index::import::XattrProbe>,
    /// The codegen index's target, section and import locks.
    pub(crate) codegen_locks: crate::engine::codegen_lock::CodegenLocks,
    /// The no-section write-back hint was printed by this engine. `meta`
    /// records it for later runs, but two write-backs of one run can both
    /// read it unset before either commits; this prints it once.
    pub(crate) codegen_no_section_hint_printed: std::sync::atomic::AtomicBool,

    pub(crate) providers: Vec<Arc<Provider>>,
    pub providers_by_name: HashMap<String, Arc<Provider>>,
    pub(crate) drivers: Vec<Arc<Driver>>,
    pub drivers_by_name: HashMap<String, Arc<Driver>>,

    /// Registered build-event hooks. Fed every emitted `BuildEvent` (see
    /// `RequestState::emit`); unlike providers/drivers they are never queried,
    /// only observed. Usually empty (a cheap no-op on the emit hot path).
    pub(crate) hooks: Vec<Arc<dyn SDKHook>>,

    /// Credential presenters, by component (`<plugin>.<local>`), each with the
    /// declaration it gave at registration, already checked.
    /// Shared with each command flight, which holds the engine weakly.
    pub(crate) presenters: Arc<crate::engine::credential_presenter::PresenterRegistry>,

    /// Credential source kinds, by component (`<plugin>.<local>`).
    pub(crate) credential_sources:
        HashMap<String, Arc<dyn hplugin::credential::source::CredentialSource>>,
    /// Plugin → why it is loaded without its drivers, and its sources
    /// ([`PluginParts::left_out`]).
    drivers_left_out: HashMap<String, String>,
    sources_left_out: HashMap<String, String>,
    /// What each of them answered when asked for its sign-in.
    pub(crate) declared_sign_ins: crate::engine::credential::DeclaredSignIns,
    /// The locks on per-user sign-in states, made on first use: one
    /// instance, so the in-process backend excludes as the file one does.
    pub(crate) sign_in_locks: std::sync::OnceLock<crate::engine::credential_state::StateLocks>,
    /// How many times a sign-in state's generation was read from disk: what
    /// a test counts to prove it is read once per run.
    pub(crate) sign_in_generation_reads: std::sync::atomic::AtomicUsize,

    /// Live root requests by id. Shared (`Arc`) with the fs plugin's codegen
    /// reporter, which routes an event to its request without holding the
    /// engine (see `EngineCodegenReport`).
    pub requests: crate::engine::request_state::RequestRegistry,
    /// Every live request's cancellation token, by request id, for
    /// [`cancel_all_requests`](Engine::cancel_all_requests). Not read through
    /// `requests`: that holds the *root* `RequestState`, which the command
    /// drops when it returns, while its data — and the work riding on it, a
    /// remote upload holding a child state — lives on to the exit-time drain.
    /// Removed when the data drops.
    pub(crate) request_ctokens: Mutex<HashMap<String, hcore::hasync::StdCancellationToken>>,
    /// The runs going on, by run id: what the runner host answers from.
    pub(crate) live_runs: crate::engine::execrunner_host::LiveRuns,
    /// Every exec runner this host knows, by name: `local`, `wrap`, `session`.
    ///
    /// Builtins only. A plugin that wants agent mode does not implement a
    /// runner — it emits a `runner.json` naming `session` with the argv that
    /// enters its environment, and the descriptor passing, cancellation and
    /// pooling are shared. Both in-tree plugins that run targets somewhere else
    /// (a dev shell, a container) work that way, which is why there is no ABI surface for a
    /// plugin-exported runner.
    ///
    /// Held behind an `Arc` so `install_exec_runner_host` can hand the resolver
    /// a clone.
    pub(crate) exec_runners: Arc<hexecrunner::registry::RunnerRegistry>,
    /// What [`Engine::close`] and `Drop` do, once between them. Shared with
    /// each [`EngineEnding`](crate::engine::EngineEnding).
    pub(crate) end: Arc<crate::engine::engine_end::EngineEnd>,
    /// The workspace's heph home, as resolved into the [`Config`].
    pub home: crate::engine::HomeDir,
    /// The runtime every request's memoizers spawn their computations on.
    /// Captured once at construction — the engine is handed its runtime, the
    /// memoizers never discover one at spawn time.
    pub(crate) runtime: tokio::runtime::Handle,
    /// Execute admission: a target runs once what it reserves fits every pool
    /// it names. Built on first admission (see [`EnginePools`]).
    ///
    /// [`EnginePools`]: crate::engine::resource_pool::EnginePools
    pub(crate) pools: Arc<crate::engine::resource_pool::EnginePools>,
    /// The `cpu` capacity, in CPUs (rounded up), announced to clients as the
    /// `RequestConfig` build event's `max_workers`.
    pub(crate) max_workers: usize,
    /// What each sandbox removal holding a `sandbox` slot waits for first
    /// ([`set_sandbox_removal_delay`](Self::set_sandbox_removal_delay),
    /// [`set_sandbox_removal_gate`](Self::set_sandbox_removal_gate)).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) sandbox_removal_hold: crate::engine::sandbox_cleaner::RemovalHold,
    /// What each invocation sandbox's teardown waits for first, its locks
    /// held ([`set_invocation_teardown_gate`](Self::set_invocation_teardown_gate)).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) invocation_teardown_hold: crate::engine::sandbox_cleaner::RemovalHold,
    /// FUSE lower and upper roots the engine maps a build's sandbox paths
    /// through as though a mount were up, without one
    /// ([`set_fake_fuse_dirs`](Self::set_fake_fuse_dirs)).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fake_fuse_dirs: Option<(PathBuf, PathBuf)>,
    /// The refresh-ahead timer's floor and slice: the default in a binary,
    /// shrunk by a test ([`set_refresh_timing`](Self::set_refresh_timing)).
    /// Never hashed (R-I10).
    pub(crate) refresh_timing: crate::engine::credential_refresh::Timing,
    /// How wide the engine's own fan-outs run (top-level spawns, the gc and
    /// clean loops): `2 × parallelism`, independent of the `cpu` capacity, so
    /// `-j 1` does not serialise them.
    pub(crate) fan_out: usize,
    /// How long an admission waits before it is announced
    /// (`AdmissionWaitStart`): the result-lock notice threshold, settable in
    /// tests only ([`Engine::set_admission_notice`]).
    pub(crate) admission_notice: std::time::Duration,
    /// How long a run past its `timeout` has to stop after it is cancelled
    /// before the engine abandons it
    /// ([`run_timeout::GRACE`](crate::engine::run_timeout::GRACE)), settable
    /// in tests only ([`Engine::set_timeout_grace`]).
    pub(crate) timeout_grace: std::time::Duration,

    /// YAML-selected builtins, by plugin name; consumed when applied.
    pub(crate) plugin_factories: HashMap<String, PluginFactory>,
    /// Every registered plugin, by name: where it came from (for the
    /// duplicate-name error, which names both sources) and its components.
    pub(crate) plugins: HashMap<String, PluginInfo>,
    /// Every registered plugin host by full name, `core.native` first.
    pub(crate) hosts: crate::engine::plugin_host::HostRegistry,
    /// Each manifest plugin's asset tree, by plugin name: kept for the
    /// engine's life, so every start-up asset stays held (I5).
    pub(crate) plugin_trees: HashMap<String, Arc<crate::engine::plugin_host::PluginAssets>>,
    /// Each manifest plugin's manifest, base and tree, for its
    /// `//@heph/plugin/<plugin>` file targets.
    pub(crate) plugin_files: Arc<crate::engine::plugin_files::PluginFiles>,
    /// Which plugins are left out instead of failing the load, and the ones
    /// that were. See `Engine::leave_out_refused_plugins`.
    pub(crate) leaves_out: crate::engine::plugin_load::LeavesOut,
    pub(crate) refused_plugins: Vec<crate::engine::RefusedPlugin>,
    pub(crate) failed_plugins: Vec<crate::engine::FailedPlugin>,

    /// Process-wide FUSE sandbox state. Mount is eager — attempted in
    /// `Engine::new` so the bridge gets a ready `LayeredFs` at
    /// construction (or `None` when unsupported in Auto mode).
    pub(crate) fuse: Arc<EngineFuse>,

    /// Each target's last failure log, under `<home>/failures/`. Diagnostics
    /// only — see [`crate::engine::failure_slot`].
    pub(crate) failure_slots: crate::engine::failure_slot::FailureSlots,

    /// Each captured run's live log, under `<home>/runs/<id>/`. Diagnostics
    /// only — see [`crate::engine::run_log`].
    pub(crate) run_logs: crate::engine::run_log::RunLogs,
    /// One remote `Log` fetch at a time per `(addr, hashin)`, so concurrent
    /// opens of a remote hit's log pull its blob once. In-process: another
    /// heph's fetch is caught by the `exists_local` re-check after it.
    pub(crate) log_fetches:
        hlock::hlock::KeyedLock<(hmodel::htaddr::Addr, String), hlock::hlock::MemLock>,

    /// Guards the execute phase so at most one execute runs per target addr at
    /// a time (cross-process with the filesystem backend, in-process with mem).
    pub(crate) result_lock: ResultLock,
    /// Shared by every resolution in progress; see
    /// [`home_lock`](crate::engine::home_lock).
    pub(crate) home_lock: crate::engine::home_lock::HomeLock,
    pub(crate) scratch_lock: crate::engine::scratch::ScratchLock,

    /// Acquired credential material, per process. Not a `Memoizer`: material
    /// expires, and a memoized cell is computed once and kept forever. See
    /// [`CredentialCache`](crate::engine::credential::CredentialCache).
    pub(crate) credential_cache: crate::engine::credential::CredentialCache,
    /// The parent of every credential command flight's token, cancelled when
    /// the engine drops: a flight no waiter is attached to (D-W12) still ends
    /// with the engine, and its command with it (§10 A2).
    pub(crate) credential_flights: hcore::hasync::StdCancellationToken,
    /// `W`, in milliseconds: how long a refresh waits on a flight that waits
    /// for another process's credential lock (D33), and the remote cache
    /// client's whole refresh wait (D-W5). [`LAPSE_LOCK_WAIT`] unless a test
    /// set it (D-W19); per engine, so parallel tests do not share it.
    ///
    /// [`LAPSE_LOCK_WAIT`]: crate::engine::cache_credential::LAPSE_LOCK_WAIT
    pub(crate) lapse_lock_wait: std::sync::atomic::AtomicU64,
    /// Test-only: the permits this engine's top-level refreshes take in
    /// place of the process's [`REFRESH_CLI_MAX`], once a test set them.
    /// Per engine, so a paused-clock test never waits on a permit another
    /// test's runtime holds.
    ///
    /// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) refresh_permits: parking_lot::Mutex<Option<Arc<tokio::sync::Semaphore>>>,
    /// Test-only: how many credential walks (phase B) ran.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) credential_walks: std::sync::atomic::AtomicUsize,
    /// Test-only: run inside a producer flight, after `lock_target(P)` and
    /// before `execute(P)` (I-W1's T10).
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) producer_flight_hook:
        parking_lot::Mutex<Option<crate::engine::credential::ProducerFlightHook>>,
    /// Serializes acquisition across processes, per resolution key. Two
    /// concurrent `heph` invocations must not both drive an interactive vendor
    /// CLI for the same credential.
    /// Shared with the store's sweep, which runs off the build in a blocking
    /// task and must not keep the engine alive.
    pub(crate) credential_lock: Arc<crate::engine::credential::CredentialLock>,
    /// The credential store's sweep runs once per engine, at its first
    /// acquisition (`Engine::sweep_credential_store_once`).
    pub(crate) credential_store_swept: std::sync::Once,
    /// The home's key for env-derived material's digest (D22), read or
    /// created on the first acquire that needs it. See
    /// `credential_env_key`.
    pub(crate) credential_env_key: std::sync::OnceLock<[u8; 32]>,

    /// Deferred option values, keyed on the *producer's* `hashin`.
    ///
    /// Caches the derived value, never the resolution — the rule
    /// `execrunner_host` already follows for a runner's config. The shape this
    /// feature invites is fan-out (one `//infra:registry`, every image target),
    /// and `result_addr` memoizes the producer's *build* but not the artifact
    /// walk, so without this each consumer re-walks and re-reads the tar.
    ///
    /// Per engine rather than process-wide, and through the memoizer rather than
    /// a bare map, so two concurrent misses single-flight instead of both doing
    /// the read.
    pub(crate) deferred_values:
        hcore::hmemoizer::Memoizer<String, Result<String, Arc<anyhow::Error>>>,

    /// Ordered set of remote (shared) caches fronting the local cache. Empty
    /// (a cheap no-op on every path) unless `caches:` is configured. Built
    /// after the plugins register, since a cache's backend may be a plugin's
    /// ([`Self::finish_remote_caches`]).
    pub(crate) remote_caches: crate::engine::cache_backend_registry::RemoteCacheSlot,

    /// Targets a provider needs that are blocked out of its request's sight:
    /// while there is one, no lookup waits on a cache credential's closure
    /// walk (D36).
    pub(crate) blocked_targets: crate::engine::cache_credential::BlockedTargets,

    /// Every plugin's functions, keyed `(plugin, fn)`. Built
    /// incrementally while plugins register (`Arc::get_mut`, so only while the
    /// engine holds the only reference), then sealed into [`Self::function_slot`].
    /// The engine holds the only strong reference: the slot and every plugin's
    /// registry handle hold it weakly.
    pub(crate) functions: Arc<FunctionRegistry>,
    /// The handle every plugin is given (in `PluginInit`, or behind a cdylib's
    /// registry handle). An error to read before [`Self::seal_functions`].
    pub(crate) function_slot: Arc<FunctionSlot>,
    /// Every registered driver's schema, sealed by [`Self::seal_functions`]
    /// and handed to every plugin in `PluginInit.drivers`.
    pub(crate) driver_schema_slot: Arc<hplugin::driver::DriverSchemaSlot>,

    /// The remote cache's temp directory, created and swept of abandoned temps
    /// on first use (`Engine::remote_tmp_dir`). Lazy, so a build with no
    /// `caches:` configured never touches the directory at all.
    pub(crate) remote_tmp_ready: tokio::sync::OnceCell<PathBuf>,

    /// This process's `--no-scratch` audit directory, created (and older,
    /// dead-process ones swept) on first use. Lazy, so an ordinary build never
    /// creates it.
    pub(crate) scratch_audit_ready: tokio::sync::OnceCell<PathBuf>,

    /// The one attach scanner (`Engine::file_targets`, I5): its compiled
    /// patterns, pattern sets and scans, bounded and in memory. Its counters
    /// are the witness that nothing else scans.
    pub(crate) scanner: hattach::Scanner,
    /// Each owner package's listing, metas and entrypoint flags for
    /// [`Engine::file_targets`], until [`Engine::invalidate_package`].
    pub(crate) file_targets_cache: crate::engine::file_targets::FileTargetsCache,
    /// The heph executable a row's `argv[0]` names, resolved once when the
    /// engine is built (D24): after a self-update on Linux, `current_exe()`
    /// reads `… (deleted)`.
    pub(crate) heph_exe: PathBuf,
}

/// Per-process FUSE sandbox state. Owns the `<home>/sandboxfuse<pid>/`
/// hierarchy and eagerly mounts a single FUSE filesystem at `lower/` if
/// support is present and config doesn't disable it. `upper/` is a real
/// disk dir backing passthrough writes + copy-up bytes.
pub struct EngineFuse {
    pub(crate) root: PathBuf,
    pub(crate) lower: PathBuf,
    pub(crate) upper: PathBuf,
    pub(crate) mount: Option<EngineMount>,
    /// Held for the process's entire lifetime once `root` exists, so a later
    /// process's `sweep_stale_sandboxfuse_dirs` can tell this directory is
    /// still owned. `None` when `root` was never created (FUSE off or
    /// unsupported).
    _lock: Option<FWriteGuard>,
}

pub struct EngineMount {
    pub(crate) _mount: sandboxfuse::Mount,
    pub(crate) fs: Arc<sandboxfuse::LayeredFs>,
}

impl EngineFuse {
    /// Construct + (when not disabled) mount eagerly. Errors only when
    /// `cfg.enabled == Some(true)` and the mount cannot be brought up.
    pub fn new(cfg: FuseConfig, home: &Path) -> anyhow::Result<Self> {
        let pid = std::process::id();
        let root = home.join(format!("sandboxfuse{pid}"));
        let lower = root.join("lower");
        let upper = root.join("upper");

        if cfg.is_off() {
            return Ok(Self {
                root,
                lower,
                upper,
                mount: None,
                _lock: None,
            });
        }

        let support = sandboxfuse::support_check();
        if !support.is_available() {
            if cfg.is_on() {
                anyhow::bail!("FUSE forced on but unsupported: {support:?}");
            }
            return Ok(Self {
                root,
                lower,
                upper,
                mount: None,
                _lock: None,
            });
        }

        std::fs::create_dir_all(&lower)
            .with_context(|| format!("create FUSE lower dir {:?}", lower))?;
        std::fs::create_dir_all(&upper)
            .with_context(|| format!("create FUSE upper dir {:?}", upper))?;
        // Ownership marker for `sweep_stale_sandboxfuse_dirs` in a future
        // process: held for as long as this `EngineFuse` lives. `root` is
        // freshly named after our own pid and any stale same-named leftover
        // was already reclaimed by the sweep that ran before this call, so
        // contention here means a real invariant violation, not a race to
        // retry.
        let lock = FLock::new(root.join("lock"))
            .try_lock()
            .with_context(|| format!("locking sandboxfuse dir {:?}", root))?
            .with_context(|| format!("sandboxfuse dir {:?} already owned", root))?;
        let fs = Arc::new(sandboxfuse::LayeredFs::new_empty(upper.clone()));
        // The supervisor is what force-unmounts this on a hard kill of heph, and
        // it starts lazily — so start it before the mount exists, never after.
        // If it cannot start, the mount is not made: the same fallback (or, when
        // forced on, the same error) as a failed mount.
        let mounted = hproc::process_supervisor::ensure_started()
            .context("starting the process supervisor, which unmounts the sandbox FUSE mount if heph dies")
            .and_then(|()| sandboxfuse::Mount::mount(&lower, fs.clone()));
        match mounted {
            Ok(m) => {
                // Tell the supervisor about this mount so a crashed
                // parent doesn't leak the FUSE mount into the next run.
                // The supervisor will `umount -f <root>/lower` on EOF.
                hproc::process_supervisor::register_fuse_root(root.clone());
                Ok(Self {
                    root,
                    lower,
                    upper,
                    mount: Some(EngineMount { _mount: m, fs }),
                    _lock: Some(lock),
                })
            }
            Err(e) => {
                if cfg.is_on() {
                    return Err(e).context("FUSE forced on but mount failed");
                }
                warn!(error = ?e, "FUSE mount failed; falling back to unpack-copy");
                Ok(Self {
                    root,
                    lower,
                    upper,
                    mount: None,
                    _lock: Some(lock),
                })
            }
        }
    }

    /// Returns the shared `LayeredFs` when FUSE was successfully mounted.
    pub fn layered_fs(&self) -> Option<Arc<sandboxfuse::LayeredFs>> {
        self.mount.as_ref().map(|m| m.fs.clone())
    }
}

/// Release anything the exec runners hold open, within the limit of
/// [`Engine::close`], unless that was called already. Who keeps the engine's
/// [`ending`](Engine::ending) waits for it instead.
///
/// Not left to the runners' own `Drop`: the registry is also reachable from
/// `hexecrunner`'s process-global installed host, and Rust never runs
/// destructors for statics — so nothing in that chain is ever dropped at exit.
/// A session runner relying on `Drop` therefore leaves its agent running after
/// heph is gone, and an agent that inherited a descriptor will hang whatever is
/// reading heph's output to EOF.
impl Drop for Engine {
    fn drop(&mut self) {
        self.end_on_drop();
    }
}

/// Test-only: the hook [`Engine::set_codegen_written_hook`] installs.
#[cfg(any(test, feature = "test-support"))]
pub(crate) type CodegenWrittenHook = Box<dyn Fn(&hmodel::htaddr::Addr) + Send + Sync>;

/// Test-only: holds this engine's durable cache writes in its write-behind
/// queue until dropped. See [`Engine::hold_local_cache_writes`].
#[cfg(any(test, feature = "test-support"))]
#[must_use = "the writes are released as soon as the hold is dropped"]
#[derive(Debug)]
pub struct LocalCacheWriteHold(Arc<crate::engine::local_cache_sqlite::WriterGate>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for LocalCacheWriteHold {
    fn drop(&mut self) {
        self.0.open();
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Engine {
    /// Stop this engine's sqlite writer thread from committing until the
    /// returned hold drops: every sqlite write is queued, none lands. Two
    /// exceptions: a blob over the spill threshold lands at once through the
    /// filesystem tier, and a `delete` parks its calling thread until release —
    /// so a test must not await GC or spill work under a hold. One hold at a
    /// time: dropping any hold releases the writer.
    ///
    /// The window a slow writer thread opens by chance, held open on purpose,
    /// so a test can show what another engine over the same home sees while
    /// this one's writes are still in flight. Released on drop — including on
    /// an unwinding panic, so a failed assertion does not leave the writer
    /// parked and the test hung.
    pub fn hold_local_cache_writes(&self) -> LocalCacheWriteHold {
        self.sqlite_writer_gate.close();
        LocalCacheWriteHold(Arc::clone(&self.sqlite_writer_gate))
    }

    /// Resolve once every cache write queued before the call is on disk.
    ///
    /// A blob downloaded from a remote is queued when its result is handed out,
    /// and this engine's own readers wait for it. Anything else that looks at
    /// the home, a second engine or a test reading its files, sees it only
    /// after this.
    pub async fn local_cache_writes_committed(&self) {
        self.sqlite_writes.drain_queued_writes().await;
    }

    /// Move this engine's wall clock `by` forward: requests started after the
    /// call, and entries written after it, read the later time. What ages a
    /// local entry past its target's `max_age_local` without waiting.
    pub fn advance_wall_clock(&self, by: std::time::Duration) {
        self.wall_clock.advance(by);
    }

    /// Override `cache.db`'s maintenance knobs: the end-of-request reclaim
    /// policy (interval, floor, cap, chunk size) and the free space the
    /// `heph tool gc` conversion check sees, so a test neither waits an hour
    /// nor fills a disk.
    pub fn set_cache_db_maintenance(
        &self,
        overrides: crate::engine::local_cache_sqlite::MaintenanceOverrides,
    ) {
        self.sqlite_writes.set_maintenance_overrides(overrides);
    }

    /// Run `hook` after every non-frozen codegen write-back — `copy` and
    /// `in_place` alike, on an executed run or a cache hit, and including one
    /// that found the tree already matching and wrote nothing — before the
    /// fixpoint recompute (if any) re-reads the tree: the window in which an
    /// edit reaches the recomputed key but not the revision stored under it.
    /// Exists so a test can put an edit there deterministically instead of
    /// racing the write-back. Runs on the resolving task, so it must not block.
    pub fn set_codegen_written_hook(
        &mut self,
        hook: impl Fn(&hmodel::htaddr::Addr) + Send + Sync + 'static,
    ) {
        self.codegen_written_hook = Some(Box::new(hook));
    }

    /// Replace the probe [`xattr_probe`](Self::xattr_probe) hands out, so a
    /// test can count the xattr reads a command makes, or block one.
    pub fn set_xattr_probe(&mut self, probe: Arc<dyn hwalk::codegen_index::import::XattrProbe>) {
        self.xattr_probe = probe;
    }
}

impl Drop for EngineFuse {
    fn drop(&mut self) {
        // Drop the mount on a worker thread with a bounded wait. The
        // FUSE unmount path can hang in the kernel (macFUSE umount
        // blocks if any FD into the device is still open, and bugs in
        // userspace teardown have wedged the process in `?E+` for
        // minutes). The watchdog upgrades to a forced umount + leaks
        // the worker thread so the process can still exit.
        if let Some(mount) = self.mount.take() {
            let (tx, rx) = std::sync::mpsc::channel();
            // Can't propagate a Result from Drop. On spawn failure the
            // closure (and the `mount` it captured) is dropped in place —
            // the unmount still runs, just synchronously and without the
            // bounded-wait/force-umount watchdog below, since there's no
            // worker thread left to send on `tx`. Log and fall through:
            // `rx.recv_timeout` observes the disconnected channel and
            // takes the same force-umount path as a timeout would.
            let spawned = std::thread::Builder::new()
                .name("heph-fuse-unmount".into())
                .spawn(move || {
                    drop(mount);
                    _ = tx.send(());
                });
            if let Err(e) = &spawned {
                error!(error = ?e, lower = ?self.lower, "failed to spawn FUSE unmount thread");
            }
            if rx.recv_timeout(std::time::Duration::from_secs(5)).is_err() {
                if spawned.is_ok() {
                    warn!(
                        lower = ?self.lower,
                        "FUSE unmount exceeded 5s; issuing force umount and leaking session"
                    );
                }
                force_umount(&self.lower);
            }
        }
        if self.root.exists() {
            drop(crate::engine::sandbox_cleaner::remove_dir_all(&self.root));
        }
    }
}

/// Force-unmount a FUSE mountpoint. Bounded, idempotent — safe to call
/// against an already-unmounted path. Used by the EngineFuse drop
/// watchdog and by stale-dir sweep on next startup.
pub(crate) fn force_umount(path: &Path) {
    #[cfg(target_os = "linux")]
    {
        drop(
            std::process::Command::new("fusermount3")
                .arg("-uz")
                .arg(path)
                .output(),
        );
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = std::process::Command::new("umount");
        cmd.arg("-f").arg(path);
        hproc::descriptors::pass_only_stdio(&mut cmd);
        drop(cmd.output());
    }
}

/// Walk `<home>/` for `sandboxfuse<pid>` directories no longer owned by a
/// live process. For each: best-effort umount of `<dir>/lower` (idempotent —
/// works whether stale or not), then `remove_dir_all(<dir>)`. Silent on any
/// error.
///
/// Ownership is decided by probing `<dir>/lock` with [`FLock::is_path_held`],
/// not by `kill(pid, 0)` on the directory's pid suffix. `kill` cannot tell a
/// live process owned by another uid from a dead one: both report `EPERM` or
/// `ESRCH` indistinguishably to a caller that only checks the return code, and
/// treating `EPERM` (process exists, just not ours) as "dead" reclaims a live
/// process's sandbox out from under it. The `flock` probe answers for the
/// lock itself, so it is immune to that inversion, to pid reuse, and to a
/// zombie whose pid still answers `kill`. `EngineFuse::new` takes the lock for
/// the directory's whole lifetime, so "held" and "owned by a live process" are
/// the same fact.
fn sweep_stale_sandboxfuse_dirs(home: &Path) {
    let Ok(entries) = std::fs::read_dir(home) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(pid_str) = name.strip_prefix("sandboxfuse") else {
            continue;
        };
        if pid_str.is_empty() || !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let dir = entry.path();
        match FLock::is_path_held(dir.join("lock")) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(_) => continue,
        }
        let lower = dir.join("lower");
        // Best-effort force umount. The previous process crashed; any
        // mount it left is unowned and may have dangling kernel state.
        // Plain `umount` blocks indefinitely on macFUSE if the kext
        // still has refs (which is exactly why we're sweeping), so
        // force is required to make sweep idempotent + bounded.
        force_umount(&lower);
        drop(crate::engine::sandbox_cleaner::remove_dir_all(&dir));
    }
}

pub struct Provider {
    pub name: String,
    pub provider: Box<dyn SDKProvider>,
    /// [`SDKProvider::address_args`], read once at registration: sorted and
    /// deduplicated. `get` refuses any other arg a target does not declare.
    pub address_args: Box<[Box<str>]>,
}

pub struct Driver {
    pub name: String,
    pub driver: Box<dyn SDKDriver>,
    /// Registered as a managed driver: wrapped in the sandbox layer, which
    /// materializes the inputs inside `run` and fires a terminal run's
    /// handover itself, right before the inner driver spawns
    /// (`RunOptions::fire_handover`). For a plain driver the engine fires it.
    pub managed: bool,
}

/// Create the home if needed and make it ignore itself: a `<home>/.gitignore`
/// of `*`, written only when absent (a user's own file is left alone). The
/// default home's name changed (`.heph3` → `.heph`), and a repo's `.gitignore`
/// that named the old one would otherwise show the new one as untracked — this
/// holds for any name and any `homeDir`.
///
/// Sandboxes live under this `.gitignore`, so a tool inside a sandbox that
/// honours VCS ignores (git, ripgrep, many linters walking "the repo") sees the
/// sandbox as ignored. Deliberate, and the same as before the rename: the old
/// `.heph3` was ignored by the repos that used it too.
fn ensure_home(home: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(home)
        .with_context(|| format!("creating heph home {}", home.display()))?;
    let ignore = home.join(".gitignore");
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&ignore)
    {
        Ok(mut f) => {
            use std::io::Write as _;
            f.write_all(b"*\n")
                .with_context(|| format!("writing {}", ignore.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).with_context(|| format!("creating {}", ignore.display())),
    }
}

impl Engine {
    /// The resource pool at this instant: per pool held/free/capacity and the
    /// queue. `None` before the first admission has built the pool.
    pub fn resource_snapshot(&self) -> Option<crate::engine::resource_pool::ResourceSnapshot> {
        self.pools.snapshot()
    }

    /// Every named pool's capacity, in the pool's unit's base, and its unit's
    /// name, as `RequestConfig` announces them: `None` for an unbounded pool.
    /// Builds the pool (and so reads the host's memory) on the first call.
    pub(crate) fn pool_announcement(&self) -> crate::engine::request_state::PoolAnnouncement {
        let mut ann = crate::engine::request_state::PoolAnnouncement::default();
        for (p, c) in self.pools.get().capacities() {
            let unit = self
                .pools
                .unit(p.as_str())
                .unwrap_or_else(|| hcore::capacity::Unit::default_for(p.as_str()));
            ann.capacities.insert(p.as_str().to_owned(), c.bounded());
            ann.units
                .insert(p.as_str().to_owned(), unit.name().to_owned());
        }
        ann
    }

    /// Announce `rs`'s `RequestConfig` now, at the start of the request,
    /// rather than when its first `result` call does (STAGE-18). A command
    /// that resolves a target before building it (`run` of one address asks
    /// whether it is an entrypoint) would otherwise send no event for as long
    /// as that resolution takes, and a client's clock, which counts from the
    /// first event, would read 0 through a slow provider. Once per request:
    /// the `result` call's own announcement is then a no-op.
    pub fn announce_request(
        &self,
        rs: &crate::engine::request_state::RequestState,
        no_scratch: bool,
    ) {
        rs.announce_request_config(self.max_workers, no_scratch, || self.pool_announcement());
    }

    /// Lower the admission-wait notice threshold, so a test can see
    /// `AdmissionWaitStart/End` without waiting the production five seconds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_admission_notice(&mut self, after: std::time::Duration) {
        self.admission_notice = after;
    }

    /// Shorten the grace a timed-out run gets to stop, so a test of a driver
    /// that ignores cancellation does not wait the production grace.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_timeout_grace(&mut self, grace: std::time::Duration) {
        self.timeout_grace = grace;
    }

    /// Make each removal of a build sandbox that holds a `sandbox` pool slot
    /// wait `delay` first, so a test can stand in a slow disk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_sandbox_removal_delay(&mut self, delay: std::time::Duration) {
        self.sandbox_removal_hold.delay = delay;
    }

    /// Hold each removal of a build sandbox that holds a `sandbox` pool slot
    /// until `gate` opens (after any [removal
    /// delay](Self::set_sandbox_removal_delay)), so a test keeps a slot
    /// pending removal for exactly as long as it needs.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_sandbox_removal_gate(&mut self, gate: &crate::engine::sandbox_cleaner::RemovalGate) {
        self.sandbox_removal_hold.gate = Some(gate.state());
    }

    /// Hold each invocation sandbox's teardown — a finished run's, or the one
    /// a dropped run queues — until `gate` opens, with its `.owner` and its
    /// ID's lock still held, so a test sees the ID taken for exactly as long
    /// as it needs rather than for as long as a removal happens to take.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_invocation_teardown_gate(
        &mut self,
        gate: &crate::engine::sandbox_cleaner::RemovalGate,
    ) {
        self.invocation_teardown_hold.gate = Some(gate.state());
    }

    /// Map build sandbox paths through FUSE roots `lower` and `upper` as
    /// though a mount were up, without mounting anything: what a test needs
    /// to tell whether a path went through the FUSE mapping on a host with
    /// no FUSE. Nothing is redirected; only the engine's path arithmetic
    /// sees them.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_fake_fuse_dirs(&mut self, lower: PathBuf, upper: PathBuf) {
        self.fake_fuse_dirs = Some((lower, upper));
    }

    /// Run refresh-ahead timers with `timing` (a shorter floor and slice),
    /// so a test of a short-lived token finishes in seconds.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_refresh_timing(&mut self, timing: crate::engine::credential_refresh::Timing) {
        self.refresh_timing = timing;
    }

    /// Announce each run's live log to `announcer` (the process's session)
    /// when the run's first byte creates it: addr, hashin and the file
    /// relative to the home. Diagnostics only: nothing announced reaches a
    /// hash or a target.
    pub fn set_run_log_announcer(
        &mut self,
        announcer: Arc<dyn hcore::session_record::RunLogAnnouncer>,
    ) {
        self.run_logs.set_announcer(announcer);
    }

    /// Wait for the sweep of other hephs' run logs this engine started when it
    /// was made; how many directories it removed.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn run_logs_start_sweep(&self) -> usize {
        self.run_logs.start_sweep_done().await
    }

    pub fn new(cfg: Config) -> anyhow::Result<Engine> {
        let home = cfg.home_dir.clone();
        ensure_home(&home)?;

        // `cfg.parallelism` is an embedder's override (tests size the engine
        // with it; the CLI leaves it unset): a run's choice, like `-j`. The
        // host's number is `host_cpus`, which `heph.core.resource("cpu")` reports.
        let parallelism = cfg.parallelism.unwrap_or_else(hcore::sysres::host_cpus);

        let wall_clock = Arc::new(crate::engine::wall_clock::WallClock::default());
        let sqlite = LocalCacheSQLite::with_pipe_limit(
            crate::engine::local_cache::cache_db_path(&home),
            cfg.mem_cache.per_entry_bytes,
            2 * parallelism,
        )?
        .with_clock(wall_clock.clone());
        #[cfg(any(test, feature = "test-support"))]
        let sqlite_writer_gate = sqlite.writer_gate();
        let sqlite_writes = Arc::new(sqlite);
        // Durable tier: manifests + small/medium blobs in sqlite, large blobs
        // spilled to plain files. The mem tier (below) fronts both.
        let blobs = Arc::new(crate::engine::local_cache_fs::LocalCacheFS::new(
            crate::engine::local_cache::cache_blobs_dir(&home),
        )?);
        let durable: Arc<dyn LocalCache> =
            Arc::new(crate::engine::local_cache_spill::LocalCacheSpill::new(
                sqlite_writes.clone(),
                blobs,
                usize::try_from(cfg.spill_threshold_bytes).unwrap_or(usize::MAX),
            ));
        let local_cache: Arc<dyn LocalCache> = if cfg.mem_cache.capacity_bytes == 0 {
            durable
        } else {
            Arc::new(LocalCacheMem::new(
                durable,
                cfg.mem_cache.per_entry_bytes,
                cfg.mem_cache.capacity_bytes,
            ))
        };

        // Mem-only tier for tmp/uncacheable revisions; spills oversized or
        // over-budget entries to the durable cache so a reader never misses.
        let local_cache_tmp = Arc::new(crate::engine::local_cache_tmp::LocalCacheTmp::new(
            local_cache.clone(),
            cfg.tmp_cache.per_entry_bytes,
            cfg.tmp_cache.capacity_bytes,
        ));

        // Best-effort sweep of stale `sandboxfuse<pid>` dirs from crashed runs.
        sweep_stale_sandboxfuse_dirs(&home);

        let fuse = Arc::new(EngineFuse::new(cfg.fuse, &home)?);

        let lock_dir = home.join("lock");
        std::fs::create_dir_all(&lock_dir)
            .with_context(|| format!("create lock dir {lock_dir:?}"))?;
        let result_lock = ResultLock::new(cfg.lock_backend, lock_dir.clone());
        let home_lock = crate::engine::home_lock::HomeLock::new(cfg.lock_backend, &lock_dir);
        // Separate keyed lock, separate files: a scratch slot is keyed by slot id
        // and an addr's result by addr, and colliding those namespaces would let
        // one wait on the other for no reason.
        let scratch_lock_dir = lock_dir.join("scratch");
        std::fs::create_dir_all(&scratch_lock_dir)
            .with_context(|| format!("create scratch lock dir {scratch_lock_dir:?}"))?;
        let scratch_lock =
            crate::engine::scratch::ScratchLock::new(cfg.lock_backend, scratch_lock_dir);
        // Third namespace, third directory: a credential is keyed by its
        // resolution key, which is neither an addr nor a slot id.
        let credential_lock_dir = lock_dir.join("auth");
        std::fs::create_dir_all(&credential_lock_dir)
            .with_context(|| format!("create credential lock dir {credential_lock_dir:?}"))?;
        let credential_lock = Arc::new(crate::engine::credential::CredentialLock::new(
            cfg.lock_backend,
            credential_lock_dir,
        ));

        // Remote caches: built once the plugins have registered, since a
        // cache's backend may be a plugin's (`finish_remote_caches`).
        let remote_caches = crate::engine::cache_backend_registry::RemoteCacheSlot::pending(
            cfg.remote_caches.clone(),
            home.to_path_buf(),
            cfg.remote_cache_allow_http(),
        );

        // Shared cross-run filesystem-walk cache, handed to tree-walking plugins
        // via `PluginInit`. Its own sqlite db so it can be pruned independently.
        let walker = Arc::new(hwalk::CachedWalker::open(
            &home.join("cache").join("fswalk.db"),
        ));
        // Nothing is opened here: the first request's opening step opens the
        // db if it exists (`open_codegen_index`); nothing ever creates it but
        // the first commit that needs one.
        let codegen_index = Arc::new(hwalk::codegen_index::CodegenIndex::unopened(
            &cfg.root,
            &home,
            Arc::new(hwalk::codegen_index::RealFs::new(Arc::clone(&walker))),
        ));
        let codegen_locks = crate::engine::codegen_lock::CodegenLocks::new(cfg.lock_backend, &home);

        // D12: the cpu capacity comes from the same `parallelism` as everything
        // else here; memory is read on the first admission (`EnginePools`).
        let fan_out = 2 * parallelism;
        let pools = Arc::new(crate::engine::resource_pool::EnginePools::new(
            cfg.resources.clone(),
            parallelism,
        ));
        let max_workers = usize::try_from(
            pools
                .cpu_capacity()
                .div_ceil(hplugin::driver::Resources::MICROS_PER_CPU),
        )
        .unwrap_or(usize::MAX);

        // Fails loudly here rather than at first request: every request's
        // memoizers spawn on this handle, and an engine constructed off-runtime
        // could only defer that failure to a stranger place.
        let runtime = tokio::runtime::Handle::try_current().context(
            "Engine::new must run inside a tokio runtime (request memoizers spawn on it)",
        )?;

        // One `Ignore`, shared by the engine and the `fs` plugin. A bad
        // `fs.skip` glob surfaces as an error here, worded as the `fs`
        // plugin's: that is the config section to fix. The matchers compile on
        // first use, so a run that never needs them never compiles them.
        let ignore = Arc::new(
            hwalk::Ignore::new(&skip_dirs(&cfg, &home), &skip_globs(&cfg))
                .context("constructing plugin \"fs\"")?,
        );

        let mut engine = Engine {
            cfg: cfg.clone(),
            home: home.clone(),
            runtime: runtime.clone(),
            local_cache,
            local_cache_tmp,
            sqlite_writes,
            wall_clock,
            #[cfg(any(test, feature = "test-support"))]
            sqlite_writer_gate,
            #[cfg(any(test, feature = "test-support"))]
            codegen_written_hook: None,
            #[cfg(any(test, feature = "test-support"))]
            listing_merges: std::sync::atomic::AtomicU64::new(0),
            walker,
            codegen_index,
            codegen_index_opened: tokio::sync::OnceCell::new(),
            ignore,
            xattr_probe: Arc::new(hwalk::codegen_index::import::RealXattr),
            codegen_locks,
            codegen_no_section_hint_printed: std::sync::atomic::AtomicBool::new(false),
            providers: vec![],
            providers_by_name: HashMap::new(),
            drivers: vec![],
            drivers_by_name: HashMap::new(),
            hooks: vec![],
            presenters: Default::default(),
            credential_sources: HashMap::new(),
            drivers_left_out: HashMap::new(),
            sources_left_out: HashMap::new(),
            declared_sign_ins: Default::default(),
            sign_in_locks: std::sync::OnceLock::new(),
            sign_in_generation_reads: std::sync::atomic::AtomicUsize::new(0),
            requests: Arc::new(Mutex::new(HashMap::new())),
            request_ctokens: Mutex::new(HashMap::new()),
            live_runs: Default::default(),
            end: Default::default(),
            exec_runners: Arc::new({
                let mut registry = hexecrunner::registry::RunnerRegistry::with_builtins();
                let session = hexecrunner::session::SessionRunner::new(cfg.root.clone());
                registry
                    .register(Arc::new(session))
                    .context("register the builtin session exec runner")?;
                // Each target's sandbox is below the home, and what its links
                // lead to is in there or in the workspace.
                registry.set_visible_dirs(vec![cfg.root.clone(), home.to_path_buf()]);
                registry
            }),
            pools: {
                // Two readers of the cpu pool, in CPUs, for two different lines:
                // the permit accounting (`N max, N free, N running`) and the
                // `workers` limiter's saturation age. Both must sample when the
                // report is rendered, not at the last acquire; before the first
                // admission builds the pool, all of it is free.
                let free = {
                    let pools = Arc::clone(&pools);
                    move || cpu_free_cpus(&pools)
                };
                crate::engine::diag::global().register_worker_pool(max_workers, free.clone());
                crate::engine::diag::global().register_pools({
                    let pools = Arc::clone(&pools);
                    move || pools.snapshot()
                });
                crate::engine::diag::global()
                    .limiter("workers")
                    .attach_gauge(free);
                pools
            },
            max_workers,
            #[cfg(any(test, feature = "test-support"))]
            sandbox_removal_hold: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            invocation_teardown_hold: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            fake_fuse_dirs: None,
            refresh_timing: crate::engine::credential_refresh::Timing::default(),
            fan_out,
            admission_notice: crate::engine::result::RESULT_LOCK_NOTICE,
            timeout_grace: crate::engine::run_timeout::GRACE,
            plugin_factories: HashMap::new(),
            plugins: HashMap::new(),
            hosts: crate::engine::plugin_host::HostRegistry::with_core(),
            plugin_trees: HashMap::new(),
            plugin_files: Arc::default(),
            leaves_out: Default::default(),
            refused_plugins: Vec::new(),
            failed_plugins: Vec::new(),
            fuse,
            failure_slots: crate::engine::failure_slot::FailureSlots::new(&home),
            run_logs: crate::engine::run_log::RunLogs::new(&home),
            log_fetches: hlock::hlock::KeyedLock::new(|_| hlock::hlock::MemLock::new()),
            result_lock,
            home_lock,
            scratch_lock,
            credential_cache: Default::default(),
            credential_flights: hcore::hasync::StdCancellationToken::new(),
            lapse_lock_wait: std::sync::atomic::AtomicU64::new(
                u64::try_from(crate::engine::cache_credential::LAPSE_LOCK_WAIT.as_millis())
                    .unwrap_or(u64::MAX),
            ),
            #[cfg(any(test, feature = "test-support"))]
            refresh_permits: parking_lot::Mutex::new(None),
            #[cfg(any(test, feature = "test-support"))]
            credential_walks: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            producer_flight_hook: Default::default(),
            credential_lock,
            credential_store_swept: std::sync::Once::new(),
            credential_env_key: std::sync::OnceLock::new(),
            deferred_values: hcore::hmemoizer::Memoizer::with_tag_task("deferred_value", runtime),
            remote_caches,
            blocked_targets: Default::default(),
            functions: Arc::new(FunctionRegistry::default()),
            function_slot: FunctionSlot::new(),
            driver_schema_slot: hplugin::driver::DriverSchemaSlot::new(),
            remote_tmp_ready: tokio::sync::OnceCell::new(),
            scratch_audit_ready: tokio::sync::OnceCell::new(),
            scanner: hattach::Scanner::default(),
            file_targets_cache: crate::engine::file_targets::FileTargetsCache::default(),
            heph_exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("heph")),
        };
        // Ended hephs' run logs, off the hot path: never awaited by a build.
        engine.run_logs.start_sweep(&engine.runtime);
        // Fetch sandboxes a crashed or hard-exited heph left (D29): every pid
        // directory no engine holds. One failing `read_dir` when there are none.
        crate::engine::credential_sandbox::sweep_unheld_fetch_sandboxes(&engine.home);
        engine.register_plugin("group", |_| {
            Ok(PluginParts::default().with_driver(Box::new(hbuiltins::plugingroup::Driver)))
        })?;
        engine.register_plugin("relocate", |_| {
            Ok(PluginParts::default()
                .with_driver(Box::new(hbuiltins::pluginrelocate::Driver))
                .with_functions(hbuiltins::pluginrelocate::functions()))
        })?;
        engine.register_plugin("scratch", |_| {
            Ok(PluginParts::default().with_driver(Box::new(hbuiltins::pluginscratch::Driver)))
        })?;
        // `auth.credential` plus the `heph.auth.*` functions — no provider: the
        // functions are the plugin's, so nothing has to stand in for one.
        // `heph.auth.oidc("<provider>")` calls the function a plugin declares
        // for that identity-token provider, through the slot (G8).
        engine.register_plugin("auth", |init| {
            Ok(PluginParts::default()
                .with_driver(Box::new(hbuiltins::plugincredential::Driver))
                .with_functions(hbuiltins::plugincredential::functions::definitions(
                    Arc::clone(&init.functions),
                ))
                .with_presenters(hbuiltins::plugincredential::presenters::presenters())
                .with_credential_decl(hbuiltins::plugincredential::functions::credential_decl())
                .with_sources(hbuiltins::plugincredential::sources::sources()))
        })?;
        engine.register_plugin("query", |_| {
            Ok(
                PluginParts::default()
                    .with_provider(Box::new(hplugin_query::pluginquery::Provider)),
            )
        })?;

        // The `fs` provider, driver and `heph.fs.*` functions are always-on
        // built-ins. All walk with the engine's own `Ignore` (home + `fs.skip`
        // dirs/globs), so every fs glob walk prunes the same paths.
        //
        // Both read generated files through the engine's codegen index and
        // report what it excluded to the request that read them.
        let codegen_report: Arc<dyn hbuiltins::pluginfs::CodegenReport> = Arc::new(
            crate::engine::request_state::EngineCodegenReport::new(Arc::clone(&engine.requests)),
        );
        let ignore = Arc::clone(&engine.ignore);
        engine.register_plugin("fs", |init| {
            let codegen = hbuiltins::pluginfs::FsCodegen::new(
                Arc::clone(&init.codegen_index),
                codegen_report,
            );
            Ok(PluginParts::default()
                .with_provider(Box::new(hbuiltins::pluginfs::Provider))
                .with_functions(hbuiltins::pluginfs::functions_with(
                    &ignore,
                    &init.walker,
                    &codegen,
                ))
                .with_driver(Box::new(
                    hbuiltins::pluginfs::Driver::new(ignore, init.walker.clone())
                        .with_codegen(codegen),
                )))
        })?;

        // The engine's `//@heph/plugin/<plugin>` files, under the reserved
        // name `plugin`, which no manifest or builtin can take.
        {
            use crate::engine::plugin_files::{Driver, PLUGIN_FILES_PLUGIN, Provider};
            let files = Arc::clone(&engine.plugin_files);
            engine.insert_checked_plugin(
                Claimant::builtin(PLUGIN_FILES_PLUGIN),
                "the engine's plugin files".to_owned(),
                PluginParts::default()
                    .with_provider(Box::new(Provider::new(Arc::clone(&files))))
                    .with_driver(Box::new(Driver::new(files))),
            )?;
        }

        Ok(engine)
    }

    /// Cancel every in-flight request's cancellation token. Used to broadcast
    /// graceful shutdown (e.g. on SIGINT). Idempotent.
    ///
    /// Reaches every request whose data is alive, including one whose root
    /// state the command already dropped while background work (a remote
    /// upload) still rides a child of it — what the exit-time drain waits on.
    pub fn cancel_all_requests(&self) {
        let Ok(tokens) = self.request_ctokens.lock() else {
            return;
        };
        for ctoken in tokens.values() {
            ctoken.cancel();
        }
    }

    /// The per-addr execute-phase lock.
    /// The scratch lineage this run writes to.
    pub fn scratch_scope(&self) -> &str {
        &self.cfg.scratch.scope
    }

    /// Lineages this run may read from when its own has nothing.
    pub fn scratch_restore_scopes(&self) -> &[String] {
        &self.cfg.scratch.restore_scopes
    }

    /// Whether a cold lineage seeds itself from the first warm fallback.
    pub fn scratch_seeds_on_fork(&self) -> bool {
        self.cfg.scratch.seed_on_fork
    }

    pub fn result_lock(&self) -> &ResultLock {
        &self.result_lock
    }

    /// Cover a resolution of `rs`: until the guard drops, no process deletes a
    /// blob a rebuild superseded, which this resolution may have resolved and
    /// not read yet. Taken by every entry point that resolves targets, for the
    /// call and never longer; inside another resolution it costs a counter.
    pub(crate) async fn resolving(
        &self,
        rs: &crate::engine::request_state::RequestState,
    ) -> anyhow::Result<crate::engine::home_lock::Resolving> {
        self.home_lock.resolving(rs.ctoken()).await
    }

    /// Workspace root.
    pub fn root(&self) -> &std::path::Path {
        &self.cfg.root
    }

    /// The sealed plugin-function registry (every plugin's `heph.<p>.<fn>`),
    /// sealing it if nothing has yet. The same registry a provider's
    /// evaluation reads — an editor integration (the buildfile LSP, for
    /// example) assembles its globals from it, and `heph inspect functions`
    /// lists it. Built once, during registration; never rebuilt.
    pub fn function_registry(&self) -> Arc<FunctionRegistry> {
        self.seal_functions();
        Arc::clone(&self.functions)
    }

    /// Build the remote caches over the backends the registered plugins
    /// provide. Called once every plugin has registered, by the command that
    /// built the engine: `missing` is what a cache whose scheme no plugin
    /// provides does ([`MissingCacheBackend`](crate::engine::MissingCacheBackend),
    /// D23). Idempotent; a set already built (by this call or by a first use)
    /// is kept. A plugin with a cache backend registered after this is refused.
    pub fn finish_remote_caches(
        &self,
        missing: crate::engine::MissingBackend,
    ) -> anyhow::Result<()> {
        self.remote_caches.finish(missing).map(|_| ())
    }

    /// Each configured remote cache's backend kind (`http`, `file`, or the
    /// `kind_label` its plugin backend declares), for telemetry. Call it
    /// once every plugin has registered: before, a plugin's scheme reads
    /// `other`.
    pub fn remote_cache_kinds(&self) -> Vec<String> {
        self.remote_caches.kind_labels()
    }

    /// The files and directories behind this engine's manifest plugins
    /// that can change under it: each `path:` manifest and each `local`
    /// asset it names (every platform's variant), absolute as the load
    /// resolved them. A `url:` manifest is immutable and contributes
    /// nothing. An editor integration rebuilds its engine when one changes,
    /// since what the plugins export was read before the registry sealed.
    pub fn local_plugin_paths(&self) -> Vec<std::path::PathBuf> {
        self.plugin_files.local_paths()
    }

    /// Seal the function registry: from here on every plugin's slot resolves
    /// it, and registering another plugin is an error. Idempotent and cheap —
    /// called at the top of every provider dispatch, by which point
    /// registration has finished (registering needs `&mut self`, which a
    /// shared engine no longer hands out).
    pub(crate) fn seal_functions(&self) {
        self.function_slot.seal(&self.functions);
        // The driver schemas are sealed at the same point, built once: the
        // buildfile plugin's `heph.types.<driver>.Kwargs` read them.
        self.driver_schema_slot.seal_with(|| {
            self.drivers_by_name
                .keys()
                .filter_map(|name| Some((name.clone(), self.driver_schema(name)?)))
                .collect()
        });
    }

    /// The config schema a registered driver exposes. Used by a plugin's
    /// language server (e.g. the buildfile plugin's BUILD-file LSP) to complete
    /// and document a target's driver-specific config fields. Returns
    /// `None` only for an unknown driver name; a known config-less driver returns
    /// `Some(DriverSchema::default())` (no fields). A field's named type
    /// ([`ParamType::Named`](hcore::htvalue::signature::ParamType::Named)) is
    /// resolved as the functions' are, so a schema and a signature typing the
    /// same value agree.
    pub fn driver_schema(&self, name: &str) -> Option<crate::engine::driver::DriverSchema> {
        let mut schema = self.drivers_by_name.get(name)?.driver.schema();
        for f in &mut schema.fields {
            self.functions.resolve_type(&mut f.ty);
        }
        Some(schema)
    }

    /// Names of all registered drivers, sorted. Used by a plugin's language
    /// server to complete a target's driver name (e.g. the `driver =` argument
    /// of a `target(...)` call in a BUILD file).
    pub fn driver_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.drivers_by_name.keys().cloned().collect();
        names.sort();
        names
    }

    /// The error for a target naming `driver`, which no plugin registered:
    /// the nearest registered names as suggestions (D4), and, when `driver`
    /// names a plugin, the drivers that plugin registered. Error path only.
    pub(crate) fn driver_not_found(&self, driver: &str) -> anyhow::Error {
        let of_plugin = self
            .plugins
            .get(driver)
            .map_or(&[][..], |p| p.drivers.as_slice());
        hplugin::error::DriverNotFound::new(
            driver,
            self.drivers_by_name.keys().map(String::as_str),
            of_plugin.iter().map(String::as_str),
        )
        .left_out(
            self.drivers_left_out
                .get(plugin_of(driver))
                .map(String::as_str),
        )
        .into_error()
    }

    /// The state schema a registered provider exposes, if any. Used by a
    /// plugin's language server to complete and document a provider's state
    /// args (e.g. `provider_state(provider="<name>", …)` in a BUILD file).
    /// Returns `None` for unknown providers or providers without a schema.
    pub fn provider_state_schema(&self, name: &str) -> Option<provider::StateSchema> {
        self.providers_by_name
            .get(name)
            .and_then(|p| p.provider.state_schema())
    }

    /// Every `(plugin name, function name, rendered signature)` exposed across
    /// all registered plugins, sorted by plugin, then function. The rendered
    /// signature looks like `glob(pattern: string) -> list[string]`. Surfaced
    /// via `heph inspect functions`.
    pub fn functions(&self) -> Vec<(String, String, String)> {
        self.function_registry()
            .iter()
            .map(|(plugin, name, rf)| {
                (
                    plugin.to_string(),
                    name.to_string(),
                    rf.signature.render(name),
                )
            })
            .collect()
    }

    /// The [`PluginInit`] context handed to every plugin constructor (direct
    /// registration or factory): the plugin's name, the workspace root, the
    /// engine's skip dirs/globs, and its function slot.
    pub(crate) fn plugin_init_payload(&self, name: &str) -> PluginInit {
        PluginInit {
            name: name.to_string(),
            root: self.cfg.root.clone(),
            home: self.home.clone(),
            skip_dirs: self.skip_dirs(),
            skip_globs: self.skip_globs(),
            walker: self.walker.clone(),
            codegen_index: Arc::clone(&self.codegen_index),
            runtime: self.runtime.clone(),
            functions: Arc::clone(&self.function_slot),
            drivers: Arc::clone(&self.driver_schema_slot),
        }
    }

    /// This checkout's codegen file index.
    pub fn codegen_index(&self) -> &Arc<hwalk::codegen_index::CodegenIndex> {
        &self.codegen_index
    }

    /// The provenance-xattr probe every command of this engine reads an older
    /// heph's stamp through (`codegen import`'s walk). [`RealXattr`] unless a
    /// test replaced it (`set_xattr_probe`), so a test can count the probes
    /// a command makes, the `status` / `why` hint's included (spec: Upgrade).
    ///
    /// [`RealXattr`]: hwalk::codegen_index::import::RealXattr
    pub fn xattr_probe(&self) -> &Arc<dyn hwalk::codegen_index::import::XattrProbe> {
        &self.xattr_probe
    }

    /// The codegen index's cross-process locks (J9): a command takes them
    /// after resolving every def it needs, one at a time.
    pub fn codegen_locks(&self) -> &crate::engine::codegen_lock::CodegenLocks {
        &self.codegen_locks
    }

    /// The opening step of the codegen index: once per engine, at the start
    /// of the first request that can reach a reader (a provider call that may
    /// evaluate its source files, e.g. BUILD files; a target run; a
    /// write-back). Opens this
    /// checkout's db if it exists, on the blocking pool, under `rs`'s cancel
    /// token; never creates, imports or walks. A newer, corrupt or unreadable
    /// db fails the request, naming the file. A cancelled or failed step
    /// leaves the cell unset, so the next request tries again. After the
    /// first success this is one atomic load.
    pub async fn open_codegen_index(&self, rs: &RequestState) -> anyhow::Result<()> {
        if self.codegen_index_opened.initialized() {
            return Ok(());
        }
        self.codegen_index_opened
            .get_or_try_init(|| async {
                let index = Arc::clone(&self.codegen_index);
                let open = hcore::blocking::run(move || index.open_existing());
                tokio::select! {
                    biased;
                    () = hcore::hasync::Cancellable::cancelled(rs.ctoken()) => {
                        Err(anyhow::Error::new(hplugin::error::CancelledError))
                    }
                    r = open => r.map(drop).context("opening the codegen index"),
                }
            })
            .await
            .map(drop)
    }

    /// The targets' last-failure slots under `<home>/failures/`.
    pub fn failure_slots(&self) -> &crate::engine::failure_slot::FailureSlots {
        &self.failure_slots
    }

    /// Refuses `name` if it breaks the naming rule, is reserved, or is already
    /// taken by a registered plugin or a pending builtin factory.
    pub(crate) fn check_plugin_name(&self, name: &str, source: &str) -> anyhow::Result<()> {
        validate_plugin_name(name).with_context(|| format!("registering {source}"))?;
        let existing = self
            .plugins
            .get(name)
            .map(|p| p.source.clone())
            .or_else(|| {
                self.plugin_factories
                    .contains_key(name)
                    .then(|| format!("builtin plugin {name:?} (selectable from `plugins:`)"))
            });
        if let Some(existing) = existing {
            anyhow::bail!(
                "plugin name {name:?} is taken twice: by {existing}, and by {source}. \
                 Plugin names are unique across builtins and cdylibs; rename one of them"
            );
        }
        Ok(())
    }

    /// Registers an always-on builtin plugin: `build` runs now, with the
    /// [`PluginInit`] every plugin gets, and each part it returns is named after
    /// `name` (see [`component_name`]).
    pub fn register_plugin(
        &mut self,
        name: &str,
        build: impl FnOnce(&PluginInit) -> anyhow::Result<PluginParts>,
    ) -> anyhow::Result<()> {
        let source = format!("builtin plugin {name:?}");
        self.check_plugin_name(name, &source)?;
        let parts = build(&self.plugin_init_payload(name))
            .with_context(|| format!("constructing plugin {name:?}"))?;
        self.insert_plugin(Claimant::builtin(name), source, parts)
    }

    /// The one place a plugin's parts join the engine. `name` has passed
    /// [`Self::check_plugin_name`]; every component name is resolved and
    /// checked before anything is registered, so a refused plugin leaves no
    /// part behind.
    pub(crate) fn insert_plugin(
        &mut self,
        by: Claimant<'_>,
        source: String,
        parts: PluginParts,
    ) -> anyhow::Result<()> {
        self.check_plugin_name(by.plugin, &source)?;
        self.insert_checked_plugin(by, source, parts)
    }

    /// [`Self::insert_plugin`] past the name check: for the engine's own
    /// component under a reserved name.
    fn insert_checked_plugin(
        &mut self,
        by: Claimant<'_>,
        source: String,
        parts: PluginParts,
    ) -> anyhow::Result<()> {
        let name = by.plugin;
        if self.function_slot.is_sealed() {
            anyhow::bail!(
                "{source} registered after the engine sealed its function registry; every \
                 plugin must be registered before a provider first evaluates its sources"
            );
        }
        let PluginParts {
            provider,
            drivers,
            functions,
            hooks,
            runners,
            presenters,
            credential_decl,
            sources,
            cache_backends,
            hosts,
            holds,
            left_out,
            connections,
        } = parts;
        if !cache_backends.is_empty() && self.remote_caches.is_finished() {
            anyhow::bail!(
                "{source} registered a cache backend after the engine built its remote caches; \
                 every plugin must be registered before the first remote cache use"
            );
        }
        let cache_backends = self
            .remote_caches
            .cache_backends
            .prepare(by, cache_backends, |local| {
                resolve_component_name(name, local, "cache backend")
            })
            .with_context(|| format!("registering the cache backends of {source}"))?;
        let presenters = self
            .presenters
            .prepare(by, presenters, credential_decl, |local| {
                resolve_component_name(name, local, "credential presenter")
            })
            .with_context(|| format!("registering the credential presenters of {source}"))?;
        let mut credential_sources = Vec::with_capacity(sources.len());
        for s in sources {
            let component = resolve_component_name(name, s.name(), "credential source")
                .with_context(|| format!("registering the credential sources of {source}"))?;
            if self.credential_sources.contains_key(&component)
                || credential_sources.iter().any(|(c, _)| *c == component)
            {
                anyhow::bail!(
                    "plugin {name:?} registers the credential source `{component}`, which is \
                     already registered"
                );
            }
            credential_sources.push((component, s));
        }

        let mut host_names: Vec<String> = Vec::with_capacity(hosts.len());
        for def in &hosts {
            let full = resolve_component_name(name, &def.local, "host")?;
            if host_names.contains(&full) || self.hosts.get(&full).is_some() {
                anyhow::bail!(
                    "plugin {name:?} registers host {full:?} twice; give each host of one \
                     plugin its own local name"
                );
            }
            host_names.push(full);
        }

        let provider = match provider {
            Some(provider) => {
                let local = provider
                    .config(provider::ConfigRequest {})
                    .with_context(|| format!("reading the provider config of plugin {name:?}"))?
                    .name;
                let mut address_args: Vec<Box<str>> = provider
                    .address_args()
                    .into_iter()
                    .map(String::into_boxed_str)
                    .collect();
                address_args.sort_unstable();
                address_args.dedup();
                Some(Arc::new(Provider {
                    name: resolve_component_name(name, &local, "provider")?,
                    provider,
                    address_args: address_args.into_boxed_slice(),
                }))
            }
            None => None,
        };

        let mut resolved: Vec<Arc<Driver>> = Vec::with_capacity(drivers.len());
        for driver in drivers {
            let (driver, managed): (Box<dyn SDKDriver>, bool) = match driver {
                PluginDriver::Plain(d) => (d, false),
                PluginDriver::Managed(m) => (Box::new(self.new_managed_driver(m)), true),
            };
            let local = driver
                .config(driver::ConfigRequest {})
                .with_context(|| format!("reading a driver config of plugin {name:?}"))?
                .name;
            let full = resolve_component_name(name, &local, "driver")?;
            // Every driver registers here, a cdylib's included: an option
            // named like a target's metadata could never be set (I1).
            if let Some(field) = driver
                .schema()
                .fields
                .into_iter()
                .find(|f| hplugin::provider::META_KEYS.contains(&f.name.as_str()))
            {
                return Err(hplugin::error::ReservedDriverOption {
                    driver: full,
                    option: field.name,
                }
                .into());
            }
            if resolved.iter().any(|d| d.name == full) {
                anyhow::bail!(
                    "plugin {name:?} has two drivers named {full:?}; give each driver of one \
                     plugin its own local name (at most one may omit it)"
                );
            }
            resolved.push(Arc::new(Driver {
                name: full,
                driver,
                managed,
            }));
        }

        // Plugin names are unique and a component name always starts with its
        // plugin's, so these only fire for a test-only bare registration racing
        // a component of the same name — kept as a guard, not a rule.
        if let Some(p) = &provider
            && self.providers_by_name.contains_key(&p.name)
        {
            anyhow::bail!("provider with name '{}' already registered", p.name);
        }
        if let Some(d) = resolved
            .iter()
            .find(|d| self.drivers_by_name.contains_key(&d.name))
        {
            anyhow::bail!("driver with name '{}' already registered", d.name);
        }

        let mut info = PluginInfo {
            name: name.to_string(),
            source: source.clone(),
            provider: provider.as_ref().map(|p| p.name.clone()),
            drivers: resolved.iter().map(|d| d.name.clone()).collect(),
            functions: functions
                .iter()
                .map(|f| format!("heph.{name}.{}", f.name))
                .collect(),
            runners: runners.iter().map(|r| r.name().to_string()).collect(),
            hooks: hooks.len(),
            cache_backends: cache_backends
                .iter()
                .map(|b| CacheBackendInfo {
                    name: b.component.clone(),
                    schemes: b.decl.schemes.clone(),
                    https_hosts: b
                        .decl
                        .https_hosts
                        .iter()
                        .map(|h| HttpsHostInfo {
                            suffix: h.suffix.clone(),
                            hosts: h.rewrites.iter().map(|r| r.host.clone()).collect(),
                        })
                        .collect(),
                })
                .collect(),
            presenters: presenters.components().map(str::to_owned).collect(),
            sources: credential_sources.iter().map(|(c, _)| c.clone()).collect(),
            hosts: host_names.clone(),
            connections,
        };
        info.drivers.sort();
        info.functions.sort();
        info.runners.sort();
        info.cache_backends.sort_by(|a, b| a.name.cmp(&b.name));
        info.presenters.sort();
        info.sources.sort();
        info.hosts.sort();

        // All or nothing, and refused before any other part lands. `get_mut`
        // fails only once the registry has been handed out, which sealing does.
        let registry = Arc::get_mut(&mut self.functions).ok_or_else(|| {
            anyhow::anyhow!("{source} registered after the engine handed out its function registry")
        })?;
        registry
            .insert_with(name, functions, presenters.id_token_providers())
            .with_context(|| format!("registering the functions of {source}"))?;
        // A presentation's `helper` is typed by every registered presenter's
        // settings, so each plugin adding presenters redefines it.
        if !presenters.is_empty() {
            registry.define_type(
                hplugin::credential::HELPER_TYPE,
                self.presenters.helper_ty_with(&presenters),
            );
        }

        for runner in runners {
            self.register_exec_runner(runner)
                .with_context(|| format!("registering an exec runner of plugin {name:?}"))?;
        }
        if let Some(provider) = provider {
            self.providers.push(Arc::clone(&provider));
            self.providers_by_name
                .insert(provider.name.clone(), provider);
        }
        for driver in resolved {
            self.drivers.push(Arc::clone(&driver));
            self.drivers_by_name.insert(driver.name.clone(), driver);
        }
        self.hooks.extend(hooks);
        self.end.hold(holds);
        for (full, def) in host_names.into_iter().zip(hosts) {
            self.hosts.insert(full, def.host)?;
        }
        Arc::make_mut(&mut self.presenters).insert(presenters);
        self.remote_caches.kinds = self.presenters.kinds().to_vec();
        self.remote_caches.cache_backends.insert(cache_backends);
        self.credential_sources.extend(credential_sources);
        self.plugins.insert(name.to_string(), info);
        for (kind, why) in left_out {
            self.leave_out(name, kind, &why)?;
        }
        Ok(())
    }

    /// Keeps why `plugin` is loaded without its components of `kind`, where
    /// one of them is looked up.
    fn leave_out(
        &mut self,
        plugin: &str,
        kind: crate::engine::plugin_host::ComponentKind,
        why: &str,
    ) -> anyhow::Result<()> {
        use crate::engine::plugin_host::ComponentKind;
        let of = kind.key().replace('_', " ");
        let why = format!("plugin `{plugin}` is loaded without its {of}: {why}");
        let handed_out = || anyhow::anyhow!("{why}, and it is registered too late to say so");
        match kind {
            ComponentKind::Drivers => {
                self.drivers_left_out.insert(plugin.to_owned(), why);
            }
            ComponentKind::Sources => {
                self.sources_left_out.insert(plugin.to_owned(), why);
            }
            ComponentKind::Functions => {
                let functions = Arc::get_mut(&mut self.functions).ok_or_else(handed_out)?;
                functions.leave_out(plugin, why);
            }
            ComponentKind::Runners => {
                let runners = Arc::get_mut(&mut self.exec_runners).ok_or_else(handed_out)?;
                runners.leave_out(why);
            }
            ComponentKind::Presenters => {
                Arc::make_mut(&mut self.presenters).leave_out(plugin, why);
            }
            ComponentKind::CacheBackends => self.remote_caches.cache_backends.leave_out(why),
            // Nobody names a hook, and no plugin is loaded without its provider.
            ComponentKind::Hooks | ComponentKind::Providers => {}
        }
        Ok(())
    }

    /// The error for a credential naming the source `component`, which no
    /// plugin registered.
    pub(crate) fn no_source(&self, component: &str) -> anyhow::Error {
        match self.sources_left_out.get(plugin_of(component)) {
            Some(why) => anyhow::anyhow!("no credential source `{component}`: {why}"),
            None => anyhow::anyhow!("no credential source `{component}` is registered"),
        }
    }

    /// Every registered plugin with the full names of its components, sorted
    /// by plugin name. Surfaced via `heph tool plugin list`.
    pub fn plugins(&self) -> Vec<&PluginInfo> {
        let mut plugins: Vec<&PluginInfo> = self.plugins.values().collect();
        plugins.sort_by(|a, b| a.name.cmp(&b.name));
        plugins
    }

    /// Test convenience: registers a one-component plugin named after the
    /// provider's own reported name, which must follow the plugin naming rule.
    /// Shipped code registers through [`Self::register_plugin`].
    pub fn register_provider(
        &mut self,
        factory: impl FnOnce(&PluginInit) -> Box<dyn SDKProvider>,
    ) -> anyhow::Result<()> {
        let provider = factory(&self.plugin_init_payload(BARE_PLUGIN_NAME));
        let name = provider
            .config(provider::ConfigRequest {})
            .context("reading the provider config")?
            .name;
        let source = format!("register_provider of provider {name:?}");
        self.insert_plugin(
            Claimant::builtin(&name),
            source,
            PluginParts::default().with_provider(provider),
        )
    }

    /// Test convenience: registers a one-driver plugin named after the
    /// driver's own reported name. See [`Self::register_provider`].
    pub fn register_driver(
        &mut self,
        factory: impl FnOnce(&PluginInit) -> Box<dyn SDKDriver>,
    ) -> anyhow::Result<()> {
        let driver = factory(&self.plugin_init_payload(BARE_PLUGIN_NAME));
        self.insert_bare_driver(PluginDriver::Plain(driver))
    }

    /// Test convenience: registers a one-driver plugin named after the managed
    /// driver's own reported name. See [`Self::register_provider`].
    pub fn register_managed_driver(
        &mut self,
        factory: impl FnOnce(&PluginInit) -> Box<dyn SDKManagedDriver>,
    ) -> anyhow::Result<()> {
        let managed = factory(&self.plugin_init_payload(BARE_PLUGIN_NAME));
        self.insert_bare_driver(PluginDriver::Managed(managed))
    }

    fn insert_bare_driver(&mut self, driver: PluginDriver) -> anyhow::Result<()> {
        let name = match &driver {
            PluginDriver::Plain(d) => d.config(driver::ConfigRequest {})?.name,
            PluginDriver::Managed(m) => m.config(driver::ConfigRequest {})?.name,
        };
        let source = format!("register_driver of driver {name:?}");
        let parts = PluginParts {
            drivers: vec![driver],
            ..Default::default()
        };
        self.insert_plugin(Claimant::builtin(&name), source, parts)
    }

    /// Hand `hexecrunner` the resolver for this engine.
    ///
    /// Must be called once the engine is behind an `Arc`, because the resolver
    /// holds a `Weak` back to it. Both the CLI and the test harness do this
    /// immediately after `Arc::new`; without it, a target naming a runner fails
    /// with "no runner host is installed" rather than silently spawning
    /// locally.
    pub fn install_exec_runner_host(self: &Arc<Self>) {
        hexecrunner::install_host(Arc::new(
            crate::engine::execrunner_host::EngineRunnerHost::new(
                Arc::downgrade(self),
                Arc::clone(&self.exec_runners),
            ),
        ));
    }

    /// Register an exec runner a plugin implements, as a peer of the builtins.
    ///
    /// Takes `&mut self` deliberately. Plugins are loaded while the engine is
    /// still owned (`register_plugins` runs before `Arc::new`), so the registry
    /// is still uniquely referenced and `Arc::get_mut` succeeds. Once the engine
    /// is behind an `Arc` and the resolver holds a clone, the set of runners is
    /// fixed for the process — which is the property the by-name dispatch wants:
    /// no runner can appear after a target has already been told the name is
    /// unknown.
    pub fn register_exec_runner(
        &mut self,
        runner: Arc<dyn hexecrunner::registry::ExecRunner>,
    ) -> anyhow::Result<()> {
        let name = runner.name().to_string();
        Arc::get_mut(&mut self.exec_runners)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "exec runner '{name}' registered after the engine was shared. Runners must be \
                     registered during plugin load, before the resolver is handed a clone of the \
                     registry."
                )
            })?
            .register(runner)
    }

    /// Register a build-event hook. Hooks are observers — fed every emitted
    /// `BuildEvent` and never queried — so they need no name-uniqueness guard
    /// (two CI summary hooks would just both run). Loaded from out-of-process
    /// plugins (see `plugin_load`).
    pub fn register_hook(&mut self, hook: Arc<dyn SDKHook>) -> anyhow::Result<()> {
        self.hooks.push(hook);
        Ok(())
    }

    /// Snapshot of the registered hooks, cloned into a request's state so every
    /// emitted event fans out to them. Empty unless a hook plugin is configured.
    pub fn hooks(&self) -> Vec<Arc<dyn SDKHook>> {
        self.hooks.clone()
    }

    /// Registers a YAML-selected builtin: `factory` runs only when a
    /// `plugins: - { builtin: <name> }` entry selects it (see
    /// [`Self::apply_builtin`]), with that entry's `options:`.
    pub fn register_plugin_factory(
        &mut self,
        name: &str,
        factory: impl FnOnce(&PluginInit, &Options) -> anyhow::Result<PluginParts>
        + Send
        + Sync
        + 'static,
    ) -> anyhow::Result<()> {
        self.check_plugin_name(name, &format!("builtin plugin factory {name:?}"))?;
        self.plugin_factories
            .insert(name.to_string(), Box::new(factory));
        Ok(())
    }

    /// Absolute directories every plugin that walks the tree must prune by exact
    /// path: the engine-owned home (cache/sandboxes/locks — never packages) plus
    /// the literal (non-glob) `fs.skip` entries, resolved relative to the root.
    /// Whether anonymous usage telemetry is enabled for this engine (config
    /// `telemetry.enabled`, default `true`).
    pub fn telemetry_enabled(&self) -> bool {
        self.cfg.telemetry_enabled
    }

    pub fn skip_dirs(&self) -> Vec<PathBuf> {
        skip_dirs(&self.cfg, &self.home)
    }

    /// Exclude globs every tree-walking plugin honors: the always-on `.git`
    /// exclusion (a `.git` dir is never a build input, and submodules nest it)
    /// plus the glob `fs.skip` entries (e.g. `**/node_modules/**`). All are
    /// root-relative.
    pub fn skip_globs(&self) -> Vec<String> {
        skip_globs(&self.cfg)
    }

    /// Whether a caller that goes to one package without a walk may probe
    /// `pkg`: a normalized package path (no leading `/`, no `.` or `..`, no
    /// empty segment) that `fs.skip` and the engine's own exclusions
    /// ([`ignore`](Self::ignore)) leave in. It does not say a walk would list
    /// `pkg`: a symlinked directory and a package only a provider's own `skip`
    /// option excludes both pass, as they do for a `get`. Nor that `pkg`
    /// exists: probing one that does not answers no states.
    pub(crate) fn may_probe_package(&self, pkg: &PkgBuf) -> anyhow::Result<bool> {
        let path = pkg.as_str();
        if !join_rel_checked_pkg("", path).is_ok_and(|p| p == path) {
            return Ok(false);
        }
        Ok(!self
            .ignore
            .try_prunes_package(&self.cfg.root, Path::new(path))?)
    }

    /// Instantiate one built-in plugin by name (a `plugins: - { builtin: <name> }`
    /// entry), running its registered factory with `options` and registering
    /// the parts it returns under `name`. Errors if `name` has no registered
    /// factory. Factories are consumed — applying the same name twice errors.
    pub fn apply_builtin(&mut self, name: &str, options: &Options) -> anyhow::Result<()> {
        let Some(factory) = self.plugin_factories.remove(name) else {
            if self.plugins.contains_key(name) {
                anyhow::bail!("builtin plugin '{name}' is already registered");
            }
            // The names a `builtin:` entry can still apply.
            return Err(hconfig::unknown_builtin(
                name,
                self.plugin_factories.keys().map(String::as_str),
            ));
        };
        let parts = factory(&self.plugin_init_payload(name), options)
            .with_context(|| format!("constructing builtin plugin {name:?}"))?;
        let source = format!("builtin plugin {name:?}");
        self.insert_plugin(Claimant::builtin(name), source, parts)
    }
}

/// What the BUILD-file LSP reads off the registry; [`crate::engine::lsp`]
/// serves it.
impl Engine {
    /// The driver schemas the plugins read (`PluginInit.drivers`), sealed on
    /// demand.
    pub(crate) fn sealed_driver_schemas(&self) -> hplugin::driver::DriverSchemas {
        self.seal_functions();
        self.driver_schema_slot
            .get()
            .map(|s| (*s).clone())
            .unwrap_or_default()
    }

    /// The registered providers that declare a state schema, sorted.
    pub(crate) fn state_provider_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .providers_by_name
            .iter()
            .filter(|(_, p)| p.provider.state_schema().is_some())
            .map(|(name, _)| name.clone())
            .collect();
        names.sort();
        names
    }

    /// The `options:` a builtin plugin's config entry gives it; empty if absent.
    pub(crate) fn builtin_options(&self, name: &str) -> hplugin::config::Options {
        // Built-in providers carry their options on the matching `builtin:` plugin
        // entry. (cdylib-plugin providers self-describe and aren't keyed by name
        // in config, so they fall through to defaults here.)
        use crate::engine::config_yaml::PluginIdentifier;
        crate::engine::config_yaml::load_from_root(self.root())
            .ok()
            .and_then(|cfg| {
                cfg.plugins
                    .into_iter()
                    .find(|p| matches!(&p.identifier, PluginIdentifier::Builtin(b) if b == name))
                    .map(|p| p.options)
            })
            .unwrap_or_default()
    }
}

/// The free `cpu` capacity in whole CPUs, for the diag gauges; all of it
/// before the first admission has built the pool.
pub(crate) fn cpu_free_cpus(pools: &crate::engine::resource_pool::EnginePools) -> usize {
    let micros = pools
        .built()
        .and_then(|p| p.available(hplugin::provider::PoolName::CPU))
        .unwrap_or_else(|| pools.cpu_capacity());
    usize::try_from(micros / hplugin::driver::Resources::MICROS_PER_CPU).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// D12: the cpu capacity is the engine's `parallelism` CPUs (not today's
    /// `2 × parallelism` slots), read once beside `max_workers`; the engine's
    /// own fan-outs keep `2 × parallelism`.
    #[test]
    fn cpu_capacity_defaults_to_the_engines_parallelism() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config {
            parallelism: Some(4),
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        assert_eq!(
            engine.pools.cpu_capacity(),
            4 * hplugin::driver::Resources::MICROS_PER_CPU
        );
        assert_eq!(engine.max_workers, 4);
        assert_eq!(engine.fan_out, 8);
        // Nothing has been admitted, so the memory read has not happened yet.
        assert!(engine.pools.built().is_none());
        assert_eq!(
            engine
                .pools
                .get()
                .capacity(hplugin::provider::PoolName::CPU),
            Some(crate::engine::resource_pool::Limit::Bounded(
                4 * hplugin::driver::Resources::MICROS_PER_CPU
            ))
        );
    }

    #[test]
    fn the_home_ignores_itself() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
        let ignore = engine.home.join(".gitignore");
        assert_eq!(std::fs::read_to_string(&ignore).expect("read"), "*\n");

        // A file the user wrote is left alone.
        std::fs::write(&ignore, "custom\n").expect("write");
        drop(engine);
        let engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
        assert_eq!(
            std::fs::read_to_string(engine.home.join(".gitignore")).expect("read"),
            "custom\n"
        );
    }

    /// A `fs.skip` glob that does not parse fails the engine's construction,
    /// naming the section and the pattern.
    #[test]
    fn a_malformed_fs_skip_glob_fails_construction() {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let err = Engine::new(Config {
            fs_skip: vec!["a/**b".to_string()],
            ..Config::for_tests(dir.path())
        })
        .err()
        .expect("must be rejected");
        let text = format!("{err:#}");
        assert!(
            text.starts_with("constructing plugin \"fs\": invalid ignore pattern 'a/**b'"),
            "{text}"
        );
    }

    // Names the dir after pid 1 (init/launchd): always alive, always owned by
    // another user, so a non-root caller's `kill(1, 0)` always answers
    // `EPERM`. That is precisely the case the old `kill(pid, 0) == 0` check
    // got backwards — `EPERM` means the process exists and isn't ours, not
    // that it's dead — and it is what let the sweep reclaim a live process's
    // sandbox out from under it. The fix doesn't probe the pid at all: it
    // probes whether `<dir>/lock` is held, which this test pins by holding it
    // itself for the sweep's whole duration.
    #[test]
    fn sweep_preserves_a_dir_whose_lock_is_held() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("sandboxfuse1");
        std::fs::create_dir_all(&dir).expect("create sandboxfuse dir");
        let guard = FLock::new(dir.join("lock"))
            .try_lock()
            .expect("try_lock")
            .expect("lock free");

        sweep_stale_sandboxfuse_dirs(home.path());

        assert!(
            dir.exists(),
            "a dir whose lock is held must survive the sweep"
        );
        drop(guard);
    }

    #[test]
    fn sweep_removes_a_dir_whose_lock_is_not_held() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = home.path().join("sandboxfuse2");
        std::fs::create_dir_all(&dir).expect("create sandboxfuse dir");
        // A lock file can exist without being held (its owner exited without
        // unlinking it, or it was never acquired): `try_lock` then drop
        // leaves exactly that on disk.
        drop(
            FLock::new(dir.join("lock"))
                .try_lock()
                .expect("try_lock")
                .expect("lock free"),
        );

        sweep_stale_sandboxfuse_dirs(home.path());

        assert!(
            !dir.exists(),
            "a dir whose lock is not held must be reclaimed"
        );
    }

    #[test]
    fn sweep_ignores_entries_that_do_not_match_the_naming_scheme() {
        let home = tempfile::tempdir().expect("tempdir");
        let unrelated = home.path().join("sandboxfuse-not-a-pid");
        std::fs::create_dir_all(&unrelated).expect("create dir");

        sweep_stale_sandboxfuse_dirs(home.path());

        assert!(
            unrelated.exists(),
            "a dir whose suffix isn't a pid must be left alone"
        );
    }

    mod plugins {
        use super::super::*;
        use crate::engine::driver::{
            ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
            DriverSchema, ParseRequest, ParseResponse, RunRequest, RunResponse,
        };
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use hcore::hasync::Cancellable;

        /// A driver that only has a name: registration never runs it.
        struct NamedDriver(&'static str);

        #[async_trait::async_trait]
        impl SDKDriver for NamedDriver {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: self.0.to_string(),
                })
            }
            fn schema(&self) -> DriverSchema {
                DriverSchema::default()
            }
            async fn parse(
                &self,
                _req: ParseRequest,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<ParseResponse> {
                anyhow::bail!("not under test")
            }
            async fn apply_transitive(
                &self,
                _req: ApplyTransitiveRequest,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<ApplyTransitiveResponse> {
                anyhow::bail!("not under test")
            }
            async fn run<'a, 'io>(
                &self,
                _req: RunRequest<'a, 'io>,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not under test")
            }
            async fn run_shell<'a, 'io>(
                &self,
                _req: RunRequest<'a, 'io>,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not under test")
            }
        }

        fn provider(name: &'static str) -> Box<dyn SDKProvider> {
            Box::new(
                FaultProvider::new(
                    vec![],
                    Faults {
                        name: Some(name),
                        ..Default::default()
                    },
                )
                .expect("fault provider"),
            )
        }

        fn engine() -> (tempfile::TempDir, Engine) {
            let root = tempfile::tempdir().expect("tempdir");
            let engine = Engine::new(Config::for_tests(root.path())).expect("engine");
            (root, engine)
        }

        fn sorted(names: impl Iterator<Item = String>) -> Vec<String> {
            let mut v: Vec<String> = names.collect();
            v.sort();
            v
        }

        /// A driver whose schema declares one option.
        struct OptionDriver(&'static str);

        #[async_trait::async_trait]
        impl SDKDriver for OptionDriver {
            fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
                Ok(ConfigResponse {
                    name: String::new(),
                })
            }
            fn schema(&self) -> DriverSchema {
                DriverSchema {
                    fields: vec![crate::engine::driver::DriverField::new(
                        self.0,
                        hcore::htvalue::signature::ParamType::String,
                        "",
                        false,
                    )],
                    ..DriverSchema::default()
                }
            }
            async fn parse(
                &self,
                _req: ParseRequest,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<ParseResponse> {
                anyhow::bail!("not under test")
            }
            async fn apply_transitive(
                &self,
                _req: ApplyTransitiveRequest,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<ApplyTransitiveResponse> {
                anyhow::bail!("not under test")
            }
            async fn run<'a, 'io>(
                &self,
                _req: RunRequest<'a, 'io>,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not under test")
            }
            async fn run_shell<'a, 'io>(
                &self,
                _req: RunRequest<'a, 'io>,
                _ctoken: &(dyn Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not under test")
            }
        }

        /// A driver option named like a target's metadata (`doc`, `params`,
        /// `attach`, `endpoints`) would never reach the driver: the provider
        /// carries those beside the spec (I1). Registering such a driver
        /// fails, typed, naming the driver and the option, and registers
        /// nothing (board r1 compatibility MAJOR).
        #[tokio::test]
        async fn a_driver_option_named_like_target_metadata_is_refused() {
            for option in ["doc", "params", "attach", "endpoints"] {
                let (_root, mut e) = engine();
                let err = e
                    .register_plugin("mine", |_| {
                        Ok(PluginParts::default().with_driver(Box::new(OptionDriver(option))))
                    })
                    .expect_err(option);
                let refused = hcore::hmemoizer::find::<hplugin::error::ReservedDriverOption>(&err)
                    .unwrap_or_else(|| panic!("{option}: not typed: {err:#}"));
                assert_eq!(refused.driver, "mine", "{option}");
                assert_eq!(refused.option, option);
                assert!(!e.drivers_by_name.contains_key("mine"), "{option}");
            }
            let (_root, mut e) = engine();
            e.register_plugin("mine", |_| {
                Ok(PluginParts::default().with_driver(Box::new(OptionDriver("docs"))))
            })
            .expect("a near name is the driver's own");
        }

        #[tokio::test]
        async fn provider_and_driver_names_follow_the_plugin() {
            let (_root, mut e) = engine();
            e.register_plugin("mine", |_| {
                Ok(PluginParts::default()
                    .with_provider(provider(""))
                    .with_driver(Box::new(NamedDriver("")))
                    .with_driver(Box::new(NamedDriver("extra"))))
            })
            .expect("register");
            assert!(
                e.providers_by_name.contains_key("mine"),
                "no local name → <plugin>"
            );
            assert!(
                e.drivers_by_name.contains_key("mine"),
                "no local name → <plugin>"
            );
            assert!(
                e.drivers_by_name.contains_key("mine.extra"),
                "local name → <plugin>.<name>"
            );
            assert!(!e.drivers_by_name.contains_key("extra"), "never bare");

            // A local name equal to its plugin's is the plugin's own.
            e.register_plugin("same", |_| {
                Ok(PluginParts::default()
                    .with_provider(provider("same"))
                    .with_driver(Box::new(NamedDriver("same"))))
            })
            .expect("register");
            assert!(e.providers_by_name.contains_key("same"));
            assert!(e.drivers_by_name.contains_key("same"));

            // Two drivers of one plugin that both omit the name collide, and
            // the plugin registers nothing.
            let err = e
                .register_plugin("twice", |_| {
                    Ok(PluginParts::default()
                        .with_provider(provider(""))
                        .with_driver(Box::new(NamedDriver("")))
                        .with_driver(Box::new(NamedDriver(""))))
                })
                .expect_err("two unnamed drivers");
            let msg = format!("{err:#}");
            assert!(msg.contains("plugin \"twice\""), "{msg}");
            assert!(
                !e.providers_by_name.contains_key("twice"),
                "nothing half-registered"
            );
            assert!(!e.drivers_by_name.contains_key("twice"));
            // Nor is the name taken: the plugin can be registered once fixed.
            e.register_plugin("twice", |_| {
                Ok(PluginParts::default().with_driver(Box::new(NamedDriver(""))))
            })
            .expect("name is still free");
        }

        /// A driver name that is a plugin's lists the drivers the registry
        /// holds for that plugin, and no other plugin's: not `archived`'s,
        /// whose name starts like it, and none for a name no plugin has.
        #[tokio::test]
        async fn unknown_driver_lists_the_named_plugins_drivers() {
            let (_root, mut e) = engine();
            e.register_plugin("archive", |_| {
                Ok(PluginParts::default()
                    .with_driver(Box::new(NamedDriver("extract")))
                    .with_driver(Box::new(NamedDriver("create"))))
            })
            .expect("register");
            e.register_plugin("archived", |_| {
                Ok(PluginParts::default().with_driver(Box::new(NamedDriver("x"))))
            })
            .expect("register");
            let of = |name: &str| {
                let err = e.driver_not_found(name);
                hcore::hmemoizer::downcast_chain_ref::<hplugin::error::DriverNotFound>(&err)
                    .expect("typed")
                    .of_plugin
                    .clone()
            };
            assert_eq!(of("archive"), ["archive.create", "archive.extract"]);
            assert!(of("arch").is_empty());
            assert_eq!(of("archived"), ["archived.x"]);
            assert!(of("nosuch").is_empty());
        }

        #[tokio::test]
        async fn duplicate_plugin_name_is_refused() {
            let (_root, mut e) = engine();

            // Builtin vs builtin: `fs` is registered by `Engine::new`.
            let err = e
                .register_plugin("fs", |_| Ok(PluginParts::default()))
                .expect_err("second fs");
            let msg = format!("{err:#}");
            assert_eq!(
                msg,
                "plugin name \"fs\" is taken twice: by builtin plugin \"fs\", and by builtin \
                 plugin \"fs\". Plugin names are unique across builtins and cdylibs; rename one \
                 of them"
            );

            // A cdylib named after a builtin: both sources are named.
            let err = e
                .insert_plugin(
                    Claimant::loaded("fs"),
                    "cdylib plugin /p/libfs.so (manifest /p/heph-fs-plugin.json)".to_string(),
                    PluginParts::default().with_driver(Box::new(NamedDriver(""))),
                )
                .expect_err("cdylib fs");
            let msg = format!("{err:#}");
            assert!(msg.contains("by builtin plugin \"fs\""), "{msg}");
            assert!(
                msg.contains("by cdylib plugin /p/libfs.so (manifest /p/heph-fs-plugin.json)"),
                "{msg}"
            );

            // A pending YAML builtin holds its name too.
            e.register_plugin_factory("lazy", |_, _| Ok(PluginParts::default()))
                .expect("factory");
            let err = e
                .register_plugin("lazy", |_| Ok(PluginParts::default()))
                .expect_err("taken by a factory");
            assert!(format!("{err:#}").contains("selectable from `plugins:`"));

            // A bare test registration is a plugin like any other.
            let err = e
                .register_driver(|_| Box::new(NamedDriver("group")))
                .expect_err("group is a builtin");
            assert!(format!("{err:#}").contains("plugin name \"group\" is taken twice"));
        }

        #[tokio::test]
        async fn plugin_named_core_is_refused() {
            let (_root, mut e) = engine();
            let err = e
                .register_plugin("core", |_| Ok(PluginParts::default()))
                .expect_err("core is reserved");
            assert_eq!(
                format!("{err:#}"),
                "registering builtin plugin \"core\": plugin name \"core\" is reserved (it is \
                 the built-in `heph.core` namespace); choose another name"
            );
            assert!(!e.plugins.contains_key("core"));
        }

        /// `types` is the static `heph.types` namespace, reserved like `core`:
        /// a builtin is refused at registration (a cdylib's manifest name goes
        /// through the same `validate_plugin_name`, see `plugin_load`).
        #[tokio::test]
        async fn types_name_reserved() {
            let (_root, mut e) = engine();
            let err = e
                .register_plugin("types", |_| Ok(PluginParts::default()))
                .expect_err("types is reserved");
            assert_eq!(
                format!("{err:#}"),
                "registering builtin plugin \"types\": plugin name \"types\" is reserved (it is \
                 the built-in `heph.types` namespace); choose another name"
            );
            assert!(!e.plugins.contains_key("types"));
            let err = e
                .register_plugin_factory("types", |_, _| Ok(PluginParts::default()))
                .expect_err("a factory named types is reserved too");
            assert!(
                format!("{err:#}").contains("plugin name \"types\" is reserved"),
                "{err:#}"
            );
        }

        #[tokio::test]
        async fn invalid_plugin_name_is_refused() {
            let (_root, mut e) = engine();
            for name in ["", "a.b", "my-plugin", "Go", "1st", "a b", "é"] {
                let err = e
                    .register_plugin(name, |_| Ok(PluginParts::default()))
                    .expect_err(name);
                assert_eq!(
                    format!("{err:#}"),
                    format!(
                        "registering builtin plugin {name:?}: invalid plugin name {name:?}: a \
                         plugin name must match `[a-z_][a-z0-9_]*`, because it is the \
                         plugin's `heph.<name>` namespace"
                    )
                );
            }
            // The rule's edges are accepted.
            for name in ["_", "_x", "a1_b2"] {
                e.register_plugin(name, |_| Ok(PluginParts::default()))
                    .unwrap_or_else(|err| panic!("{name}: {err:#}"));
            }
            // A local name follows the same rule, so `<plugin>.<local>` parses.
            let err = e
                .register_plugin("ok", |_| {
                    Ok(PluginParts::default().with_driver(Box::new(NamedDriver("a.b"))))
                })
                .expect_err("dotted local name");
            assert!(format!("{err:#}").contains("local name \"a.b\""));
        }

        /// A function that only has a name: registration never calls it.
        struct NoopFn;

        #[async_trait::async_trait]
        impl hplugin::function::PluginFn for NoopFn {
            async fn call(
                &self,
                _: &hplugin::function::FnCallContext<'_>,
                _: hplugin::function::FnArgs,
            ) -> anyhow::Result<hplugin::function::FnOutcome> {
                anyhow::bail!("not under test")
            }
        }

        fn function(name: &str) -> PluginFnDef {
            use hcore::htvalue::signature::{FnSignature, ParamType};
            PluginFnDef {
                name: name.to_string(),
                signature: FnSignature {
                    positional: vec![],
                    named: vec![],
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(NoopFn),
            }
        }

        #[tokio::test]
        async fn builtin_bundle_registers_provider_drivers_and_functions() {
            let (_root, mut e) = engine();
            e.register_plugin_factory("bundle", |init, opts| {
                // The factory sees the same init every plugin gets — its own
                // name included — and its own YAML options.
                assert!(init.root.is_absolute());
                assert_eq!(init.name, "bundle");
                let local: String =
                    hplugin::config::decode_opt(opts, "bundle", "local")?.unwrap_or_default();
                let local: &'static str = Box::leak(local.into_boxed_str());
                Ok(PluginParts::default()
                    .with_provider(provider(""))
                    .with_driver(Box::new(NamedDriver("")))
                    .with_driver(Box::new(NamedDriver(local)))
                    .with_functions(vec![function(local)]))
            })
            .expect("factory");
            assert!(
                !e.providers_by_name.contains_key("bundle"),
                "a factory waits for config"
            );

            let opts: Options = serde_yaml::from_str("local: from_opts").expect("opts");
            e.apply_builtin("bundle", &opts).expect("apply");
            assert_eq!(
                sorted(
                    e.drivers_by_name
                        .keys()
                        .filter(|n| n.starts_with("bundle"))
                        .cloned()
                ),
                vec!["bundle", "bundle.from_opts"]
            );
            assert!(e.providers_by_name.contains_key("bundle"));
            assert!(
                e.function_registry().get("bundle", "from_opts").is_some(),
                "the bundle's function registers under the bundle's name"
            );

            let info = e
                .plugins()
                .into_iter()
                .find(|p| p.name == "bundle")
                .expect("bundle is listed");
            assert_eq!(info.source, "builtin plugin \"bundle\"");
            assert_eq!(info.provider.as_deref(), Some("bundle"));
            assert_eq!(info.drivers, vec!["bundle", "bundle.from_opts"]);
            assert_eq!(info.functions, vec!["heph.bundle.from_opts"]);
        }

        /// `heph tool plugin list` lists each cache backend under its full name
        /// with the schemes it declared, and each presenter and source.
        #[tokio::test]
        async fn plugin_info_lists_backends_presenters_and_sources() {
            use crate::engine::cache_backend_registry::tests::DeclOnly;
            let (_root, mut e) = engine();
            e.register_plugin("objs", |_| {
                Ok(PluginParts::default().with_cache_backends(vec![
                    Arc::new(DeclOnly {
                        name: "",
                        schemes: vec!["objs".to_owned(), "objs2".to_owned()],
                        accepts: Vec::new(),
                    }),
                    Arc::new(DeclOnly {
                        name: "alt",
                        schemes: vec!["objalt".to_owned()],
                        accepts: Vec::new(),
                    }),
                ]))
            })
            .expect("register");
            let plugins = e.plugins();
            let objs = plugins
                .iter()
                .find(|p| p.name == "objs")
                .expect("objs is listed");
            let backends: Vec<(&str, &[String])> = objs
                .cache_backends
                .iter()
                .map(|b| (b.name.as_str(), b.schemes.as_slice()))
                .collect();
            assert_eq!(
                backends,
                vec![
                    ("objs", &["objs".to_owned(), "objs2".to_owned()][..]),
                    ("objs.alt", &["objalt".to_owned()][..]),
                ]
            );
            let auth = plugins
                .iter()
                .find(|p| p.name == "auth")
                .expect("auth is listed");
            assert!(auth.cache_backends.is_empty());
            assert!(
                auth.presenters.iter().all(|p| p.starts_with("auth."))
                    && auth.presenters.contains(&"auth.template".to_owned()),
                "{:?}",
                auth.presenters
            );
            assert!(!auth.sources.is_empty(), "the builtin sources are listed");
            assert!(auth.sources.is_sorted() && auth.presenters.is_sorted());
        }

        /// A builtin applied twice is refused, before the seal.
        #[tokio::test]
        async fn builtin_bundle_applies_once() {
            let (_root, mut e) = engine();
            e.register_plugin_factory("bundle", |_, _| Ok(PluginParts::default()))
                .expect("factory");
            let opts = Options::default();
            e.apply_builtin("bundle", &opts).expect("apply");
            let err = e.apply_builtin("bundle", &opts).expect_err("applied twice");
            assert_eq!(
                format!("{err:#}"),
                "builtin plugin 'bundle' is already registered"
            );
        }

        /// D6: the slot every plugin gets errs until the engine seals it, and
        /// resolves the engine's registry after.
        #[tokio::test]
        async fn registry_read_before_seal_is_an_error() {
            let (_root, mut e) = engine();
            let mut seen = None;
            e.register_plugin("early", |init| {
                seen = Some(Arc::clone(&init.functions));
                Ok(PluginParts::default().with_functions(vec![function("f")]))
            })
            .expect("register");
            let slot = seen.expect("init carries the slot");
            let err = slot.get().expect_err("read before the seal");
            assert!(
                format!("{err:#}").contains("before every plugin was registered"),
                "{err:#}"
            );

            e.seal_functions();
            let registry = slot.get().expect("sealed");
            assert!(registry.get("early", "f").is_some());
            assert!(registry.get("fs", "glob").is_some());
        }

        /// The driver schema slot every plugin gets errs until the seal, then
        /// holds exactly each registered driver's `schema()`, by name.
        #[tokio::test]
        async fn driver_schemas_sealed_with_registered_drivers() {
            let (_root, mut e) = engine();
            let mut seen = None;
            e.register_plugin("early", |init| {
                seen = Some(Arc::clone(&init.drivers));
                Ok(PluginParts::default())
            })
            .expect("register");
            let slot = seen.expect("init carries the slot");
            let err = slot.get().expect_err("read before the seal");
            assert!(
                format!("{err:#}").contains("before every plugin was registered"),
                "{err:#}"
            );

            e.seal_functions();
            let sealed = slot.get().expect("sealed");
            let names: Vec<String> = sealed.keys().cloned().collect();
            assert_eq!(names, e.driver_names());
            assert!(!names.is_empty(), "the builtins register drivers");
            assert!(
                sealed.values().any(|s| !s.fields.is_empty()),
                "some driver has a field to compare"
            );
            for (name, schema) in sealed.iter() {
                let registered = e.driver_schema(name).expect("registered");
                assert_eq!(format!("{schema:?}"), format!("{registered:?}"), "{name}");
            }
        }

        /// A presentation's `helper`, wherever a signature or a driver schema
        /// holds it, is one shorthand and one helper dict per registered
        /// presenter, each dict exactly that presenter's declared settings —
        /// a plugin registered after the one whose functions hold it
        /// included.
        #[tokio::test]
        async fn the_helper_type_has_one_member_per_presenter_with_exactly_its_fields() {
            use hcore::htvalue::signature::ParamType;
            use hplugin::credential::{
                CredentialPresenter, HelperField, HelperFieldType, PresentRequest, PresenterDecl,
                Rendered,
            };
            struct Fixture(&'static str, Vec<HelperField>);
            #[async_trait::async_trait]
            impl CredentialPresenter for Fixture {
                fn name(&self) -> &str {
                    self.0
                }
                fn declaration(&self) -> PresenterDecl {
                    PresenterDecl {
                        helper_fields: self.1.clone(),
                        ..PresenterDecl::default()
                    }
                }
                async fn present(&self, _: &PresentRequest) -> anyhow::Result<Rendered> {
                    Ok(Rendered::default())
                }
            }
            fn field(ty: &ParamType, name: &str) -> ParamType {
                let ParamType::Struct(fields) = ty else {
                    panic!("{} is no struct", ty.render());
                };
                fields
                    .iter()
                    .find(|f| f.name == name)
                    .unwrap_or_else(|| panic!("no field {name}"))
                    .ty
                    .clone()
            }

            let (_root, mut e) = engine();
            e.register_plugin("late", |_| {
                Ok(PluginParts::default().with_presenters(vec![
                    Arc::new(Fixture(
                        "b",
                        vec![HelperField::new("hosts", HelperFieldType::Strings)],
                    )),
                    Arc::new(Fixture("a", vec![])),
                ]))
            })
            .expect("register");
            e.seal_functions();

            let expected =
                hplugin::credential::helper_union(e.presenter_components().into_iter().map(|c| {
                    let decl = e.presenter(c).expect("registered").declaration();
                    (c, decl.helper_fields.as_slice())
                }));
            for component in ["late.a", "late.b"] {
                assert!(expected.literals().contains(&component), "{component}");
            }
            assert!(
                expected.matches(&hcore::htvalue::Value::Map(
                    [
                        (
                            "presenter".to_string(),
                            hcore::htvalue::Value::String("late.b".into())
                        ),
                        ("hosts".to_string(), hcore::htvalue::Value::List(vec![])),
                    ]
                    .into()
                ))
            );

            let registry = e.function_registry();
            let env = registry.get("auth", "env").expect("auth.env");
            let present = env
                .signature
                .named
                .iter()
                .find(|p| p.name == "present")
                .expect("present");
            assert_eq!(field(&present.ty, "helper"), expected);
            assert_eq!(field(&env.signature.returns, "present"), present.ty);
            assert!(!env.signature.has_named());

            let schema = e.driver_schema("auth.credential").expect("auth.credential");
            let field_ty = |name: &str| {
                schema
                    .fields
                    .iter()
                    .find(|f| f.name == name)
                    .unwrap_or_else(|| panic!("no schema field {name}"))
                    .ty
                    .clone()
            };
            assert_eq!(field(&field_ty("present"), "helper"), expected);
            assert!(!field_ty("sources").has_named());
            let sealed = e.sealed_driver_schemas();
            assert_eq!(
                sealed["auth.credential"]
                    .fields
                    .iter()
                    .map(|f| &f.ty)
                    .collect::<Vec<_>>(),
                schema.fields.iter().map(|f| &f.ty).collect::<Vec<_>>()
            );
        }

        /// D6: once the registry is sealed, registering a plugin is an error
        /// naming the plugin — never a function that silently misses the
        /// namespace every evaluated source file (e.g. a BUILD file) already
        /// sees.
        #[tokio::test]
        async fn plugin_registered_after_seal_is_refused() {
            let (_root, mut e) = engine();
            let _ = e.function_registry();
            let err = e
                .register_plugin("late", |_| {
                    Ok(PluginParts::default().with_functions(vec![function("f")]))
                })
                .expect_err("registered after the seal");
            let msg = format!("{err:#}");
            assert!(msg.contains("builtin plugin \"late\""), "{msg}");
            assert!(msg.contains("after the engine sealed"), "{msg}");
            assert!(e.function_registry().get("late", "f").is_none());
        }

        /// I2: a function-bearing plugin may have no provider; the two never
        /// shared a namespace by accident.
        #[tokio::test]
        async fn auth_is_functions_and_a_driver_without_a_provider() {
            let (_root, e) = engine();
            assert!(!e.providers_by_name.contains_key("auth"));
            assert!(e.drivers_by_name.contains_key("auth.credential"));
            assert!(e.function_registry().get("auth", "env").is_some());
        }
    }
}
