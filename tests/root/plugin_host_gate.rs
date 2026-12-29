//! A plugin host belongs to the plugin that provides it, never to the binary.
//!
//! A host is one of a plugin's parts (`PluginParts::with_host`), and all it
//! takes to write one is in `crates/plugin-runtime`. A `PluginHost` implemented in
//! the root crate is a plugin that only the binary can assemble: it would work,
//! and no other plugin could do the same.
//!
//! What it scans: the non-test code of the root crate's `src/`. A test may
//! implement a host of its own there.

use super::plugin_agnostic_gate::{Scanned, non_test_sources, scan};

/// The lines of `source` at which an `impl .. PluginHost for ..` names the
/// trait, however the header is broken into lines.
fn hosts_implemented(source: &Scanned) -> Vec<usize> {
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
        .windows(2)
        .filter_map(|pair| match pair {
            [(line, "PluginHost"), (_, "for")] => Some(*line),
            _ => None,
        })
        .collect()
}

#[test]
fn the_binary_implements_no_plugin_host() {
    let sources = non_test_sources(&["."]);
    assert!(
        sources.len() > 50,
        "scanned only {} files: the crate layout changed and this gate now \
         covers almost nothing",
        sources.len()
    );
    let offenders: Vec<String> = sources
        .iter()
        .flat_map(|(rel, source)| {
            hosts_implemented(source)
                .into_iter()
                .map(move |line| format!("{}:{line}", rel.display()))
        })
        .collect();
    assert!(
        offenders.is_empty(),
        "the root crate implements a plugin host:\n  {}\n\nMove it to the crate \
         of the plugin that provides it, and return it from that plugin's parts \
         with `PluginParts::with_host` (as `pluginbuildfile::plugin_parts` does).",
        offenders.join("\n  ")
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
    assert_eq!(hosts_implemented(&source), [3, 4]);
}
