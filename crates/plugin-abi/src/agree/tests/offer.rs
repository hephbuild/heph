//! What heph says to a plugin over a link that lacks something, what heph uses,
//! and that the plugin agrees without knowing of any of it.

use super::*;
use crate::link::Link;
use OffReason::{Host, LeftOut, Predates, Undefined};
use Side::{Heph, Plugin};
use std::ffi::OsStr;

const fn of(
    name: &'static str,
    side: Side,
    since: u32,
    class: Class,
    fallback: Fallback,
) -> Feature {
    Feature {
        class,
        fallback,
        ..feature(name, side, since)
    }
}

/// One of each class, on each side that can have it.
const TABLE: &[&Feature] = &[
    &of("provider", Plugin, 1, Class::Kind, Fallback::Refuse),
    &of("hook", Plugin, 1, Class::Kind, Fallback::Drop),
    &of("sign_in", Plugin, 1, Class::Always, Fallback::Refuse),
    &of("path", Heph, 1, Class::Link, Fallback::Drop),
    &of("assets", Heph, 1, Class::Link, Fallback::Refuse),
    &of("read", Heph, 2, Class::Always, Fallback::Refuse),
    &of("fd", Plugin, 2, Class::Link, Fallback::Refuse),
    &of("layout", Plugin, 2, Class::Marker, Fallback::Marker),
    &of("address", Heph, 2, Class::Marker, Fallback::Marker),
    &of("big", Heph, 3, Class::RaisedLimit, Fallback::Marker),
    &of("bigger", Plugin, 3, Class::RaisedLimit, Fallback::Marker),
];

fn heph(max: u32) -> Hello {
    build_from(TABLE, Heph, max)
}

fn plugin(max: u32) -> Hello {
    build_from(TABLE, Plugin, max)
}

/// A pipe, that carries no `link` feature.
fn pipe() -> Over {
    Over::new(Link::Pipe, |_, _| false)
}

/// What heph makes of `plugin` over a link. The plugin agrees, on its own.
#[expect(
    clippy::panic_in_result_fn,
    reason = "the result is what is tested, refusals included"
)]
fn settled(
    over: Over,
    full: &Hello,
    switches: &Switches,
    plugin: &Hello,
) -> Result<Connection, Box<NoConnection>> {
    let offer = Offer {
        full,
        features: TABLE,
        switches,
        over,
    };
    let settled = offer.settle(plugin);
    if let Ok(connection) = &settled {
        let theirs = agree(&offer.hello(), plugin, TABLE);
        assert_eq!(theirs.as_ref(), Ok(connection.agreed()));
    }
    settled
}

/// Heph at 3, over a link that carries everything.
fn direct(switches: &Switches, plugin: &Hello) -> Connection {
    settled(Over::ANYTHING, &heph(3), switches, plugin).expect("connect")
}

fn off(connection: &Connection) -> Vec<(Side, &str, OffReason)> {
    let off = connection.off().iter();
    off.map(|((s, n), r)| (*s, n.as_str(), *r)).collect()
}

/// What needs more than messages is off over a pipe, and nothing else is, however little the protocol
/// says of it. heph's own are not in the hello, the plugin's stay agreed on.
#[test]
fn what_a_link_does_not_carry_is_off() {
    let (full, none) = (heph(3), Switches::default());
    let native = Over::new(Link::C { layer: 1 }, |_, shares| {
        shares.files && shares.process
    });
    let through = settled(native, &full, &none, &plugin(3)).expect("connect");
    assert_eq!(off(&through), []);

    let through = settled(pipe(), &full, &none, &plugin(3)).expect("connect");
    let lacks = [
        (Heph, "assets", Host),
        (Heph, "path", Host),
        (Plugin, "fd", Host),
    ];
    assert_eq!(off(&through), lacks);
    for feature in TABLE {
        let (side, name) = (feature.side, feature.name);
        let lacked = feature.class == Class::Link;
        assert_eq!(through.usable(side, name), !lacked, "{name}");
        let agreed = !lacked || side == Plugin;
        assert_eq!(through.agreed().is_on(side, name), agreed, "{name}");
    }
}

/// Both ends refuse over a need of the plugin's, since heph's hello lacks it.
#[test]
fn a_need_the_link_does_not_carry_is_unmet() {
    let needy = Hello {
        needs: names(&["read", "assets"]),
        ..plugin(3)
    };
    let none = Switches::default();
    let refused = settled(pipe(), &heph(3), &none, &needy).expect_err("refused");
    let unmet = Refusal::Unmet {
        of_heph: names(&["assets"]),
        of_plugin: Vec::new(),
    };
    assert_eq!(refused.refusal, unmet);
    let key = (Heph, "assets".to_owned());
    assert_eq!(refused.reasons, Off::from([(key, Host)]));
    let mut without = heph(3);
    let provides = &mut without.provides;
    provides.retain(|n| !["assets", "path"].contains(&n.as_str()));
    assert_eq!(agree(&without, &needy, TABLE), Err(unmet));
}

/// The plugin thinks its feature is on, so this refusal is heph's alone.
#[test]
fn a_need_of_hephs_the_link_does_not_carry_is_unmet() {
    let none = Switches::default();
    let full = Hello {
        needs: names(&["sign_in", "fd"]),
        ..heph(3)
    };
    settled(Over::ANYTHING, &full, &none, &plugin(3)).expect("connect");
    let offer = Offer {
        full: &full,
        features: TABLE,
        switches: &none,
        over: pipe(),
    };
    agree(&offer.hello(), &plugin(3), TABLE).expect("the plugin agrees");
    let refused = offer.settle(&plugin(3)).expect_err("refused");
    let of_plugin = names(&["fd"]);
    let of_heph = Vec::new();
    assert_eq!(refused.refusal, Refusal::Unmet { of_heph, of_plugin });
    let key = (Plugin, "fd".to_owned());
    assert_eq!(refused.reasons, Off::from([(key, Host)]));
}

fn switches(max: Option<&str>, without: Option<&str>) -> Switches {
    let (max, without) = (max.map(OsStr::new), without.map(OsStr::new));
    Switches::parse(max, without, &heph(3)).expect("parse")
}

/// A variable is named only where unsetting it would help.
#[test]
fn a_switch_is_told_apart_from_an_old_side() {
    let without = switches(None, Some("read"));
    let connection = direct(&without, &plugin(3));
    let expected = [(Heph, "read", OffReason::Switch(Switch::Without))];
    assert_eq!(off(&connection), expected);

    let max = switches(Some("2"), None);
    let connection = direct(&max, &plugin(3));
    let switch = OffReason::Switch(Switch::Max);
    let expected = [(Heph, "big", switch), (Plugin, "bigger", switch)];
    assert_eq!(off(&connection), expected);

    // This plugin predates them with the variable or without it.
    let connection = direct(&max, &plugin(2));
    let expected = [
        (Heph, "big", Predates(Plugin)),
        (Plugin, "bigger", Predates(Plugin)),
    ];
    assert_eq!(off(&connection), expected);

    let connection = direct(&switches(Some("1"), Some("read,path")), &plugin(3));
    let named = |name| connection.off()[&(Heph, String::from(name))];
    assert_eq!(named("read"), OffReason::Switch(Switch::Without));
    assert_eq!(named("path"), OffReason::Switch(Switch::Without));
    assert_eq!(named("address"), switch);
}

/// The link wins over a switch: unsetting it would change nothing.
#[test]
fn the_link_or_a_switch() {
    let without = switches(None, Some("path,assets"));
    let over = Over::new(Link::Pipe, |feature, _| feature.name != "assets");
    let connection = settled(over, &heph(3), &without, &plugin(3)).expect("connect");
    let switch = OffReason::Switch(Switch::Without);
    let expected = [(Heph, "assets", Host), (Heph, "path", switch)];
    assert_eq!(off(&connection), expected);
}

/// The other reasons are told over any link.
#[test]
fn a_plugin_has_its_own_reasons() {
    let mut odd = plugin(2);
    odd.provides.retain(|n| n != "sign_in");
    odd.provides.push("read".into());
    let others = [
        (Heph, "big", Predates(Plugin)),
        (Plugin, "bigger", Predates(Plugin)),
        (Plugin, "read", Undefined),
        (Plugin, "sign_in", LeftOut),
    ];
    let none = Switches::default();
    assert_eq!(off(&direct(&none, &odd)), others);
    let through = settled(pipe(), &heph(3), &none, &odd).expect("connect");
    let mut told = off(&through);
    told.retain(|(_, _, why)| *why != Host);
    assert_eq!(told, others);
}

/// Before a download, from the manifest's range alone.
#[test]
fn a_manifest_is_checked_by_its_range() {
    let full = heph(3);
    let check = |switches: &Switches, range| {
        let offer = Offer {
            full: &full,
            features: TABLE,
            switches,
            over: Over::ANYTHING,
        };
        offer.check_manifest(range)
    };
    let none = Switches::default();
    for range in [(1, 1), (1, 9), (3, 9), (2, 3)] {
        assert_eq!(check(&none, range), Ok(()));
    }
    let refused = check(&none, (4, 9)).expect_err("refused");
    let (needs, speaks) = (4, 3);
    let no = NoNumber::PluginTooNew { needs, speaks };
    assert_eq!(refused.refusal, Refusal::NoNumber(no));
    assert!(!refused.is_held_back());

    let max = switches(Some("2"), None);
    assert!(check(&max, (3, 9)).expect_err("refused").is_held_back());
    assert!(!check(&max, (4, 9)).expect_err("refused").is_held_back());
}
