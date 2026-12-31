//! "Did you mean" for an unknown builtin plugin name. The nearest known name
//! comes from [`hcore::suggest`]. When no name is near enough, the error has no
//! suggestion.
//!
//! An unknown `.hephconfig` key gets no suggestion. The only list of keys is
//! in serde's error text, and code must not parse the text of an error. The
//! user picks the name from serde's "expected one of …" list.

use hcore::suggest::{did_you_mean_text, listed, suggest};

/// How many builtin plugin names an unknown-builtin error lists.
const BUILTINS_LISTED: usize = 10;

/// The error for a `builtin:` entry naming no builtin plugin: the nearest
/// names, then the builtin plugins (at most [`BUILTINS_LISTED`], sorted).
/// `known` is every builtin plugin name, in any order.
pub fn unknown_builtin<'a>(name: &str, known: impl IntoIterator<Item = &'a str>) -> anyhow::Error {
    let mut known: Vec<&str> = known.into_iter().collect();
    known.sort_unstable();
    known.dedup();
    let mut msg = format!(
        "unknown builtin plugin `{}`",
        hcore::diagnostic::escape_control(name)
    );
    if let Some(dym) = did_you_mean_text(&suggest(name, known.iter().copied())) {
        msg.push_str("; ");
        msg.push_str(&dym);
    }
    if !known.is_empty() {
        msg.push_str(" (builtin plugins: ");
        msg.push_str(&listed(known.iter().copied(), BUILTINS_LISTED));
        msg.push(')');
    }
    anyhow::anyhow!(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The error for an unknown builtin plugin names the nearest builtin and
    /// lists the builtins. With no near name, it has the list alone.
    #[test]
    fn unknown_builtin_plugin_suggests() {
        let known = ["exec", "buildfile", "fs", "group", "http"];
        assert_eq!(
            unknown_builtin("bildfile", known).to_string(),
            "unknown builtin plugin `bildfile`; did you mean `buildfile`? \
             (builtin plugins: buildfile, exec, fs, group, http)"
        );
        assert_eq!(
            unknown_builtin("frobnicate", known).to_string(),
            "unknown builtin plugin `frobnicate` \
             (builtin plugins: buildfile, exec, fs, group, http)"
        );
        let many: Vec<String> = (0..12).map(|i| format!("plugin{i:02}")).collect();
        let msg = unknown_builtin("zzz", many.iter().map(String::as_str)).to_string();
        assert!(msg.ends_with(", … (+2 more))"), "{msg}");
        assert_eq!(
            unknown_builtin("a\x1bb", ["ab"]).to_string(),
            "unknown builtin plugin `a\\x1bb`; did you mean `ab`? (builtin plugins: ab)",
            "a control byte in the name is shown escaped"
        );
    }

    /// A misspelled `.hephconfig` key, top-level or nested, is refused with
    /// serde's own error: the key, every expected key, and the position.
    #[test]
    fn unknown_config_key_lists_the_expected_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".hephconfig");
        std::fs::write(&path, "homeDir: .heph\nplugns: []\n").expect("write");
        let msg = format!("{:#}", crate::load(&path).expect_err("unknown key"));
        assert!(
            msg.contains("unknown field `plugns`, expected one of `version`"),
            "{msg}"
        );
        assert!(msg.contains("`plugins`"), "{msg}");
        assert!(msg.ends_with(" at line 2 column 1"), "{msg}");

        std::fs::write(&path, "memCache:\n  perEntryByte: 1\n").expect("write");
        let msg = format!("{:#}", crate::load(&path).expect_err("unknown key"));
        assert!(
            msg.contains("memCache: unknown field `perEntryByte`, expected "),
            "{msg}"
        );
        assert!(msg.contains("`perEntryBytes`"), "{msg}");
    }
}
