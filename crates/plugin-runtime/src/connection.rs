//! What heph and a loaded plugin have between them, for whoever asks about the plugin.

use plugin_abi::agree::{self, Hello, OffReason, Spoken};
use plugin_abi::feature::{Feature, NO_UPGRADE, Side};
use plugin_abi::protocol::features;

/// The connection to one loaded plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConnection {
    /// Which protocol numbers the two speak.
    pub spoken: Spoken,
    /// The features of both sides that are on, sorted by name.
    pub on: Vec<String>,
    /// Those that are off, sorted by side and name. While there is one, the plugin can do less with this
    /// heph than it could.
    pub off: Vec<FeatureOff>,
    /// The abilities that are on and that a component does without. An upgrade does not change that, so
    /// the plugin is none the worse for it.
    pub not_implemented: Vec<NotImplemented>,
}

/// A feature that is off on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureOff {
    pub name: String,
    /// The side that provides it.
    pub side: Side,
    pub reason: OffReason,
    /// What a user notices of it. `None`: this heph has never heard of the feature.
    pub effect: Option<&'static str>,
}

/// An ability that some components do not implement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotImplemented {
    pub feature: &'static Feature,
    /// Their full names, in the plugin's order.
    pub components: Vec<String>,
}

impl PluginConnection {
    pub(crate) fn new(
        heph: &Hello,
        plugin: &Hello,
        agreement: &agree::Connection,
        not_implemented: Vec<NotImplemented>,
    ) -> Self {
        let on = [Side::Heph, Side::Plugin].into_iter().flat_map(|side| {
            let on = agreement.agreed().on(side).iter();
            on.filter(move |name| agreement.usable(side, name)).cloned()
        });
        let mut on: Vec<String> = on.collect();
        on.sort_unstable();
        let off = agreement.off().iter().map(|((side, name), reason)| {
            let known = features::ALL.iter().find(|f| f.name == name);
            FeatureOff {
                name: name.clone(),
                side: *side,
                reason: *reason,
                effect: known.map(|f| f.effect),
            }
        });
        Self {
            spoken: Spoken::on(agreement, heph, plugin),
            on,
            off: off.collect(),
            not_implemented,
        }
    }
}

impl FeatureOff {
    /// The side whose upgrade turns it on, `heph` or `plugin`, if that is what it takes.
    #[must_use]
    pub fn upgrade(&self) -> Option<&'static str> {
        self.reason.upgrade().map(Side::word)
    }

    /// The protocol number from which on the two sides are not the same.
    #[must_use]
    pub fn differs_at(&self) -> Option<u32> {
        match self.reason {
            OffReason::Differs { at } => Some(at),
            _ => None,
        }
    }

    /// Why it is off, what comes of it and what to do, for a line that has its name already. `plugin`
    /// is what the user reads of the plugin, `go 0.42.0`.
    #[must_use]
    pub fn said(&self, plugin: &str) -> String {
        let (why, help) = match self.reason {
            OffReason::Predates(Side::Heph) => {
                ("this heph predates it".to_owned(), Side::Heph.upgrade())
            }
            OffReason::Predates(Side::Plugin) => {
                (format!("{plugin} predates it"), Side::Plugin.upgrade())
            }
            OffReason::Differs { at } => (
                format!("{plugin} and this heph differ at protocol {at}"),
                "build both from one commit, or use a released plugin",
            ),
            OffReason::LeftOut => (
                format!("{} was built without it", self.provider(plugin)),
                "only its authors can change that",
            ),
            OffReason::Undefined => (
                format!(
                    "{} names it, and no protocol it speaks has it",
                    self.provider(plugin)
                ),
                "only its authors can change that",
            ),
            OffReason::Host => (
                "what stands between it and heph does not carry it".to_owned(),
                NO_UPGRADE,
            ),
            OffReason::Switch(switch) => (format!("{} holds it back", switch.var()), "unset it"),
        };
        match self.effect {
            Some(effect) => format!("{why}: {effect}; {help}"),
            None => format!("{why}; {help}"),
        }
    }

    fn provider<'a>(&self, plugin: &'a str) -> &'a str {
        match self.side {
            Side::Heph => "this heph",
            Side::Plugin => plugin,
        }
    }
}

/// What a component says of its abilities.
pub(crate) struct Implements {
    /// Its full name.
    pub component: String,
    /// What one of its kind can have.
    pub abilities: &'static [&'static Feature],
    /// The names of those that it has.
    pub implements: Vec<String>,
}

/// The abilities that are on and that one of `components` does without.
pub(crate) fn not_implemented(
    agreement: &agree::Connection,
    components: &[Implements],
) -> Vec<NotImplemented> {
    let mut all: Vec<NotImplemented> = Vec::new();
    for Implements {
        component,
        abilities,
        implements,
    } in components
    {
        for ability in *abilities {
            let on = agreement.usable(ability.side, ability.name);
            if !on || implements.iter().any(|name| name == ability.name) {
                continue;
            }
            match all.iter_mut().find(|n| n.feature == *ability) {
                Some(known) => known.components.push(component.clone()),
                None => all.push(NotImplemented {
                    feature: ability,
                    components: vec![component.clone()],
                }),
            }
        }
    }
    all.sort_unstable_by_key(|n| n.feature.name);
    all
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_abi::agree::Switch;

    fn off(side: Side, reason: OffReason) -> FeatureOff {
        FeatureOff {
            name: "driver.preflight".to_owned(),
            side,
            reason,
            effect: Some("inputs are fetched first"),
        }
    }

    #[test]
    fn a_line_names_the_side_that_lacks_it_and_what_to_do() {
        let at = |side, reason| {
            let off = off(side, reason);
            (off.said("go 0.42.0"), off.upgrade(), off.differs_at())
        };
        let line = |text: &str| text.to_owned();
        assert_eq!(
            at(Side::Plugin, OffReason::Predates(Side::Plugin)),
            (
                line(
                    "go 0.42.0 predates it: inputs are fetched first; install a newer release of \
                     the plugin"
                ),
                Some("plugin"),
                None
            )
        );
        assert_eq!(
            at(Side::Plugin, OffReason::Predates(Side::Heph)),
            (
                line("this heph predates it: inputs are fetched first; upgrade heph"),
                Some("heph"),
                None
            )
        );
        assert_eq!(
            at(Side::Heph, OffReason::Differs { at: 14 }),
            (
                line(
                    "go 0.42.0 and this heph differ at protocol 14: inputs are fetched first; \
                     build both from one commit, or use a released plugin"
                ),
                None,
                Some(14)
            )
        );
        assert_eq!(
            at(Side::Plugin, OffReason::Switch(Switch::Without)).0,
            "HEPH_PROTOCOL_WITHOUT holds it back: inputs are fetched first; unset it"
        );
        for (side, who) in [(Side::Heph, "this heph"), (Side::Plugin, "go 0.42.0")] {
            let (said, upgrade, _) = at(side, OffReason::LeftOut);
            assert!(
                said.starts_with(&format!("{who} was built without it")),
                "{said}"
            );
            assert_eq!(upgrade, None);
        }
    }

    #[test]
    fn a_feature_heph_never_heard_of_has_no_effect_to_tell() {
        let off = FeatureOff {
            effect: None,
            ..off(Side::Plugin, OffReason::Predates(Side::Heph))
        };
        assert_eq!(off.said("go 0.42.0"), "this heph predates it; upgrade heph");
    }
}
