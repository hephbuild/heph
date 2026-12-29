//! The loader's list of entries.

use super::*;

const TWO: &[Known] = &[
    Known {
        symbol: "heph_plugin_connect_2",
        layer: 2,
    },
    Known {
        symbol: "heph_plugin_connect",
        layer: 1,
    },
];

fn exports(names: &'static [&'static str]) -> impl FnMut(&str) -> Option<usize> {
    move |name| names.iter().position(|n| *n == name)
}

#[test]
fn newest_known_entry_wins() {
    let both = &["heph_plugin_connect", "heph_plugin_connect_2"];
    assert_eq!(
        pick(TWO, exports(both)).map(|(e, at)| (e.layer, at)),
        Ok((2, 1))
    );
    assert_eq!(
        pick(KNOWN, exports(both)).map(|(e, at)| (e.layer, at)),
        Ok((1, 0))
    );
    let old = &["heph_plugin_connect"];
    assert_eq!(pick(TWO, exports(old)).map(|(e, _)| e.layer), Ok(1));
}

#[test]
fn later_entry_only_is_too_new() {
    for (names, layer) in [
        (&["heph_plugin_connect_2"] as &[_], 2),
        (&["heph_plugin_connect_9"], 9),
    ] {
        let error = pick(KNOWN, exports(names)).expect_err("too new");
        assert_eq!(error, NoEntry::TooNew { layer });
    }
}

#[test]
fn no_entry_is_not_found() {
    for names in [
        &[] as &[_],
        &["heph_plugin_create", "heph_plugin_connect_10"],
    ] {
        let error = pick(KNOWN, exports(names)).expect_err("nothing usable");
        assert_eq!(error, NoEntry::NotFound);
    }
}
