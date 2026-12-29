//! Why heph can use no component of a kind.

use plugin_abi::agree::{Connection, OffReason};
use plugin_abi::feature::{Class, Feature, NO_UPGRADE, Side};
use plugin_abi::protocol::features;

/// Why nobody can use a component of `kind` that this plugin may have, for whoever names one. It says
/// which side lacks the kind, and what to do about it: the plugin says the same of heph in the log, and
/// only where it has one.
#[must_use]
pub fn why_off(kind: &Feature, why: OffReason) -> String {
    let Feature { name, effect, .. } = kind;
    let (why, help) = match why {
        OffReason::Predates(Side::Heph) => (
            format!("this heph does not have `{name}`"),
            Side::Heph.upgrade(),
        ),
        OffReason::Predates(Side::Plugin) | OffReason::LeftOut => (
            format!("the plugin was built without `{name}`"),
            Side::Plugin.upgrade(),
        ),
        OffReason::Differs { .. } | OffReason::Undefined => (
            format!("this heph and the plugin do not mean the same by `{name}`"),
            "build both from one commit, or use a released plugin",
        ),
        OffReason::Host => (
            format!("the plugin's connection cannot carry `{name}`"),
            NO_UPGRADE,
        ),
        OffReason::Switch(switch) => (format!("{} holds `{name}` back", switch.var()), "unset it"),
    };
    format!("{why}: {effect}; {help}")
}

/// The kinds of which heph has no component on this connection, and why. A plugin leaves out what it
/// has of them, so heph does not know whether there was one.
pub(crate) fn off(agreement: &Connection) -> Vec<(&'static Feature, OffReason)> {
    let kinds = features::ALL.iter().filter(|f| f.class == Class::Kind);
    let why = |kind: &&'static Feature| {
        let why = agreement.off().get(&(kind.side, kind.name.to_owned()));
        why.map(|why| (*kind, *why))
    };
    kinds.filter_map(why).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_abi::agree::Switch;

    #[test]
    fn it_is_said_which_side_lacks_a_kind() {
        for (why, said, help) in [
            (
                OffReason::Predates(Side::Heph),
                "this heph does not have `hook`",
                "upgrade heph",
            ),
            (
                OffReason::Predates(Side::Plugin),
                "the plugin was built without `hook`",
                "install a newer release of the plugin",
            ),
            (
                OffReason::LeftOut,
                "the plugin was built without `hook`",
                "install a newer release of the plugin",
            ),
            (
                OffReason::Differs { at: 1 },
                "this heph and the plugin do not mean the same by `hook`",
                "build both from one commit, or use a released plugin",
            ),
            (
                OffReason::Host,
                "the plugin's connection cannot carry `hook`",
                "an upgrade of heph or of the plugin does not help",
            ),
            (
                OffReason::Switch(Switch::Max),
                "HEPH_PROTOCOL_MAX holds `hook` back",
                "unset it",
            ),
        ] {
            assert_eq!(
                why_off(&features::HOOK, why),
                format!("{said}: a plugin's hooks are not told what a build does; {help}")
            );
        }
    }
}
