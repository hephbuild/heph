//! An endpoint's name: what `${endpoint:<name>}` and `heph run --endpoint
//! <name>=<port>` name, and the key a target's `endpoints` declares (see
//! `docs/ATTACH.md`).
//!
//! Here, in the lowest crate, because three layers check the same syntax: the
//! `${…}` tokenizer's claim rule, the meta's declaration check and the CLI. A
//! name one of them accepts is never refused by another.

use std::fmt;
use std::sync::Arc;

/// The longest name: `[a-z][a-z0-9_]{0,31}`.
pub const MAX_ENDPOINT_NAME_LEN: usize = 32;

/// A declared endpoint's name: `[a-z][a-z0-9_]{0,31}`. Checked at
/// construction, so holding one is proof the name is well-formed.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointName(Arc<str>);

/// Why a string is not an [`EndpointName`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidEndpointName {
    pub name: String,
}

impl fmt::Display for InvalidEndpointName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "`{}` is not an endpoint name: a name is a lowercase ASCII letter followed by at most \
             {} lowercase ASCII letters, digits or `_`",
            self.name.escape_debug(),
            MAX_ENDPOINT_NAME_LEN - 1
        )
    }
}

impl std::error::Error for InvalidEndpointName {}

impl EndpointName {
    pub fn new(name: &str) -> Result<Self, InvalidEndpointName> {
        if Self::is_valid(name) {
            Ok(Self(Arc::from(name)))
        } else {
            Err(InvalidEndpointName {
                name: name.to_owned(),
            })
        }
    }

    /// Whether `name` is a valid endpoint name, without allocating.
    pub fn is_valid(name: &str) -> bool {
        let mut bytes = name.bytes();
        matches!(bytes.next(), Some(b'a'..=b'z'))
            && name.len() <= MAX_ENDPOINT_NAME_LEN
            && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_'))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EndpointName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for EndpointName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

impl std::borrow::Borrow<str> for EndpointName {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for EndpointName {
    type Error = InvalidEndpointName;

    fn try_from(s: &str) -> Result<Self, Self::Error> {
        Self::new(s)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_name_syntax() {
        let max = format!("a{}", "b".repeat(MAX_ENDPOINT_NAME_LEN - 1));
        for ok in ["a", "debug", "d_2", "a0", max.as_str()] {
            assert!(EndpointName::new(ok).is_ok(), "{ok}");
        }
        let over = format!("{max}c");
        for bad in [
            "",
            "Debug",
            "2",
            "_a",
            "a-b",
            "a.b",
            " a",
            "dëbug",
            "a\0",
            over.as_str(),
        ] {
            let err = EndpointName::new(bad).expect_err(bad);
            assert!(err.to_string().contains("not an endpoint name"), "{err}");
        }
    }
}
