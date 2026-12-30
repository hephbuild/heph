//! Why heph can use no component of a kind.

use plugin_abi::agree::{Connection, OffReason, OnHost};
use plugin_abi::feature::{Class, Feature, NO_UPGRADE, Side};
use plugin_abi::protocol::features;

/// Why nobody can use a component of `kind` that this plugin may have, for whoever names one. It says
/// which side lacks the kind, and what to do about it: the plugin says the same of heph in the log, and
/// only where it has one.
#[must_use]
pub fn why_off(kind: &Feature, why: OffReason) -> String {
    why_off_on(None, kind, why)
}

/// [`why_off`], of a guest on this host if there is one.
#[must_use]
pub fn why_off_on(on: Option<&OnHost>, kind: &Feature, why: OffReason) -> String {
    let Feature { name, effect, .. } = kind;
    let host = on.map(OnHost::full);
    // Who has the plugin's side of it.
    let answers = OnHost::answering(on);
    let theirs = match (&host, answers) {
        (Some(host), Some(_)) => host.as_str(),
        _ => "the plugin",
    };
    let (why, help) = match why {
        OffReason::Predates(Side::Heph) => (
            format!("this heph does not have `{name}`"),
            Side::Heph.upgrade().to_owned(),
        ),
        OffReason::Predates(Side::Plugin) | OffReason::LeftOut => (
            format!("{theirs} was built without `{name}`"),
            match answers {
                Some(on) => format!("install {}", on.newer()),
                None => Side::Plugin.upgrade().to_owned(),
            },
        ),
        OffReason::Differs { .. } | OffReason::Undefined => (
            format!("this heph and {theirs} do not mean the same by `{name}`"),
            "build both from one commit, or use a released plugin".to_owned(),
        ),
        OffReason::Host => (
            match &host {
                Some(host) => format!("{host} does not carry `{name}`"),
                None => format!("the plugin's connection cannot carry `{name}`"),
            },
            NO_UPGRADE.to_owned(),
        ),
        OffReason::Switch(switch) => (
            format!("{} holds `{name}` back", switch.var()),
            "unset it".to_owned(),
        ),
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

    /// A guest lacks what the host that answers for it lacks, and only a newer host helps.
    #[test]
    fn a_guest_that_lacks_a_kind_names_its_host() {
        let on = |answers| OnHost {
            host: "a.s".to_owned(),
            plugin: "a".to_owned(),
            version: Some("1.0.0".to_owned()),
            answers,
        };
        for (answers, why, said, help) in [
            (
                true,
                OffReason::LeftOut,
                "host \"a.s\" of plugin \"a\" was built without `hook`",
                "install a newer release of plugin \"a\"",
            ),
            (
                false,
                OffReason::LeftOut,
                "the plugin was built without `hook`",
                "install a newer release of the plugin",
            ),
            (
                false,
                OffReason::Host,
                "host \"a.s\" of plugin \"a\" does not carry `hook`",
                NO_UPGRADE,
            ),
        ] {
            assert_eq!(
                why_off_on(Some(&on(answers)), &features::HOOK, why),
                format!("{said}: a plugin's hooks are not told what a build does; {help}")
            );
        }
    }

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
