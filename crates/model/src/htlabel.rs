//! The label grammar.
//!
//! A label is a free-form tag that a target carries
//! (`labels = ["lint", "go-test"]`), and `label(x)` in the query language selects
//! only on it. A label holds only ASCII letters, digits, `-` and `_`, so that it
//! is never confused with the syntax around it:
//!
//! - `heph run <LABEL> <PACKAGE>` takes a bare label as a positional argument.
//!   Without a grammar, `heph run 'lint && !go-lint' //...` would ask for the
//!   label with the *literal* name `lint && !go-lint`. No target carries it, so
//!   the command would select nothing and exit 0, like a build that passed.
//! - `//`, `:` and `@` are address syntax. A label such as `//tag:release` would
//!   suggest that labels and addresses share a namespace.
//! - `&& || ! ( ) "` are query operators, and whitespace separates the tokens of
//!   a query, so `-e` could not select such a label.
//!
//! The check runs both where a label is *declared* and where one is *selected*.
//! So a query can name exactly the labels that a target can carry.

/// Characters a label may be built from: `A-Z`, `a-z`, `0-9`, `-`, `_`.
fn is_label_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// Whether `s` is a well-formed label.
pub fn is_valid(s: &str) -> bool {
    !s.is_empty() && s.chars().all(is_label_char)
}

/// Validate a label. The error names the first character that is not allowed.
///
/// A caller that took the label from a positional CLI argument should add a hint
/// to this error when [`looks_like_query_expr`] is true.
pub fn validate(s: &str) -> anyhow::Result<()> {
    if s.is_empty() {
        anyhow::bail!("empty label: a label must contain at least one character");
    }
    if let Some(bad) = s.chars().find(|c| !is_label_char(*c)) {
        anyhow::bail!(
            "invalid label {s:?}: {} is not allowed — a label may contain only \
             ASCII letters, digits, `-` and `_`",
            describe_char(bad),
        );
    }
    Ok(())
}

/// A character as an error message shows it. Whitespace and control characters
/// have no useful printed form, so the message names them and does not write them
/// to the terminal.
fn describe_char(c: char) -> String {
    match c {
        ' ' => "a space".to_string(),
        '\t' => "a tab".to_string(),
        c if c.is_whitespace() || c.is_control() => format!("U+{:04X}", c as u32),
        c => format!("`{c}`"),
    }
}

/// Whether an invalid label looks like a query expression typed where a bare
/// label was expected (`heph run 'lint && !go-lint' //...`). Use this only to add
/// a "did you mean `-e`?" hint to the error, never to accept the input.
pub fn looks_like_query_expr(s: &str) -> bool {
    s.chars()
        .any(|c| matches!(c, '&' | '|' | '!' | '(' | ')') || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_the_alphabet() {
        for s in ["lint", "go-lint", "go_lint", "Lint2", "a", "0", "-", "_"] {
            assert!(is_valid(s), "{s:?} should be valid");
            assert!(validate(s).is_ok(), "{s:?} should validate");
        }
    }

    #[test]
    fn rejects_empty() {
        assert!(!is_valid(""));
        let err = validate("").unwrap_err().to_string();
        assert!(err.contains("empty label"), "{err}");
    }

    #[test]
    fn rejects_query_operators_and_whitespace() {
        for s in [
            "lint && !go-lint",
            "lint&&go",
            "a b",
            "a|b",
            "(a)",
            "!a",
            "a\tb",
        ] {
            assert!(!is_valid(s), "{s:?} should be invalid");
            assert!(validate(s).is_err(), "{s:?} should fail validation");
        }
    }

    #[test]
    fn rejects_address_syntax() {
        // Labels and addresses are separate namespaces, and a label that looks
        // like an address suggests otherwise.
        for s in ["//tag:release", "tag:release", "//team/foo", "name@k=v"] {
            assert!(!is_valid(s), "{s:?} should be invalid");
        }
    }

    #[test]
    fn rejects_non_ascii() {
        assert!(!is_valid("café"));
        assert!(!is_valid("日本語"));
    }

    #[test]
    fn error_names_the_offending_character() {
        let err = validate("go lint").unwrap_err().to_string();
        assert!(err.contains("a space"), "{err}");
        let err = validate("//tag:release").unwrap_err().to_string();
        assert!(err.contains("`/`"), "{err}");
    }

    #[test]
    fn query_expr_hint_fires_on_operators_not_on_plain_typos() {
        assert!(looks_like_query_expr("lint && !go-lint"));
        assert!(looks_like_query_expr("a b"));
        assert!(!looks_like_query_expr("//tag:release"));
        assert!(!looks_like_query_expr("café"));
    }
}
