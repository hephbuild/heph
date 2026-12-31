//! **A plugin that was published once keeps working.** The pinned plugins of `fixtures/plugins.lock`
//! run in this tree's heph, and give what they give in the heph they were published with.
//!
//! The test is in this crate because the promise is about published bytes: nothing built from this
//! tree can stand in for them. The plugin and the heph it was published with are both downloaded, so
//! it does not matter where the plugin's source is.

mod common;

use anyhow::Context as _;
use common::Dist;
use common::pins::{self, Fixture};
use std::collections::{BTreeMap, BTreeSet};

/// Each plugin of every pinned number loads, its targets run, and a second run is a cache hit. Its
/// outputs and its cache keys are those that the heph of that number gives.
#[test]
fn every_pinned_plugin_runs() {
    let new = Dist::locate();
    for number in pins::numbers().expect("the lock") {
        let dir = tempfile::tempdir().expect("a folder for the pinned heph");
        let old = pins::place_heph(number, dir.path()).expect("the pinned heph");
        for plugin in &pins::plugins(number).expect("a pinned number") {
            let observe = |heph| {
                Fixture::new(heph, plugin, |dir| pins::place_plugin(number, plugin, dir))?.observe()
            };
            let then = observe(&old)
                .with_context(|| format!("the {plugin} plugin and the heph of number {number}"))
                .expect("they run together");
            let now = observe(&new)
                .with_context(|| format!("the {plugin} plugin of number {number} in this heph"))
                .expect("an old plugin runs");
            assert_eq!(
                then, now,
                "the {plugin} plugin of number {number} gives something else in this heph (right) \
                 than in the one it was published with"
            );
        }
    }
}

/// The lock pins heph and at least one plugin of every number. Each of them has all its files, from
/// one release.
#[test]
fn the_lock_has_every_file_of_each_number() {
    let lock = pins::lock().expect("every line is a pin");
    let numbers = pins::numbers().expect("the lock");
    assert_eq!(numbers.first(), Some(&1), "number 1 stays pinned");
    for number in numbers {
        let plugins = pins::plugins(number).expect("a plugin of each number");
        let of = |file: &str| {
            let plugin = plugins.iter().find(|plugin| {
                file == format!("plugin-{plugin}.json")
                    || file.starts_with(&format!("plugin-{plugin}-lib_"))
            });
            plugin.map_or("heph", String::as_str).to_owned()
        };
        let mut files = Vec::new();
        let mut releases: BTreeMap<String, BTreeSet<&str>> = BTreeMap::new();
        for pin in lock.iter().filter(|pin| pin.number == number) {
            files.push(pin.file().to_owned());
            let releases = releases.entry(of(pin.file())).or_default();
            releases.insert(pin.release());
        }
        files.sort();
        assert_eq!(files, pins::files_of(&plugins), "number {number}");
        for (what, releases) in releases {
            assert_eq!(
                releases.len(),
                1,
                "{what} of number {number} is of {releases:?}"
            );
        }
    }
}

#[test]
fn a_line_that_is_no_pin_is_refused() {
    let sum = "0".repeat(64);
    let release = "https://github.com/someone/their-plugin/releases/download/v1";
    let url = format!("{release}/plugin-gh.json");
    let pins = pins::parse(&format!("r1 {url} sha256={sum}\n")).expect("a pin");
    let [pin] = pins.as_slice() else {
        panic!("one line is one pin: {pins:?}");
    };
    assert_eq!((pin.file(), pin.release()), ("plugin-gh.json", release));
    for line in [
        String::new(),
        "# a comment".to_owned(),
        format!("{url} sha256={sum}"),
        format!("1 {url} sha256={sum}"),
        format!("r1  {url} sha256={sum}"),
        format!("r1 {url} sha256={sum} "),
        format!("r1 {url} sha256:{sum}"),
        format!("r1 {url} sha256={}", "0".repeat(63)),
        format!("r1 {url} sha256={}", "A".repeat(64)),
        format!("r1 {url}/more sha256={sum}"),
        format!("r1 https://example.com/v1/plugin-gh.json sha256={sum}"),
        format!("r1 https://github.com/someone/releases/download/v1/plugin-gh.json sha256={sum}"),
        // A file that is not of a release with a version can change.
        format!("r1 https://github.com/someone/their-plugin/raw/v1/plugin-gh.json sha256={sum}"),
        format!(
            "r1 https://github.com/someone/their-plugin/releases/latest/download/plugin-gh.json sha256={sum}"
        ),
    ] {
        assert!(pins::parse(&format!("{line}\n")).is_err(), "`{line}`");
    }
}
