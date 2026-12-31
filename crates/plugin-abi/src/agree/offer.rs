//! heph's half of the handshake: what it says to one plugin, and what it uses
//! of what they agreed on.
//!
//! The link to a plugin may lack something: a file system in common, a process.
//! heph knows what its own link has. A plugin may also run on a host that is a
//! plugin itself. That host tells heph what it carries. It changes no hello,
//! because the two ends would then agree on different things. heph alone acts on
//! what is missing ([`Over`]):
//!
//! - A feature of heph's that is not carried is missing from the hello heph
//!   sends to that plugin, so both ends see it off.
//! - A feature of the plugin's stays on in the agreement, which the plugin
//!   computes too, and heph does not use it. A sender may always do without.
//!
//! None of this is part of the agreement: [`agree`] does not know about links
//! and hosts.

use super::off::{Off, OffReason, candidates, why_off};
use super::{
    Agreed, Class, Feature, Hello, NoNumber, Refusal, Side, Switches, agree, check_ranges, meet,
};
use crate::link::{Link, Shares};
use std::collections::BTreeSet;

/// Whether a `link` feature works between two sides that share this much.
pub type Crosses = fn(&Feature, Shares) -> bool;

/// What heph reaches a plugin over.
#[derive(Debug, Clone, Copy)]
pub struct Over<'a>(Between<'a>);

#[derive(Debug, Clone, Copy)]
enum Between<'a> {
    Link { shares: Shares, crosses: Crosses },
    Host(Host<'a>),
}

/// The host that a plugin runs on, where that is a plugin, too.
#[derive(Debug, Clone, Copy)]
pub struct Host<'a> {
    /// As a manifest names it: `wasm.module`.
    pub name: &'a str,
    /// What it says that it carries: `link` features and raised limits. Any
    /// other name in it says nothing, one that this heph does not know included.
    pub carries: &'a BTreeSet<String>,
    /// heph's connection with the host itself.
    pub own: &'a Connection,
}

impl Over<'static> {
    /// Nothing is missing: for a side that judges by the two hellos alone.
    pub(crate) const ANYTHING: Self = Self(Between::Link {
        shares: Shares {
            files: true,
            process: true,
        },
        crosses: |_, _| true,
    });

    /// A link, and what a protocol makes of it:
    /// [`Protocol::over`](crate::session::Protocol::over) gives it.
    #[must_use]
    pub fn new(link: Link, crosses: Crosses) -> Self {
        let shares = link.shares();
        Self(Between::Link { shares, crosses })
    }
}

impl<'a> Over<'a> {
    /// For a guest of `host`.
    #[must_use]
    pub fn host(host: Host<'a>) -> Self {
        Self(Between::Host(host))
    }

    fn lacks(&self, feature: &Feature) -> Option<OffReason> {
        match &self.0 {
            // Only a `link` feature can fail to cross. The others are messages, or a
            // convention that no link may stop.
            Between::Link { shares, crosses } => {
                let lacks = feature.class == Class::Link && !crosses(feature, *shares);
                lacks.then_some(OffReason::Host)
            }
            Between::Host(host) => host.lacks(feature),
        }
    }
}

impl Host<'_> {
    fn lacks(&self, feature: &Feature) -> Option<OffReason> {
        match feature.class {
            // Two ends that follow different conventions would not notice. The host
            // says elsewhere which kinds a guest can have.
            Class::Always | Class::Marker | Class::Kind => return None,
            Class::Link | Class::RaisedLimit => {}
        }
        let (side, name) = (feature.side, feature.name);
        if !self.carries.contains(name) {
            return Some(OffReason::Host);
        }
        if self.own.usable(side, name) {
            return None;
        }
        // What does not get to the host can't get to its guest.
        let own = self.own.off().get(&(side, name.to_owned()));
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
    /// The link to the plugin, or its host.
    pub over: Over<'a>,
}

impl Offer<'_> {
    /// The hello heph sends.
    #[must_use]
    pub fn hello(&self) -> Hello {
        let mut hello = self.switches.apply(self.full, self.features);
        hello.provides.retain(|name| {
            let own = self.feature(Side::Heph, name);
            own.is_none_or(|f| self.over.lacks(f).is_none())
        });
        hello
    }

    /// heph's answer to a plugin's hello. The agreement in it is the one the
    /// plugin computes from [`Self::hello`] and its own.
    pub fn settle(&self, plugin: &Hello) -> Result<Connection, Box<NoConnection>> {
        let hello = self.hello();
        let agreed = agree(&hello, plugin, self.features)
            .map_err(|refusal| self.no_connection(refusal, plugin))?;
        let unused: BTreeSet<&'static str> = self
            .features
            .iter()
            .filter(|f| f.side == Side::Plugin && agreed.is_on(f.side, f.name))
            .filter(|f| self.over.lacks(f).is_some())
            .map(|f| f.name)
            .collect();
        // The plugin cannot know this one: to it, the feature is on.
        let mut of_plugin = hello.needs;
        of_plugin.retain(|name| unused.contains(name.as_str()));
        if !of_plugin.is_empty() {
            of_plugin.sort_unstable();
            let of_heph = Vec::new();
            return Err(self.no_connection(Refusal::Unmet { of_heph, of_plugin }, plugin));
        }
        let mut connection = Connection {
            agreed,
            unused,
            off: Off::new(),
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

    fn refuse(&self, refusal: Refusal, reasons: Off) -> Box<NoConnection> {
        Box::new(NoConnection {
            refusal,
            reasons,
            speaks: self.full.max,
            host: match &self.over.0 {
                Between::Link { .. } => None,
                Between::Host(host) => Some(host.name.to_owned()),
            },
        })
    }

    fn feature(&self, side: Side, name: &str) -> Option<&Feature> {
        let mut known = self.features.iter().copied();
        known.find(|f| f.side == side && f.name == name)
    }

    /// Why one feature cannot be used. Both hellos are well formed and share a
    /// number.
    ///
    /// The link or the host is asked first: where it does not carry something,
    /// neither an upgrade nor an unset variable would bring it. The variables come
    /// next: one of them is the reason if the feature is on without them. Any
    /// other reason is worked out as if no variable were set, so that a variable
    /// is never mistaken for an old heph.
    fn why(&self, (side, name): (Side, &str), plugin: &Hello) -> OffReason {
        let known = self.feature(side, name);
        if let Some(lacks) = known.and_then(|f| self.over.lacks(f)) {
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
    /// plugin's that heph needs and the link or the host does not carry. Only
    /// heph knows that, and it refuses alone.
    pub refusal: Refusal,
    /// Why each name in [`Refusal::Unmet`] is off.
    pub reasons: Off,
    /// The highest number this heph speaks when no variable holds it back.
    pub speaks: u32,
    /// The name of the plugin's host, where that is a plugin, too.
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

/// heph's side of an open connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Connection {
    agreed: Agreed,
    /// The plugin's features that are on and that heph does not use, because
    /// the link or the host does not carry them.
    unused: BTreeSet<&'static str>,
    off: Off,
}

impl Connection {
    /// What both ends agreed on. What a peer may *send* is judged by this:
    /// the plugin does not know what the link does not carry.
    #[must_use]
    pub fn agreed(&self) -> &Agreed {
        &self.agreed
    }

    /// Whether heph uses the feature here. Where it does not, heph applies the
    /// feature's fallback.
    #[must_use]
    pub fn usable(&self, side: Side, name: &str) -> bool {
        let unused = side == Side::Plugin && self.unused.contains(name);
        self.agreed.is_on(side, name) && !unused
    }

    /// Every feature that cannot be used, and why.
    #[must_use]
    pub fn off(&self) -> &Off {
        &self.off
    }
}
