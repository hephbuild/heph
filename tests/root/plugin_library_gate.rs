//! Guards who opens a plugin's library.
//!
//! Only the crate `plugin-link-native` opens it, and only `plugin-runtime`'s
//! `load` calls that crate. `core.native` calls `load`: it checks the manifest,
//! takes only what the plugin store verified, and holds the store's entry for as
//! long as the library is mapped. A library that is opened anywhere else also
//! works, but without these protections.
//!
//! `load_stable_gate` checks that only `core.native` loads a plugin.
//!
//! This gate reads the manifest and the `src/` of the root package and of each
//! member. Integration tests may load what they have built.

use super::execrunner_gate::{repo_root, rust_files, with_the_engine, workspace_members};
use std::path::Path;

/// Something that only a few files may use. `by` lists them: each entry is a
/// file, or a prefix of the allowed paths.
struct Kept {
    /// The crate's name in a manifest. It stays the same when the manifest
    /// renames the crate for the code.
    dependency: Option<&'static str>,
    uses: fn(&[&str]) -> bool,
    by: &'static [&'static str],
    instead: &'static str,
}

const LINK: &str = "crates/plugin-link-native/";
const HOST_LOAD: &str = "crates/plugin-runtime/src/load.rs";
const NATIVE: &str = "crates/engine/src/engine/plugin_host/native";
const TESTKIT: &str = "crates/plugin-testkit/";

const KEPT: [Kept; 4] = [
    Kept {
        dependency: Some("libloading"),
        uses: opens,
        by: &[LINK],
        instead: "only `plugin-link-native` opens a library",
    },
    Kept {
        dependency: Some("plugin-link-native"),
        uses: |code| code.contains(&"plugin_link_native"),
        by: &[LINK, HOST_LOAD, "crates/plugin-runtime/Cargo.toml"],
        instead: "only `plugin_runtime::load` asks for a library to be opened: it \
                  starts the process supervisor first",
    },
    Kept {
        dependency: None,
        uses: |code| takes(code, "plugin_runtime", "load"),
        by: &[NATIVE, TESTKIT],
        instead: "load a plugin through a manifest (`Engine::register_plugins`): \
                  only `core.native` checks it and holds its store entry",
    },
    Kept {
        dependency: Some("plugin-testkit"),
        // A use in the code is not checked: a crate's own tests are in its
        // `src/` too.
        uses: |_| false,
        by: &[TESTKIT],
        instead: "`plugin-testkit` loads plugins that nothing has checked: only \
                  tests may, so it is a dev-dependency",
    },
];

/// The names and punctuation of `code`, without its line comments.
fn tokens(code: &str) -> Vec<&str> {
    let mut all = Vec::new();
    for line in code.lines() {
        let mut rest = line.split_once("//").map_or(line, |(code, _)| code);
        while let Some(first) = rest.chars().next() {
            let named = |c: char| c.is_alphanumeric() || c == '_';
            let end = match named(first) {
                true => rest.find(|c| !named(c)).unwrap_or(rest.len()),
                false => first.len_utf8(),
            };
            let (token, after) = rest.split_at(end);
            if !first.is_whitespace() {
                all.push(token);
            }
            rest = after;
        }
    }
    all
}

fn opens(code: &[&str]) -> bool {
    let calls = |name: &str| code.windows(2).any(|two| *two == [name, "("]);
    code.contains(&"libloading") || calls("dlopen") || calls("dlmopen")
}

/// Whether `code` names `item` of the crate `of`, or imports everything from it.
/// The workspace puts an `h` before the names of some crates.
fn takes(code: &[&str], of: &str, item: &str) -> bool {
    let taken = |name: &str| name == item || name == "*";
    (0..code.len()).any(|at| {
        let [krate, ":", ":", after @ ..] = &code[at..] else {
            return false;
        };
        if krate.strip_prefix('h').unwrap_or(krate) != of {
            return false;
        }
        if after.first() != Some(&"{") {
            return after.first().is_some_and(|name| taken(name));
        }
        let mut depth = 0;
        for two in after.windows(2) {
            match two[0] {
                "{" => depth += 1,
                "}" => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return false;
            }
            if depth == 1 && matches!(two[0], "{" | ",") && taken(two[1]) {
                return true;
            }
        }
        false
    })
}

/// Whether a manifest depends on `name`, renamed or not, for more than its
/// tests.
fn depends(manifest: &str, name: &str) -> bool {
    let mut for_tests = false;
    manifest.lines().any(|line| {
        let line = line.split_once('#').map_or(line, |(line, _)| line).trim();
        let begins = line.starts_with('[');
        if begins {
            for_tests = line.contains("dev-dependencies");
        }
        let table = begins && line.trim_end_matches(']').ends_with(name);
        let key = line.split(['=', '.']).next().unwrap_or(line).trim();
        let named = table || key == name || line.contains(&format!("package = \"{name}\""));
        named && !for_tests
    })
}

fn allowed(kept: &Kept, file: &str) -> bool {
    kept.by.iter().any(|by| file.starts_with(by))
}

/// Each file that the gate reads, with its text.
fn files() -> Vec<(String, String)> {
    let root = repo_root();
    let manifest = std::fs::read_to_string(root.join("Cargo.toml")).expect("the root's manifest");
    let mut found = vec![root.join("Cargo.toml")];
    rust_files(&root.join("src"), &mut found);
    for member in workspace_members(&manifest) {
        found.push(root.join(&member).join("Cargo.toml"));
        rust_files(&root.join(&member).join("src"), &mut found);
    }
    let read = |path: &Path| {
        let text = std::fs::read_to_string(path).expect("a source");
        let name = path.strip_prefix(&root).expect("below the root");
        (name.display().to_string(), text)
    };
    with_the_engine(found).iter().map(|p| read(p)).collect()
}

fn has(kept: &Kept, file: &str, text: &str) -> bool {
    match file.ends_with(".rs") {
        true => (kept.uses)(&tokens(text)),
        false => kept.dependency.is_some_and(|name| depends(text, name)),
    }
}

#[test]
fn only_the_one_loader_opens_a_plugins_library() {
    let mut wrong = Vec::new();
    for (file, text) in files() {
        for kept in &KEPT {
            if !allowed(kept, &file) && has(kept, &file, &text) {
                wrong.push(format!("{file}: {}", kept.instead));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// If the allowed files no longer matched the rules, the gate would check
/// nothing.
#[test]
fn the_loader_is_where_the_rules_have_it() {
    let read = |file: &str| std::fs::read_to_string(repo_root().join(file)).expect(file);
    let [opens, asks, ..] = &KEPT;
    for (kept, file) in [
        (opens, "crates/plugin-link-native/src/lib.rs"),
        (opens, "crates/plugin-link-native/Cargo.toml"),
        (asks, HOST_LOAD),
        (asks, "crates/plugin-runtime/Cargo.toml"),
    ] {
        assert!(has(kept, file, &read(file)), "{file} has nothing of it");
    }
    let native = format!("{NATIVE}.rs");
    assert!(repo_root().join(&native).exists(), "{native} is gone");
}

#[test]
fn what_the_rules_find() {
    let [opens, _, loads, testkit] = &KEPT;
    let cases = [
        (opens, "use libloading::os::unix::Library;", true),
        (opens, "unsafe { libc::dlopen(path, 0) }", true),
        (opens, "// as `dlopen(` and libloading do", false),
        (opens, "let dlopen = 1;", false),
        (loads, "plugin_runtime::load::load(path, &load, at)", true),
        (loads, "use hplugin_runtime::load::{self, Load};", true),
        (loads, "use hplugin_runtime::load;", true),
        (loads, "use hplugin_runtime::*;", true),
        (loads, "use hplugin_runtime::{logs, load as open};", true),
        (
            loads,
            "use hplugin_runtime::{\n    logs::{a, b},\n    load::load,\n};",
            true,
        ),
        (loads, "use hplugin_runtime::{logs::{load, b}, run};", false),
        (loads, "use hplugin_runtime::logs; load::load()", false),
        (loads, "hplugin_runtime::load_filter()", false),
        (loads, "use crate::plugin_host::native;", false),
    ];
    for (kept, code, found) in cases {
        assert_eq!(has(kept, "a.rs", code), found, "{code}");
    }
    for (manifest, found) in [
        ("libloading = \"0.9\"", true),
        ("libloading.workspace = true", true),
        ("dl = { package = \"libloading\", version = \"0.9\" }", true),
        ("[dependencies.libloading]", true),
        ("[dev-dependencies]\nlibloading = \"0.9\"", false),
        ("[dev-dependencies.libloading]", false),
        (
            "[target.'cfg(unix)'.dev-dependencies]\nlibloading = \"0.9\"",
            false,
        ),
        (
            "[dev-dependencies]\nlog = \"0.4\"\n[dependencies]\nlibloading = \"0.9\"",
            true,
        ),
        ("# libloading = \"0.9\"", false),
        ("stabby = { features = [\"libloading\"] }", false),
    ] {
        assert_eq!(has(opens, "Cargo.toml", manifest), found, "{manifest}");
    }
    let of = |table| format!("[{table}]\nplugin-testkit = {{ path = \"../plugin-testkit\" }}");
    for (table, found) in [
        ("dependencies", true),
        ("build-dependencies", true),
        ("dev-dependencies", false),
    ] {
        assert_eq!(has(testkit, "Cargo.toml", &of(table)), found, "{table}");
    }
}
