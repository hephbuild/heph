//! Guards the native-library chokepoint.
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

use super::execrunner_gate::{repo_root, rust_files, with_the_engine, workspace_members};

/// The members that this says nothing of: the one that defines the loader and
/// refers to it unqualified, and one that only tests depend on
/// (`plugin_library_gate` holds that).
const BESIDES: &[&str] = &["crates/plugin-runtime", "crates/plugin-testkit"];

/// The one file allowed to use the loader.
const FILE: &str = "crates/engine/src/engine/plugin_host/native/protocol_load.rs";

/// A call or an import of `plugin_runtime`'s `load`: the module, or the function in
/// it. The crate's other items are not a load.
fn loads(line: &str) -> bool {
    let code = line.split_once("//").map_or(line, |(code, _)| code);
    let Some((_, used)) = code.split_once("plugin_runtime::") else {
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
    members.retain(|member| !BESIDES.contains(&&**member));
    let mut files = Vec::new();
    for member in members {
        rust_files(&root.join(&member).join("src"), &mut files);
    }
    for file in with_the_engine(files) {
        if file == root.join(FILE) {
            continue;
        }
        let text = std::fs::read_to_string(&file).expect("a source");
        for (n, line) in text.lines().enumerate() {
            if loads(line) {
                offenders.push(format!("{}:{}", file.display(), n + 1));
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

/// The gate means something only while the loader is really used there.
#[test]
fn core_native_uses_the_loader() {
    let text = std::fs::read_to_string(repo_root().join(FILE)).expect("read the loader");
    assert!(
        text.lines().any(loads),
        "{FILE} no longer uses `plugin_runtime::load`: name the file that does"
    );
}

#[test]
fn loads_matches_calls_and_imports_only() {
    assert!(loads("hplugin_runtime::load::load("));
    assert!(loads("use hplugin_runtime::load::{self, Load};"));
    assert!(loads("use hplugin_runtime::{load::load, logs};"));
    assert!(loads("use hplugin_runtime::{logs, load};"));
    assert!(loads("use hplugin_runtime::{load as open};"));
    assert!(loads("use hplugin_runtime::*;"));
    // Of a plugin that is linked in: for tests, which have `plugin-testkit`.
    assert!(loads("hplugin_runtime::load::linked::<P>(&load, runtime)"));
    assert!(!loads("use hplugin_runtime::{logs, loaded};"));
    assert!(!loads(
        "use hplugin_runtime::logs; // not plugin_runtime::load"
    ));
}
