//! How a plugin that a host has instantiated, or that is built in, joins the
//! engine: it is checked in full first ([`Engine::prepare_plugin`]), then
//! inserted ([`Engine::insert_prepared`]), all of it or nothing.

use std::collections::BTreeMap;
use std::sync::Arc;

use anyhow::Context;
use hexecrunner::registry::{ExecRunner, RunnerRegistry};
use hplugin::credential::source::CredentialSource;
use hplugin::function::PluginFnDef;

use super::chain::Blocks;
use super::loading::{Candidate, Loaded};
use super::{ComponentKind, NamedHosts, PluginAssets, RunsOn, manifest_source, provider_of};
use crate::engine::cache_backend_registry::{CacheBackendRegistry, RegisteredBackend};
use crate::engine::credential_presenter::{PreparedPresenters, PresenterRegistry};
use crate::engine::driver::Driver as SDKDriver;
use crate::engine::engine::{
    CacheBackendInfo, Driver, Engine, HttpsHostInfo, PluginDriver, PluginInfo, PluginParts,
    Provider, resolve_component_name,
};
use crate::engine::hook::Hook as SDKHook;
use crate::engine::plugin_claims::Claimant;
use crate::engine::plugin_files::LoadedPlugin;
use crate::engine::plugin_listing::ProvidedHost;
use crate::engine::plugin_load::NotLoaded;
use crate::engine::{driver, provider};

/// The names that all plugins share, with those of the plugins that are checked
/// and not inserted yet ([`Engine::prepare_plugin`]).
pub(crate) struct SharedNames {
    presenters: Arc<PresenterRegistry>,
    cache_backends: CacheBackendRegistry,
    runners: RunnerRegistry,
}

/// A plugin that is checked and not inserted: dropping it leaves nothing behind.
pub(crate) struct PreparedPlugin {
    info: PluginInfo,
    provider: Option<Arc<Provider>>,
    drivers: Vec<Driver>,
    functions: Vec<PluginFnDef>,
    hooks: Vec<Arc<dyn SDKHook>>,
    runners: Vec<Arc<dyn ExecRunner>>,
    presenters: PreparedPresenters,
    credential_sources: Vec<(String, Arc<dyn CredentialSource>)>,
    cache_backends: Vec<Arc<RegisteredBackend>>,
    left_out: Vec<(ComponentKind, String)>,
    hosts: NamedHosts,
    /// Set by whoever loaded it: a builtin plugin runs on no host.
    on: RunsOn,
    /// Last, so that it is dropped after everything that it keeps usable.
    holds: Vec<Arc<dyn std::any::Any + Send + Sync>>,
}

impl PreparedPlugin {
    /// Whether it brings the host `full`.
    fn has_host(&self, full: &str) -> bool {
        self.hosts.iter().any(|host| host.name == full)
    }
}

impl Engine {
    /// The names that plugins share, as they are now.
    pub(crate) fn shared_names(&self) -> SharedNames {
        SharedNames {
            presenters: Arc::clone(&self.presenters),
            cache_backends: self.remote_caches.cache_backends.clone(),
            runners: self.exec_runners.as_ref().clone(),
        }
    }

    /// Resolves and checks everything of a plugin whose name is checked, and
    /// registers nothing. `hosts` are those of `parts`, by their names. What the
    /// plugin claims goes into `shared`, so a plugin that is checked later
    /// clashes with it as if it were inserted.
    pub(crate) fn prepare_plugin(
        &self,
        by: Claimant<'_>,
        source: String,
        parts: PluginParts,
        hosts: NamedHosts,
        shared: &mut SharedNames,
    ) -> anyhow::Result<PreparedPlugin> {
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
            hosts: _,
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
        let cache_backends = shared
            .cache_backends
            .prepare(by, cache_backends, |local| {
                resolve_component_name(name, local, "cache backend")
            })
            .with_context(|| format!("registering the cache backends of {source}"))?;
        let presenters = shared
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

        let mut resolved: Vec<Driver> = Vec::with_capacity(drivers.len());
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
            // Every driver registers here, a cdylib's included. An option
            // named like a target's metadata could never be set.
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
            resolved.push(Driver {
                name: full,
                driver,
                managed,
            });
        }

        // Plugin names are unique and a component name always starts with its
        // plugin's. So these checks fail only when a test registered a bare
        // component of the same name.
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
            hosts: (hosts.iter()).map(ProvidedHost::new).collect(),
            connections,
        };
        info.drivers.sort();
        info.functions.sort();
        info.runners.sort();
        info.cache_backends.sort_by(|a, b| a.name.cmp(&b.name));
        info.presenters.sort();
        info.sources.sort();
        info.hosts.sort_by(|a, b| a.name.cmp(&b.name));

        self.functions
            .check(name, &functions, presenters.id_token_providers())
            .with_context(|| format!("registering the functions of {source}"))?;
        // Last, because these additions to `shared` can still be refused.
        if !runners.is_empty() {
            let mut names = shared.runners.clone();
            for runner in &runners {
                names
                    .register(Arc::clone(runner))
                    .with_context(|| format!("registering an exec runner of plugin {name:?}"))?;
            }
            shared.runners = names;
        }
        if !presenters.declares_nothing() {
            Arc::make_mut(&mut shared.presenters).insert(presenters.clone())?;
        }
        shared.cache_backends.insert(cache_backends.clone());

        Ok(PreparedPlugin {
            info,
            provider,
            drivers: resolved,
            functions,
            hooks,
            runners,
            presenters,
            credential_sources,
            cache_backends,
            left_out,
            hosts,
            on: Default::default(),
            holds,
        })
    }

    /// Registers a plugin that [`Self::prepare_plugin`] has passed. Each plugin
    /// that was checked before it is inserted, or is not needed by it.
    pub(crate) fn insert_prepared(&mut self, plugin: PreparedPlugin) -> anyhow::Result<()> {
        let PreparedPlugin {
            info,
            provider,
            drivers,
            functions,
            hooks,
            runners,
            presenters,
            credential_sources,
            cache_backends,
            left_out,
            hosts,
            on,
            holds,
        } = plugin;
        let (name, source) = (info.name.as_str(), info.source.as_str());

        // A plugin is inserted entirely or not at all, so both registries are
        // checked before the first part is inserted. `get_mut` fails only once
        // a registry has been handed out. Sealing hands out the function
        // registry.
        let mut off = left_out.iter().map(|(kind, _)| *kind);
        let no_runners = off.any(|kind| kind == ComponentKind::Runners);
        let for_runners = no_runners || !runners.is_empty();
        if for_runners && Arc::get_mut(&mut self.exec_runners).is_none() {
            anyhow::bail!("{source} registered after the engine handed out its exec runners");
        }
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
        for driver in drivers {
            let driver = Arc::new(driver);
            self.drivers.push(Arc::clone(&driver));
            self.drivers_by_name.insert(driver.name.clone(), driver);
        }
        self.hooks.extend(hooks);
        self.end.hold(holds);
        for host in hosts {
            self.hosts.insert(host, &on)?;
        }
        Arc::make_mut(&mut self.presenters).insert(presenters)?;
        self.remote_caches.kinds = self.presenters.kinds().to_vec();
        self.remote_caches.cache_backends.insert(cache_backends);
        self.credential_sources.extend(credential_sources);
        for (kind, why) in left_out {
            self.leave_out(name, kind, &why)?;
        }
        self.plugins.insert(name.to_string(), info);
        Ok(())
    }

    /// Records why `plugin` is loaded without its components of `kind`, in the
    /// place where such a component is looked up.
    fn leave_out(&mut self, plugin: &str, kind: ComponentKind, why: &str) -> anyhow::Result<()> {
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
            ComponentKind::Hosts => {
                self.hosts_left_out.insert(plugin.to_owned(), why);
            }
        }
        Ok(())
    }

    /// Inserts those of `candidates` that are `loaded`, in order, and returns
    /// for each, by its name, why it turns remote-cache writes off. All are
    /// checked first: when one is refused, those that run on its hosts are
    /// refused too, and they may be listed before it. What is not inserted goes
    /// into `not_loaded`.
    pub(super) fn insert_loaded<'c>(
        &mut self,
        candidates: &'c [Candidate<'_>],
        mut loaded: BTreeMap<usize, anyhow::Result<Loaded>>,
        not_loaded: &mut NotLoaded,
    ) -> Vec<(&'c str, Vec<Blocks>)> {
        struct Ready {
            plugin: PreparedPlugin,
            tree: Arc<PluginAssets>,
            files: Arc<LoadedPlugin>,
        }

        let mut shared = self.shared_names();
        let mut ready: Vec<Option<Ready>> = Vec::with_capacity(candidates.len());
        let mut hostless = Vec::new();
        for (at, c) in candidates.iter().enumerate() {
            let Some(loaded) = loaded.remove(&at) else {
                hostless.push(c);
                ready.push(None);
                continue;
            };
            let prepared = loaded.and_then(|loaded| {
                let Loaded {
                    parts,
                    hosts,
                    on,
                    tree,
                    files,
                } = loaded;
                let by = Claimant::loaded(c.name());
                let source = manifest_source(&c.plugin.manifest);
                let mut plugin = self.prepare_plugin(by, source, parts, hosts, &mut shared)?;
                plugin.on = on;
                Ok(Ready {
                    plugin,
                    tree,
                    files,
                })
            });
            ready.push(
                prepared
                    .map_err(|why| not_loaded.plugin(c.at, c.plugin, why))
                    .ok(),
            );
        }

        // Repeats after each removal, because a removed plugin may bring a host
        // itself.
        while let Some((at, c, host)) = candidates.iter().enumerate().find_map(|(at, c)| {
            ready.get(at)?.as_ref()?;
            let has = |host: &str| {
                self.hosts.get(host).is_some()
                    || ready.iter().flatten().any(|r| r.plugin.has_host(host))
            };
            Some((at, c, c.runs_on().find(|host| !has(host))?))
        }) {
            let refused = (c.plugin.manifest.id()).host_refused(host, provider_of(host));
            not_loaded.plugin(c.at, c.plugin, refused.into());
            drop(ready.get_mut(at).and_then(Option::take));
        }

        let mut blocking = Vec::new();
        for (c, ready) in candidates.iter().zip(ready) {
            let Some(Ready {
                mut plugin,
                tree,
                files,
            }) = ready
            else {
                continue;
            };
            let blocks = std::mem::take(&mut plugin.on.blocks);
            if let Err(why) = self.insert_prepared(plugin) {
                not_loaded.plugin(c.at, c.plugin, why);
                continue;
            }
            self.plugin_trees.insert(c.name().to_owned(), tree);
            self.plugin_files.insert(c.name().to_owned(), files);
            blocking.push((c.name(), blocks));
        }

        self.explain_hostless(hostless, not_loaded);
        blocking
    }
}
