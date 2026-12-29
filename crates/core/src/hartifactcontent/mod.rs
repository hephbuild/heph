pub mod file;
pub mod path_filter;
pub mod sniff;
pub mod tar;
pub mod tar_check;
pub mod tar_index;
pub mod unpack;
pub mod view;

pub use file::FileContent;
pub use path_filter::PathFilter;
pub use view::{PathMapping, ViewContent};

use std::io;
use std::path::PathBuf;

/// A reader that fails once `stop` reads true, so a long copy of a single
/// entry ([`unpack::unpack_with_stop`], [`tar::TarPacker::pack_with_stop`])
/// stops within one chunk instead of running to the end of the entry.
///
/// `stop` is polled on every `read` call, i.e. once per buffer-sized chunk:
/// for a cancellation token that is an atomic load per chunk, and nothing is
/// allocated unless it fires.
///
/// Public for a driver that unpacks in-process (a release-asset plugin's `extract`),
/// whose decompressor would otherwise run to the end of a stream past a
/// cancellation.
pub struct StopRead<'a, R: ?Sized> {
    pub(crate) inner: &'a mut R,
    pub(crate) stop: &'a dyn Fn() -> bool,
}

impl<'a, R: ?Sized> StopRead<'a, R> {
    /// `inner`, failing every `read` once `stop` reads true.
    pub fn new(inner: &'a mut R, stop: &'a dyn Fn() -> bool) -> Self {
        Self { inner, stop }
    }
}

impl<R: ?Sized> std::fmt::Debug for StopRead<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopRead").finish_non_exhaustive()
    }
}

impl<R: io::Read + ?Sized> io::Read for StopRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if (self.stop)() {
            return Err(io::Error::other("stopped mid-entry: the job was cancelled"));
        }
        self.inner.read(buf)
    }
}

pub struct WalkEntry {
    pub path: PathBuf,
    pub kind: WalkEntryKind,
}

pub enum WalkEntryKind {
    File {
        data: Box<dyn io::Read>,
        x: bool,
        /// Byte length of `data`.
        ///
        /// Carried because a tar header must state an entry's size *before* its
        /// bytes, so anything re-packing a walk (see
        /// [`ViewContent`](view::ViewContent)) would otherwise have to buffer
        /// each entry whole just to measure it. Every producer already knows
        /// this — a tar walker reads it from the header it just parsed, a file
        /// walker from `stat`, an in-memory one from `len` — so surfacing it
        /// makes streaming re-packs possible at no cost.
        ///
        /// Must equal the number of bytes `data` yields; a re-pack writes
        /// exactly this many.
        size: u64,
    },
    Symlink {
        target: PathBuf,
    },
}

/// Where a [`Content`]'s bytes are kept, named so that a reader holding only
/// this value can read them again — in another process included. See
/// [`Content::origin`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The entry whose hashout is `hashout` in revision `revision` (a hashin,
    /// or the `{hashin}_{nanos}` key of an uncached revision) of target
    /// `addr`, in heph's local cache.
    Cache {
        addr: String,
        revision: String,
        hashout: String,
    },
    /// A file read in place, never copied into a cache: `path` is the file,
    /// absolute; the content presents it as the single entry `out_path`, with
    /// exec bit `x` and the hashout recorded when it was hashed.
    File {
        path: PathBuf,
        out_path: String,
        x: bool,
        hashout: String,
    },
    /// A path-rewriting view of `source`: each `(source path, path)` pair is an
    /// entry of the source the view keeps and the path it presents it at, in
    /// source order. Entries of the source not listed are dropped.
    View {
        source: Box<Origin>,
        paths: Vec<(PathBuf, PathBuf)>,
    },
}

#[derive(Clone, Copy)]
pub enum Type {
    Tar,
    Cpio,
}

/// Auto-trait for any type that is both `Read` and `Seek`, used to box
/// seekable readers behind `dyn`. Required by FUSE-backed sandbox layers
/// that index a tar once and pread by offset thereafter.
pub trait ReadSeek: io::Read + io::Seek {}
impl<T: io::Read + io::Seek> ReadSeek for T {}

impl std::fmt::Debug for dyn Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Artifact")
    }
}

pub trait Content: Send + Sync {
    fn reader(&self) -> anyhow::Result<Box<dyn io::Read>>;
    /// [`reader`](Self::reader) for a thread that must not wait, as a plugin's worker: of bytes that
    /// are read already, with no wait for anything but the disk. `None`, also for a failure:
    /// `reader` has it, or says why not, on a thread that may block.
    fn ready_reader(&self) -> Option<Box<dyn io::Read>> {
        None
    }
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>;
    fn hashout(&self) -> anyhow::Result<String>;
    /// Relative paths of the file and symlink entries in this content —
    /// directory entries excluded. Intended for callers that only need the set
    /// of materialized paths (e.g. output-collision detection), not the bytes.
    ///
    /// The default enumerates via [`Content::walk`], which for stream-only
    /// backings reads (and discards) file data to advance. Seekable, indexable
    /// backings (tar-backed cache artifacts) override this with a header-only
    /// scan that seeks past data — keeping the format detail behind the trait.
    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        self.walk()?.map(|r| r.map(|e| e.path)).collect()
    }
    /// Returns a seekable handle to the underlying bytes when the backing
    /// store supports random access (sqlite blobs, on-disk files). Backends
    /// without efficient seek (pipes, streams) return `Ok(None)` and the
    /// caller falls back to the copy path.
    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(None)
    }
    /// Cheap byte-size hint used by the engine's auto-mode router to weigh
    /// FUSE vs unpack-copy without reading the underlying bytes. `None`
    /// means the backend cannot answer cheaply; callers treat that as 0
    /// for threshold checks.
    fn byte_size(&self) -> Option<u64> {
        None
    }
    /// The on-disk path backing this content, when it is a real file on the
    /// local filesystem (e.g. an on-disk cache artifact). `None` for synthetic
    /// or non-file backends (in-memory, sqlite blobs). Lets an in-process
    /// consumer open the file directly instead of streaming its bytes — notably
    /// the stable-ABI seam, where a guest can read the file rather than pulling
    /// it chunk-by-chunk across the vtable.
    ///
    /// Two rules, both load-bearing:
    ///
    /// 1. **Open it before dropping the `Content` it came from; never store
    ///    it.** Unlike [`reader`](Self::reader) and
    ///    [`seekable_reader`](Self::seekable_reader), which hand back an open
    ///    handle that pins its inode, a `PathBuf` is detached — whatever keeps
    ///    the bytes from being reclaimed is tied to the `Content`, not to the
    ///    path, so the file may be gone once the handle drops. The path is also
    ///    host- and revision-specific (an absolute path under a particular
    ///    user's cache), so it must never be embedded in a target's output: that
    ///    would make a content-addressed artifact machine-specific.
    /// 2. **Answer `None` rather than a path that does not exist.** Callers treat
    ///    `Some` as "open this", with no fallback to the byte stream, so a stale
    ///    path turns a working read into a hard error rather than a slow one.
    ///
    /// What backs rule 1 is per-implementation; the engine's cache artifacts
    /// document their own guarantee, and it is not the same for every `Content`.
    fn file_path(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Where this content's bytes are kept, for a reader that will hold
    /// nothing but the answer — the approval notice a session records
    /// ([`crate::approval_notice`]). `None` (the default): nowhere such a
    /// reader can name — in memory, or a stream.
    ///
    /// Naming the place does not keep the bytes there: an uncached revision
    /// may still be only in this process's memory (the engine moves it into
    /// the local cache before handing an origin out), and a cache entry can
    /// be gc'd. A reader degrades to "unavailable", never to other bytes: a
    /// cache entry is matched by hashout, a file by its recorded hash.
    fn origin(&self) -> Option<Origin> {
        None
    }
    /// Work this content's bytes wait on before they can be read: a plugin
    /// asset not yet fetched into the plugin store, which nothing downloads
    /// until a consumer is staged. The engine awaits it under the request's
    /// cancellation before it stages a consumer, so a failure comes before
    /// the consumer's run. Dropping the future stops waiting; the work may go
    /// on for another waiter.
    ///
    /// `None` (the default): readable now. A content that presents another
    /// (a view) forwards its source's.
    fn pending(&self) -> Option<futures::future::BoxFuture<'static, anyhow::Result<()>>> {
        None
    }
}
