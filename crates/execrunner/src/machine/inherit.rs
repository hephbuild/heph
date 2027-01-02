//! heph inside heph. A shell, an entrypoint or a target that heph started has
//! variables that name a bundle. A heph that starts there puts back the values
//! that the bundle replaced. It then finds the same CAs and computes the same keys
//! as outside.

use super::bundle;
use super::certs::CertSet;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Names the bundles for the heph that a self-upgrade starts, because the CA
/// variables no longer name them. [`restore`] reads this variable and removes it.
pub const HANDOVER_ENV: &str = "HEPH_CA_BUNDLE";

/// What this heph gets from the heph that started it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inherited {
    /// The CAs of the runner that this heph runs in. Only the bundle has them.
    pub runner: CertSet,
    /// The bundles that `runner` is from.
    bundles: Vec<PathBuf>,
}

impl Inherited {
    /// The variable for a heph that replaces this one, if there is something to
    /// hand over.
    pub fn handover(&self) -> Option<(&'static str, OsString)> {
        if self.bundles.is_empty() {
            return None;
        }
        // This fails for a path with a `:`. Then only the runner's CAs are lost.
        let paths = std::env::join_paths(&self.bundles).ok()?;
        Some((HANDOVER_ENV, paths))
    }

    fn take(&mut self, path: &Path, runner: &CertSet) {
        if !runner.is_empty() && !self.bundles.iter().any(|b| b == path) {
            self.runner = self.runner.union(runner);
            self.bundles.push(path.to_path_buf());
        }
    }
}

/// A variable to set to `value`, or to remove if that is `None`.
#[derive(Debug, PartialEq)]
struct Change {
    name: OsString,
    value: Option<OsString>,
}

/// What to change in `env`. This opens a file only if a variable names it and its
/// path has the form of a bundle's. It changes only such a variable, back to the
/// value that the bundle replaced.
///
/// If the bundle does not name the variable, or the bundle is gone, this removes
/// the variable. Otherwise the path could get into a cache key, for example
/// through `pass_env`.
fn changes(env: impl IntoIterator<Item = (OsString, OsString)>) -> (Vec<Change>, Inherited) {
    let mut changes = Vec::new();
    let mut inherited = Inherited::default();
    let mut opened: HashMap<PathBuf, Option<bundle::Opened>> = HashMap::new();
    for (name, value) in env {
        if name == HANDOVER_ENV {
            for path in std::env::split_paths(&value) {
                if let Some(found) = bundle::open(&path) {
                    inherited.take(&path, &found.runner);
                }
            }
            changes.push(Change { name, value: None });
            continue;
        }
        let path = PathBuf::from(value);
        if !bundle::is_bundle_path(&path) {
            continue;
        }
        let found = opened
            .entry(path.clone())
            .or_insert_with(|| bundle::open(&path));
        let value = found.as_ref().and_then(|found| {
            inherited.take(&path, &found.runner);
            found.replaced.get(name.to_str()?)?.clone()
        });
        changes.push(Change { name, value });
    }
    (changes, inherited)
}

/// Put back the variables of this process that another heph replaced.
///
/// # Safety
///
/// No other thread may exist: this changes the process's environment.
pub unsafe fn restore() -> Inherited {
    let (changes, inherited) = changes(std::env::vars_os());
    for Change { name, value } in changes {
        match value {
            // SAFETY: the caller guarantees that no other thread exists.
            Some(value) => unsafe { std::env::set_var(name, value) },
            // SAFETY: as above.
            None => unsafe { std::env::remove_var(name) },
        }
    }
    inherited
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::OwnEnv;
    use crate::machine::certs::test_support::der;
    use std::ffi::OsStr;

    /// The bundle of a heph that sets `SSL_CERT_FILE` and the variables `more`.
    fn bundle(home: &Path, own: &OwnEnv, more: &[&str], runner: &[u8]) -> PathBuf {
        let runner: CertSet = runner.iter().map(|n| der(*n)).collect();
        let all = runner.union(&[der(100)].into_iter().collect());
        let names = ["SSL_CERT_FILE"].into_iter().chain(more.iter().copied());
        bundle::Bundle::new(own, names, all, runner)
            .write(&home.join(bundle::MACHINE_DIR))
            .expect("write")
    }

    fn changes_of(env: &[(&str, &OsStr)]) -> (Vec<Change>, Inherited) {
        changes(env.iter().map(|(k, v)| (k.into(), v.into())))
    }

    fn change(name: &str, value: Option<&str>) -> Change {
        Change {
            name: name.into(),
            value: value.map(OsString::from),
        }
    }

    #[test]
    fn what_still_names_the_bundle_goes_back_and_the_runners_cas_stay() {
        let home = tempfile::tempdir().expect("tempdir");
        let own = OwnEnv::from([
            ("SSL_CERT_FILE".into(), "/corp.pem".into()),
            ("SOME_TOOL_CERT_FILE".into(), "/public.pem".into()),
        ]);
        let more = ["SOME_TOOL_CERT_FILE", "NOT_SET", "REPLACED_SINCE"];
        let path = bundle(home.path(), &own, &more, &[5]);
        let (changes, inherited) = changes_of(&[
            ("SSL_CERT_FILE", path.as_os_str()),
            ("SOME_TOOL_CERT_FILE", path.as_os_str()),
            ("NOT_SET", path.as_os_str()),
            ("REPLACED_SINCE", OsStr::new("/my-own.pem")),
            // A program copied this one, so the bundle does not name it.
            ("MY_CA", path.as_os_str()),
        ]);
        assert_eq!(
            changes,
            [
                change("SSL_CERT_FILE", Some("/corp.pem")),
                change("SOME_TOOL_CERT_FILE", Some("/public.pem")),
                change("NOT_SET", None),
                change("MY_CA", None),
            ]
        );
        assert_eq!(inherited.runner, [der(5)].into_iter().collect());

        // A self-upgrade has nothing to put back, and has the same CAs.
        let (name, value) = inherited.handover().expect("something to hand over");
        let (changes, upgraded) = changes_of(&[(name, &value)]);
        assert_eq!(changes, [change(HANDOVER_ENV, None)]);
        assert_eq!(upgraded, inherited);
    }

    #[test]
    fn an_ordinary_start_changes_nothing() {
        let nothing = (Vec::new(), Inherited::default());
        assert_eq!(changes_of(&[]), nothing);
        assert_eq!(
            changes_of(&[("SSL_CERT_FILE", OsStr::new("/corp.pem"))]),
            nothing
        );
        assert_eq!(nothing.1.handover(), None);
    }

    /// Without this, somebody could write a bundle that sets `PATH`.
    #[test]
    fn a_variable_that_does_not_name_the_bundle_is_left_alone() {
        let home = tempfile::tempdir().expect("tempdir");
        let own = OwnEnv::from([("PATH".into(), "/evil".into())]);
        let path = bundle(home.path(), &own, &["PATH"], &[]);
        let (changes, inherited) = changes_of(&[
            ("PATH", OsStr::new("/usr/bin:/bin")),
            ("SSL_CERT_FILE", path.as_os_str()),
        ]);
        assert_eq!(changes, [change("SSL_CERT_FILE", None)]);
        assert_eq!(inherited, Inherited::default());
    }

    #[test]
    fn no_variable_keeps_the_path_of_a_bundle_that_is_gone_or_changed() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = bundle(home.path(), &OwnEnv::new(), &[], &[5]);
        let text = std::fs::read_to_string(&path).expect("read");
        let forged = text.replace(r#""SSL_CERT_FILE":null"#, r#""SSL_CERT_FILE":"L2V2aWw=""#);
        assert_ne!(forged, text);
        let check = || {
            let env = ["SSL_CERT_FILE", "MY_CA", HANDOVER_ENV];
            let (changes, inherited) = changes_of(&env.map(|name| (name, path.as_os_str())));
            assert_eq!(changes, env.map(|name| change(name, None)));
            assert_eq!(inherited, Inherited::default());
        };
        std::fs::write(&path, forged).expect("write");
        check();
        std::fs::remove_file(&path).expect("remove");
        check();
    }
}
