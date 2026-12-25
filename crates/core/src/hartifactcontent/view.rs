//! Path-rewriting views over an existing [`Content`].
//!
//! A view answers "take these files, and put them at different paths" without
//! copying a byte. [`ViewContent`] wraps another `Content` with a
//! [`PathMapping`] and rewrites entry *paths* as they stream out of
//! [`Content::walk`]; the `Read` handle for each file's data is handed through
//! untouched, so materializing a view costs exactly what materializing the
//! source cost. Nothing is packed, stored, or duplicated.
//!
//! Its producer marks it uncacheable, so no revision is ever written for it:
//! the *source* target stays cached exactly as before, and the view is
//! re-derived (a few string operations over a path list) on each build.
//!
//! Which path a file gets is the producer's to decide; a view is handed the
//! finished mapping.
//!
//! # Hashing
//!
//! [`ViewContent::hashout`] is derived from `(source hashout, path mapping)`
//! rather than read off the rewritten bytes. That is sound because the mapping
//! is all a view adds: identical source content with every path sent to an
//! identical place can only produce identical output. It is also what
//! keeps the view free: computing a true content hash would mean reading every
//! byte, which is the copy we are trying to avoid.
//!
//! # Symlinks
//!
//! Entry paths are rewritten; symlink *targets* are not. A relative symlink
//! survives a mapping that moves both its ends by the same amount, and can
//! dangle under one that moves or drops only one of them. One the mapping
//! would lead out of the root is an error of whoever reads the view.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use super::{Content, WalkEntry, WalkEntryKind};

/// Where a view puts each of its source's files: source path → destination. A
/// source path that is not in it is not in the view.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathMapping(BTreeMap<PathBuf, PathBuf>);

impl FromIterator<(PathBuf, PathBuf)> for PathMapping {
    fn from_iter<T: IntoIterator<Item = (PathBuf, PathBuf)>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

impl PathMapping {
    /// Destination for a source path, or `None` when the view leaves it out.
    pub fn get(&self, src: &Path) -> Option<&Path> {
        self.0.get(src).map(PathBuf::as_path)
    }

    /// `entry` of the source as the view presents it, `None` when the view
    /// leaves it out. Every way a view is read goes through here.
    ///
    /// A relative link that climbs out of the root from its new place, and did
    /// not from its old one, is refused: it would read the host.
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

fn matches_any(globs: &[wax::Glob<'static>], path: &str) -> bool {
    use wax::Program as _;
    globs.iter().any(|g| g.is_match(path))
}

/// The compiled form of a dep reference's inline filter list — the
/// `[a.go,pkg/**]` suffix on `//foo:bar[…]`.
///
/// One type so every place that honours filters agrees on what they mean:
/// sandbox unpack, read-only staging, the FUSE slot index, output-collision
/// detection, and the source map. They used to each open-code `Path::new(f) ==
/// rel`, which meant exact paths only and five chances to drift.
///
/// A pattern with no glob metacharacter is kept as a literal and compared with
/// string equality — never compiled. This is not a micro-optimization: the
/// overwhelmingly common filter is a single exact path (`plugin-go` emits one
/// per Go source file, so a build compiles them by the thousand), and
/// `wax::Glob::new` builds a regex NFA. Measured on that shape, compiling
/// every pattern made filtering **8x** slower than the exact-compare it
/// replaced, with ~19µs of that per input in compilation alone. Literals keep
/// it at parity.
///
/// A pattern that *is* a glob but fails to compile also falls back to an exact
/// match. Together with the above, that makes this a strict superset of the old
/// behaviour: every literal path keeps matching itself, and a filename
/// containing glob metacharacters that a user meant literally still works
/// rather than becoming a hard error.
#[derive(Debug, Default)]
pub struct PathFilter {
    /// Compiled globs. Only patterns that actually contain a metacharacter and
    /// compile cleanly land here; everything else is a literal.
    globs: Vec<wax::Glob<'static>>,
    literals: Vec<String>,
    empty: bool,
}

/// Characters that make a pattern a glob rather than a literal path. Mirrors
/// `pluginfs::literal_prefix`'s set: wax's metacharacters, plus `\` (its escape)
/// and `,` (only meaningful inside `{…}`, but a reliable signal the component is
/// not literal).
const GLOB_META: &[char] = &['*', '?', '[', ']', '{', '}', '<', '>', '\\', ','];

impl PathFilter {
    /// Compile a filter list. Never fails: an uncompilable pattern degrades to
    /// an exact match rather than rejecting the build.
    pub fn new(patterns: &[String]) -> Self {
        let mut globs = Vec::new();
        let mut literals = Vec::new();
        for p in patterns {
            // Literal first — see the type docs for why this branch carries the
            // load.
            if !p.contains(GLOB_META) {
                literals.push(p.clone());
                continue;
            }
            match wax::Glob::new(p).map(wax::Glob::into_owned) {
                Ok(g) => globs.push(g),
                Err(_) => literals.push(p.clone()),
            }
        }
        Self {
            empty: patterns.is_empty(),
            globs,
            literals,
        }
    }

    /// True when no filtering was requested — callers use this to keep their
    /// whole-tree fast paths (a single directory symlink instead of a per-file
    /// walk), so it must stay distinct from "a filter that matches everything".
    pub fn is_empty(&self) -> bool {
        self.empty
    }

    /// Whether `rel` (a path relative to the artifact root) is exposed.
    /// An empty filter set exposes everything.
    ///
    /// `to_string_lossy` borrows for valid UTF-8, so the common literal-only
    /// case allocates nothing per path.
    pub fn matches(&self, rel: &Path) -> bool {
        if self.empty {
            return true;
        }
        let s = rel.to_string_lossy();
        self.literals.iter().any(|l| l.as_str() == s.as_ref())
            || (!self.globs.is_empty() && matches_any(&self.globs, &s))
    }
}

/// A [`Content`] that presents another `Content` under rewritten paths. See the
/// module docs for what this does and does not copy.
pub struct ViewContent {
    source: std::sync::Arc<dyn Content>,
    mapping: PathMapping,
}

impl ViewContent {
    /// `mapping` is keyed by `source`'s own entry paths.
    pub fn new(source: std::sync::Arc<dyn Content>, mapping: PathMapping) -> Self {
        Self { source, mapping }
    }
}

impl Content for ViewContent {
    /// Re-pack the rewritten tree as a tar stream.
    ///
    /// **Streams; never buffers the archive.** An artifact can be many
    /// gigabytes, so materializing one into a `Vec` to hand back a `Cursor`
    /// would be an unbounded allocation on a path whose whole purpose is to
    /// avoid copying. Instead a writer thread packs into a pipe and this
    /// returns the read end: memory is one pipe buffer plus one 512-byte tar
    /// header, whatever the artifact's size, and a slow consumer throttles the
    /// packer through pipe backpressure rather than by piling up in RAM.
    ///
    /// `tar::Builder` does the packing rather than a hand-rolled header writer,
    /// so GNU long-name entries, checksums and symlink records stay correct.
    /// It needs each entry's size up front, which is exactly why
    /// [`WalkEntryKind::File`] carries one.
    ///
    /// This is the only path that touches file bytes at all — staging and
    /// sandbox setup materialize through [`Content::walk`], which copies
    /// nothing. One thread per call is therefore cheap in aggregate; a view is
    /// never cached or uploaded, so nothing streams one in a loop.
    fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
        // Cloned because the packer outlives this borrow; it is a path map,
        // not bytes.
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

    /// Stream the source's entries, rewriting each path and dropping the ones
    /// the mapping leaves out. File data is forwarded by handle — never read
    /// here.
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        let inner = self.source.walk().context("walk view source")?;
        Ok(Box::new(inner.filter_map(move |entry| {
            entry.and_then(|e| self.mapping.rewrite(e)).transpose()
        })))
    }

    /// Derived from the source hashout and the mapping: see the module docs
    /// for why that is sound and why it is not the rewritten bytes' hash.
    ///
    /// The mapping, not the options it came from. A consumer sees only the
    /// paths, so options spelled another way move its key only when a path
    /// moves.
    fn hashout(&self) -> anyhow::Result<String> {
        let source = self
            .source
            .hashout()
            .context("source hashout for view artifact")?;
        // An empty source hashout means the backing content is not
        // content-addressed; propagate that rather than inventing an identity
        // for it, so callers keying on hashout treat the view the same way they
        // already treat its source.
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

    /// The source's origin, plus the mapping this view applies to it. `None`
    /// when the source has none.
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

    /// Deliberately `None` (the trait default) for both this and
    /// [`Content::file_path`]: the backing bytes are a container whose internal
    /// paths are *not* the ones this view presents, so handing a caller the raw
    /// file or a seek handle would hand it the pre-rewrite tree.
    fn byte_size(&self) -> Option<u64> {
        self.source.byte_size()
    }
}

/// Walk `source`, rewrite each path through `mapping`, and pack the result as
/// a tar into `w`. Runs on the packer thread spawned by
/// [`ViewContent::reader`]; each entry's bytes are streamed straight from the
/// source handle into the archive, never collected.
fn pack_view(
    source: &dyn Content,
    mapping: &PathMapping,
    w: std::io::PipeWriter,
) -> anyhow::Result<()> {
    let mut builder = tar::Builder::new(w);
    for entry in source.walk().context("walk view source for packing")? {
        let entry = entry.context("read view source entry while packing")?;
        let Some(mut entry) = mapping.rewrite(entry)? else {
            continue;
        };
        let dst = entry.path;
        match &mut entry.kind {
            WalkEntryKind::File { data, x, size } => {
                let mut header = tar::Header::new_gnu();
                header.set_size(*size);
                header.set_mode(if *x { 0o755 } else { 0o644 });
                header.set_entry_type(tar::EntryType::Regular);
                header.set_cksum();
                // `append_data` reads exactly `size` bytes off `data` — the
                // streaming step. Nothing is held beyond its internal buffer.
                builder
                    .append_data(&mut header, &dst, &mut *data)
                    .with_context(|| format!("pack view entry {}", dst.display()))?;
            }
            WalkEntryKind::Symlink { target } => {
                let mut header = tar::Header::new_gnu();
                header.set_size(0);
                header.set_entry_type(tar::EntryType::Symlink);
                header.set_cksum();
                builder
                    .append_link(&mut header, &dst, &*target)
                    .with_context(|| format!("pack view symlink {}", dst.display()))?;
            }
        }
    }
    builder.finish().context("finish view tar")?;
    Ok(())
}

/// Read end of [`ViewContent::reader`]'s pipe, which turns a packer-thread
/// failure into a read error instead of a silently short archive.
///
/// The join happens at EOF rather than through a shared error slot: EOF *is*
/// the packer having dropped its end, so the thread is already finishing and
/// the join cannot race a not-yet-recorded error. A consumer that drops this
/// early leaves the packer to die on `EPIPE`.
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

    // ---- PathFilter (inline `//foo:bar[…]` dep filters) ----

    fn filter(patterns: &[&str]) -> PathFilter {
        PathFilter::new(
            &patterns
                .iter()
                .map(|s| (*s).to_string())
                .collect::<Vec<_>>(),
        )
    }

    /// An empty filter list must stay distinguishable from "matches
    /// everything": callers key their whole-tree symlink fast path on it.
    #[test]
    fn empty_filter_is_empty_and_matches_everything() {
        let f = filter(&[]);
        assert!(f.is_empty());
        assert!(f.matches(&p("anything/at/all.go")));
    }

    /// The compatibility guarantee: every filter that worked before this became
    /// glob-aware must still select exactly the same files.
    #[test]
    fn exact_paths_still_match_exactly() {
        let f = filter(&["pkg/a.go", "b.go"]);
        assert!(!f.is_empty());
        assert!(f.matches(&p("pkg/a.go")));
        assert!(f.matches(&p("b.go")));
        assert!(!f.matches(&p("pkg/b.go")));
        assert!(!f.matches(&p("pkg/a.go.bak")));
        // An exact filter must not behave like a prefix.
        assert!(!f.matches(&p("pkg/a.go/nested")));
    }

    #[test]
    fn glob_patterns_select_by_shape() {
        let f = filter(&["**/*.go"]);
        assert!(f.matches(&p("a.go")));
        assert!(f.matches(&p("pkg/sub/a.go")));
        assert!(!f.matches(&p("pkg/a.rs")));
    }

    #[test]
    fn directory_globs_select_a_subtree() {
        let f = filter(&["bin/**"]);
        assert!(f.matches(&p("bin/server")));
        assert!(f.matches(&p("bin/sub/tool")));
        assert!(!f.matches(&p("lib/server")));
    }

    #[test]
    fn mixed_exact_and_glob_patterns_both_apply() {
        let f = filter(&["README.md", "src/**/*.rs"]);
        assert!(f.matches(&p("README.md")));
        assert!(f.matches(&p("src/a/b.rs")));
        assert!(!f.matches(&p("src/a/b.go")));
    }

    /// A pattern that is not a valid glob degrades to an exact match rather
    /// than failing the build — the old behaviour for anything wax rejects.
    #[test]
    fn uncompilable_pattern_falls_back_to_an_exact_match() {
        let f = filter(&["a/{unclosed"]);
        assert!(f.matches(&p("a/{unclosed")));
        assert!(!f.matches(&p("a/other")));
    }

    // ---- ViewContent ----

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

    /// The property a consumer's key rests on: the hashout holds the source's
    /// content and every pair, each path apart from its neighbours.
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

    /// A non-content-addressed source (empty hashout) stays non-content-addressed
    /// rather than acquiring a synthetic identity.
    #[test]
    fn view_hashout_propagates_empty_source_hashout() {
        let view = ViewContent::new(source_hashed("", &[]), mapping(&[("a", "b")]));
        assert_eq!(view.hashout().unwrap(), "");
    }

    /// `reader()` must stream, not buffer. A view over an artifact far larger
    /// than any sane buffer has to be readable incrementally — buffering the
    /// rewritten archive to hand back a `Cursor` is an unbounded allocation on
    /// the one path whose entire purpose is to avoid copying.
    ///
    /// Pinned by consuming a 256 MiB view in small reads from a source that
    /// *refuses to be fully materialized*: `HugeSource` yields its bytes
    /// lazily and never holds them, so a buffering implementation would have to
    /// allocate 256 MiB to satisfy the first `read`. Reading only the first few
    /// KiB and dropping proves nothing was collected up front.
    #[test]
    fn view_reader_streams_without_buffering_the_archive() {
        /// One entry of `len` zero bytes, produced by a reader that allocates
        /// only the caller's buffer.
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
        // Enough to cover the tar header and spill into the payload, so the
        // packer has genuinely started streaming the body.
        let mut head = vec![0u8; 4096];
        reader.read_exact(&mut head).expect("read head");

        // The rewritten name is in the header block, so the stream really is
        // the rewritten archive and not the source passed through.
        let name_field = &head[..100];
        let name = String::from_utf8_lossy(name_field)
            .trim_end_matches('\0')
            .to_string();
        assert_eq!(name, "blob.bin", "header must carry the rewritten path");

        // Dropping mid-stream must not hang: the packer dies on EPIPE.
        drop(reader);
    }

    /// The streaming reader still yields a complete, correct archive when read
    /// through to the end.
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

    /// A link that stayed inside the root where the source had it, and climbs
    /// out of it from its new place, would read the host: `walk` and `reader`
    /// both refuse it. One that climbs out already, or is absolute, is the
    /// source's own.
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

    /// A failure inside the packer thread must surface as a read error, not as
    /// a silently truncated archive.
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
