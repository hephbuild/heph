//! Why each feature is off, seen from the side that asks.

use super::*;

/// The reasons as `table` tells them.
fn reasons(heph: &Hello, plugin: &Hello, table: &[&Feature]) -> Vec<(Side, String, OffReason)> {
    let agreed = agree(heph, plugin, table).expect("agree");
    let off = off(heph, plugin, table, &agreed);
    off.into_iter().map(|((s, n), r)| (s, n, r)).collect()
}

fn told(off: &[(Side, &str, OffReason)]) -> Vec<(Side, String, OffReason)> {
    off.iter().map(|&(s, n, r)| (s, n.to_owned(), r)).collect()
}

fn table(max: u32) -> Vec<&'static Feature> {
    FEATURES
        .iter()
        .filter(|f| f.since <= max)
        .copied()
        .collect()
}

use OffReason::*;
use Side::{Heph, Plugin};

#[test]
fn nothing_is_off_between_equals() {
    assert_eq!(reasons(&heph(5), &plugin(5), FEATURES), []);
}

#[test]
fn the_older_side_predates_what_came_later() {
    let expected = told(&[
        (Heph, "runtime_read", Predates(Plugin)),
        (Plugin, "driver.preflight", Predates(Plugin)),
        (Plugin, "walk", Predates(Plugin)),
    ]);
    assert_eq!(reasons(&heph(5), &plugin(2), FEATURES), expected);
    // The plugin knows none of them, so it has nothing to tell.
    let theirs = reasons(&heph(5), &plugin(2), &table(2));
    assert_eq!(theirs, told(&[(Heph, "runtime_read", Predates(Plugin))]));

    let expected = told(&[
        (Heph, "runtime_read", Predates(Heph)),
        (Plugin, "driver.preflight", Predates(Heph)),
        (Plugin, "walk", Predates(Heph)),
    ]);
    assert_eq!(reasons(&heph(2), &plugin(5), FEATURES), expected);
    // An old heph names what the plugin's hello names.
    let expected = told(&[
        (Plugin, "driver.preflight", Predates(Heph)),
        (Plugin, "walk", Predates(Heph)),
    ]);
    assert_eq!(reasons(&heph(2), &plugin(5), &table(2)), expected);
}

/// Never `predates`, also for what only one of the two trees has: the two were
/// built from different trees, and no upgrade of one brings them together.
#[test]
fn two_trees_differ_at_the_first_number_they_do_not_share() {
    let mut branch = plugin(4);
    branch.digests.truncate(2 * DIGEST_BYTES);
    branch.digests.extend(*b"unmergedunmerged");
    branch.provides.push("own".into());
    let expected = told(&[
        (Heph, "runtime_read", Differs { at: 3 }),
        (Plugin, "driver.preflight", Differs { at: 3 }),
        (Plugin, "own", Differs { at: 3 }),
        (Plugin, "walk", Differs { at: 3 }),
    ]);
    assert_eq!(reasons(&heph(5), &branch, FEATURES), expected);
}

#[test]
fn a_build_may_leave_one_out() {
    let less = Hello {
        provides: names(&["driver"]),
        ..plugin(3)
    };
    let expected = told(&[
        (Heph, "runtime_read", Predates(Plugin)),
        (Plugin, "driver.preflight", LeftOut),
        (Plugin, "walk", Predates(Plugin)),
    ]);
    assert_eq!(reasons(&heph(5), &less, FEATURES), expected);
}

/// A name of the other side's, and one nobody defines, from a side that has no
/// later number to have it from.
#[test]
fn a_name_that_cannot_be_is_undefined() {
    let mut odd = plugin(5);
    odd.provides.extend(names(&["path", "toaster"]));
    let expected = told(&[(Plugin, "path", Undefined), (Plugin, "toaster", Undefined)]);
    assert_eq!(reasons(&heph(5), &odd, FEATURES), expected);
    // From a newer one, only the first is known to be wrong.
    let mut newer = odd.clone();
    newer.max = 6;
    newer.digests = digests(1..=6);
    let expected = told(&[
        (Plugin, "path", Undefined),
        (Plugin, "toaster", Predates(Heph)),
    ]);
    assert_eq!(reasons(&heph(5), &newer, FEATURES), expected);
}

/// The open set of words, and what each asks the user to upgrade.
#[test]
fn reasons_have_their_words() {
    let words = [
        (Predates(Heph), "predates", Some(Heph)),
        (Predates(Plugin), "predates", Some(Plugin)),
        (Differs { at: 3 }, "differs", None),
        (LeftOut, "not_built", None),
        (Undefined, "unknown", None),
        (Host, "host", None),
        (Switch(super::Switch::Max), "switch", None),
    ];
    for (reason, code, upgrade) in words {
        assert_eq!((reason.code(), reason.upgrade()), (code, upgrade));
    }
}
