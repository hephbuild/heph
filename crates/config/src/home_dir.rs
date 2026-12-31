//! The heph home directory of a workspace. It holds the local cache, sandboxes,
//! credentials, locks and diagnostics.
//!
//! [`HomeDir::resolve`] resolves it **once** into an absolute path. All other
//! code takes the resulting [`HomeDir`] and never joins a name onto the root
//! itself. The resolver is the only public constructor of [`HomeDir`] outside
//! tests, so a hand-built `root.join(".heph")` cannot reach the engine.
//!
//! Directory names starting with [`HEPH_DIR_PREFIX`] (`.heph*`) are reserved.
//! Every tree walk prunes them by name, so they are never source, wherever they
//! are in the tree. The default home is one of them. A configured `homeDir` can
//! have another name, and is pruned by its exact path instead.
//!
//! This module does not depend on the engine. It is next to
//! [`get_root`](crate::get_root), so one crate decides where a workspace is.

use std::ops::Deref;
use std::path::{Path, PathBuf};

use anyhow::Context;

/// Name of the home directory under the workspace root when the config does not
/// set `homeDir`.
pub const DEFAULT_HOME_DIR: &str = ".heph";

/// Name prefix of a directory that belongs to heph and not to the source tree:
/// the default home (`.heph`), a home left by an older default (`.heph3`), and
/// the tool caches beside it (`.heph-gocache`, …). Every tree walk prunes a
/// directory whose name starts with it. A configured home can have any name, so
/// do not use this prefix to find the home.
pub const HEPH_DIR_PREFIX: &str = ".heph";

/// The resolved, absolute heph home directory of a workspace.
///
/// Derefs to [`Path`], so `home.join("cache")` and passing `&home` where a
/// `&Path` is expected both work. Only [`HomeDir::resolve`] builds one from an
/// arbitrary path, on purpose.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HomeDir(PathBuf);

impl HomeDir {
    /// Resolve the home directory of the workspace at `root`.
    ///
    /// `configured` is the config file's `homeDir`: a relative path is joined
    /// onto `root`, an absolute one is used as written, and `None` means
    /// [`DEFAULT_HOME_DIR`] under `root`. There is no `~` or `$VAR` expansion.
    ///
    /// The result is made absolute with [`std::path::absolute`] and then
    /// normalized lexically (`.` is dropped, `..` removes a component). It is
    /// never canonicalized. The engine creates the directory, so canonicalizing
    /// would fail on a fresh workspace. It would also resolve symlinks that the
    /// user configured on purpose.
    ///
    /// A home that is the root itself or one of its ancestors (`.`, `..`, `/`,
    /// `sub/..`, an empty value) is refused. The home is pruned from every tree
    /// walk by exact path, so such a home prunes nothing. The cache and the
    /// sandboxes would be walked as source, and `heph tool gc` would sweep the
    /// workspace's own directories.
    ///
    /// A home whose path is not UTF-8 is refused too ([`NonUtf8HomeDir`]).
    pub fn resolve(root: &Path, configured: Option<&Path>) -> anyhow::Result<Self> {
        let rel = configured.unwrap_or(Path::new(DEFAULT_HOME_DIR));
        let joined = root.join(rel);
        let home = normalize(&joined)?;
        let root = normalize(root)?;
        if root.starts_with(&home) {
            anyhow::bail!(
                "homeDir `{}` resolves to {}, which is the workspace root or above it; \
                 remove the key to use {DEFAULT_HOME_DIR}, or set a subdirectory",
                rel.display(),
                home.display(),
            );
        }
        if home.to_str().is_none() {
            return Err(NonUtf8HomeDir { home }.into());
        }
        Ok(Self(home))
    }

    /// The default home of a workspace rooted at `root` (a test's tempdir).
    ///
    /// Panics if the path cannot be resolved. A tempdir root always resolves.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn for_tests(root: &Path) -> Self {
        Self::resolve(root, None).expect("resolving a test home dir")
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// [`std::path::absolute`], then resolve `.` and `..` components lexically. It
/// does not touch the filesystem, so a path that does not exist yet works, and a
/// symlink before a `..` is not followed.
///
/// The workspace root and the home both go through this. Walks prune the home by
/// exact path, against paths joined onto the root, so both must be spelled the
/// same way.
pub fn normalize(path: &Path) -> anyhow::Result<PathBuf> {
    let abs =
        std::path::absolute(path).with_context(|| format!("making {} absolute", path.display()))?;
    Ok(hcore::paths::lexical(&abs))
}

/// A heph home whose path is not UTF-8, refused when it is resolved, on every
/// OS. heph sends paths under the home to plugins as text, for example the
/// destination of a cache download. Without this check each of those calls would
/// fail, instead of the command at startup. In practice only a Linux path can be
/// other than UTF-8, but the rule is the same on every OS.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NonUtf8HomeDir {
    /// The resolved home.
    pub home: PathBuf,
}

impl std::fmt::Display for NonUtf8HomeDir {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the heph home {} is not valid UTF-8, which heph needs to hand its paths to \
             plugins; move the workspace to a UTF-8 path, or set `homeDir` in `.hephconfig` \
             to one",
            self.home.display(),
        )
    }
}

impl std::error::Error for NonUtf8HomeDir {}

impl Deref for HomeDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for HomeDir {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(configured: &str) -> String {
        let err = HomeDir::resolve(Path::new("/repo/ws"), Some(Path::new(configured)))
            .expect_err("a home at or above the root must be refused");
        format!("{err:#}")
    }

    #[test]
    fn default_is_dot_heph_under_root() {
        let home = HomeDir::resolve(Path::new("/repo"), None).expect("resolve");
        assert_eq!(home.as_path(), Path::new("/repo/.heph"));
    }

    #[test]
    fn relative_joins_root() {
        let home =
            HomeDir::resolve(Path::new("/repo"), Some(Path::new("state/h"))).expect("resolve");
        assert_eq!(home.as_path(), Path::new("/repo/state/h"));
    }

    #[test]
    fn absolute_is_used_as_written() {
        let home =
            HomeDir::resolve(Path::new("/repo"), Some(Path::new("/var/heph"))).expect("resolve");
        assert_eq!(home.as_path(), Path::new("/var/heph"));
    }

    #[test]
    fn dot_components_are_normalized() {
        let home =
            HomeDir::resolve(Path::new("/repo"), Some(Path::new("./a/../b/./h"))).expect("resolve");
        assert_eq!(home.as_path(), Path::new("/repo/b/h"));
    }

    #[test]
    fn result_is_absolute_even_for_a_relative_root() {
        let home = HomeDir::resolve(Path::new("ws"), None).expect("resolve");
        assert!(home.is_absolute(), "{}", home.display());
        assert!(home.ends_with(Path::new("ws").join(DEFAULT_HOME_DIR)));
    }

    #[test]
    fn empty_configured_is_refused() {
        assert!(refused("").contains("workspace root or above it"));
    }

    #[test]
    fn dot_is_refused() {
        let msg = refused(".");
        assert!(msg.contains("homeDir `.` resolves to /repo/ws,"), "{msg}");
        assert!(msg.contains("remove the key to use .heph"), "{msg}");
    }

    #[test]
    fn dot_slash_is_refused() {
        assert!(refused("./").contains("resolves to /repo/ws,"));
    }

    #[test]
    fn parent_is_refused() {
        assert!(refused("..").contains("resolves to /repo,"));
    }

    #[test]
    fn slash_is_refused() {
        assert!(refused("/").contains("resolves to /,"));
    }

    #[test]
    fn sub_dotdot_resolving_to_root_is_refused() {
        assert!(refused("sub/..").contains("resolves to /repo/ws,"));
    }

    #[test]
    fn a_sibling_sharing_the_roots_name_prefix_is_allowed() {
        // Paths are compared by component, not as strings: `/repo/ws-home` is not
        // above `/repo/ws`.
        let home = HomeDir::resolve(Path::new("/repo/ws"), Some(Path::new("../ws-home")))
            .expect("resolve");
        assert_eq!(home.as_path(), Path::new("/repo/ws-home"));
    }

    /// A home that is not UTF-8 is refused with a typed error when it is
    /// resolved, on every OS. The bytes can come from the configured name or from
    /// the workspace root. Resolving does not touch the filesystem, so the path
    /// need not exist (macOS cannot create it).
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_home_is_refused_on_every_os() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let bad = Path::new(OsStr::from_bytes(b"state-\xff"));
        let err = HomeDir::resolve(Path::new("/repo/ws"), Some(bad))
            .expect_err("a non-UTF-8 homeDir is refused");
        let typed = err.downcast_ref::<NonUtf8HomeDir>().expect("typed");
        assert_eq!(typed.home, Path::new("/repo/ws").join(bad));
        let msg = typed.to_string();
        assert!(
            msg.contains("not valid UTF-8") && msg.contains("homeDir"),
            "{msg}"
        );

        let root = Path::new(OsStr::from_bytes(b"/repo/w\xffs"));
        let err = HomeDir::resolve(root, None).expect_err("a non-UTF-8 root's home is refused");
        assert!(err.downcast_ref::<NonUtf8HomeDir>().is_some(), "{err:#}");
    }
}
