use crate::engine::local_cache::{
    EntryWriter, Existence, LocalCache, MANIFESTS, NotFoundError, SizedReader, TargetStream,
    decode_manifest,
};
use anyhow::{Context, Result};
use hcore::hartifactcontent;
use hmodel::htaddr::Addr;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::{fs, io};

pub struct LocalCacheFS {
    root: PathBuf,
}

impl LocalCacheFS {
    pub fn new(root: PathBuf) -> Result<Self> {
        Ok(Self { root })
    }

    /// Directory holding all of a target's revisions:
    /// `<root>/<package>/__target_<name>[_<addr_hash>]/`.
    fn target_dir(&self, addr: &Addr) -> PathBuf {
        let mut path = self.root.clone();
        path.push(addr.package.as_str());
        if addr.args.is_empty() {
            path.push(format!("__target_{}", addr.name));
        } else {
            path.push(format!("__target_{}_{}", addr.name, addr.hash_str()));
        }
        path
    }

    fn get_path(&self, addr: &Addr, hashin: &str, name: &str) -> PathBuf {
        let mut path = self.target_dir(addr);
        path.push(hashin);
        path.push(name);
        path
    }

    /// The entry names under a revision directory, without the temp files of
    /// writers. It is lazy, so a check for any entry stops at the first.
    fn entry_names(rev_dir: &Path) -> Result<impl Iterator<Item = Result<String>> + '_> {
        let entries = match fs::read_dir(rev_dir) {
            Ok(e) => Some(e),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e).with_context(|| format!("read revision dir {rev_dir:?}")),
        };
        Ok(entries.into_iter().flatten().filter_map(move |entry| {
            let entry = match entry.with_context(|| format!("read dir entry under {rev_dir:?}")) {
                Ok(entry) => entry,
                Err(e) => return Some(Err(e)),
            };
            // Every entry name is written by heph, so is UTF-8.
            let name = entry.file_name().into_string().ok()?;
            (!name.starts_with(TEMP_PREFIX)).then_some(Ok(name))
        }))
    }
}

/// The first character of the name of a [`LocalCacheFS`] writer's temp file. No
/// entry name starts with it.
const TEMP_PREFIX: char = '.';

/// The writer behind [`LocalCacheFS::writer`]. It writes to a temp file and
/// renames it over the final path on [`EntryWriter::commit`], so the blob appears
/// atomically. A drop without a commit (a write error, an abandoned attempt)
/// deletes the temp file. The destination then keeps what it had, and never gets
/// a truncated blob.
struct AtomicFileWriter {
    file: Option<fs::File>,
    temp: PathBuf,
    dest: PathBuf,
    failed: bool,
    committed: bool,
}

impl io::Write for AtomicFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("cache writer already finalized"));
        };
        let res = file.write(buf);
        if res.is_err() {
            self.failed = true;
        }
        res
    }

    fn flush(&mut self) -> io::Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        let res = file.flush();
        if res.is_err() {
            self.failed = true;
        }
        res
    }
}

impl EntryWriter for AtomicFileWriter {
    fn commit(mut self: Box<Self>) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.failed,
            "cannot commit cache file {:?}: an earlier write failed",
            self.dest
        );
        let mut file = self
            .file
            .take()
            .with_context(|| format!("cache writer for {:?} already finalized", self.dest))?;
        file.flush()
            .with_context(|| format!("flush cache file {:?}", self.temp))?;
        drop(file);
        fs::rename(&self.temp, &self.dest)
            .with_context(|| format!("rename cache file {:?} into place", self.dest))?;
        // The rename moved the temp file, so `Drop` has nothing to delete.
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicFileWriter {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Dropped without a commit, or the commit failed: delete the temp file.
        // The destination keeps the complete blob it had, if any.
        drop(self.file.take());
        drop(fs::remove_file(&self.temp));
    }
}

impl LocalCache for LocalCacheFS {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> Result<SizedReader> {
        let path = self.get_path(addr, hashin, name);
        let file = match fs::File::open(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(anyhow::anyhow!(NotFoundError))?,
            res => {
                res.with_context(|| format!("Failed to open reader for cache path: {:?}", path))?
            }
        };

        let size = file
            .metadata()
            .with_context(|| format!("stat cache file: {:?}", path))?
            .len();

        Ok(SizedReader {
            size,
            reader: Box::new(file),
            bytes: None,
        })
    }

    /// Write to a sibling temp file and rename it into place on commit.
    ///
    /// The rename makes a blob appear atomically: a concurrent reader sees either
    /// the previous complete file or the new one, never a partial write. This
    /// matters because a blob can be written while another request holds only a
    /// *read* lock on the revision: a lazy remote pull writes into an entry that
    /// other callers already read. Both writers store the same content-addressed
    /// bytes, so either rename can be the last one.
    fn writer(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Box<dyn EntryWriter>> {
        let path = self.get_path(addr, hashin, name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create parent directories for: {:?}", path))?;
        }
        // The temp name does not include the entry's name, which may already use
        // all 255 bytes of a file name.
        let temp = path.with_file_name(format!(
            "{TEMP_PREFIX}{}.tmp",
            uuid::Uuid::new_v4().as_simple()
        ));
        let file = fs::File::create(&temp)
            .with_context(|| format!("Failed to create writer for cache path: {:?}", temp))?;
        Ok(Box::new(AtomicFileWriter {
            file: Some(file),
            temp,
            dest: path,
            failed: false,
            committed: false,
        }))
    }

    /// Rename `src` over the destination. This is the same `rename(2)` that ends
    /// every write in [`AtomicFileWriter::commit`], without the byte copy into a
    /// temp file. So it is atomic for a concurrent reader too.
    ///
    /// Returns `false`, not an error, when the rename fails, and the caller then
    /// copies the file. The usual failure is `EXDEV`: `src` is on another
    /// filesystem, as it always is for a sandbox behind a FUSE mount, and only a
    /// copy can move the bytes. Any other failure (a missing `src`, `EACCES`)
    /// also fails the copy, which reports it with an error that says what it was
    /// doing.
    fn adopt_file(&self, addr: &Addr, hashin: &str, name: &str, src: &Path) -> Result<bool> {
        let dest = self.get_path(addr, hashin, name);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create parent directories for: {:?}", dest))?;
        }
        match fs::rename(src, &dest) {
            Ok(()) => Ok(true),
            Err(e) => {
                tracing::debug!(
                    ?src, ?dest, error = %e,
                    "cannot adopt cache blob by rename; falling back to a copy"
                );
                Ok(false)
            }
        }
    }

    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        let path = self.get_path(addr, hashin, name);
        Ok(path.exists())
    }

    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Existence> {
        // The rename into place is the commit. There is no queue behind it, so
        // every answer of this backend is already committed.
        Ok(Existence::Committed(self.exists(addr, hashin, name)?))
    }

    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> Result<bool> {
        // There is no queue, so every answer of this backend is committed.
        self.exists(addr, hashin, name)
    }

    /// Costs a `stat`. The default implementation opens the entry.
    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> Result<Option<u64>> {
        let path = self.get_path(addr, hashin, name);
        match fs::metadata(&path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("stat cache file: {path:?}")),
        }
    }

    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> Result<()> {
        let path = self.get_path(addr, hashin, name);
        if path.exists() {
            fs::remove_file(&path)
                .with_context(|| format!("Failed to delete cache file: {:?}", path))?;
        }
        // Remove the revision dir and then the target dir when they are empty.
        // Otherwise empty directories accumulate, because in a spill cache only
        // large blobs live here and a delete often removes the last one.
        // `remove_dir` succeeds only on an empty dir, so a revision that still
        // has blobs stays. Its errors (not empty, already gone) are ignored on
        // purpose.
        if let Some(rev_dir) = path.parent()
            && fs::remove_dir(rev_dir).is_ok()
            && let Some(target_dir) = rev_dir.parent()
        {
            drop(fs::remove_dir(target_dir));
        }
        Ok(())
    }

    fn list_targets(&self) -> Result<TargetStream> {
        let mut out = Vec::new();
        collect_targets(&self.root, &mut out)?;
        Ok(Box::new(out.into_iter().map(Ok)))
    }

    /// A revision that holds only a killed writer's temp file is not listed,
    /// because it has no entry to read or delete.
    fn list_target_entries(&self, addr: &Addr) -> Result<Vec<String>> {
        let dir = self.target_dir(addr);
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("read target dir {dir:?}")),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("read dir entry under {dir:?}"))?;
            if entry
                .file_type()
                .with_context(|| format!("stat {:?}", entry.path()))?
                .is_dir()
                && let Some(name) = entry.file_name().to_str()
                && Self::entry_names(&entry.path())?
                    .next()
                    .transpose()?
                    .is_some()
            {
                out.push(name.to_string());
            }
        }
        Ok(out)
    }

    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> Result<Vec<String>> {
        Self::entry_names(&self.target_dir(addr).join(hashin))?.collect()
    }

    fn seekable_reader(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        let path = self.get_path(addr, hashin, name);
        match fs::File::open(&path) {
            Ok(f) => Ok(Some(Box::new(f))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(anyhow::anyhow!(NotFoundError)),
            Err(e) => {
                Err(e).with_context(|| format!("open seekable reader for cache path: {:?}", path))
            }
        }
    }

    /// `Some` only for a blob that is in this backend. It is normally the *blob*
    /// half of [`LocalCacheSpill`], which stores only entries over the spill
    /// threshold here. A smaller entry is a sqlite row and has no file at this
    /// path. The callers of `Content::file_path` open the path they get and do
    /// not fall back to the stream, so a path to a missing file is a read error.
    ///
    /// Costs one `stat(2)`, only when an artifact goes to a plugin or into a
    /// FUSE sandbox.
    ///
    /// [`LocalCacheSpill`]: crate::engine::local_cache_spill::LocalCacheSpill
    fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<PathBuf> {
        let path = self.get_path(addr, hashin, name);
        match fs::metadata(&path) {
            Ok(m) if m.is_file() => Some(path),
            Ok(_) => None,
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            // Not-found is the usual answer, for every key under the threshold.
            // Any other error (`EACCES` on the blobs dir, `EIO`) can turn the
            // direct open off for *every* artifact, and the build only looks
            // slow. So it is logged. `Path::is_file` would hide it as `false`.
            Err(e) => {
                tracing::debug!(?path, error = %e, "stat cache blob for direct-open path");
                None
            }
        }
    }
}

/// Walks `dir` recursively and pushes the addr of each `__target_*` directory
/// (one per target) once. The addr comes from `manifest.target` of any one
/// revision, because the on-disk path holds only a hash of an addr with args.
/// Does not descend into a target dir. A target whose manifests are all missing
/// or corrupt is skipped, which GC tolerates.
fn collect_targets(dir: &Path, out: &mut Vec<String>) -> Result<()> {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("read cache dir {dir:?}")),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read dir entry under {dir:?}"))?;
        let path = entry.path();
        if !entry
            .file_type()
            .with_context(|| format!("stat {path:?}"))?
            .is_dir()
        {
            continue;
        }
        let is_target = entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with("__target_"));
        if is_target {
            if let Some(addr) = read_any_target_addr(&path)? {
                out.push(addr);
            }
        } else {
            collect_targets(&path, out)?;
        }
    }
    Ok(())
}

/// Read `manifest.target` from the first revision under a target dir that has a
/// readable manifest (any of `MANIFESTS`). `None` if none do.
fn read_any_target_addr(target_dir: &Path) -> Result<Option<String>> {
    for entry in fs::read_dir(target_dir).with_context(|| format!("read {target_dir:?}"))? {
        let entry = entry.with_context(|| format!("read dir entry under {target_dir:?}"))?;
        if !entry
            .file_type()
            .with_context(|| format!("stat {:?}", entry.path()))?
            .is_dir()
        {
            continue;
        }
        for name in MANIFESTS {
            let manifest_path = entry.path().join(name);
            let buf = match fs::read(&manifest_path) {
                Ok(b) => b,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("read {manifest_path:?}")),
            };
            if let Ok(manifest) = decode_manifest(name, &buf) {
                return Ok(Some(manifest.target));
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use tempfile::tempdir;

    #[test]
    fn test_local_cache_fs() -> Result<()> {
        let dir = tempdir()?;

        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("test_pkg"),
            "test_target".to_string(),
            Default::default(),
        );
        let hashin = "abc123hash";
        let name = "output.txt";

        assert!(!cache.exists(&addr, hashin, name)?);

        let mut writer = cache.writer(&addr, hashin, name)?;
        writer.write_all(b"hello cache")?;
        writer.commit()?;

        assert!(cache.exists(&addr, hashin, name)?);

        let sized = cache.reader(&addr, hashin, name)?;
        assert_eq!(sized.size, b"hello cache".len() as u64);
        let mut reader = sized.reader;
        let mut content = String::new();
        reader.read_to_string(&mut content)?;
        assert_eq!(content, "hello cache");

        cache.delete(&addr, hashin, name)?;
        assert!(!cache.exists(&addr, hashin, name)?);

        Ok(())
    }

    /// `file_path` returns a path only for a file that is on disk. Under
    /// [`LocalCacheSpill`] this backend is asked about every key, also the small
    /// ones that live in sqlite and have no file here. A consumer opens the path
    /// it gets and does not fall back to the byte stream, so a path to a missing
    /// file is a read error, not a slower read.
    ///
    /// [`LocalCacheSpill`]: crate::engine::local_cache_spill::LocalCacheSpill
    #[test]
    fn file_path_is_none_until_the_blob_is_on_disk() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );

        assert!(
            cache.file_path(&addr, "h", "out.tar").is_none(),
            "no blob written: must not name a path that does not exist"
        );

        let mut w = cache.writer(&addr, "h", "out.tar")?;
        w.write_all(b"bytes")?;
        w.commit()?;

        let path = cache
            .file_path(&addr, "h", "out.tar")
            .expect("written blob has a path");
        assert_eq!(std::fs::read(&path)?, b"bytes", "path names the blob");

        // GC deletes the blob, and the path goes with it.
        cache.delete(&addr, "h", "out.tar")?;
        assert!(
            cache.file_path(&addr, "h", "out.tar").is_none(),
            "deleted blob must not keep answering with a path"
        );
        Ok(())
    }

    /// Adoption writes an entry without a copy: the file *becomes* the blob. It
    /// reads back like any other entry and is at the path `file_path` returns.
    /// It is gone from the caller's sandbox, because the caller gave it away.
    #[test]
    fn adopt_file_moves_the_source_into_place() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(dir.path().join("cache"))?;
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );

        let src = dir.path().join("collected.tar");
        std::fs::write(&src, b"packed bytes")?;

        assert!(cache.adopt_file(&addr, "h", "out.tar", &src)?);
        assert!(!src.exists(), "the adopted file is moved, not copied");

        let mut got = String::new();
        cache
            .reader(&addr, "h", "out.tar")?
            .reader
            .read_to_string(&mut got)?;
        assert_eq!(got, "packed bytes");
        assert_eq!(
            std::fs::read(cache.file_path(&addr, "h", "out.tar").expect("path"))?,
            b"packed bytes",
            "an adopted blob is a blob like any other"
        );
        Ok(())
    }

    /// A failed rename returns `false`, not an error: the caller still has the
    /// file and copies it instead. The usual cause is `EXDEV` (a sandbox behind
    /// a FUSE mount). This test uses a missing source, because both are a failed
    /// `rename(2)`.
    #[test]
    fn adopt_file_declines_when_the_rename_fails() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(dir.path().join("cache"))?;
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );

        assert!(!cache.adopt_file(&addr, "h", "out.tar", &dir.path().join("gone.tar"))?);
        assert!(
            !cache.exists(&addr, "h", "out.tar")?,
            "a declined adoption commits nothing"
        );
        Ok(())
    }

    /// When a blob is written twice under one key, the last write wins, also for
    /// an adoption. The destination may already hold a complete file, and
    /// `rename(2)` replaces it atomically for a concurrent reader.
    #[test]
    fn adopt_file_replaces_an_existing_blob() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(dir.path().join("cache"))?;
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );

        let mut w = cache.writer(&addr, "h", "out.tar")?;
        w.write_all(b"first")?;
        w.commit()?;

        let src = dir.path().join("second.tar");
        std::fs::write(&src, b"second")?;
        assert!(cache.adopt_file(&addr, "h", "out.tar", &src)?);

        let mut got = String::new();
        cache
            .reader(&addr, "h", "out.tar")?
            .reader
            .read_to_string(&mut got)?;
        assert_eq!(got, "second");
        Ok(())
    }

    /// An entry name, which includes the generation, may use all 255 bytes of a
    /// file name, so the name of the temp file must not be longer. A revision
    /// that holds only a killed writer's temp file is not listed.
    #[test]
    fn long_names_fit_and_temp_files_are_not_entries() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );
        let long = format!("{:x<255}", "v3.g0123456789abcdef.out_");
        let mut w = cache.writer(&addr, "h", &long)?;
        w.write_all(b"long")?;
        assert!(
            cache.list_target_entries(&addr)?.is_empty(),
            "only a temp file so far"
        );
        w.commit()?;
        assert_eq!(cache.list_entry_names(&addr, "h")?, [long]);
        assert_eq!(cache.list_target_entries(&addr)?, ["h"]);
        Ok(())
    }

    #[test]
    fn test_list_targets_and_entries_fs() -> Result<()> {
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "t".to_string(),
            Default::default(),
        );
        // One revision per manifest name, each in its own layout. The addr can
        // be read from any of them.
        let hashins = ["h1", "h2", "h3"];
        for (h, manifest_name) in hashins.into_iter().zip(MANIFESTS) {
            write_manifest(&cache, &addr, h, manifest_name)?;
        }

        // One distinct target, recovered from the manifest's `target` field.
        let targets = cache.list_targets()?.collect::<Result<Vec<_>>>()?;
        assert_eq!(targets, vec![addr.format()]);

        let mut entries = cache.list_target_entries(&addr)?;
        entries.sort();
        assert_eq!(entries, hashins.map(String::from));
        Ok(())
    }

    /// Writes an empty revision of `addr` under `manifest_name`, in the borsh
    /// layout of that name.
    fn write_manifest(
        cache: &LocalCacheFS,
        addr: &Addr,
        hashin: &str,
        manifest_name: &str,
    ) -> Result<()> {
        use crate::engine::local_cache::{MANIFEST_V3, Manifest, ManifestV2};
        let v2 = ManifestV2 {
            version: "1.0.0".to_string(),
            target: addr.format(),
            created_at_nanos: 0,
            hashin: hashin.to_string(),
            artifacts: vec![],
        };
        let mut w = cache.writer(addr, hashin, manifest_name)?;
        if manifest_name == MANIFEST_V3 {
            let v3 = Manifest {
                host_paths: vec!["/nix/store/x".to_string()],
                ..Manifest::from(v2)
            };
            borsh::to_writer(&mut w, &v3)?;
        } else {
            borsh::to_writer(&mut w, &v2)?;
        }
        w.commit()?;
        Ok(())
    }

    /// A target whose only revisions are v3 is listed, so GC reaches it. A v3
    /// manifest does not decode in the v2 layout, because it has a trailing
    /// list. A reader that tried only that layout would skip the target.
    #[test]
    fn read_any_target_addr_lists_v3() -> Result<()> {
        use crate::engine::local_cache::MANIFEST_V3;
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "v3only".to_string(),
            Default::default(),
        );
        write_manifest(&cache, &addr, "h1", MANIFEST_V3)?;
        write_manifest(&cache, &addr, "h2", MANIFEST_V3)?;

        let targets = cache.list_targets()?.collect::<Result<Vec<_>>>()?;
        assert_eq!(targets, vec![addr.format()]);
        Ok(())
    }

    #[test]
    fn test_seekable_reader_fs() -> Result<()> {
        use std::io::Seek;
        use std::io::SeekFrom;
        let dir = tempdir()?;
        let cache = LocalCacheFS::new(PathBuf::from(dir.path()))?;
        let addr = hmodel::htaddr::Addr::new(
            hmodel::htpkg::PkgBuf::from("p"),
            "t".to_string(),
            Default::default(),
        );
        let mut w = cache.writer(&addr, "h", "blob")?;
        w.write_all(b"0123456789abcdef")?;
        w.commit()?;

        let mut r = cache
            .seekable_reader(&addr, "h", "blob")?
            .expect("fs cache must support seekable_reader");
        r.seek(SeekFrom::Start(4))?;
        let mut buf = [0u8; 4];
        r.read_exact(&mut buf)?;
        assert_eq!(&buf, b"4567");
        Ok(())
    }
}
