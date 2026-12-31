//! Decides whether two declared paths collide, and normalizes a path as text
//! ([`lexical`]).
//!
//! It compares only the text of the paths: it reads no filesystem and resolves
//! no symlinks. The caller must pass two paths of the same kind, both relative to
//! the workspace or both absolute. This module cannot detect a mix of the two.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// The first two entries of `files` where the path of the second is under the
/// path of the first. No directory can hold both, because the first is a file.
pub fn first_nested<P: AsRef<Path> + Ord, V>(files: &BTreeMap<P, V>) -> Option<[(&Path, &V); 2]> {
    let files = || files.iter().map(|(path, v)| (path.as_ref(), v));
    // Paths sort by component, so what is under a path comes right after it.
    files()
        .zip(files().skip(1))
        .map(<[_; 2]>::from)
        .find(|[(above, _), (path, _)]| path.starts_with(above))
}

/// `p` with `.` and `..` resolved as text, as git does. It does not read the
/// filesystem, so the path does not have to exist, and a symlink before a `..` is
/// not followed.
///
/// A `..` removes the previous component. At the root it is dropped, so `/..` is
/// `/`. A relative path keeps a `..` that has no component to remove: `../a`
/// stays `../a`, and `a/../../b` is `../b`. Without it, the result would be
/// another path.
pub fn lexical(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                // `/..` is `/`.
                Some(Component::RootDir | Component::Prefix(_)) => {}
                // Empty, or already a leading `..`: nothing to remove.
                Some(Component::ParentDir | Component::CurDir) | None => {
                    out.push(Component::ParentDir);
                }
            },
            other => out.push(other),
        }
    }
    out
}

/// The components of a path, without the ones that change nothing: empty ones (a
/// leading `/`, a double `//`, a trailing `/`) and `.`.
///
/// `..` stays a component. To resolve it, this module would have to read the
/// disk: `a/../b` and `b` are the same path only when `a` is not a symlink.
fn comps(p: &str) -> Vec<&str> {
    p.split('/')
        .filter(|c| !c.is_empty() && *c != ".")
        .collect()
}

/// True when `ancestor` is a strict parent directory of `descendant`.
///
/// It compares whole components, so `.cache/go` is not an ancestor of
/// `.cache/golang`. `str::starts_with` would report a collision there.
pub fn is_ancestor(ancestor: &str, descendant: &str) -> bool {
    let (a, d) = (comps(ancestor), comps(descendant));
    !a.is_empty() && d.len() > a.len() && d.iter().zip(a.iter()).all(|(x, y)| x == y)
}

/// True when two paths collide in the tree: they are the same path, or one is an
/// ancestor directory of the other. Different spellings of a path are the same.
///
/// **An empty path collides with nothing, not even another empty path.** Empty
/// means that there is no path (e.g. a scratch cache that is not mounted), not
/// the root. The early return is necessary: a comparison with no components is
/// always true, so an empty path would collide with every path.
pub fn paths_overlap(a: &str, b: &str) -> bool {
    let (x, y) = (comps(a), comps(b));
    if x.is_empty() || y.is_empty() {
        return false;
    }
    // `zip` stops at the end of the shorter path, so this compares the prefix.
    x.iter().zip(y.iter()).all(|(a, b)| a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_under_another_is_found_past_look_alikes() {
        let nested = |paths: &[&str]| {
            let files: BTreeMap<PathBuf, ()> =
                paths.iter().map(|p| (PathBuf::from(p), ())).collect();
            first_nested(&files).map(|[(above, ()), (path, ())]| {
                (above.display().to_string(), path.display().to_string())
            })
        };
        // As text, `etc-x` and `etc.d` sort between `etc` and `etc/a/b`.
        assert_eq!(
            nested(&["etc-x", "etc/a/b", "etc.d/f", "etc", "a"]),
            Some(("etc".to_string(), "etc/a/b".to_string()))
        );
        assert_eq!(nested(&["etc-x", "etc.d/f", "etc", "et/c"]), None);
        assert_eq!(nested(&["a/b", "a/bc", "a/c/d"]), None);
        assert_eq!(nested(&[]), None);
    }

    #[test]
    fn a_path_overlaps_itself_however_it_is_spelled() {
        assert!(paths_overlap("gen", "gen"));
        // A file and a directory with the same name collide.
        assert!(paths_overlap("gen/", "gen"));
        // `.` is the same directory as its parent.
        assert!(paths_overlap("gen", "./gen"));
        assert!(paths_overlap("a//b", "a/b/"));
    }

    /// `a/../b` and `b` are the same path only if `a` is not a symlink. This
    /// module does not read the disk, so it must not treat them as the same.
    #[test]
    fn parent_segments_are_not_resolved() {
        assert!(!paths_overlap("a/../b", "b"));
    }

    #[test]
    fn containment_is_an_overlap_in_both_directions() {
        assert!(paths_overlap("gen", "gen/a.go"));
        assert!(paths_overlap("gen/a.go", "gen"));
    }

    /// `str::starts_with` gets this wrong. The author would then see an error
    /// about two unrelated paths, with nothing to fix.
    #[test]
    fn a_shared_prefix_is_not_containment() {
        assert!(!paths_overlap(".cache/go", ".cache/golang"));
        assert!(!is_ancestor("/a", "/ab"));
        assert!(!paths_overlap("gen", "generated"));
    }

    #[test]
    fn siblings_do_not_overlap() {
        assert!(!paths_overlap("a/x", "a/y"));
        assert!(!paths_overlap("a", "b"));
    }

    /// An empty path means that there is no path, not the root. Otherwise a
    /// scratch cache that is not mounted would collide with every path.
    #[test]
    fn an_absent_path_collides_with_nothing() {
        assert!(!paths_overlap("", "anything"));
        assert!(!paths_overlap("anything", ""));
        assert!(!paths_overlap("", ""));
    }

    #[test]
    fn lexical_resolves_dot_and_dotdot_as_text() {
        let l = |s: &str| lexical(Path::new(s));
        assert_eq!(l("/w/a/./b"), Path::new("/w/a/b"));
        assert_eq!(l("/w/a/../b"), Path::new("/w/b"));
        assert_eq!(l("/w/a/b/../../c"), Path::new("/w/c"));
        assert_eq!(l("a//b/"), Path::new("a/b"));
        assert_eq!(l("a/b/.."), Path::new("a"));
    }

    /// `/..` is `/`: a path cannot go above the root, however many `..` it has.
    #[test]
    fn lexical_cannot_climb_above_the_root() {
        let l = |s: &str| lexical(Path::new(s));
        assert_eq!(l("/.."), Path::new("/"));
        assert_eq!(l("/w/../../../x"), Path::new("/x"));
        assert_eq!(l("."), Path::new(""));
    }

    /// A relative path keeps a `..` that has no component to remove. Otherwise
    /// the result would be a different path.
    #[test]
    fn lexical_keeps_a_relative_paths_leading_dotdot() {
        let l = |s: &str| lexical(Path::new(s));
        assert_eq!(l("../a"), Path::new("../a"));
        assert_eq!(l(".."), Path::new(".."));
        assert_eq!(l("../../a"), Path::new("../../a"));
        assert_eq!(l("a/../../b"), Path::new("../b"));
        assert_eq!(l("./../a/./b/.."), Path::new("../a"));
        assert_eq!(l("../a/.."), Path::new(".."));
    }
}
