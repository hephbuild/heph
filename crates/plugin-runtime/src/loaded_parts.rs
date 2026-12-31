//! Converts a loaded plugin ([`Loaded`]) into the form that the engine takes ([`PluginParts`]).

use crate::host::{HostDef, HostedEntry, PluginHost};
use crate::kinds::why_off_on;
use crate::load::Loaded;
use crate::parts::{ComponentKind, PluginDriver, PluginParts};
use anyhow::ensure;
use hplugin::provider::Provider;
use plugin_abi::agree::{OffReason, OnHost};
use plugin_abi::feature::Fallback;
use std::collections::BTreeSet;
use std::sync::Arc;

impl PluginParts {
    /// The parts of `plugin`, in the order in which the plugin gives them. `host` is the full name of the
    /// host that runs it, and `on` is that host if the plugin is a guest.
    ///
    /// A kind that the manifest's `entries` list but that is off on this connection is left out. heph
    /// warns about it unless the plugin does. A plugin whose provider is off is not loaded at all: users
    /// don't name a provider, so nobody would notice that it is missing.
    pub fn of_loaded(
        plugin: &str,
        host: &str,
        on: Option<&OnHost>,
        entries: &[HostedEntry],
        loaded: Loaded,
    ) -> anyhow::Result<Self> {
        // Every field is named, so that a new kind cannot be forgotten here.
        let Loaded {
            provider,
            drivers,
            functions,
            hooks,
            runners,
            presenters,
            mut credentials,
            sources,
            cache_backends,
            hosts,
            off,
            connection,
            hold,
        } = loaded;
        let mut left_out = Vec::new();
        for kind in entries.iter().map(|entry| entry.kind) {
            let mut off = off.iter();
            let Some(&(off, reason)) = off.find(|(off, _)| *off == kind.feature()) else {
                continue;
            };
            let why = why_off_on(on, off, reason);
            ensure!(
                off.fallback != Fallback::Refuse,
                "its manifest lists {kind}: {why}"
            );
            // Each problem is reported once. If one of heph's variables turns the kind off, the plugin
            // itself logs each component that it leaves out, as it does for a heph that lacks the kind.
            let told = matches!(reason, OffReason::Switch(_));
            if !told {
                tracing::warn!(plugin, %kind, "the plugin is loaded without them: {why}");
            }
            if kind == ComponentKind::Functions {
                // The plugin's functions create the ID tokens, so without them it provides none.
                credentials.id_token_providers.clear();
            }
            left_out.push((kind, why));
        }
        let hosts = hosts.into_iter().map(|host| HostDef {
            local: host.name().to_owned(),
            host: Arc::new(host) as Arc<dyn PluginHost>,
        });
        Ok(Self {
            provider: provider.map(|p| Box::new(p) as Box<dyn Provider>),
            drivers: drivers
                .into_iter()
                .map(|(_local, driver)| PluginDriver::Managed(driver))
                .collect(),
            functions,
            hooks: hooks.into_iter().map(|(_local, hook)| hook).collect(),
            runners,
            presenters,
            credential_decl: credentials,
            sources,
            cache_backends,
            hosts: hosts.collect(),
            // Dropping it earlier would kill the processes that the plugin has started.
            holds: vec![Arc::new(hold)],
            left_out,
            connections: connection
                .map(|connection| (host.to_owned(), connection))
                .into_iter()
                .collect(),
        })
    }

    /// The kinds of which it has a component, in kind order.
    pub fn kinds(&self) -> BTreeSet<ComponentKind> {
        let has = |kind: &ComponentKind| match kind {
            ComponentKind::Providers => self.provider.is_some(),
            ComponentKind::Drivers => !self.drivers.is_empty(),
            ComponentKind::Functions => !self.functions.is_empty(),
            ComponentKind::Hooks => !self.hooks.is_empty(),
            ComponentKind::Runners => !self.runners.is_empty(),
            ComponentKind::Presenters => !self.presenters.is_empty(),
            ComponentKind::Sources => !self.sources.is_empty(),
            ComponentKind::CacheBackends => !self.cache_backends.is_empty(),
            ComponentKind::Hosts => !self.hosts.is_empty(),
        };
        ComponentKind::ALL.iter().copied().filter(has).collect()
    }
}
