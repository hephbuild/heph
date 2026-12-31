//! Which entry of a library is used, once there is a second C layer.

use super::*;

/// What a heph that knows a second layer passes to [`find`].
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

/// A library with these entries. Each answers with its number.
fn library(dir: &Dir, name: &str, entries: &[(&str, i32)]) -> PathBuf {
    let entry = |(name, n)| format!("int {name}(void) {{ return {n}; }}\n");
    let source: String = entries.iter().copied().map(entry).collect();
    dir.c(name, &source, &[])
}

/// The layer that was found, and what its entry answers.
fn found(known: &[Known], path: &Path) -> (u32, i32) {
    let (known, symbol) = find(known, path).unwrap_or_else(|e| panic!("{e}"));
    (known.layer, answer(symbol))
}

const ONE: (&str, i32) = ("heph_plugin_connect", 1);
const SECOND: (&str, i32) = ("heph_plugin_connect_2", 2);
const THIRD: (&str, i32) = ("heph_plugin_connect_3", 3);

#[test]
fn the_newest_known_entry_is_used() {
    let dir = Dir::new();
    let both = library(&dir, "both", &[ONE, SECOND, THIRD]);
    assert_eq!(found(TWO, &both), (2, 2));
    // An older heph, with the same library.
    assert_eq!(found(KNOWN, &both), (1, 1));
}

#[test]
fn the_older_entry_is_enough() {
    let dir = Dir::new();
    let old = library(&dir, "old", &[ONE]);
    assert_eq!(found(TWO, &old), (1, 1));
    let new = library(&dir, "new", &[SECOND]);
    assert_eq!(found(TWO, &new), (2, 2));
}

/// This holds also for a library that has the entry of the interface before the
/// C layer: heph is too old, not the plugin.
#[test]
fn a_later_entry_only_needs_a_newer_heph() {
    let dir = Dir::new();
    let new = library(&dir, "new", &[SECOND, ("heph_plugin_create", 0)]);
    let error = load(&new).expect_err("this heph does not know it");
    assert!(matches!(error.reason, Reason::TooNew { layer: 2 }));
    let text = "it needs a newer heph than this one. Upgrade heph, or use an older release of the \
                plugin";
    assert_eq!(error.reason.to_string(), text);
    let third = library(&dir, "third", &[THIRD]);
    let reason = find(TWO, &third).expect_err("nor does the next one know this");
    assert!(matches!(reason, Reason::TooNew { layer: 3 }));
}
