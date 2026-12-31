//! Features, and which of them a connection has.
//!
//! The generator writes one `static` [`Feature`] for each feature of the protocol, and the list of
//! them. The handshake uses that list to settle which features are on. A session fills a
//! [`Features`] once, from what the two sides agreed on. Every message and every op then asks it.

use crate::agree::Switch;
use std::cmp::Ordering;
use std::sync::Arc;

/// One end of a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Side {
    Heph,
    Plugin,
}

impl Side {
    #[must_use]
    pub fn other(self) -> Self {
        match self {
            Side::Heph => Side::Plugin,
            Side::Plugin => Side::Heph,
        }
    }

    /// The word the schema, `--json` and the vectors use.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Side::Heph => "heph",
            Side::Plugin => "plugin",
        }
    }

    /// What a user does about a feature that this side is too old for. It is the end of a sentence.
    #[must_use]
    pub fn upgrade(self) -> &'static str {
        match self {
            Side::Heph => "upgrade heph",
            Side::Plugin => "install a newer release of the plugin",
        }
    }
}

/// The same as [`Side::upgrade`], for a feature that both sides have and nothing between them
/// carries.
pub const NO_UPGRADE: &str = "an upgrade of heph or of the plugin does not help";

/// What the side that would send or call does where the feature is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fallback {
    /// It leaves the element out.
    Drop,
    /// It answers a reply that is written down in the schema, and nothing crosses.
    Default,
    /// That one use fails, with [`Absent`].
    Refuse,
    /// The feature has no element. Both sides keep the convention that holds without it.
    Marker,
}

impl Fallback {
    pub const ALL: [Self; 4] = [
        Fallback::Drop,
        Fallback::Default,
        Fallback::Refuse,
        Fallback::Marker,
    ];

    /// The word the schema uses (frozen).
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Fallback::Drop => "drop",
            Fallback::Default => "default",
            Fallback::Refuse => "refuse",
            Fallback::Marker => "marker",
        }
    }
}

/// What a relay has to do with a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Class {
    /// Nothing: it works over every link.
    Always,
    /// A kind of component, which the relay has to know how to host.
    Kind,
    /// It needs something of the link: a C function, a frame of its own, one
    /// process or file system on both sides.
    Link,
    /// The side that provides it takes more than the limits of protocol number 1
    /// allow, so a relay has to take that much too.
    RaisedLimit,
    /// A convention outside the messages, which a relay must never stop.
    Marker,
}

impl Class {
    pub const ALL: [Self; 5] = [
        Class::Always,
        Class::Kind,
        Class::Link,
        Class::RaisedLimit,
        Class::Marker,
    ];
}

/// One feature of the protocol, as this build knows it. A name belongs to one feature of one side.
///
/// [`agree`](crate::agree::agree) reads only `name`, `since` and `side`. The other fields may differ
/// between two builds that agree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Feature {
    /// Its place in the generated list of all features. It holds for this build only, and never
    /// crosses.
    pub index: usize,
    pub name: &'static str,
    /// The protocol number that added it.
    pub since: u32,
    /// The side that provides it.
    pub side: Side,
    /// Whether it is an ability. An ability is on or off for each component, not only for the
    /// connection as a whole.
    pub component: bool,
    /// It holds for this build only, like `index`.
    pub class: Class,
    pub fallback: Fallback,
    /// What a user reads about its absence.
    pub effect: &'static str,
}

/// Why a feature is off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The side that would provide it was built before it.
    Predates,
    /// The side that would provide it has it, and the other one was built before it.
    OtherPredates,
    /// Both sides speak the number that has it, but they define that number, or one below it,
    /// differently: they are from two source trees. [`OffReason`](crate::agree::OffReason) says which
    /// number it is. This type does not, because every handle keeps a `Why` for each ability, in a
    /// byte.
    Differs,
    /// An environment variable of heph's turns it off.
    Switch(Switch),
    /// The plugin speaks the number that has it, and was built without it.
    LeftOut,
    /// What stands between the two sides has no way to carry it.
    HostCannotCarry,
    /// The connection has it, and this component does not implement it.
    NotImplemented,
}

/// The answer of a use that is refused because its feature is off.
///
/// It does not implement [`std::error::Error`], so a `?` cannot turn it into an `anyhow` error. The
/// caller of such an op has to say what happens without the feature.
///
/// ```compile_fail,E0277
/// # use plugin_abi::feature::Absent;
/// fn open() -> Result<u32, Absent> { Ok(1) }
/// fn wrong() -> anyhow::Result<u32> { Ok(open()?) }
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Absent {
    pub feature: &'static Feature,
    pub why: Why,
}

impl std::fmt::Display for Absent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Feature {
            name, effect, side, ..
        } = self.feature;
        let older = |f: &mut std::fmt::Formatter<'_>, side: Side| {
            let who = match side {
                Side::Heph => "this heph",
                Side::Plugin => "the plugin",
            };
            let upgrade = side.upgrade();
            write!(f, "{who} is older than `{name}`: {effect}; {upgrade}")
        };
        match self.why {
            Why::Predates => older(f, *side),
            Why::OtherPredates => older(f, side.other()),
            Why::Differs => write!(
                f,
                "this heph and the plugin were built from different source trees, which turns off \
                 `{name}`: {effect}; build both from one commit, or use a released plugin"
            ),
            Why::Switch(switch) => {
                let var = switch.var();
                write!(
                    f,
                    "the environment variable {var} turns off `{name}`: {effect}; unset it"
                )
            }
            Why::LeftOut => {
                let upgrade = Side::Plugin.upgrade();
                write!(
                    f,
                    "the plugin was built without `{name}`: {effect}; {upgrade}"
                )
            }
            Why::HostCannotCarry => write!(
                f,
                "the plugin's connection cannot carry `{name}`: {effect}; {NO_UPGRADE}"
            ),
            Why::NotImplemented => write!(
                f,
                "the plugin does not implement `{name}`: {effect}; its author has to add it"
            ),
        }
    }
}

/// An error in a component's list of abilities. It makes the whole list unusable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BadAbility {
    /// As it was listed.
    pub name: String,
    pub fault: Fault,
}

/// What is wrong with an ability that a component lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Twice,
    /// It comes after one that is greater by its bytes. The check is here from the first version,
    /// because a check that is added later would refuse plugins that already exist.
    Unsorted,
    /// No feature of that name is known.
    Unknown,
    /// The feature is not an ability of this kind of component.
    Foreign,
    /// The connection does not have it, so the component had to leave it out.
    Off(Why),
    /// It is listed, and the component's declaration says nothing about it.
    NoDetails,
    /// The component's declaration has details of it, and it is not listed.
    Unlisted,
}

impl std::error::Error for BadAbility {}

impl std::fmt::Display for BadAbility {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { name, fault } = self;
        match fault {
            Fault::Twice => write!(f, "the ability {name:?} is listed twice"),
            Fault::Unsorted => write!(f, "the ability {name:?} is not listed in its order"),
            Fault::Unknown => write!(f, "there is no ability {name:?}"),
            Fault::Foreign => write!(f, "{name:?} is no ability of this kind of component"),
            Fault::Off(why) => {
                write!(f, "the ability {name:?} is off on this connection: ")?;
                match why {
                    Why::Predates => write!(f, "the plugin said that it is older"),
                    Why::OtherPredates => write!(f, "this heph is older"),
                    Why::Differs => write!(
                        f,
                        "this heph and the plugin were built from different source trees"
                    ),
                    Why::Switch(switch) => write!(f, "{} turns it off", switch.var()),
                    Why::LeftOut => write!(f, "the plugin said that it was built without it"),
                    Why::HostCannotCarry => write!(f, "the connection cannot carry it"),
                    Why::NotImplemented => write!(f, "the plugin does not implement it"),
                }
            }
            Fault::NoDetails => write!(f, "the ability {name:?} is listed without its details"),
            Fault::Unlisted => write!(
                f,
                "the details of the ability {name:?} are there, and it is not listed"
            ),
        }
    }
}

/// Which features are on, for a connection or for one component of it. Asking costs one load.
#[derive(Debug, Clone)]
pub struct Features {
    all: &'static [&'static Feature],
    /// Indexed by [`Feature::index`]. `None` means that the feature is on.
    off: Arc<[Option<Why>]>,
}

impl Features {
    /// `all` is the generated list. `off` says why a feature is off, or `None` if it is on.
    pub fn new(
        all: &'static [&'static Feature],
        off: impl Fn(&'static Feature) -> Option<Why>,
    ) -> Self {
        let off = all.iter().map(|feature| off(feature)).collect();
        Self { all, off }
    }

    /// The features for one component of the other side. An ability that it does not list is off.
    ///
    /// `abilities` is the generated list of the abilities of its kind. `implements` is the list as it
    /// arrived, which has to be sorted by bytes. If anything in that list is wrong, the component must
    /// not be used at all.
    pub fn of_component(
        &self,
        abilities: &[&'static Feature],
        implements: impl IntoIterator<Item = impl AsRef<str>>,
    ) -> Result<Self, BadAbility> {
        let mut off = self.without_abilities();
        let mut last = None;
        for name in implements {
            let name = name.as_ref();
            let bad = |fault| BadAbility {
                name: name.to_owned(),
                fault,
            };
            let Some(ability) = abilities.iter().find(|ability| ability.name == name) else {
                let known = self.all.iter().any(|feature| feature.name == name);
                return Err(bad(if known {
                    Fault::Foreign
                } else {
                    Fault::Unknown
                }));
            };
            if let Some(why) = self.why_off(ability) {
                return Err(bad(Fault::Off(why)));
            }
            match last.replace(ability.name).cmp(&Some(ability.name)) {
                Ordering::Less => {}
                Ordering::Equal => return Err(bad(Fault::Twice)),
                Ordering::Greater => return Err(bad(Fault::Unsorted)),
            }
            if let Some(off) = off.get_mut(ability.index) {
                *off = None;
            }
        }
        Ok(Self {
            all: self.all,
            off: off.into(),
        })
    }

    /// The features for one component of this side, which has the abilities `on`. Each of them is on
    /// if the connection has it.
    pub(crate) fn with_abilities(&self, on: impl Iterator<Item = &'static Feature>) -> Self {
        let mut off = self.without_abilities();
        for ability in on {
            if let Some(off) = off.get_mut(ability.index) {
                *off = self.why_off(ability);
            }
        }
        Self {
            all: self.all,
            off: off.into(),
        }
    }

    /// The `off` list of a component that has no ability.
    fn without_abilities(&self) -> Vec<Option<Why>> {
        let each = self.all.iter().map(|feature| {
            self.why_off(feature)
                .or(feature.component.then_some(Why::NotImplemented))
        });
        each.collect()
    }

    /// Why each of them is off, for a handle to keep.
    #[doc(hidden)]
    pub fn why_each<const N: usize>(&self, features: &[&'static Feature; N]) -> [Option<Why>; N] {
        features.map(|feature| self.why_off(feature))
    }

    fn why_off(&self, feature: &Feature) -> Option<Why> {
        // A feature that is not in the list cannot have been agreed on.
        self.off
            .get(feature.index)
            .copied()
            .unwrap_or(Some(Why::Predates))
    }

    pub fn has(&self, feature: &Feature) -> bool {
        self.why_off(feature).is_none()
    }

    /// Why the feature cannot be used, or `None` when it can.
    pub fn absent(&self, feature: &'static Feature) -> Option<Absent> {
        self.why_off(feature).map(|why| Absent { feature, why })
    }
}
