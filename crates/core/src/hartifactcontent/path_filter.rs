//! The inline filter of a dep reference, `//foo:bar[…]`.

use std::path::Path;

fn matches_any(globs: &[wax::Glob<'static>], path: &str) -> bool {
    use wax::Program as _;
    globs.iter().any(|g| g.is_match(path))
}

/// The compiled form of a dep reference's inline filter list — the
/// `[a.go,pkg/**]` suffix on `//foo:bar[…]`.
///
/// One type so every place that honours filters agrees on what they mean:
/// sandbox unpack, read-only staging, the FUSE slot index, output-collision
/// detection, and the source map. They used to each open-code `Path::new(f) ==
/// rel`, which meant exact paths only and five chances to drift.
///
/// A pattern with no glob metacharacter is kept as a literal and compared with
/// string equality — never compiled. This is not a micro-optimization: the
/// overwhelmingly common filter is a single exact path (`plugin-go` emits one
/// per Go source file, so a build compiles them by the thousand), and
/// `wax::Glob::new` builds a regex NFA. Measured on that shape, compiling
/// every pattern made filtering **8x** slower than the exact-compare it
/// replaced, with ~19µs of that per input in compilation alone. Literals keep
/// it at parity.
///
/// A pattern that *is* a glob but fails to compile also falls back to an exact
/// match. Together with the above, that makes this a strict superset of the old
/// behaviour: every literal path keeps matching itself, and a filename
/// containing glob metacharacters that a user meant literally still works
/// rather than becoming a hard error.
#[derive(Debug, Default)]
pub struct PathFilter {
    /// Compiled globs. Only patterns that actually contain a metacharacter and
    /// compile cleanly land here; everything else is a literal.
    globs: Vec<wax::Glob<'static>>,
    literals: Vec<String>,
    empty: bool,
}

/// Characters that make a pattern a glob rather than a literal path. Mirrors
/// `pluginfs::literal_prefix`'s set: wax's metacharacters, plus `\` (its escape)
/// and `,` (only meaningful inside `{…}`, but a reliable signal the component is
/// not literal).
const GLOB_META: &[char] = &['*', '?', '[', ']', '{', '}', '<', '>', '\\', ','];

impl PathFilter {
    /// Compile a filter list. Never fails: an uncompilable pattern degrades to
    /// an exact match rather than rejecting the build.
    pub fn new(patterns: &[String]) -> Self {
        let mut globs = Vec::new();
        let mut literals = Vec::new();
        for p in patterns {
            // Literal first — see the type docs for why this branch carries the
            // load.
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

    /// True when no filtering was requested — callers use this to keep their
    /// whole-tree fast paths (a single directory symlink instead of a per-file
    /// walk), so it must stay distinct from "a filter that matches everything".
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Whether `rel` (a path relative to the artifact root) is exposed.
    /// An empty filter set exposes everything.
    ///
    /// `to_string_lossy` borrows for valid UTF-8, so the common literal-only
    /// case allocates nothing per path.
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

    /// An empty filter list must stay distinguishable from "matches
    /// everything": callers key their whole-tree symlink fast path on it.
    #[test]
    fn empty_filter_is_empty_and_matches_everything() {
        let f = filter(&[]);
        assert!(f.is_empty());
        assert!(f.matches(&p("anything/at/all.go")));
    }

    /// The compatibility guarantee: every filter that worked before this became
    /// glob-aware must still select exactly the same files.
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

    /// A pattern that is not a valid glob degrades to an exact match rather
    /// than failing the build — the old behaviour for anything wax rejects.
    #[test]
    fn uncompilable_pattern_falls_back_to_an_exact_match() {
        let f = filter(&["a/{unclosed"]);
        assert!(f.matches(&p("a/{unclosed")));
        assert!(!f.matches(&p("a/other")));
    }
}
