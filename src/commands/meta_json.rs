//! The JSON form of a target's [`TargetMeta`] (`doc`, `params`, `attach`,
//! `debug`), shared by `query --json`'s opt-in fields and `inspect file`'s
//! rows, so the two print one shape (docs/ATTACH.md).

use hattach::{DebugSpec, Doc, TargetMeta};
use serde::Serialize;
use std::collections::BTreeMap;

/// A target's doc: its title and the body under it (D11).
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

/// `debug = {...}`: what a client attaches with, and the param naming the
/// port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, output::Shape)]
pub struct DebugView {
    /// Opaque to heph (I10): the client maps it to an attach configuration.
    pub protocol: String,
    /// The optional param that sets the port; a debug lens adds
    /// `--param <port_param>=N`.
    pub port_param: String,
}

impl From<&DebugSpec> for DebugView {
    fn from(d: &DebugSpec) -> Self {
        Self {
            protocol: d.protocol.to_string(),
            port_param: d.port.as_str().to_owned(),
        }
    }
}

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

/// `meta`'s debug spec, or null.
pub fn debug(meta: Option<&TargetMeta>) -> Option<DebugView> {
    meta.and_then(|m| m.debug.as_ref()).map(DebugView::from)
}
