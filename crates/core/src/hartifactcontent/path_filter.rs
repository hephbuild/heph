//! The inline filter of a dep reference, `//foo:bar[…]`.

use std::path::Path;

fn matches_any(globs: &[wax::Glob<'static>], path: &str) -> bool {
    use wax::Program as _;
    globs.iter().any(|g| g.is_match(path))
}

/// The compiled filter list of a dep reference: the `[a.go,pkg/**]` in
/// `//foo:bar[a.go,pkg/**]`.
///
/// Every place that applies filters must use this type, so that a filter means the
/// same everywhere. Examples are the sandbox unpack, read-only staging, the FUSE
/// slot index, the detection of output collisions and the source map.
///
/// A pattern without a glob metacharacter is never compiled. It is compared as a
/// string. Most filters are one exact path (`plugin-go` makes one per Go source
/// file, so a build has thousands), and `wax::Glob::new` builds a regex. To compile
/// every pattern would make filtering 8 times slower, and costs about 19µs per
/// input for the compilation alone.
///
/// A pattern that has a metacharacter but does not compile is also compared as a
/// string. So a file whose name contains such a character can still be selected,
/// and the pattern is not an error.
#[derive(Debug, Default)]
pub struct PathFilter {
    /// The patterns that contain a metacharacter and compile. All others are in
    /// `literals`.
    globs: Vec<wax::Glob<'static>>,
    literals: Vec<String>,
    empty: bool,
}

/// A pattern that contains one of these characters is a glob and not a literal
/// path. They are the metacharacters of wax, its escape `\`, and `,`, which has a
/// meaning only inside `{…}`. `pluginfs::literal_prefix` treats the same characters
/// as special.
const GLOB_META: &[char] = &['*', '?', '[', ']', '{', '}', '<', '>', '\\', ','];

impl PathFilter {
    /// Compiles a filter list. It never fails: a pattern that does not compile is
    /// compared as a string.
    pub fn new(patterns: &[String]) -> Self {
        let mut globs = Vec::new();
        let mut literals = Vec::new();
        for p in patterns {
            // Most patterns end here. See the docs of the type.
            if !p.contains(GLOB_META) {
                literals.push(p.clone());
                continue;
            }
            match wax::Glob::new(p).map(wax::Glob::into_owned) {
                Ok(g) => globs.push(g),
                Err(_) => literals.push(p.clone()),
            }
        }
        Self {
            empty: patterns.is_empty(),
            globs,
            literals,
        }
    }

    /// True when the filter list is empty. A filter that matches every path is not
    /// empty. Callers with an empty filter can use the whole tree at once, for
    /// example with one directory symlink, and do not have to walk its files.
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// True when the filter selects `rel`, a path relative to the artifact root. An
    /// empty filter selects every path.
    ///
    /// `to_string_lossy` borrows a path that is valid UTF-8, so a filter with only
    /// literals allocates nothing per path.
    pub fn matches(&self, rel: &Path) -> bool {
        if self.empty {
            return true;
        }
        let s = rel.to_string_lossy();
        self.literals.iter().any(|l| l.as_str() == s.as_ref())
            || (!self.globs.is_empty() && matches_any(&self.globs, &s))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn filter(patterns: &[&str]) -> PathFilter {
        PathFilter::new(
            &patterns
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        )
    }

    /// Callers use `is_empty` to decide whether one symlink to the whole tree is
    /// enough.
    #[test]
    fn empty_filter_is_empty_and_matches_everything() {
        let f = filter(&[]);
        assert!(f.is_empty());
        assert!(f.matches(&p("anything/at/all.go")));
    }

    /// A filter without metacharacters selects only the file with that exact path.
    #[test]
    fn exact_paths_still_match_exactly() {
        let f = filter(&["pkg/a.go", "b.go"]);
        assert!(!f.is_empty());
        assert!(f.matches(&p("pkg/a.go")));
        assert!(f.matches(&p("b.go")));
        assert!(!f.matches(&p("pkg/b.go")));
        assert!(!f.matches(&p("pkg/a.go.bak")));
        // An exact filter must not behave like a prefix.
        assert!(!f.matches(&p("pkg/a.go/nested")));
    }

    #[test]
    fn glob_patterns_select_by_shape() {
        let f = filter(&["**/*.go"]);
        assert!(f.matches(&p("a.go")));
        assert!(f.matches(&p("pkg/sub/a.go")));
        assert!(!f.matches(&p("pkg/a.rs")));
    }

    #[test]
    fn directory_globs_select_a_subtree() {
        let f = filter(&["bin/**"]);
        assert!(f.matches(&p("bin/server")));
        assert!(f.matches(&p("bin/sub/tool")));
        assert!(!f.matches(&p("lib/server")));
    }

    #[test]
    fn mixed_exact_and_glob_patterns_both_apply() {
        let f = filter(&["README.md", "src/**/*.rs"]);
        assert!(f.matches(&p("README.md")));
        assert!(f.matches(&p("src/a/b.rs")));
        assert!(!f.matches(&p("src/a/b.go")));
    }

    /// A pattern that is not a valid glob is compared as a string and does not fail
    /// the build.
    #[test]
    fn uncompilable_pattern_falls_back_to_an_exact_match() {
        let f = filter(&["a/{unclosed"]);
        assert!(f.matches(&p("a/{unclosed")));
        assert!(!f.matches(&p("a/other")));
    }
}
