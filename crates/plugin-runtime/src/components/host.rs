//! The hosts that a plugin has, and what heph does with one: it asks whether the host can run a plugin,
//! and has it open one, a guest.
//!
//! A guest is a plugin like any other from there on. It has a session of its own over the connection of
//! its host ([`plugin_abi::session::Connected::guest`]), which it keeps open.

use crate::assets;
use crate::call::{Caller, STILL_STARTING, Starting, never_stopped, wait_for};
use crate::hold::{ProcessHold, WeakHold};
use crate::host::{GuestFailed, HostedEntry, HostedSource, PluginHost};
use crate::load::{Created, Load, Loaded, NotCreated, Way, id, over};
use crate::parts::{PluginInit, PluginParts};
use anyhow::{Context as _, anyhow, ensure};
use host_api::{ComponentKind, RequiresError, check_summary};
use plugin_abi::agree::{self, Hello, NotOpened, Offer, OnHost, Over, PluginId, Refused, Switches};
use plugin_abi::limits::{NAME_MAX_BYTES, NAMES_MAX};
use plugin_abi::link::{ConnectError, ErrorEncoder, Object};
use plugin_abi::protocol::ops::host;
use plugin_abi::protocol::{features, heph_hello, pb};
use plugin_abi::session::{Connected, OpenError, Own, Refs};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::runtime::Handle;

/// A host of a plugin that runs: other plugins name it in their manifests.
///
/// It keeps its plugin running. A guest does that too, and does not need this.
pub struct RemoteHost {
    name: String,
    /// As a manifest has it: `<plugin>.<name>`.
    full_name: String,
    says: Says,
    // Before `caller`, whose drop can close the connection.
    handle: host::Handle,
    caller: Caller,
    /// What the host's plugin has started may run its guests, so each of them keeps it. The host itself
    /// does not: heph has it until the engine is gone, and closing the engine ends the processes.
    hold: WeakHold,
    /// What heph holds back of its plugin, and so of the guests that the engine starts.
    switches: Switches,
}

/// What it says of itself, once that has been judged.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Says {
    kinds: Vec<ComponentKind>,
    requires_summary: String,
    answers_for_guests: bool,
    carries: BTreeSet<String>,
}

impl std::fmt::Debug for RemoteHost {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteHost")
            .field("name", &self.full_name)
            .field("says", &self.says)
            .finish_non_exhaustive()
    }
}

/// An error refuses the plugin that has the host.
pub(crate) fn remote(
    created: Created,
    decl: pb::HostDecl,
    hold: &ProcessHold,
    switches: Switches,
) -> anyhow::Result<RemoteHost> {
    let Created {
        name,
        remote,
        caller,
    } = created;
    let says = says(decl).with_context(|| format!("its host {name:?}"))?;
    let handle = host::Handle::new(remote);
    Ok(RemoteHost {
        full_name: format!("{}.{name}", caller.plugin),
        name,
        says,
        handle,
        caller,
        hold: hold.downgrade(),
        switches,
    })
}

fn says(decl: pb::HostDecl) -> anyhow::Result<Says> {
    use pb::host_decl::Runs;
    let pb::HostDecl {
        requires_summary,
        runs,
        carries,
        answers_for_guests,
        __buffa_unknown_fields: _,
    } = decl;
    // Of any length only here: from here on they are in messages.
    let names = |list: &str, names: &[String]| {
        let (count, longest) = (names.len(), names.iter().map(String::len).max());
        let longest = longest.unwrap_or_default();
        ensure!(
            count <= NAMES_MAX && longest <= NAME_MAX_BYTES,
            "`{list}` has {count} names, the longest of {longest} bytes, over the limit of \
             {NAMES_MAX} names of {NAME_MAX_BYTES} bytes each"
        );
        Ok(())
    };
    names("carries", &carries)?;
    let requires_summary = requires_summary.unwrap_or_default();
    let answers_for_guests = answers_for_guests.unwrap_or_default();
    let known = ComponentKind::ALL.iter().copied();
    let kinds = match runs.context("HostDecl.runs is missing")? {
        Runs::EveryKind(_) => {
            ensure!(
                !answers_for_guests,
                "it answers for its guests, and does not say which kinds of component they can have"
            );
            known.collect()
        }
        // It may name later ones, of which this heph has no use.
        Runs::Kinds(list) => {
            names("kinds", &list.names)?;
            known
                .filter(|kind| list.names.iter().any(|name| name == kind.feature().name))
                .collect()
        }
    };
    check_summary(&requires_summary)?;
    Ok(Says {
        kinds,
        requires_summary,
        answers_for_guests,
        carries: carries.into_iter().collect(),
    })
}

impl RemoteHost {
    /// Its name within its plugin.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// As a manifest names it: `<plugin>.<name>`.
    pub fn full_name(&self) -> &str {
        &self.full_name
    }

    /// The kinds of component that a guest can have, of those that this heph knows.
    pub fn kinds(&self) -> &[ComponentKind] {
        &self.says.kinds
    }

    /// What it takes in `requires`, for a message to users.
    pub fn requires_summary(&self) -> &str {
        &self.says.requires_summary
    }

    /// Whether it makes the guests' components itself. Then a guest lacks what the host lacks, and only
    /// a newer host helps.
    pub fn answers_for_guests(&self) -> bool {
        self.says.answers_for_guests
    }

    /// Whether it can run `plugin`, whose manifest says `requires` of its host.
    ///
    /// In the error is a [`RequiresError`] if it cannot, or a [`Refused`] of the host's own plugin if it
    /// gave no answer. It waits as [`load`](crate::load::load) does.
    pub fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        self.asked(plugin, requires, STILL_STARTING)
    }

    /// For tests: [`check_requires`](Self::check_requires), and what it logs of a slow answer comes
    /// `after` that long.
    #[cfg(feature = "test-support")]
    pub fn check_requires_slow_after(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
        after: Duration,
    ) -> anyhow::Result<()> {
        self.asked(plugin, requires, after)
    }

    fn asked(
        &self,
        plugin: &str,
        requires: &serde_json::Value,
        after: Duration,
    ) -> anyhow::Result<()> {
        use pb::check_requires_reply::Answer;
        let request = pb::CheckRequiresRequest {
            plugin: Some(plugin.to_owned()),
            requires: Some(requires.to_string()),
            ..Default::default()
        };
        let starting = self.starting(plugin, &self.caller.runtime, after);
        let answer = starting.wait_for(self.handle.check_requires(request));
        let answer = answer.and_then(|reply| reply.answer.context("it gave no answer"));
        let broken = |why| self.broken(&format!("whether it can run the plugin {plugin:?}"), why);
        match answer.map_err(broken)? {
            Answer::Fits(_) => Ok(()),
            Answer::Unmet(why) => Err(RequiresError::Unmet(why).into()),
            Answer::Misshapen(why) => Err(RequiresError::Misshapen(why).into()),
        }
    }

    /// The start of the guest `plugin`, whose timer `on` has.
    fn starting(&self, plugin: &str, on: &Handle, after: Duration) -> Starting {
        Starting {
            plugin: plugin.to_owned(),
            host: Some(self.full_name.clone()),
            after,
            on: on.clone(),
        }
    }

    /// The host was asked `what`, and `why` is what is wrong with its answer.
    fn broken(&self, what: &str, why: anyhow::Error) -> Refused {
        let (id, name) = (&self.caller.id, &self.name);
        id.broken(&format!("its host {name:?} did not say {what}: {why:#}"))
    }

    /// Loads the plugin that `load` says on this host. `requires` is what its manifest says of the host,
    /// and `entries` are those of the manifest that run on it, one at least. Their assets are read
    /// through `load.assets`.
    ///
    /// Each call makes a guest of its own, also several at once. Errors and the wait are as
    /// [`load`](crate::load::load) has them. An error of the host's own is in the error too.
    pub fn guest(
        &self,
        load: &Load,
        requires: &serde_json::Value,
        entries: &[HostedEntry],
        runtime: Handle,
    ) -> anyhow::Result<Loaded> {
        self.opened(load, requires, entries, runtime, STILL_STARTING)
    }

    /// For tests: [`guest`](Self::guest), and what it logs of a start that is slow comes `after` that
    /// long.
    #[cfg(feature = "test-support")]
    pub fn guest_slow_after(
        &self,
        load: &Load,
        requires: &serde_json::Value,
        entries: &[HostedEntry],
        runtime: Handle,
        after: Duration,
    ) -> anyhow::Result<Loaded> {
        self.opened(load, requires, entries, runtime, after)
    }

    fn opened(
        &self,
        load: &Load,
        requires: &serde_json::Value,
        entries: &[HostedEntry],
        runtime: Handle,
        after: Duration,
    ) -> anyhow::Result<Loaded> {
        let plugin = load.name.as_str();
        let host = self.full_name.as_str();
        ensure!(
            !entries.is_empty(),
            "the plugin {plugin:?} has no entry that runs on the host {host:?}"
        );
        let hold = self.hold.upgrade();
        let hold = hold.with_context(|| format!("{} has ended", self.on().full()))?;
        let request = pb::OpenRequest {
            plugin: Some(plugin.to_owned()),
            version: load.version.clone(),
            requires: Some(requires.to_string()),
            entries: entries.iter().map(entry_to_pb).collect(),
            assets: files(load, entries, &runtime).context(NotCreated(plugin.to_owned()))?,
            ..Default::default()
        };
        let starting = self.starting(plugin, &runtime, after);
        let between = Over::host(agree::Host {
            name: host,
            carries: &self.says.carries,
            own: self.caller.open.agreement(),
        });
        // Whether heph finds a reason of its own in the guest's hello.
        let unfit = |guest: &Hello| {
            let offer = |full: &Hello| {
                let offer = Offer {
                    full,
                    features: features::ALL,
                    switches: &load.switches,
                    over: between,
                };
                offer.settle(guest).is_err()
            };
            heph_hello("heph").is_ok_and(|full| offer(&full))
        };
        let connect = |hello: &[u8], root: Arc<dyn Object>, _: ErrorEncoder| {
            let from = Instant::now();
            let connected = self.connected(request, hello, root, &starting, unfit);
            let took = from.elapsed();
            tracing::debug!(plugin, host, ?took, opened = connected.is_ok(), "host.open");
            connected
        };
        let way = Way {
            over: between,
            hold: Some(hold),
            starting: &starting,
        };
        over(&self.guest_id(load), way, connect, load, None, runtime)
    }

    fn connected(
        &self,
        request: pb::OpenRequest,
        hello: &[u8],
        root: Arc<dyn Object>,
        starting: &Starting,
        unfit: impl FnOnce(&Hello) -> bool,
    ) -> Result<Connected, OpenError> {
        let failed = |error| OpenError::Host {
            host: self.full_name.clone(),
            error,
        };
        let mut refs = Refs::default();
        let request = pb::OpenRequest {
            hello: Some(hello.to_owned()),
            heph: Some(refs.push(Own::from(root))),
            ..request
        };
        let what = format!("who the plugin {:?} is", starting.plugin);
        let broken = |why| failed(self.broken(&what, why).into());
        let answer = starting.wait_for(self.handle.open(request, refs));
        let (reply, mut refs) = answer.map_err(|why| failed(never_stopped(why)))?;
        let hello = reply.hello.context("OpenReply.hello is missing");
        let hello = hello.map_err(broken)?;
        // The host passed it on, so it is to blame.
        let guest = Hello::decode(&hello).map_err(|why| broken(anyhow!("{why}")))?;
        if reply.root.is_none() {
            // Only a guest that refuses heph has none, and then one of the two hellos says why.
            if guest.refusal.trim().is_empty() && !unfit(&guest) {
                return Err(broken(anyhow!(
                    "OpenReply.root is missing, and the plugin's hello refuses nothing"
                )));
            }
            let hello = hello.into();
            return Err(ConnectError::Refused { hello }.into());
        }
        let root = refs.take(reply.root).map_err(broken)?;
        Connected::guest(root, self.caller.open.clone(), hello).map_err(broken)
    }
}

impl RemoteHost {
    /// As the messages of its guests name it.
    fn on(&self) -> OnHost {
        OnHost {
            host: self.full_name.clone(),
            plugin: self.caller.plugin.to_string(),
            version: self.caller.id.version.clone(),
            answers: self.says.answers_for_guests,
        }
    }

    fn guest_id(&self, load: &Load) -> PluginId {
        PluginId {
            host: Some(self.on()),
            ..id(load)
        }
    }
}

/// Every error of `instantiate` is a whole message: a [`Refused`], which names whoever is to blame, or
/// a [`GuestFailed`].
impl PluginHost for RemoteHost {
    fn check_requires(&self, plugin: &str, requires: &serde_json::Value) -> anyhow::Result<()> {
        Self::check_requires(self, plugin, requires)
    }

    fn components(&self) -> &[ComponentKind] {
        self.kinds()
    }

    fn requires_summary(&self) -> String {
        self.says.requires_summary.clone()
    }

    fn carries(&self) -> Option<Vec<&str>> {
        let says = &self.says;
        (!says.answers_for_guests).then(|| says.carries.iter().map(String::as_str).collect())
    }

    fn instantiate(&self, init: &PluginInit, source: HostedSource) -> anyhow::Result<PluginParts> {
        let load = Load::hosted(init, &source, self.switches.clone());
        let id = self.guest_id(&load);
        let HostedSource {
            requires, entries, ..
        } = &source;
        let loaded = self.guest(&load, requires, entries, init.runtime.clone());
        let loaded = loaded.map_err(|why| failed(&id, why))?;
        let on = self.on();
        let parts = PluginParts::of_loaded(&init.name, &self.full_name, Some(&on), entries, loaded);
        parts.map_err(|why| failed(&id, why))
    }
}

/// `why` as the whole message for the user.
fn failed(guest: &PluginId, why: anyhow::Error) -> anyhow::Error {
    let why = match why.downcast::<Refused>() {
        // Of the guest, or of the host's plugin if that is what is wrong. Without what stands before it:
        // the first plugin that is named is the one to blame.
        Ok(refused) => return refused.into(),
        Err(why) => why,
    };
    let within = |context: bool| why.chain().skip(usize::from(context));
    let text = |chain: &mut dyn Iterator<Item = &(dyn std::error::Error + 'static)>| {
        let chain: Vec<_> = chain.map(ToString::to_string).collect();
        chain.join(": ")
    };
    let message = match why.is::<NotOpened>() {
        true => {
            let why = text(&mut within(true));
            guest.failed(&format!("its host could not start it: {why}"))
        }
        false => guest.failed(&text(&mut within(why.is::<NotCreated>()))),
    };
    GuestFailed {
        message,
        cause: why,
    }
    .into()
}

fn entry_to_pb(entry: &HostedEntry) -> pb::open_request::Entry {
    pb::open_request::Entry {
        kind: Some(entry.kind.key().to_owned()),
        asset: Some(entry.path.asset().to_owned()),
        path: entry.path.relpath().map(ToOwned::to_owned),
        ..Default::default()
    }
}

/// The assets that `entries` name.
fn files(
    load: &Load,
    entries: &[HostedEntry],
    runtime: &Handle,
) -> anyhow::Result<BTreeMap<String, pb::AssetReply>> {
    let names: BTreeSet<&str> = entries.iter().map(|entry| entry.path.asset()).collect();
    let read = names.into_iter().map(|name| {
        let asset = wait_for(assets::read(load.assets.as_ref(), runtime, name))?;
        Ok((name.to_owned(), asset))
    });
    read.collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use pb::host_decl::{EveryKind, KindList};

    fn decl(kinds: &[&str]) -> pb::HostDecl {
        let names = kinds.iter().map(|&kind| kind.to_owned()).collect();
        pb::HostDecl {
            answers_for_guests: Some(true),
            runs: Some(
                KindList {
                    names,
                    ..Default::default()
                }
                .into(),
            ),
            ..Default::default()
        }
    }

    /// Names that only a later heph knows say nothing, and a list of nothing else is no kind.
    #[test]
    fn a_host_has_the_kinds_that_heph_knows() {
        let kinds = |decl| says(decl).expect("a host").kinds;
        let listed = kinds(decl(&["later", "driver", "function"]));
        assert_eq!(listed, [ComponentKind::Drivers, ComponentKind::Functions]);
        assert_eq!(kinds(decl(&["later"])), []);
        let relay = pb::HostDecl {
            answers_for_guests: None,
            runs: Some(EveryKind::default().into()),
            ..decl(&[])
        };
        assert_eq!(kinds(relay), ComponentKind::ALL);
    }

    /// Each at its limit, and one over it.
    #[test]
    fn a_host_that_says_too_much_is_refused() {
        type Decl = fn(usize) -> pb::HostDecl;
        let cases: [(&str, usize, Decl); 5] = [
            (
                "what it says that it takes in `requires` has 257 bytes, over the limit of 256",
                256,
                |len| pb::HostDecl {
                    requires_summary: Some("x".repeat(len)),
                    ..decl(&[])
                },
            ),
            (
                "`carries` has 1 names, the longest of 65 bytes, over the limit of 4096 names of \
                 64 bytes each",
                64,
                |len| pb::HostDecl {
                    carries: vec!["x".repeat(len)],
                    ..decl(&[])
                },
            ),
            (
                "`carries` has 4097 names, the longest of 1 bytes, over the limit of 4096 names \
                 of 64 bytes each",
                4096,
                |len| pb::HostDecl {
                    carries: vec!["x".to_owned(); len],
                    ..decl(&[])
                },
            ),
            (
                "`kinds` has 1 names, the longest of 65 bytes, over the limit of 4096 names of 64 \
                 bytes each",
                64,
                |len| decl(&[&"x".repeat(len)]),
            ),
            (
                "`kinds` has 4097 names, the longest of 1 bytes, over the limit of 4096 names of \
                 64 bytes each",
                4096,
                |len| decl(&vec!["x"; len]),
            ),
        ];
        for (why, limit, decl) in cases {
            says(decl(limit)).expect(why);
            let over = says(decl(limit + 1)).expect_err(why);
            assert_eq!(over.to_string(), why);
        }
    }

    #[test]
    fn a_host_that_does_not_say_what_heph_has_to_know_is_refused() {
        let every = Some(EveryKind::default().into());
        for (decl, why) in [
            (
                pb::HostDecl {
                    runs: every,
                    ..decl(&[])
                },
                "it answers for its guests, and does not say which kinds of component they can have",
            ),
            (
                pb::HostDecl {
                    runs: None,
                    ..decl(&[])
                },
                "HostDecl.runs is missing",
            ),
        ] {
            assert_eq!(says(decl).expect_err(why).to_string(), why);
        }
    }
}
