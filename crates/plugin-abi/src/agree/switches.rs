//! `HEPH_PROTOCOL_MAX` and `HEPH_PROTOCOL_WITHOUT`: heph says less in its
//! hello, so that a plugin's author can run it as an older heph would see it.
//!
//! The values come in as arguments; reading the environment is the caller's.

use super::{DIGEST_BYTES, Feature, Hello, Side, shown};
use std::collections::BTreeSet;
use std::ffi::OsStr;

/// One of the two variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Switch {
    Max,
    Without,
}

impl Switch {
    /// The name of the variable (frozen).
    #[must_use]
    pub fn var(self) -> &'static str {
        match self {
            Switch::Max => "HEPH_PROTOCOL_MAX",
            Switch::Without => "HEPH_PROTOCOL_WITHOUT",
        }
    }
}

/// What the variables ask for. The default asks for nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Switches {
    max: Option<u32>,
    without: BTreeSet<String>,
    #[cfg(feature = "test-support")]
    min: Option<u32>,
}

/// How much of a value is shown back.
const VALUE_SHOWN_BYTES: usize = 128;

/// A value heph does not start with. Ignoring it would let an author believe
/// that a plugin was tried against an older heph.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BadSwitch {
    #[error(
        "{} is \"{}\", which is not a protocol number this heph speaks. Use one from {min} to {max}.",
        Switch::Max.var(), shown(value, VALUE_SHOWN_BYTES)
    )]
    Max { value: String, min: u32, max: u32 },
    #[error(
        "{} is \"{}\", which has an empty name in it. Put one comma between two names, or unset it. \
         This heph provides: {}.",
        Switch::Without.var(), shown(value, VALUE_SHOWN_BYTES), provides.join(", ")
    )]
    EmptyName {
        value: String,
        provides: Vec<String>,
    },
    #[error(
        "{} names \"{}\", which is not a feature this heph provides. It provides: {}.",
        Switch::Without.var(), shown(name, VALUE_SHOWN_BYTES), provides.join(", ")
    )]
    UnknownName { name: String, provides: Vec<String> },
    #[error("{} names \"{name}\" twice.", Switch::Without.var())]
    DoubleName { name: String },
}

/// A number as we write one: digits only, no sign, no leading zero.
fn number(text: &str) -> Option<u32> {
    let plain = !text.starts_with('0') && text.bytes().all(|b| b.is_ascii_digit());
    text.parse().ok().filter(|_| plain)
}

impl Switches {
    /// Reads the values of the two variables, `None` where one is not set.
    /// `full` is what heph says without them.
    pub fn parse(
        max: Option<&OsStr>,
        without: Option<&OsStr>,
        full: &Hello,
    ) -> Result<Self, BadSwitch> {
        let mut switches = Switches::default();
        if let Some(value) = max {
            let value = value.to_string_lossy();
            let spoken = number(&value).filter(|n| (full.min..=full.max).contains(n));
            switches.max = Some(spoken.ok_or_else(|| BadSwitch::Max {
                value: value.into_owned(),
                min: full.min,
                max: full.max,
            })?);
        }
        if let Some(value) = without {
            let value = value.to_string_lossy();
            let provides = || {
                let mut provides = full.provides.clone();
                provides.sort_unstable();
                provides
            };
            for name in value.split(',') {
                let name = name.to_owned();
                if name.is_empty() {
                    return Err(BadSwitch::EmptyName {
                        value: value.into_owned(),
                        provides: provides(),
                    });
                }
                if !full.provides.contains(&name) {
                    let provides = provides();
                    return Err(BadSwitch::UnknownName { name, provides });
                }
                if switches.without.contains(&name) {
                    return Err(BadSwitch::DoubleName { name });
                }
                switches.without.insert(name);
            }
        }
        Ok(switches)
    }

    /// For tests: a heph that speaks no number below `min`, as one will once heph's own lowest number
    /// goes up. No variable asks for it.
    #[cfg(feature = "test-support")]
    #[must_use]
    pub fn needing(self, min: u32) -> Self {
        let min = Some(min);
        Self { min, ..self }
    }

    /// What heph says with them: the hello of a build that ends at the lower
    /// number, less the features taken out by name.
    #[must_use]
    pub fn apply(&self, full: &Hello, features: &[&Feature]) -> Hello {
        let mut hello = full.clone();
        #[cfg(feature = "test-support")]
        if let Some(min) = self.min {
            let below = min.saturating_sub(full.min) as usize;
            let gone = below.saturating_mul(DIGEST_BYTES).min(hello.digests.len());
            hello.digests.drain(..gone);
            hello.min = min;
        }
        if let Some(max) = self.max {
            let there = |side: Side, name: &String| {
                let mut known = features.iter().filter(|f| f.side == side);
                known.all(|f| f.name != name.as_str() || f.since <= max)
            };
            hello.max = max;
            let above = full.max.saturating_sub(max) as usize;
            let kept = hello.digests.len();
            let kept = kept.saturating_sub(above.saturating_mul(DIGEST_BYTES));
            hello.digests.truncate(kept);
            hello.provides.retain(|name| there(Side::Heph, name));
            hello.needs.retain(|name| there(Side::Plugin, name));
        }
        hello.provides.retain(|name| !self.without.contains(name));
        hello
    }

    /// The variable that turned off `name`, a feature that is on without them.
    pub(super) fn that_turned_off(&self, name: &str) -> Switch {
        if self.without.contains(name) {
            Switch::Without
        } else {
            Switch::Max
        }
    }

    /// What heph warns with while one is set.
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        let mut warnings = Vec::new();
        if let Some(max) = self.max {
            let var = Switch::Max.var();
            warnings.push(format!(
                "{var} is set: plugins see a heph that speaks protocol up to {max}."
            ));
        }
        if !self.without.is_empty() {
            let var = Switch::Without.var();
            let names = super::show::quoted_list(self.without.iter());
            warnings.push(format!("{var} is set: plugins see a heph without {names}."));
        }
        warnings
    }
}
