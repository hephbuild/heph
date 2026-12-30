//! **A plugin of this tree in a heph that was published once**, the one of
//! `fixtures/plugins.lock`: it runs, or it is refused with a message that says to upgrade heph.
//! Never a crash.

mod common;

use anyhow::Context as _;
use common::pins::{self, Fixture};
use common::{Dist, describe, probe_native, sha256_file, write_manifest_declaring};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

/// Writes the manifest of this tree's `plugin` into `dir`, with `requires` and `more_kinds` beside
/// what the library has.
fn manifest(
    plugin: &str,
    dir: &Path,
    requires: Option<&Value>,
    more_kinds: &[&str],
) -> anyhow::Result<PathBuf> {
    let lib = Dist::locate().plugin(plugin);
    let probe = probe(plugin)?;
    let mut kinds: Vec<&str> = probe.kinds.iter().map(String::as_str).collect();
    kinds.extend(more_kinds);
    let path = dir.join(format!("plugin-{plugin}.json"));
    let requires = requires.unwrap_or(&probe.requires);
    write_manifest_declaring(
        &path,
        plugin,
        &lib,
        Some(&sha256_file(&lib)?),
        requires,
        &kinds,
    )?;
    Ok(path)
}

fn probe(plugin: &str) -> anyhow::Result<common::NativeProbe> {
    let options = (plugin == "go").then_some(r#"{"gotool":"host"}"#);
    probe_native(&Dist::locate().plugin(plugin), options)
}

/// heph ends with exit 1, not by a signal, and says what is missing and which side to upgrade.
fn assert_refused(fixture: &Fixture, plugin: &str, lowest: u64) {
    let out = fixture.run(&["query", "-e", "//..."]).expect("heph ran");
    let said = String::from_utf8_lossy(&out.stderr);
    let said = said.split_whitespace().collect::<Vec<_>>().join(" ");
    assert_eq!(out.status.code(), Some(1), "{}", describe(&out));
    for want in [
        format!("plugin \"{plugin}\""),
        format!("needs protocol {lowest} or newer; this heph speaks"),
        format!("Upgrade heph, or use an older release of \"{plugin}\"."),
    ] {
        assert!(said.contains(&want), "no `{want}` in {}", describe(&out));
    }
}

/// This tree's build of each plugin that is pinned of `number`, in the heph that is. Gives the
/// plugins it tried.
fn run_in_pinned(number: u32) -> Vec<&'static str> {
    let dir = tempfile::tempdir().expect("a folder for the pinned heph");
    let heph = pins::place_heph(number, dir.path()).expect("the pinned heph");
    let mut tried = Vec::new();
    for &plugin in pins::plugins(number).expect("a pinned number") {
        let fixture = Fixture::new(&heph, plugin, |dir| manifest(plugin, dir, None, &[]))
            .expect("the workspace");
        let lowest = probe(plugin)
            .expect("probe")
            .requires
            .pointer("/protocol/0")
            .and_then(Value::as_u64)
            .expect("the lowest number the plugin speaks");
        if lowest > u64::from(number) {
            assert_refused(&fixture, plugin, lowest);
        } else {
            fixture
                .observe()
                .with_context(|| format!("the {plugin} plugin in the heph of number {number}"))
                .expect("this tree's plugin runs in an old heph");
        }
        tried.push(plugin);
    }
    tried
}

#[test]
fn v1_runs() {
    assert_eq!(run_in_pinned(1), ["gh", "go"]);
}

/// The other end of [`v1_runs`], which this tree's plugins do not reach as long as they speak
/// number 1: a plugin that only speaks a number the pinned heph has not heard of.
#[test]
fn a_plugin_for_a_later_heph_is_refused() {
    let dir = tempfile::tempdir().expect("a folder for the pinned heph");
    let heph = pins::place_heph(1, dir.path()).expect("the pinned heph");
    let later = json!({"protocol": [1000, 1001]});
    let fixture = Fixture::new(&heph, "gh", |dir| manifest("gh", dir, Some(&later), &[]))
        .expect("the workspace");
    assert_refused(&fixture, "gh", 1000);
}

/// A manifest that lists a kind of component which came after the pinned heph: heph loads the
/// plugin without it, and says so where it lists the plugin.
#[test]
fn newer_kind_is_skipped() {
    const LATER: &str = "kind_of_a_later_heph";
    let dir = tempfile::tempdir().expect("a folder for the pinned heph");
    let heph = pins::place_heph(1, dir.path()).expect("the pinned heph");
    let fixture = Fixture::new(&heph, "gh", |dir| manifest("gh", dir, None, &[LATER]))
        .expect("the workspace");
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
