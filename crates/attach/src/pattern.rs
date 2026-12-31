//! An `attach` pattern: a Rust `regex` pattern matched against each line,
//! with at most one capture group (the symbol). Validation translates it to
//! HIR and never compiles it, because decoding a plugin's response validates
//! every pattern and must stay cheap. The scan compiles a pattern on first
//! use.

use std::fmt;
use std::sync::Arc;

/// The longest pattern source, in bytes. Far beyond any line regex; it bounds
/// what a declaration can make every validation parse.
pub const MAX_PATTERN_LEN: usize = 64 * 1024;

/// A validated pattern: its source and whether it has the symbol's capture
/// group.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AttachPattern {
    source: Arc<str>,
    has_capture: bool,
}

/// The rule a pattern broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternRule {
    /// Over [`MAX_PATTERN_LEN`] bytes.
    TooLong,
    /// Not a pattern `regex` accepts. The message is `regex-syntax`'s.
    Invalid(String),
    /// More than one capture group.
    TooManyCaptures(usize),
}

impl fmt::Display for PatternRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "is over {MAX_PATTERN_LEN} bytes"),
            Self::Invalid(e) => write!(f, "is not a valid regex: {e}"),
            Self::TooManyCaptures(n) => write!(
                f,
                "has {n} capture groups; at most one is allowed, and it is the symbol (use \
                 `(?:…)` for a group that captures nothing)"
            ),
        }
    }
}

/// Why a string is not an [`AttachPattern`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("attach pattern `{}` {rule}", source_shown(pattern))]
pub struct InvalidAttachPattern {
    pub pattern: String,
    pub rule: PatternRule,
}

fn source_shown(s: &str) -> String {
    let shown: String = s.chars().take(80).collect();
    let more = if shown.len() < s.len() { "…" } else { "" };
    format!("{}{more}", shown.escape_debug())
}

impl AttachPattern {
    /// Translates `source` to HIR with the bytes regex's configuration
    /// (`utf8(false)`) and counts its capture groups. The translation refuses
    /// an unknown class (`\p{Bogus}`) here rather than at compile time.
    pub fn new(source: &str) -> Result<Self, InvalidAttachPattern> {
        let err = |rule| InvalidAttachPattern {
            pattern: source.to_owned(),
            rule,
        };
        if source.len() > MAX_PATTERN_LEN {
            return Err(err(PatternRule::TooLong));
        }
        let hir = regex_syntax::ParserBuilder::new()
            .utf8(false)
            .build()
            .parse(source)
            .map_err(|e| err(PatternRule::Invalid(e.to_string())))?;
        let captures = hir.properties().explicit_captures_len();
        if captures > 1 {
            return Err(err(PatternRule::TooManyCaptures(captures)));
        }
        Ok(Self {
            source: source.into(),
            has_capture: captures == 1,
        })
    }

    pub fn source(&self) -> &Arc<str> {
        &self.source
    }

    /// Whether the pattern has the symbol's capture group. Without one, it
    /// places rows but binds only `{file}`.
    pub fn has_capture(&self) -> bool {
        self.has_capture
    }
}

impl fmt::Debug for AttachPattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.source, f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A declaration refuses a bad pattern. A parse alone would accept
    /// `\p{Bogus}`; the translation to HIR refuses it.
    #[test]
    fn pattern_invalid() {
        for bad in [r"\p{Bogus}", "(", "a{2,1}", r"(?P<x>a)(b)"] {
            assert!(AttachPattern::new(bad).is_err(), "{bad:?}");
        }
        assert_eq!(
            AttachPattern::new("(a)(b)(c)").map_err(|e| e.rule),
            Err(PatternRule::TooManyCaptures(3))
        );
        assert_eq!(
            AttachPattern::new(&"a".repeat(MAX_PATTERN_LEN + 1)).map_err(|e| e.rule),
            Err(PatternRule::TooLong)
        );
        // Bytes configuration: `(?-u:\xFF)` is accepted, as `regex::bytes` does.
        AttachPattern::new(r"(?-u:\xFF)").expect("the bytes configuration");

        let go = AttachPattern::new(
            r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)",
        )
        .expect("the Go test pattern");
        assert!(go.has_capture());
        assert!(
            !AttachPattern::new(r"^func main\(")
                .expect("ok")
                .has_capture()
        );
    }
}
