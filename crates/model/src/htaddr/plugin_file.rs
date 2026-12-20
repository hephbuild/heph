//! The frozen address of a file a plugin ships:
//! `//@heph/plugin/<plugin>:file@path=<path>`.
//!
//! The path is an argument, never the name: a target name may not hold `/`
//! (`check_name`). [`Addr`]'s `Display` quotes the value only when a bare one
//! cannot hold it, and escapes `"` and `\` inside, so every address built
//! here parses back to itself. BUILD files and plugin code store the form, so
//! it never changes.

use super::Addr;
use crate::htpkg::PkgBuf;
use std::collections::BTreeMap;

/// The package of every plugin's files: `@heph/plugin/<plugin>`.
pub const PLUGIN_PKG_PREFIX: &str = "@heph/plugin/";

/// The one target name of a plugin package.
pub const PLUGIN_FILE_TARGET: &str = "file";

/// The argument naming the plugin path, `<asset>` or `<asset>/<relpath>`.
pub const PLUGIN_FILE_ARG: &str = "path";

/// `//@heph/plugin/<plugin>:file@path=<path>`. Builds the address only: the
/// plugin name and the path are checked where it resolves.
pub fn plugin_file_addr(plugin: &str, path: &str) -> Addr {
    Addr::new(
        PkgBuf::from(format!("{PLUGIN_PKG_PREFIX}{plugin}")),
        PLUGIN_FILE_TARGET.to_owned(),
        BTreeMap::from([(PLUGIN_FILE_ARG.to_owned(), path.to_owned())]),
    )
}

/// The plugin a `@heph/plugin/<plugin>` package belongs to; `None` for any
/// other package, `@heph/plugin` itself and a nested one included.
pub fn plugin_of_package(package: &str) -> Option<&str> {
    package
        .strip_prefix(PLUGIN_PKG_PREFIX)
        .filter(|p| !p.is_empty() && !p.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::htaddr::parse_addr;

    /// Every relpath of the spec's table gives an address that parses back to
    /// itself through `Display`; a plugin named `download` or `file` gets its
    /// own package.
    #[test]
    fn plugin_address_roundtrip() {
        let paths = [
            "bin/a@b",
            "bin/a b",
            "x:y",
            "x|y",
            "$HOME",
            "${x}",
            "{a,b}",
            "*.go",
            "a?b",
            "[ab]",
            "é",
            "日本/x",
            "a\"b",
            "src/scripts/build.sh",
            "a,b",
            "a=b",
            "a\\",
        ];
        for plugin in ["node", "download", "file", "go_1"] {
            for path in paths {
                let addr = plugin_file_addr(plugin, path);
                let shown = addr.to_string();
                let back = parse_addr(&shown).unwrap_or_else(|e| panic!("{shown}: {e}"));
                assert_eq!(back, addr, "{shown} does not round-trip");
                assert_eq!(plugin_of_package(back.package.as_str()), Some(plugin));
                assert_eq!(
                    back.args.get(PLUGIN_FILE_ARG).map(String::as_str),
                    Some(path)
                );
            }
        }
        assert_eq!(
            plugin_file_addr("node", "src/x.sh").to_string(),
            "//@heph/plugin/node:file@path=src/x.sh"
        );
        assert_eq!(
            plugin_file_addr("node", "a b.sh").to_string(),
            "//@heph/plugin/node:file@path=\"a b.sh\""
        );
        assert_eq!(
            plugin_file_addr("node", "a\"b").to_string(),
            "//@heph/plugin/node:file@path=\"a\\\"b\""
        );
        // `file` and `download` are plugins like any other: their packages
        // differ from each other's and from a plugin's own target name.
        assert_ne!(
            plugin_file_addr("file", "x").package,
            plugin_file_addr("download", "x").package
        );
        for not_a_plugin in [
            "@heph/plugin",
            "@heph/plugin/",
            "@heph/plugin/a/b",
            "@heph/fs",
        ] {
            assert_eq!(plugin_of_package(not_a_plugin), None, "{not_a_plugin}");
        }
    }
}
