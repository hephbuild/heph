//! Every shipped plugin cdylib allocates through mimalloc, and macOS builds of
//! it carry the setting that makes a second copy in one process sound.
//!
//! Neither is visible in a build that lacks it: a plugin without the allocator
//! is only slower, and one without the setting crashes only on macOS, only once
//! both copies have run on one thread.

use crate::execrunner_gate::{repo_root, workspace_members};

#[test]
fn every_shipped_plugin_uses_mimalloc() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("root manifest");
    let shipped: Vec<String> = workspace_members(&manifest)
        .into_iter()
        .filter(|m| m.starts_with("crates/plugin-") && m.ends_with("-cdylib"))
        .filter(|m| m != "crates/plugin-entrypoint-test-cdylib")
        .collect();
    assert!(!shipped.is_empty(), "no plugin cdylib in the workspace");
    for member in shipped {
        let lib = std::fs::read_to_string(root.join(&member).join("src/lib.rs"))
            .unwrap_or_else(|e| panic!("read {member}/src/lib.rs: {e}"));
        assert!(
            lib.contains("\nhallocator::install!();\n"),
            "{member} does not install heph's allocator (`hallocator::install!()`)"
        );
    }
}

/// The allocator is each plugin's own choice, so nothing a plugin author links
/// brings heph's: a second `#[global_allocator]` in one library does not
/// compile. The test cdylib stays on the system allocator for the same reason:
/// `bin-e2e` loads it into the shipped binary, which proves the two mix.
#[test]
fn the_sdk_leaves_the_allocator_to_the_plugin() {
    let root = repo_root();
    let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
    let deps = |name: &str| -> Vec<String> {
        let entry = lock
            .split("[[package]]")
            .find(|p| p.contains(&format!("\nname = \"{name}\"\n")) && !p.contains("\nsource = "))
            .unwrap_or_else(|| panic!("{name} is not a workspace package in Cargo.lock"));
        let list = entry.split_once("dependencies = [").map_or("", |(_, l)| l);
        list.lines()
            .filter_map(|l| l.trim().strip_prefix('"')?.split(['"', ' ']).next())
            .map(str::to_string)
            .collect()
    };
    let workspace: std::collections::BTreeSet<&str> = lock
        .split("[[package]]")
        .filter(|p| !p.contains("\nsource = "))
        .filter_map(|p| p.split_once("name = \"")?.1.split('"').next())
        .collect();
    for start in ["plugin-sdk", "plugin-entrypoint-test-cdylib"] {
        let mut seen = std::collections::BTreeSet::new();
        let mut todo = vec![start.to_string()];
        while let Some(name) = todo.pop() {
            assert!(
                name != "allocator" && name != "mimalloc",
                "{start} reaches `{name}`: a plugin built on it could not pick its own allocator"
            );
            if workspace.contains(name.as_str()) && seen.insert(name.clone()) {
                todo.extend(deps(&name));
            }
        }
        assert!(seen.len() > 1, "{start} has no workspace dependency");
    }
}

/// This reads what cargo gives a build in this checkout. What a shipped
/// artifact was built with shows in `bin-e2e`, which loads the pair.
#[cfg(target_os = "macos")]
#[test]
fn a_macos_build_gives_each_mimalloc_its_own_key() {
    let flags = std::env::var("CFLAGS_aarch64_apple_darwin").unwrap_or_default();
    assert!(
        flags.contains("-DMI_HAS_TLS_SLOT=0"),
        "CFLAGS_aarch64_apple_darwin is {flags:?}: a plugin and the host would share \
         mimalloc's thread-local slots and crash"
    );
}
