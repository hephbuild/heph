//! What the `prefix` of a `StableExecutor::states_under` call asks for.
//!
//! The slot's own meaning is a package path: the states of every package at or
//! under it. Since 0.26.2 it also carries `states_at`, the states one package
//! declares: a frozen vtable has no room for a method of its own.
//!
//! **Wire form, frozen** (`ABI_VERSIONING.md`): a prefix whose first byte is
//! NUL is not a package path but a request of another kind. The one kind is
//! [`STATES_AT_MARKER`] followed by the package, which holds no NUL. Nothing
//! but this module writes or reads that form, on either side of the seam, and
//! stabby's structural check cannot see it.
//!
//! A guest sends a marker only to a host that announced it
//! (`HostCapabilities.states_at`): an older host takes one for a package path,
//! finds no such package and answers an empty success.

/// What a `states_at` request's prefix starts with: the package follows.
pub const STATES_AT_MARKER: &str = "\0states_at\0";

/// A decoded `states_under` prefix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatesPrefix<'a> {
    /// The states of every package at or under this one.
    Under(&'a str),
    /// The states this package itself declares. Like `Under`, no dep edge.
    At(&'a str),
}

/// Whether `prefix` is in the space reserved for markers, so it must not be
/// sent as a package path. A guest checks it: a package's text can come from a
/// user (an address argument), who must not get to pick the request's kind.
pub fn is_reserved(prefix: &str) -> bool {
    prefix.starts_with('\0')
}

/// The prefix asking for the states `pkg` itself declares, or `None` for a
/// `pkg` holding a NUL: no package has one in its path, so it declares none.
pub fn encode_states_at(pkg: &str) -> Option<String> {
    (!pkg.contains('\0')).then(|| format!("{STATES_AT_MARKER}{pkg}"))
}

/// What `prefix` asks for. A reserved prefix this version does not know is an
/// error, never a package path: an empty success would read as "declares
/// nothing".
pub fn decode(prefix: &str) -> anyhow::Result<StatesPrefix<'_>> {
    if !is_reserved(prefix) {
        return Ok(StatesPrefix::Under(prefix));
    }
    match prefix.strip_prefix(STATES_AT_MARKER) {
        Some(pkg) if !pkg.contains('\0') => Ok(StatesPrefix::At(pkg)),
        // `{:?}` escapes the NUL: the text ends up in a terminal.
        _ => anyhow::bail!(
            "unknown request {prefix:?} in a states_under prefix (this heph speaks plugin ABI {})",
            crate::ABI_SEMVER,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bytes themselves: a plugin and a host from different releases have
    /// to agree on them, which a round trip through one build cannot show.
    #[test]
    fn a_states_at_request_has_the_frozen_bytes_and_round_trips() {
        for (pkg, wire) in [
            ("", "\0states_at\0"),
            ("big", "\0states_at\0big"),
            ("a/b", "\0states_at\0a/b"),
            ("données/日本", "\0states_at\0données/日本"),
        ] {
            let prefix = encode_states_at(pkg).expect("encodes");
            assert_eq!(prefix.as_bytes(), wire.as_bytes(), "{pkg:?}");
            assert_eq!(decode(wire).expect("decodes"), StatesPrefix::At(pkg));
        }
    }

    #[test]
    fn a_package_holding_a_nul_has_no_request() {
        for pkg in ["\0", "\0states_at\0big", "a\0b", "a\0"] {
            assert_eq!(encode_states_at(pkg), None, "{pkg:?}");
        }
    }

    /// Only the first byte reserves: a package named like the marker's text is
    /// a package.
    #[test]
    fn an_ordinary_prefix_is_a_package_path() {
        for prefix in [
            "",
            "big",
            "a/b",
            "states_at",
            "states_at/big",
            "日本",
            "a\0b",
        ] {
            assert!(!is_reserved(prefix), "{prefix:?}");
            assert_eq!(
                decode(prefix).expect("decodes"),
                StatesPrefix::Under(prefix)
            );
        }
    }

    /// Everything else in the reserved space is an error whose text is
    /// printable: a near miss of the marker, another kind, a second NUL.
    #[test]
    fn an_unknown_reserved_prefix_is_an_error() {
        for prefix in [
            "\0",
            "\0big",
            "\0states_at",
            "\0states_at/big",
            "\0states_atx\0big",
            "\0STATES_AT\0big",
            "\0\0states_at\0big",
            "\0states_above\0big",
            "\0states_at\0big\0",
            "\0states_at\0\0states_at\0big",
        ] {
            assert!(is_reserved(prefix), "{prefix:?}");
            let err = decode(prefix).expect_err("unknown").to_string();
            assert!(err.contains("unknown request"), "{prefix:?}: {err}");
            assert!(!err.contains('\0'), "{prefix:?}: {err:?}");
        }
    }
}
