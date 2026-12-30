//! **A plugin that was published once keeps loading.** The pinned builds of `fixtures/plugins.lock`
//! run in this tree's heph, and give what this tree's own build of the plugin gives.
//!
//! Here because the promise is about published bytes: nothing built from this tree can break it.

mod common;

use anyhow::Context as _;
use common::pins::{self, Fixture, PINNED};
use common::{Dist, sha256_file, write_manifest};
use std::collections::{BTreeMap, BTreeSet};

/// Each plugin that is pinned of `number` loads, its targets run, and a second run hits. Its
/// outputs and its cache keys are those of this tree's build of it, with what came after `number`
/// turned off. Gives the plugins it ran.
fn run_pinned(number: u32) -> Vec<&'static str> {
    let dist = Dist::locate();
    let mut ran = Vec::new();
    for &plugin in pins::plugins(number).expect("a pinned number") {
        let pinned = Fixture::new(&dist, plugin, |dir| pins::place_plugin(number, plugin, dir))
            .and_then(|fixture| fixture.observe())
            .with_context(|| format!("the {plugin} plugin pinned of number {number}"))
            .expect("an old plugin runs");

        let own = Fixture::new(&dist, plugin, |dir| {
            let lib = dist.plugin(plugin);
            let manifest = dir.join(format!("plugin-{plugin}.json"));
            write_manifest(&manifest, plugin, &lib, Some(&sha256_file(&lib)?))?;
            Ok(manifest)
        })
        .and_then(|fixture| fixture.protocol_max(number).observe())
        .with_context(|| format!("this tree's {plugin} plugin at number {number}"))
        .expect("this tree's plugin runs");

        assert_eq!(
            pinned, own,
            "the {plugin} plugin pinned of number {number} (left) and this tree's differ. If a key was \
             moved on purpose: docs/PLUGIN_PROTOCOL.md, \"Pinning a published build\""
        );
        ran.push(plugin);
    }
    ran
}

#[test]
fn r1_runs() {
    assert_eq!(run_pinned(1), ["gh", "go"]);
}

/// The lock has, of every number, one release's files for every platform, and nothing that no test
/// runs.
#[test]
fn the_lock_has_every_file_of_each_number() {
    let lock = pins::lock().expect("every line is a pin");
    let mut files: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    let mut releases: BTreeMap<u32, BTreeSet<&str>> = BTreeMap::new();
    for pin in &lock {
        files
            .entry(pin.number)
            .or_default()
            .push(pin.file().to_owned());
        releases
            .entry(pin.number)
            .or_default()
            .insert(pin.release());
    }
    for files in files.values_mut() {
        files.sort();
    }
    let want: BTreeMap<u32, Vec<String>> = PINNED
        .iter()
        .map(|(number, plugins)| (*number, pins::files_of(plugins)))
        .collect();
    assert_eq!(files, want);
    for (number, releases) in releases {
        assert_eq!(releases.len(), 1, "number {number} is of {releases:?}");
    }
}

#[test]
fn a_line_that_is_no_pin_is_refused() {
    let url = "https://github.com/hephbuild/heph-artifacts-v1/releases/download/v1/plugin-gh.json";
    let sum = "0".repeat(64);
    assert_eq!(
        pins::parse(&format!("r1 {url} sha256={sum}\n"))
            .expect("a pin")
            .len(),
        1
    );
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
    ] {
        assert!(pins::parse(&format!("{line}\n")).is_err(), "`{line}`");
    }
}
