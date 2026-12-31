//! Caches the digests of `local` asset files. Each digest is stored with the
//! file's stat, so an unchanged file is not read again.
//!
//! The stat is `(dev, inode, size, mtime_ns, ctime_ns)`. `mtime` alone misses
//! an edit within one timestamp tick, and a copy that preserves mtimes. `ctime`
//! cannot be set back. A digest from here never reaches a def hash or a
//! persisted cache key. It is only for display (`heph tool plugin list`).
//!
//! One record per file, named by the sha256 of its absolute path:
//!
//! ```text
//! heph-local-digest 1
//! <dev> <ino> <size> <mtime_ns> <ctime_ns> <sha256 hex>
//! <path>
//! ```

use std::io::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use sha2::Digest as _;

const HEADER: &str = "heph-local-digest 1";

/// A file's digest, and whether this call read the file to get it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalDigest {
    pub sha256: [u8; 32],
    pub recomputed: bool,
}

/// The digest cache under one directory (`~/.heph/plugins/local-digests`).
#[derive(Clone, Debug)]
pub struct LocalDigests {
    dir: PathBuf,
}

/// The stat of the file for which a cached digest is valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i128,
    ctime_ns: i128,
}

impl Stamp {
    fn of(md: &std::fs::Metadata) -> Self {
        Self {
            dev: md.dev(),
            ino: md.ino(),
            size: md.size(),
            mtime_ns: i128::from(md.mtime()) * 1_000_000_000 + i128::from(md.mtime_nsec()),
            ctime_ns: i128::from(md.ctime()) * 1_000_000_000 + i128::from(md.ctime_nsec()),
        }
    }
}

impl LocalDigests {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    fn record_path(&self, path: &Path) -> PathBuf {
        let name = hex::encode(sha2::Sha256::digest(path.as_os_str().as_bytes()));
        self.dir.join(name)
    }

    /// The sha256 of the regular file at `path`, which must be absolute. It
    /// comes from the cache if the file's stat is unchanged. Otherwise this
    /// reads the file and records the digest.
    pub fn digest(&self, path: &Path) -> anyhow::Result<LocalDigest> {
        let before = std::fs::metadata(path).with_context(|| format!("stat {}", path.display()))?;
        if !before.is_file() {
            anyhow::bail!("{} is not a regular file", path.display());
        }
        let stamp = Stamp::of(&before);
        let record = self.record_path(path);
        if let Some(sha256) = std::fs::read(&record)
            .ok()
            .and_then(|bytes| parse(&bytes, path, stamp))
        {
            return Ok(LocalDigest {
                sha256,
                recomputed: false,
            });
        }

        let mut f =
            std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut hasher = sha2::Sha256::new();
        let mut buf = vec![0u8; 64 << 10];
        loop {
            let n = std::io::Read::read(&mut f, &mut buf)
                .with_context(|| format!("read {}", path.display()))?;
            let Some(chunk) = buf.get(..n).filter(|c| !c.is_empty()) else {
                break;
            };
            hasher.update(chunk);
        }
        let sha256: [u8; 32] = hasher.finalize().into();
        // Record the digest only if the file did not change during the read.
        // Otherwise the digest may match neither version of the file.
        let after = f
            .metadata()
            .with_context(|| format!("stat {}", path.display()))?;
        if Stamp::of(&after) == stamp
            && let Err(err) = self.write_record(&record, path, stamp, &sha256)
        {
            tracing::debug!(error = %format!("{err:#}"), path = %path.display(), "cache local digest");
        }
        Ok(LocalDigest {
            sha256,
            recomputed: true,
        })
    }

    fn write_record(
        &self,
        record: &Path,
        path: &Path,
        stamp: Stamp,
        sha256: &[u8; 32],
    ) -> anyhow::Result<()> {
        std::fs::create_dir_all(&self.dir)
            .with_context(|| format!("create {}", self.dir.display()))?;
        let mut body = format!(
            "{HEADER}\n{} {} {} {} {} {}\n",
            stamp.dev,
            stamp.ino,
            stamp.size,
            stamp.mtime_ns,
            stamp.ctime_ns,
            hex::encode(sha256)
        )
        .into_bytes();
        body.extend_from_slice(path.as_os_str().as_bytes());
        // Write beside the record, then rename over it. A reader then sees the
        // old record or the whole new one.
        let tmp = record.with_extension(format!("tmp{}", std::process::id()));
        let mut f =
            std::fs::File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
        f.write_all(&body)
            .with_context(|| format!("write {}", tmp.display()))?;
        drop(f);
        std::fs::rename(&tmp, record).with_context(|| format!("write {}", record.display()))
    }

    /// Removes the records of files that do not exist, and returns how many it
    /// removed.
    pub fn gc(&self) -> anyhow::Result<usize> {
        let rd = match std::fs::read_dir(&self.dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e).with_context(|| format!("list {}", self.dir.display())),
        };
        let mut dropped = 0;
        for ent in rd {
            let ent = ent.with_context(|| format!("list {}", self.dir.display()))?;
            let record = ent.path();
            let gone = match std::fs::read(&record) {
                Ok(bytes) => recorded_path(&bytes).is_none_or(|p| !p.exists()),
                Err(_) => true,
            };
            if gone {
                std::fs::remove_file(&record)
                    .with_context(|| format!("remove {}", record.display()))?;
                dropped += 1;
            }
        }
        Ok(dropped)
    }
}

/// The digest a record holds for `path` at `stamp`, or `None`.
fn parse(bytes: &[u8], path: &Path, stamp: Stamp) -> Option<[u8; 32]> {
    let (head, rest) = split_line(bytes)?;
    if head != HEADER.as_bytes() {
        return None;
    }
    let (fields, recorded) = split_line(rest)?;
    if recorded != path.as_os_str().as_bytes() {
        return None;
    }
    let fields = std::str::from_utf8(fields).ok()?;
    let mut it = fields.split(' ');
    let got = Stamp {
        dev: it.next()?.parse().ok()?,
        ino: it.next()?.parse().ok()?,
        size: it.next()?.parse().ok()?,
        mtime_ns: it.next()?.parse().ok()?,
        ctime_ns: it.next()?.parse().ok()?,
    };
    let mut sha256 = [0u8; 32];
    hex::decode_to_slice(it.next()?, &mut sha256).ok()?;
    (it.next().is_none() && got == stamp).then_some(sha256)
}

/// The path a record is for, or `None` for one this heph did not write.
fn recorded_path(bytes: &[u8]) -> Option<PathBuf> {
    let (head, rest) = split_line(bytes)?;
    if head != HEADER.as_bytes() {
        return None;
    }
    let (_, path) = split_line(rest)?;
    Some(PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

fn split_line(bytes: &[u8]) -> Option<(&[u8], &[u8])> {
    let at = bytes.iter().position(|&b| b == b'\n')?;
    Some((bytes.get(..at)?, bytes.get(at + 1..)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    /// A second call for an unchanged `local` file does not read it again. An
    /// edit with the same size and a restored mtime causes a new read, and so
    /// does a replacement by another inode. `gc` removes the records of files
    /// that do not exist.
    #[test]
    fn local_digest_cached_by_stat() {
        let tmp = hcore::fsutil::tempdir().unwrap();
        let cache = LocalDigests::new(tmp.path().join("digests"));
        let file = tmp.path().join("lib.star");
        std::fs::write(&file, b"def f(): pass\n").unwrap();
        // Use an mtime in the past, so that restoring it really sets it back.
        let past = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(past)
            .unwrap();

        let first = cache.digest(&file).unwrap();
        assert!(first.recomputed);
        assert_eq!(
            first.sha256,
            <[u8; 32]>::from(sha2::Sha256::digest(b"def f(): pass\n"))
        );
        let second = cache.digest(&file).unwrap();
        assert_eq!(
            second,
            LocalDigest {
                recomputed: false,
                ..first
            }
        );

        // The size is the same and the mtime is set back, so only the ctime
        // shows the edit.
        std::fs::write(&file, b"def g(): pass\n").unwrap();
        let f = std::fs::File::options().write(true).open(&file).unwrap();
        f.set_modified(past).unwrap();
        drop(f);
        let edited = cache.digest(&file).unwrap();
        assert!(
            edited.recomputed,
            "a same-size edit with its mtime restored was missed"
        );
        assert_ne!(edited.sha256, first.sha256);
        assert!(!cache.digest(&file).unwrap().recomputed);

        // Replace the file by another inode with the same bytes.
        let other = tmp.path().join("other");
        std::fs::write(&other, b"def g(): pass\n").unwrap();
        std::fs::rename(&other, &file).unwrap();
        let replaced = cache.digest(&file).unwrap();
        assert!(
            replaced.recomputed,
            "a replacement by another inode was missed"
        );
        assert_eq!(replaced.sha256, edited.sha256);

        // A file that is gone loses its record; a live one keeps it.
        let gone = tmp.path().join("gone.star");
        std::fs::write(&gone, b"x").unwrap();
        cache.digest(&gone).unwrap();
        std::fs::remove_file(&gone).unwrap();
        assert_eq!(cache.gc().unwrap(), 1);
        assert!(!cache.digest(&file).unwrap().recomputed);
        assert_eq!(cache.gc().unwrap(), 0);
    }

    #[test]
    fn refuses_a_directory() {
        let tmp = hcore::fsutil::tempdir().unwrap();
        let cache = LocalDigests::new(tmp.path().join("digests"));
        cache.digest(tmp.path()).unwrap_err();
    }
}
