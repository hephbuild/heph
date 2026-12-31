//! Views: the files of an existing [`Content`] at other paths.
//!
//! [`ViewContent`] wraps another `Content` with a [`PathMapping`], and copies
//! nothing. [`Content::walk`] changes only the *paths* of the entries. It passes on
//! the `Read` of each file as it is, so to stage a view costs the same as to stage
//! its source.
//!
//! The target that makes a view is not cacheable, so no revision of it is written.
//! The *source* target is cached as usual, and each build makes the view again from
//! the list of paths, which is cheap.
//!
//! The target that makes a view decides the path of each file, and gives the view
//! the finished mapping.
//!
//! # Hashing
//!
//! [`ViewContent::hashout`] is a hash of the source's hashout and the mapping, not
//! of the bytes. That is correct because a view adds only the mapping: the same
//! source with the same mapping always gives the same output. A hash of the bytes
//! would have to read all of them, which a view must avoid.
//!
//! # Symlinks
//!
//! The paths of the entries change, but the *targets* of symlinks do not. A
//! relative symlink still works if the mapping moves the link and its target
//! together. It can be broken if the mapping moves or leaves out only one of them.
//! If the mapping makes a link lead out of the root, reading the view fails.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::{Content, WalkEntry, WalkEntryKind};

/// The path in the view (the destination) for each path of the source. A source
/// path that has none is not in the view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathMapping(BTreeMap<PathBuf, PathBuf>);

impl FromIterator<(PathBuf, PathBuf)> for PathMapping {
    fn from_iter<T: IntoIterator<Item = (PathBuf, PathBuf)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl PathMapping {
    /// The destination of a source path. `None` when the view leaves it out.
    pub fn get(&self, src: &Path) -> Option<&Path> {
        self.0.get(src).map(PathBuf::as_path)
    }

    /// The source's `entry` with its path in the view. `None` when the view leaves
    /// it out. [`Content::walk`] and [`Content::reader`] of a view both use this.
    ///
    /// A relative link that leads out of the root from its new path, but not from
    /// its old one, is refused, because it would read files of the host.
    fn rewrite(&self, mut entry: WalkEntry) -> anyhow::Result<Option<WalkEntry>> {
        let Some(dst) = self.get(&entry.path) else {
            return Ok(None);
        };
        if let WalkEntryKind::Symlink { target } = &entry.kind {
            let climbs = |link: &Path| {
                let from = link.parent().unwrap_or(Path::new(""));
                crate::paths::lexical(&from.join(target)).starts_with("..")
            };
            if climbs(dst) && !climbs(&entry.path) {
                anyhow::bail!(
                    "the symlink '{}' -> '{}' is moved to '{}', from where it leads out of the \
                     workspace: leave it out, or keep it as deep as it was",
                    entry.path.display(),
                    target.display(),
                    dst.display(),
                );
            }
        }
        entry.path = dst.to_path_buf();
        Ok(Some(entry))
    }

    /// Every `(source, destination)` pair, in sorted source order.
    pub fn pairs(&self) -> impl Iterator<Item = (&Path, &Path)> {
        self.0.iter().map(|(s, d)| (s.as_path(), d.as_path()))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// The files of another [`Content`] at other paths. See the module docs.
pub struct ViewContent {
    source: std::sync::Arc<dyn Content>,
    mapping: PathMapping,
}

impl ViewContent {
    /// The source paths in `mapping` are the entry paths of `source`.
    pub fn new(source: std::sync::Arc<dyn Content>, mapping: PathMapping) -> Self {
        Self { source, mapping }
    }
}

/// [`Content::seekable_reader`] and [`Content::file_path`] keep their default,
/// `None`. The source's file is an archive with the *old* paths, so a caller that
/// read it directly would get the wrong tree.
impl Content for ViewContent {
    /// Packs the view as a tar stream.
    ///
    /// **It never holds the archive in memory**, because an artifact can be many
    /// gigabytes. A thread packs into a pipe, and this returns the read end. So the
    /// memory is small whatever the size of the artifact, and the thread waits when
    /// the consumer is slow.
    ///
    /// `tar::Builder` writes the archive, so that long names, checksums and
    /// symlinks are correct. It needs the size of each entry before its bytes, which
    /// [`WalkEntryKind::File`] has.
    ///
    /// Each call starts one thread. That is acceptable because few callers need the
    /// stream: a view is never cached or uploaded, and staging uses
    /// [`Content::walk`].
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        // The thread outlives the borrow of `self`. The clone copies only paths, not
        // the bytes of files.
        let mapping = self.mapping.clone();
        let source = std::sync::Arc::clone(&self.source);
        let (rx, tx) = std::io::pipe().context("create view tar pipe")?;

        let join = std::thread::Builder::new()
            .name("heph-view-tar".to_string())
            .spawn(move || pack_view(source.as_ref(), &mapping, tx))
            .context("spawn view tar packer")?;

        Ok(Box::new(ViewTarReader {
            rx,
            join: Some(join),
        }))
    }

    /// The entries of the source at their paths in the view, without the ones that
    /// the mapping leaves out. This reads no file data.
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let inner = self.source.walk().context("walk view source")?;
        Ok(Box::new(inner.filter_map(move |entry| {
            entry.and_then(|e| self.mapping.rewrite(e)).transpose()
        })))
    }

    /// A hash of the source's hashout and the mapping. The module docs say why that
    /// is correct.
    ///
    /// It does not contain the options from which the mapping was made. A consumer
    /// sees only the paths, so its key changes only when a path changes.
    fn hashout(&self) -> anyhow::Result<String> {
        let source = self
            .source
            .hashout()
            .context("source hashout for view artifact")?;
        // An empty hashout means that the source has no hash. The view then has none
        // either, so that callers treat it like its source.
        if source.is_empty() {
            return Ok(String::new());
        }
        let mut h = xxhash_rust::xxh3::Xxh3::new();
        h.update(b"heph-view-v3\0");
        h.update(source.as_bytes());
        h.update(&[0]);
        h.update(&(self.mapping.len() as u64).to_le_bytes());
        for (src, dst) in self.mapping.pairs() {
            for path in [src, dst] {
                let path = path.as_os_str().as_encoded_bytes();
                h.update(&(path.len() as u64).to_le_bytes());
                h.update(path);
            }
        }
        Ok(format!("{:x}", h.digest()))
    }

    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.mapping.0.values().cloned().collect())
    }

    /// The origin of the source, with the mapping. `None` when the source has none.
    fn origin(&self) -> Option<super::Origin> {
        let source = self.source.origin()?;
        let paths = self
            .mapping
            .pairs()
            .map(|(s, d)| (s.to_path_buf(), d.to_path_buf()))
            .collect();
        Some(super::Origin::View {
            source: Box::new(source),
            paths,
        })
    }

    /// The size of the source, which includes the files that the mapping leaves out.
    fn byte_size(&self) -> Option<u64> {
        self.source.byte_size()
    }

    /// The work of the source. For example, a view of a plugin asset reads the
    /// bytes of the asset, which may not be downloaded yet.
    fn pending(&self) -> Option<futures::future::BoxFuture<'static, anyhow::Result<()>>> {
        self.source.pending()
    }
}

/// Packs the entries of `source`, at their paths in `mapping`, as a tar into `w`.
/// It runs on the thread that [`ViewContent::reader`] starts. The bytes of each
/// entry are streamed into the archive and never held whole in memory.
fn pack_view(
    source: &dyn Content,
    mapping: &PathMapping,
    w: std::io::PipeWriter,
) -> anyhow::Result<()> {
    let entries = source.walk().context("walk view source for packing")?;
    let entries = entries.filter_map(|entry| {
        let entry = entry.context("read view source entry while packing");
        entry.and_then(|entry| mapping.rewrite(entry)).transpose()
    });
    super::tar::pack_entries(entries, w)?;
    Ok(())
}

/// The read end of the pipe of [`ViewContent::reader`]. When the packer thread
/// fails, the read fails too. Otherwise the consumer would get an incomplete
/// archive without an error.
///
/// It joins the thread at the end of the stream. The stream ends when the thread
/// drops its end of the pipe, so the thread is about to finish and the join returns
/// its error, if any. If the consumer drops this early, the thread stops with
/// `EPIPE`.
struct ViewTarReader {
    rx: std::io::PipeReader,
    join: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl std::io::Read for ViewTarReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.rx.read(buf)?;
        if n == 0
            && let Some(join) = self.join.take()
        {
            match join.join() {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(std::io::Error::other(format!("{e:#}"))),
                Err(_) => {
                    return Err(std::io::Error::other("view tar packer thread panicked"));
                }
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    fn mapping(pairs: &[(&str, &str)]) -> PathMapping {
        pairs.iter().map(|(s, d)| (p(s), p(d))).collect()
    }

    struct FakeSource {
        entries: Vec<(String, Vec<u8>)>,
        hashout: String,
    }

    impl Content for FakeSource {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            anyhow::bail!("not used")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(self.entries.iter().map(|(path, data)| {
                Ok(WalkEntry {
                    path: PathBuf::from(path),
                    kind: WalkEntryKind::File {
                        size: data.len() as u64,
                        data: Box::new(std::io::Cursor::new(data.clone())),
                        x: false,
                    },
                })
            })))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hashout.clone())
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
            Ok(self.entries.iter().map(|(p, _)| PathBuf::from(p)).collect())
        }
    }

    fn source_hashed(hashout: &str, entries: &[(&str, &str)]) -> Arc<dyn Content> {
        Arc::new(FakeSource {
            entries: entries
                .iter()
                .map(|(p, d)| ((*p).to_string(), d.as_bytes().to_vec()))
                .collect(),
            hashout: hashout.to_string(),
        })
    }

    fn source(entries: &[(&str, &str)]) -> Arc<dyn Content> {
        source_hashed("sourcehash", entries)
    }

    #[test]
    fn view_walk_rewrites_paths_preserves_data_and_drops_the_unmapped() {
        let view = ViewContent::new(
            source(&[
                ("build/out/server", "elf"),
                ("build/out/x.txt", "hi"),
                ("build/out/left-out", "no"),
            ]),
            mapping(&[
                ("build/out/server", "lib/server"),
                ("build/out/x.txt", "lib/x.txt"),
            ]),
        );

        let mut got: Vec<(PathBuf, String)> = Vec::new();
        for entry in view.walk().expect("walk") {
            let mut entry = entry.expect("entry");
            let WalkEntryKind::File { ref mut data, .. } = entry.kind else {
                panic!("expected file");
            };
            let mut s = String::new();
            std::io::Read::read_to_string(data, &mut s).expect("read");
            got.push((entry.path, s));
        }
        got.sort();
        assert_eq!(
            got,
            vec![
                (p("lib/server"), "elf".to_string()),
                (p("lib/x.txt"), "hi".to_string()),
            ]
        );
        assert_eq!(
            view.entry_paths().unwrap(),
            vec![p("lib/server"), p("lib/x.txt")]
        );
    }

    /// The key of a consumer needs this: the hashout must change with the source's
    /// hashout and with every pair of paths.
    #[test]
    fn view_hashout_holds_the_source_and_every_pair() {
        let hash = |src: &str, pairs: &[(&str, &str)]| {
            ViewContent::new(source_hashed(src, &[]), mapping(pairs))
                .hashout()
                .expect("hashout")
        };
        let base = hash("s", &[("a", "x"), ("b", "y")]);
        assert_eq!(
            base,
            hash("s", &[("b", "y"), ("a", "x")]),
            "pairs are a set"
        );
        for (what, other) in [
            ("the source", hash("t", &[("a", "x"), ("b", "y")])),
            ("a destination", hash("s", &[("a", "x"), ("b", "z")])),
            (
                "two files trade places",
                hash("s", &[("a", "y"), ("b", "x")]),
            ),
            ("a file left out", hash("s", &[("a", "x")])),
            ("no file", hash("s", &[])),
            ("every path kept", hash("s", &[("a", "a"), ("b", "b")])),
        ] {
            assert_ne!(base, other, "{what}");
        }
        assert_ne!(
            hash("s", &[("ab", "c")]),
            hash("s", &[("a", "bc")]),
            "the paths are length-prefixed"
        );
    }

    /// A view of a source without a hash (an empty hashout) has no hash either.
    #[test]
    fn view_hashout_propagates_empty_source_hashout() {
        let view = ViewContent::new(source_hashed("", &[]), mapping(&[("a", "b")]));
        assert_eq!(view.hashout().unwrap(), "");
    }

    /// `reader()` gives the first bytes of a 256 MiB view, and may be dropped before
    /// the end. It must not hold the whole archive in memory, because an artifact can
    /// be many gigabytes.
    #[test]
    fn view_reader_streams_without_buffering_the_archive() {
        /// One file of `len` zero bytes, which are never held in memory.
        struct HugeSource {
            len: u64,
        }

        impl Content for HugeSource {
            fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
                anyhow::bail!("not used")
            }
            fn walk(
                &self,
            ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>
            {
                Ok(Box::new(std::iter::once(Ok(WalkEntry {
                    path: PathBuf::from("big/blob.bin"),
                    kind: WalkEntryKind::File {
                        data: Box::new(std::io::Read::take(std::io::repeat(0), self.len)),
                        x: false,
                        size: self.len,
                    },
                }))))
            }
            fn hashout(&self) -> anyhow::Result<String> {
                Ok("hugehash".to_string())
            }
            fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
                Ok(vec![PathBuf::from("big/blob.bin")])
            }
        }

        const HUGE: u64 = 256 * 1024 * 1024;
        let view = ViewContent::new(
            Arc::new(HugeSource { len: HUGE }),
            mapping(&[("big/blob.bin", "blob.bin")]),
        );

        let mut reader = view.reader().expect("reader");
        // More than the tar header, so the packer has started to write the data.
        let mut head = vec![0u8; 4096];
        reader.read_exact(&mut head).expect("read head");

        // The name in a tar header is in its first 100 bytes.
        let name_field = &head[..100];
        let name = String::from_utf8_lossy(name_field)
            .trim_end_matches('\0')
            .to_string();
        assert_eq!(name, "blob.bin", "header must carry the rewritten path");

        // A drop before the end must not hang: the packer stops with `EPIPE`.
        drop(reader);
    }

    #[test]
    fn view_reader_streams_a_complete_archive() {
        let view = ViewContent::new(
            source(&[
                ("build/out/server", "elf"),
                ("build/out/a/b.so", "lib"),
                ("build/out/left-out", "no"),
            ]),
            mapping(&[
                ("build/out/server", "lib/server"),
                ("build/out/a/b.so", "lib/a/b.so"),
            ]),
        );

        let mut buf = Vec::new();
        std::io::copy(&mut view.reader().expect("reader"), &mut buf).expect("copy");

        let mut archive = tar::Archive::new(std::io::Cursor::new(buf));
        let mut got: Vec<(String, String)> = archive
            .entries()
            .expect("entries")
            .map(|e| {
                let mut e = e.expect("entry");
                let path = e.path().expect("path").to_string_lossy().into_owned();
                let mut s = String::new();
                std::io::Read::read_to_string(&mut e, &mut s).expect("read");
                (path, s)
            })
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                ("lib/a/b.so".to_string(), "lib".to_string()),
                ("lib/server".to_string(), "elf".to_string()),
            ]
        );
    }

    /// A link that leads out of the root only from its new path would read files of
    /// the host, so `walk` and `reader` both refuse it. A link that is absolute, or
    /// already led out of the root in the source, is passed on unchanged.
    #[test]
    fn a_link_the_view_moves_out_of_the_root_is_refused() {
        struct Link(&'static str);

        impl Content for Link {
            fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
                anyhow::bail!("not used")
            }
            fn walk(
                &self,
            ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>
            {
                Ok(Box::new(std::iter::once(Ok(WalkEntry {
                    path: PathBuf::from("app/out/cur"),
                    kind: WalkEntryKind::Symlink {
                        target: PathBuf::from(self.0),
                    },
                }))))
            }
            fn hashout(&self) -> anyhow::Result<String> {
                Ok("h".to_string())
            }
            fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
                Ok(vec![PathBuf::from("app/out/cur")])
            }
        }

        for (target, dst, refused) in [
            ("../../shared", "cur", true),
            ("../x/../../shared", "bin/cur", true),
            ("../../shared", "a/b/cur", false),
            ("../out/x", "lib/cur", false),
            ("x", "cur", false),
            ("../../../shared", "cur", false),
            ("/etc/passwd", "cur", false),
        ] {
            let view = ViewContent::new(Arc::new(Link(target)), mapping(&[("app/out/cur", dst)]));
            let walked = view
                .walk()
                .expect("walk")
                .collect::<anyhow::Result<Vec<_>>>()
                .map(drop)
                .map_err(|e| format!("{e:#}"));
            let packed = std::io::copy(&mut view.reader().expect("reader"), &mut std::io::sink())
                .map(drop)
                .map_err(|e| e.to_string());
            for (how, got) in [("walk", walked), ("reader", packed)] {
                let Err(e) = got else {
                    assert!(!refused, "{how}: {target} at {dst} must be refused");
                    continue;
                };
                assert!(refused, "{how}: {target} at {dst}: {e}");
                for part in ["app/out/cur", target, dst] {
                    assert!(e.contains(part), "{how}: {part} is not in: {e}");
                }
            }
        }
    }

    /// A failure of the packer thread must be a read error. Otherwise the consumer
    /// gets an incomplete archive without an error.
    #[test]
    fn view_reader_propagates_a_packer_failure() {
        struct FailingSource;

        impl Content for FailingSource {
            fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
                anyhow::bail!("not used")
            }
            fn walk(
                &self,
            ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>
            {
                Ok(Box::new(std::iter::once(Err(anyhow::anyhow!(
                    "source blew up mid-walk"
                )))))
            }
            fn hashout(&self) -> anyhow::Result<String> {
                Ok("h".to_string())
            }
            fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
                Ok(vec![PathBuf::from("x")])
            }
        }

        let view = ViewContent::new(Arc::new(FailingSource), mapping(&[("x", "lib/x")]));

        let mut buf = Vec::new();
        let err = std::io::copy(&mut view.reader().expect("reader"), &mut buf)
            .expect_err("packer failure must surface");
        assert!(
            format!("{err}").contains("source blew up mid-walk"),
            "got: {err}"
        );
    }
}
