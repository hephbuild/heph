//! The per-home key that hides the digest of env-derived material.
//!
//! A source whose material derives from host environment values reports a
//! digest of those values ([`Material::env_digest`]). The host folds it into
//! the resolution key the material is handed out under. That key reaches
//! places a secret must not: the disk entries of credentials acquired through
//! it, and `heph auth explain`. With an unkeyed digest there, anyone who reads
//! it could confirm a guess at the value (a short token, a known account id) by
//! hashing the guess. So the host keys the reported digest with BLAKE3 under a
//! secret that exists only in this home. Without that file, a resolution key
//! that is printed or stored says nothing about the values.
//!
//! The key file is `<home>/auth.key`, 32 random bytes at mode `0600`. It is
//! beside the credential store rather than inside it, so clearing the store
//! does not change the key. It is created once, atomically: the bytes go to a
//! temporary sibling, which is then linked into place without replacing. Two
//! processes that race to create it both use the file that got there first.
//!
//! Losing or corrupting the file costs only cache reuse. Env-derived material
//! is never persisted, so a new key only moves the keys of the credentials
//! acquired through it, and their old entries go unread. So nothing here fails
//! a run: a file that cannot be read or written yields a key for this process
//! alone.
//!
//! [`Material::env_digest`]: hplugin::credential::Material::env_digest

use anyhow::Context as _;
use std::path::{Path, PathBuf};

/// The key's length: BLAKE3's keyed mode takes exactly 32 bytes.
const KEY_LEN: usize = blake3::KEY_LEN;

/// `<home>/auth.key`.
pub(crate) fn key_path(home: &Path) -> PathBuf {
    home.join("auth.key")
}

/// The digest folded into a resolution key: `digest`, as a source reported
/// it, keyed with this home's key.
pub(crate) fn keyed_digest(key: &[u8; KEY_LEN], digest: &str) -> String {
    blake3::keyed_hash(key, digest.as_bytes())
        .to_hex()
        .to_string()
}

/// This home's key, created on first use. Never fails: see the module docs.
pub(crate) fn load_or_create(home: &Path) -> [u8; KEY_LEN] {
    match try_load_or_create(home) {
        Ok(key) => key,
        Err(err) => {
            tracing::warn!(
                path = %key_path(home).display(),
                error = format!("{err:#}"),
                "cannot keep the env-digest key; using one for this process only, \
                 so credentials derived from env-sourced material are not reused \
                 across runs"
            );
            fresh()
        }
    }
}

fn try_load_or_create(home: &Path) -> anyhow::Result<[u8; KEY_LEN]> {
    let path = key_path(home);
    match read(&path)? {
        Some(Ok(key)) => return Ok(key),
        Some(Err(len)) => {
            // The new key replaces the bad file. Two processes that both do this
            // can end up with different keys, which costs reuse, not
            // correctness.
            tracing::debug!(path = %path.display(), len, "env-digest key file is corrupt; regenerating");
            return write(&path, false);
        }
        None => {}
    }
    write(&path, true)
}

/// `None` when the file does not exist; `Some(Err(len))` when it holds
/// anything but a key.
fn read(path: &Path) -> anyhow::Result<Option<Result<[u8; KEY_LEN], usize>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(
            <[u8; KEY_LEN]>::try_from(bytes.as_slice())
                .ok()
                .ok_or(bytes.len()),
        )),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Write a fresh key to `path` through a `0600` temporary sibling. With
/// `exclusive`, an existing file wins: the key returned is whatever `path`
/// holds afterwards, so every racer agrees.
fn write(path: &Path, exclusive: bool) -> anyhow::Result<[u8; KEY_LEN]> {
    use std::io::Write as _;
    let dir = path
        .parent()
        .with_context(|| format!("{} names no directory", path.display()))?;
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let key = fresh();
    let mut builder = tempfile::Builder::new();
    builder.prefix(".auth.key.").suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut tmp = builder
        .tempfile_in(dir)
        .with_context(|| format!("create a temporary file beside {}", path.display()))?;
    tmp.write_all(&key)
        .and_then(|()| tmp.as_file().sync_all())
        .with_context(|| format!("write {}", tmp.path().display()))?;
    if !exclusive {
        tmp.persist(path)
            .map_err(|e| e.error)
            .with_context(|| format!("replace {}", path.display()))?;
        return Ok(key);
    }
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(key),
        Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
            // Another process created it first: theirs is the key.
            match read(path)? {
                Some(Ok(theirs)) => Ok(theirs),
                // Theirs is unreadable as a key (or was removed again): ours
                // goes in its place.
                _ => write(path, false),
            }
        }
        Err(e) => Err(e.error).with_context(|| format!("create {}", path.display())),
    }
}

/// 32 bytes from the OS's CSPRNG. Its failure is the only one here that panics.
/// The rest of the process cannot work without it either (uuids, temp names),
/// and a constant key would protect nothing.
fn fresh() -> [u8; KEY_LEN] {
    let mut key = [0u8; KEY_LEN];
    getrandom::fill(&mut key).expect("the OS random number generator failed");
    key
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_home_keeps_one_key() {
        let home = tempfile::tempdir().expect("tempdir");
        let a = load_or_create(home.path());
        let b = load_or_create(home.path());
        assert_eq!(a, b);
        assert_eq!(keyed_digest(&a, "d"), keyed_digest(&b, "d"));
    }

    #[test]
    fn another_home_digests_apart() {
        let (h1, h2) = (
            tempfile::tempdir().expect("tempdir"),
            tempfile::tempdir().expect("tempdir"),
        );
        let (k1, k2) = (load_or_create(h1.path()), load_or_create(h2.path()));
        assert_ne!(keyed_digest(&k1, "d"), keyed_digest(&k2, "d"));
    }

    #[test]
    fn the_digest_depends_on_its_input() {
        let home = tempfile::tempdir().expect("tempdir");
        let k = load_or_create(home.path());
        assert_ne!(keyed_digest(&k, "a"), keyed_digest(&k, "b"));
    }

    /// What the key folds in is neither the source's plain digest nor any
    /// unkeyed hash of it, which a reader could recompute from a guess.
    #[test]
    fn the_folded_digest_is_not_recomputable_without_the_key() {
        let home = tempfile::tempdir().expect("tempdir");
        let k = load_or_create(home.path());
        let plain = format!("{:032x}", xxhash_rust::xxh3::xxh3_128(b"secret"));
        let folded = keyed_digest(&k, &plain);
        assert_ne!(folded, plain);
        assert_ne!(folded, blake3::hash(plain.as_bytes()).to_hex().to_string());
        assert_ne!(folded, keyed_digest(&[0; KEY_LEN], &plain));
    }

    #[cfg(unix)]
    #[test]
    fn the_key_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt as _;
        let home = tempfile::tempdir().expect("tempdir");
        let key = load_or_create(home.path());
        let path = key_path(home.path());
        let meta = std::fs::metadata(&path).expect("key file");
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&path).expect("read"), key);
    }

    #[test]
    fn racing_creators_agree_on_one_key() {
        let home = tempfile::tempdir().expect("tempdir");
        let barrier = std::sync::Barrier::new(16);
        let keys: Vec<[u8; KEY_LEN]> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        load_or_create(home.path())
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread"))
                .collect()
        });
        let on_disk = std::fs::read(key_path(home.path())).expect("read");
        for k in &keys {
            assert_eq!(k.as_slice(), on_disk.as_slice());
        }
        // No temporary sibling is left behind.
        let left: Vec<_> = std::fs::read_dir(home.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(left, [std::ffi::OsString::from("auth.key")]);
    }

    #[test]
    fn a_corrupt_key_file_is_regenerated() {
        let home = tempfile::tempdir().expect("tempdir");
        let path = key_path(home.path());
        std::fs::write(&path, b"short").expect("write");
        let key = load_or_create(home.path());
        assert_eq!(std::fs::read(&path).expect("read"), key);
        assert_eq!(load_or_create(home.path()), key);
    }

    #[test]
    fn an_unwritable_home_still_yields_a_key() {
        // A home that is a file: nothing can be created under it.
        let dir = tempfile::tempdir().expect("tempdir");
        let home = dir.path().join("not-a-dir");
        std::fs::write(&home, b"").expect("write");
        let a = load_or_create(&home);
        let b = load_or_create(&home);
        // A key for this process alone: usable, never stable.
        assert_ne!(a, b);
    }
}
