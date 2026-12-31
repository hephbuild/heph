//! An `attach` path or glob: package-relative, and unable to leave the
//! package's subtree.

use std::fmt;
use std::path::Path;
use std::sync::Arc;
use wax::Program as _;

/// A checked, normalized `attach` path or wax glob, relative to the declaring
/// package's directory.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AttachGlob(Arc<str>);

/// The rule an `attach` path broke.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PathRule {
    Empty,
    /// A `..` segment, in a path or in a brace or repetition alternative.
    DotDot,
    /// A `.` segment anywhere but the leading `./`, which is normalized away.
    Dot,
    Absolute,
    /// `//`: an address, or an empty segment.
    DoubleSlash,
    /// `\`, which wax would read as an escape and Windows as a separator.
    Backslash,
    Nul,
    /// A trailing `/`: a directory, not a file.
    TrailingSlash,
    /// Not a glob wax accepts. The message is wax's.
    Glob(String),
}

impl fmt::Display for PathRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("is empty"),
            Self::DotDot => f.write_str("has a `..` segment, which would leave the package"),
            Self::Dot => f.write_str("has a `.` segment"),
            Self::Absolute => f.write_str("is absolute; paths are relative to the package"),
            Self::DoubleSlash => f.write_str("contains `//`"),
            Self::Backslash => f.write_str("contains `\\`; use `/` as the separator"),
            Self::Nul => f.write_str("contains a NUL byte"),
            Self::TrailingSlash => f.write_str("ends with `/`; name files, not a directory"),
            Self::Glob(e) => write!(f, "is not a valid glob: {e}"),
        }
    }
}

/// Why a string is not an [`AttachGlob`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("attach path `{}` {rule}", path.escape_debug())]
pub struct InvalidAttachPath {
    pub path: String,
    pub rule: PathRule,
}

/// The characters that make a path a glob rather than one file name.
const GLOB_CHARS: &[char] = &['*', '?', '[', ']', '{', '}', '<', '>'];

/// What separates the alternatives a `..` could hide in: path segments, brace
/// alternatives (`{a,../b}`), repetitions (`<../:1,>`) and classes.
const ALTERNATIVE_SEPARATORS: &[char] = &['/', '{', '}', ',', '<', '>', ':', '[', ']'];

impl AttachGlob {
    /// `path` checked and normalized: `./x` becomes `x`.
    pub fn new(path: &str) -> Result<Self, InvalidAttachPath> {
        Self::check(path)
            .map(|p| Self(p.into()))
            .map_err(|rule| InvalidAttachPath {
                path: path.to_owned(),
                rule,
            })
    }

    fn check(path: &str) -> Result<&str, PathRule> {
        if path.contains('\0') {
            return Err(PathRule::Nul);
        }
        if path.contains('\\') {
            return Err(PathRule::Backslash);
        }
        if path.starts_with("//") {
            return Err(PathRule::DoubleSlash);
        }
        if path.starts_with('/') {
            return Err(PathRule::Absolute);
        }
        let mut p = path;
        while let Some(rest) = p.strip_prefix("./") {
            p = rest;
        }
        if p.is_empty() {
            return Err(PathRule::Empty);
        }
        if p.contains("//") {
            return Err(PathRule::DoubleSlash);
        }
        if p.ends_with('/') {
            return Err(PathRule::TrailingSlash);
        }
        if p.split(ALTERNATIVE_SEPARATORS).any(|s| s == "..") {
            return Err(PathRule::DotDot);
        }
        if p.split('/').any(|s| s == ".") {
            return Err(PathRule::Dot);
        }
        check_glob(p).map_err(|e| PathRule::Glob(e.to_string()))?;
        Ok(p)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this names one file rather than a glob.
    pub fn is_literal(&self) -> bool {
        !self.0.contains(GLOB_CHARS) && !self.0.contains("(?")
    }

    /// Whether `rel`, a path relative to the declaring package, matches. wax
    /// semantics: `*` does not cross `/`, `**` does, case-sensitively. Compiles
    /// the glob; a caller matching many paths keeps its own compiled set.
    pub fn matches(&self, rel: &Path) -> Result<bool, wax::BuildError> {
        Ok(wax::Glob::new(&self.0)?.is_match(rel))
    }
}

impl fmt::Display for AttachGlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for AttachGlob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&*self.0, f)
    }
}

/// Whether wax accepts `pattern`, without compiling it (`hwalk::check_glob`).
fn check_glob(pattern: &str) -> Result<(), wax::BuildError> {
    check_pattern(pattern)
}

fn check_pattern<'t, P: wax::Pattern<'t>>(pattern: P) -> Result<(), wax::BuildError> {
    pattern.try_into().map(drop).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `AttachEntry.files` of the plugin protocol promises: the pattern
    /// parts it takes from `Path.glob` mean the same to wax.
    #[test]
    fn the_promised_pattern_parts_match_as_an_output_glob() {
        for (glob, path, matches) in [
            ("?.go", "a.go", true),
            ("?.go", ".go", false),
            ("?.go", "ab.go", false),
            ("*.go", ".go", true),
            ("*.go", ".a.go", true),
            ("*.go", "d/a.go", false),
            ("**/*.go", "a.go", true),
            ("**/*.go", "d/e/a.go", true),
            ("d/**/a.go", "d/a.go", true),
            ("d/**/a.go", "da.go", false),
            ("[ab].go", "b.go", true),
            ("[a-c].go", "b.go", true),
            ("[ab].go", "c.go", false),
            ("[!ab].go", "c.go", true),
            ("[!ab].go", "a.go", false),
            ("[*].go", "*.go", true),
            ("[*].go", "a.go", false),
            ("[?].go", "?.go", true),
        ] {
            let attach = AttachGlob::new(glob).expect("an attach pattern");
            assert_eq!(
                attach.matches(Path::new(path)).expect("compiles"),
                matches,
                "`{glob}` on `{path}`"
            );
        }
    }

    /// A path that could leave the package's subtree is refused, with the rule
    /// it broke.
    #[test]
    fn attach_paths_stay_in_package() {
        for (path, rule) in [
            ("..", PathRule::DotDot),
            ("a/../b", PathRule::DotDot),
            ("../x", PathRule::DotDot),
            ("a/..", PathRule::DotDot),
            ("{a,../b}", PathRule::DotDot),
            ("{..}/x", PathRule::DotDot),
            ("x/{b,..}", PathRule::DotDot),
            ("<../:1,>x", PathRule::DotDot),
            ("/abs", PathRule::Absolute),
            ("//x", PathRule::DoubleSlash),
            ("a//b", PathRule::DoubleSlash),
            ("a\\b", PathRule::Backslash),
            ("a\0b", PathRule::Nul),
            ("x/", PathRule::TrailingSlash),
            ("./", PathRule::Empty),
            ("", PathRule::Empty),
            ("a/./b", PathRule::Dot),
            (".", PathRule::Dot),
        ] {
            let err = AttachGlob::new(path).expect_err(path);
            assert_eq!(err.rule, rule, "{path:?}");
        }
        assert!(matches!(
            AttachGlob::new("{unclosed").map_err(|e| e.rule),
            Err(PathRule::Glob(_))
        ));

        for (path, want) in [
            ("./x", "x"),
            ("././x", "x"),
            ("x", "x"),
            ("a..b", "a..b"),
            (".hidden", ".hidden"),
            ("migrations/*.sql", "migrations/*.sql"),
            ("**/*.test.ts", "**/*.test.ts"),
            ("{a,b}/c", "{a,b}/c"),
        ] {
            assert_eq!(AttachGlob::new(path).expect(path).as_str(), want);
        }
    }

    /// `*` does not cross `/`. `**` does, into a nested package's directory
    /// too. Matching is case-sensitive.
    #[test]
    fn attach_wax_semantics() {
        let m = |g: &str, p: &str| {
            AttachGlob::new(g)
                .expect(g)
                .matches(Path::new(p))
                .expect("compiles")
        };
        assert!(m("*_test.go", "x_test.go"));
        assert!(!m("*_test.go", "sub/x_test.go"));
        assert!(m("**/*_test.go", "sub/x_test.go"));
        assert!(m("**/*_test.go", "sub/nested_pkg/deep/x_test.go"));
        assert!(m("**/*_test.go", "x_test.go"));
        assert!(!m("*_test.go", "X_TEST.GO"));
        assert!(!m("charge_test.go", "Charge_test.go"));
        assert!(m("{a,b}.go", "b.go"));
        assert!(m("./main.go", "main.go"));
    }

    #[test]
    fn literal_or_glob() {
        for (p, lit) in [
            ("main.go", true),
            ("dir/f.txt", true),
            ("*.go", false),
            ("a?.go", false),
            ("{a,b}", false),
            ("[ab].go", false),
            ("<a:1,>", false),
        ] {
            assert_eq!(AttachGlob::new(p).expect(p).is_literal(), lit, "{p}");
        }
    }
}
