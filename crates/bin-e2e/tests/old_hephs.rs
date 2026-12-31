//! **A plugin that is built with this tree's SDK, in a heph that was published once**, the ones of
//! `fixtures/plugins.lock`: it runs, or it is refused with a message that says to upgrade heph.
//! Never a crash.
//!
//! The plugin is the test cdylib, which has every kind of component that an author writes most. That
//! holds for a plugin whose source is elsewhere too: which numbers it speaks, and how it says a new
//! thing to an old heph, is the SDK's.

mod common;

use anyhow::Context as _;
use common::pins::{self, Fixture, TEST_PLUGIN};
use common::{Dist, describe, probe_native, sha256_file, write_manifest_declaring};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

fn probe() -> common::NativeProbe {
    let lib = Dist::locate().test_plugin("entrypoint");
    probe_native(&lib, Some(r#"{"heard":"nowhere"}"#)).expect("probe the test plugin")
}

/// The test plugin in a workspace of `heph`'s, with `requires` in place of what the library says,
/// and `more_kinds` beside those it has.
fn fixture<'a>(heph: &'a Dist, requires: Option<&Value>, more_kinds: &[&str]) -> Fixture<'a> {
    let place = |dir: &Path| -> anyhow::Result<PathBuf> {
        let lib = Dist::locate().test_plugin("entrypoint");
        let probe = probe();
        let mut kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
        kinds.extend(more_kinds);
        let path = dir.join("test-entrypoint-plugin.json");
        let requires = requires.unwrap_or(&probe.requires);
        let sum = sha256_file(&lib)?;
        write_manifest_declaring(&path, TEST_PLUGIN, &lib, Some(&sum), requires, &kinds)?;
        Ok(path)
    };
    Fixture::new(heph, TEST_PLUGIN, place).expect("the workspace")
}

/// heph ends with exit 1, not by a signal, and says what is missing and which side to upgrade.
fn assert_refused(fixture: &Fixture, lowest: u64) {
    let out = fixture.run(&["query", "-e", "//..."]).expect("heph ran");
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    for want in [
        format!("plugin \"{TEST_PLUGIN}\""),
        format!("needs protocol {lowest} or newer; this heph speaks"),
        format!("Upgrade heph, or use an older release of \"{TEST_PLUGIN}\"."),
    ] {
        assert!(said.contains(&want), "no `{want}` in {}", describe(&out));
    }
}

/// In the heph of every pinned number, the plugin gives what it gives in this tree's.
#[test]
fn a_new_plugin_runs_in_every_pinned_heph() {
    let lowest = probe().requires;
    let lowest = lowest.pointer("/protocol/0").and_then(Value::as_u64);
    let lowest = lowest.expect("the lowest number the plugin speaks");
    let new = Dist::locate();
    let now = fixture(&new, None, &[]);
    let gives = now.observe().expect("it runs in this tree's heph");
    // Its hook hears of a failure. Which run wrote the log came with number 2.
    let hears = |run: &str| format!("//app:fails log=broken run={run}\n");
    assert_eq!(now.hears().expect("the hook"), hears("said"));

    for number in pins::numbers().expect("the lock") {
        let dir = tempfile::tempdir().expect("a folder for the pinned heph");
        let old = pins::place_heph(number, dir.path()).expect("the pinned heph");
        let then = fixture(&old, None, &[]);
        if lowest > u64::from(number) {
            assert_refused(&then, lowest);
            continue;
        }
        let gave = then
            .observe()
            .with_context(|| format!("in the heph of number {number}"))
            .expect("a new plugin runs in an old heph");
        assert_eq!(gave, gives, "in the heph of number {number} (left)");
        let run = if number < 2 { "not said" } else { "said" };
        assert_eq!(then.hears().expect("the hook"), hears(run), "{number}");
    }
}

/// The other end of [`a_new_plugin_runs_in_every_pinned_heph`], which the SDK does not reach as long
/// as it speaks number 1: a plugin that only speaks a number the pinned heph has not heard of.
#[test]
fn a_plugin_for_a_later_heph_is_refused() {
    let dir = tempfile::tempdir().expect("a folder for the pinned heph");
    let heph = pins::place_heph(1, dir.path()).expect("the pinned heph");
    let later = json!({"protocol": [1000, 1001]});
    assert_refused(&fixture(&heph, Some(&later), &[]), 1000);
}

/// A manifest that lists a kind of component which came after the pinned heph: heph loads the
/// plugin without it, and says so where it lists the plugin.
#[test]
fn newer_kind_is_skipped() {
    const LATER: &str = "kind_of_a_later_heph";
    let dir = tempfile::tempdir().expect("a folder for the pinned heph");
    let heph = pins::place_heph(1, dir.path()).expect("the pinned heph");
    let fixture = fixture(&heph, None, &[LATER]);
    fixture.observe().expect("the rest of the plugin runs");

    let out = fixture.run(&["tool", "plugin", "list"]).expect("heph ran");
    assert!(out.status.success(), "{}", describe(&out));
    let list = String::from_utf8_lossy(&out.stdout);
    assert!(
        list.lines()
            .any(|line| line.trim_start().starts_with("skipped") && line.contains(LATER)),
        "{}",
        describe(&out)
    );
}
