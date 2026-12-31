//! The order in which manifest plugins are loaded: each as soon as the hosts it
//! runs on are there, and all that wait for nothing at once.
//!
//! No thread waits for a host. The task that loaded a plugin starts the plugins
//! that waited only for its hosts, so a pool of one thread is enough. A plugin
//! that never got its hosts is left over, and
//! [`missing_host`](super::missing_host) says why.

use std::collections::BTreeMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use parking_lot::Mutex;

use super::{HostRegistry, NamedHosts, PendingPlugin, PluginAssets, RunsOn, manifest_source};
use crate::engine::engine::{PluginInit, PluginParts};
use crate::engine::plugin_files;
use crate::engine::plugin_manifest::Selected;

/// A plugin that passed every check that needs no host.
pub(super) struct Candidate<'p> {
    /// Its place in the config.
    pub(super) at: usize,
    pub(super) plugin: &'p PendingPlugin,
    pub(super) selected: Vec<Selected<'p>>,
    pub(super) init: PluginInit,
}

impl Candidate<'_> {
    pub(super) fn name(&self) -> &str {
        &self.plugin.manifest.name
    }

    /// The full names of the hosts it runs on, sorted.
    pub(super) fn runs_on(&self) -> impl Iterator<Item = &str> {
        let hosts = self.plugin.manifest.hosts().into_iter();
        hosts.map(|group| group.host.name.as_str())
    }
}

/// A plugin that is instantiated and not in the engine.
pub(super) struct Loaded {
    pub(super) parts: PluginParts,
    /// Those of `parts`, by their names.
    pub(super) hosts: NamedHosts,
    pub(super) on: RunsOn,
    pub(super) tree: Arc<PluginAssets>,
    pub(super) files: Arc<plugin_files::LoadedPlugin>,
}

/// Loads one plugin, whose hosts are all in the registry it is given.
type Load<'a> = dyn Fn(&Candidate<'_>, &HostRegistry) -> anyhow::Result<Loaded> + Sync + 'a;

struct Loading<'a> {
    candidates: &'a [Candidate<'a>],
    load: &'a Load<'a>,
    state: Mutex<State>,
}

/// Never locked while a plugin's code may run: not during a load, and not during
/// the drop of what a load returned.
struct State {
    hosts: HostRegistry,
    /// Those that are not started, as indexes into the candidates.
    waiting: Vec<usize>,
    done: BTreeMap<usize, anyhow::Result<Loaded>>,
}

/// Loads every one of `candidates` whose hosts are in `hosts` or come with
/// another one, by its index. One that is not in the result has a host that
/// never came. Runs on the current rayon pool.
pub(super) fn load_all(
    candidates: &[Candidate<'_>],
    hosts: HostRegistry,
    load: &Load<'_>,
) -> BTreeMap<usize, anyhow::Result<Loaded>> {
    let loading = Loading {
        candidates,
        load,
        state: Mutex::new(State {
            hosts,
            waiting: (0..candidates.len()).collect(),
            done: BTreeMap::new(),
        }),
    };
    // Returns once every task has ended, also those that a task spawned.
    rayon::in_place_scope_fifo(|scope| loading.start_ready(scope));
    loading.state.into_inner().done
}

impl<'a> Loading<'a> {
    /// Starts each that waits and has all of its hosts.
    fn start_ready<'s>(&'s self, scope: &rayon::ScopeFifo<'s>) {
        let ready: Vec<usize> = {
            let mut state = self.state.lock();
            let State { hosts, waiting, .. } = &mut *state;
            waiting
                .extract_if(.., |at| {
                    let candidate = self.candidates.get(*at);
                    candidate.is_some_and(|c| c.runs_on().all(|host| hosts.get(host).is_some()))
                })
                .collect()
        };
        for at in ready {
            let Some(candidate) = self.candidates.get(at) else {
                continue;
            };
            scope.spawn_fifo(move |scope| {
                self.run(at, candidate);
                self.start_ready(scope);
            });
        }
    }

    fn run(&self, at: usize, candidate: &Candidate<'a>) {
        let hosts = self.state.lock().hosts.clone();
        // A panic is this plugin's failure, and none of the others'.
        let loaded = catch_unwind(AssertUnwindSafe(|| (self.load)(candidate, &hosts)))
            .unwrap_or_else(|panic| {
                let plugin = manifest_source(&candidate.plugin.manifest);
                let text = hcore::panics::panic_text(&*panic);
                Err(anyhow::anyhow!("loading {plugin} panicked: {text}"))
            });
        let loaded = loaded.and_then(|loaded| {
            let hosts = loaded.hosts.clone();
            let added = self.state.lock().hosts.extend(hosts, &loaded.on);
            added.map(|()| loaded)
        });
        self.state.lock().done.insert(at, loaded);
    }
}
