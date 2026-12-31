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
use std::path::PathBuf;
use std::sync::Arc;

pub use host_api::ComponentKind;

/// Context the engine injects when constructing any plugin (provider, driver, or
/// managed driver, whether registered directly or through a factory). It holds
/// the workspace root and the filesystem-skip config every tree walk must honor.
/// `fs.skip` entries are split by the engine into literal directories ([`skip_dirs`])
/// and glob patterns ([`skip_globs`]).
///
/// [`skip_dirs`]: PluginInit::skip_dirs
/// [`skip_globs`]: PluginInit::skip_globs
pub struct PluginInit {
    /// The plugin's name: its registration key (a builtin) or its manifest's
    /// `name` (a cdylib). It names the plugin's `heph.<name>` namespace and
    /// prefixes every component's name. The plugin may use it in messages.
    pub name: String,
    pub root: PathBuf,
    /// The resolved heph home. It is the in-process counterpart of the cdylib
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
    /// It is built before any plugin, without disk access. The engine opens its
    /// db, if one exists, at the start of the first request that can reach a
    /// reader. That is before any provider evaluates a source file and before
    /// any target runs, so a lookup finds it open. A lookup that ran first would
    /// open it itself (`CodegenIndex::snapshot` opens a db that appeared), so
    /// the order affects the cost, never the answer.
    pub codegen_index: Arc<hwalk::codegen_index::CodegenIndex>,
    /// The engine's runtime. An in-process plugin's memoizers spawn their
    /// computations on it. A plugin must use this one and not look for one
    /// itself. A cdylib plugin uses its own runtime instead.
    pub runtime: tokio::runtime::Handle,
    /// This engine's function registry, for a plugin whose functions call
    /// another plugin's (`heph.<plugin>.<fn>` by `(plugin, fn)`). It is sealed
    /// after the plugins have registered and before any provider evaluates a
    /// source file. Reading it earlier is an error. Never share it across
    /// engines.
    pub functions: Arc<FunctionSlot>,
    /// Every registered driver's schema, sealed with [`Self::functions`].
    /// Reading it earlier is an error. A provider may expose it to its source
    /// files; the buildfile plugin, for example, builds
    /// `heph.types.<driver>.Kwargs` from it.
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
/// names each component after it. The name is `<plugin>` for a component that
/// reports no local name (or one equal to the plugin's), and
/// `<plugin>.<local>` otherwise.
#[derive(Default)]
pub struct PluginParts {
    pub provider: Option<Box<dyn SDKProvider>>,
    pub drivers: Vec<PluginDriver>,
    /// The functions providers expose to the source files they evaluate,
    /// `heph.<plugin>.<fn>` (e.g. in the buildfile provider's BUILD file). A
    /// plugin may have functions and no provider at all.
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
    /// `<plugin>.<local>`. All hosts of one plugin come from one host of its
    /// own, so that there is one chain of hosts below each.
    pub hosts: Vec<HostDef>,
    /// What has to live for as long as the engine may use the plugin. The
    /// engine does not look into it. It is dropped once the engine has ended,
    /// after its runners' shutdowns. Dropping the one of a native library ends
    /// the processes the library started. The order of the drops is not
    /// defined, so a guest's own entry must hold what the guest needs of its
    /// host in order to end.
    pub holds: Vec<Arc<dyn std::any::Any + Send + Sync>>,
    /// The kinds of component that this heph and the plugin cannot share, each
    /// once, with the reason. A user who names such a component is told why.
    pub left_out: Vec<(ComponentKind, String)>,
    /// What a manifest plugin and this heph agreed on, for each host that made
    /// a connection, by the host's full name. A host that has nothing to agree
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
