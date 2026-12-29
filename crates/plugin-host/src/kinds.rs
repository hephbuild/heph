//! Which kinds of component heph can use of a plugin, and why not the others.

use anyhow::bail;
use plugin_abi::agree::{Connection, KindUse, OffReason, PluginId};
use plugin_abi::feature::{Class, Feature, NO_UPGRADE, Side};
use plugin_abi::protocol::features;

/// A component that a plugin has and heph cannot use: what stands between the two has no way to
/// carry its kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// Its name within the plugin.
    pub name: String,
    pub kind: &'static Feature,
}

/// Whether heph uses the component `name`, whose kind is `kind` and is called `word`. `false`: it is
/// left out. An error refuses the plugin `id`: a [`Refused`](plugin_abi::agree::Refused) if the plugin
/// is fine and what stands in between is not.
pub(crate) fn used(
    agreement: &Connection,
    id: &PluginId,
    kind: &'static Feature,
    word: &str,
    name: &str,
) -> anyhow::Result<bool> {
    match agreement.kind(kind.name) {
        KindUse::Used => Ok(true),
        KindUse::Skipped => Ok(false),
        // Only a host in between can lack a kind that both sides have.
        KindUse::Refused => {
            let host = agreement.host().unwrap_or_default();
            Err(id.kind_refused(kind.name, host).into())
        }
        // The message's own check comes first and says the same.
        KindUse::Off => bail!("it has the {word} {name:?}, and said that it has no such thing"),
    }
}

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
