//! Text a peer wrote, made safe to print, and names as a phrase.

use std::fmt::Write as _;

/// Characters that are not control characters, yet move or hide what is
/// printed around them: zero-width and direction marks, line and paragraph
/// separators, the byte order mark.
fn is_invisible(c: char) -> bool {
    matches!(
        c,
        '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}'
    )
}

/// `text` as it is shown to a user: at most its first `max_bytes` bytes, with
/// a mark where it was cut, and every control character escaped, so that a
/// peer can neither flood the terminal nor drive it.
pub fn shown(text: &str, max_bytes: usize) -> String {
    let (kept, rest) = text.split_at(text.floor_char_boundary(max_bytes));
    let mut out = String::with_capacity(kept.len());
    for c in kept.chars() {
        if c.is_control() || is_invisible(c) {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    if !rest.is_empty() {
        out.push('…');
    }
    out
}

/// Names, quoted, as a phrase: `"a"`, `"a" and "b"`, `"a", "b" and "c"`. After
/// the eighth it counts, since a peer may send thousands.
pub(super) fn quoted_list<S: AsRef<str>>(names: impl ExactSizeIterator<Item = S>) -> String {
    const LISTED: usize = 8;
    let count = names.len();
    let hidden = count.saturating_sub(LISTED);
    let mut out = String::new();
    for (i, name) in names.take(LISTED).enumerate() {
        let glue = match i {
            0 => "",
            i if i + 1 == count => " and ",
            _ => ", ",
        };
        out.extend([glue, "\"", name.as_ref(), "\""]);
    }
    if hidden > 0 {
        // Writing to a String cannot fail.
        write!(out, " and {hidden} more").unwrap_or_default();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peers_text_is_cut_and_escaped() {
        let cases = [
            ("plain, with spaces and é", 256, "plain, with spaces and é"),
            ("a\u{1b}[31mb\r\nc", 256, "a\\u{1b}[31mb\\r\\nc"),
            ("\0\u{7f}\u{85}", 256, "\\u{0}\\u{7f}\\u{85}"),
            ("a\u{202e}b\u{2028}", 256, "a\\u{202e}b\\u{2028}"),
            ("abcdef", 6, "abcdef"),
            ("abcdefg", 6, "abcdef…"),
            // Never in the middle of a character.
            ("aéé", 4, "aé…"),
            ("é", 1, "…"),
            ("", 0, ""),
        ];
        for (text, max, expected) in cases {
            assert_eq!(shown(text, max), expected);
        }
        let long = "x".repeat(1 << 20);
        assert_eq!(shown(&long, 4096).len(), 4096 + '…'.len_utf8());
    }

    #[test]
    fn a_list_of_names_reads_as_a_phrase() {
        let list = |names: &[&str]| quoted_list(names.iter());
        assert_eq!(list(&["a"]), "\"a\"");
        assert_eq!(list(&["a", "b"]), "\"a\" and \"b\"");
        assert_eq!(list(&["a", "b", "c"]), "\"a\", \"b\" and \"c\"");
        assert!(list(&["a"; 8]).ends_with("\"a\" and \"a\""));
        assert!(list(&["a"; 11]).ends_with("\"a\", \"a\" and 3 more"));
        assert_eq!(list(&[]), "");
    }
}
