//! `agree.vectors`: the file is what is frozen, and this is where its records
//! come from.
//!
//! Every answer here is worked out by hand from the four rules ("Handshake and
//! features" in the design) and written out as the agreed text or the number of
//! the rule. None is taken from [`agree`], which is what they are there to
//! check. Once merged, a record and a line of the table stay as they are for
//! good. To add some, append them here and run
//!
//! ```text
//! cargo test -p plugin-abi --lib write_agree_vectors -- --ignored
//! ```
//!
//! A new line of the table must not name what a record has as unknown.
//!
//! Two of the limits are not in the file, only in the tests beside this one: a
//! list of 4097 names and a hello above 1 MiB would take most of a megabyte of
//! hex.

use super::wire::{means_the_same, spoils, unknown_fields};
use super::*;
use crate::vectors::agreement::{self, Agreement, Answer};
use std::ffi::OsStr;
use std::ops::RangeInclusive;

const FILE: &str = include_str!("../../../agree.vectors");

/// As long as a name can be.
const LONG: &str = "a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it";

const fn of(
    since: u32,
    side: Side,
    name: &'static str,
    class: Class,
    fallback: Fallback,
) -> Feature {
    Feature {
        class,
        fallback,
        ..feature(name, side, since)
    }
}

/// Made-up features: each class, on each side that can have it, and names that
/// sort by their bytes in an order of their own (`.`, digits, `_`, letters).
/// The order of the lines is none, so that sorting is somebody's work.
const TABLE: &[&Feature] = &[
    &of(1, Side::Plugin, "source", Class::Kind, Fallback::Refuse),
    &of(1, Side::Plugin, "driver", Class::Kind, Fallback::Drop),
    &of(
        1,
        Side::Plugin,
        "driver.merge",
        Class::Always,
        Fallback::Default,
    ),
    &of(1, Side::Heph, "path", Class::Link, Fallback::Drop),
    &of(1, Side::Heph, "assets", Class::Link, Fallback::Refuse),
    &of(2, Side::Heph, "read", Class::Always, Fallback::Refuse),
    &of(2, Side::Plugin, "fd", Class::Link, Fallback::Refuse),
    &of(3, Side::Plugin, "drivers", Class::Always, Fallback::Default),
    &of(3, Side::Plugin, "driver_set", Class::Always, Fallback::Drop),
    &of(3, Side::Plugin, "driver2", Class::Kind, Fallback::Drop),
    &of(3, Side::Heph, "address", Class::Marker, Fallback::Marker),
    &of(4, Side::Plugin, "layout", Class::Marker, Fallback::Marker),
    &of(
        4,
        Side::Plugin,
        "bigger",
        Class::RaisedLimit,
        Fallback::Marker,
    ),
    &of(4, Side::Heph, "big", Class::RaisedLimit, Fallback::Marker),
    &of(5, Side::Heph, LONG, Class::Always, Fallback::Drop),
    &of(5, Side::Plugin, "walk", Class::Kind, Fallback::Drop),
];

/// What a build of heph has, in the order it lists them: the first two at
/// number 1, and one more at each number after it.
const HEPH: [&str; 6] = ["path", "assets", "read", "address", "big", LONG];

/// What a build of a plugin has: three at 1, four at 2, seven at 3, nine at 4
/// and all at 5.
const PLUGIN: [&str; 10] = [
    "source",
    "driver",
    "driver.merge",
    "fd",
    "drivers",
    "driver_set",
    "driver2",
    "layout",
    "bigger",
    "walk",
];

/// What the rules make of two hellos.
#[derive(Debug, Clone, Copy)]
enum Expected {
    /// The agreed text.
    On(&'static str),
    Refused {
        rule: u8,
    },
}
use Expected::{On, Refused};

struct Case {
    /// What the record shows.
    what: String,
    host: Vec<u8>,
    plugin: Vec<u8>,
    expected: Expected,
}

/// The digest `master` gives a number, easy to spot in the file.
fn merged(number: u32) -> [u8; DIGEST_BYTES] {
    [number.to_le_bytes()[0]; DIGEST_BYTES]
}

/// The digest another tree gives it.
fn unmerged(tree: u8) -> [u8; DIGEST_BYTES] {
    [tree; DIGEST_BYTES]
}

fn says(range: RangeInclusive<u32>, provides: &[&str]) -> Hello {
    Hello {
        min: *range.start(),
        max: *range.end(),
        digests: range.flat_map(merged).collect(),
        provides: names(provides),
        ..Hello::default()
    }
}

/// The same with the digests of another tree in the last `count` numbers.
fn from_tree(tree: u8, count: usize, mut hello: Hello) -> Hello {
    let kept = hello.digests.len() - count * DIGEST_BYTES;
    hello.digests.truncate(kept);
    hello.digests.extend(unmerged(tree).repeat(count));
    hello
}

fn needs(needs: &[&str], hello: Hello) -> Hello {
    Hello {
        needs: names(needs),
        ..hello
    }
}

/// Two ordinary hellos, for a record that is about something else.
fn host() -> Hello {
    says(1..=5, &["assets"])
}

fn plugin() -> Hello {
    says(1..=5, &["driver"])
}

const ORDINARY: Expected = On("protocol 5\n< driver\n> assets\n");

const ALL_AT_5: Expected = On(concat!(
    "protocol 5\n",
    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
    "< fd\n< layout\n< source\n< walk\n",
    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
    "> address\n> assets\n> big\n> path\n> read\n",
));

const ALL_AT_3: Expected = On(concat!(
    "protocol 3\n",
    "< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n< fd\n< source\n",
    "> address\n> assets\n> path\n> read\n",
));

/// A hello of heph's that says less than its build could, by hand, and what a
/// plugin at 5 with everything agrees on with it.
struct Held {
    what: &'static str,
    /// The list of the relay in between.
    carries: Option<&'static [&'static str]>,
    /// The number that relay was built at.
    relay_at: u32,
    max: Option<&'static str>,
    without: Option<&'static str>,
    hello: Hello,
    expected: Expected,
}

/// Behind a relay, heph's own `link` features and raised limits are gone from
/// its hello unless the relay lists them and they are on for the relay itself.
/// Features of the plugin stay on in the agreement whatever the relay lists.
/// The variables make the hello that of an older heph, or take names out.
fn held_back() -> Vec<Held> {
    let held = |what, hello, expected| Held {
        what,
        carries: None,
        relay_at: 5,
        max: None,
        without: None,
        hello,
        expected,
    };
    vec![
        Held {
            carries: Some(&[]),
            ..held(
                "behind a relay that carries nothing",
                says(1..=5, &["read", "address", LONG]),
                On(concat!(
                    "protocol 5\n",
                    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
                    "< fd\n< layout\n< source\n< walk\n",
                    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
                    "> address\n> read\n",
                )),
            )
        },
        Held {
            carries: Some(&["driver", "assets"]),
            ..held(
                "behind a relay that carries one `link` feature",
                says(1..=5, &["assets", "read", "address", LONG]),
                On(concat!(
                    "protocol 5\n",
                    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
                    "< fd\n< layout\n< source\n< walk\n",
                    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
                    "> address\n> assets\n> read\n",
                )),
            )
        },
        Held {
            carries: Some(&["big"]),
            ..held(
                "behind a relay that carries a raised limit",
                says(1..=5, &["read", "address", "big", LONG]),
                On(concat!(
                    "protocol 5\n",
                    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
                    "< fd\n< layout\n< source\n< walk\n",
                    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
                    "> address\n> big\n> read\n",
                )),
            )
        },
        Held {
            carries: Some(&["path", "assets", "big"]),
            relay_at: 3,
            ..held(
                "behind a relay that lists what is off for the relay itself",
                says(1..=5, &["path", "assets", "read", "address", LONG]),
                On(concat!(
                    "protocol 5\n",
                    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
                    "< fd\n< layout\n< source\n< walk\n",
                    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
                    "> address\n> assets\n> path\n> read\n",
                )),
            )
        },
        Held {
            max: Some("3"),
            ..held(
                "HEPH_PROTOCOL_MAX=3",
                says(1..=3, &["path", "assets", "read", "address"]),
                ALL_AT_3,
            )
        },
        Held {
            without: Some("read,assets"),
            ..held(
                "HEPH_PROTOCOL_WITHOUT=read,assets",
                says(1..=5, &["path", "address", "big", LONG]),
                On(concat!(
                    "protocol 5\n",
                    "< bigger\n< driver\n< driver.merge\n< driver2\n< driver_set\n< drivers\n",
                    "< fd\n< layout\n< source\n< walk\n",
                    "> a_name_of_64_bytes.no_name_of_a_feature_should_be_longer_than_it\n",
                    "> address\n> big\n> path\n",
                )),
            )
        },
        Held {
            max: Some("2"),
            without: Some("path"),
            ..held(
                "HEPH_PROTOCOL_MAX=2 and HEPH_PROTOCOL_WITHOUT=path",
                says(1..=2, &["assets", "read"]),
                On(concat!(
                    "protocol 2\n",
                    "< driver\n< driver.merge\n< fd\n< source\n",
                    "> assets\n> read\n",
                )),
            )
        },
    ]
}

/// Hellos that break one clause of rule 1 each, and hold the others.
fn malformed() -> Vec<(&'static str, Vec<u8>)> {
    let digests = |min, max, digests: Vec<u8>| {
        let hello = Hello {
            min,
            max,
            digests,
            ..plugin()
        };
        hello.encode()
    };
    let one_to_three: Vec<u8> = (1..=3).flat_map(merged).collect();
    let cut = |from: Vec<u8>, bytes: usize| {
        let mut from = from;
        from.truncate(from.len() - bytes);
        from
    };
    let long = |bytes: usize| {
        let mut digests = one_to_three.clone();
        digests.extend(vec![4; bytes]);
        digests
    };
    // No text in it, so that the cut is the only thing wrong.
    let bare = says(1..=3, &[]).encode();
    vec![
        ("an empty message, which has no `min`", vec![]),
        (
            "`min` 0, with a digest for it too",
            digests(0, 2, (0..=2).flat_map(merged).collect()),
        ),
        // One number below the other, so that `max - min + 1` is 0 and there
        // are as many digests.
        ("`min` above `max`", digests(3, 2, vec![])),
        ("no digests", digests(1, 3, vec![])),
        (
            "a digest too few",
            digests(1, 3, cut(one_to_three.clone(), 8)),
        ),
        (
            "a digest cut short",
            digests(1, 3, cut(one_to_three.clone(), 1)),
        ),
        ("a digest too many", digests(1, 3, long(8))),
        ("a byte too many", digests(1, 3, long(1))),
        // It asks for 2^32 bytes, which is 0 in 32 bits.
        (
            "no digests for more numbers than fit",
            digests(1, 1 << 29, vec![]),
        ),
        (
            "a message that ends inside its digests",
            cut(bare.clone(), 1),
        ),
        ("a message that ends inside a number", vec![0x08, 0x81]),
        (
            "a length far past the end of the message",
            [&bare[..], &[0x22, 0xff, 0xff, 0xff, 0xff, 0x0f, b'a']].concat(),
        ),
    ]
}

/// Names that are none, each the shortest way to break the spelling at one
/// place.
fn bad_names() -> Vec<String> {
    let mut bad = names(&[
        "",
        ".",
        ".driver",
        "driver.",
        "driver..merge",
        "Driver",
        "driveR",
        "2driver",
        "driver.2",
        "_driver",
        "driver._merge",
        "driver-merge",
        "driver merge",
        // A `$` in an expression lets the first of these pass in some
        // languages, and a class of all digits the last.
        "driver\n",
        "driver\0",
        "\u{e9}t\u{e9}",
        "driver\u{663}",
    ]);
    bad.push(format!("{LONG}s"));
    bad
}

fn cases() -> Vec<Case> {
    let mut cases: Vec<Case> = Vec::new();
    let mut raw = |what: &str, host: Vec<u8>, plugin: Vec<u8>, expected| {
        let what = what.to_owned();
        cases.push(Case {
            what,
            host,
            plugin,
            expected,
        });
    };
    let mut case = |what: &str, host: Hello, plugin: Hello, expected| {
        raw(what, host.encode(), plugin.encode(), expected);
    };
    let refused = |rule| Refused { rule };

    // The pick, and what was there at it.
    case(
        "two builds of one age",
        says(1..=5, &HEPH),
        says(1..=5, &PLUGIN),
        ALL_AT_5,
    );
    case(
        "an older plugin",
        says(1..=5, &HEPH),
        says(1..=3, &PLUGIN[..7]),
        ALL_AT_3,
    );
    case(
        "an older heph",
        says(1..=3, &HEPH[..4]),
        says(1..=5, &PLUGIN),
        ALL_AT_3,
    );
    case(
        "number 1, and nothing provided",
        says(1..=1, &[]),
        says(1..=1, &[]),
        On("protocol 1\n"),
    );
    case(
        "the highest number there is",
        says(u32::MAX..=u32::MAX, &["assets"]),
        says(u32::MAX..=u32::MAX, &["driver"]),
        On("protocol 4294967295\n< driver\n> assets\n"),
    );
    case(
        "a plugin with an unmerged number meets heph one below",
        host(),
        from_tree(0xaa, 1, says(1..=4, &["driver"])),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "a heph with an unmerged number meets a plugin one below",
        from_tree(0xaa, 1, says(1..=4, &["assets"])),
        plugin(),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "two trees that gave one number to different things",
        from_tree(0xaa, 1, says(1..=4, &["assets"])),
        from_tree(0xbb, 1, says(1..=4, &["driver"])),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "one unmerged tree on both sides",
        from_tree(0xaa, 2, says(1..=4, &["assets"])),
        from_tree(0xaa, 2, says(1..=4, &["driver"])),
        On("protocol 4\n< driver\n> assets\n"),
    );
    // A feature of the number they differ at is off though both name it, and
    // so is one of a number above it that both speak.
    case(
        "trees that differ below their newest number",
        from_tree(0xaa, 2, says(1..=5, &HEPH)),
        says(1..=5, &PLUGIN),
        ALL_AT_3,
    );
    let odd = Hello {
        digests: [merged(1), merged(2), unmerged(0xaa), merged(4), merged(5)].concat(),
        ..plugin()
    };
    case(
        "the highest equal digest counts, a difference below it does not",
        host(),
        odd,
        ORDINARY,
    );
    case(
        "a plugin that starts at a higher number",
        says(1..=4, &["assets"]),
        says(3..=5, &["driver"]),
        On("protocol 4\n< driver\n> assets\n"),
    );
    case(
        "a heph that starts at a higher number",
        says(2..=5, &["assets"]),
        says(1..=3, &["driver"]),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "ranges that share heph's last number",
        says(1..=3, &["assets"]),
        says(3..=5, &["driver"]),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "ranges that share heph's first number",
        says(3..=5, &["assets"]),
        says(1..=3, &["driver"]),
        On("protocol 3\n< driver\n> assets\n"),
    );

    // No number to pick.
    case(
        "a plugin whose numbers start right above heph's",
        says(1..=3, &["assets"]),
        says(4..=5, &["driver"]),
        refused(2),
    );
    case(
        "a heph whose numbers start right above the plugin's",
        says(4..=5, &["assets"]),
        says(1..=3, &["driver"]),
        refused(2),
    );
    case(
        "no digest in common",
        host(),
        from_tree(0xaa, 5, plugin()),
        refused(2),
    );
    case(
        "one number in common, and not its digest",
        from_tree(0xaa, 1, says(1..=4, &["assets"])),
        says(4..=5, &["driver"]),
        refused(2),
    );
    // Digests are compared number by number, not wherever they are.
    case(
        "one digest at different numbers",
        says(1..=1, &["assets"]),
        Hello {
            digests: [unmerged(0xaa), merged(1)].concat(),
            ..says(1..=2, &["driver"])
        },
        refused(2),
    );

    // What is on.
    case(
        "a build that leaves features out",
        says(1..=5, &["read"]),
        says(1..=5, &["driver.merge", "walk"]),
        On("protocol 5\n< driver.merge\n< walk\n> read\n"),
    );
    case(
        "a name that was added above the number",
        says(1..=5, &["assets", "big"]),
        says(1..=3, &["driver", "walk"]),
        On("protocol 3\n< driver\n> assets\n"),
    );
    case(
        "a name of the other side's features, which has it off",
        says(1..=5, &["driver", "read"]),
        says(1..=5, &["assets", "walk"]),
        On("protocol 5\n< walk\n> read\n"),
    );
    case(
        "a name of the other side's features, which has it on",
        says(1..=5, &["assets", "driver"]),
        says(1..=5, &["driver", "assets"]),
        ORDINARY,
    );
    case(
        "names that nobody has heard of",
        says(1..=5, &["assets", "toaster"]),
        says(1..=5, &["kettle.whistle", "driver"]),
        ORDINARY,
    );
    let backwards = |names: &[&'static str]| -> Vec<&'static str> {
        let backwards = names.iter().rev();
        backwards.copied().collect()
    };
    case(
        "the lists in another order",
        says(1..=5, &backwards(&HEPH)),
        says(1..=5, &backwards(&PLUGIN)),
        ALL_AT_5,
    );

    // What either side needs.
    case(
        "needs that are met, on both sides",
        needs(&["driver"], host()),
        needs(&["assets"], plugin()),
        ORDINARY,
    );
    case(
        "one name provided and needed",
        needs(&["driver"], says(1..=5, &["assets", "driver"])),
        needs(&["assets"], says(1..=5, &["driver", "assets"])),
        ORDINARY,
    );
    case(
        "a plugin needs what this heph predates",
        says(1..=3, &HEPH[..4]),
        needs(&["assets", "big"], says(1..=5, &PLUGIN)),
        refused(4),
    );
    case(
        "heph needs what this plugin predates",
        needs(&["driver", "walk"], says(1..=5, &HEPH)),
        says(1..=3, &PLUGIN[..7]),
        refused(4),
    );
    // Both have it; what they mean by it is not known to be the same.
    case(
        "a plugin needs what is above the number both trees share",
        from_tree(0xaa, 2, says(1..=5, &HEPH)),
        needs(&["big"], says(1..=5, &PLUGIN)),
        refused(4),
    );
    case(
        "a plugin needs what this heph leaves out",
        host(),
        needs(&["read"], plugin()),
        refused(4),
    );
    case(
        "a plugin needs a feature of its own",
        host(),
        needs(&["driver"], plugin()),
        refused(4),
    );
    case(
        "heph needs a feature of its own",
        needs(&["assets"], host()),
        plugin(),
        refused(4),
    );
    case(
        "a plugin provides what it needs of heph",
        says(1..=5, &[]),
        needs(&["assets"], says(1..=5, &["driver", "assets"])),
        refused(4),
    );
    case(
        "a plugin needs what nobody has heard of",
        host(),
        needs(&["toaster"], plugin()),
        refused(4),
    );
    // Listing it does not make it a feature.
    case(
        "a plugin needs what heph lists and nobody defines",
        says(1..=5, &["assets", "toaster"]),
        needs(&["toaster"], plugin()),
        refused(4),
    );
    case(
        "both sides need what is off",
        needs(&["walk"], host()),
        needs(&["read"], plugin()),
        refused(4),
    );

    // Malformed hellos, and which rule is told where two refuse.
    case(
        "a malformed hello out of range",
        host(),
        says(8..=9, &["Driver"]),
        refused(1),
    );
    case(
        "a malformed hello with a need that is off",
        host(),
        needs(&["read"], says(1..=5, &["Driver"])),
        refused(1),
    );
    case(
        "a need that is off in a hello out of range",
        host(),
        needs(&["read"], says(8..=9, &["driver"])),
        refused(2),
    );
    case(
        "two malformed hellos",
        says(1..=5, &["Assets"]),
        says(1..=5, &["Driver"]),
        refused(1),
    );
    for name in bad_names() {
        let what = format!("{name:?} in `provides`");
        let bad = says(1..=5, &["driver", &name]);
        case(&what, host(), bad, refused(1));
    }
    let bad = "driver-merge";
    let lists = [
        ("heph's `provides`", says(1..=5, &["assets", bad]), plugin()),
        ("heph's `needs`", needs(&["driver", bad], host()), plugin()),
        (
            "a plugin's `needs`",
            host(),
            needs(&["assets", bad], plugin()),
        ),
    ];
    for (list, host, plugin) in lists {
        case(&format!("a bad name in {list}"), host, plugin, refused(1));
    }
    let lists = [
        (
            "heph's `provides`",
            says(1..=5, &["assets", "read", "assets"]),
            plugin(),
        ),
        (
            "a plugin's `provides`",
            host(),
            says(1..=5, &["driver", "toaster", "toaster"]),
        ),
        (
            "heph's `needs`",
            needs(&["driver", "driver"], host()),
            plugin(),
        ),
        (
            "a plugin's `needs`",
            host(),
            needs(&["assets", "assets"], plugin()),
        ),
    ];
    for (list, host, plugin) in lists {
        case(&format!("a name twice in {list}"), host, plugin, refused(1));
    }

    // What a relay and the variables leave in heph's hello.
    for held in held_back() {
        case(held.what, held.hello, says(1..=5, &PLUGIN), held.expected);
    }
    case(
        "a guest needs what its relay does not carry",
        says(1..=5, &["read", "address", LONG]),
        needs(&["read", "assets"], says(1..=5, &PLUGIN)),
        refused(4),
    );
    case(
        "a plugin needs what HEPH_PROTOCOL_WITHOUT=read,assets took",
        says(1..=5, &["path", "address", "big", LONG]),
        needs(&["read"], says(1..=5, &PLUGIN)),
        refused(4),
    );
    case(
        "a plugin starts above HEPH_PROTOCOL_MAX=3",
        says(1..=3, &["path", "assets", "read", "address"]),
        says(4..=5, &PLUGIN),
        refused(2),
    );

    // What is shown, and no part of the agreement.
    case(
        "words in both hellos",
        Hello {
            software: "heph 1.2.3".into(),
            ..host()
        },
        Hello {
            software: "heph-plugin-sdk 0.70.2 (rust)\n\u{1b}[31m".into(),
            refusal: "protocol 1\n".into(),
            ..plugin()
        },
        ORDINARY,
    );

    // The encoding.
    for (what, bytes) in malformed() {
        let of = |side: &str| format!("{side}: {what}");
        raw(&of("heph"), bytes.clone(), plugin().encode(), refused(1));
        raw(&of("plugin"), host().encode(), bytes, refused(1));
    }
    let around = |hello: &Hello| {
        let unknown = unknown_fields();
        [&unknown[..], &hello.encode(), &unknown].concat()
    };
    raw(
        "fields that heph does not know",
        host().encode(),
        around(&plugin()),
        ORDINARY,
    );
    raw(
        "fields that the plugin does not know",
        around(&host()),
        plugin().encode(),
        ORDINARY,
    );
    // Protobuf leaves the order of the fields to whoever writes them. A hello
    // with one field each, one behind the other, is a hello with them all.
    let provides = |name| Hello {
        provides: names(&[name]),
        ..Hello::default()
    };
    let fields = [
        needs(&["read"], Hello::default()),
        provides("walk"),
        Hello {
            max: 5,
            ..Hello::default()
        },
        needs(&["assets"], Hello::default()),
        Hello {
            digests: plugin().digests,
            ..Hello::default()
        },
        provides("driver"),
        Hello {
            min: 1,
            ..Hello::default()
        },
    ];
    raw(
        "the fields in another order",
        says(1..=5, &["read", "assets"]).encode(),
        fields.iter().flat_map(Hello::encode).collect(),
        On("protocol 5\n< driver\n< walk\n> assets\n> read\n"),
    );
    // What no library writes. The hellos are short, so that what is odd in one
    // is easy to find.
    let [host, plugin] = ["assets", "driver"].map(|name| says(1..=1, &[name]).encode());
    let at_1 = On("protocol 1\n< driver\n> assets\n");
    for (what, [before, behind]) in means_the_same() {
        let odd = |hello: &[u8]| [&before[..], hello, &behind].concat();
        raw(&format!("heph: {what}"), odd(&host), plugin.clone(), at_1);
        raw(&format!("plugin: {what}"), host.clone(), odd(&plugin), at_1);
    }
    for (what, spoiled) in spoils() {
        let odd = |hello: &[u8]| [hello, &spoiled].concat();
        let rule_1 = refused(1);
        raw(&format!("heph: {what}"), odd(&host), plugin.clone(), rule_1);
        raw(
            &format!("plugin: {what}"),
            host.clone(),
            odd(&plugin),
            rule_1,
        );
    }
    // The low 32 bits of a number are the number.
    raw(
        "a `max` of 2^64 - 1 is the highest number there is",
        says(u32::MAX..=u32::MAX, &["assets"]).encode(),
        [
            &says(u32::MAX..=u32::MAX, &["driver"]).encode()[..],
            &[
                0x10, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x01,
            ],
        ]
        .concat(),
        On("protocol 4294967295\n< driver\n> assets\n"),
    );
    raw(
        "a `min` of 2^32 is 0",
        host.clone(),
        [&plugin[..], &[0x08, 0x80, 0x80, 0x80, 0x80, 0x10]].concat(),
        refused(1),
    );
    cases
}

fn answer(expected: Expected) -> Answer {
    match expected {
        On(text) => {
            let sum: [u8; 32] = Sha256::digest(text).into();
            let mut agreed = [0; 16];
            agreed.copy_from_slice(&sum[..16]);
            let number = text
                .lines()
                .next()
                .and_then(|l| l.strip_prefix("protocol "));
            let number = number.expect("a number").parse().expect("a number");
            Answer::Ok { number, agreed }
        }
        Refused { rule } => Answer::Refuse { rule },
    }
}

/// The file as the cases above make it.
fn written() -> String {
    let features = TABLE.iter().map(|f| agreement::Feature {
        added: f.since,
        side: f.side,
        name: f.name.to_owned(),
    });
    let records = cases().into_iter().map(|case| agreement::Record {
        host: case.host,
        plugin: case.plugin,
        answer: answer(case.expected),
    });
    let file = Agreement {
        features: features.collect(),
        records: records.collect(),
    };
    file.write().expect("write")
}

#[test]
#[ignore = "writes agree.vectors, which only ever grows"]
fn write_agree_vectors() {
    let here = std::env::var("CARGO_MANIFEST_DIR").expect("run by cargo");
    let path = std::path::Path::new(&here).join("agree.vectors");
    std::fs::write(path, written()).expect("write agree.vectors");
}

/// Each record of the file, with what the case it comes from shows.
#[test]
fn the_file_holds_the_cases() {
    assert!(
        written() == FILE,
        "agree.vectors is not what the cases make"
    );
}

/// The table in the file, as the build of a side at `max` has it. The class and
/// the fallback are not in the file and say nothing about an answer, so every
/// feature gets the same.
fn table(file: &Agreement, max: u32) -> Vec<&'static Feature> {
    let known = file.features.iter().filter(|f| f.added <= max);
    let compiled_in = known.map(|f| {
        let name = f.name.clone().leak();
        &*Box::leak(Box::new(feature(name, f.side, f.added)))
    });
    compiled_in.collect()
}

/// [`TABLE`] adds a class and a fallback to the features of the file, and
/// changes nothing else, so what is shown with it is shown of the file.
#[test]
fn the_table_here_is_the_one_in_the_file() {
    let file = Agreement::read(FILE.as_bytes()).expect("read");
    let here = TABLE.iter().map(|f| (f.since, f.side, f.name));
    let there = file.features.iter();
    let there = there.map(|f| (f.added, f.side, f.name.as_str()));
    assert_eq!(here.collect::<Vec<_>>(), there.collect::<Vec<_>>());
}

/// What [`agree`] makes of two encoded hellos.
fn replay(host: &[u8], plugin: &[u8], features: &[&Feature]) -> Result<Agreed, Refusal> {
    let why = |hello: Result<Hello, Malformed>| hello.and_then(|h| h.check()).err();
    match (Hello::decode(host), Hello::decode(plugin)) {
        (Ok(host), Ok(plugin)) => agree(&host, &plugin, features),
        (host, plugin) => Err(Refusal::Malformed {
            heph: why(host),
            plugin: why(plugin),
        }),
    }
}

/// The frozen answers, from the file alone. Each side reaches them with the
/// table of its own build.
#[test]
fn agree_gives_the_answers_in_the_file() {
    let file = Agreement::read(FILE.as_bytes()).expect("read");
    let cases = cases();
    assert_eq!(file.records.len(), cases.len());
    let mut wrong = Vec::new();
    for (index, record) in file.records.iter().enumerate() {
        let (host, plugin) = (&record.host, &record.plugin);
        let newest = [host, plugin].map(|hello| Hello::decode(hello).map_or(0, |h| h.max));
        for max in newest.into_iter().chain([u32::MAX]) {
            let replayed = replay(host, plugin, &table(&file, max));
            let answer = match &replayed {
                Ok(agreed) => Answer::Ok {
                    number: agreed.number(),
                    agreed: agreed.digest(),
                },
                Err(refusal) => Answer::Refuse {
                    rule: refusal.rule(),
                },
            };
            if answer != record.answer {
                let what = &cases[index].what;
                let expected = cases[index].expected;
                wrong.push(format!("{what}: {expected:?}, not {replayed:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The hellos of [`held_back`] are what heph sends.
#[test]
fn heph_says_what_the_records_of_relays_and_variables_say() {
    let full = says(1..=5, &HEPH);
    for held in held_back() {
        let switches = Switches::parse(
            held.max.map(OsStr::new),
            held.without.map(OsStr::new),
            &full,
        );
        let switches = switches.expect("parse");
        let direct = Offer {
            full: &full,
            features: TABLE,
            switches: &switches,
            over: Over::ANYTHING,
            relay: None,
        };
        let count = [3, 4, 7, 9, 10][held.relay_at as usize - 1];
        let relay = says(1..=held.relay_at, &PLUGIN[..count]);
        let own = direct.settle(&relay).expect("the relay connects");
        let carries: BTreeSet<String> = held
            .carries
            .into_iter()
            .flatten()
            .map(|n| (*n).into())
            .collect();
        let relay = Relay {
            name: "wasm.module",
            carries: &carries,
            own: &own,
        };
        let offer = Offer {
            relay: held.carries.map(|_| relay),
            ..direct
        };
        assert_eq!(offer.hello(), held.hello, "{}", held.what);
    }
}

/// Every answer a pair of hellos can get is in the file, and every class of
/// feature is on in one record and off in another.
#[test]
fn the_file_shows_everything_there_is() {
    let file = Agreement::read(FILE.as_bytes()).expect("read");
    let mut seen = BTreeSet::new();
    let mut classes = BTreeSet::new();
    for record in &file.records {
        match replay(&record.host, &record.plugin, TABLE) {
            Ok(agreed) => {
                let host = Hello::decode(&record.host).expect("decode");
                let plugin = Hello::decode(&record.plugin).expect("decode");
                for feature in TABLE {
                    let on = agreed.is_on(feature.side, feature.name);
                    classes.insert((feature.side, feature.class, on));
                }
                for ((side, _), reason) in off(&host, &plugin, TABLE, &agreed) {
                    let (side, code) = (side.word(), reason.code());
                    let upgrade = reason.upgrade().map_or("nobody", Side::word);
                    seen.insert(format!("{side} {code}, upgrade {upgrade}"));
                }
            }
            Err(Refusal::Malformed { heph, plugin }) => {
                for (side, malformed) in [("heph", heph), ("plugin", plugin)] {
                    let how = match malformed {
                        None => continue,
                        Some(Malformed::Undecodable) => "undecodable",
                        Some(Malformed::Range { min: 0, .. }) => "min 0",
                        Some(Malformed::Range { .. }) => "min above max",
                        Some(Malformed::Digests { .. }) => "digests",
                        Some(Malformed::BadName { list, .. }) => &format!("bad name in {list}"),
                        Some(Malformed::DoubleName { list, .. }) => &format!("double in {list}"),
                        // See the module's docs.
                        Some(Malformed::TooLong { .. } | Malformed::TooManyNames { .. }) => {
                            continue;
                        }
                    };
                    seen.insert(format!("1: {side} {how}"));
                }
            }
            Err(Refusal::NoNumber(no)) => {
                let how = match no {
                    NoNumber::PluginTooNew { .. } => "plugin too new",
                    NoNumber::PluginTooOld { .. } => "plugin too old",
                    NoNumber::NothingShared => "nothing shared",
                };
                seen.insert(format!("2: {how}"));
            }
            Err(Refusal::Unmet { of_heph, of_plugin }) => {
                let how = match (of_heph.is_empty(), of_plugin.is_empty()) {
                    (false, true) => "of heph",
                    (true, false) => "of the plugin",
                    _ => "of both",
                };
                seen.insert(format!("4: {how}"));
            }
        }
    }
    let mut expected: BTreeSet<String> = [
        "2: plugin too new",
        "2: plugin too old",
        "2: nothing shared",
        "4: of heph",
        "4: of the plugin",
        "4: of both",
        "heph predates, upgrade heph",
        "heph predates, upgrade plugin",
        "plugin predates, upgrade heph",
        "plugin predates, upgrade plugin",
        "heph differs, upgrade nobody",
        "plugin differs, upgrade nobody",
        "heph not_built, upgrade nobody",
        "plugin not_built, upgrade nobody",
        "heph unknown, upgrade nobody",
        "plugin unknown, upgrade nobody",
    ]
    .map(str::to_owned)
    .into();
    for side in ["heph", "plugin"] {
        for how in [
            "undecodable",
            "min 0",
            "min above max",
            "digests",
            "bad name in provides",
            "bad name in needs",
            "double in provides",
            "double in needs",
        ] {
            expected.insert(format!("1: {side} {how}"));
        }
    }
    assert_eq!(seen, expected);

    let mut expected = BTreeSet::new();
    for class in Class::ALL {
        for side in [Side::Heph, Side::Plugin] {
            // A kind is a component of the plugin's.
            if (side, class) != (Side::Heph, Class::Kind) {
                expected.extend([(side, class, true), (side, class, false)]);
            }
        }
    }
    assert_eq!(classes, expected);
}
