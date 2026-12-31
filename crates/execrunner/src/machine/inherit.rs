//! heph inside heph: a shell, an entrypoint or a target that heph started has
//! variables that name a bundle. A heph started there puts back what they
//! replaced, so that it finds the same CAs, and computes the same keys, as
//! outside.

use super::bundle;
use super::certs::CertSet;
use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Names the bundles a self-upgrade came from: the heph that starts it has put
/// the CA variables back already. [`restore`] reads it and takes it away.
pub const HANDOVER_ENV: &str = "HEPH_CA_BUNDLE";

/// What a heph that started this one leaves it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Inherited {
    /// The CAs of the runner this heph runs in, which nothing else here names.
    pub runner: CertSet,
    /// The bundles they are from.
    bundles: Vec<PathBuf>,
}

impl Inherited {
    /// The variable to start another heph with in place of this one, if there is
    /// something to hand over.
    pub fn handover(&self) -> Option<(&'static str, OsString)> {
        if self.bundles.is_empty() {
            return None;
        }
        // Fails for a path with a `:`. The runner's CAs are lost then, and
        // nothing else is.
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

/// A variable to set, or without a value to remove.
#[derive(Debug, PartialEq)]
struct Change {
    name: OsString,
    value: Option<OsString>,
}

/// What to change in `env`. Opens a file only if a variable names one by a
/// bundle's path, and changes only such a variable, back to what that bundle
/// says of it.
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
        let Some(found) = found else {
            continue;
        };
        inherited.take(&path, &found.runner);
        if let Some((_, was)) = found.env.iter().find(|(n, _)| name == n.as_str()) {
            changes.push(Change {
                name,
                value: was.clone(),
            });
        }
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
            // SAFETY: the caller's promise, that this is the only thread.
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
    use crate::machine::certs::tests::der;
    use std::ffi::OsStr;

    fn bundle(home: &Path, own: &OwnEnv, copied: &[&str], runner: &[u8]) -> PathBuf {
        let runner: CertSet = runner.iter().map(|n| der(*n)).collect();
        let all = runner.union(&[der(100)].into_iter().collect());
        let text = bundle::render(own, copied.iter().copied(), &all, &runner);
        bundle::ensure(&home.join(bundle::MACHINE_DIR), &text).expect("write")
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
        let path = bundle(home.path(), &own, &["SOME_TOOL_CERT_FILE"], &[5]);
        let (changes, inherited) = changes_of(&[
            ("SSL_CERT_FILE", path.as_os_str()),
            ("SOME_TOOL_CERT_FILE", path.as_os_str()),
            ("REQUESTS_CA_BUNDLE", path.as_os_str()),
            ("CURL_CA_BUNDLE", OsStr::new("/my-own.pem")),
            // Copied by somebody inside: the bundle says nothing of it.
            ("MY_CA", path.as_os_str()),
        ]);
        assert_eq!(
            changes,
            [
                change("SSL_CERT_FILE", Some("/corp.pem")),
                change("SOME_TOOL_CERT_FILE", Some("/public.pem")),
                change("REQUESTS_CA_BUNDLE", None),
            ]
        );
        assert_eq!(inherited.runner, [der(5)].into_iter().collect());

        // A self-upgrade from there: nothing left to put back, the same CAs.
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

    /// A crafted bundle that names `PATH` cannot set it: `PATH` is not that
    /// bundle's path.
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
    fn a_bundle_that_does_not_match_its_hash_says_nothing() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = bundle(home.path(), &OwnEnv::new(), &[], &[5]);
        let text = std::fs::read_to_string(&path).expect("read");
        let forged = text.replace("# env SSL_CERT_FILE", "# env SSL_CERT_FILE L2V2aWw=");
        assert_ne!(forged, text);
        std::fs::write(&path, forged).expect("write");
        let nothing = (Vec::new(), Inherited::default());
        assert_eq!(changes_of(&[("SSL_CERT_FILE", path.as_os_str())]), nothing);
        assert_eq!(changes_of(&[(HANDOVER_ENV, path.as_os_str())]).1, nothing.1);
    }
}
