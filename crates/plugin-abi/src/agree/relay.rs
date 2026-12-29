//! heph's half of the handshake: what it says to one plugin, and what it uses
//! of what they agreed on.
//!
//! The link to a plugin may lack something: a file system in common, a process.
//! heph knows what its own link has ([`Over`]).
//!
//! A plugin may also sit behind a *relay*, a host that is itself a plugin and
//! passes every message on unread, over a link of its own. The relay tells heph
//! what it carries, and heph acts on that, never the relay: one that edited a
//! hello would make the two ends agree on different things.
//!
//! - A feature of heph's that is not carried is missing from the hello heph
//!   sends to that plugin, so both ends see it off.
//! - A feature of the plugin's stays on in the agreement, which the plugin
//!   computes too, and heph does not use it. A sender may always do without.
//!
//! None of this is part of the agreement: [`agree`] does not know about links
//! and relays.

use super::off::{Off, OffReason, candidates, why_off};
use super::{
    Agreed, Class, Fallback, Feature, Hello, NoNumber, Refusal, Side, Switches, agree,
    check_ranges, meet,
};
use crate::link::{Link, Shares};
use std::collections::{BTreeMap, BTreeSet};

/// Whether a `link` feature works between two sides that share this much.
pub type Crosses = fn(&Feature, Shares) -> bool;

/// The link that heph reaches a plugin over, and what a protocol makes of it:
/// [`Protocol::over`](crate::session::Protocol::over) gives it.
#[derive(Debug, Clone, Copy)]
pub struct Over {
    shares: Shares,
    crosses: Crosses,
}

impl Over {
    /// Nothing is missing: for a side that judges by the two hellos alone.
    pub(crate) const ANYTHING: Self = Self {
        shares: Shares {
            files: true,
            process: true,
        },
        crosses: |_, _| true,
    };

    #[must_use]
    pub fn new(link: Link, crosses: Crosses) -> Self {
        Self {
            shares: link.shares(),
            crosses,
        }
    }

    /// Only a `link` feature can fail to cross. The others are messages, or a
    /// convention that no link may stop.
    fn lacks(&self, feature: &Feature) -> Option<OffReason> {
        let lacks = feature.class == Class::Link && !(self.crosses)(feature, self.shares);
        lacks.then_some(OffReason::Host)
    }
}

/// The host between heph and a guest.
#[derive(Debug, Clone, Copy)]
pub struct Relay<'a> {
    /// The host's name, as in a manifest: `wasm.module`.
    pub name: &'a str,
    /// What the relay says it carries: kinds of component, `link` features and
    /// raised limits. Every other name in it, one this heph has never heard of
    /// included, says nothing.
    pub carries: &'a BTreeSet<String>,
    /// heph's connection with the relay itself.
    pub own: &'a Connection,
}

impl Relay<'_> {
    /// Why a guest does without `feature`, or `None` where it is no business
    /// of the relay's or the relay carries it.
    fn lacks(&self, feature: &Feature) -> Option<OffReason> {
        let needs_link = match feature.class {
            // heph and the guest would follow different conventions with
            // nobody noticing, so a marker is never the relay's to stop.
            Class::Always | Class::Marker => return None,
            // heph asks the guest for a component; the relay has none to give.
            Class::Kind => false,
            Class::Link | Class::RaisedLimit => true,
        };
        if !self.carries.contains(feature.name) {
            return Some(OffReason::Host);
        }
        if !needs_link || self.own.usable(feature.side, feature.name) {
            return None;
        }
        // What does not cross to the relay cannot cross to its guest.
        let own = self.own.off.get(&(feature.side, feature.name.to_owned()));
        Some(match own {
            Some(&switch @ OffReason::Switch(_)) => switch,
            _ => OffReason::Host,
        })
    }
}

/// What heph brings to a handshake with one plugin.
#[derive(Debug, Clone, Copy)]
pub struct Offer<'a> {
    /// What this build of heph says when nothing is held back.
    pub full: &'a Hello,
    /// Every feature this build knows.
    pub features: &'a [&'a Feature],
    pub switches: &'a Switches,
    /// heph's own link: to the plugin, or to the relay in front of it.
    pub over: Over,
    /// `None` for a plugin that heph talks to directly.
    pub relay: Option<Relay<'a>>,
}

impl Offer<'_> {
    /// The hello heph sends.
    #[must_use]
    pub fn hello(&self) -> Hello {
        let mut hello = self.switches.apply(self.full, self.features);
        hello.provides.retain(|name| {
            let own = self.feature(Side::Heph, name);
            own.is_none_or(|f| self.lacks(f).is_none())
        });
        hello
    }

    /// heph's answer to a plugin's hello. The agreement in it is the one the
    /// plugin computes from [`Self::hello`] and its own.
    pub fn settle(&self, plugin: &Hello) -> Result<Connection, Box<NoConnection>> {
        let hello = self.hello();
        let agreed = agree(&hello, plugin, self.features)
            .map_err(|refusal| self.no_connection(refusal, plugin))?;
        let unused: BTreeMap<&'static str, Fallback> = self
            .features
            .iter()
            .filter(|f| f.side == Side::Plugin && agreed.is_on(f.side, f.name))
            .filter(|f| self.lacks(f).is_some())
            .map(|f| (f.name, f.fallback))
            .collect();
        // The guest cannot know this one: to it, the feature is on.
        let mut of_plugin = hello.needs;
        of_plugin.retain(|name| unused.contains_key(name.as_str()));
        if !of_plugin.is_empty() {
            of_plugin.sort_unstable();
            let of_heph = Vec::new();
            return Err(self.no_connection(Refusal::Unmet { of_heph, of_plugin }, plugin));
        }
        let mut connection = Connection {
            agreed,
            unused,
            off: Off::new(),
            host: self.host(),
        };
        let names = candidates(self.full, plugin, self.features).into_iter();
        connection.off = names
            .filter(|(side, name)| !connection.usable(*side, name))
            .map(|at| ((at.0, at.1.to_owned()), self.why(at, plugin)))
            .collect();
        Ok(connection)
    }

    /// Whether heph speaks one of the numbers a manifest names, before its
    /// library is there to ask.
    pub fn check_manifest(&self, (min, max): (u32, u32)) -> Result<(), Box<NoConnection>> {
        let hello = self.switches.apply(self.full, self.features);
        check_ranges((hello.min, hello.max), (min, max))
            .map_err(|no| self.refuse(Refusal::NoNumber(no), Off::new()))
    }

    fn host(&self) -> Option<String> {
        self.relay.map(|relay| relay.name.to_owned())
    }

    fn refuse(&self, refusal: Refusal, reasons: Off) -> Box<NoConnection> {
        Box::new(NoConnection {
            refusal,
            reasons,
            speaks: self.full.max,
            host: self.host(),
        })
    }

    fn feature(&self, side: Side, name: &str) -> Option<&Feature> {
        let mut known = self.features.iter().copied();
        known.find(|f| f.side == side && f.name == name)
    }

    fn lacks(&self, feature: &Feature) -> Option<OffReason> {
        let relay = self.relay.as_ref();
        let by_relay = relay.and_then(|relay| relay.lacks(feature));
        by_relay.or_else(|| self.over.lacks(feature))
    }

    /// Why one feature cannot be used. Both hellos are well formed and share a
    /// number.
    ///
    /// The relay and the link are asked first: where they do not carry something,
    /// neither an upgrade nor an unset variable would bring it. After that it is the
    /// variables, where the feature is on without them. What is left is told
    /// as if none were set, so that a variable is never mistaken for an old
    /// heph.
    fn why(&self, (side, name): (Side, &str), plugin: &Hello) -> OffReason {
        if let Some(lacks) = self.feature(side, name).and_then(|f| self.lacks(f)) {
            return lacks;
        }
        match meet(self.full, plugin, self.features) {
            Ok(unswitched) if unswitched.is_on(side, name) => {
                OffReason::Switch(self.switches.that_turned_off(name))
            }
            Ok(unswitched) => {
                let number = unswitched.number();
                why_off((side, name), number, self.full, plugin, self.features)
            }
            // Not reached: heph says no less without the variables.
            Err(_) => OffReason::Undefined,
        }
    }

    fn no_connection(&self, refusal: Refusal, plugin: &Hello) -> Box<NoConnection> {
        let reasons = match &refusal {
            Refusal::Unmet { of_heph, of_plugin } => {
                let of_heph = of_heph.iter().map(|n| (Side::Heph, n));
                let of_plugin = of_plugin.iter().map(|n| (Side::Plugin, n));
                of_heph
                    .chain(of_plugin)
                    .map(|(side, n)| ((side, n.clone()), self.why((side, n), plugin)))
                    .collect()
            }
            Refusal::Malformed { .. } | Refusal::NoNumber(_) => Off::new(),
        };
        self.refuse(refusal, reasons)
    }
}

/// A refusal as heph can explain it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoConnection {
    /// What the plugin computes too, with one exception: a feature of the
    /// plugin's that heph needs and a relay or the link does not carry. Only heph
    /// knows that, and it refuses alone.
    pub refusal: Refusal,
    /// Why each name in [`Refusal::Unmet`] is off.
    pub reasons: Off,
    /// The highest number this heph speaks when no variable holds it back.
    pub speaks: u32,
    /// The relay in between, by the name of the host it is.
    pub host: Option<String>,
}

impl NoConnection {
    /// Whether the plugin is only too new because of `HEPH_PROTOCOL_MAX`.
    #[must_use]
    pub fn is_held_back(&self) -> bool {
        matches!(
            self.refusal,
            Refusal::NoNumber(NoNumber::PluginTooNew { needs, .. }) if needs <= self.speaks
        )
    }
}

/// What heph makes of a component of one kind, in the reply to `create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KindUse {
    Used,
    /// The host does not carry the kind. The component is left out, with a
    /// warning, and the plugin loads.
    Skipped,
    /// The host does not carry it, and the plugin is not loaded: nobody names
    /// such a component, so its loss would be silent.
    Refused,
    /// The kind is off in the agreement, so the plugin had to leave the
    /// component out itself.
    Off,
}

/// heph's side of an open connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    agreed: Agreed,
    /// The plugin's features that are on and that heph does not use, because
    /// the relay or the link does not carry them.
    unused: BTreeMap<&'static str, Fallback>,
    off: Off,
    host: Option<String>,
}

impl Connection {
    /// What both ends agreed on. What a peer may *send* is judged by this:
    /// the guest does not know what the relay does not carry.
    #[must_use]
    pub fn agreed(&self) -> &Agreed {
        &self.agreed
    }

    /// Whether heph uses the feature here. Where it does not, heph applies the
    /// feature's fallback.
    #[must_use]
    pub fn usable(&self, side: Side, name: &str) -> bool {
        let unused = side == Side::Plugin && self.unused.contains_key(name);
        self.agreed.is_on(side, name) && !unused
    }

    /// Every feature that cannot be used, and why.
    #[must_use]
    pub fn off(&self) -> &Off {
        &self.off
    }

    /// The relay in between, by the name of the host it is.
    #[must_use]
    pub fn host(&self) -> Option<&str> {
        self.host.as_deref()
    }

    /// What becomes of a component whose kind is the feature `kind`.
    #[must_use]
    pub fn kind(&self, kind: &str) -> KindUse {
        if !self.agreed.is_on(Side::Plugin, kind) {
            return KindUse::Off;
        }
        match self.unused.get(kind) {
            None => KindUse::Used,
            Some(Fallback::Refuse) => KindUse::Refused,
            Some(Fallback::Drop | Fallback::Default | Fallback::Marker) => KindUse::Skipped,
        }
    }
}
