//! `textDocument/documentSymbol`: the targets a document declares, read from
//! the evaluation's [`DocIndex::declaring_calls`].
//!
//! A top-level call that declared one target is one symbol: its name is the
//! address, its detail the call. A call that declared several (a macro, a
//! loop) is a symbol named by the call, with one child per target, as the
//! "Targets" hover groups them. Every range is the declaring call's span, so
//! a child always lies inside its parent.
//!
//! A document that did not evaluate has no declaring calls, and answers `[]`
//! rather than the last good evaluation's spans, which no longer match its
//! text.

use super::index::{DocIndex, Span};
use super::position::{self, Encoding};
use lsp_types::{DocumentSymbol, Position, Range, SymbolKind};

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
                [addr] => symbol(addr.clone(), Some(label), SymbolKind::OBJECT, range, None),
                addrs => {
                    let children = addrs
                        .iter()
                        .map(|addr| symbol(addr.clone(), None, SymbolKind::OBJECT, range, None))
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
