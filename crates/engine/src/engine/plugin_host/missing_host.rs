//! Why a plugin is not loaded when a host that it runs on is not there: what it
//! names is wrong, the host's plugin did not load, or plugins wait for each other.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use super::loading::Candidate;
use super::{manifest_source, provider_of};
use crate::engine::Engine;
use crate::engine::engine::validate_plugin_name;
use crate::engine::plugin_load::NotLoaded;
use crate::engine::plugin_manifest::{HostEntries, Manifest};

/// A plugin runs on a host whose plugin is not in the config.
#[derive(Debug)]
pub struct MissingHost {
    /// `<plugin>.<local>`.
    pub host: String,
    /// The plugin that the config lacks.
    pub plugin: String,
    /// Where that one's manifest is, as the manifest of the plugin that needs
    /// it advises: without userinfo or query.
    pub url: Option<String>,
    /// The name of the plugin that needs the host.
    guest: String,
    /// Which plugin that is, and what for.
    needs: String,
}

impl MissingHost {
    fn add(&self) -> Option<String> {
        let url = shlex::try_quote(self.url.as_deref()?).ok()?;
        Some(format!(": heph tool plugin add {url}"))
    }

    /// The message for a user who is about to install the plugin, and so has to
    /// add the host's first.
    pub fn to_install(&self) -> String {
        let Self {
            plugin,
            guest,
            needs,
            ..
        } = self;
        let add = self.add().unwrap_or_default();
        format!(
            "{needs}, which is not registered. Add the plugin {plugin:?} first{add}, then add \
             {guest:?} again"
        )
    }
}

impl std::fmt::Display for MissingHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { plugin, needs, .. } = self;
        let add = self.add().unwrap_or_default();
        write!(
            f,
            "{needs}, which is not registered. Add the plugin {plugin:?} to .hephconfig, before \
             or after this one{add}"
        )
    }
}

impl std::error::Error for MissingHost {}

/// Refuses a manifest whose plugin would have to be loaded before itself.
pub(super) fn check_no_own_host(m: &Manifest) -> anyhow::Result<()> {
    let hosts = m.hosts();
    let own = (hosts.iter()).find(|group| provider_of(&group.host.name) == m.name);
    if let Some(own) = own {
        anyhow::bail!(
            "{} runs on its own host {:?}; let its library provide the functions itself",
            manifest_source(m),
            own.host.name
        );
    }
    Ok(())
}

impl Engine {
    /// Checks only the hosts of `m`, for loading its plugin beside those of this
    /// engine: each is registered, produces the kinds of the entries it runs,
    /// and accepts their `requires`.
    pub fn check_manifest_hosts(&self, m: &Manifest) -> anyhow::Result<()> {
        check_no_own_host(m)?;
        match self.why_hostless(m, &BTreeSet::new(), &NotLoaded::by(self)) {
            Some(why) => Err(why),
            None => self.hosts.agree(m),
        }
    }

    /// Says why each of `waiting` never got all of its hosts. Call it once every
    /// other plugin is loaded or in `not_loaded`.
    pub(super) fn explain_hostless(
        &self,
        mut waiting: Vec<&Candidate<'_>>,
        not_loaded: &mut NotLoaded,
    ) {
        // Repeats after each removal, because others may wait for the removed
        // plugin.
        loop {
            let names = waiting.iter().map(|c| c.name()).collect();
            let known = waiting.iter().enumerate().find_map(|(i, c)| {
                let why = self.why_hostless(&c.plugin.manifest, &names, not_loaded)?;
                Some((i, why))
            });
            let Some((i, why)) = known else {
                break;
            };
            let c = waiting.remove(i);
            not_loaded.plugin(c.at, c.plugin, why);
        }
        // Each remaining plugin waits only for other remaining ones. So there is
        // a cycle, and each is on it or waits for a plugin that is.
        let runs_on: RunsOn<'_> = (waiting.iter())
            .map(|c| (c.name(), c.runs_on().collect()))
            .collect();
        for c in &waiting {
            let m = &c.plugin.manifest;
            let why = match shortest_cycle(c.name(), &runs_on) {
                Some(cycle) => anyhow::anyhow!(cycle_message(m, &cycle)),
                None => {
                    let host = c.runs_on().find(|host| self.hosts.get(host).is_none());
                    let host = host.unwrap_or_default();
                    m.id().host_refused(host, provider_of(host)).into()
                }
            };
            not_loaded.plugin(c.at, c.plugin, why);
        }
    }

    /// Why `m` lacks a host, or `None` if it lacks none or only those of plugins
    /// that are `waiting`. What is wrong with `m` itself comes first.
    fn why_hostless(
        &self,
        m: &Manifest,
        waiting: &BTreeSet<&str>,
        not_loaded: &NotLoaded,
    ) -> Option<anyhow::Error> {
        let mut missing = m.hosts();
        missing.retain(|group| self.hosts.get(&group.host.name).is_none());
        let own = (missing.iter()).find_map(|group| self.own_fault(m, group, waiting, not_loaded));
        if own.is_some() {
            return own;
        }
        missing.iter().find_map(|group| {
            let (host, provider) = (&group.host.name, provider_of(&group.host.name));
            let refused = || m.id().host_refused(host, provider).into();
            (!waiting.contains(provider)).then(refused)
        })
    }

    /// What is wrong with `m` for running `group` on a host that is not there.
    /// `None` if that is the fault of the host's plugin, or not known yet.
    fn own_fault(
        &self,
        m: &Manifest,
        group: &HostEntries<'_>,
        waiting: &BTreeSet<&str>,
        not_loaded: &NotLoaded,
    ) -> Option<anyhow::Error> {
        let host = &group.host.name;
        let provider = provider_of(host);
        let needs = format!(
            "{}: entries.{} needs host {host:?}",
            manifest_source(m),
            group.entries.first().map_or("", |e| e.kind.key()),
        );
        // No plugin can be named like this, so there is none to add.
        if validate_plugin_name(provider).is_err() {
            return Some(anyhow::anyhow!(
                "{needs}, which is not registered; registered hosts: {}",
                self.hosts.summary()
            ));
        }
        if self.plugins.contains_key(provider) {
            let provides: Vec<_> = (self.hosts.names())
                .filter(|name| provider_of(name) == provider)
                .collect();
            if let Some(why) = self.hosts_left_out.get(provider) {
                return Some(anyhow::anyhow!("{needs}, but {why}"));
            }
            if provides.is_empty() {
                let files = self.plugin_files.get(provider);
                let version = files.map(|f| format!(" {}", f.manifest.version));
                return Some(anyhow::anyhow!(
                    "{needs}, but plugin {provider:?}{} provides no host",
                    version.unwrap_or_default()
                ));
            }
            return Some(anyhow::anyhow!(
                "{needs}, which plugin {provider:?} does not provide; it provides {}",
                provides.join(", ")
            ));
        }
        if waiting.contains(provider) || not_loaded.may_be(provider) {
            return None;
        }
        if not_loaded.any_unread() {
            return Some(anyhow::anyhow!(
                "{needs}, which is not registered. The manifest of another plugin could not be \
                 read, and it may be that of plugin {provider:?}: fix that first"
            ));
        }
        let missing = MissingHost {
            host: host.clone(),
            plugin: provider.to_owned(),
            url: group.advised_url(),
            guest: m.name.clone(),
            needs,
        };
        Some(missing.into())
    }
}

/// The hosts that each plugin runs on, by its name.
type RunsOn<'a> = BTreeMap<&'a str, Vec<&'a str>>;

/// The shortest way from `plugin` back to itself: each plugin on it, and the
/// host by which it runs on the next one.
fn shortest_cycle<'a>(
    plugin: &'a str,
    runs_on: &RunsOn<'a>,
) -> Option<VecDeque<(&'a str, &'a str)>> {
    // How each plugin was reached.
    let mut from: BTreeMap<&str, (&str, &str)> = BTreeMap::new();
    let mut next = VecDeque::from([plugin]);
    while let Some(at) = next.pop_front() {
        for &host in runs_on.get(at).into_iter().flatten() {
            let provider = provider_of(host);
            if provider == plugin {
                let mut cycle = VecDeque::from([(at, host)]);
                let mut at = at;
                while let Some(&step) = from.get(at) {
                    cycle.push_front(step);
                    at = step.0;
                }
                return Some(cycle);
            }
            if runs_on.contains_key(provider) && !from.contains_key(provider) {
                from.insert(provider, (at, host));
                next.push_back(provider);
            }
        }
    }
    None
}

/// `cycle` in words, which begins with the plugin of `m`.
fn cycle_message(m: &Manifest, cycle: &VecDeque<(&str, &str)>) -> String {
    let last = cycle.len().saturating_sub(1);
    let mut message = String::new();
    for (i, (plugin, host)) in cycle.iter().enumerate() {
        message += &match i {
            0 => format!("{} runs on {host:?}", manifest_source(m)),
            _ if i == last => format!(", and plugin {plugin:?} runs on {host:?}"),
            _ => format!(", plugin {plugin:?} runs on {host:?}"),
        };
    }
    message += match cycle.len() {
        2 => ": neither can be loaded first",
        _ => ": none of them can be loaded first",
    };
    message
}
