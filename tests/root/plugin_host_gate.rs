//! heph's own hosts are no exception: whoever writes a plugin host, builtin or
//! not, writes a `host_api::Adapter`.
//!
//! `PluginHost` is what the engine asks of any host, and is none of an
//! author's business. A builtin that implements it would work, and no third
//! party could do the same: it is given what a plugin's library can't have (the
//! engine's walker, its codegen index, its plugin store's paths).
//!
//! What it scans: the non-test code of every crate. A test may implement a
//! host of its own there.

use super::execrunner_gate::repo_root;
use super::plugin_agnostic_gate::{Scanned, non_test_sources, scan};

/// Everything that is a `PluginHost`, by its file and the type that is it.
const HOSTS: [(&str, &str); 3] = [
    // `core.native`, which opens a plugin's library.
    (
        "crates/engine/src/engine/plugin_host/native.rs",
        "NativeHost",
    ),
    // The bridge to an `Adapter` that is linked into heph.
    ("crates/plugin-runtime/src/adapter.rs", "Linked"),
    // The bridge to a host in a plugin's library, behind the protocol.
    ("crates/plugin-runtime/src/components/host.rs", "RemoteHost"),
];

/// Each `impl .. PluginHost for X` of `source`, however the header is broken
/// into lines: its line and `X`.
fn hosts_implemented(source: &Scanned) -> Vec<(usize, &str)> {
    let words: Vec<(usize, &str)> = source
        .code
        .iter()
        .flat_map(|(line, code)| {
            // A path is one word; its last segment is the name.
            code.split_whitespace()
                .map(move |w| (*line, w.rsplit("::").next().unwrap_or(w)))
        })
        .collect();
    words
        .windows(3)
        .filter_map(|three| match three {
            [(line, "PluginHost"), (_, "for"), (_, of)] => Some((*line, *of)),
            _ => None,
        })
        .collect()
}

/// The root crate and every crate of `crates/`.
fn all_crates() -> Vec<String> {
    let crates = std::fs::read_dir(repo_root().join("crates")).expect("list the crates");
    let mut all: Vec<_> = crates
        .map(|entry| entry.expect("a crate").file_name())
        .map(|name| format!("crates/{}", name.to_str().expect("UTF-8")))
        .collect();
    all.sort_unstable();
    all.push(".".to_owned());
    all
}

#[test]
fn only_three_things_are_a_plugin_host() {
    let crates = all_crates();
    let crates: Vec<&str> = crates.iter().map(String::as_str).collect();
    let sources = non_test_sources(&crates);
    assert!(
        crates.len() > 40 && sources.len() > 500,
        "scanned only {} files of {} crates: the layout changed and this gate \
         now covers almost nothing",
        sources.len(),
        crates.len()
    );
    let mut found: Vec<(String, &str)> = Vec::new();
    for (file, source) in &sources {
        let file = file.display().to_string();
        let file = file.strip_prefix("./").unwrap_or(&file);
        let of = hosts_implemented(source).into_iter();
        found.extend(of.map(|(_, of)| (file.to_owned(), of)));
    }
    found.sort_unstable();
    let known = HOSTS.map(|(file, of)| (file.to_owned(), of));
    assert_eq!(
        found, known,
        "what implements `PluginHost` has changed. Write a host as a third \
         party does: implement `host_api::Adapter`, and return it from its \
         plugin's parts with `PluginParts::with_adapter` (as \
         `pluginbuildfile::plugin_parts` does)"
    );
}

/// What counts as an implementation: a qualified or wrapped header does, a use
/// of the trait, a longer name, a comment and test code do not.
#[test]
fn an_implementation_is_told_from_a_mention() {
    let source = scan(
        r#"
use crate::engine::plugin_host::PluginHost;
impl PluginHost for A {}
impl engine::plugin_host::PluginHost
    for B {}
// impl PluginHost for C {}
fn f(h: &dyn PluginHost) { for x in h.components() {} }
impl NotAPluginHost for D {}
#[cfg(test)]
mod tests { impl PluginHost for E {} }
"#,
    );
    assert_eq!(hosts_implemented(&source), [(3, "A"), (4, "B")]);
}
