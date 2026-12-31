//! Why a feature is off.
//!
//! This is for people, not part of the agreement: a side can only name what
//! its own table or the other's hello tells it, so the two may tell it
//! differently.

use super::{Agreed, Feature, Hello, Side, Switch};
use std::collections::{BTreeMap, BTreeSet};

/// Why one feature is off on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OffReason {
    /// This side was built before the feature.
    Predates(Side),
    /// Both sides speak protocol `at` and define it differently, so nothing
    /// from there on is shared: they were built from different trees.
    Differs { at: u32 },
    /// The side that provides it speaks its number and leaves it out: an SDK
    /// in another language that does without part of the protocol.
    LeftOut,
    /// The side lists a name that no protocol number it speaks has.
    Undefined,
    /// What is in between does not carry it: the host, or the link itself where
    /// there is no host.
    Host,
    /// Off by a debugging variable.
    Switch(Switch),
}

impl OffReason {
    /// The word `--json` gives as `reason`. New words may be added, but a word
    /// that was printed once never changes.
    #[must_use]
    pub fn code(self) -> &'static str {
        match self {
            OffReason::Predates(_) => "predates",
            OffReason::Differs { .. } => "differs",
            OffReason::LeftOut => "not_built",
            OffReason::Undefined => "unknown",
            OffReason::Host => "host",
            OffReason::Switch(_) => "switch",
        }
    }

    /// The side whose upgrade turns the feature on, if that is what it takes.
    #[must_use]
    pub fn upgrade(self) -> Option<Side> {
        match self {
            OffReason::Predates(side) => Some(side),
            OffReason::Differs { .. }
            | OffReason::LeftOut
            | OffReason::Undefined
            | OffReason::Host
            | OffReason::Switch(_) => None,
        }
    }
}

/// The features that are off, heph's first, each list sorted by bytes.
pub type Off = BTreeMap<(Side, String), OffReason>;

fn hello_of<'a>(side: Side, heph: &'a Hello, plugin: &'a Hello) -> &'a Hello {
    match side {
        Side::Heph => heph,
        Side::Plugin => plugin,
    }
}

/// Why `name`, a feature `side` would provide, is not on. The two hellos are
/// well formed and agreed on `number`.
pub(super) fn why_off(
    (side, name): (Side, &str),
    number: u32,
    heph: &Hello,
    plugin: &Hello,
    features: &[&Feature],
) -> OffReason {
    let provider = hello_of(side, heph, plugin);
    let named = || features.iter().filter(|f| f.name == name);
    // A name is one feature, of one side, so one at or below the shared number
    // settles it.
    if let Some(shared) = named().find(|f| f.since <= number) {
        return if shared.side == side {
            OffReason::LeftOut
        } else {
            OffReason::Undefined
        };
    }
    if number < heph.max.min(plugin.max) {
        return OffReason::Differs { at: number + 1 };
    }
    // From here on one side at least ends at the shared number.
    if let Some(later) = named().find(|f| f.side == side) {
        return OffReason::Predates(if provider.max < later.since {
            side
        } else {
            side.other()
        });
    }
    // The table does not have it, so the side that names it is the newer one, or
    // the name is no feature at all.
    let namer = if provider.provides.iter().any(|n| n == name) {
        side
    } else {
        side.other()
    };
    if hello_of(namer, heph, plugin).max > number {
        OffReason::Predates(namer.other())
    } else {
        OffReason::Undefined
    }
}

/// Every feature there is to tell about: those of the caller's table, and
/// those only the other side's hello names.
pub(super) fn candidates<'a>(
    heph: &'a Hello,
    plugin: &'a Hello,
    features: &[&Feature],
) -> BTreeSet<(Side, &'a str)> {
    let known = features.iter().map(|f| (f.side, f.name));
    let listed = |side| {
        let hello = hello_of(side, heph, plugin);
        hello.provides.iter().map(move |n| (side, n.as_str()))
    };
    let listed = listed(Side::Heph).chain(listed(Side::Plugin));
    known.chain(listed).collect()
}

/// Every feature that is off, as the plugin's side can tell it. heph knows
/// more, and asks its [`Connection`](super::Connection).
///
/// `features` is the table [`agree`](super::agree) was asked with, and
/// `agreed` its answer for the same two hellos.
pub fn off(heph: &Hello, plugin: &Hello, features: &[&Feature], agreed: &Agreed) -> Off {
    candidates(heph, plugin, features)
        .into_iter()
        .filter(|(side, name)| !agreed.is_on(*side, name))
        .map(|(side, name)| {
            let reason = why_off((side, name), agreed.number, heph, plugin, features);
            ((side, name.to_owned()), reason)
        })
        .collect()
}
