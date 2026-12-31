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

/// A reader that fails once `stop` returns true. With it, the copy of a long entry
/// ([`unpack::unpack_with_stop`], [`tar::TarPacker::pack_with_stop`]) stops within
/// one chunk and does not run to the end of the entry.
///
/// Every `read` calls `stop` once. For a cancellation token that is one atomic
/// load per chunk, and nothing is allocated until it stops.
///
/// It is public for a driver that unpacks in-process (e.g. the `extract` of a
/// release-asset plugin). Without it, the decompressor would run to the end of the
/// stream after a cancellation.
pub struct StopRead<'a, R: ?Sized> {
    pub(crate) inner: &'a mut R,
    pub(crate) stop: &'a dyn Fn() -> bool,
}

impl<'a, R: ?Sized> StopRead<'a, R> {
    /// Reads from `inner`. Every `read` fails once `stop` returns true.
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
        /// The number of bytes in `data`. It must be exact, because code that
        /// packs a walk again writes exactly this many bytes.
        ///
        /// A tar header has the size of an entry *before* its bytes. Without
        /// this field, [`ViewContent`](view::ViewContent) would have to hold
        /// each entry whole in memory to measure it. Every producer already
        /// knows the size: from the tar header, from `stat` or from `len`.
        size: u64,
    },
    Symlink {
        target: PathBuf,
    },
}

/// Where the bytes of a [`Content`] are kept. A reader that has only this value can
/// read them again, also in another process. See [`Content::origin`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The entry with hashout `hashout` in revision `revision` of target `addr`,
    /// in heph's local cache. `revision` is a hashin, or the `{hashin}_{nanos}`
    /// key of an uncached revision.
    Cache {
        addr: String,
        revision: String,
        hashout: String,
    },
    /// A file that is read in place and never copied into a cache. `path` is its
    /// absolute path. The content has the single entry `out_path`, with the exec
    /// bit `x`, and the hashout recorded when the file was hashed.
    File {
        path: PathBuf,
        out_path: String,
        x: bool,
        hashout: String,
    },
    /// The files of `source` at other paths. Each `(source path, path)` pair is an
    /// entry of the source and its path in the view, in source order. An entry
    /// that is not listed is not in the view.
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

/// Implemented by every type that is both `Read` and `Seek`, so that a seekable
/// reader can be a `dyn` box. The sandbox layers on FUSE need it: they index a tar
/// once and then read by offset.
pub trait ReadSeek: io::Read + io::Seek {}
impl<T: io::Read + io::Seek> ReadSeek for T {}

impl std::fmt::Debug for dyn Content {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Artifact")
    }
}

pub trait Content: Send + Sync {
    fn reader(&self) -> anyhow::Result<Box<dyn io::Read>>;
    /// [`reader`](Self::reader) for a thread that must not wait, such as a worker of a plugin. It
    /// gives bytes that heph already has, and waits for nothing but the disk. `None` if there are
    /// none or on a failure. The caller then calls `reader` on a thread that may block.
    fn ready_reader(&self) -> Option<Box<dyn io::Read>> {
        None
    }
    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>>;
    fn hashout(&self) -> anyhow::Result<String>;
    /// Relative paths of the file and symlink entries, without the directory
    /// entries. For a caller that needs only the paths and not the bytes (e.g.
    /// the detection of output collisions).
    ///
    /// The default uses [`Content::walk`], which reads all file data when the
    /// content is only a stream. A content with a seekable tar (a cache artifact)
    /// overrides this, reads only the headers and seeks past the data.
    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        self.walk()?.map(|r| r.map(|e| e.path)).collect()
    }
    /// A seekable reader of the bytes, if the store has random access (sqlite
    /// blobs, files on disk). A store that cannot seek cheaply (pipes, streams)
    /// returns `Ok(None)`, and the caller then copies the bytes.
    fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
        Ok(None)
    }
    /// The size in bytes, without reading the bytes. In auto mode, the engine uses
    /// it to choose between FUSE and an unpacked copy. `None` means that there is
    /// no cheap answer, and callers count that as 0 against a threshold.
    fn byte_size(&self) -> Option<u64> {
        None
    }
    /// The path of this content, when it is a real file on the local disk (e.g. a
    /// cache artifact). `None` for other stores (memory, sqlite blobs). A
    /// consumer can then open the file itself. In particular, a plugin does not
    /// have to get the bytes from heph chunk by chunk.
    ///
    /// Two rules:
    ///
    /// 1. **Open the path before you drop the `Content`, and never store it.**
    ///    Only the `Content` protects the file from deletion, so the file may be
    ///    gone after the drop. [`reader`](Self::reader) and
    ///    [`seekable_reader`](Self::seekable_reader) do not have this problem,
    ///    because they return an open file. Also never write the path into the
    ///    output of a target: it depends on the host, the user and the revision.
    /// 2. **Return `None` for a path that does not exist.** A caller opens the
    ///    path of a `Some` and does not fall back to the byte stream. So a wrong
    ///    path is an error, where `None` would only be slower.
    ///
    /// How a `Content` protects its file differs per implementation. The cache
    /// artifacts of the engine document their own guarantee.
    fn file_path(&self) -> Option<std::path::PathBuf> {
        None
    }
    /// Where the bytes of this content are kept, for a reader that has only this
    /// value, such as the reader of a recorded approval notice
    /// ([`crate::approval_notice`]). `None` (the default) when there is no such
    /// place: the bytes are in memory, or a stream.
    ///
    /// The value does not keep the bytes there. An uncached revision may be only
    /// in this process's memory, and the engine moves it into the local cache
    /// before it gives out an origin. The gc can delete a cache entry. The
    /// reader then reports that the bytes are unavailable. It never gets other
    /// bytes, because a cache entry is found by its hashout and a file by its
    /// recorded hash.
    fn origin(&self) -> Option<Origin> {
        None
    }
    /// The work that must finish before the bytes can be read. An example is a
    /// plugin asset that is not in the plugin store yet: heph downloads it only
    /// when it stages a consumer. `None` (the default) means readable now.
    ///
    /// The engine awaits it before it stages a consumer, so a failure comes
    /// before the consumer's run. A cancellation of the request ends the wait.
    /// Dropping the future only ends the wait: the work may continue for another
    /// waiter.
    ///
    /// A content that wraps another one (a view) returns the work of its source.
    fn pending(&self) -> Option<futures::future::BoxFuture<'static, anyhow::Result<()>>> {
        None
    }
}
