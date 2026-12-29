//! Plugin hosts: the component that turns a manifest plugin's entries into
//! [`PluginParts`]. A host is registered by a builtin plugin (`<plugin>.<local>`)
//! or is the engine's own `core.native`; the engine routes each manifest entry
//! by its host's name alone, and knows no host language (I1).
//!
//! Loading a manifest plugin, once its manifest is parsed:
//! 1. before any download, each host the manifest names is registered, can
//!    produce the kinds of the entries it runs, and accepts their `requires`
//!    ([`Engine::check_manifest_hosts`]);
//! 2. the start-up assets are fetched into a [`PluginAssets`] tree;
//! 3. each host's `instantiate` runs once, in bytewise host-name order,
//!    stopping at the first failure; each must return exactly the kinds of
//!    its own entries (I14, I23);
//! 4. the merged parts go through one `insert_plugin`, in `.hephconfig`
//!    order (I15), and the engine keeps the tree for the plugin's life (I5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context;

use super::config_yaml::Options;
use super::engine::{Engine, PluginInit, PluginParts};
use super::plugin_manifest::{
    Manifest, ManifestBase, Platform, PluginPath, ResolvedSource, Selected,
};

/// A component kind a host can produce: the `entries` keys, in kind order.
pub use super::plugin_manifest::EntryKind as ComponentKind;

/// The engine's own host: `dlopen`s a plugin's library. `core` is a reserved
/// plugin name, so no plugin can register a host under this name.
pub const CORE_NATIVE: &str = super::plugin_manifest::CORE_NATIVE;

/// Runs a manifest plugin's entries. Registered by a builtin plugin through
/// [`PluginParts::hosts`] as `<plugin>.<local>`, or the engine's
/// `core.native`.
pub trait PluginHost: Send + Sync {
    /// Accepts or refuses a manifest's `host.requires` for `plugin`, before
    /// any asset is fetched. The message is the tail of the engine's
    /// `plugin "x" 1.4.0 (manifest <src>) …`: start it with `requires`.
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()>;

    /// The kinds this host can produce; each entry it runs is one of them.
    fn components(&self) -> &[ComponentKind];

    /// What `requires` this host takes, for the list of registered hosts in
    /// an unknown-host message: `requires an ABI version`, `API level 1`.
    fn requires_summary(&self) -> String;

    /// Builds one plugin's parts from the entries it runs on this host. Called
    /// once per plugin on each host the plugin uses; every asset an entry
    /// names is already fetched into `source.tree`.
    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts>;
}

/// A `requires` a host cannot read at all (a wrong JSON type, a malformed
/// value), as opposed to one it reads and does not satisfy. The engine words
/// it as a manifest error, `plugin "x" (manifest <src>): <message>`, with no
/// version: the plugin's version is not what is wrong.
#[derive(Debug)]
pub struct RequiresShapeError(pub String);

impl std::fmt::Display for RequiresShapeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RequiresShapeError {}

/// A host a plugin registers: reachable as `<plugin>.<local>`.
pub struct HostDef {
    pub local: String,
    pub host: Arc<dyn PluginHost>,
}

/// What a host is given to instantiate one plugin.
pub struct HostedSource {
    /// Informational: messages only, never hashed.
    pub version: String,
    /// The plugin's whole tree, shared by every host of the plugin.
    pub tree: Arc<PluginAssets>,
    /// Only the entries this host runs, in kind order.
    pub entries: Vec<HostedEntry>,
    /// The `.hephconfig` entry's `options`.
    pub options: Options,
    /// The manifest as messages name it.
    pub manifest: String,
    /// The plugin's in-process asset reads (`ctx.asset`): its start-up assets
    /// from `tree`, a lazy one fetched once per engine. Holds the engine's
    /// state weakly, so a plugin keeping it past the engine keeps nothing.
    pub assets: Arc<dyn hplugin_host::assets::HostAssets>,
}

/// One entry a host runs: the kind and the plugin path serving it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostedEntry {
    pub kind: ComponentKind,
    pub path: PluginPath,
}

/// What keeps one asset of a plugin's tree usable: a hold on its store entry,
/// so no gc removes it (I5), or, for a `local` asset, its path alone.
#[derive(Debug)]
pub enum TreeHold {
    Stored(hplugin_store::HeldAsset),
    Local(PathBuf),
}

impl TreeHold {
    /// Where a file of the asset is on disk: `relpath` `None` for a file
    /// asset. A stored asset answers from its recorded file list, byte for
    /// byte, never from the filesystem (I13); a `local` one joins the path.
    pub fn path_of(&self, relpath: Option<&str>) -> Option<PathBuf> {
        match self {
            Self::Stored(held) => {
                let relpath = match (held.is_archive(), relpath) {
                    (false, None) => hplugin_store::FILE_TOKEN,
                    (true, Some(rel)) => rel,
                    _ => return None,
                };
                held.file(relpath).map(|f| held.path_of(f))
            }
            Self::Local(path) => Some(match relpath {
                None => path.clone(),
                Some(rel) => path.join(rel),
            }),
        }
    }

    /// The asset's root: the store entry's directory, or the `local` path.
    pub fn root(&self) -> &Path {
        match self {
            Self::Stored(held) => held.dir(),
            Self::Local(path) => path,
        }
    }
}

/// A plugin's tree: each fetched asset's name to its [`TreeHold`], with no
/// merge step (I17). The engine keeps it beside the plugin's `PluginInfo`,
/// so every asset stays held for the plugin's life.
#[derive(Debug, Default)]
pub struct PluginAssets {
    assets: BTreeMap<String, TreeHold>,
}

impl PluginAssets {
    pub fn new(assets: BTreeMap<String, TreeHold>) -> Self {
        Self { assets }
    }

    pub fn get(&self, asset: &str) -> Option<&TreeHold> {
        self.assets.get(asset)
    }

    /// The fetched asset names, sorted.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.assets.keys().map(String::as_str)
    }

    /// Where `path` is on disk, if its asset is fetched and, for a stored
    /// asset, records it.
    pub fn path_of(&self, path: &PluginPath) -> Option<PathBuf> {
        self.get(path.asset())?.path_of(path.relpath())
    }
}

/// The registered hosts by full name: `core.native` first, then each in
/// registration order (the order the unknown-host message lists them in).
#[derive(Clone, Default)]
pub(crate) struct HostRegistry {
    hosts: Vec<(String, Arc<dyn PluginHost>)>,
}

impl HostRegistry {
    /// The registry a new engine starts with: only the engine's own
    /// `core.native`, which no plugin can register (`core` is reserved).
    pub(crate) fn with_core() -> Self {
        Self {
            hosts: vec![(
                CORE_NATIVE.to_owned(),
                Arc::new(native::NativeHost) as Arc<dyn PluginHost>,
            )],
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<dyn PluginHost>> {
        self.hosts.iter().find(|(n, _)| n == name).map(|(_, h)| h)
    }

    pub(crate) fn insert(&mut self, name: String, host: Arc<dyn PluginHost>) -> anyhow::Result<()> {
        if self.get(&name).is_some() {
            anyhow::bail!("host {name:?} is registered twice");
        }
        self.hosts.push((name, host));
        Ok(())
    }

    /// `core.native (requires an ABI version), buildfile.starlark (API level 1)`.
    fn summary(&self) -> String {
        self.hosts
            .iter()
            .map(|(name, host)| format!("{name} ({})", host.requires_summary()))
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Every registered host's full name, in listing order.
    #[cfg(test)]
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.hosts.iter().map(|(n, _)| n.as_str())
    }
}

/// A manifest plugin to load: its parsed manifest, the location `.hephconfig`
/// pins it at (its relative urls' base), and the entry's options.
pub struct PendingPlugin {
    pub manifest: Manifest,
    pub base: ManifestBase,
    pub options: Options,
    /// The entry's D30 opt-in: remote-cache writes stay on while this plugin
    /// provides drivers or runners from a `local` asset.
    pub remote_cache_writes: bool,
}

/// Whether loading `m` with `selected` turns remote-cache writes off (D30):
/// a drivers or runners entry runs code from a `local` asset, which no key
/// covers, and the entry did not opt in.
fn blocks_remote_writes(p: &PendingPlugin, selected: &[Selected<'_>]) -> bool {
    if p.remote_cache_writes {
        return false;
    }
    p.manifest.entries.iter().any(|e| {
        matches!(e.kind, ComponentKind::Drivers | ComponentKind::Runners)
            && selected.iter().any(|s| {
                s.name == e.path.asset() && matches!(s.source, ResolvedSource::Local { .. })
            })
    })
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

/// The kinds `parts` holds, in kind order.
pub(crate) fn returned_kinds(parts: &PluginParts) -> BTreeSet<ComponentKind> {
    [
        (ComponentKind::Providers, parts.provider.is_some()),
        (ComponentKind::Drivers, !parts.drivers.is_empty()),
        (ComponentKind::Functions, !parts.functions.is_empty()),
        (ComponentKind::Hooks, !parts.hooks.is_empty()),
        (ComponentKind::Runners, !parts.runners.is_empty()),
        (ComponentKind::Presenters, !parts.presenters.is_empty()),
        (ComponentKind::Sources, !parts.sources.is_empty()),
        (
            ComponentKind::CacheBackends,
            !parts.cache_backends.is_empty(),
        ),
    ]
    .into_iter()
    .filter_map(|(kind, has)| has.then_some(kind))
    .collect()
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
}

impl Engine {
    /// Step 7's host half, before any asset is fetched: each host the
    /// manifest names is registered, then each entry's kind is one its host
    /// produces, then each host accepts its `requires` (I14).
    pub fn check_manifest_hosts(&self, m: &Manifest) -> anyhow::Result<()> {
        let groups = m.hosts();
        for group in &groups {
            if self.hosts.get(&group.host.name).is_none() {
                let kind = group.entries.first().map_or("", |e| e.kind.key());
                anyhow::bail!(
                    "plugin {:?} (manifest {}): entries.{kind} needs host {:?}, which is not \
                     registered; registered hosts: {}",
                    m.name,
                    m.src,
                    group.host.name,
                    self.hosts.summary()
                );
            }
        }
        for group in &groups {
            let Some(host) = self.hosts.get(&group.host.name) else {
                continue;
            };
            let produces = host.components();
            if let Some(entry) = group.entries.iter().find(|e| !produces.contains(&e.kind)) {
                anyhow::bail!(
                    "plugin {:?} (manifest {}): entries.{} runs on host {:?}, which provides \
                     only: {}",
                    m.name,
                    m.src,
                    entry.kind,
                    group.host.name,
                    produces
                        .iter()
                        .map(|k| k.key())
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
        for group in &groups {
            let Some(host) = self.hosts.get(&group.host.name) else {
                continue;
            };
            if let Err(err) = host.check_requires(&m.name, &group.host.requires) {
                if let Some(shape) = err.downcast_ref::<RequiresShapeError>() {
                    anyhow::bail!("plugin {:?} (manifest {}): {shape}", m.name, m.src);
                }
                anyhow::bail!(
                    "plugin {:?} {} (manifest {}) {err:#}",
                    m.name,
                    m.version,
                    m.src
                );
            }
        }
        Ok(())
    }

    /// Loads every manifest plugin: all checks before any download, then
    /// fetch and instantiate in parallel, then insert in `pending`'s order
    /// (`.hephconfig` order, I15). If one fails in the parallel part, none
    /// is registered, and the error has every one that did.
    pub fn load_manifest_plugins(
        &mut self,
        pending: Vec<PendingPlugin>,
        platform: &Platform,
        fetch: &dyn StartupFetch,
    ) -> anyhow::Result<()> {
        use rayon::prelude::*;

        if pending.is_empty() {
            return Ok(());
        }
        // Before any download: names, hosts, kinds, requires, and that each
        // start-up asset has a variant for this platform.
        let mut seen: HashMap<&str, String> = HashMap::new();
        let mut selected = Vec::with_capacity(pending.len());
        for p in &pending {
            let m = &p.manifest;
            let source = manifest_source(m);
            self.check_plugin_name(&m.name, &source)?;
            if let Some(first) = seen.insert(&m.name, source.clone()) {
                anyhow::bail!(
                    "plugin name {:?} is taken twice: by {first}, and by {source}. Plugin names \
                     are unique across builtins and cdylibs; rename one of them",
                    m.name
                );
            }
            if !m.skipped_entries.is_empty() {
                tracing::debug!(
                    plugin = %m.name,
                    entries = ?m.skipped_entries,
                    "skipped component kinds this heph does not know"
                );
            }
            self.check_manifest_hosts(m)?;
            selected.push(m.select_startup(platform, &p.base)?);
        }
        let blocking: Vec<&str> = pending
            .iter()
            .zip(&selected)
            .filter(|(p, s)| blocks_remote_writes(p, s))
            .map(|(p, _)| p.manifest.name.as_str())
            .collect();
        let blocked_writes = (!blocking.is_empty()).then(|| {
            format!(
                "remote cache writes are off: plugin {} provides drivers or runners from a \
                 local asset, which no cache key covers; set remote_cache_writes: true on its \
                 plugins entry to keep them",
                blocking
                    .iter()
                    .map(|n| format!("{n:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        });

        let hosts = self.hosts.clone();
        let inits: Vec<PluginInit> = pending
            .iter()
            .map(|p| self.plugin_init_payload(&p.manifest.name))
            .collect();
        // Shared by the plugin's `ctx.asset` reader, which a plugin may call
        // during its create, and the plugin's file targets.
        let shared: Vec<Arc<crate::engine::plugin_files::LoadedPlugin>> = pending
            .iter()
            .map(|p| {
                Arc::new(crate::engine::plugin_files::LoadedPlugin {
                    manifest: p.manifest.clone(),
                    base: p.base.clone(),
                    platform: platform.clone(),
                })
            })
            .collect();
        let plugin_files = &self.plugin_files;
        let loaded = pending
            .par_iter()
            .zip(selected.into_par_iter())
            .zip(inits.into_par_iter())
            .zip(shared.par_iter())
            .map(|(((p, selected), init), shared)| -> anyhow::Result<_> {
                let tree = Arc::new(fetch.fetch(&p.manifest, &selected)?);
                let assets = Arc::new(crate::engine::plugin_files::PluginAssetReader::new(
                    p.manifest.name.clone(),
                    Arc::clone(shared),
                    &tree,
                    plugin_files,
                ));
                let parts =
                    instantiate_hosts(&hosts, &init, &p.manifest, &tree, &p.options, assets)?;
                Ok((parts, tree))
            })
            .collect::<Vec<_>>();
        let mut failed = Vec::new();
        let loaded: Vec<_> = (loaded.into_iter())
            .filter_map(|plugin| plugin.map_err(|why| failed.push(why)).ok())
            .collect();
        match failed.len() {
            0 => {}
            1 => return Err(failed.remove(0)),
            _ => return Err(hcore::hmemoizer::MultiError(failed).into()),
        }

        for ((p, (parts, tree)), shared) in pending.into_iter().zip(loaded).zip(shared) {
            let by = super::plugin_claims::Claimant::loaded(&p.manifest.name);
            self.insert_plugin(by, manifest_source(&p.manifest), parts)?;
            self.plugin_trees.insert(p.manifest.name.clone(), tree);
            self.plugin_files.insert(p.manifest.name, shared);
        }
        // Once every plugin is in: a failed load turns nothing off. Said once,
        // and only when a configured write is lost.
        if let Some(why) = blocked_writes
            && self.remote_caches.block_writes(why.clone())
        {
            tracing::warn!("{why}");
        }
        Ok(())
    }

    /// The tree of a manifest plugin, held for the engine's life.
    pub fn plugin_tree(&self, plugin: &str) -> Option<&Arc<PluginAssets>> {
        self.plugin_trees.get(plugin)
    }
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
    assets: Arc<dyn hplugin_host::assets::HostAssets>,
) -> anyhow::Result<PluginParts> {
    let mut merged = PluginParts::default();
    for group in m.hosts() {
        let name = &group.host.name;
        let host = hosts.get(name).with_context(|| {
            format!(
                "plugin {:?} (manifest {}): host {name:?} is not registered",
                m.name, m.src
            )
        })?;
        let source = HostedSource {
            version: m.version.clone(),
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
        let parts = host.instantiate(init, source).map_err(|why| {
            // It names the plugin and its file itself.
            #[cfg(feature = "plugin-protocol")]
            if why.is::<hplugin_abi::agree::Refused>() {
                return why;
            }
            why.context(format!(
                "instantiating plugin {:?} (host {name}, manifest {})",
                m.name, m.src
            ))
        })?;
        if !parts.hosts.is_empty() {
            anyhow::bail!(
                "plugin {:?} (host {name}, manifest {}) returned hosts; a plugin loaded from a \
                 manifest cannot provide hosts",
                m.name,
                m.src
            );
        }
        let returned = returned_kinds(&parts);
        let left_out: BTreeSet<ComponentKind> =
            parts.left_out.iter().map(|(kind, _)| *kind).collect();
        // Beside a component that is left out, a declaration is not alone.
        if returned.is_empty() && left_out.is_empty() && !parts.credential_decl.is_empty() {
            anyhow::bail!(
                "plugin {:?} (host {name}, manifest {}) returned only a credential declaration; \
                 a declaration rides with a component its entries list, and the plugin returned \
                 none",
                m.name,
                m.src
            );
        }
        let listed: BTreeSet<ComponentKind> = group.entries.iter().map(|e| e.kind).collect();
        if let Some(extra) = returned.difference(&listed).next() {
            anyhow::bail!(
                "plugin {:?} (host {name}, manifest {}) returned {extra}, which none of its \
                 entries on {name} lists",
                m.name,
                m.src
            );
        }
        let mut missing = listed.difference(&returned);
        if let Some(missing) = missing.find(|kind| !left_out.contains(kind)) {
            anyhow::bail!(
                "plugin {:?} (manifest {}): entries.{missing} runs on {name}, which returned none",
                m.name,
                m.src
            );
        }
        merge(&mut merged, parts);
    }
    Ok(merged)
}

mod native;
pub use native::NativeProbe;

#[cfg(test)]
pub(crate) mod tests;
