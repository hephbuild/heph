//! A target's `doc`: dedented like Python's `inspect.cleandoc`, split into a
//! title and a body, and normalized rather than refused (D21).

use std::sync::Arc;

/// The longest title, in chars. A longer one is cut, with a warning.
pub const MAX_TITLE_CHARS: usize = 120;

/// The longest doc, in bytes, after dedenting. A longer one is cut at a char
/// boundary, with a warning.
pub const MAX_DOC_BYTES: usize = 16 * 1024;

/// The tab stop `cleandoc` expands tabs to.
const TAB_SIZE: usize = 8;

/// A normalized, non-empty doc. Only [`Doc::normalize`] makes one, so every
/// provider's doc reads the same way.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Doc {
    title: Arc<str>,
    body: Arc<str>,
}

/// What normalizing a doc changed. heph reports it and keeps the doc (D21).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum DocWarning {
    /// The title started with a Markdown heading marker, which was stripped.
    HeadingStripped,
    /// The title was over [`MAX_TITLE_CHARS`] chars and was cut.
    TitleCut,
    /// The doc was over [`MAX_DOC_BYTES`] bytes and was cut.
    DocCut,
}

impl std::fmt::Display for DocWarning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HeadingStripped => f.write_str(
                "the doc's title started with a Markdown heading marker; it was stripped",
            ),
            Self::TitleCut => write!(
                f,
                "the doc's title is over {MAX_TITLE_CHARS} characters; it was cut"
            ),
            Self::DocCut => write!(f, "the doc is over {MAX_DOC_BYTES} bytes; it was cut"),
        }
    }
}

impl Doc {
    /// `raw` dedented and split. `None` when nothing but whitespace is left:
    /// an empty doc means none, and the title falls back to the target's name.
    /// Each normalization that changed something pushes its warning.
    pub fn normalize(raw: &str, warnings: &mut Vec<DocWarning>) -> Option<Doc> {
        let mut text = cleandoc(raw);
        if text.len() > MAX_DOC_BYTES {
            let mut end = MAX_DOC_BYTES;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.truncate(end);
            // A cut can leave trailing whitespace, or end the text on a blank line.
            text.truncate(text.trim_end().len());
            warnings.push(DocWarning::DocCut);
        }
        let mut lines = text.lines();
        let first = lines.next()?;
        let mut title = first.trim();
        let unmarked = title.trim_start_matches('#');
        if unmarked.len() != title.len() && (unmarked.is_empty() || unmarked.starts_with(' ')) {
            title = unmarked.trim();
            warnings.push(DocWarning::HeadingStripped);
        }
        let title: Arc<str> = match title.char_indices().nth(MAX_TITLE_CHARS) {
            Some((cut, _)) => {
                warnings.push(DocWarning::TitleCut);
                title.get(..cut).unwrap_or(title).trim_end().into()
            }
            None => title.into(),
        };
        // Everything after the title, without the blank lines that separate it:
        // after the first blank line in a conventional docstring, and the
        // title's continuation lines too in one that has none.
        let rest: Vec<&str> = lines.skip_while(|l| l.trim().is_empty()).collect();
        let body: Arc<str> = rest.join("\n").into();
        if title.is_empty() && body.is_empty() {
            return None;
        }
        Some(Doc { title, body })
    }

    /// The first line. Empty only when the doc's first line was a bare heading
    /// marker; [`TargetMeta::title`](crate::TargetMeta::title) then falls back
    /// to the target's name.
    pub fn title(&self) -> &Arc<str> {
        &self.title
    }

    /// Everything after the title, possibly empty.
    pub fn body(&self) -> &Arc<str> {
        &self.body
    }

    /// A raw doc that [`Doc::normalize`] turns back into this one, never
    /// longer than the doc it was normalized from: how a checked doc crosses
    /// a seam that checks again (the plugin ABI, I11).
    ///
    /// The title goes on the first line and the body on the next, which
    /// normalizes the same as a blank line between them. A title that
    /// normalizing would strip as a heading marker (an empty one, or `## x`
    /// left by stripping `# ## x`) gets one `#` marker back. The one doc that
    /// does not round-trip is one cut at [`MAX_DOC_BYTES`] whose cut dropped
    /// every unindented body line: normalizing it again dedents the body.
    pub fn source(&self) -> String {
        // The same test `normalize` strips a marker by.
        let unmarked = self.title.trim_start_matches('#');
        let marker = if self.title.is_empty() {
            "#"
        } else if unmarked.len() != self.title.len()
            && (unmarked.is_empty() || unmarked.starts_with(' '))
        {
            "# "
        } else {
            ""
        };
        let mut out = String::with_capacity(marker.len() + self.title.len() + 1 + self.body.len());
        out.push_str(marker);
        out.push_str(&self.title);
        if !self.body.is_empty() {
            out.push('\n');
            out.push_str(&self.body);
        }
        out
    }
}

/// Python's `inspect.cleandoc`: tabs expanded, the first line's leading
/// whitespace removed, the common indentation of the other lines removed, and
/// leading and trailing blank lines dropped.
fn cleandoc(raw: &str) -> String {
    let lines: Vec<String> = raw.lines().map(expand_tabs).collect();
    let margin = lines
        .iter()
        .skip(1)
        .filter(|l| !l.trim().is_empty())
        .map(|l| l.len() - l.trim_start().len())
        .min()
        .unwrap_or(0);
    let mut out: Vec<&str> = Vec::with_capacity(lines.len());
    for (i, l) in lines.iter().enumerate() {
        if i == 0 {
            out.push(l.trim_start());
        } else {
            // A blank line may be shorter than the margin, and a margin of
            // multi-byte whitespace may not split a line on a char boundary:
            // both lose only whitespace.
            let dedented = l.get(margin..).unwrap_or_else(|| l.trim_start());
            out.push(dedented.trim_end_matches([' ', '\r']));
        }
    }
    let start = out.iter().position(|l| !l.trim().is_empty());
    let end = out.iter().rposition(|l| !l.trim().is_empty());
    match (start, end) {
        (Some(s), Some(e)) => out.get(s..=e).unwrap_or_default().join("\n"),
        _ => String::new(),
    }
}

fn expand_tabs(line: &str) -> String {
    if !line.contains('\t') {
        return line.to_owned();
    }
    let mut out = String::with_capacity(line.len() + TAB_SIZE);
    let mut col = 0usize;
    for c in line.chars() {
        if c == '\t' {
            let n = TAB_SIZE - col % TAB_SIZE;
            out.extend(std::iter::repeat_n(' ', n));
            col += n;
        } else {
            out.push(c);
            col += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(raw: &str) -> (Option<Doc>, Vec<DocWarning>) {
        let mut w = Vec::new();
        (Doc::normalize(raw, &mut w), w)
    }

    /// `doc_normalized`: cleandoc; the title is the first line; a heading
    /// marker is stripped and a long title cut, each with a warning; the
    /// 16 KiB cut; an empty doc means none.
    #[test]
    fn doc_normalized() {
        // cleandoc: the first line's indent, the common indent of the rest.
        let (d, w) = norm(
            "Run test\n\n    One test function, uncached.\n      Indented more.\n    Back.\n    ",
        );
        let d = d.expect("a doc");
        assert_eq!(&**d.title(), "Run test");
        assert_eq!(
            &**d.body(),
            "One test function, uncached.\n  Indented more.\nBack."
        );
        assert!(w.is_empty());

        // A first line on the quote's line, a tab-indented body.
        let (d, _) = norm("   Title  \n\tbody\n");
        let d = d.expect("a doc");
        assert_eq!(&**d.title(), "Title");
        assert_eq!(&**d.body(), "body");
        // Leading blank lines: the title is indented like the body.
        let (d, _) = norm("\n\n  Title\n  body");
        let d = d.expect("a doc");
        assert_eq!(&**d.title(), "Title");
        assert_eq!(&**d.body(), "body");

        // A title alone.
        let (d, _) = norm("Seed the dev database");
        let d = d.expect("a doc");
        assert_eq!(&**d.title(), "Seed the dev database");
        assert_eq!(&**d.body(), "");

        // No blank line after the title: the following lines are the body.
        let (d, _) = norm("Title\nmore");
        assert_eq!(&**d.expect("a doc").body(), "more");

        // A heading marker is stripped, with a warning; `#tag` is not a heading.
        let (d, w) = norm("## Run test\n\nbody");
        assert_eq!(&**d.expect("a doc").title(), "Run test");
        assert_eq!(w, vec![DocWarning::HeadingStripped]);
        let (d, w) = norm("#tag");
        assert_eq!(&**d.expect("a doc").title(), "#tag");
        assert!(w.is_empty());

        // A long title is cut at 120 chars, with a warning.
        let long = "é".repeat(200);
        let (d, w) = norm(&long);
        assert_eq!(d.expect("a doc").title().chars().count(), MAX_TITLE_CHARS);
        assert_eq!(w, vec![DocWarning::TitleCut]);

        // The whole doc is cut at 16 KiB, on a char boundary, with a warning.
        let big = format!("T\n\n{}", "é".repeat(MAX_DOC_BYTES));
        let (d, w) = norm(&big);
        let d = d.expect("a doc");
        assert!(d.title().len() + 2 + d.body().len() <= MAX_DOC_BYTES);
        assert!(d.body().len() > MAX_DOC_BYTES - 8);
        assert_eq!(w, vec![DocWarning::DocCut]);

        // Empty or whitespace: none, no warning.
        for empty in ["", "   ", "\n\t\n  \n"] {
            let (d, w) = norm(empty);
            assert_eq!(d, None, "{empty:?}");
            assert!(w.is_empty());
        }
    }

    /// A normalized doc's `source` normalizes back to it, and is never
    /// longer than the raw doc it came from: what lets the ABI re-check a
    /// plugin's doc (I11) without changing it.
    #[test]
    fn source_round_trips() {
        let big = format!("T\n\n{}", "é".repeat(MAX_DOC_BYTES));
        let long = "é".repeat(200);
        for raw in [
            "Run test",
            "Run test\n\n    One test.\n      Indented more.\n    Back.",
            "Title\nmore\n\n\nafter blanks",
            "## Run test\n\nbody",
            "# ## Run test",
            "### ##",
            "#tag\nbody",
            "#\n\nonly a body",
            "  \tTabbed\n\t\tx\n\t  y",
            long.as_str(),
            big.as_str(),
        ] {
            let (d, _) = norm(raw);
            let d = d.expect("a doc");
            let src = d.source();
            assert!(src.len() <= raw.len(), "{raw:?} grew to {src:?}");
            let (again, _) = norm(&src);
            assert_eq!(again.as_ref(), Some(&d), "{raw:?} via {src:?}");
        }
    }
}
