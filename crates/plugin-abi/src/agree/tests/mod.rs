//! The rules of [`agree`], one case at a time. The table and its names are made
//! up: the real features of protocol number 1 belong to the schema.

mod heph;
mod off;
mod offer;
mod properties;
mod refusal;
mod switches;
mod vectors;
mod wire;

use super::*;

pub(super) const FEATURES: &[&Feature] = &[
    &feature("driver", Side::Plugin, 1),
    &feature("driver.preflight", Side::Plugin, 3),
    &feature("path", Side::Heph, 1),
    &feature("assets", Side::Heph, 1),
    &feature("runtime_read", Side::Heph, 4),
    &feature("walk", Side::Plugin, 5),
];

/// `agree` does not read the fields that are not arguments here.
pub(super) const fn feature(name: &'static str, side: Side, since: u32) -> Feature {
    Feature {
        index: 0,
        name,
        side,
        since,
        component: false,
        class: Class::Always,
        fallback: Fallback::Refuse,
        effect: "it is missed",
    }
}

pub(super) fn names(names: &[&str]) -> Vec<String> {
    names.iter().map(|n| (*n).to_owned()).collect()
}

/// The digest `master` gives a number.
pub(super) fn digest(number: u32) -> [u8; DIGEST_BYTES] {
    (0x0a0b_0c00_0000_0000 + u64::from(number)).to_be_bytes()
}

pub(super) fn digests(range: std::ops::RangeInclusive<u32>) -> Vec<u8> {
    range.flat_map(digest).collect()
}

/// What a build of `side` at `max` says: everything it was generated with.
pub(super) fn build(side: Side, max: u32) -> Hello {
    build_from(FEATURES, side, max)
}

fn build_from(table: &[&Feature], side: Side, max: u32) -> Hello {
    let has = table.iter().filter(|f| f.side == side && f.since <= max);
    Hello {
        min: 1,
        max,
        digests: digests(1..=max),
        provides: has.map(|f| f.name.to_owned()).collect(),
        ..Hello::default()
    }
}

fn heph(max: u32) -> Hello {
    build(Side::Heph, max)
}

fn plugin(max: u32) -> Hello {
    build(Side::Plugin, max)
}

/// Both sides compute it, each with the table of its own build.
#[expect(
    clippy::panic_in_result_fn,
    reason = "the result is what is tested, refusals included"
)]
fn both(heph: &Hello, plugin: &Hello) -> Result<Agreed, Refusal> {
    let table = |max: u32| -> Vec<&Feature> {
        let known = FEATURES.iter().filter(|f| f.since <= max);
        known.copied().collect()
    };
    let one = agree(heph, plugin, &table(heph.max));
    assert_eq!(one, agree(heph, plugin, &table(plugin.max)));
    one
}

fn on(agreed: &Agreed, side: Side) -> Vec<&str> {
    agreed.on(side).iter().map(String::as_str).collect()
}

#[test]
fn an_older_plugin_gets_what_was_there_at_its_number() {
    let agreed = both(&heph(5), &plugin(3)).expect("agree");
    assert_eq!(agreed.number(), 3);
    assert_eq!(on(&agreed, Side::Heph), ["assets", "path"]);
    assert_eq!(on(&agreed, Side::Plugin), ["driver", "driver.preflight"]);
    assert!(agreed.is_on(Side::Plugin, "driver"));
    assert!(!agreed.is_on(Side::Heph, "driver"));
    assert!(!agreed.is_on(Side::Heph, "runtime_read"));
}

#[test]
fn an_older_heph_gets_what_was_there_at_its_number() {
    let agreed = both(&heph(2), &plugin(5)).expect("agree");
    assert_eq!(agreed.number(), 2);
    assert_eq!(on(&agreed, Side::Plugin), ["driver"]);
}

/// The text both sides hash, byte for byte, and the hash as another tool gives
/// it: `printf '…' | shasum -a 256 | cut -c1-32`.
#[test]
fn the_agreed_text_is_frozen() {
    let agreed = both(&heph(5), &plugin(3)).expect("agree");
    assert_eq!(
        agreed.text(),
        "protocol 3\n< driver\n< driver.preflight\n> assets\n> path\n"
    );
    let sum = "f2f1ba4eaa674d22643563c519a1033c";
    assert_eq!(hex::encode(agreed.digest()), sum);
}

/// `needs` decides whether there is a connection, never what is agreed.
#[test]
fn needs_and_words_are_not_in_the_agreed_text() {
    let plain = both(&heph(5), &plugin(3)).expect("agree");
    let wordy = Hello {
        needs: names(&["path"]),
        software: "sdk 1".into(),
        refusal: "unused".into(),
        ..plugin(3)
    };
    assert_eq!(both(&heph(5), &wordy), Ok(plain));
}

#[test]
fn an_unmerged_number_meets_master_one_below() {
    let mut branch = plugin(4);
    branch.digests.truncate(3 * DIGEST_BYTES);
    branch.digests.extend(*b"unmerged");
    let agreed = both(&heph(5), &branch).expect("agree");
    assert_eq!(agreed.number(), 3);
}

/// Equal tops with different digests: two branches that took one number.
#[test]
fn two_unmerged_builds_meet_below_their_number() {
    let mut a = heph(4);
    a.digests.truncate(3 * DIGEST_BYTES);
    a.digests.extend(*b"branch a");
    let agreed = both(&a, &plugin(4)).expect("agree");
    assert_eq!(agreed.number(), 3);
}

/// The pick is the highest number with equal digests, whatever is below it. A
/// digest covers the numbers before it, so a difference below the pick means
/// that one side's hello is wrong. It is not a reason to go lower.
#[test]
fn the_pick_is_the_highest_equal_digest() {
    let mut odd = plugin(5);
    odd.digests[2 * DIGEST_BYTES] ^= 1;
    assert_eq!(both(&heph(5), &odd).expect("agree").number(), 5);
}

#[test]
fn ranges_that_only_touch_agree_at_the_shared_number() {
    let high = Hello {
        min: 3,
        digests: digests(3..=5),
        ..plugin(5)
    };
    assert_eq!(both(&heph(3), &high).expect("agree").number(), 3);
}

#[test]
fn nothing_shared_is_refused() {
    let foreign = Hello {
        digests: vec![0xff; 5 * DIGEST_BYTES],
        ..plugin(5)
    };
    let refused = Err(Refusal::NoNumber(NoNumber::NothingShared));
    assert_eq!(both(&heph(5), &foreign), refused);
}

#[test]
fn plugin_min_refuses_heph() {
    let new = Hello {
        min: 5,
        digests: digests(5..=5),
        ..plugin(5)
    };
    let no = NoNumber::PluginTooNew {
        needs: 5,
        speaks: 4,
    };
    assert_eq!(both(&heph(4), &new), Err(Refusal::NoNumber(no)));
}

#[test]
fn heph_min_refuses_plugin() {
    let strict = Hello {
        min: 4,
        digests: digests(4..=5),
        ..heph(5)
    };
    let no = NoNumber::PluginTooOld {
        speaks: 3,
        needs: 4,
    };
    assert_eq!(both(&strict, &plugin(3)), Err(Refusal::NoNumber(no)));
}

#[test]
fn a_minimum_that_is_met_changes_nothing() {
    let strict = Hello {
        min: 2,
        digests: digests(2..=5),
        ..heph(5)
    };
    assert_eq!(both(&strict, &plugin(3)), both(&heph(5), &plugin(3)));
}

fn unmet(of_heph: &[&str], of_plugin: &[&str]) -> Result<Agreed, Refusal> {
    Err(Refusal::Unmet {
        of_heph: names(of_heph),
        of_plugin: names(of_plugin),
    })
}

#[test]
fn plugin_needs_refuses_heph() {
    let needy = |needs: &[&str]| Hello {
        needs: names(needs),
        ..plugin(5)
    };
    both(&heph(5), &needy(&["path", "runtime_read"])).expect("both are on");
    let refused = both(&heph(3), &needy(&["path", "runtime_read"]));
    assert_eq!(refused, unmet(&["runtime_read"], &[]));
    // One that heph has by its number and leaves out of its list.
    let less = Hello {
        provides: names(&["path"]),
        ..heph(5)
    };
    let refused = both(&less, &needy(&["runtime_read", "path", "assets"]));
    assert_eq!(refused, unmet(&["assets", "runtime_read"], &[]));
}

#[test]
fn heph_needs_refuses_plugin() {
    let needy = Hello {
        needs: names(&["driver.preflight"]),
        ..heph(5)
    };
    both(&needy, &plugin(3)).expect("on at 3");
    let refused = both(&needy, &plugin(2));
    assert_eq!(refused, unmet(&[], &["driver.preflight"]));
}

/// A side cannot meet its own need, and a name nobody has is not met.
#[test]
fn a_need_for_a_feature_of_the_wrong_side_is_unmet() {
    let own = Hello {
        needs: names(&["never_heard_of", "driver"]),
        ..plugin(5)
    };
    let refused = both(&heph(5), &own);
    assert_eq!(refused, unmet(&["driver", "never_heard_of"], &[]));
}

#[test]
fn both_sides_may_refuse_at_once() {
    let h = Hello {
        needs: names(&["walk"]),
        ..heph(5)
    };
    let p = Hello {
        needs: names(&["runtime_read"]),
        ..plugin(3)
    };
    assert_eq!(both(&h, &p), unmet(&["runtime_read"], &["walk"]));

    let range = |max| Malformed::Range { min: 0, max };
    let refused = both(&Hello { min: 0, ..h }, &Hello { min: 0, ..p });
    let expected = Refusal::Malformed {
        heph: Some(range(5)),
        plugin: Some(range(3)),
    };
    assert_eq!(refused, Err(expected));
}

/// The rules are tried in order, so both sides name the same one.
#[test]
fn the_first_rule_that_refuses_is_the_one_told() {
    let apart = Hello {
        min: 9,
        max: 9,
        digests: digests(9..=9),
        needs: names(&["nothing"]),
        ..plugin(5)
    };
    let rule = |h: &Hello, p: &Hello| both(h, p).expect_err("refused").rule();
    assert_eq!(rule(&heph(5), &apart), 2);
    let broken = Hello {
        needs: names(&["Nothing"]),
        ..apart.clone()
    };
    assert_eq!(rule(&heph(5), &broken), 1);
    let needy = Hello {
        needs: names(&["nothing"]),
        ..plugin(5)
    };
    assert_eq!(rule(&heph(5), &needy), 4);
}

/// Names that are off, not refused: added above the pick, of the other side,
/// and never heard of.
#[test]
fn every_other_name_is_off() {
    let mut odd = plugin(3);
    odd.provides.extend(names(&["walk", "path", "toaster"]));
    assert_eq!(both(&heph(5), &odd), both(&heph(5), &plugin(3)));
}

#[test]
fn an_empty_list_provides_nothing() {
    let bare = Hello {
        provides: vec![],
        ..plugin(5)
    };
    let agreed = both(&heph(5), &bare).expect("agree");
    assert_eq!(agreed.number(), 5);
    assert!(agreed.on(Side::Plugin).is_empty());
}

#[test]
fn a_name_is_spelled_one_way() {
    let longest = "a".repeat(NAME_MAX_BYTES);
    let good = [
        "a",
        "a1",
        "a_",
        "driver.preflight",
        "a.b.c",
        "a__b",
        &longest,
    ];
    for name in good {
        assert!(is_feature_name(name), "{name:?}");
    }
    let too_long = "a".repeat(NAME_MAX_BYTES + 1);
    let bad = [
        "",
        ".",
        "a.",
        ".a",
        "a..b",
        "1a",
        "_a",
        "a.1",
        "a._b",
        "A",
        "aB",
        "a-b",
        "a b",
        " a",
        "a\n",
        "a\0",
        "a\u{1b}[31m",
        "é",
        "aé",
        "a.é",
        &too_long,
    ];
    for name in bad {
        assert!(!is_feature_name(name), "{name:?}");
    }
}

fn malformed(hello: &Hello) -> Malformed {
    let refusal = both(&heph(5), hello).expect_err("refused");
    let Refusal::Malformed { heph, plugin } = refusal else {
        panic!("not refused as malformed: {refusal:?}");
    };
    assert_eq!(heph, None);
    // The same hello is as malformed when heph sends it.
    let swapped = both(hello, &plugin_ok()).expect_err("refused");
    let expected = Refusal::Malformed {
        heph: plugin.clone(),
        plugin: None,
    };
    assert_eq!(swapped, expected);
    plugin.expect("the plugin's hello")
}

fn plugin_ok() -> Hello {
    plugin(5)
}

#[test]
fn a_range_that_is_none_is_malformed() {
    for (min, max) in [(0, 0), (0, 5), (3, 2), (u32::MAX, 1), (0, u32::MAX)] {
        let hello = Hello {
            min,
            max,
            ..plugin(5)
        };
        assert_eq!(malformed(&hello), Malformed::Range { min, max });
    }
    let nothing = Malformed::Range { min: 0, max: 0 };
    assert_eq!(malformed(&Hello::default()), nothing);
}

/// The widest range asks for 32 GiB of digests. Nothing is allocated for it,
/// and the count does not wrap.
#[test]
fn digests_of_another_length_are_malformed() {
    let with = |min, max, got: usize| Hello {
        min,
        max,
        digests: vec![7; got],
        ..plugin(5)
    };
    let cases = [
        (1, 5, 0, 40),
        (1, 5, 39, 40),
        (1, 5, 41, 40),
        (1, 5, 48, 40),
        (1, 5, 5, 40),
        (1, u32::MAX, 40, (1 << 35) - 8),
        (u32::MAX, u32::MAX, 0, 8),
    ];
    for (min, max, got, want) in cases {
        let refused = malformed(&with(min, max, got));
        assert_eq!(refused, Malformed::Digests { got, want });
    }
}

#[test]
fn the_highest_number_there_is_can_be_agreed_on() {
    let top = |hello: Hello| Hello {
        min: u32::MAX,
        max: u32::MAX,
        digests: digest(9).to_vec(),
        ..hello
    };
    let agreed = agree(&top(heph(5)), &top(plugin(5)), FEATURES).expect("agree");
    assert_eq!(agreed.number(), u32::MAX);
    assert!(agreed.text().starts_with("protocol 4294967295\n"));
}

#[test]
fn a_bad_list_is_malformed_whichever_it_is() {
    type Set = fn(&mut Hello, Vec<String>);
    let lists: [(&'static str, Set); 2] = [
        ("provides", |h, names| h.provides = names),
        ("needs", |h, names| h.needs = names),
    ];
    for (list, set) in lists {
        let with = |names: Vec<String>| {
            let mut hello = plugin(5);
            set(&mut hello, names);
            malformed(&hello)
        };
        let bad = |name: &str| Malformed::BadName {
            list,
            name: name.to_owned(),
        };
        for name in ["", "A", "a.", "a\0b", &"a".repeat(65)] {
            assert_eq!(with(names(&["ok", name])), bad(name));
        }
        let double = Malformed::DoubleName {
            list,
            name: "b".into(),
        };
        assert_eq!(with(names(&["c", "b", "c", "b", "a"])), double);
        // Which of several is told does not depend on their order.
        assert_eq!(with(names(&["c", "Z", "Y", "c"])), bad("Y"));
        assert_eq!(with(names(&["Y", "c", "c", "Z"])), bad("Y"));

        let many: Vec<String> = (0..=NAMES_MAX).map(|i| format!("n{i}")).collect();
        let count = NAMES_MAX + 1;
        assert_eq!(with(many.clone()), Malformed::TooManyNames { list, count });
        // The count is tested first, whatever is in the list.
        let same = vec!["A".to_owned(); count];
        assert_eq!(with(same), Malformed::TooManyNames { list, count });

        let mut full = Hello {
            provides: vec![],
            ..plugin(5)
        };
        set(&mut full, many.into_iter().skip(1).collect());
        assert_eq!(full.check(), Ok(()));
    }
}

/// One name in both lists says two things, and is fine.
#[test]
fn a_name_may_be_in_both_lists() {
    let hello = Hello {
        provides: names(&["path"]),
        needs: names(&["path"]),
        ..plugin(5)
    };
    both(&heph(5), &hello).expect("agree");
}

#[test]
fn the_limits_of_a_hello_are_frozen() {
    assert_eq!(HELLO_MAX_BYTES, 1_048_576);
    assert_eq!(NAMES_MAX, 4096);
    assert_eq!(NAME_MAX_BYTES, 64);
    assert_eq!(check_hello_len(0), Ok(()));
    assert_eq!(check_hello_len(HELLO_MAX_BYTES), Ok(()));
    let len = HELLO_MAX_BYTES + 1;
    assert_eq!(check_hello_len(len), Err(Malformed::TooLong { len }));
}

/// What a user reads of a malformed name cannot drive the terminal.
#[test]
fn a_malformed_name_is_shown_escaped() {
    let hello = Hello {
        needs: names(&["a\u{1b}[2J"]),
        ..plugin(5)
    };
    let text = malformed(&hello).to_string();
    assert_eq!(
        text,
        "\"a\\u{1b}[2J\" in `needs` is not the name of a feature"
    );
}
