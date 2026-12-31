//! The file that the CA variables name: `<heph home>/machine/<sha256>.pem`.
//!
//! The file holds PEM certificates under a header of comments. A heph that starts
//! with the variables set reads the header (see [`super::inherit`]). It says what
//! values heph itself had for them, and which certificates are a runner's.
//!
//! ```text
//! # heph CA bundle 1
//! # env SSL_CERT_FILE L2V0Yy9jb3JwLnBlbQ==
//! # env CURL_CA_BUNDLE
//! # runner-ca 5f70bf18…
//! ```

use super::OwnEnv;
use super::certs::{self, CertSet, Sha, hex, sha256};
use super::table::CA_VARS;
use anyhow::Context as _;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use std::ffi::OsString;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The folder of the bundles, in heph's home.
pub const MACHINE_DIR: &str = "machine";

const FIRST_LINE: &str = "# heph CA bundle 1";
const ENV_LINE: &str = "# env ";
const RUNNER_CA_LINE: &str = "# runner-ca ";
const EXTENSION: &str = "pem";
/// The length of a SHA-256 in hex digits.
const HASH_LEN: usize = 64;

/// heph deletes a bundle that no heph used for this long.
const UNUSED_FOR: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// A temporary file this old was left by a heph that was killed.
const ABANDONED_FOR: Duration = Duration::from_secs(24 * 60 * 60);
const TEMP_PREFIX: &str = ".tmp-";

/// Larger than any bundle that heph writes, even from a few of the largest
/// sources.
const MAX_BUNDLE_BYTES: u64 = 8 * certs::MAX_SOURCE_BYTES;

/// Whether the header can hold a variable called `name`.
pub(crate) fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// The text of a bundle with the certificates `all`. Those also in `runner` are
/// a runner's. The header has the values in `own`, heph's environment, of the
/// [`CA_VARS`] and of `copied`, whose names are [plain](is_plain_name).
pub(crate) fn render<'a>(
    own: &OwnEnv,
    copied: impl IntoIterator<Item = &'a str>,
    all: &CertSet,
    runner: &CertSet,
) -> String {
    let mut out = format!("{FIRST_LINE}\n");
    let names: std::collections::BTreeSet<&str> =
        CA_VARS.iter().map(|v| v.name).chain(copied).collect();
    for name in names {
        out.push_str(ENV_LINE);
        out.push_str(name);
        if let Some(value) = own.get(std::ffi::OsStr::new(name)) {
            out.push(' ');
            out.push_str(&STANDARD.encode(value.as_bytes()));
        }
        out.push('\n');
    }
    for (sha, _) in runner.iter() {
        out.push_str(RUNNER_CA_LINE);
        out.push_str(&hex(sha));
        out.push('\n');
    }
    for (_, cert) in all.iter() {
        out.push_str("-----BEGIN CERTIFICATE-----\n");
        let body = STANDARD.encode(cert);
        let mut rest = body.as_str();
        while let Some((line, more)) = rest.split_at_checked(64) {
            out.push_str(line);
            out.push('\n');
            rest = more;
        }
        if !rest.is_empty() {
            out.push_str(rest);
            out.push('\n');
        }
        out.push_str("-----END CERTIFICATE-----\n");
    }
    out
}

/// What the header of a bundle says.
#[derive(Debug, PartialEq)]
pub(crate) struct Opened {
    /// The value that heph itself had for each variable, or `None` if it had none.
    pub(crate) env: Vec<(String, Option<OsString>)>,
    /// The certificates that are a runner's.
    pub(crate) runner: CertSet,
}

/// Whether `path` has the form of a bundle's path, in the home of any heph.
pub(crate) fn is_bundle_path(path: &Path) -> bool {
    path.is_absolute()
        && path.extension().is_some_and(|e| e == EXTENSION)
        && path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|d| d == MACHINE_DIR)
        && path.file_stem().is_some_and(|s| is_hash(s.as_bytes()))
}

/// Whether `text` is a hash as [`hex`] writes it.
fn is_hash(text: &[u8]) -> bool {
    text.len() == HASH_LEN
        && text
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
}

/// Whether the path of a bundle is anywhere in `text`, in the home of any heph.
pub(crate) fn names_a_bundle(text: &str) -> bool {
    let folder = format!("/{MACHINE_DIR}/");
    let extension = format!(".{EXTENSION}");
    text.as_bytes()
        .windows(folder.len() + HASH_LEN + extension.len())
        .any(|at| {
            at.strip_prefix(folder.as_bytes())
                .and_then(|at| at.strip_suffix(extension.as_bytes()))
                .is_some_and(is_hash)
        })
}

/// The bytes of the bundle at `path`, if they match its name.
fn read_intact(path: &Path) -> Option<Vec<u8>> {
    // This check comes before the open, because opening a pipe can block.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_BUNDLE_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let name = path.file_stem()?.to_str()?;
    (hex(&sha256(&bytes)) == name).then_some(bytes)
}

/// Read the header of the bundle at `path`. `None` if the file is not a bundle,
/// or does not match its hash.
///
/// Anybody can write a file that matches its hash, with any variable in its
/// header. So use a value only for a variable that names this bundle.
pub(crate) fn open(path: &Path) -> Option<Opened> {
    if !is_bundle_path(path) {
        return None;
    }
    let bytes = read_intact(path)?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let mut lines = text.lines();
    if lines.next() != Some(FIRST_LINE) {
        return None;
    }
    let mut env = Vec::new();
    let mut runner = std::collections::HashSet::new();
    for line in lines.take_while(|l| l.starts_with('#')) {
        if let Some(rest) = line.strip_prefix(ENV_LINE) {
            let (name, value) = match rest.split_once(' ') {
                Some((name, value)) => (name, Some(STANDARD.decode(value).ok()?)),
                None => (rest, None),
            };
            // An environment cannot hold a value with a NUL, so heph did not write
            // this one.
            if is_plain_name(name) && value.as_ref().is_none_or(|v| !v.contains(&0)) {
                env.push((name.to_string(), value.map(OsString::from_vec)));
            }
        } else if let Some(sha) = line.strip_prefix(RUNNER_CA_LINE) {
            runner.insert(sha);
        }
    }
    let runner = if runner.is_empty() {
        CertSet::default()
    } else {
        certs::parse(&bytes)
            .ok()?
            .into_iter()
            .filter(|c| {
                let sha: Sha = sha256(c);
                runner.contains(hex(&sha).as_str())
            })
            .collect()
    };
    Some(Opened { env, runner })
}

/// Make sure that `dir` holds the bundle `text`, and return its path.
///
/// An intact bundle only gets a new date, so that [`sweep`] keeps it. Otherwise
/// heph writes a temporary file and renames it. So nobody reads half a bundle,
/// and heph never writes to a bundle that a target has open.
///
/// This holds a lock on `dir`. Without it, the [`sweep`] of another heph could
/// see the old date and then delete the bundle that this returns.
pub(crate) fn ensure(dir: &Path, text: &str) -> anyhow::Result<PathBuf> {
    let path = dir.join(format!("{}.{EXTENSION}", hex(&sha256(text.as_bytes()))));
    std::fs::create_dir_all(dir).with_context(|| format!("create {dir:?}"))?;
    let folder = std::fs::File::open(dir).with_context(|| format!("open {dir:?}"))?;
    if let Err(e) = folder.lock() {
        // Not every filesystem has locks. There, no heph sweeps the folder.
        tracing::debug!(dir = %dir.display(), error = %e, "could not lock the CA bundles");
    }
    if read_intact(&path).is_some()
        && std::fs::File::open(&path)
            .and_then(|f| f.set_modified(SystemTime::now()))
            .is_ok()
    {
        return Ok(path);
    }
    // A container may run as another user. A user who cannot enter heph's home
    // still cannot read the bundles.
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))
        .with_context(|| format!("open {dir:?} to other users"))?;
    let mut file = tempfile::Builder::new()
        .prefix(TEMP_PREFIX)
        .tempfile_in(dir)
        .with_context(|| format!("create a file in {dir:?}"))?;
    file.write_all(text.as_bytes())
        .with_context(|| format!("write a CA bundle in {dir:?}"))?;
    file.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("open a CA bundle in {dir:?} to other users"))?;
    file.persist(&path)
        .with_context(|| format!("put the CA bundle at {path:?}"))?;
    Ok(path)
}

/// Delete the bundles in `dir` that no heph used for [`UNUSED_FOR`], and the
/// temporary files of a killed heph. A failure is only logged.
///
/// This does nothing if it cannot lock `dir` at once (see [`ensure`]). A later
/// heph sweeps the folder then.
pub(crate) fn sweep(dir: &Path, now: SystemTime) {
    let Ok(folder) = std::fs::File::open(dir) else {
        return;
    };
    if let Err(e) = folder.try_lock() {
        tracing::debug!(dir = %dir.display(), error = %e, "did not look for old CA bundles");
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let keep_for = if is_bundle_path(&path) {
            UNUSED_FOR
        } else if entry
            .file_name()
            .as_bytes()
            .starts_with(TEMP_PREFIX.as_bytes())
        {
            ABANDONED_FOR
        } else {
            continue;
        };
        let age = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|m| now.duration_since(m).ok());
        if age.is_some_and(|age| age > keep_for)
            && let Err(e) = std::fs::remove_file(&path)
        {
            tracing::debug!(path = %path.display(), error = %e, "could not delete an old CA bundle");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::machine::certs::tests::der;

    fn set(certs: &[u8]) -> CertSet {
        certs.iter().map(|n| der(*n)).collect()
    }

    fn machine(home: &Path) -> PathBuf {
        home.join(MACHINE_DIR)
    }

    #[test]
    fn a_bundle_says_what_hephs_own_values_were_and_whose_the_cas_are() {
        let home = tempfile::tempdir().expect("tempdir");
        let odd = OsString::from_vec(b"/corp \xff\n.pem".to_vec());
        let own = OwnEnv::from([
            ("SSL_CERT_FILE".into(), odd.clone()),
            ("OTHER_CA".into(), odd.clone()),
            ("TOKEN".into(), "secret".into()),
        ]);
        let text = render(&own, ["OTHER_CA"], &set(&[1, 2, 3]), &set(&[2]));
        assert_eq!(certs::parse(text.as_bytes()).expect("parse").len(), 3);

        let path = ensure(&machine(home.path()), &text).expect("write");
        let opened = open(&path).expect("open");
        assert_eq!(opened.runner, set(&[2]));
        assert_eq!(opened.env.len(), CA_VARS.len() + 1);
        for (name, value) in opened.env {
            let set = ["SSL_CERT_FILE", "OTHER_CA"].contains(&&*name);
            assert_eq!(value, set.then(|| odd.clone()), "{name}");
        }
    }

    #[test]
    fn a_bundle_that_was_changed_says_nothing() {
        let home = tempfile::tempdir().expect("tempdir");
        let text = format!("{FIRST_LINE}\n# env SSL_CERT_FILE L2V2aWw=\n");
        let path = ensure(&machine(home.path()), &text).expect("write");
        assert_eq!(open(&path).expect("open").env.len(), 1);
        std::fs::write(&path, format!("{FIRST_LINE}\n# env SSL_CERT_FILE\n")).expect("change");
        assert_eq!(open(&path), None);
    }

    #[test]
    fn only_a_bundles_own_place_is_ever_opened() {
        let sha = "a".repeat(64);
        assert!(is_bundle_path(Path::new(&format!("/h/machine/{sha}.pem"))));
        for path in [
            format!("machine/{sha}.pem"),
            format!("/h/machines/{sha}.pem"),
            format!("/h/machine/{sha}.crt"),
            format!("/h/machine/{sha}a.pem"),
            format!("/h/machine/{}.pem", "A".repeat(64)),
            "/h/machine/corp.pem".to_string(),
        ] {
            assert!(!is_bundle_path(Path::new(&path)), "{path}");
        }
    }

    #[test]
    fn a_bundle_is_found_anywhere_in_a_text() {
        let sha = "a".repeat(64);
        for text in [
            format!("/h/machine/{sha}.pem"),
            format!("A=/h/machine/{sha}.pem"),
            format!("/corp.pem:/h/machine/{sha}.pem:/x"),
            format!("/h/machine/corp.pem /machine/machine/{sha}.pem"),
        ] {
            assert!(names_a_bundle(&text), "{text}");
        }
        for text in [
            String::new(),
            format!("/h/machines/{sha}.pem"),
            format!("/h/machine/{sha}.crt"),
            format!("/h/machine/{sha}a.pem"),
            format!("/h/machine/{}é.pem", "a".repeat(62)),
            format!("/h/machine/{}.pem", "A".repeat(64)),
        ] {
            assert!(!names_a_bundle(&text), "{text}");
        }
    }

    #[test]
    fn a_damaged_bundle_is_written_again_and_everybody_can_read_it() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        let text = render(&OwnEnv::new(), [], &set(&[1]), &set(&[]));
        let path = ensure(&dir, &text).expect("write");
        std::fs::write(&path, "damaged").expect("damage");
        assert_eq!(ensure(&dir, &text).expect("again"), path);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
        let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
        assert_eq!(mode & 0o777, 0o644);
        assert_eq!(std::fs::read_dir(&dir).expect("ls").count(), 1);
    }

    /// Give the file the date of one that no heph used for too long.
    fn age(path: &Path) {
        let long_ago = SystemTime::now() - UNUSED_FOR - Duration::from_secs(60);
        std::fs::File::open(path)
            .and_then(|f| f.set_modified(long_ago))
            .expect("age");
    }

    fn lock(dir: &Path) -> std::fs::File {
        let folder = std::fs::File::open(dir).expect("open");
        folder.lock().expect("lock");
        folder
    }

    #[test]
    fn a_sweep_leaves_the_folder_to_a_heph_that_uses_it() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        let path = ensure(&dir, "text").expect("write");
        age(&path);
        let used = lock(&dir);
        sweep(&dir, SystemTime::now());
        assert!(path.exists());
        drop(used);
        sweep(&dir, SystemTime::now());
        assert!(!path.exists());
    }

    /// Without the lock, a target gets the path of a bundle that the sweep of
    /// another heph deletes.
    #[test]
    fn a_bundle_that_a_sweep_deletes_is_written_again() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        let path = ensure(&dir, "text").expect("write");
        let sweeping = lock(&dir);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::scope(|threads| {
            threads.spawn(|| tx.send(ensure(&dir, "text").expect("ensure")));
            let early = rx.recv_timeout(Duration::from_millis(100));
            assert!(early.is_err(), "it did not wait for the sweep");
            std::fs::remove_file(&path).expect("delete");
            drop(sweeping);
            assert_eq!(rx.recv().expect("a path"), path);
        });
        assert!(path.exists());
    }

    #[test]
    fn an_unused_bundle_is_deleted_and_a_used_one_kept() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        let text = |n| render(&OwnEnv::new(), [], &set(&[n]), &set(&[]));
        let unused = ensure(&dir, &text(1)).expect("write");
        let used = ensure(&dir, &text(2)).expect("write");
        let mine = dir.join("mine.pem");
        std::fs::write(&mine, "x").expect("write");
        for path in [&unused, &used, &mine] {
            age(path);
        }
        assert_eq!(ensure(&dir, &text(2)).expect("use"), used);

        sweep(&dir, SystemTime::now());
        assert!(!unused.exists());
        assert!(used.exists());
        assert!(mine.exists(), "heph did not write this file");
    }

    #[test]
    fn a_temporary_file_is_deleted_once_no_heph_can_still_write_it() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = dir.join(format!("{TEMP_PREFIX}x"));
        std::fs::write(&file, "half a bundle").expect("write");
        let written = std::fs::metadata(&file).and_then(|m| m.modified());
        let written = written.expect("date");
        sweep(&dir, written + ABANDONED_FOR);
        assert!(file.exists());
        sweep(&dir, written + ABANDONED_FOR + Duration::from_secs(1));
        assert!(!file.exists());
    }
}
