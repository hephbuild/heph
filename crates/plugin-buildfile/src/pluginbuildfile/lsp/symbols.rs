//! `textDocument/documentSymbol`: the targets a document declares, read from
//! the evaluation's [`DocIndex::declaring_calls`].
//!
//! A top-level call that declared one target is one symbol. Its name is the
//! address, and its detail is the target's doc title (the buffer's), else the
//! call. A call that declared several (a macro, a loop) is a symbol named by
//! the call, with one child per target, whose detail is its title. Every range
//! is the declaring call's span, so a child always lies inside its parent.
//!
//! A document that did not evaluate has no declaring calls, so it has no
//! call-site symbols. The spans of the last good evaluation are not used,
//! because they do not match the text.
//!
//! A BUILD file also gets [`listed_container`]: the targets the engine lists
//! in its package that no call in it declared.

use super::index::{DocIndex, Span};
use super::listing::Metas;
use super::position::{self, Encoding};
use hplugin::provider::TargetMeta;
use lsp_types::{DocumentSymbol, Position, Range, SymbolKind};
use std::sync::Arc;

/// Longest call label, in characters, before it is cut with `…`.
const LABEL_MAX: usize = 60;

/// The document symbols of `index`'s document, in source order.
pub(crate) fn document_symbols(index: &DocIndex, enc: Encoding) -> Vec<DocumentSymbol> {
    let text = index.source.as_str();
    index
        .declaring_calls
        .iter()
        .map(|call| {
            let range = range_of(text, call.span, enc);
            let label = call_label(text, call.span);
            match call.addrs.as_slice() {
                [addr] => symbol(
                    addr.clone(),
                    Some(title(index.metas.get(addr), addr).unwrap_or(label)),
                    SymbolKind::OBJECT,
                    range,
                    None,
                ),
                addrs => {
                    let children = addrs
                        .iter()
                        .map(|addr| {
                            let detail = title(index.metas.get(addr), addr);
                            symbol(addr.clone(), detail, SymbolKind::OBJECT, range, None)
                        })
                        .collect();
                    let detail = format!("{} targets", addrs.len());
                    symbol(
                        label,
                        Some(detail),
                        SymbolKind::FUNCTION,
                        range,
                        Some(children),
                    )
                }
            }
        })
        .collect()
}

/// Name of the container that holds a package's listed targets.
pub(crate) const LISTED_CONTAINER: &str = "Listed targets";

/// The targets listed in `pkg` (`listed`, the engine's names, sorted) that no
/// call in `index`'s document declared, as one [`SymbolKind::NAMESPACE`]
/// symbol with one child per address, sorted; `None` when there are none.
///
/// They have no place in the buffer (another provider lists them, another
/// BUILD file in the package declares them, or the buffer did not evaluate),
/// so the container and every child span the document's first position.
pub(crate) fn listed_container(
    index: &DocIndex,
    pkg: &str,
    listed: &[String],
    metas: &Metas,
) -> Option<DocumentSymbol> {
    let declared: std::collections::HashSet<&str> = index
        .declaring_calls
        .iter()
        .flat_map(|call| call.addrs.iter().map(String::as_str))
        .collect();
    let range = Range::default();
    let mut children: Vec<DocumentSymbol> = listed
        .iter()
        .map(|name| (format!("//{pkg}:{name}"), name))
        .filter(|(addr, _)| !declared.contains(addr.as_str()))
        .map(|(addr, name)| {
            let detail = title(metas.get(name), name);
            symbol(addr, detail, SymbolKind::OBJECT, range, None)
        })
        .collect();
    if children.is_empty() {
        return None;
    }
    children.sort_by(|a, b| a.name.cmp(&b.name));
    children.dedup_by(|a, b| a.name == b.name);
    let detail = format!("{} targets", children.len());
    Some(symbol(
        LISTED_CONTAINER.to_string(),
        Some(detail),
        SymbolKind::NAMESPACE,
        range,
        Some(children),
    ))
}

/// A target's doc title, when it has a doc: its symbol's `detail`. `name`
/// is what the title falls back to when the doc's first line is empty.
fn title(meta: Option<&Arc<TargetMeta>>, name: &str) -> Option<String> {
    let meta = meta?;
    let name = name.rsplit_once(':').map_or(name, |(_, n)| n);
    super::handlers::doc_title(meta, name).map(str::to_string)
}

fn symbol(
    name: String,
    detail: Option<String>,
    kind: SymbolKind,
    range: Range,
    children: Option<Vec<DocumentSymbol>>,
) -> DocumentSymbol {
    #[expect(
        deprecated,
        reason = "`deprecated` is a required field of the struct; `tags` replaces it"
    )]
    DocumentSymbol {
        name,
        detail,
        kind,
        tags: None,
        deprecated: None,
        range,
        selection_range: range,
        children,
    }
}

/// A 1-based codemap span (character columns) as an LSP range in `enc`.
fn range_of(text: &str, span: Span, enc: Encoding) -> Range {
    let at = |line: u32, col: u32| {
        position::from_codemap(
            text,
            Position::new(line.saturating_sub(1), col.saturating_sub(1)),
            enc,
        )
    };
    Range::new(
        at(span.line_start, span.col_start),
        at(span.line_end, span.col_end),
    )
}

/// The call's source text, on one line.
fn call_label(text: &str, span: Span) -> String {
    let offset = |line: u32, col: u32| {
        position::codemap_to_offset(text, line.saturating_sub(1), col.saturating_sub(1))
    };
    let start = offset(span.line_start, span.col_start);
    let end = offset(span.line_end, span.col_end);
    compact(text.get(start..end).unwrap_or_default())
}

/// `src` on one line: each run of whitespace becomes one space, none after
/// an opening bracket or before a closing one, and a comma before a closing
/// bracket is dropped. Cut to [`LABEL_MAX`] characters, the last one `…`.
fn compact(src: &str) -> String {
    let mut out = String::new();
    let mut chars = 0;
    let mut space = false;
    for c in src.chars() {
        if c.is_whitespace() {
            space = true;
            continue;
        }
        let closing = matches!(c, ')' | ']' | '}');
        if closing && out.ends_with(',') {
            out.pop();
            chars -= 1;
        }
        if space && !closing && !out.is_empty() && !out.ends_with(['(', '[', '{']) {
            out.push(' ');
            chars += 1;
        }
        space = false;
        out.push(c);
        chars += 1;
        if chars > LABEL_MAX {
            break;
        }
    }
    if chars > LABEL_MAX {
        out = out.chars().take(LABEL_MAX - 1).collect();
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_puts_a_call_on_one_line() {
        assert_eq!(compact("tool(\"go\")"), "tool(\"go\")");
        assert_eq!(
            compact("target(\n    name = \"x\",\n    deps = [\n        \":a\",\n    ],\n)"),
            "target(name = \"x\", deps = [\":a\"])"
        );
        assert_eq!(compact(""), "");
        assert_eq!(compact("  f( )  "), "f()");
    }

    #[test]
    fn compact_cuts_a_long_call_on_a_character() {
        let long = format!("f(\"{}\")", "é".repeat(100));
        let label = compact(&long);
        assert_eq!(label.chars().count(), LABEL_MAX);
        assert!(
            label.starts_with("f(\"éé") && label.ends_with('…'),
            "{label}"
        );
        // Exactly at the cap: not cut.
        let exact = "x".repeat(LABEL_MAX);
        assert_eq!(compact(&exact), exact);
    }
}
