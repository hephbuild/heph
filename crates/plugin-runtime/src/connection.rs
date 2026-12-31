//! What heph and a loaded plugin have agreed on, for code that reports about the plugin.

use plugin_abi::agree::{self, Hello, OffReason, OnHost, Spoken};
use plugin_abi::feature::{Feature, NO_UPGRADE, Side};
use plugin_abi::protocol::features;

/// The connection to one loaded plugin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginConnection {
    /// Which protocol numbers the two speak.
    pub spoken: Spoken,
    /// The features of both sides that are on, sorted by name.
    pub on: Vec<String>,
    /// The features that are off, sorted by side and name. If there is one, the plugin can do less with
    /// this heph than it could with another.
    pub off: Vec<FeatureOff>,
    /// The abilities that are on and that a component does not implement. This is not a defect of the
    /// connection, and an upgrade does not change it.
    pub not_implemented: Vec<NotImplemented>,
    /// The host that runs the plugin, if the plugin is a guest.
    pub host: Option<OnHost>,
}

/// A feature that is off on a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeatureOff {
    pub name: String,
    /// The side that provides it.
    pub side: Side,
    pub reason: OffReason,
    /// What a user notices of it. `None`: this heph does not know the feature.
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
        host: Option<OnHost>,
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
            host,
        }
    }
}

impl FeatureOff {
    /// The side whose upgrade turns the feature on, `heph` or `plugin`. `None` if no upgrade does.
    /// `on` is the host of a guest. If that host answers for the guest, upgrading the guest does not
    /// help.
    #[must_use]
    pub fn upgrade(&self, on: Option<&OnHost>) -> Option<&'static str> {
        let side = self.reason.upgrade();
        let side = side.filter(|side| *side == Side::Heph || OnHost::answering(on).is_none());
        side.map(Side::word)
    }

    /// The first protocol number at which the two sides differ, if that is why the feature is off.
    #[must_use]
    pub fn differs_at(&self) -> Option<u32> {
        match self.reason {
            OffReason::Differs { at } => Some(at),
            _ => None,
        }
    }

    /// Why the feature is off, what the effect is and what to do, for a line that already names the
    /// feature. `plugin` is how the user sees the plugin, such as `go 0.42.0`. `on` is the host of a
    /// guest.
    #[must_use]
    pub fn said(&self, plugin: &str, on: Option<&OnHost>) -> String {
        let answers = OnHost::answering(on);
        let host = answers.map(OnHost::full);
        let newer = answers.map(|on| format!("install {}", on.newer()));
        // The plugin that implements the plugin's side: the host if it answers for its guests.
        let plugin = host.as_deref().unwrap_or(plugin);
        let (why, help) = match self.reason {
            OffReason::Predates(Side::Heph) => {
                ("this heph predates it".to_owned(), Side::Heph.upgrade())
            }
            OffReason::Predates(Side::Plugin) => (
                format!("{plugin} predates it"),
                newer.as_deref().unwrap_or(Side::Plugin.upgrade()),
            ),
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
                match on {
                    Some(on) => format!("host {:?} does not carry it", on.host),
                    None => "what stands between it and heph does not carry it".to_owned(),
                },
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
    /// The abilities that a component of its kind can have.
    pub abilities: &'static [&'static Feature],
    /// The names of the abilities that it has.
    pub implements: Vec<String>,
}

/// The abilities that are on and that at least one of `components` does not implement.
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
            let said = off.said("go 0.42.0", None);
            (said, off.upgrade(None), off.differs_at())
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
        assert_eq!(
            off.said("go 0.42.0", None),
            "this heph predates it; upgrade heph"
        );
    }

    /// A guest lacks what the host that answers for it lacks, and what its host does not carry.
    #[test]
    fn a_line_about_a_guest_names_its_host() {
        let said = |answers, reason| {
            let on = OnHost {
                host: "a.s".to_owned(),
                plugin: "a".to_owned(),
                version: Some("1.0.0".to_owned()),
                answers,
            };
            let off = off(Side::Plugin, reason);
            (off.said("fmt 0.3.0", Some(&on)), off.upgrade(Some(&on)))
        };
        let effect = "inputs are fetched first";
        let predates = OffReason::Predates(Side::Plugin);
        for (answers, reason, line, upgrade) in [
            (
                true,
                predates,
                format!(
                    "host \"a.s\" of plugin \"a\" predates it: {effect}; install a newer release \
                     of plugin \"a\""
                ),
                None,
            ),
            (
                false,
                predates,
                format!("fmt 0.3.0 predates it: {effect}; install a newer release of the plugin"),
                Some("plugin"),
            ),
            (
                false,
                OffReason::Host,
                format!("host \"a.s\" does not carry it: {effect}; {NO_UPGRADE}"),
                None,
            ),
        ] {
            assert_eq!(said(answers, reason), (line, upgrade));
        }
    }
}
