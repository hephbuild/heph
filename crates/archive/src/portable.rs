//! Names a tree may hold on every supported platform: the tree rules a plugin
//! asset is held to, whether it is unpacked from an archive
//! ([`crate::UnpackOptions::portable_names`]) or listed from disk
//! ([`check_tree`]).
//!
//! The rules, each refused with a typed [`TreeViolation`]:
//!
//! - **Only regular files and directories.** No symlink, hard link, device or
//!   fifo.
//! - **UTF-8 names**, a component at most [`MAX_COMPONENT`] bytes and a path at
//!   most [`MAX_PATH`], on every platform: Linux takes longer names than macOS.
//! - **No `\`, NUL or control character in a name**: a plugin path refuses
//!   them, so a file named so could never be addressed, and the store's file
//!   list is line-based.
//! - **No two names that are one file on a case-insensitive filesystem**, in
//!   the leaf or in a parent: the rule every target's output is held to
//!   ([`hcore::case_clash`]). Without it, a tree published from Linux fails
//!   only on macOS's APFS.

use hcore::case_clash::{CaseClash, CaseNames};
use std::borrow::Cow;

/// The longest path component accepted, in bytes: what both Linux and macOS
/// accept.
pub const MAX_COMPONENT: usize = 255;

/// The longest relative path accepted, in bytes: macOS's `PATH_MAX` is 1024,
/// Linux's 4096.
pub const MAX_PATH: usize = 1024;

/// What a tree holds at one path, for [`check_tree`] and the unpacker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    File,
    Dir,
    Symlink,
    HardLink,
    Device,
    Fifo,
    /// Anything else a listing can meet (a socket).
    Other,
}

impl NodeKind {
    fn noun(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "directory",
            Self::Symlink => "symlink",
            Self::HardLink => "hard link",
            Self::Device => "device",
            Self::Fifo => "fifo",
            Self::Other => "special file",
        }
    }
}

/// A tree-rule violation. Its `Display` reads as the rest of a sentence
/// whose subject is the tree (`asset <url> is a symlink at lib/x; …`), so a
/// caller prefixes its own name for the tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeViolation {
    /// A node that is not a regular file or a directory.
    NotFileOrDir { path: String, kind: NodeKind },
    /// A name that is not UTF-8, as its raw bytes.
    NotUtf8 { raw: Vec<u8> },
    /// A component longer than [`MAX_COMPONENT`] bytes.
    ComponentTooLong { path: String },
    /// A path longer than [`MAX_PATH`] bytes.
    PathTooLong { path: String },
    /// A name holding `\`, NUL or a control character.
    BadCharacter { path: String, ch: char },
    /// A `.`, `..` or empty component, in a listing (an archive's are
    /// handled by the unpacker's own rules).
    BadComponent { path: String },
    /// Two paths that are one after normalization and case folding.
    Collision(CaseClash),
}

impl std::fmt::Display for TreeViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFileOrDir { path, kind } => write!(
                f,
                "is a {} at {path}; plugin trees hold regular files and directories only",
                kind.noun()
            ),
            Self::NotUtf8 { raw } => write!(
                f,
                "holds a name that is not UTF-8 ({}); names must be UTF-8 on every platform",
                raw.escape_ascii()
            ),
            Self::ComponentTooLong { path } => write!(
                f,
                "holds a name over {MAX_COMPONENT} bytes at {}",
                path.escape_default()
            ),
            Self::PathTooLong { path } => write!(
                f,
                "holds a path over {MAX_PATH} bytes: {}",
                path.escape_default()
            ),
            Self::BadCharacter { path, ch } => write!(
                f,
                "holds {} in the name {}; a name holds no `\\`, NUL or control character",
                ch.escape_default(),
                path.escape_default()
            ),
            Self::BadComponent { path } => write!(
                f,
                "holds the path {}, which has an empty, `.` or `..` component",
                path.escape_default()
            ),
            Self::Collision(clash) => clash.fmt(f),
        }
    }
}

impl std::error::Error for TreeViolation {}

/// Check `path` (no component empty, `.` or `..`) against the name rules, and
/// against the paths in `names`, to which it is added. The same path again is no
/// collision: an archive can list a directory after its children created it, and
/// the unpacker itself refuses a duplicate file.
pub(crate) fn check_name<'a>(
    names: &mut CaseNames<'a>,
    path: Cow<'a, str>,
) -> Result<(), TreeViolation> {
    if path.len() > MAX_PATH {
        let path = path.into_owned();
        return Err(TreeViolation::PathTooLong { path });
    }
    if path.split('/').any(|c| c.len() > MAX_COMPONENT) {
        let path = path.into_owned();
        return Err(TreeViolation::ComponentTooLong { path });
    }
    if let Some(ch) = path.chars().find(|ch| *ch == '\\' || ch.is_control()) {
        let path = path.into_owned();
        return Err(TreeViolation::BadCharacter { path, ch });
    }
    let path: Cow<'a, [u8]> = match path {
        Cow::Borrowed(path) => path.as_bytes().into(),
        Cow::Owned(path) => path.into_bytes().into(),
    };
    names.add(path).map_err(TreeViolation::Collision)
}

/// Check a listed tree: every `(relpath, kind)`, `/`-separated and relative,
/// against the tree rules, in any order. Used for a tree heph does not
/// unpack itself (a plugin's `local` directory, `pack`'s input).
pub fn check_tree<'a>(
    nodes: impl IntoIterator<Item = (&'a str, NodeKind)>,
) -> Result<(), TreeViolation> {
    let mut names = CaseNames::default();
    for (path, kind) in nodes {
        match kind {
            NodeKind::File | NodeKind::Dir => {}
            other => {
                return Err(TreeViolation::NotFileOrDir {
                    path: path.to_string(),
                    kind: other,
                });
            }
        }
        if path.split('/').any(|c| matches!(c, "" | "." | "..")) {
            return Err(TreeViolation::BadComponent {
                path: path.to_string(),
            });
        }
        check_name(&mut names, path.into())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree(nodes: &[(&str, NodeKind)]) -> Result<(), TreeViolation> {
        check_tree(nodes.iter().copied())
    }

    use NodeKind::{Dir, File};

    /// The table of `tree_collisions_refused` (`crates/plugin-store`), through
    /// [`check_tree`]. `decode`'s tests run it through the unpacker.
    #[test]
    fn collisions_are_refused() {
        let nfc = "\u{e9}";
        let nfd = "e\u{301}";
        for (a, b) in [
            ("A.star", "a.star"),
            ("Lib/a", "lib/b"),
            ("lib", "LIB/x"),
            (nfc, nfd),
            ("\u{212a}", "k"),
            ("\u{df}", "ss"),
            ("\u{3c2}", "\u{3c3}"),
            ("\u{130}", "i\u{307}"),
        ] {
            let err = tree(&[(a, File), (b, File)]).expect_err(&format!("{a:?} vs {b:?}"));
            assert!(
                matches!(err, TreeViolation::Collision { .. }),
                "{a:?} vs {b:?}: {err}"
            );
        }
        // A file `lib` and a directory `LIB`.
        let err = tree(&[("lib", File), ("LIB", Dir)]).unwrap_err();
        assert!(err.to_string().starts_with("holds lib and LIB, which are"));
        // The parent only.
        let err = tree(&[("Lib/a", File), ("lib/b", File)]).unwrap_err();
        assert_eq!(
            err,
            TreeViolation::Collision(CaseClash {
                first: "Lib".into(),
                second: "lib".into()
            })
        );
    }

    /// Near misses are distinct names: they must not be refused.
    #[test]
    fn distinct_names_pass() {
        tree(&[
            ("a", File),
            ("ab", File),
            ("a.b", File),
            ("dir", Dir),
            ("dir/a", File),
            ("dir/A2", File),
            ("e", File),
            ("\u{e9}", File),
            ("\u{3c3}x", File),
            // The two `i`s of Turkish, beside the other one.
            ("i", File),
            ("\u{130}", File),
            ("\u{131}", File),
        ])
        .unwrap();
        // One directory listed twice, with its child between.
        tree(&[("d", Dir), ("d/f", File), ("d", Dir)]).unwrap();
    }

    #[test]
    fn lengths_and_characters_are_capped() {
        let long = "x".repeat(MAX_COMPONENT);
        tree(&[(&long, File)]).unwrap();
        let over = "x".repeat(MAX_COMPONENT + 1);
        assert!(matches!(
            tree(&[(&over, File)]),
            Err(TreeViolation::ComponentTooLong { .. })
        ));
        // 4 * 255 + 3 slashes = 1023, then `/z`: one byte over `MAX_PATH`.
        let comp = "y".repeat(255);
        let at_cap = format!("{comp}/{comp}/{comp}/{comp}/z");
        assert_eq!(at_cap.len(), 1025);
        assert!(matches!(
            tree(&[(&at_cap, File)]),
            Err(TreeViolation::PathTooLong { .. })
        ));
        tree(&[(at_cap.trim_end_matches("/z"), File)]).unwrap();
        for bad in ["a\\b", "a\nb", "a\tb", "a\u{7f}", "a\u{85}"] {
            assert!(
                matches!(
                    tree(&[(bad, File)]),
                    Err(TreeViolation::BadCharacter { .. })
                ),
                "{bad:?}"
            );
        }
        for bad in ["a//b", "./a", "a/..", ""] {
            assert!(
                matches!(
                    tree(&[(bad, File)]),
                    Err(TreeViolation::BadComponent { .. })
                ),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn links_and_specials_are_refused() {
        for kind in [
            NodeKind::Symlink,
            NodeKind::HardLink,
            NodeKind::Device,
            NodeKind::Fifo,
            NodeKind::Other,
        ] {
            assert!(matches!(
                tree(&[("lib/x", kind)]),
                Err(TreeViolation::NotFileOrDir { .. })
            ));
        }
        assert_eq!(
            tree(&[("lib/x", NodeKind::Symlink)])
                .unwrap_err()
                .to_string(),
            "is a symlink at lib/x; plugin trees hold regular files and directories only"
        );
    }
}
