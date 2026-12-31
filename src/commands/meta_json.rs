//! The JSON form of a target's [`TargetMeta`] (`doc`, `params`, `attach`,
//! `endpoints`). The opt-in fields of `query --json` and the rows of
//! `inspect file` share it, so the two print one shape. See `docs/ATTACH.md`.

use hattach::{Doc, TargetMeta};
use serde::Serialize;
use std::collections::BTreeMap;

/// A target's doc: its title and the body under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct DocView {
    /// The first line: what a lens or a completion shows.
    pub title: String,
    /// Everything after the title; empty when the doc is one line.
    pub body: String,
}

impl From<&Doc> for DocView {
    fn from(doc: &Doc) -> Self {
        Self {
            title: doc.title().to_string(),
            body: doc.body().to_string(),
        }
    }
}

/// One declared param.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct ParamView {
    /// The value an address that omits the param gets; null makes the param
    /// required, and the target a family.
    pub default: Option<String>,
}

/// One `attach` entry, as declared (after normalization).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct AttachView {
    /// The package-relative paths and globs it names.
    pub files: Vec<String>,
    /// A fixed 1-based line; null unless the entry is `line = N`.
    pub line: Option<u32>,
    /// The regex whose matches place rows; null for a file or line entry.
    pub pattern: Option<String>,
    /// Param name to bind template (`{file}`, `{symbol}`, `{symbols}`).
    pub bind: BTreeMap<String, String>,
}

/// One of `endpoints = {...}`: the rendering `inspect file`'s rows use too.
pub use hplugin::lsp::EndpointView;

/// `meta`'s doc, or null.
pub fn doc(meta: Option<&TargetMeta>) -> Option<DocView> {
    meta.and_then(|m| m.doc.as_ref()).map(DocView::from)
}

/// `meta`'s params by name; empty when it declares none.
pub fn params(meta: Option<&TargetMeta>) -> BTreeMap<String, ParamView> {
    meta.map(|m| {
        m.params
            .iter()
            .map(|(name, decl)| {
                (
                    name.as_str().to_owned(),
                    ParamView {
                        default: decl.default.as_ref().map(|v| v.as_str().to_owned()),
                    },
                )
            })
            .collect()
    })
    .unwrap_or_default()
}

/// `meta`'s attach entries; empty when it declares none.
pub fn attach(meta: Option<&TargetMeta>) -> Vec<AttachView> {
    meta.map(|m| {
        m.attach
            .iter()
            .map(|entry| {
                let decl = entry.to_decl();
                AttachView {
                    files: decl.files,
                    line: decl.line,
                    pattern: decl.pattern,
                    bind: decl.bind,
                }
            })
            .collect()
    })
    .unwrap_or_default()
}

/// `meta`'s endpoints, sorted by name; empty when it declares none.
pub fn endpoints(meta: Option<&TargetMeta>) -> Vec<EndpointView> {
    meta.map(|m| m.endpoints.iter().map(EndpointView::from).collect())
        .unwrap_or_default()
}
