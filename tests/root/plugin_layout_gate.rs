//! Guards that a plugin does not know how heph lays things out.
//!
//! A built plugin keeps working under a later heph. That heph may move its
//! stage, its home, the files it writes into a sandbox and the variables its
//! agent reads. So the code that is compiled into a plugin (`plugin-sdk` and the
//! plugin crates) names none of them. heph sends the plugin what it needs.
//!
//! What it scans: the non-test code of those crates' `src/`, identifiers and
//! string literals. Comments may explain heph's layout.

use super::execrunner_gate::repo_root;
use super::plugin_agnostic_gate::{Scanned, non_test_sources};
use std::path::Path;

/// Forbidden identifiers: the constants that name heph's layout, and a walk
/// (`git_only`) that skips heph's directories without receiving their names.
const IDENTS: [&str; 4] = ["HEPH_DIR_PREFIX", "SOCK_ENV", "PATH_SUFFIX_ENV", "git_only"];

/// Constructors of a walk's ignore set that put heph's own prefix in it.
const IGNORES: [&str; 2] = ["Ignore::new(", "Ignore::default("];

/// The word in a literal that names heph's layout, if there is one.
fn literal_names(text: &str) -> Option<&'static str> {
    // `.hephconfig` is the user's file, not heph's layout.
    let home = text
        .match_indices(".heph")
        .any(|(at, found)| !text.split_at(at + found.len()).1.starts_with("config"));
    let part = |name: &str| text.split('/').any(|part| part == name);
    if home {
        Some(".heph")
    } else if text.contains("source_map.json") {
        Some("source_map.json")
    } else if text.contains("HEPH_RUNNER_") {
        Some("HEPH_RUNNER_")
    } else if part("plugin-state") {
        Some("plugin-state")
    } else if part("stage") {
        Some("stage")
    } else {
        None
    }
}

/// The words in a line of code that name heph's layout.
fn code_names(code: &str) -> Vec<&'static str> {
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let is = |name: &str| code.split(|c| !is_word(c)).any(|ident| ident == name);
    let idents = IDENTS.into_iter().filter(|name| is(name));
    let ignores = IGNORES.into_iter().filter(|call| code.contains(call));
    // Only the module `hdriver_support::stage` counts. A field or a variable may have the name:
    // Docker has stages, and so do heph's diagnostics.
    let module = code.match_indices("stage").any(|(at, found)| {
        let (before, rest) = code.split_at(at);
        let after = rest.split_at(found.len()).1;
        !before.ends_with(is_word) && (after.starts_with("::") || after.starts_with(" as "))
    });
    let module = module.then_some("stage");
    module.into_iter().chain(idents).chain(ignores).collect()
}

/// The exceptions for literals: the file, the allowed part of the literal, and the reason.
const ALLOWED: [(&str, &str, &str); 10] = [
    (
        "crates/plugin-go/src/plugingo/gocache.rs",
        ".heph-gocache",
        "the name the plugin gives its own Go cache in a target's sandbox",
    ),
    (
        "crates/plugin-go/src/plugingo/addr_util.rs",
        ".heph-gocache",
        "the same directory, made by a target's own script. The script is in the target's key",
    ),
    (
        "crates/plugin-go/src/plugingo/delve.rs",
        "~/.heph/plugins/go/plugin-go.json",
        "an example of the user's own configuration, in a message: nothing reads the path. The \
         message is in a target's key",
    ),
    (
        "crates/plugin-test-fixture/src/errors.rs",
        "stage",
        "what a diagnostic calls the part of a build it is of, and no directory",
    ),
    (
        "crates/plugin-go/src/plugingo/driver_golist.rs",
        "source_map.json",
        "only a driver linked into heph reads the file; over the interface heph sends the map, and a \
         run without one fails",
    ),
    (
        "crates/plugin-go-cdylib/src/lib.rs",
        "plugin-state",
        "removes the cache that an older heph's plugin left in the home. In any other layout it \
         removes nothing",
    ),
    (
        "crates/plugin-go/src/plugingo/driver_format.rs",
        ".heph-format-files",
        "a file of the driver's own, in the sandbox of its own run, for `heph-govet`",
    ),
    (
        "crates/plugin-oci/src/pluginoci/platform.rs",
        ".heph-oci-blobs",
        "the name the plugin gives its own blob store in a target's sandbox",
    ),
    (
        "crates/plugin-oci/src/pluginoci/docker_build.rs",
        ".heph/ctx",
        "a directory the plugin makes in a build's context, which a Dockerfile reads by \
         `CTX_BY_PLATFORM`",
    ),
    (
        "crates/plugin-oci/src/pluginoci/auth.rs",
        ".heph-docker-helper-stdin-{}-{n}",
        "a temporary file of the plugin's own",
    ),
];

/// `plugin-sdk`, what it re-exports of `host-api`, and every plugin that is built
/// as a library: `plugin-x-cdylib` and the `plugin-x` it is made of.
fn crates() -> Vec<String> {
    let dir = repo_root().join("crates");
    let mut out = ["host-api", "plugin-sdk", "plugin-example"]
        .map(str::to_owned)
        .to_vec();
    for entry in std::fs::read_dir(&dir).expect("crates/") {
        let name = entry.expect("an entry of crates/").file_name();
        let name = name.into_string().expect("a UTF-8 name");
        let Some(plugin) = name.strip_suffix("-cdylib") else {
            continue;
        };
        if dir.join(plugin).is_dir() {
            out.push(plugin.to_owned());
        }
        out.push(name);
    }
    out.sort();
    out.into_iter()
        .map(|name| format!("crates/{name}"))
        .collect()
}

/// The offending lines of a file, and the entries of [`ALLOWED`] that it uses.
fn offenders(
    rel: &Path,
    file: &Scanned,
    used: &mut Vec<(&'static str, &'static str)>,
) -> Vec<String> {
    let named = |n: usize, what: &str| format!("{}:{n}: names `{what}`", rel.display());
    let code = file.code.iter();
    let code = code.flat_map(|(n, line)| code_names(line).into_iter().map(|what| named(*n, what)));
    let mut out: Vec<String> = code.collect();
    for (n, text) in &file.strings {
        let Some(what) = literal_names(text) else {
            continue;
        };
        // The rest of the literal, without the allowed part, must not name heph's layout.
        let allowed = ALLOWED.iter().find(|(of, part, _)| {
            rel == Path::new(of) && literal_names(&text.replace(part, "")).is_none()
        });
        match allowed {
            Some((of, name, _)) => used.push((of, name)),
            None => out.push(named(*n, what)),
        }
    }
    out
}

#[test]
fn a_plugin_does_not_know_hephs_layout() {
    let crates = crates();
    for expected in [
        "plugin-go",
        "plugin-go-cdylib",
        "plugin-oci",
        "plugin-devenv",
        "plugin-gh",
    ] {
        let expected = format!("crates/{expected}");
        assert!(
            crates.contains(&expected),
            "reads none of {expected}: {crates:?}"
        );
    }
    let crates: Vec<&str> = crates.iter().map(String::as_str).collect();
    let mut used = Vec::new();
    let mut found = Vec::new();
    for (rel, file) in &non_test_sources(&crates) {
        found.extend(offenders(rel, file, &mut used));
    }
    assert!(
        found.is_empty(),
        "these are compiled into plugins and name a part of heph's layout, which a later heph may \
         change:\n  {}\n\nLet heph send it (a field of the plugin protocol). Only what no loaded \
         plugin depends on may go on this gate's list, with the reason.",
        found.join("\n  ")
    );
    // An unused entry would hide a later offender that matches it.
    for (of, name, _) in ALLOWED {
        assert!(
            used.contains(&(of, name)),
            "nothing uses the exemption `{name}` of {of}"
        );
    }
}

#[test]
fn what_the_rules_find() {
    let source = r##"
// `.heph` and stage::x in a comment.
use hdriver_support::stage::READ_ONLY;
fn f(x: X) { let staged = (Stage::Run, x.stage, X { stage: 1 }); let i = Ignore::new(&[], &[]); }
fn g() { ("/a/.heph3/x", ".hephconfig", "HEPH_RUNNER_SOCK", "HEPH_LOG", "a stage") }
fn h() { ("source_map.json", "home/stage/x", "heph.toml", "x.hephconfig/.heph") }
#[cfg(test)]
mod tests { fn t() { let s = ".heph"; } }
"##;
    let file = super::plugin_agnostic_gate::scan(source);
    let found = offenders(Path::new("x.rs"), &file, &mut Vec::new());
    let want = [
        "x.rs:3: names `stage`",
        "x.rs:4: names `Ignore::new(`",
        "x.rs:5: names `.heph`",
        "x.rs:5: names `HEPH_RUNNER_`",
        "x.rs:6: names `source_map.json`",
        "x.rs:6: names `stage`",
        "x.rs:6: names `.heph`",
    ];
    assert_eq!(found, want);
}
