//! What a plugin contributes to heph ([`PluginParts`]) and what it is given to
//! make it ([`PluginInit`]): the same for a builtin plugin and for one that a
//! host ([`crate::host`]) runs.

use crate::connection::PluginConnection;
use crate::host::{HostDef, PluginHost};
use hdriver_support::driver_managed::ManagedDriver as SDKManagedDriver;
use hplugin::driver::Driver as SDKDriver;
use hplugin::function::{FunctionSlot, PluginFnDef};
use hplugin::hook::Hook as SDKHook;
use hplugin::provider::Provider as SDKProvider;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

/// A component kind an entry serves, in kind order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ComponentKind {
    Providers,
    Drivers,
    Functions,
    Hooks,
    Runners,
    /// Credential presenters.
    Presenters,
    /// Credential source kinds.
    Sources,
    /// Remote cache backends.
    CacheBackends,
}

impl ComponentKind {
    /// Every kind, in kind order.
    pub const ALL: [Self; 8] = [
        Self::Providers,
        Self::Drivers,
        Self::Functions,
        Self::Hooks,
        Self::Runners,
        Self::Presenters,
        Self::Sources,
        Self::CacheBackends,
    ];

    /// The `entries` key.
    pub fn key(self) -> &'static str {
        match self {
            Self::Providers => "providers",
            Self::Drivers => "drivers",
            Self::Functions => "functions",
            Self::Hooks => "hooks",
            Self::Runners => "runners",
            Self::Presenters => "presenters",
            Self::Sources => "sources",
            Self::CacheBackends => "cache_backends",
        }
    }

    /// The kind an `entries` key names, if this heph knows it.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.key() == key)
    }
}

impl fmt::Display for ComponentKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.key())
    }
}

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
    pub home: hconfig::HomeDir,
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
    pub hosts: Vec<HostDef>,
    /// What has to live for as long as the engine may use the plugin, opaque
    /// to it. Dropped once the engine has ended, after its runners' shutdowns:
    /// a native library's ends the processes the library started.
    pub holds: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    /// The kinds of which this heph and the plugin cannot share components,
    /// each once, and why: whoever names such a component is told.
    pub left_out: Vec<(ComponentKind, String)>,
    /// What a manifest plugin and this heph have between them, each with the
    /// host that made it, by its full name. A host that has nothing to agree
    /// on with a plugin gives none.
    pub connections: Vec<(String, PluginConnection)>,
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

    /// `host`, reachable as `<plugin>.<local>` ([`Self::hosts`]).
    pub fn with_host(mut self, local: impl Into<String>, host: Arc<dyn PluginHost>) -> Self {
        let local = local.into();
        self.hosts.push(HostDef { local, host });
        self
    }
}
