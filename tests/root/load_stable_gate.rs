//! Guards the native-library chokepoint (I3).
//!
//! A plugin's library is `dlopen`ed by `core.native`, the engine's own host,
//! and nowhere else: it is the one place that checks the manifest's
//! `requires` against this heph's ABI, loads only the variant the store
//! verified, and holds that store entry for as long as the library is mapped.
//! A second caller of a loader would load a library none of that applies to,
//! and keep working.
//!
//! Scoped to the root `src/` and the `src/` of each workspace member except
//! the one that defines the loader. Test code, which builds fixtures through
//! the decode helpers, is not a production load site.

use super::execrunner_gate::{repo_root, rust_files, workspace_members};

struct Loader {
    /// `load` in here is the loader: a function, or the module it is in.
    module: &'static str,
    /// The member that defines it and refers to it unqualified.
    definer: &'static str,
    /// The one file allowed to use it.
    file: &'static str,
}

const LOADERS: [Loader; 2] = [
    Loader {
        module: "load_stable",
        definer: "crates/plugin-stabby",
        file: "crates/engine/src/engine/plugin_host/native.rs",
    },
    Loader {
        module: "plugin_runtime",
        definer: "crates/plugin-runtime",
        file: "crates/engine/src/engine/plugin_host/native/protocol_load.rs",
    },
];

/// A call or an import of `load` in `module`. The module's other items (the
/// ABI check, the decode helpers) are not a load.
fn loads(module: &str, line: &str) -> bool {
    let code = line.split_once("//").map_or(line, |(code, _)| code);
    let Some((_, used)) = code.split_once(&format!("{module}::")) else {
        return false;
    };
    let items = used.strip_prefix('{').unwrap_or(used);
    let mut items = items.split([',', '}']).map(str::trim_start);
    used.starts_with('*')
        || items.any(|item| {
            let end = |c: char| !c.is_alphanumeric() && c != '_';
            item.split(end).next() == Some("load")
        })
}

#[test]
fn a_library_is_loaded_from_core_native_only() {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("read root Cargo.toml");
    let mut members = workspace_members(&manifest);
    members.push(".".to_owned());

    let mut offenders = Vec::new();
    for member in members {
        let mut files = Vec::new();
        rust_files(&root.join(&member).join("src"), &mut files);
        for file in files {
            let Ok(text) = std::fs::read_to_string(&file) else {
                continue;
            };
            for loader in LOADERS {
                if member == loader.definer || file == root.join(loader.file) {
                    continue;
                }
                for (n, line) in text.lines().enumerate() {
                    if loads(loader.module, line) {
                        offenders.push(format!("{}:{}", file.display(), n + 1));
                    }
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these load a plugin library outside `core.native`, so no \
         `requires` check, store verification or store hold applies to it:\n  {}\n\n\
         Load a plugin through a manifest (`Engine::register_plugins`); a tool \
         that inspects a library belongs next to `NativeHost`.",
        offenders.join("\n  ")
    );
}

/// The gate means something only while each loader is really used there.
#[test]
fn core_native_uses_each_loader() {
    for Loader { module, file, .. } in LOADERS {
        let text = std::fs::read_to_string(repo_root().join(file)).expect("read the loader");
        assert!(
            text.lines().any(|line| loads(module, line)),
            "{file} no longer uses `{module}::load`: name the file that does"
        );
    }
}

#[test]
fn loads_matches_calls_and_imports_only() {
    let stable = |code| loads("load_stable", code);
    assert!(stable("hplugin_stabby::load_stable::load("));
    assert!(stable("use hplugin_stabby::load_stable::load;"));
    assert!(stable(
        "use hplugin_stabby::load_stable::{decode_drivers, load};"
    ));
    assert!(stable("use hplugin_stabby::load_stable::{load as open};"));
    assert!(stable("use hplugin_stabby::load_stable::*;"));
    assert!(!stable(
        "hplugin_stabby::load_stable::accepted_plugin_abi()"
    ));
    assert!(!stable(
        "use hplugin_stabby::load_stable::{decode_drivers, loaded};"
    ));
    assert!(!stable("hplugin_stabby::load_stable::LoadedComponents {"));

    let host = |code| loads("plugin_runtime", code);
    assert!(host("use hplugin_runtime::load::{self, Load};"));
    assert!(host("use hplugin_runtime::{load::load, logs};"));
    assert!(!host(
        "use hplugin_runtime::logs; // not plugin_runtime::load"
    ));
}
