//! How heph and a plugin agree on what they speak.
//!
//! Each side sends the other a [`Hello`] and computes [`agree`] of the two on
//! its own. There is no third message that settles a difference, so the answer
//! is **frozen**: every build of either side, now and later, has to reach the
//! same one from the same two hellos. `agree.vectors` records what that means;
//! a change that moves one of its answers is a break, whatever the reason.
//!
//! What keeps two builds of different ages in step:
//!
//! - [`agree`] reads its arguments and nothing else, and no answer depends on
//!   the order of a list.
//! - Each side passes its *own* table of features, and the tables of an old
//!   and a new build differ. Only the entries added at or below the agreed
//!   number are ever used, and equal digests at that number mean that both
//!   tables hold the same ones.
//! - What a [`Refusal`] or an [`Agreed`] says comes from the hellos and those
//!   entries alone. Why a feature is off needs the rest of the table, so two
//!   sides may tell that differently, and it is no part of the agreement.
//!
//! The types here are plain data. How a hello becomes bytes, and what odd bytes
//! mean, is in `wire.rs`, and frozen as well.

mod off;
mod offer;
mod refused;
mod show;
mod spoken;
mod switches;
#[cfg(test)]
mod tests;
mod wire;

pub use off::{Off, OffReason, off};
pub use offer::{Connection, Crosses, Host, NoConnection, Offer, Over};
pub use refused::{Entry, Lacking, NotOpened, OnHost, PluginId, Reason, Refused, TargetLacks};
pub use show::shown;
pub use spoken::Spoken;
pub use switches::{BadSwitch, Switch, Switches};
pub(crate) use wire::agreed;

pub use crate::feature::{Class, Fallback, Feature, Side};

use crate::limits::{
    DIGEST_BYTES, HELLO_MAX_BYTES, NAME_MAX_BYTES, NAMES_MAX, REFUSAL_SHOWN_BYTES,
};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

/// What one side says of itself when a connection opens. An absent field is
/// the empty value: 0, or nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Hello {
    /// The lowest number this side speaks, which is its minimum for the other.
    pub min: u32,
    /// The highest number it speaks.
    pub max: u32,
    /// [`DIGEST_BYTES`] for each number from `min` to `max`, in order.
    pub digests: Vec<u8>,
    /// The features this side's build has.
    pub provides: Vec<String>,
    /// The features of the other side it cannot work without.
    pub needs: Vec<String>,
    /// Who is speaking. Shown, never parsed, and no part of the agreement.
    pub software: String,
    /// Why the plugin refuses, in words. The same holds for it.
    pub refusal: String,
}

/// Why a hello is not well formed, and so cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Malformed {
    #[error("a hello of {len} bytes, over the limit of {HELLO_MAX_BYTES}")]
    TooLong { len: usize },
    /// Bytes that [`Hello::decode`] does not take.
    #[error("a hello that cannot be decoded")]
    Undecodable,
    #[error("protocol {min} to {max} is not a range")]
    Range { min: u32, max: u32 },
    #[error("{got} bytes of digests for a range that takes {want}")]
    Digests { got: usize, want: u64 },
    #[error("{count} names in `{list}`, over the limit of {NAMES_MAX}")]
    TooManyNames { list: &'static str, count: usize },
    #[error(
        "\"{}\" in `{list}` is not the name of a feature",
        shown(name, NAME_MAX_BYTES)
    )]
    BadName { list: &'static str, name: String },
    #[error("\"{name}\" is in `{list}` twice")]
    DoubleName { list: &'static str, name: String },
}

/// Refuses an encoded hello that is too long, before anything decodes or copies
/// it. [`Hello::decode`] refuses one as well.
pub fn check_hello_len(len: usize) -> Result<(), Malformed> {
    if len > HELLO_MAX_BYTES {
        return Err(Malformed::TooLong { len });
    }
    Ok(())
}

/// Whether `name` is spelled as the name of a feature:
/// `[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)*`, in at most [`NAME_MAX_BYTES`].
#[must_use]
pub fn is_feature_name(name: &str) -> bool {
    name.len() <= NAME_MAX_BYTES
        && name.split('.').all(|part| {
            let mut bytes = part.bytes();
            bytes.next().is_some_and(|b| b.is_ascii_lowercase())
                && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// Whether one list of names is well formed: not too long, and each name spelled
/// as a feature's and there once. Of several bad names it reports the first by
/// bytes, so that the order of the list does not reach the answer.
pub(crate) fn check_names<S: AsRef<str>>(list: &'static str, names: &[S]) -> Result<(), Malformed> {
    if names.len() > NAMES_MAX {
        let count = names.len();
        return Err(Malformed::TooManyNames { list, count });
    }
    let bad = names
        .iter()
        .map(AsRef::as_ref)
        .filter(|n| !is_feature_name(n));
    if let Some(name) = bad.min() {
        let name = name.to_owned();
        return Err(Malformed::BadName { list, name });
    }
    let mut seen = BTreeSet::new();
    let double = names.iter().map(AsRef::as_ref).filter(|n| !seen.insert(*n));
    if let Some(name) = double.min() {
        let name = name.to_owned();
        return Err(Malformed::DoubleName { list, name });
    }
    Ok(())
}

impl Hello {
    /// Whether this hello is well formed. Any value is accepted, or refused with
    /// the [`Malformed`] that says why.
    pub fn check(&self) -> Result<(), Malformed> {
        let Hello { min, max, .. } = *self;
        if min == 0 || min > max {
            return Err(Malformed::Range { min, max });
        }
        let want = (u64::from(max) - u64::from(min) + 1) * DIGEST_BYTES as u64;
        if self.digests.len() as u64 != want {
            let got = self.digests.len();
            return Err(Malformed::Digests { got, want });
        }
        check_names("provides", &self.provides)?;
        check_names("needs", &self.needs)
    }

    /// The digest this side gives for `number`, if it speaks it.
    pub(crate) fn digest(&self, number: u32) -> Option<&[u8; DIGEST_BYTES]> {
        let at = usize::try_from(number.checked_sub(self.min)?).ok()?;
        self.digests.as_chunks().0.get(at)
    }
}

/// What two sides agreed on. Both compute the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agreed {
    number: u32,
    heph: BTreeSet<String>,
    plugin: BTreeSet<String>,
}

impl Agreed {
    /// The protocol number in use.
    #[must_use]
    pub fn number(&self) -> u32 {
        self.number
    }

    /// The features of `side` that are on, sorted by bytes.
    #[must_use]
    pub fn on(&self, side: Side) -> &BTreeSet<String> {
        match side {
            Side::Heph => &self.heph,
            Side::Plugin => &self.plugin,
        }
    }

    #[must_use]
    pub fn is_on(&self, side: Side, name: &str) -> bool {
        self.on(side).contains(name)
    }

    /// The agreed text (frozen): `protocol <P>`, then `> <name>` for each
    /// feature of heph that is on and `< <name>` for each of the plugin's.
    /// The lines after the first are sorted by their bytes, so the plugin's
    /// come first. Each ends in LF.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = format!("protocol {}\n", self.number);
        for (mark, names) in [("< ", &self.plugin), ("> ", &self.heph)] {
            for name in names {
                text.push_str(mark);
                text.push_str(name);
                text.push('\n');
            }
        }
        text
    }

    /// What `create` carries both ways (frozen): the first 16 bytes of the
    /// SHA-256 of [`Self::text`].
    #[must_use]
    pub fn digest(&self) -> [u8; 16] {
        let full: [u8; 32] = Sha256::digest(self.text().as_bytes()).into();
        let mut first = [0; 16];
        first.copy_from_slice(full.split_at(16).0);
        first
    }
}

/// Why no protocol number can be picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoNumber {
    /// All the plugin's numbers are above heph's.
    PluginTooNew { needs: u32, speaks: u32 },
    /// All the plugin's numbers are below heph's.
    PluginTooOld { speaks: u32, needs: u32 },
    /// They speak some of the same numbers, and define each differently.
    NothingShared,
}

/// Why there is no connection. Both sides compute the same value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// One hello is not well formed, or both are not.
    Malformed {
        heph: Option<Malformed>,
        plugin: Option<Malformed>,
    },
    /// There is no number that both sides speak with equal digests.
    NoNumber(NoNumber),
    /// Names in a `needs` that are not a feature of the other side that is on.
    /// Each list is sorted by bytes; one of them may be empty.
    Unmet {
        /// What the plugin needs and heph does not have on.
        of_heph: Vec<String>,
        /// What heph needs and the plugin does not have on.
        of_plugin: Vec<String>,
    },
}

impl Refusal {
    /// The number of the rule that refused, as `agree.vectors` records it:
    ///
    /// 1. Both hellos are well formed.
    /// 2. The number is the highest one that both sides speak with equal digests.
    /// 3. A feature is on if its side lists it and it was there at that number.
    ///    This rule never refuses.
    /// 4. Every feature that a side needs is one of the other side's that is on.
    ///
    /// The rules are tried in order, so where several would refuse it is the
    /// first.
    #[must_use]
    pub fn rule(&self) -> u8 {
        match self {
            Refusal::Malformed { .. } => 1,
            Refusal::NoNumber(_) => 2,
            Refusal::Unmet { .. } => 4,
        }
    }
}

/// Whether two ranges of numbers miss each other, and which way. Each is
/// `(min, max)` with `min <= max`. heph asks it of a manifest's range too,
/// before it downloads the library.
pub fn check_ranges(heph: (u32, u32), plugin: (u32, u32)) -> Result<(), NoNumber> {
    if plugin.0 > heph.1 {
        let (needs, speaks) = (plugin.0, heph.1);
        return Err(NoNumber::PluginTooNew { needs, speaks });
    }
    if heph.0 > plugin.1 {
        let (speaks, needs) = (plugin.1, heph.0);
        return Err(NoNumber::PluginTooOld { speaks, needs });
    }
    Ok(())
}

/// The highest number that both speak and define the same way. A digest
/// covers every number before its own, so nothing below it needs a look.
fn pick(heph: &Hello, plugin: &Hello) -> Result<u32, NoNumber> {
    check_ranges((heph.min, heph.max), (plugin.min, plugin.max))?;
    (heph.min.max(plugin.min)..=heph.max.min(plugin.max))
        .rev()
        .find(|&number| heph.digest(number) == plugin.digest(number))
        .ok_or(NoNumber::NothingShared)
}

/// The features of `side` that are on: `hello` lists them, and they were there
/// at `number`. Whatever else the list has is off.
fn on(side: Side, number: u32, hello: &Hello, features: &[&Feature]) -> BTreeSet<String> {
    let listed: BTreeSet<&str> = hello.provides.iter().map(String::as_str).collect();
    features
        .iter()
        .filter(|f| f.side == side && f.since <= number && listed.contains(f.name))
        .map(|f| f.name.to_owned())
        .collect()
}

/// The number and what is on. It checks the hellos, but not whether each side
/// has what it needs.
fn meet(heph: &Hello, plugin: &Hello, features: &[&Feature]) -> Result<Agreed, Refusal> {
    let malformed = (heph.check().err(), plugin.check().err());
    if let (heph, plugin) = malformed
        && (heph.is_some() || plugin.is_some())
    {
        return Err(Refusal::Malformed { heph, plugin });
    }
    let number = pick(heph, plugin).map_err(Refusal::NoNumber)?;
    Ok(Agreed {
        number,
        heph: on(Side::Heph, number, heph, features),
        plugin: on(Side::Plugin, number, plugin, features),
    })
}

/// What heph and a plugin agree on, from their two hellos (frozen).
///
/// `features` is the caller's own table, as the generated code has it, complete
/// up to the highest number its own hello gives. The result is the same
/// whichever side asks; see the module docs.
pub fn agree(heph: &Hello, plugin: &Hello, features: &[&Feature]) -> Result<Agreed, Refusal> {
    let agreed = meet(heph, plugin, features)?;
    let unmet = |needs: &[String], on: &BTreeSet<String>| {
        let mut unmet: Vec<String> = needs.iter().filter(|n| !on.contains(*n)).cloned().collect();
        unmet.sort_unstable();
        unmet
    };
    let of_heph = unmet(&plugin.needs, &agreed.heph);
    let of_plugin = unmet(&heph.needs, &agreed.plugin);
    if of_heph.is_empty() && of_plugin.is_empty() {
        Ok(agreed)
    } else {
        Err(Refusal::Unmet { of_heph, of_plugin })
    }
}
