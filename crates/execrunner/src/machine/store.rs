//! The CAs that the operating system trusts. Those added to this machine are
//! apart from the public ones.

use super::certs::CertSet;
#[cfg(any(test, not(target_os = "macos")))]
use super::certs::read_source_or_skip;
#[cfg(any(test, not(target_os = "macos")))]
use super::table::{ADDED_DIRS, AddedDir, SYSTEM_BUNDLES};
#[cfg(any(test, not(target_os = "macos")))]
use std::path::{Path, PathBuf};

/// What an [`OsStore`] holds.
#[derive(Debug, Clone, Default)]
pub struct OsCas {
    /// The CAs that the user or an admin added to this machine.
    pub added: CertSet,
    /// The CAs that the system ships. On Linux the added ones are in here too.
    pub public: CertSet,
    /// The CAs that this machine marks "deny". They are in neither of the others.
    pub denied: CertSet,
}

/// Where the CAs of the operating system come from. A test gives its own.
pub trait OsStore: Send + Sync {
    /// This may block, so heph calls it on a thread of its own.
    fn read(&self) -> anyhow::Result<OsCas>;
}

/// The store of this machine.
#[derive(Debug, Clone, Copy)]
pub struct SystemStore;

impl OsStore for SystemStore {
    #[cfg(target_os = "macos")]
    fn read(&self) -> anyhow::Result<OsCas> {
        keychain::read()
    }

    #[cfg(not(target_os = "macos"))]
    fn read(&self) -> anyhow::Result<OsCas> {
        Ok(read_distribution(Path::new("/")))
    }
}

#[cfg(target_os = "macos")]
mod keychain {
    use super::OsCas;
    use anyhow::Context as _;
    use rustls_pki_types::CertificateDer;
    use security_framework::trust_settings::{
        Domain, TrustSettings, TrustSettingsForCertificate as Trust,
    };
    use std::collections::HashSet;

    /// The certificates that the trust settings name. A certificate that is only
    /// in a keychain does not count, because an interceptor's intermediates are
    /// there too.
    pub(super) fn read() -> anyhow::Result<OsCas> {
        let mut seen = HashSet::new();
        let (mut added, mut public, mut denied) = (Vec::new(), Vec::new(), Vec::new());
        // macOS asks the domains in this order, and the first answer counts.
        for domain in [Domain::User, Domain::Admin, Domain::System] {
            let settings = TrustSettings::new(domain);
            let certs = settings
                .iter()
                .with_context(|| format!("read the {domain:?} trust settings"))?;
            for cert in certs {
                let der = CertificateDer::from(cert.to_der());
                let trust = settings
                    .tls_trust_settings_for_certificate(&cert)
                    .with_context(|| format!("read a {domain:?} trust setting"))?
                    // Settings without a result mean a trusted root.
                    .unwrap_or(Trust::TrustRoot);
                let into = match trust {
                    Trust::TrustRoot | Trust::TrustAsRoot => match domain {
                        Domain::System => &mut public,
                        Domain::User | Domain::Admin => &mut added,
                    },
                    Trust::Deny => &mut denied,
                    // This domain does not decide, so the next one can.
                    Trust::Unspecified | Trust::Invalid => continue,
                };
                if seen.insert(der.clone()) {
                    into.push(der);
                }
            }
        }
        Ok(OsCas {
            added: added.into_iter().collect(),
            public: public.into_iter().collect(),
            denied: denied.into_iter().collect(),
        })
    }
}

/// How many levels of folders heph reads below an [`AddedDir`]. Without a limit, a
/// link that leads back up would never end.
#[cfg(any(test, not(target_os = "macos")))]
const MAX_DEPTH: usize = 8;

/// The store of the Linux distribution whose files are under `root`.
#[cfg(any(test, not(target_os = "macos")))]
fn read_distribution(root: &Path) -> OsCas {
    let mut files = Vec::new();
    for AddedDir { dir, only } in ADDED_DIRS {
        let depth = if only.is_some() { MAX_DEPTH } else { 0 };
        list_files(&root.join(dir), only, depth, &mut files);
    }
    let added = files
        .iter()
        .flat_map(|f| read_source_or_skip("the system's folder of added CAs", f))
        .collect();
    let public = SYSTEM_BUNDLES
        .iter()
        .map(|b| root.join(b))
        .find(|b| b.is_file())
        .map(|b| read_source_or_skip("the system", &b))
        .unwrap_or_default()
        .into_iter()
        .collect();
    OsCas {
        added,
        public,
        denied: CertSet::default(),
    }
}

#[cfg(any(test, not(target_os = "macos")))]
fn list_files(dir: &Path, only: Option<&str>, depth: usize, out: &mut Vec<PathBuf>) {
    // Usually the folder belongs to another distribution and is not there.
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(deeper) = depth.checked_sub(1) {
                list_files(&path, only, deeper, out);
            }
        } else if only.is_none_or(|only| path.extension().is_some_and(|e| e == only)) {
            out.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::certs::tests::{der, pem};

    fn put(root: &Path, file: &str, bytes: impl AsRef<[u8]>) {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(path, bytes).expect("write");
    }

    #[test]
    fn every_distributions_folder_is_read_in_pem_and_der() {
        for dir in ADDED_DIRS {
            let root = tempfile::tempdir().expect("tempdir");
            put(root.path(), &format!("{}/a.crt", dir.dir), pem(&der(1)));
            put(root.path(), &format!("{}/b.crt", dir.dir), &*der(2));
            put(root.path(), &format!("{}/broken.crt", dir.dir), "nothing");
            let read = read_distribution(root.path());
            assert_eq!(
                read.added,
                [der(1), der(2)].into_iter().collect(),
                "{}",
                dir.dir
            );
            assert!(read.public.is_empty());
        }
    }

    #[test]
    fn debian_reads_crt_files_in_folders_below() {
        let root = tempfile::tempdir().expect("tempdir");
        let dir = "usr/local/share/ca-certificates";
        put(root.path(), &format!("{dir}/corp/ca.crt"), pem(&der(1)));
        put(root.path(), &format!("{dir}/ca.pem"), pem(&der(2)));
        let read = read_distribution(root.path());
        assert_eq!(read.added, [der(1)].into_iter().collect());
    }

    #[test]
    fn the_generated_bundle_is_public_and_adds_nothing() {
        let root = tempfile::tempdir().expect("tempdir");
        put(
            root.path(),
            "etc/ssl/certs/ca-certificates.crt",
            pem(&der(7)),
        );
        let read = read_distribution(root.path());
        assert!(read.added.is_empty());
        assert_eq!(read.public, [der(7)].into_iter().collect());
    }

    /// Reads the store of the machine that runs the test. A prompt would hang it.
    #[test]
    fn the_real_store_has_public_roots() {
        let read = SystemStore.read().expect("read the store");
        if cfg!(target_os = "macos") || Path::new("/etc/ssl/certs/ca-certificates.crt").exists() {
            assert!(read.public.len() > 20, "{read:?}");
        }
    }
}
