//! The roots that heph's own HTTP clients add to those of the system.
//!
//! Each client merges them, so the variable never takes a root of the system away.
//! Nothing here reaches a cache key: a CA decides only whether a download works.

use crate::certs::CertSet;
use crate::own_file;
use crate::store::{OsStore, SystemStore};
use crate::table::{MAIN_CA_VAR, SYSTEM_BUNDLES};
use anyhow::Context as _;
use rustls_native_certs::load_certs_from_paths;
use rustls_pki_types::CertificateDer;
use std::ffi::OsString;
use std::path::Path;
use std::sync::{OnceLock, mpsc};
use std::time::Duration;

/// How long heph waits for the CA file, as for that of its commands. A disk that
/// does not answer would otherwise stop every download.
const LIMIT: Duration = Duration::from_secs(5);

/// The certificates of the file that [`MAIN_CA_VAR`] names in the environment of this
/// process. Without the variable this is empty, and a client that merges it is the
/// same as one that does not.
///
/// The first call reads the file, and later calls return the same certificates. A
/// file that heph cannot read gives one warning and no certificate.
///
/// An HTTP client is built in code that cannot await, often on a thread of a tokio
/// runtime. So the first call blocks its thread, but for at most [`LIMIT`]. If the
/// file takes longer, for example on a network disk that does not answer, there is
/// one warning and no certificate.
pub fn roots() -> &'static [CertificateDer<'static>] {
    static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    ROOTS.get_or_init(|| {
        let env = |name: &str| std::env::var_os(name);
        let read = move || trusted(env, &SystemStore, Path::new("/"));
        let roots = within(LIMIT, read).unwrap_or_else(|e| {
            tracing::warn!(
                error = %format!("{e:#}"),
                "heph's own downloads run without the CA file that {MAIN_CA_VAR} names"
            );
            CertSet::default()
        });
        roots.iter().map(|(_, cert)| cert.clone()).collect()
    })
}

/// [`roots`], for `tls_certs_merge` of a reqwest client.
pub fn certificates() -> impl Iterator<Item = reqwest::Certificate> {
    roots()
        .iter()
        .filter_map(|cert| reqwest::Certificate::from_der(cert).ok())
}

/// Run `f`, which may hang, for at most `limit`.
///
/// `f` has a thread of its own. A tokio runtime waits for its blocking threads when
/// it ends, so it would hang too.
fn within<T: Send + 'static>(
    limit: Duration,
    f: impl FnOnce() -> anyhow::Result<T> + Send + 'static,
) -> anyhow::Result<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("heph-ca-roots".to_string())
        .spawn(move || {
            // This fails after the limit, when nobody waits any more.
            _ = tx.send(f());
        })
        .context("start a thread")?;
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            anyhow::bail!("no answer within {} seconds", limit.as_secs_f32())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => anyhow::bail!("the read panicked"),
    }
}

/// The roots that the variables in `env` add, for a system with the files under
/// `root`. A root that `store` denies is not one of them.
fn trusted(
    env: impl Fn(&str) -> Option<OsString>,
    store: &dyn OsStore,
    root: &Path,
) -> anyhow::Result<CertSet> {
    let mut roots = own_file(&env).map_or_else(CertSet::default, |(path, cas)| {
        let usable: CertSet = certs_of(&cas).filter(is_usable).collect();
        if usable.len() < cas.len() {
            tracing::warn!(
                path = %path.display(),
                named_by = MAIN_CA_VAR,
                skipped = cas.len() - usable.len(),
                "skipped certificates that cannot be a CA"
            );
        }
        usable
    });
    if cfg!(target_os = "linux") {
        roots = roots.union(&replaced(&env, root));
    }
    if roots.is_empty() {
        return Ok(roots);
    }
    let store = store.read().context("read which CAs the system denies")?;
    Ok(roots.without(&store.denied))
}

fn certs_of(cas: &CertSet) -> impl Iterator<Item = CertificateDer<'static>> {
    cas.iter().map(|(_, cert)| cert.clone())
}

/// The roots of the system that the verifier of rustls does not read on Linux because
/// of a variable in `env`. If one of the two is set, it reads only what they name, and
/// not the store of the system, whose files are under `root`.
///
/// heph itself does not read `SSL_CERT_DIR`. The variable counts here because it must
/// not take the system's roots away.
fn replaced(env: impl Fn(&str) -> Option<OsString>, root: &Path) -> CertSet {
    if [MAIN_CA_VAR, "SSL_CERT_DIR"].map(env) == [None, None] {
        return CertSet::default();
    }
    of_the_system(root)
}

/// Whether a client accepts `cert` as a root. One that it does not accept makes the
/// whole client fail, and with it every download.
fn is_usable(cert: &CertificateDer<'static>) -> bool {
    #[cfg(target_os = "macos")]
    if security_framework::certificate::SecCertificate::from_der(cert).is_err() {
        return false;
    }
    rustls::RootCertStore::empty().add(cert.clone()).is_ok()
}

/// The roots of the Linux system whose files are under `root`: those in its bundle,
/// and those in the folders that OpenSSL reads.
fn of_the_system(root: &Path) -> CertSet {
    let bundle = SYSTEM_BUNDLES.iter().map(|b| root.join(b));
    let bundle = bundle.into_iter().find(|b| b.is_file());
    let folders = ["etc/ssl/certs", "etc/pki/tls/certs"].map(|dir| root.join(dir));
    // The errors do not matter: a system does not have all of these, and the folders
    // also hold files that are no certificates.
    let of_bundle = load_certs_from_paths(bundle.as_deref(), None).certs;
    folders
        .iter()
        .flat_map(|dir| load_certs_from_paths(None, Some(dir)).certs)
        .chain(of_bundle)
        .filter(is_usable)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::certs::parse;
    use crate::certs::test_support::pem;
    use crate::store::OsCas;

    fn ca(name: &str) -> String {
        tls_testkit::rsa_ca_pem(name).expect("make a CA")
    }

    fn set(pems: &[&str]) -> CertSet {
        pems.iter()
            .flat_map(|pem| parse(pem.as_bytes()).expect("a certificate"))
            .collect()
    }

    struct Denies(Option<CertSet>);

    impl OsStore for Denies {
        fn read(&self) -> anyhow::Result<OsCas> {
            Ok(OsCas {
                denied: self.0.clone().context("the store is broken")?,
                ..OsCas::default()
            })
        }
    }

    /// What a process gets whose `variable` names a file with `text`.
    fn with(variable: &str, text: &str, store: &Denies) -> anyhow::Result<CertSet> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("cas.pem");
        std::fs::write(&file, text)?;
        let env = |name: &str| (name == variable).then(|| file.clone().into());
        trusted(env, store, dir.path())
    }

    #[test]
    fn a_client_accepts_the_roots_of_a_file_that_also_holds_a_broken_one() {
        let (one, other) = (ca("one"), ca("other"));
        // It has only the shape of a certificate, so no client accepts it.
        let broken = pem(&[0x30, 0x02, 0x30, 0x00]);
        let text = format!("{one}{broken}{other}");
        let found = with("SSL_CERT_FILE", &text, &Denies(Some(set(&[])))).expect("read");
        assert_eq!(found, set(&[&one, &other]));
        let added = certs_of(&found)
            .map(|cert| reqwest::Certificate::from_der(&cert).expect("a certificate"));
        reqwest::Client::builder()
            .tls_certs_merge(added)
            .build()
            .expect("a client");
    }

    #[test]
    fn a_file_without_a_certificate_adds_nothing() {
        let found = with("SSL_CERT_FILE", "hello", &Denies(Some(set(&[]))));
        assert!(found.expect("no failure").is_empty());
    }

    /// A download must trust the same file as a run, which reads only this variable.
    #[test]
    fn heph_reads_no_other_variable() {
        for variable in ["CURL_CA_BUNDLE", "NIX_SSL_CERT_FILE", "ssl_cert_file"] {
            let found = with(variable, &ca("one"), &Denies(None));
            assert!(found.expect("nothing to read").is_empty(), "{variable}");
        }
    }

    /// rustls gives an added root to macOS as an anchor and does not look at its trust
    /// settings. Without this rule, a root that the user set to "Never Trust" could
    /// become trusted because the file has it too.
    #[test]
    fn a_root_that_the_machine_denies_is_not_added() {
        let (good, denied) = (ca("good"), ca("denied"));
        let text = format!("{good}{denied}");

        let store = Denies(Some(set(&[&denied])));
        let roots = with("SSL_CERT_FILE", &text, &store).expect("read");
        assert_eq!(roots, set(&[&good]));

        // heph cannot tell which roots are denied, so it adds none.
        let e = with("SSL_CERT_FILE", &text, &Denies(None)).expect_err("a broken store");
        assert!(format!("{e:#}").contains("the store is broken"), "{e:#}");
    }

    #[test]
    fn a_read_that_hangs_ends_at_the_limit() {
        // The sender lives until the end of the test, so the read cannot end.
        let (_open, never) = mpsc::channel::<CertSet>();
        let read = move || never.recv().context("the channel closed");
        let e = within(Duration::from_millis(50), read).expect_err("it hangs");
        assert!(format!("{e:#}").contains("no answer within"), "{e:#}");

        let one = set(&[&ca("one")]);
        let read = within(LIMIT, {
            let one = one.clone();
            move || Ok(one)
        });
        assert_eq!(read.expect("no hang"), one);
        let e = within(LIMIT, || Denies(None).read()).expect_err("a broken store");
        assert!(format!("{e:#}").contains("the store is broken"), "{e:#}");
    }

    #[test]
    fn without_the_variable_nothing_is_added_and_the_store_is_not_read() {
        let root = tempfile::tempdir().expect("tempdir");
        for value in [None, Some(OsString::new())] {
            // Linux reads the system's files for an empty value too, and here are none.
            let env = |name: &str| value.clone().filter(|_| name == "SSL_CERT_FILE");
            let roots = trusted(env, &Denies(None), root.path()).expect("nothing to read");
            assert!(roots.is_empty());
        }
    }

    #[test]
    fn the_systems_roots_are_those_of_its_bundle_and_its_folders() {
        let root = tempfile::tempdir().expect("tempdir");
        let certs = root.path().join("etc/ssl/certs");
        std::fs::create_dir_all(&certs).expect("mkdir");
        let (one, other) = (ca("one"), ca("other"));
        std::fs::write(certs.join("ca-certificates.crt"), &one).expect("write");
        std::fs::write(certs.join("other.pem"), &other).expect("write");
        std::os::unix::fs::symlink("other.pem", certs.join("0a1b2c3d.0")).expect("symlink");
        std::os::unix::fs::symlink("missing.pem", certs.join("4e5f6a7b.0")).expect("symlink");
        std::fs::write(certs.join("README"), "hello").expect("write");
        for variable in ["SSL_CERT_FILE", "SSL_CERT_DIR"] {
            let env = |name: &str| (name == variable).then(|| OsString::from("/elsewhere"));
            let found = replaced(env, root.path());
            assert_eq!(found, set(&[&one, &other]), "{variable}");
        }
        assert!(replaced(|_| None, root.path()).is_empty());
    }
}
