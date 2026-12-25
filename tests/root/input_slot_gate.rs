//! Guards that every first-party driver says which slot each input fills.
//!
//! An input with no `slot` still has a sound cache key: the record binds its
//! `origin_id`, its position and its producer's address instead. So a driver
//! that forgets the field works and passes its own tests, and every rename or
//! reorder of its targets' deps misses the cache (`docs/CACHE_KEYS.md`).
//!
//! The rule: non-test code of a workspace crate writes neither `slot: None`
//! nor `Input::standard(`, which leaves the slot out. A text scan, no build.

use super::cache_tier_gate::non_test;
use super::execrunner_gate::{repo_root, rust_files, workspace_members};

/// Files that may, and why.
const EXEMPT: &[(&str, &str)] = &[
    (
        "crates/plugin/src/driver.rs",
        "defines `Input::standard`, which third-party plugins call",
    ),
    (
        "crates/engine/src/engine/credential.rs",
        "its inputs only collect what a credential's tools hand down; they reach no key",
    ),
    (
        "crates/engine/src/engine/sandbox_cleaner.rs",
        "its `slot` is a sandbox pool reservation, not an input's",
    ),
    (
        "crates/plugin-go/src/plugingo/driver_golist.rs",
        "its run writes the address of each dep's producer into `package_addrs.bin`, so the key \
         must hold it",
    ),
    (
        "crates/plugin-entrypoint-test-cdylib/src/lib.rs",
        "a test plugin, standing in for a third-party one that states no slot",
    ),
];

/// The 1-based lines of `code` that build an input without a slot.
fn slotless(code: &str) -> Vec<usize> {
    code.lines()
        .enumerate()
        .filter(|(_, line)| {
            let code = line.split_once("//").map_or(*line, |(code, _)| code);
            code.contains("slot: None") || code.contains("Input::standard(")
        })
        .map(|(i, _)| i + 1)
        .collect()
}

#[test]
fn every_first_party_input_states_its_slot() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let members = workspace_members(&manifest);
    let mut stated = 0usize;
    let mut offenders = Vec::new();
    for member in &members {
        let mut files = Vec::new();
        rust_files(&root.join(member).join("src"), &mut files);
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            let rel = file
                .strip_prefix(&root)
                .unwrap_or(&file)
                .display()
                .to_string();
            if EXEMPT.iter().any(|(path, _)| *path == rel) {
                continue;
            }
            let code = non_test(&text);
            stated += code.matches("slot: Some(").count();
            offenders.extend(slotless(&code).into_iter().map(|n| format!("{rel}:{n}")));
        }
    }
    // exec, group, template, the go and oci drivers, ...: 26 when written.
    assert!(
        stated > 20,
        "found only {stated} inputs that state a slot: the pattern no longer matches how drivers \
         build their inputs, and this gate is scanning almost nothing"
    );
    assert!(
        offenders.is_empty(),
        "these build an `Input` with no slot, so renaming or reordering a dep of their targets \
         misses the cache:\n  {}\n\nWrite the `Input {{ … }}` out with \
         `slot: Some(InputSlot::new(\"<option>\", \"<name in it>\"))`. If the run's result depends \
         on the order of a list, name each entry by its position. If the run writes its \
         producer's address, or the input reaches no cache key, add the file to EXEMPT with the \
         reason.",
        offenders.join("\n  ")
    );
}

/// An exemption whose file no longer needs it leaves the list.
#[test]
fn the_exemptions_are_current() {
    let root = repo_root();
    for (path, why) in EXEMPT {
        let text = std::fs::read_to_string(root.join(path))
            .unwrap_or_else(|e| panic!("exempt file {path} ({why}): {e}"));
        assert!(
            !slotless(&non_test(&text)).is_empty(),
            "{path} is exempt ({why}) but no longer needs to be: drop it from EXEMPT"
        );
    }
}

#[test]
fn slotless_reads_code_not_prose() {
    let code = "Input {\n    slot: None,\n}\n// slot: None\nlet i = Input::standard(\n\
                /// see `Input::standard(…)`\nslot: Some(x),\n";
    assert_eq!(slotless(code), [2, 5]);
}
