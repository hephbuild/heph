//! A guest behind a relay: what heph says to it, what heph uses, and that the
//! guest agrees without knowing of any of it.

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

/// Every name of [`TABLE`] that is a relay's business.
const ALL: [&str; 7] = ["provider", "hook", "path", "assets", "fd", "big", "bigger"];

fn heph(max: u32) -> Hello {
    build_from(TABLE, Heph, max)
}

fn guest(max: u32) -> Hello {
    build_from(TABLE, Plugin, max)
}

fn set(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// A connection of heph's with nothing in between.
fn direct(full: &Hello, switches: &Switches, plugin: &Hello) -> Connection {
    let offer = Offer {
        full,
        features: TABLE,
        switches,
        over: Over::ANYTHING,
        relay: None,
    };
    offer.settle(plugin).expect("connect")
}

/// The link alone, with nobody in between: what needs more than messages is off over a pipe, and
/// nothing else is, however little the protocol says of it. A guest of a relay at its other end does
/// without the same, whatever the relay lists.
#[test]
fn what_a_link_does_not_carry_is_off() {
    let (full, none) = (heph(3), Switches::default());
    let offer = |link, crosses| Offer {
        full: &full,
        features: TABLE,
        switches: &none,
        over: Over::new(link, crosses),
        relay: None,
    };
    let native = offer(Link::C { layer: 1 }, |_, shares| {
        shares.files && shares.process
    });
    assert_eq!(native.hello(), full);
    let settled = native.settle(&guest(3)).expect("connect");
    assert_eq!(off(&settled), []);

    let pipe = offer(Link::Pipe, |_, _| false);
    let settled = pipe.settle(&guest(3)).expect("connect");
    let lacks = [
        (Heph, "assets", Host),
        (Heph, "path", Host),
        (Plugin, "fd", Host),
    ];
    assert_eq!(off(&settled), lacks);
    let theirs = agree(&pipe.hello(), &guest(3), TABLE);
    assert_eq!(theirs.as_ref(), Ok(settled.agreed()));
    assert!(settled.agreed().is_on(Plugin, "fd"));
    assert!(!settled.agreed().is_on(Heph, "path"));

    let through = behind(&settled, &ALL, &none, &guest(3)).expect("connect");
    assert_eq!(off(&through), lacks);
}

/// What heph at 3 makes of `guest` behind a relay that carries `carries` and
/// has a connection `own` with heph. The guest agrees, on its own.
#[expect(
    clippy::panic_in_result_fn,
    reason = "the result is what is tested, refusals included"
)]
fn behind(
    own: &Connection,
    carries: &[&str],
    switches: &Switches,
    guest: &Hello,
) -> Result<Connection, Box<NoConnection>> {
    let (full, carries) = (heph(3), set(carries));
    let offer = Offer {
        full: &full,
        features: TABLE,
        switches,
        over: Over::ANYTHING,
        relay: Some(Relay {
            name: "wasm.module",
            carries: &carries,
            own,
        }),
    };
    let settled = offer.settle(guest);
    if let Ok(connection) = &settled {
        let theirs = agree(&offer.hello(), guest, TABLE);
        assert_eq!(theirs.as_ref(), Ok(connection.agreed()));
        assert_eq!(connection.host(), Some("wasm.module"));
    }
    settled
}

/// The same, with nothing special about the relay's own connection.
fn relayed(carries: &[&str], guest: &Hello) -> Result<Connection, Box<NoConnection>> {
    let none = Switches::default();
    let own = direct(&heph(3), &none, &self::guest(3));
    behind(&own, carries, &none, guest)
}

fn off(connection: &Connection) -> Vec<(Side, &str, OffReason)> {
    let off = connection.off().iter();
    off.map(|((s, n), r)| (*s, n.as_str(), *r)).collect()
}

#[test]
fn a_relay_that_carries_everything_changes_nothing() {
    let through = relayed(&ALL, &guest(3)).expect("connect");
    let none = Switches::default();
    let direct = direct(&heph(3), &none, &guest(3));
    assert_eq!(through.agreed(), direct.agreed());
    assert_eq!(off(&through), []);
}

/// The allow-list: what is not on it is off, and heph sees to it. heph's own
/// are not in the hello, the plugin's stay agreed on.
#[test]
fn what_a_relay_does_not_list_is_off() {
    let connection = relayed(&[], &guest(3)).expect("connect");
    let expected = [
        (Heph, "assets", Host),
        (Heph, "big", Host),
        (Heph, "path", Host),
        (Plugin, "bigger", Host),
        (Plugin, "fd", Host),
        (Plugin, "hook", Host),
        (Plugin, "provider", Host),
    ];
    assert_eq!(off(&connection), expected);
    for (side, name, _) in expected {
        assert!(!connection.usable(side, name), "{name}");
        assert_eq!(connection.agreed().is_on(side, name), side == Plugin);
    }
}

/// Markers, and what works over any link.
#[test]
fn a_relay_has_no_say_in_the_rest() {
    let connection = relayed(&[], &guest(3)).expect("connect");
    for (side, name) in [
        (Heph, "read"),
        (Heph, "address"),
        (Plugin, "layout"),
        (Plugin, "sign_in"),
    ] {
        assert!(connection.usable(side, name), "{name}");
    }
}

/// A list may name what no feature is, or none of a relay's business.
#[test]
fn other_names_in_the_list_say_nothing() {
    let odd = ["read", "layout", "from.the_future", "Not a name", ""];
    let same = relayed(&[], &guest(3)).expect("connect");
    assert_eq!(relayed(&odd, &guest(3)).expect("connect"), same);
}

/// A relay from before a `link` feature or a raised limit: it cannot list it,
/// and the guest works without.
#[test]
fn a_relay_may_be_older_than_its_guest() {
    let none = Switches::default();
    let own = direct(&heph(3), &none, &guest(1));
    // What a build at 1 can list.
    let connection = behind(&own, &["provider", "hook", "path"], &none, &guest(3));
    let connection = connection.expect("connect");
    assert_eq!(connection.agreed().number(), 3);
    let expected = [
        (Heph, "assets", Host),
        (Heph, "big", Host),
        (Plugin, "bigger", Host),
        (Plugin, "fd", Host),
    ];
    assert_eq!(off(&connection), expected);
}

/// Listing is not enough: what is off between heph and the relay does not
/// reach the guest either.
#[test]
fn a_listed_feature_has_to_be_on_for_the_relay_too() {
    let none = Switches::default();
    let own = direct(&heph(3), &none, &guest(1));
    let connection = behind(&own, &ALL, &none, &guest(3)).expect("connect");
    let expected = [
        (Heph, "big", Host),
        (Plugin, "bigger", Host),
        (Plugin, "fd", Host),
    ];
    assert_eq!(off(&connection), expected);

    // A kind says what the relay can host, not what it is.
    let mut other = guest(3);
    other.provides.retain(|n| n != "provider" && n != "hook");
    let own = direct(&heph(3), &none, &other);
    let connection = behind(&own, &ALL, &none, &guest(3)).expect("connect");
    assert_eq!(off(&connection), []);
}

/// A relay behind a relay: the inner one cannot promise more than reaches it.
#[test]
fn relays_can_be_nested() {
    let none = Switches::default();
    let outer = relayed(&["provider", "hook", "path"], &guest(3)).expect("connect");
    let connection = behind(&outer, &ALL, &none, &guest(3)).expect("connect");
    let expected = [
        (Heph, "assets", Host),
        (Heph, "big", Host),
        (Plugin, "bigger", Host),
        (Plugin, "fd", Host),
    ];
    assert_eq!(off(&connection), expected);
}

/// A `provider` that a relay does not carry refuses the plugin that has one;
/// any other kind is left out.
#[test]
fn a_kind_a_relay_does_not_carry() {
    let kinds = |carries: &[&str]| {
        let connection = relayed(carries, &guest(3)).expect("connect");
        ["provider", "hook", "toaster"].map(|k| connection.kind(k))
    };
    use KindUse::{Off, Refused, Skipped, Used};
    assert_eq!(kinds(&["provider", "hook"]), [Used, Used, Off]);
    assert_eq!(kinds(&["provider"]), [Used, Skipped, Off]);
    assert_eq!(kinds(&["hook"]), [Refused, Used, Off]);
}

/// Both ends refuse over a need of the guest's, since heph's hello lacks it.
#[test]
fn a_need_the_relay_does_not_carry_is_unmet() {
    let needy = Hello {
        needs: names(&["read", "assets"]),
        ..guest(3)
    };
    let refused = relayed(&["path"], &needy).expect_err("refused");
    let unmet = Refusal::Unmet {
        of_heph: names(&["assets"]),
        of_plugin: Vec::new(),
    };
    assert_eq!(refused.refusal, unmet);
    let key = (Heph, "assets".to_owned());
    assert_eq!(refused.reasons, Off::from([(key, Host)]));
    let mut without = heph(3);
    without
        .provides
        .retain(|n| !["assets", "big"].contains(&n.as_str()));
    assert_eq!(agree(&without, &needy, TABLE), Err(unmet));
}

/// The guest thinks its feature is on, so this refusal is heph's alone.
#[test]
fn a_need_of_hephs_the_relay_does_not_carry_is_unmet() {
    let none = Switches::default();
    let own = direct(&heph(3), &none, &guest(3));
    let full = Hello {
        needs: names(&["sign_in", "fd"]),
        ..heph(3)
    };
    let carries = |list: &[&str]| {
        let carries = set(list);
        let offer = Offer {
            full: &full,
            features: TABLE,
            switches: &none,
            over: Over::ANYTHING,
            relay: Some(Relay {
                name: "wasm.module",
                carries: &carries,
                own: &own,
            }),
        };
        agree(&offer.hello(), &guest(3), TABLE).expect("the guest agrees");
        offer.settle(&guest(3))
    };
    carries(&["fd"]).expect("connect");
    let refused = carries(&[]).expect_err("refused");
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
    let connection = direct(&heph(3), &without, &guest(3));
    let expected = [(Heph, "read", OffReason::Switch(Switch::Without))];
    assert_eq!(off(&connection), expected);

    let max = switches(Some("2"), None);
    let connection = direct(&heph(3), &max, &guest(3));
    let switch = OffReason::Switch(Switch::Max);
    let expected = [(Heph, "big", switch), (Plugin, "bigger", switch)];
    assert_eq!(off(&connection), expected);

    // This plugin predates them with the variable or without it.
    let connection = direct(&heph(3), &max, &guest(2));
    let expected = [
        (Heph, "big", Predates(Plugin)),
        (Plugin, "bigger", Predates(Plugin)),
    ];
    assert_eq!(off(&connection), expected);

    let connection = direct(&heph(3), &switches(Some("1"), Some("read,path")), &guest(3));
    let named = |name| connection.off()[&(Heph, String::from(name))];
    assert_eq!(named("read"), OffReason::Switch(Switch::Without));
    assert_eq!(named("path"), OffReason::Switch(Switch::Without));
    assert_eq!(named("address"), switch);
}

/// The host wins over a switch: unsetting it would change nothing. Where the
/// relay carries a feature that the variable took from the relay's own
/// connection, it is the variable.
#[test]
fn the_host_or_a_switch() {
    let without = switches(None, Some("path,assets"));
    let own = direct(&heph(3), &without, &guest(3));
    let carries = ["provider", "hook", "path", "fd", "big", "bigger"];
    let connection = behind(&own, &carries, &without, &guest(3)).expect("connect");
    let switch = OffReason::Switch(Switch::Without);
    let expected = [(Heph, "assets", Host), (Heph, "path", switch)];
    assert_eq!(off(&connection), expected);
}

/// The other reasons are told behind a relay as they are without one.
#[test]
fn a_guest_has_its_own_reasons() {
    let mut odd = guest(2);
    odd.provides.retain(|n| n != "sign_in");
    odd.provides.push("read".into());
    let connection = relayed(&ALL, &odd).expect("connect");
    let expected = [
        (Heph, "big", Predates(Plugin)),
        (Plugin, "bigger", Predates(Plugin)),
        (Plugin, "read", Undefined),
        (Plugin, "sign_in", LeftOut),
    ];
    assert_eq!(off(&connection), expected);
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
            relay: None,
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
