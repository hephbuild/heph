use std::sync::OnceLock;

/// Outcome of the FUSE probe.
#[derive(Debug, Clone)]
pub enum FuseSupport {
    Available,
    Unavailable(String),
}

impl FuseSupport {
    pub fn is_available(&self) -> bool {
        matches!(self, FuseSupport::Available)
    }
}

static CACHE: OnceLock<FuseSupport> = OnceLock::new();

/// Runtime probe for FUSE, run once and cached. It opens `/dev/fuse` on
/// Linux, and looks for the macFUSE bundle on macOS. A build without FUSE
/// support reports `Unavailable` with a fixed reason.
pub fn support_check() -> &'static FuseSupport {
    CACHE.get_or_init(probe)
}

#[cfg(all(target_os = "linux", feature = "fuse-sandbox"))]
fn probe() -> FuseSupport {
    match std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/fuse")
    {
        Ok(_) => FuseSupport::Available,
        Err(e) => FuseSupport::Unavailable(format!("/dev/fuse not accessible: {e}")),
    }
}

#[cfg(all(target_os = "macos", feature = "fuse-sandbox"))]
fn probe() -> FuseSupport {
    // macFUSE installs its kext bundle here. Its presence is the cheapest
    // sign that macFUSE is installed. Only the mount syscall checks the
    // kext itself.
    if std::path::Path::new("/Library/Filesystems/macfuse.fs").exists() {
        FuseSupport::Available
    } else {
        FuseSupport::Unavailable(
            "macFUSE not installed (/Library/Filesystems/macfuse.fs missing)".to_string(),
        )
    }
}

#[cfg(not(any(
    all(target_os = "linux", feature = "fuse-sandbox"),
    all(target_os = "macos", feature = "fuse-sandbox"),
)))]
fn probe() -> FuseSupport {
    FuseSupport::Unavailable(
        "FUSE sandbox is gated on unix with feature `fuse-sandbox`".to_string(),
    )
}

/// Skip the enclosing `#[test]` when FUSE is unavailable on this host. Use it
/// in tests that need a real FUSE mount. The test prints a one-line skip
/// reason and returns early.
#[macro_export]
macro_rules! require_fuse {
    () => {
        match $crate::support_check() {
            $crate::FuseSupport::Available => {}
            $crate::FuseSupport::Unavailable(reason) => {
                eprintln!("skipping: FUSE unavailable: {reason}");
                return;
            }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuse_sandbox_is_a_default_feature() {
        // The FUSE sandbox ships on by default. This test builds with the
        // default features, so it fails if `fuse-sandbox` is removed from
        // `default` in Cargo.toml.
        assert!(
            cfg!(feature = "fuse-sandbox"),
            "fuse-sandbox must remain a default Cargo feature"
        );
    }

    #[test]
    fn support_check_returns_stable_outcome() {
        let a = support_check();
        let b = support_check();
        assert!(std::ptr::eq(a, b));
        // Whether FUSE is available depends on the host, so accept both.
        match a {
            FuseSupport::Available => {}
            FuseSupport::Unavailable(msg) => assert!(!msg.is_empty()),
        }
    }
}
