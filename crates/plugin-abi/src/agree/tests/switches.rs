//! Bad values, and that a heph with a switch set says what an older one said.

use super::*;
use std::ffi::OsStr;

fn parse(max: Option<&str>, without: Option<&str>) -> Result<Switches, BadSwitch> {
    Switches::parse(max.map(OsStr::new), without.map(OsStr::new), &heph(5))
}

#[test]
fn unset_asks_for_nothing() {
    let none = parse(None, None).expect("parse");
    assert_eq!(none, Switches::default());
    assert_eq!(none.apply(&heph(5), FEATURES), heph(5));
    assert!(none.warnings().is_empty());
}

/// The point of the switch: byte for byte the hello of the older build.
#[test]
fn max_says_what_an_older_heph_said() {
    for max in 1..=5u32 {
        let switches = parse(Some(&max.to_string()), None).expect("parse");
        assert_eq!(switches.apply(&heph(5), FEATURES), heph(max));
    }
}

/// A need for something newer than the number would refuse every plugin the
/// older heph took.
#[test]
fn max_drops_a_need_for_something_newer() {
    let needy = |max, needs: &[&str]| Hello {
        needs: names(needs),
        ..heph(max)
    };
    let switches = parse(Some("3"), None).expect("parse");
    let full = needy(5, &["walk", "driver.preflight"]);
    let expected = needy(3, &["driver.preflight"]);
    assert_eq!(switches.apply(&full, FEATURES), expected);
}

#[test]
fn a_raised_minimum_keeps_its_digests() {
    let full = Hello {
        min: 2,
        digests: digests(2..=5),
        ..heph(5)
    };
    let max = |n: &str| Switches::parse(Some(OsStr::new(n)), None, &full);
    let hello = max("3").expect("parse").apply(&full, FEATURES);
    assert_eq!((hello.min, hello.max), (2, 3));
    assert_eq!(hello.digests, digests(2..=3));
    assert_eq!(hello.check(), Ok(()));
    max("1").expect_err("below what this heph speaks");
}

#[test]
fn without_takes_features_out_by_name() {
    let switches = parse(None, Some("runtime_read,path")).expect("parse");
    let hello = switches.apply(&heph(5), FEATURES);
    assert_eq!(hello.provides, ["assets"]);
    assert_eq!(hello.max, 5);
    let expected = "HEPH_PROTOCOL_WITHOUT is set: plugins see a heph without \
                    \"path\" and \"runtime_read\".";
    assert_eq!(switches.warnings(), [expected]);
}

#[test]
fn both_at_once() {
    // A name above the number is one this heph provides, so it is no mistake.
    let switches = parse(Some("3"), Some("path,runtime_read")).expect("parse");
    let hello = switches.apply(&heph(5), FEATURES);
    assert_eq!((hello.max, hello.provides), (3, names(&["assets"])));
    let warnings = switches.warnings();
    assert_eq!(warnings.len(), 2);
    let max = "HEPH_PROTOCOL_MAX is set: plugins see a heph that speaks protocol up to 3.";
    assert_eq!(warnings[0], max);
}

#[test]
fn a_max_that_is_no_number_it_speaks_is_refused() {
    let bad = [
        "",
        "0",
        "6",
        "05",
        "+5",
        "-1",
        " 5",
        "5 ",
        "5.0",
        "0x5",
        "five",
        "4294967297",
        "٣",
        "99999999999999999999",
    ];
    for value in bad {
        let expected = BadSwitch::Max {
            value: value.into(),
            min: 1,
            max: 5,
        };
        assert_eq!(parse(Some(value), None), Err(expected));
    }
    let text = parse(Some("9\u{1b}"), None)
        .expect_err("refused")
        .to_string();
    assert_eq!(
        text,
        "HEPH_PROTOCOL_MAX is \"9\\u{1b}\", which is not a protocol number this heph speaks. \
         Use one from 1 to 5."
    );
}

#[test]
fn a_without_with_a_bad_name_is_refused() {
    for value in ["", ",", "path,", ",path", "path,,assets"] {
        let expected = BadSwitch::EmptyName {
            value: value.into(),
            provides: names(&["assets", "path", "runtime_read"]),
        };
        assert_eq!(parse(None, Some(value)), Err(expected));
    }
    let text = parse(None, Some("path,")).expect_err("refused").to_string();
    assert_eq!(
        text,
        "HEPH_PROTOCOL_WITHOUT is \"path,\", which has an empty name in it. Put one comma between \
         two names, or unset it. This heph provides: assets, path, runtime_read."
    );
    // The plugin's own features are not heph's to take out.
    for value in ["toaster", "driver", "Path", " path", "path "] {
        let expected = BadSwitch::UnknownName {
            name: value.into(),
            provides: names(&["assets", "path", "runtime_read"]),
        };
        assert_eq!(parse(None, Some(value)), Err(expected));
    }
    let name = "path".to_owned();
    let double = parse(None, Some("path,assets,path"));
    assert_eq!(double, Err(BadSwitch::DoubleName { name }));
    let text = parse(None, Some("driver"))
        .expect_err("refused")
        .to_string();
    assert_eq!(
        text,
        "HEPH_PROTOCOL_WITHOUT names \"driver\", which is not a feature this heph provides. \
         It provides: assets, path, runtime_read."
    );
}

#[cfg(unix)]
#[test]
fn a_value_that_is_not_text_is_refused() {
    use std::os::unix::ffi::OsStrExt as _;
    let raw = OsStr::from_bytes(b"\xff5");
    Switches::parse(Some(raw), None, &heph(5)).expect_err("refused");
    Switches::parse(None, Some(raw), &heph(5)).expect_err("refused");
}
