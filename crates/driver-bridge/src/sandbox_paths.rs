//! Where a sandbox is on disk: the one mapping from the plain sandbox path that
//! the engine leases to the paths a run uses. The FUSE bridge redirects the run
//! with it. The engine locks, tears down and reports the run's paths with it.
//! Do not compute these paths anywhere else, or the two can disagree.
//!
//! * **plain**: `<home>/sandbox/<rel>`, the path the engine leases. Its lock
//!   files are always here, never on the FUSE mount.
//! * **lower**: where the run reads and writes. This is `<lower>/<rel>` on the
//!   FUSE mount when the bridge redirects the run, else the plain path. A path
//!   printed for a client is this one.
//! * **upper**: the real directory that holds the mount's writes,
//!   `<upper>/<rel>`. A teardown removes it, so that a reused path starts empty.
//!   `None` when the run is not redirected.
//!
//! This is for the sandbox of a build only. An entrypoint invocation never goes
//! through FUSE, because the bridge picks the OS runner for it. Its paths are
//! all plain ones and never pass through this mapping.

use std::path::{Path, PathBuf};

/// The FUSE layout a run is redirected through: the plain sandbox root and
/// the mount's two sides.
#[derive(Debug, Clone, Copy)]
pub struct FuseDirs<'a> {
    /// `<home>/sandbox`.
    pub plain_root: &'a Path,
    /// The mount point (`<home>/sandboxfuse<pid>/lower`).
    pub lower: &'a Path,
    /// Its backing directory (`<home>/sandboxfuse<pid>/upper`).
    pub upper: &'a Path,
}

/// The three paths of one sandbox; see the module docs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPaths {
    pub plain: PathBuf,
    pub lower: PathBuf,
    pub upper: Option<PathBuf>,
}

/// The paths of the sandbox leased at `plain`. With `fuse` `None` (no mount),
/// or a `plain` outside its root, the run is not redirected: `lower` is
/// `plain` and there is no `upper`.
pub fn sandbox_paths(plain: &Path, fuse: Option<FuseDirs<'_>>) -> SandboxPaths {
    let redirected = fuse.and_then(|f| Some((f, plain.strip_prefix(f.plain_root).ok()?)));
    match redirected {
        Some((f, rel)) => SandboxPaths {
            plain: plain.to_path_buf(),
            lower: f.lower.join(rel),
            upper: Some(f.upper.join(rel)),
        },
        None => SandboxPaths {
            plain: plain.to_path_buf(),
            lower: plain.to_path_buf(),
            upper: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_lower_upper() {
        let fuse = FuseDirs {
            plain_root: Path::new("/h/sandbox"),
            lower: Path::new("/h/fuse/lower"),
            upper: Path::new("/h/fuse/upper"),
        };
        let p = sandbox_paths(Path::new("/h/sandbox/p/__invoke/t/id-x"), Some(fuse));
        assert_eq!(p.lower, Path::new("/h/fuse/lower/p/__invoke/t/id-x"));
        assert_eq!(
            p.upper.as_deref(),
            Some(Path::new("/h/fuse/upper/p/__invoke/t/id-x"))
        );
        assert_eq!(p.plain, Path::new("/h/sandbox/p/__invoke/t/id-x"));

        let off = sandbox_paths(Path::new("/h/sandbox/p"), None);
        assert_eq!(
            (off.lower.as_path(), off.upper),
            (Path::new("/h/sandbox/p"), None)
        );
        // Outside the plain root: not redirected.
        let out = sandbox_paths(Path::new("/elsewhere/x"), Some(fuse));
        assert_eq!(
            (out.lower.as_path(), out.upper),
            (Path::new("/elsewhere/x"), None)
        );
    }
}
