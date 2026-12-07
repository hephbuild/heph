//! Where a sandbox is on disk (ED17): one mapping from the plain sandbox path
//! the engine leases to the paths a run actually uses, shared by the FUSE
//! bridge (which redirects the run) and the engine (which locks, tears down
//! and reports the run's paths). A third copy is how the two drift apart.
//!
//! * **plain**: `<home>/sandbox/<rel>`, the path the engine leases. Its lock
//!   files always live here, never on the FUSE mount.
//!
//! A build's sandbox only: an entrypoint invocation never goes through FUSE
//! (the bridge picks the OS runner for every entrypoint), so every path of an
//! invocation is its plain one and never passes through this mapping.
//! * **lower**: where the run reads and writes. The FUSE mount's
//!   `<lower>/<rel>` when the bridge redirects the run, else the plain path.
//!   A path printed for a client is this one.
//! * **upper**: the real directory backing the mount's writes,
//!   `<upper>/<rel>`, which a teardown removes so a reused path starts empty;
//!   `None` when the run is not redirected.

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
