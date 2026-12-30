//! Guards the native-library chokepoint (I3).
//!
//! A plugin's library is `dlopen`ed by `core.native`, the engine's own host,
//! and nowhere else: it is the one place that checks the manifest's
//! `requires` against this heph's ABI, loads only the variant the store
//! verified, and holds that store entry for as long as the library is mapped.
//! A second caller of `load_stable::load` would load a library none of that
//! applies to, and keep working.
//!
//! Scoped to the root `src/` and the `src/` of each workspace member except
//! `crates/plugin-stabby`, which defines the function. Test code, which builds
//! fixtures through the decode helpers, is not a production load site.

use super::execrunner_gate::{repo_root, rust_files, workspace_members};

/// The one file allowed to load a plugin library.
const LOADER: &str = "crates/engine/src/engine/plugin_host/native.rs";

/// The member that defines `load_stable` and refers to it unqualified.
const DEFINER: &str = "crates/plugin-stabby";

/// A call or an import of the load entry point. The module's other items
/// (the ABI check, the decode helpers) are not a load.
fn loads(code: &str) -> bool {
    code.contains("load_stable::load(")
        || code.contains("load_stable::load;")
        || code.contains("load_stable::*")
        || code.split_once("load_stable::{").is_some_and(|(_, list)| {
            list.split([',', '}'])
                .any(|item| item.split_whitespace().next() == Some("load"))
        })
}

#[test]
fn load_stable_is_called_from_core_native_only() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let mut dirs = vec![root.join("src")];
    dirs.extend(
        workspace_members(&manifest)
            .iter()
            .filter(|m| m.as_str() != DEFINER)
            .map(|m| root.join(m).join("src")),
    );

    let mut offenders = Vec::new();
    for dir in dirs {
        let mut files = Vec::new();
        rust_files(&dir, &mut files);
        for file in files {
            let rel = file.strip_prefix(&root).unwrap_or(&file).to_path_buf();
            if rel == std::path::Path::new(LOADER) {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for (n, line) in text.lines().enumerate() {
                let code = line.split_once("//").map_or(line, |(code, _)| code);
                if loads(code) {
                    offenders.push(format!("{}:{}", rel.display(), n + 1));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these load a plugin library outside `core.native` ({LOADER}), so no \
         `requires` check, store verification or store hold applies to it:\n  {}\n\n\
         Load a plugin through a manifest (`Engine::register_plugins`); a tool \
         that inspects a library belongs next to `NativeHost`.",
        offenders.join("\n  ")
    );
}

/// The gate means something only while the loader really calls it.
#[test]
fn core_native_calls_load_stable() {
    let text = std::fs::read_to_string(repo_root().join(LOADER)).expect("read the loader");
    assert!(
        text.lines()
            .any(|l| loads(l.split_once("//").map_or(l, |(code, _)| code))),
        "{LOADER} no longer calls `load_stable::load`: move LOADER to the file \
         that does"
    );
}

#[test]
fn loads_matches_calls_and_imports_only() {
    assert!(loads("hplugin_stabby::load_stable::load("));
    assert!(loads("use hplugin_stabby::load_stable::load;"));
    assert!(loads(
        "use hplugin_stabby::load_stable::{decode_drivers, load};"
    ));
    assert!(loads("use hplugin_stabby::load_stable::{load as open};"));
    assert!(loads("use hplugin_stabby::load_stable::*;"));
    assert!(!loads("hplugin_stabby::load_stable::accepted_plugin_abi()"));
    assert!(!loads(
        "use hplugin_stabby::load_stable::{decode_drivers, loaded};"
    ));
    assert!(!loads("hplugin_stabby::load_stable::LoadedComponents {"));
}
