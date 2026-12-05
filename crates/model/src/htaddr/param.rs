//! A target parameter's name and value: what an address arg must be once the
//! target it names declares `params` (see `docs/ATTACH.md`).
//!
//! Both are checked once, at construction, so a value that exists is valid:
//! the rules hold for address args, for defaults and for bind results alike.

use std::fmt;
use std::sync::Arc;

/// The most params one target may declare.
pub const MAX_PARAMS: usize = 8;

/// The longest name: `[a-z][a-z0-9_]{0,31}`.
pub const MAX_PARAM_NAME_LEN: usize = 32;

/// The longest value, in bytes.
pub const MAX_PARAM_VALUE_LEN: usize = 65_536;

/// A declared parameter's name: `[a-z][a-z0-9_]{0,31}`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamName(Arc<str>);

/// Why a string is not a [`ParamName`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidParamName {
    pub name: String,
}

impl fmt::Display for InvalidParamName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not a param name: a name is a lowercase letter followed by at most {} \
             lowercase letters, digits or `_`",
            self.name.escape_debug(),
            MAX_PARAM_NAME_LEN - 1
        )
    }
}

impl std::error::Error for InvalidParamName {}

impl ParamName {
    pub fn new(name: &str) -> Result<Self, InvalidParamName> {
        if Self::is_valid(name) {
            Ok(Self(Arc::from(name)))
        } else {
            Err(InvalidParamName {
                name: name.to_owned(),
            })
        }
    }

    /// Whether `name` is a valid param name, without allocating.
    pub fn is_valid(name: &str) -> bool {
        let mut bytes = name.bytes();
        matches!(bytes.next(), Some(b'a'..=b'z'))
            && name.len() <= MAX_PARAM_NAME_LEN
            && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParamName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ParamName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::borrow::Borrow<str> for ParamName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

/// The rule a string broke to not be a [`ParamValue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParamValueRule {
    /// Empty.
    Empty,
    /// Over [`MAX_PARAM_VALUE_LEN`] bytes.
    TooLong,
    /// Holds a `"`, which no address can carry once quoted.
    Quote,
    /// Holds a Unicode control (Cc) or format (Cf) character, which includes
    /// the bidi overrides.
    ControlOrFormat,
    /// Holds `${`, so it would re-enter the template language (I4).
    TemplateOpen,
    /// Starts with `-`, so a value read from source text could become a flag.
    LeadingDash,
}

impl ParamValueRule {
    /// What the value does wrong, completing "it …".
    pub fn says(self) -> &'static str {
        match self {
            Self::Empty => "is empty",
            Self::TooLong => "is over 65,536 bytes",
            Self::Quote => "contains `\"`, which an address cannot carry",
            Self::ControlOrFormat => "contains a control or format character",
            Self::TemplateOpen => "contains `${`, which would re-enter templating",
            Self::LeadingDash => "starts with `-`, so it could become a flag",
        }
    }
}

/// Why a string is not a [`ParamValue`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidParamValue {
    pub value: String,
    pub rule: ParamValueRule,
}

impl fmt::Display for InvalidParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // A value can be 64 KiB: name a prefix of it.
        let shown: String = self.value.chars().take(64).collect();
        let more = if shown.len() < self.value.len() {
            "…"
        } else {
            ""
        };
        write!(
            f,
            "`{}{more}` is not a param value: it {}",
            shown.escape_debug(),
            self.rule.says()
        )
    }
}

impl std::error::Error for InvalidParamValue {}

/// A parameter's value. UTF-8, 1 to 65,536 bytes, no `"`, no control or format
/// character, no `${`, and not starting with `-`. A backslash is literal.
///
/// Guarantees `parse(display(v)) == v` through every address parser
/// (`parse_addr`, `TargetAddr::parse`, `${src://…}`).
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ParamValue(Arc<str>);

impl ParamValue {
    pub fn new(value: &str) -> Result<Self, InvalidParamValue> {
        match Self::check(value) {
            Ok(()) => Ok(Self(Arc::from(value))),
            Err(rule) => Err(InvalidParamValue {
                value: value.to_owned(),
                rule,
            }),
        }
    }

    /// The first rule `value` breaks, without allocating.
    pub fn check(value: &str) -> Result<(), ParamValueRule> {
        if value.is_empty() {
            return Err(ParamValueRule::Empty);
        }
        if value.len() > MAX_PARAM_VALUE_LEN {
            return Err(ParamValueRule::TooLong);
        }
        if value.starts_with('-') {
            return Err(ParamValueRule::LeadingDash);
        }
        if value.contains("${") {
            return Err(ParamValueRule::TemplateOpen);
        }
        for c in value.chars() {
            if c == '"' {
                return Err(ParamValueRule::Quote);
            }
            if c.is_control() || is_format_char(c) {
                return Err(ParamValueRule::ControlOrFormat);
            }
        }
        Ok(())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for ParamValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

/// Whether `c` is in Unicode's general category Cf (format).
///
/// The standard library exposes Cc (`char::is_control`) but not Cf. The table
/// is Unicode 15.1's Cf ranges, short enough to keep here rather than pull a
/// category crate for one predicate.
fn is_format_char(c: char) -> bool {
    const CF: &[(u32, u32)] = &[
        (0x00AD, 0x00AD),
        (0x0600, 0x0605),
        (0x061C, 0x061C),
        (0x06DD, 0x06DD),
        (0x070F, 0x070F),
        (0x0890, 0x0891),
        (0x08E2, 0x08E2),
        (0x180E, 0x180E),
        (0x200B, 0x200F),
        (0x202A, 0x202E),
        (0x2060, 0x2064),
        (0x2066, 0x206F),
        (0xFEFF, 0xFEFF),
        (0xFFF9, 0xFFFB),
        (0x110BD, 0x110BD),
        (0x110CD, 0x110CD),
        (0x13430, 0x1343F),
        (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A),
        (0xE0001, 0xE0001),
        (0xE0020, 0xE007F),
    ];
    let c = u32::from(c);
    CF.iter().any(|&(lo, hi)| (lo..=hi).contains(&c))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn param_names() {
        for ok in ["a", "test", "port", "a_1", &"a".repeat(32)] {
            assert!(ParamName::new(ok).is_ok(), "{ok}");
        }
        for bad in ["", "A", "1a", "_a", "a-b", "té", &"a".repeat(33)] {
            assert!(ParamName::new(bad).is_err(), "{bad}");
        }
    }

    /// The adversarial value table (spec Tests): refused rows.
    #[test]
    fn param_values_refused() {
        let long = "a".repeat(MAX_PARAM_VALUE_LEN + 1);
        for (bad, rule) in [
            ("\"", ParamValueRule::Quote),
            ("a\u{7}", ParamValueRule::ControlOrFormat),
            ("a\u{202E}b", ParamValueRule::ControlOrFormat),
            (long.as_str(), ParamValueRule::TooLong),
            ("", ParamValueRule::Empty),
            ("${src://x:y}", ParamValueRule::TemplateOpen),
            ("${param:z}", ParamValueRule::TemplateOpen),
            ("${resource:cpu}", ParamValueRule::TemplateOpen),
            ("-k foo", ParamValueRule::LeadingDash),
            ("--rootdir=/", ParamValueRule::LeadingDash),
        ] {
            let e = ParamValue::new(bad).expect_err(bad);
            assert_eq!(e.rule, rule, "{bad:?}");
        }
        assert!(ParamValue::new(&"a".repeat(MAX_PARAM_VALUE_LEN)).is_ok());
    }

    #[test]
    fn param_values_accepted() {
        for ok in [
            "a\\b",
            "a,b",
            "a b",
            "a|b",
            "a@b",
            "a=b",
            "Test_café",
            "$x",
            "a}",
            "[0]",
        ] {
            assert!(ParamValue::new(ok).is_ok(), "{ok}");
        }
    }
}
