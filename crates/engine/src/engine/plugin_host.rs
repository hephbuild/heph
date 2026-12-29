//! Plugin hosts: the component that turns a manifest plugin's entries into
//! [`PluginParts`]. A host is registered by a plugin (`<plugin>.<local>`), a
//! builtin one or one from a manifest, or is the engine's own `core.native`; the
//! engine routes each manifest entry by its host's name alone, and knows no host
//! language (I1).
//!
//! Loading the manifest plugins, once their manifests are parsed:
//! 1. before any download, all that needs no host is checked: names, and each
//!    start-up asset's variant for this platform;
//! 2. each plugin is loaded as soon as the hosts that its manifest names are in,
//!    whatever the config order ([`loading`]):
//!    1. each host can produce the kinds of the entries it runs, and accepts
//!       their `requires` ([`HostRegistry::agree`]);
//!    2. the start-up assets are fetched into a [`PluginAssets`] tree;
//!    3. each host's `instantiate` runs once, in bytewise host-name order,
//!       stopping at the first failure; each must return exactly the kinds of
//!       its own entries (I14, I23);
//! 3. the merged parts of every plugin are checked, and those of the ones that
//!    pass are inserted, both in `.hephconfig` order (I15). The engine keeps each
//!    tree for the plugin's life (I5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use anyhow::Context;
use hplugin_abi::agree::{OnHost, PluginId, Refused, Switches};
use hplugin_runtime::requires::Unmet;

use super::config_yaml::Options;
use super::engine::{Engine, PluginInit, PluginParts, PreparedPlugin};
use super::plugin_load::NotLoaded;
use super::plugin_manifest::{Manifest, ManifestBase, Platform, Selected};
use chain::{Blocks, Chain, why_writes_are_off};
use loading::{Candidate, Loaded};

pub(crate) use chain::RunsOn;
pub use hplugin_runtime::host::{
    GuestFailed, HostDef, HostedEntry, HostedSource, PluginAssets, PluginHost, RequiresError,
    Revision, TreeHold,
};
pub use hplugin_runtime::parts::ComponentKind;

/// The engine's own host: `dlopen`s a plugin's library. `core` is a reserved
/// plugin name, so no plugin can register a host under this name.
pub const CORE_NATIVE: &str = super::plugin_manifest::CORE_NATIVE;

/// The registered hosts by full name: `core.native` first, then each in
/// registration order (the order the unknown-host message lists them in).
#[derive(Clone, Default)]
pub(crate) struct HostRegistry {
    hosts: Vec<Registered>,
}

#[derive(Clone)]
struct Registered {
    /// Its full name.
    name: String,
    host: Arc<dyn PluginHost>,
    chain: Chain,
    /// Of its plugin, unless that is heph's own.
    version: Option<String>,
}

impl Registered {
    /// `m`'s plugin as messages name it once this is its host. `None` for one
    /// of heph's own, whose guest is named by its manifest.
    fn guest(&self, m: &Manifest) -> Option<PluginId> {
        let on = OnHost {
            host: self.name.clone(),
            plugin: provider_of(&self.name).to_owned(),
            version: Some(self.version.clone()?),
            // Only the wording of a feature that is off depends on it.
            answers: false,
        };
        Some(PluginId {
            host: Some(on),
            ..m.id()
        })
    }
}

impl HostRegistry {
    /// The registry a new engine starts with: only the engine's own
    /// `core.native`, which no plugin can register (`core` is reserved).
    pub(crate) fn with_core() -> Self {
        Self {
            hosts: vec![Registered {
                name: CORE_NATIVE.to_owned(),
                host: Arc::new(native::NativeHost::default()),
                // It never matters for results, and is heph itself.
                chain: Chain::default(),
                version: None,
            }],
        }
    }

    /// `core.native` holds back of this heph what `switches` says.
    pub(crate) fn set_core(&mut self, switches: Switches) {
        for it in &mut self.hosts {
            if it.name == CORE_NATIVE {
                it.host = Arc::new(native::NativeHost::new(switches.clone()));
            }
        }
    }

    fn entry(&self, name: &str) -> Option<&Registered> {
        self.hosts.iter().find(|it| it.name == name)
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<dyn PluginHost>> {
        self.entry(name).map(|it| &it.host)
    }

    /// Adds a host of a plugin that runs `on` these itself.
    pub(crate) fn insert(&mut self, host: NamedHost, on: &RunsOn) -> anyhow::Result<()> {
        let NamedHost {
            name,
            host,
            revision,
        } = host;
        if self.get(&name).is_some() {
            anyhow::bail!("host {name:?} is registered twice");
        }
        let chain = Chain::of_host(&name, revision, on);
        self.hosts.push(Registered {
            name,
            host,
            chain,
            version: on.version.clone(),
        });
        Ok(())
    }

    /// `core.native (protocol 1), buildfile.starlark (API level 1)`.
    fn summary(&self) -> String {
        self.hosts
            .iter()
            .map(|it| format!("{} ({})", it.name, it.host.requires_summary()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn extend(&mut self, hosts: NamedHosts, on: &RunsOn) -> anyhow::Result<()> {
        for host in hosts {
            self.insert(host, on)?;
        }
        Ok(())
    }

    /// Every registered host's full name, in listing order.
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.hosts.iter().map(|it| it.name.as_str())
    }

    /// Whether each host that `m` runs on, all of them registered, agrees to
    /// it: each entry's kind is one its host produces, then each host accepts
    /// its `requires` (I14). A runner is refused on one that has a part in
    /// results.
    fn agree(&self, m: &Manifest) -> anyhow::Result<()> {
        let groups = m.hosts();
        for group in &groups {
            let Some(on) = self.entry(&group.host.name) else {
                continue;
            };
            let guest = on.guest(m);
            let produces = on.host.components();
            if let Some(entry) = group.entries.iter().find(|e| !produces.contains(&e.kind)) {
                let why = format!(
                    "entries.{} runs on host {:?}, which provides only: {}",
                    entry.kind,
                    group.host.name,
                    produces
                        .iter()
                        .map(|k| k.key())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
                match guest {
                    Some(guest) => anyhow::bail!(guest.unfit(&why)),
                    None => anyhow::bail!("{}: {why}", manifest_source(m)),
                }
            }
            if let Some(refused) = on.chain.refuses(group) {
                match guest.and_then(|guest| guest.as_guest()) {
                    Some(guest) => anyhow::bail!("{guest}: {refused}"),
                    None => anyhow::bail!("{}: {refused}", manifest_source(m)),
                }
            }
        }
        for group in &groups {
            let Some(on) = self.entry(&group.host.name) else {
                continue;
            };
            if let Err(err) = (on.host).check_requires(&m.name, &group.host.requires) {
                if let Some((guest, why)) = on.guest(m).zip(err.downcast_ref()) {
                    match why {
                        RequiresError::Unmet(why) => anyhow::bail!(guest.unfit(why)),
                        // As the host has it: it is about the manifest's text.
                        RequiresError::Misshapen(shape) => {
                            let guest = guest.as_guest().unwrap_or_default();
                            anyhow::bail!("{guest}: {shape}")
                        }
                    }
                }
                if let Some(RequiresError::Misshapen(shape)) = err.downcast_ref() {
                    anyhow::bail!("{}: {shape}", manifest_source(m));
                }
                // Of the host's plugin, which gave no answer.
                if err.is::<Refused>() {
                    return Err(err);
                }
                if let Some(Unmet(no)) = err.downcast_ref() {
                    // The words that the library itself would be refused with.
                    return Err(m.id().no_connection(no).into());
                }
                anyhow::bail!("{} {err:#}", manifest_source(m));
            }
        }
        Ok(())
    }
}

/// A host of a plugin, as it is registered.
#[derive(Clone)]
pub(crate) struct NamedHost {
    /// Its full name.
    pub(crate) name: String,
    pub(crate) host: Arc<dyn PluginHost>,
    /// Asked for once, and not under a lock: a plugin may answer it.
    pub(crate) revision: Revision,
}

/// All hosts of one plugin.
pub(crate) type NamedHosts = Vec<NamedHost>;

/// The plugin that `host` is of, by its full name: `<plugin>.<local>`.
pub fn provider_of(host: &str) -> &str {
    host.split('.').next().unwrap_or_default()
}

/// The `hosts` of `plugin` by full name, `<plugin>.<local>`. A manifest writes
/// that name, so a host always has a local one, and may share its plugin's.
pub(crate) fn named_hosts(plugin: &str, hosts: &[HostDef]) -> anyhow::Result<NamedHosts> {
    let mut named = NamedHosts::with_capacity(hosts.len());
    for HostDef { local, host } in hosts {
        if !hplugin::function::is_valid_name_segment(local) {
            anyhow::bail!(
                "plugin {plugin:?} has a host with local name {local:?}; the local name of a \
                 host must match `{}`",
                hplugin::function::NAME_RULE
            );
        }
        let name = format!("{plugin}.{local}");
        if named.iter().any(|it| it.name == name) {
            anyhow::bail!(
                "plugin {plugin:?} registers host {name:?} twice; give each host of one plugin \
                 its own local name"
            );
        }
        named.push(NamedHost {
            name,
            revision: host.revision(),
            host: Arc::clone(host),
        });
    }
    Ok(named)
}

/// A manifest plugin to load: its parsed manifest, the location `.hephconfig`
/// pins it at (its relative urls' base), and the entry's options.
pub struct PendingPlugin {
    pub manifest: Manifest,
    pub base: ManifestBase,
    pub options: Options,
    /// The entry's D30 opt-in: remote-cache writes stay on while this plugin has
    /// a `local` asset, and provides drivers, runners or the host of some.
    pub remote_cache_writes: bool,
}

/// Fetches a plugin's start-up assets once every check has passed: the one
/// place a load downloads anything. Runs inside the parallel block, with no
/// tokio runtime.
pub trait StartupFetch: Sync {
    fn fetch(&self, manifest: &Manifest, selected: &[Selected<'_>])
    -> anyhow::Result<PluginAssets>;
}

/// How a manifest plugin is named as a source: in `PluginInfo.source` and the
/// duplicate-name message.
pub fn manifest_source(manifest: &Manifest) -> String {
    format!(
        "plugin {:?} {} (manifest {})",
        manifest.name, manifest.version, manifest.src
    )
}

/// Concatenates `from` into `into`: kinds are disjoint across a plugin's
/// hosts, so at most one host returns the provider. Credential declarations
/// concatenate too; the registry refuses a name declared twice.
fn merge(into: &mut PluginParts, from: PluginParts) {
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
    } = from;
    if provider.is_some() {
        into.provider = provider;
    }
    into.drivers.extend(drivers);
    into.functions.extend(functions);
    into.hooks.extend(hooks);
    into.runners.extend(runners);
    into.presenters.extend(presenters);
    into.credential_decl
        .ci_detectors
        .extend(credential_decl.ci_detectors);
    into.credential_decl
        .id_token_providers
        .extend(credential_decl.id_token_providers);
    into.sources.extend(sources);
    into.cache_backends.extend(cache_backends);
    into.hosts.extend(hosts);
    into.holds.extend(holds);
    into.left_out.extend(left_out);
    into.connections.extend(connections);
}

impl Engine {
    /// Loads every manifest plugin, each once the hosts that it runs on are in,
    /// whatever the order, and in parallel: checked before its download, then
    /// fetched and instantiated. Then inserts them in `plugins`' order
    /// (`.hephconfig` order, I15). One that fails stops no other but those that
    /// run on it, and the error has every one that did: an engine whose load
    /// fails is of no use. A refused one is left out if this engine does that
    /// (`Engine::leave_out_refused_plugins`).
    pub fn load_manifest_plugins(
        &mut self,
        plugins: Vec<PendingPlugin>,
        platform: &Platform,
        fetch: &dyn StartupFetch,
    ) -> anyhow::Result<()> {
        let plugins: Vec<_> = plugins.into_iter().enumerate().collect();
        self.load_pending(&plugins, platform, fetch, NotLoaded::default())
    }

    /// [`Self::load_manifest_plugins`], each with its place in the config, and
    /// beside those that are `not_loaded` already.
    pub(crate) fn load_pending(
        &mut self,
        plugins: &[(usize, PendingPlugin)],
        platform: &Platform,
        fetch: &dyn StartupFetch,
        mut not_loaded: NotLoaded,
    ) -> anyhow::Result<()> {
        // Before any download, all that can be checked without a host.
        let mut seen: HashMap<&str, String> = HashMap::new();
        let mut candidates = Vec::with_capacity(plugins.len());
        for (at, plugin) in plugins {
            match self.check_pending(plugin, platform, &mut seen) {
                Ok(selected) => candidates.push(Candidate {
                    at: *at,
                    plugin,
                    selected,
                    init: self.plugin_init_payload(&plugin.manifest.name),
                }),
                Err(why) => not_loaded.plugin(*at, plugin, why),
            }
        }

        let files = &self.plugin_files;
        let loaded = loading::load_all(&candidates, self.hosts.clone(), &|c, hosts| {
            load_candidate(c, hosts, platform, fetch, files)
        });
        let blocking = self.insert_loaded(&candidates, loaded, &mut not_loaded);
        self.end_load(not_loaded)?;

        // Once every plugin is in: a failed load turns nothing off. Said once,
        // and only when a configured write is lost.
        if let Some(why) = why_writes_are_off(&blocking)
            && self.remote_caches.turn_uploads_off(why.clone())
        {
            tracing::warn!("{why}");
        }
        Ok(())
    }

    /// Inserts those of `candidates` that are `loaded`, in order, and returns
    /// for each by its name why it turns remote-cache writes off. All are
    /// checked first: one that is refused takes along those that run on its
    /// hosts, which may be listed before it. What is not inserted is
    /// `not_loaded`.
    fn insert_loaded<'c>(
        &mut self,
        candidates: &'c [Candidate<'_>],
        mut loaded: BTreeMap<usize, anyhow::Result<Loaded>>,
        not_loaded: &mut NotLoaded,
    ) -> Vec<(&'c str, Vec<Blocks>)> {
        struct Ready {
            plugin: PreparedPlugin,
            tree: Arc<PluginAssets>,
            files: Arc<super::plugin_files::LoadedPlugin>,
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
                let by = super::plugin_claims::Claimant::loaded(c.name());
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

        // Again after each, since a plugin that goes may have a host itself.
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

    /// Everything about `p` that needs no host: its name, which none of `seen`
    /// has; that it does not run on itself; then that each start-up asset, which
    /// are returned, has a variant for this platform.
    fn check_pending<'p>(
        &self,
        p: &'p PendingPlugin,
        platform: &Platform,
        seen: &mut HashMap<&'p str, String>,
    ) -> anyhow::Result<Vec<Selected<'p>>> {
        let m = &p.manifest;
        let source = manifest_source(m);
        self.check_plugin_name(&m.name, &source)?;
        if let Some(first) = seen.get(m.name.as_str()) {
            anyhow::bail!(
                "plugin name {:?} is taken twice: by {first}, and by {source}. Plugin names \
                 are unique across builtins and cdylibs; rename one of them",
                m.name
            );
        }
        seen.insert(&m.name, source);
        missing_host::check_no_own_host(m)?;
        if !m.skipped_entries.is_empty() {
            tracing::debug!(
                plugin = %m.name,
                entries = ?m.skipped_entries,
                "skipped component kinds this heph does not know"
            );
        }
        Ok(m.select_startup(platform, &p.base)?)
    }

    /// The tree of a manifest plugin, held for the engine's life.
    pub fn plugin_tree(&self, plugin: &str) -> Option<&Arc<PluginAssets>> {
        self.plugin_trees.get(plugin)
    }
}

/// Loads the plugin of `c`, whose hosts are all in `hosts`: fetched once they
/// agree to it, then instantiated.
fn load_candidate(
    c: &Candidate<'_>,
    hosts: &HostRegistry,
    platform: &Platform,
    fetch: &dyn StartupFetch,
    plugin_files: &Arc<super::plugin_files::PluginFiles>,
) -> anyhow::Result<Loaded> {
    let m = &c.plugin.manifest;
    hosts.agree(m)?;
    let tree = Arc::new(fetch.fetch(m, &c.selected)?);
    // Shared by the plugin's `ctx.asset` reader, which a plugin may call during
    // its create, and the plugin's file targets.
    let files = Arc::new(super::plugin_files::LoadedPlugin {
        manifest: m.clone(),
        base: c.plugin.base.clone(),
        platform: platform.clone(),
    });
    let assets = Arc::new(super::plugin_files::PluginAssetReader::new(
        m.name.clone(),
        Arc::clone(&files),
        &tree,
        plugin_files,
    ));
    let parts = instantiate_hosts(hosts, &c.init, m, &tree, &c.plugin.options, assets)?;
    let mut on = RunsOn::new(c.plugin, platform);
    for group in m.hosts() {
        if let Some(host) = hosts.entry(&group.host.name) {
            on.add(&group, &host.chain);
        }
    }
    Ok(Loaded {
        hosts: named_hosts(&m.name, &parts.hosts)?,
        parts,
        on,
        tree,
        files,
    })
}

/// Runs each host of `m` once, in bytewise name order, stopping at the first
/// failure; each must return exactly the kinds of its own entries (I14,
/// I23). On failure, the parts already returned are dropped here.
fn instantiate_hosts(
    hosts: &HostRegistry,
    init: &PluginInit,
    m: &Manifest,
    tree: &Arc<PluginAssets>,
    options: &Options,
    assets: Arc<dyn hplugin_runtime::assets::HostAssets>,
) -> anyhow::Result<PluginParts> {
    let mut merged = PluginParts::default();
    for group in m.hosts() {
        let name = &group.host.name;
        let on = hosts
            .entry(name)
            .with_context(|| format!("{}: host {name:?} is not registered", manifest_source(m)))?;
        let source = HostedSource {
            version: m.version.clone(),
            requires: group.host.requires.clone(),
            tree: Arc::clone(tree),
            entries: group
                .entries
                .iter()
                .map(|e| HostedEntry {
                    kind: e.kind,
                    path: e.path.clone(),
                })
                .collect(),
            options: options.clone(),
            manifest: m.src.clone(),
            assets: Arc::clone(&assets),
        };
        let parts = on.host.instantiate(init, source).map_err(|why| {
            // It names the plugin and its file itself.
            if why.is::<Refused>() || why.is::<GuestFailed>() {
                return why;
            }
            why.context(format!(
                "instantiating plugin {:?} (host {name}, manifest {})",
                m.name, m.src
            ))
        })?;
        let returned = parts.kinds();
        let left_out: BTreeSet<ComponentKind> =
            parts.left_out.iter().map(|(kind, _)| *kind).collect();
        let guest = on.guest(m);
        let unlisted = |what: &str| match &guest {
            Some(guest) => anyhow::anyhow!(guest.failed(&format!("it returned {what}"))),
            None => anyhow::anyhow!(
                "plugin {:?} (host {name}, manifest {}) returned {what}",
                m.name,
                m.src
            ),
        };
        // Beside a component that is left out, a declaration is not alone.
        if returned.is_empty() && left_out.is_empty() && !parts.credential_decl.is_empty() {
            return Err(unlisted(
                "only a credential declaration; a declaration rides with a component its entries \
                 list, and the plugin returned none",
            ));
        }
        let listed: BTreeSet<ComponentKind> = group.entries.iter().map(|e| e.kind).collect();
        // Only kinds that both sides have on: one that is off is in neither set,
        // or in `left_out`, and one that this heph does not know is not `listed`.
        let named = |kinds: &mut dyn Iterator<Item = &ComponentKind>| {
            let kinds: Vec<&str> = kinds.map(|kind| kind.key()).collect();
            (!kinds.is_empty()).then(|| kinds.join(", "))
        };
        if let Some(extra) = named(&mut returned.difference(&listed)) {
            return Err(unlisted(&format!(
                "{extra}, which none of its entries on {name} lists"
            )));
        }
        let missing = listed.difference(&returned);
        if let Some(missing) = named(&mut missing.filter(|kind| !left_out.contains(kind))) {
            let why = format!("entries.{missing} runs on {name}, which returned none");
            match guest {
                Some(guest) => anyhow::bail!(guest.failed(&why)),
                None => anyhow::bail!("{}: {why}", manifest_source(m)),
            }
        }
        merge(&mut merged, parts);
    }
    Ok(merged)
}

mod chain;
mod loading;
mod missing_host;
mod native;
pub use missing_host::MissingHost;
pub use native::NativeProbe;
#[cfg(any(test, feature = "test-support"))]
pub use native::linked_parts;
pub(crate) use native::{LibraryRequires, library_requires, protocol_switches};

#[cfg(test)]
pub(crate) mod tests;
