use anyhow::Context;
use std::collections::BTreeMap;
use std::io::{Read, Seek};
use std::path::PathBuf;

#[derive(Debug, Clone)]
pub enum IndexEntryKind {
    File,
    Symlink(PathBuf),
    Dir,
}

#[derive(Debug, Clone)]
pub struct IndexEntry {
    /// Byte offset of file content within the archive. Symlink/dir entries
    /// keep the offset for completeness but it should not be read.
    pub data_offset: u64,
    pub size: u64,
    pub mode: u32,
    pub kind: IndexEntryKind,
}

/// In-memory map from archive-relative path → `IndexEntry`. Built once per
/// layer over a seekable tar so FUSE reads can pread into the source bytes
/// without re-walking headers.
#[derive(Debug, Default, Clone)]
pub struct TarIndex {
    pub entries: BTreeMap<PathBuf, IndexEntry>,
}

/// The mode of an entry. A link has none of its own, so what its header says is
/// not read. Any other entry whose mode field is empty has the default.
pub(super) fn entry_mode(header: &tar::Header) -> std::io::Result<u32> {
    let kind = header.entry_type();
    if kind.is_symlink() {
        return Ok(0o777);
    }
    if header.as_old().mode.iter().all(|b| matches!(b, 0 | b' ')) {
        return Ok(if kind.is_dir() { 0o755 } else { 0o644 });
    }
    header.mode()
}

impl TarIndex {
    pub fn build<R: Read + Seek>(reader: R) -> anyhow::Result<Self> {
        let mut archive = tar::Archive::new(reader);
        let mut entries = BTreeMap::new();
        let iter = archive
            .entries_with_seek()
            .context("tar archive entries_with_seek")?;
        for entry in iter {
            let entry = entry.context("read tar entry header")?;
            let header = entry.header();
            let entry_type = header.entry_type();
            let path: PathBuf = entry.path().context("decode tar entry path")?.into_owned();
            let mode = entry_mode(header).context("read tar entry mode")?;
            let size = header.size().context("read tar entry size")?;
            let data_offset = entry.raw_file_position();

            let kind = if entry_type.is_symlink() {
                let target = entry
                    .link_name()
                    .context("decode tar symlink target")?
                    .map(|p| p.into_owned())
                    .ok_or_else(|| {
                        anyhow::anyhow!("tar symlink entry {:?} has no link name", path)
                    })?;
                IndexEntryKind::Symlink(target)
            } else if entry_type.is_dir() {
                IndexEntryKind::Dir
            } else if entry_type.is_file() {
                IndexEntryKind::File
            } else {
                // Hardlinks, fifos, devices etc. — out of scope for sandboxes.
                continue;
            };

            entries.insert(
                path,
                IndexEntry {
                    data_offset,
                    size,
                    mode,
                    kind,
                },
            );
        }
        Ok(Self { entries })
    }

    /// Relative paths of the file and symlink entries, directory entries
    /// excluded — the header-only enumeration backing
    /// [`Content::entry_paths`](crate::hartifactcontent::Content::entry_paths)
    /// for tar-backed content.
    pub fn entry_paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter(|(_, e)| !matches!(e.kind, IndexEntryKind::Dir))
            .map(|(path, _)| path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hartifactcontent::tar::TarPacker;
    use std::io::{Cursor, Read, Seek, SeekFrom};

    fn pack_files(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut packer = TarPacker::new();
        for (path, data) in files {
            packer.create_raw(data.to_vec(), (*path).to_string(), false);
        }
        let mut buf = Vec::new();
        packer.pack(&mut buf).expect("pack");
        buf
    }

    /// `tar::Header::new_gnu` leaves the mode empty, so a writer that forgets it
    /// makes such an archive. The index and the walk both read it, alike.
    #[test]
    fn an_entry_without_a_mode_has_the_default() {
        use crate::hartifactcontent::WalkEntryKind;
        use crate::hartifactcontent::tar::TarWalker;

        let mut b = tar::Builder::new(Vec::new());
        let header = |kind, size| {
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(kind);
            h.set_size(size);
            h
        };
        let mut dir = header(tar::EntryType::Directory, 0);
        b.append_data(&mut dir, "d/", std::io::empty())
            .expect("dir");
        let mut file = header(tar::EntryType::Regular, 1);
        b.append_data(&mut file, "d/f", &b"x"[..]).expect("file");
        let mut link = header(tar::EntryType::Symlink, 0);
        b.append_link(&mut link, "d/l", "f").expect("link");
        let mut odd = header(tar::EntryType::Symlink, 0);
        odd.as_old_mut().mode = *b"no mode!";
        b.append_link(&mut odd, "d/odd", "f").expect("link");
        let bytes = b.into_inner().expect("finish");

        let index = TarIndex::build(Cursor::new(bytes.clone())).expect("the index");
        let modes: Vec<_> = index
            .entries
            .iter()
            .map(|(path, e)| (path.to_str().expect("utf-8"), e.mode))
            .collect();
        let want = [
            ("d/", 0o755),
            ("d/f", 0o644),
            ("d/l", 0o777),
            ("d/odd", 0o777),
        ];
        assert_eq!(modes, want);
        let walked: Vec<_> = TarWalker::new(Cursor::new(bytes))
            .expect("walker")
            .map(|e| {
                let e = e.expect("entry");
                let x = matches!(e.kind, WalkEntryKind::File { x: true, .. });
                (e.path, x)
            })
            .collect();
        assert_eq!(
            walked,
            ["d/f", "d/l", "d/odd"].map(|path| (PathBuf::from(path), false))
        );
    }

    /// A mode that is there and is no number is a broken archive, still.
    #[test]
    fn a_broken_mode_of_a_file_is_refused() {
        let mut b = tar::Builder::new(Vec::new());
        let mut h = tar::Header::new_gnu();
        h.set_size(0);
        h.as_old_mut().mode = *b"no mode!";
        b.append_data(&mut h, "f", std::io::empty()).expect("file");
        let bytes = b.into_inner().expect("finish");
        let why = TarIndex::build(Cursor::new(bytes)).expect_err("not a mode");
        assert!(
            format!("{why:#}").contains("read tar entry mode"),
            "{why:#}"
        );
    }

    #[test]
    fn build_indexes_file_paths_and_sizes() {
        let buf = pack_files(&[
            ("a.txt", b"hello"),
            ("b/c.txt", b"world!!"),
            ("e.bin", &[0u8; 1024]),
        ]);
        let idx = TarIndex::build(Cursor::new(buf)).expect("build");
        assert_eq!(idx.entries.len(), 3);
        let a = idx.entries.get(std::path::Path::new("a.txt")).expect("a");
        assert!(matches!(a.kind, IndexEntryKind::File));
        assert_eq!(a.size, 5);
        let b = idx.entries.get(std::path::Path::new("b/c.txt")).expect("b");
        assert_eq!(b.size, 7);
        let e = idx.entries.get(std::path::Path::new("e.bin")).expect("e");
        assert_eq!(e.size, 1024);
    }

    #[test]
    fn data_offsets_point_to_correct_bytes() {
        let buf = pack_files(&[("a.txt", b"hello"), ("b.txt", b"world!")]);
        let idx = TarIndex::build(Cursor::new(buf.clone())).expect("build");
        let mut cur = Cursor::new(buf);
        let a = idx.entries.get(std::path::Path::new("a.txt")).expect("a");
        cur.seek(SeekFrom::Start(a.data_offset)).expect("seek");
        let mut out = vec![0u8; a.size as usize];
        cur.read_exact(&mut out).expect("read");
        assert_eq!(out, b"hello");

        let b = idx.entries.get(std::path::Path::new("b.txt")).expect("b");
        cur.seek(SeekFrom::Start(b.data_offset)).expect("seek");
        let mut out = vec![0u8; b.size as usize];
        cur.read_exact(&mut out).expect("read");
        assert_eq!(out, b"world!");
    }

    #[test]
    fn entry_paths_excludes_directories() {
        // Pack an explicit directory entry plus a file under it. entry_paths
        // must return the file (and any symlink) but not the directory.
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_mode(0o755);
            b.append_data(&mut dh, "d/", std::io::empty())
                .expect("append dir");
            let mut fh = tar::Header::new_gnu();
            fh.set_entry_type(tar::EntryType::Regular);
            fh.set_size(3);
            fh.set_mode(0o644);
            b.append_data(&mut fh, "d/f.txt", &b"abc"[..])
                .expect("append file");
            b.finish().expect("finish");
        }
        let idx = TarIndex::build(Cursor::new(buf)).expect("build");
        let paths = idx.entry_paths();
        assert!(
            paths.contains(&PathBuf::from("d/f.txt")),
            "file must be listed: {paths:?}"
        );
        assert!(
            !paths
                .iter()
                .any(|p| p == std::path::Path::new("d/") || p == std::path::Path::new("d")),
            "directory entry must be excluded: {paths:?}"
        );
    }

    /// The header scan and the walk must enumerate the same set.
    ///
    /// `Content::entry_paths` has two implementations — the trait default, which
    /// drives [`TarWalker`](crate::hartifactcontent::tar::TarWalker) and reads
    /// every byte to advance, and the tar-backed override, which seeks past file
    /// data. Cache artifacts use the override; anything reaching the default gets
    /// the walk. They are only interchangeable if they agree, and nothing checked
    /// that — which is how the engine's `GuardedArtifact` silently served the
    /// walk for every cached artifact while its callers documented a header scan.
    ///
    /// They agree as *sets*, not as sequences: the index is a `BTreeMap`, so it
    /// is sorted and collapses a repeated path, where the walk preserves tar
    /// order and repeats. Both consumers key by path (`detect_output_collisions`
    /// compares producers, `build_source_map` builds a map), so set equality is
    /// the property that matters — asserted here rather than assumed.
    #[cfg(unix)]
    #[test]
    fn header_scan_and_walk_enumerate_the_same_paths() {
        use crate::hartifactcontent::tar::TarWalker;
        use std::collections::BTreeSet;
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"data").unwrap();
        let link = dir.path().join("link.txt");
        symlink("target.txt", &link).unwrap();

        // A nested file, an explicit dir entry, a symlink, and a duplicate path.
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut dh = tar::Header::new_gnu();
            dh.set_entry_type(tar::EntryType::Directory);
            dh.set_size(0);
            dh.set_mode(0o755);
            b.append_data(&mut dh, "d/", std::io::empty()).expect("dir");
            for (path, data) in [
                ("d/f.txt", &b"abc"[..]),
                ("g.txt", b"z"),
                ("d/f.txt", b"abc"),
            ] {
                let mut fh = tar::Header::new_gnu();
                fh.set_entry_type(tar::EntryType::Regular);
                fh.set_size(data.len() as u64);
                fh.set_mode(0o644);
                b.append_data(&mut fh, path, data).expect("file");
            }
            let mut lh = tar::Header::new_gnu();
            lh.set_entry_type(tar::EntryType::Symlink);
            lh.set_size(0);
            lh.set_mode(0o777);
            b.append_link(&mut lh, "link.txt", "target.txt")
                .expect("symlink");
            b.finish().expect("finish");
        }

        let from_index: BTreeSet<PathBuf> = TarIndex::build(Cursor::new(buf.clone()))
            .expect("build")
            .entry_paths()
            .into_iter()
            .collect();
        let from_walk: BTreeSet<PathBuf> = TarWalker::new(Box::new(Cursor::new(buf)))
            .expect("walker")
            .map(|e| e.expect("entry").path)
            .collect();

        assert_eq!(
            from_index, from_walk,
            "the header scan and the walk must enumerate the same paths"
        );
        assert!(from_index.contains(std::path::Path::new("d/f.txt")));
        assert!(from_index.contains(std::path::Path::new("link.txt")));
        assert!(
            !from_index.contains(std::path::Path::new("d/")),
            "neither enumeration includes directory entries"
        );
    }

    #[cfg(unix)]
    #[test]
    fn build_indexes_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("target.txt");
        std::fs::write(&target, b"data").unwrap();
        let link = dir.path().join("link.txt");
        symlink("target.txt", &link).unwrap();
        let mut packer = TarPacker::new();
        packer.create_file(
            target.to_str().unwrap().to_string(),
            "target.txt".to_string(),
        );
        packer.create_file(link.to_str().unwrap().to_string(), "link.txt".to_string());
        let mut buf = Vec::new();
        packer.pack(&mut buf).expect("pack");
        let idx = TarIndex::build(Cursor::new(buf)).expect("build");
        let l = idx
            .entries
            .get(std::path::Path::new("link.txt"))
            .expect("link.txt indexed");
        match &l.kind {
            IndexEntryKind::Symlink(t) => assert_eq!(t, std::path::Path::new("target.txt")),
            other => panic!("expected symlink, got {:?}", other),
        }
    }
}
