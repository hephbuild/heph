//! What a plugin runs on: its host, the host that this one runs on, and so on.
//! Remote cache writes depend on which of these are local code.

use std::collections::{BTreeMap, BTreeSet};

use super::{ComponentKind, PendingPlugin, Platform, provider_of};
use crate::engine::plugin_manifest::{HostEntries, VariantSource};

/// A host and all below it, as its guests see them, the outermost first.
#[derive(Debug, Clone, Default)]
pub(crate) struct Chain {
    /// The full names of those whose plugin has a local asset and does not keep
    /// remote cache writes on.
    local: Vec<String>,
}

/// What the components of one plugin run on. Those of a builtin plugin run on
/// nothing.
#[derive(Debug, Default)]
pub(crate) struct RunsOn {
    /// The plugin's own version. A builtin one has none.
    pub(super) version: Option<String>,
    /// What the hosts that it brings run on.
    hosts: Chain,
    /// Whether the plugin has a local asset, which any of its components can read,
    /// and does not keep remote cache writes on.
    has_local: bool,
    /// Why it turns remote cache writes off, if it does.
    pub(super) blocks: Vec<Blocks>,
}

/// Why a plugin with drivers or runners turns remote cache writes off.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Blocks {
    /// Their plugin has a local asset.
    Own,
    /// The plugin of this host, which they run on, has a local asset.
    Host(String),
}

impl Chain {
    /// The chain of the host `name`, whose plugin runs on `on`.
    pub(super) fn of_host(name: &str, on: &RunsOn) -> Self {
        let mut chain = on.hosts.clone();
        if on.has_local {
            chain.local.push(name.to_owned());
        }
        chain
    }
}

impl RunsOn {
    /// What `p` runs on, on `platform`, before any of its entries is added.
    pub(super) fn new(p: &PendingPlugin, platform: &Platform) -> Self {
        let m = &p.manifest;
        // Any asset counts, because nothing says which of them its code reads.
        let mut selected = m.assets.values().filter_map(|asset| asset.select(platform));
        let has_local = selected.any(|v| matches!(v.source, VariantSource::Local { .. }));
        Self {
            version: Some(m.version.clone()),
            has_local: has_local && !p.remote_cache_writes,
            ..Self::default()
        }
    }

    /// Adds the entries of `group`, which run on the host that `chain` is of.
    pub(super) fn add(&mut self, group: &HostEntries<'_>, chain: &Chain) {
        let mut runs = false;
        for entry in &group.entries {
            runs |= matches!(entry.kind, ComponentKind::Drivers | ComponentKind::Runners);
            if entry.kind == ComponentKind::Hosts {
                self.hosts = chain.clone();
            }
        }
        if runs {
            if self.has_local {
                self.blocks.push(Blocks::Own);
            }
            let hosts = chain.local.iter().cloned().map(Blocks::Host);
            self.blocks.extend(hosts);
        }
    }
}

/// Why remote cache writes are off with these plugins, which are given in config
/// order, each with its name and its reasons. `None` if writes are on.
pub(super) fn why_writes_are_off(plugins: &[(&str, Vec<Blocks>)]) -> Option<String> {
    let mut own = Vec::new();
    let mut hosts: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for (plugin, blocks) in plugins {
        for block in blocks {
            match block {
                Blocks::Own => own.push(format!("{plugin:?}")),
                Blocks::Host(host) => {
                    hosts.entry(host).or_default().insert(plugin);
                }
            }
        }
    }
    let mut why = Vec::new();
    if !own.is_empty() {
        own.dedup();
        why.push(format!(
            "plugin {} provides drivers or runners and has a local asset, which no cache key \
             covers; set remote_cache_writes: true on its plugins entry to keep them",
            own.join(", ")
        ));
    }
    for (host, guests) in &hosts {
        let guests: Vec<_> = guests.iter().map(|guest| format!("{guest:?}")).collect();
        let provider = provider_of(host);
        why.push(format!(
            "plugin {} runs on {host:?}, and plugin {provider:?} has a local asset, which no \
             cache key covers; set remote_cache_writes: true on the entry of {provider:?} to keep \
             them",
            guests.join(", ")
        ));
    }
    if why.is_empty() {
        return None;
    }
    let after = match hosts.is_empty() {
        true => "",
        false => {
            ". What is made with a local host stays in the local cache, also after a change back to \
             the released one"
        }
    };
    Some(format!(
        "remote cache writes are off: {}{after}",
        why.join(". Also, ")
    ))
}
