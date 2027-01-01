//! The files of the bundles. A file has the hash of its text as its name, and this
//! knows nothing else of the text.

use crate::machine::certs::{self, hex, sha256};
use anyhow::Context as _;
use std::io::{Read as _, Write as _};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// The folder of the bundles, in heph's home.
pub const MACHINE_DIR: &str = "machine";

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

/// The text of the bundle at `path`. `None` if `path` is not that of a bundle, or the
/// text does not match its hash.
pub(super) fn read(path: &Path) -> Option<Vec<u8>> {
    if !is_bundle_path(path) {
        return None;
    }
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

/// The folder of the bundles, opened to lock it. A drop ends the lock.
///
/// A close alone does not end it. A process that heph starts at that moment has a
/// copy of the descriptor until its `exec`, and the copy keeps the lock.
struct Folder(std::fs::File);

impl Folder {
    fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::File::open(dir).map(Self)
    }
}

impl Drop for Folder {
    fn drop(&mut self) {
        // This fails only where the filesystem has no locks.
        _ = self.0.unlock();
    }
}

/// Make sure that `dir` holds the bundle `text`, and return its path.
///
/// An intact bundle only gets a new date, so that [`sweep`] keeps it. Otherwise
/// heph writes a temporary file and renames it. So nobody reads half a bundle,
/// and heph never writes to a bundle that a target has open.
///
/// This holds a lock on `dir`. Without it, the [`sweep`] of another heph could
/// see the old date and then delete the bundle that this returns.
pub(super) fn ensure(dir: &Path, text: &str) -> anyhow::Result<PathBuf> {
    let path = dir.join(format!("{}.{EXTENSION}", hex(&sha256(text.as_bytes()))));
    std::fs::create_dir_all(dir).with_context(|| format!("create {dir:?}"))?;
    let folder = Folder::open(dir).with_context(|| format!("open {dir:?}"))?;
    if let Err(e) = folder.0.lock() {
        // Not every filesystem has locks. There, no heph sweeps the folder.
        tracing::debug!(dir = %dir.display(), error = %e, "could not lock the CA bundles");
    }
    if read(&path).is_some()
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
    let Ok(folder) = Folder::open(dir) else {
        return;
    };
    if let Err(e) = folder.0.try_lock() {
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

    fn machine(home: &Path) -> PathBuf {
        home.join(MACHINE_DIR)
    }

    #[test]
    fn a_bundle_that_was_changed_is_not_read() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = ensure(&machine(home.path()), "text").expect("write");
        assert_eq!(read(&path).as_deref(), Some(b"text".as_slice()));
        std::fs::write(&path, "another text").expect("change");
        assert_eq!(read(&path), None);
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
        let path = ensure(&dir, "text").expect("write");
        std::fs::write(&path, "damaged").expect("damage");
        assert_eq!(ensure(&dir, "text").expect("again"), path);
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "text");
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

    fn lock(dir: &Path) -> Folder {
        let folder = Folder::open(dir).expect("open");
        folder.0.lock().expect("lock");
        folder
    }

    /// A process that heph starts has a copy of the descriptor until its `exec`. If
    /// the copy keeps the lock, the next sweep deletes nothing.
    #[test]
    fn a_lock_ends_while_a_new_process_still_has_the_folder_open() {
        let home = tempfile::tempdir().expect("tempdir");
        let dir = machine(home.path());
        let path = ensure(&dir, "text").expect("write");
        age(&path);
        let used = lock(&dir);
        let of_a_new_process = used.0.try_clone().expect("copy");
        drop(used);
        sweep(&dir, SystemTime::now());
        assert!(!path.exists());
        drop(of_a_new_process);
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
        let unused = ensure(&dir, "one").expect("write");
        let used = ensure(&dir, "two").expect("write");
        let mine = dir.join("mine.pem");
        std::fs::write(&mine, "x").expect("write");
        for path in [&unused, &used, &mine] {
            age(path);
        }
        assert_eq!(ensure(&dir, "two").expect("use"), used);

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
