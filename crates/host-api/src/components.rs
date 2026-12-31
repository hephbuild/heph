//! What an [`Adapter`](crate::Adapter) makes of a guest ([`Components`]).

use hdriver_support::driver_managed::ManagedDriver;
use hexecrunner::registry::ExecRunner;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::source::CredentialSource;
use hplugin::credential::{CredentialPresenter, PluginCredentialDecl};
use hplugin::function::PluginFnDef;
use hplugin::hook::Hook;
use hplugin::provider::Provider;
use std::sync::Arc;

/// Everything that one guest has. heph names each component after the guest.
///
/// heph puts nothing of the host or of the guest's code into a key.
#[derive(Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Components {
    /// Like every driver, each one must put all that can change an output into the def hash of its
    /// targets. That includes its own code, its options and the host's version, where they can.
    pub drivers: Vec<Box<dyn ManagedDriver>>,
    pub functions: Vec<PluginFnDef>,
    pub provider: Option<Box<dyn Provider>>,
    pub hooks: Vec<Arc<dyn Hook>>,
    /// Each one must put all that can change an output into its `fingerprint`.
    pub runners: Vec<Arc<dyn ExecRunner>>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    /// What the guest says about credentials beside its components.
    pub credentials: PluginCredentialDecl,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
}

impl Components {
    pub(crate) fn into_parts(self) -> ComponentParts {
        let Self {
            drivers,
            functions,
            provider,
            hooks,
            runners,
            presenters,
            credentials,
            sources,
            cache_backends,
        } = self;
        ComponentParts {
            drivers,
            functions,
            provider,
            hooks,
            runners,
            presenters,
            credentials,
            sources,
            cache_backends,
        }
    }
}

impl std::fmt::Debug for Components {
    /// Prints how many components there are of each kind.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Components")
            .field("drivers", &self.drivers.len())
            .field("functions", &self.functions.len())
            .field("provider", &self.provider.is_some())
            .field("hooks", &self.hooks.len())
            .field("runners", &self.runners.len())
            .field("presenters", &self.presenters.len())
            .field("sources", &self.sources.len())
            .field("cache_backends", &self.cache_backends.len())
            .finish_non_exhaustive()
    }
}

/// [`Components`], ready to be served. Only for heph and the SDK. Both destructure it without a `..`,
/// so a new kind does not compile until both handle it.
#[doc(hidden)]
pub struct ComponentParts {
    pub drivers: Vec<Box<dyn ManagedDriver>>,
    pub functions: Vec<PluginFnDef>,
    pub provider: Option<Box<dyn Provider>>,
    pub hooks: Vec<Arc<dyn Hook>>,
    pub runners: Vec<Arc<dyn ExecRunner>>,
    pub presenters: Vec<Arc<dyn CredentialPresenter>>,
    pub credentials: PluginCredentialDecl,
    pub sources: Vec<Arc<dyn CredentialSource>>,
    pub cache_backends: Vec<Arc<dyn CacheBackendFactory>>,
}

impl std::fmt::Debug for ComponentParts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComponentParts").finish_non_exhaustive()
    }
}
