//! The per-user heph directory, `~/.heph`.
//!
//! It holds what belongs to the user and not to one workspace: the plugin
//! download cache (`~/.heph/plugins/`) and the session records
//! (`~/.heph/sessions/`). Both use this module, so they always agree on where the
//! directory is.
//!
//! [`heph_user_dir`] reads `HOME` when it is called. [`heph_user_dir_from`] takes
//! a value that the caller already read (a front end that reads its environment
//! once, or a test).

use std::ffi::OsStr;
use std::path::PathBuf;

/// The directory's name under `$HOME`.
pub const USER_DIR_NAME: &str = ".heph";

/// `$HOME/.heph`, reading `HOME` from the environment.
pub fn heph_user_dir() -> anyhow::Result<PathBuf> {
    heph_user_dir_from(std::env::var_os("HOME").as_deref())
}

/// `<home>/.heph` for a `HOME` that the caller already read. Unset and empty are
/// the same error. With an empty `HOME` the path would be relative to the cwd, so
/// it would be a different directory in every workspace.
pub fn heph_user_dir_from(home: Option<&OsStr>) -> anyhow::Result<PathBuf> {
    match home {
        Some(h) if !h.is_empty() => Ok(PathBuf::from(h).join(USER_DIR_NAME)),
        _ => anyhow::bail!("HOME is not set; cannot locate ~/{USER_DIR_NAME}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_home_and_refuses_unset_or_empty() {
        assert_eq!(
            heph_user_dir_from(Some(OsStr::new("/u/me"))).unwrap(),
            PathBuf::from("/u/me/.heph")
        );
        assert!(heph_user_dir_from(None).is_err());
        assert!(heph_user_dir_from(Some(OsStr::new(""))).is_err());
    }
}
