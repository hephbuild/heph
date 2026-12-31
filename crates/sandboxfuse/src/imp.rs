//! FUSE implementation of the sandbox overlay, for Linux and macOS.
//!
//! Reads of a layer come directly from seekable tar bytes, through a pre-built
//! `TarIndex`. Writes pass through to an upper directory on disk. Unlinks
//! insert into an in-memory whiteout set. Renames and copy-up read the source
//! bytes from a layer before they write them to the upper layer.
//!
//! fuser calls the `Filesystem` methods on `&self`, so mutable state lives in
//! a `parking_lot::Mutex<State>` with short critical sections. The mutex is
//! never held while file bytes are read or written.

use crate::chunk_cache::{self, ChunkCache};
use anyhow::Context;
use crossbeam_channel::{Sender, unbounded};
use fuser::{
    AccessFlags, BackgroundSession, BsdFileFlags, Config, Errno, FileAttr, FileHandle, FileType,
    Filesystem, FopenFlags, Generation, INodeNo, LockOwner, Notifier, OpenFlags, RenameFlags,
    ReplyAttr, ReplyCreate, ReplyData, ReplyDirectory, ReplyEmpty, ReplyEntry, ReplyOpen,
    ReplyWrite, ReplyXattr, Request, SessionACL, TimeOrNow, WriteFlags,
};
use hcore::hartifactcontent::ReadSeek;
use hcore::hartifactcontent::tar_index::{IndexEntryKind, TarIndex};
use parking_lot::Mutex;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// Deferred `inval_entry` notification. The kernel takes the lock of the
/// parent inode both for an op in flight and to handle a notification. So an
/// op handler that calls `inval_entry` before it sends its reply deadlocks.
/// Handlers send these messages to a dedicated background thread instead.
struct InvalEntry {
    parent: INodeNo,
    name: OsString,
}

const TTL: Duration = Duration::from_secs(1);
const BLOCK_SIZE: u32 = 4096;
/// Physical mode for files in the upper layer. The FUSE process can always
/// write to them, so a later FUSE write can reopen the file with `O_WRONLY`
/// whatever logical mode the client requested. The logical mode (e.g. 0o444
/// from a `cp -R` of a Go module cache) is kept in `State.mode_overrides` and
/// reported by `getattr`.
const UPPER_FILE_MODE: u32 = 0o600;
/// Physical mode for directories in the upper layer. The FUSE process can
/// always enter and write to them, for the same reason as `UPPER_FILE_MODE`.
const UPPER_DIR_MODE: u32 = 0o700;

/// Opens a layer's seekable byte source. It is called for each FUSE read (for
/// each chunk load, for a layer built [`Layer::with_read_chunk`]), so that a
/// mount does not hold a sqlite connection or another backing resource for
/// its whole life. Otherwise a large set of deps would exhaust the connection
/// pool.
pub type LayerOpener = Box<dyn Fn() -> anyhow::Result<Box<dyn ReadSeek + Send>> + Send + Sync>;

/// One read-only layer. The `TarIndex` is built once, and `open` fetches the
/// bytes on demand. No backing handle is held across FUSE ops, so the
/// connection pool limits the concurrent reads, not the number of layers.
///
/// By default a FUSE read opens the source and reads exactly the requested
/// range. A layer built [`Layer::with_read_chunk`] reads aligned chunks
/// instead and keeps the decoded bytes in the process-wide
/// [`ChunkCache`](crate::chunk_cache::ChunkCache), so the kernel's 128 KiB
/// reads of a compressed blob decode each frame once rather than once per
/// read.
pub struct Layer {
    pub index: TarIndex,
    open: LayerOpener,
    /// Pre-computed directory children: dir path → its children by name.
    /// Includes implicit ancestor dirs that have no explicit tar entry.
    dirs: HashMap<PathBuf, LayerDirChildren>,
    /// The layer's key in the chunk cache; unique for the process.
    id: u64,
    chunking: Option<Chunking>,
}

/// How a chunked layer reads: `size`-byte chunks aligned on the source's
/// offset 0, kept in `cache`.
struct Chunking {
    size: u64,
    cache: std::sync::Arc<ChunkCache>,
}

impl Layer {
    pub fn new(index: TarIndex, open: LayerOpener) -> Self {
        let dirs = build_layer_dirs(&index);
        Self {
            index,
            open,
            dirs,
            id: chunk_cache::next_layer_id(),
            chunking: None,
        }
    }

    /// Serve FUSE reads in `chunk`-byte reads aligned on the source's start,
    /// through the process-wide chunk cache. This is for a source where every
    /// read costs a whole block, whatever its length (a compressed blob, at
    /// [`crate::COMPRESSED_READ_CHUNK`]). A `chunk` of 0 leaves reads exact.
    pub fn with_read_chunk(self, chunk: usize) -> Self {
        self.with_read_chunk_in(chunk, ChunkCache::global())
    }

    fn with_read_chunk_in(mut self, chunk: usize, cache: std::sync::Arc<ChunkCache>) -> Self {
        self.chunking = (chunk > 0).then_some(Chunking {
            size: chunk as u64,
            cache,
        });
        self
    }
}

impl Drop for Layer {
    fn drop(&mut self) {
        if let Some(c) = &self.chunking {
            c.cache.forget_layer(self.id);
        }
    }
}

/// One directory's children in a layer, `(name, kind)` sorted by name, each
/// name once: a lookup is a binary search. Where two entries give the same name
/// (an implicit parent and an explicit entry), the first one seen wins.
///
/// A slice, not the map it is built in: a layer keeps one per directory for as
/// long as it is mounted, and a map's nodes cost several times a narrow
/// directory's few entries.
type LayerDirChildren = Box<[(OsString, IndexEntryKind)]>;

fn build_layer_dirs(index: &TarIndex) -> HashMap<PathBuf, LayerDirChildren> {
    /// One directory's children while the index is walked: deduplicated by
    /// name in `O(log n)`, and already in the order the slice keeps.
    type Building = BTreeMap<OsString, IndexEntryKind>;

    /// Record `name` under `children` unless an earlier entry already did.
    fn add_child(children: &mut Building, name: &OsStr, kind: impl FnOnce() -> IndexEntryKind) {
        if !children.contains_key(name) {
            children.insert(name.to_os_string(), kind());
        }
    }

    let mut dirs: HashMap<PathBuf, Building> = HashMap::new();
    dirs.entry(PathBuf::new()).or_default();
    for (path, entry) in &index.entries {
        let parts: Vec<&OsStr> = path.components().map(|c| c.as_os_str()).collect();
        let Some((&last, parents)) = parts.split_last() else {
            continue;
        };
        let mut ancestor = PathBuf::new();
        for &comp in parents {
            add_child(dirs.entry(ancestor.clone()).or_default(), comp, || {
                IndexEntryKind::Dir
            });
            ancestor.push(comp);
            dirs.entry(ancestor.clone()).or_default();
        }
        if last.is_empty() {
            continue;
        }
        add_child(dirs.entry(ancestor).or_default(), last, || {
            entry.kind.clone()
        });
    }
    dirs.into_iter()
        .map(|(dir, children)| (dir, children.into_iter().collect()))
        .collect()
}

/// The layers registered at one prefix of a [`LayeredFs`]. The prefix is
/// relative to the FUSE mount (e.g. `<pkg>/__target_<hash>/ws`). A path under
/// it comes from the upper dir if it exists there, and else from the first of
/// these layers that has it.
pub struct Slot {
    pub layers: Vec<std::sync::Arc<Layer>>,
}

/// The state that FUSE ops change, guarded by a single mutex.
struct State {
    /// Inode → FUSE-relative path. Root inode (1) maps to the empty path.
    inode_to_path: HashMap<u64, PathBuf>,
    /// Reverse lookup: path → inode. Stable across `lookup` calls.
    path_to_inode: HashMap<PathBuf, u64>,
    next_ino: u64,
    /// Paths hidden from layer view after `unlink`/`rmdir`.
    deleted: std::collections::HashSet<PathBuf>,
    /// Logical mode bits that `getattr` reports, separate from the physical
    /// mode of the upper file. Upper files are stored 0o600 (dirs 0o700) so
    /// the FUSE process can always reopen them for writes. When a client
    /// creates `LICENSE` with mode 0o444 through `cp -R`, the physical file is
    /// still writable but `stat` reports 0o444. Entries are inserted on
    /// create/mkdir/copy_up/setattr, removed on unlink/rmdir, and moved on
    /// rename.
    mode_overrides: HashMap<PathBuf, u16>,
}

/// FUSE filesystem presenting the union of registered overlay slots
/// (read-only tar-backed layers) and the writable `upper_root` directory.
/// Inodes are assigned when a path is first seen. Slots may be registered and
/// unregistered while the mount is live. A path belongs to the slot with the
/// longest matching prefix.
pub struct LayeredFs {
    upper_root: PathBuf,
    slots: parking_lot::RwLock<std::collections::BTreeMap<PathBuf, Slot>>,
    state: Mutex<State>,
    uid: u32,
    gid: u32,
    /// Sender to the background notifier thread, set by `Mount::mount`.
    /// Dropping it ends the thread when the mount is torn down. macFUSE 5.x
    /// keeps a cached negative lookup after a write creates the entry, so the
    /// entry must be invalidated. An op handler cannot do that itself: it
    /// would deadlock on the kernel's lock of the parent inode.
    notifier_tx: parking_lot::Mutex<Option<Sender<InvalEntry>>>,
}

/// Handle returned by `LayeredFs::register_slot`. Dropping it removes the
/// slot from the registry. Bytes written to the upper dir while the slot was
/// registered stay until the sandbox cleaner removes them.
pub struct SlotGuard {
    fs: std::sync::Arc<LayeredFs>,
    prefix: PathBuf,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.fs.unregister_slot(&self.prefix);
    }
}

impl LayeredFs {
    /// An FS with no slots. It only passes through to `upper_root` until a
    /// caller adds layers with `register_slot`.
    pub fn new_empty(upper_root: PathBuf) -> Self {
        // SAFETY: getuid takes no args and never fails on POSIX.
        let uid = unsafe { libc::getuid() };
        // SAFETY: getgid takes no args and never fails on POSIX.
        let gid = unsafe { libc::getgid() };
        let mut inode_to_path = HashMap::new();
        let mut path_to_inode = HashMap::new();
        inode_to_path.insert(u64::from(INodeNo::ROOT), PathBuf::new());
        path_to_inode.insert(PathBuf::new(), u64::from(INodeNo::ROOT));
        Self {
            upper_root,
            slots: parking_lot::RwLock::new(std::collections::BTreeMap::new()),
            state: Mutex::new(State {
                inode_to_path,
                path_to_inode,
                next_ino: u64::from(INodeNo::ROOT) + 1,
                deleted: std::collections::HashSet::new(),
                mode_overrides: HashMap::new(),
            }),
            uid,
            gid,
            notifier_tx: parking_lot::Mutex::new(None),
        }
    }

    /// An FS with a single slot at the empty prefix, so `layers` cover the
    /// whole mount.
    pub fn new(layers: Vec<std::sync::Arc<Layer>>, upper_root: PathBuf) -> Self {
        let fs = Self::new_empty(upper_root);
        fs.slots.write().insert(PathBuf::new(), Slot { layers });
        fs
    }

    /// Register a new slot at `prefix`. The returned guard removes the slot
    /// when it is dropped. It holds an `Arc<LayeredFs>`, so it can do that
    /// even after the mount thread takes ownership of the FS.
    pub fn register_slot(
        self: &std::sync::Arc<Self>,
        prefix: PathBuf,
        layers: Vec<std::sync::Arc<Layer>>,
    ) -> SlotGuard {
        self.slots.write().insert(prefix.clone(), Slot { layers });
        SlotGuard {
            fs: std::sync::Arc::clone(self),
            prefix,
        }
    }

    fn unregister_slot(&self, prefix: &Path) {
        self.slots.write().remove(prefix);
    }

    /// Install the fuser `Notifier` and spawn a dedicated background thread
    /// that sends the queued `inval_entry` requests. The caller (`Mount`)
    /// joins the returned handle during teardown. The thread must finish
    /// before `BackgroundSession::drop` unmounts, because its `Notifier` holds
    /// a cloned fd of the FUSE channel, and macFUSE blocks the unmount while
    /// that fd is open.
    ///
    /// The separate thread is required. fuser runs the op handlers on its
    /// session threads, and a handler that calls `inval_entry` before it sends
    /// its reply deadlocks on the kernel's lock of the parent inode.
    pub fn set_notifier(&self, n: Notifier) -> anyhow::Result<std::thread::JoinHandle<()>> {
        let (tx, rx) = unbounded::<InvalEntry>();
        let handle = std::thread::Builder::new()
            .name("heph-fuse-notify".into())
            .spawn(move || {
                while let Ok(msg) = rx.recv() {
                    // Ignore errors. A failed writev means that the mount is
                    // torn down, and the next op fails too.
                    drop(n.inval_entry(msg.parent, &msg.name));
                }
            })
            .context("spawn fuse notify thread")?;
        *self.notifier_tx.lock() = Some(tx);
        Ok(handle)
    }

    /// Drop the notifier sender, which closes the channel and ends the
    /// notifier thread. `Mount::drop` calls this before it joins the thread.
    fn close_notifier(&self) {
        self.notifier_tx.lock().take();
    }

    /// Queue a `(parent, name)` invalidation for the notifier thread, without
    /// waiting for it. The caller must send the reply of the current op first:
    /// the notifier thread sends the `inval_entry` at once, and the kernel
    /// cannot handle it until it has that reply.
    fn invalidate_entry(&self, parent: INodeNo, name: &OsStr) {
        if let Some(tx) = self.notifier_tx.lock().as_ref() {
            drop(tx.send(InvalEntry {
                parent,
                name: name.to_os_string(),
            }));
        }
    }

    /// Call `f(prefix, slot, sub_rel)` with the slot whose prefix is the
    /// longest registered ancestor of `rel` (or `rel` itself), where
    /// `sub_rel = rel.strip_prefix(prefix)`. `None` when no slot covers `rel`.
    fn find_slot<R>(&self, rel: &Path, f: impl FnOnce(&Path, &Slot, &Path) -> R) -> Option<R> {
        let slots = self.slots.read();
        // `ancestors` runs from `rel` itself up to the empty path, so the
        // first registered one is the longest.
        let (prefix, slot) = rel.ancestors().find_map(|a| slots.get_key_value(a))?;
        let sub_rel = rel.strip_prefix(prefix).unwrap_or(rel);
        Some(f(prefix, slot, sub_rel))
    }

    fn assign_inode(&self, path: PathBuf) -> u64 {
        let mut state = self.state.lock();
        if let Some(&ino) = state.path_to_inode.get(&path) {
            return ino;
        }
        let ino = state.next_ino;
        state.next_ino += 1;
        state.inode_to_path.insert(ino, path.clone());
        state.path_to_inode.insert(path, ino);
        ino
    }

    fn path_for(&self, ino: u64) -> Option<PathBuf> {
        self.state.lock().inode_to_path.get(&ino).cloned()
    }

    fn parent_ino(&self, parent_path: &Path) -> u64 {
        self.state
            .lock()
            .path_to_inode
            .get(parent_path)
            .copied()
            .unwrap_or_else(|| u64::from(INodeNo::ROOT))
    }

    fn is_deleted(&self, rel: &Path) -> bool {
        self.state.lock().deleted.contains(rel)
    }

    fn mark_deleted(&self, rel: PathBuf) {
        self.state.lock().deleted.insert(rel);
    }

    fn clear_deleted(&self, rel: &Path) {
        self.state.lock().deleted.remove(rel);
    }

    fn set_mode_override(&self, rel: PathBuf, mode: u16) {
        self.state.lock().mode_overrides.insert(rel, mode & 0o7777);
    }

    fn get_mode_override(&self, rel: &Path) -> Option<u16> {
        self.state.lock().mode_overrides.get(rel).copied()
    }

    fn clear_mode_override(&self, rel: &Path) {
        self.state.lock().mode_overrides.remove(rel);
    }

    fn move_mode_override(&self, src: &Path, dst: PathBuf) {
        let mut state = self.state.lock();
        if let Some(m) = state.mode_overrides.remove(src) {
            state.mode_overrides.insert(dst, m);
        }
    }

    fn upper_abs(&self, rel: &Path) -> PathBuf {
        self.upper_root.join(rel)
    }

    /// The attributes of a path. The upper layer wins. A path that is not there
    /// is looked up in the layers of the slot with the longest matching
    /// prefix. Returns `None` if the path is deleted or absent.
    fn stat_path(&self, rel: &Path) -> Option<NodeAttr> {
        if self.is_deleted(rel) {
            return None;
        }
        let upper = self.upper_abs(rel);
        if let Ok(md) = fs::symlink_metadata(&upper) {
            let kind = if md.file_type().is_symlink() {
                FileType::Symlink
            } else if md.file_type().is_dir() {
                FileType::Directory
            } else {
                FileType::RegularFile
            };
            let mode = self
                .get_mode_override(rel)
                .unwrap_or_else(|| (md.mode() & 0o7777) as u16);
            return Some(NodeAttr {
                kind,
                size: md.len(),
                mode,
                mtime: md.modified().unwrap_or(UNIX_EPOCH),
                atime: md.accessed().unwrap_or(UNIX_EPOCH),
                ctime: md
                    .created()
                    .or_else(|_| md.modified())
                    .unwrap_or(UNIX_EPOCH),
                origin: NodeOrigin::Upper,
            });
        }
        self.find_slot(rel, |_prefix, slot, sub_rel| {
            for (idx, layer) in slot.layers.iter().enumerate() {
                if let Some(entry) = layer.index.entries.get(sub_rel) {
                    let kind = match entry.kind {
                        IndexEntryKind::File => FileType::RegularFile,
                        IndexEntryKind::Symlink(_) => FileType::Symlink,
                        IndexEntryKind::Dir => FileType::Directory,
                    };
                    return Some(NodeAttr {
                        kind,
                        size: entry.size,
                        mode: (entry.mode & 0o7777) as u16,
                        mtime: UNIX_EPOCH,
                        atime: UNIX_EPOCH,
                        ctime: UNIX_EPOCH,
                        origin: NodeOrigin::Layer(idx),
                    });
                }
                if layer.dirs.contains_key(sub_rel) {
                    return Some(NodeAttr {
                        kind: FileType::Directory,
                        size: 0,
                        mode: 0o755,
                        mtime: UNIX_EPOCH,
                        atime: UNIX_EPOCH,
                        ctime: UNIX_EPOCH,
                        origin: NodeOrigin::LayerDir,
                    });
                }
            }
            None
        })
        .flatten()
    }

    fn make_file_attr(&self, ino: u64, attr: &NodeAttr) -> FileAttr {
        FileAttr {
            ino: INodeNo(ino),
            size: attr.size,
            blocks: attr.size.div_ceil(BLOCK_SIZE as u64),
            atime: attr.atime,
            mtime: attr.mtime,
            ctime: attr.ctime,
            crtime: attr.ctime,
            kind: attr.kind,
            perm: attr.mode,
            nlink: 1,
            uid: self.uid,
            gid: self.gid,
            rdev: 0,
            flags: 0,
            blksize: BLOCK_SIZE,
        }
    }

    fn ensure_upper_parents(&self, rel: &Path) -> std::io::Result<()> {
        if let Some(parent) = rel.parent() {
            let dst = self.upper_root.join(parent);
            fs::create_dir_all(&dst)?;
        }
        Ok(())
    }

    /// Copy a path from a read-only layer into the upper layer. This happens
    /// on the first change to a path that only a layer has, so that later
    /// operations pass through to the upper layer. The layer's mode is
    /// recorded as a mode override: the upper file stays writable, and
    /// `getattr` still reports the source mode.
    fn copy_up(&self, rel: &Path) -> std::io::Result<()> {
        self.ensure_upper_parents(rel)?;
        let attr = self
            .stat_path(rel)
            .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?;
        let dst = self.upper_abs(rel);
        match attr.origin {
            NodeOrigin::Upper => Ok(()),
            NodeOrigin::Layer(idx) => {
                // Find the slot again, which is a cheap lookup in memory, and
                // take the layer at the index that `stat_path` returned.
                // `find_slot` holds the read lock of `slots` while the closure
                // runs. So the closure only clones the `Arc<Layer>` and the
                // small index entry. It must not call `copy_up_layer_entry`,
                // which reads the layer and writes the upper file. That IO
                // runs after the lock is released.
                let found = self.find_slot(rel, |_prefix, slot, sub_rel| {
                    let layer = slot
                        .layers
                        .get(idx)
                        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EIO))?;
                    let entry = layer
                        .index
                        .entries
                        .get(sub_rel)
                        .ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))?
                        .clone();
                    Ok::<_, std::io::Error>((std::sync::Arc::clone(layer), entry))
                });
                let (layer, entry) =
                    found.ok_or_else(|| std::io::Error::from_raw_os_error(libc::ENOENT))??;
                copy_up_layer_entry(&layer, &entry, &dst)?;
                self.set_mode_override(rel.to_path_buf(), attr.mode);
                Ok(())
            }
            NodeOrigin::LayerDir => {
                fs::create_dir_all(&dst)?;
                self.set_mode_override(rel.to_path_buf(), attr.mode);
                Ok(())
            }
        }
    }

    /// The FUSE `create` op without its reply, so that unit tests can run it
    /// without a mount. Creates `rel` in the upper layer with a writable
    /// physical mode, records the mode the client requested as an override,
    /// and clears any whiteout.
    fn create_upper(&self, rel: &Path, logical_mode: u16) -> std::io::Result<()> {
        self.ensure_upper_parents(rel)?;
        let upper = self.upper_abs(rel);
        fs::OpenOptions::new()
            .write(true)
            .read(true)
            .create(true)
            .truncate(true)
            .mode(UPPER_FILE_MODE)
            .open(&upper)?;
        self.clear_deleted(rel);
        self.set_mode_override(rel.to_path_buf(), logical_mode);
        Ok(())
    }

    /// The FUSE `write` op without its reply. The first write copies the file
    /// up from its layer. Each write opens the upper file `O_WRONLY`, which
    /// its physical mode (`UPPER_FILE_MODE`) always permits, and writes at
    /// `offset`.
    fn write_upper(&self, rel: &Path, offset: u64, data: &[u8]) -> std::io::Result<u32> {
        let upper = self.upper_abs(rel);
        if !upper.exists() {
            self.copy_up(rel)?;
        }
        let mut f = fs::OpenOptions::new().write(true).open(&upper)?;
        f.seek(SeekFrom::Start(offset))?;
        std::io::Write::write_all(&mut f, data)?;
        Ok(data.len() as u32)
    }
}

/// Copy a layer's entry (file, symlink or dir) to `dst` in the upper layer.
/// This does blocking IO, so it must not run while the `slots` lock is held:
/// `copy_up` calls it after `find_slot` has returned.
fn copy_up_layer_entry(
    layer: &Layer,
    entry: &hcore::hartifactcontent::tar_index::IndexEntry,
    dst: &Path,
) -> std::io::Result<()> {
    match &entry.kind {
        IndexEntryKind::File => {
            let mut reader = (layer.open)()
                .map_err(|e| std::io::Error::other(format!("open layer reader: {e}")))?;
            reader.seek(SeekFrom::Start(entry.data_offset))?;
            let mut out = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(UPPER_FILE_MODE)
                .open(dst)?;
            // `io::copy` keeps reading past short reads and retries
            // `Interrupted`; `take` stops it at the entry's end.
            std::io::copy(&mut reader.take(entry.size), &mut out)?;
            Ok(())
        }
        IndexEntryKind::Symlink(target) => std::os::unix::fs::symlink(target, dst),
        IndexEntryKind::Dir => fs::create_dir_all(dst),
    }
}

#[derive(Clone)]
struct NodeAttr {
    kind: FileType,
    size: u64,
    mode: u16,
    mtime: SystemTime,
    atime: SystemTime,
    ctime: SystemTime,
    origin: NodeOrigin,
}

#[derive(Clone, Copy)]
enum NodeOrigin {
    Upper,
    Layer(usize),
    LayerDir,
}

#[expect(
    clippy::too_many_arguments,
    reason = "signatures dictated by fuser::Filesystem trait"
)]
impl LayeredFs {
    fn lookup(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(name);
        let Some(attr) = self.stat_path(&rel) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let ino = self.assign_inode(rel);
        reply.entry(&TTL, &self.make_file_attr(ino, &attr), Generation(0));
    }

    fn getattr(&self, _req: &Request, ino: INodeNo, _fh: Option<FileHandle>, reply: ReplyAttr) {
        let raw = u64::from(ino);
        let Some(rel) = self.path_for(raw) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if raw == u64::from(INodeNo::ROOT) {
            let now = SystemTime::now();
            reply.attr(
                &TTL,
                &self.make_file_attr(
                    raw,
                    &NodeAttr {
                        kind: FileType::Directory,
                        size: 0,
                        mode: 0o755,
                        mtime: now,
                        atime: now,
                        ctime: now,
                        origin: NodeOrigin::Upper,
                    },
                ),
            );
            return;
        }
        let Some(attr) = self.stat_path(&rel) else {
            reply.error(Errno::ENOENT);
            return;
        };
        reply.attr(&TTL, &self.make_file_attr(raw, &attr));
    }

    fn readlink(&self, _req: &Request, ino: INodeNo, reply: ReplyData) {
        let Some(rel) = self.path_for(u64::from(ino)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if self.is_deleted(&rel) {
            reply.error(Errno::ENOENT);
            return;
        }
        let upper = self.upper_abs(&rel);
        if let Ok(target) = fs::read_link(&upper) {
            reply.data(target.as_os_str().as_bytes());
            return;
        }
        let target = self.find_slot(&rel, |_prefix, slot, sub_rel| {
            for layer in &slot.layers {
                if let Some(entry) = layer.index.entries.get(sub_rel)
                    && let IndexEntryKind::Symlink(target) = &entry.kind
                {
                    return Some(target.clone());
                }
            }
            None
        });
        match target.flatten() {
            Some(t) => reply.data(t.as_os_str().as_bytes()),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn read(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        size: u32,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        let Some(rel) = self.path_for(u64::from(ino)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        if self.is_deleted(&rel) {
            reply.error(Errno::ENOENT);
            return;
        }
        let upper = self.upper_abs(&rel);
        if upper.exists() && !upper.is_symlink() {
            match read_upper(&upper, offset, size) {
                Ok(buf) => reply.data(&buf),
                Err(e) => reply.error(Errno::from(e)),
            }
            return;
        }
        enum ReadHit {
            Bytes(Vec<u8>),
            IsDir,
            NotFile,
        }
        // What to read, decided inside `find_slot`, which holds the read lock
        // of `slots`. The plan carries an `Arc<Layer>` out, so that the open,
        // seek and read run after the lock is released: the opener may block
        // on sqlite.
        enum ReadPlan {
            NotFile,
            Empty,
            Hit {
                layer: std::sync::Arc<Layer>,
                data_offset: u64,
                want: usize,
            },
        }
        let plan = self
            .find_slot(&rel, |_prefix, slot, sub_rel| -> Option<ReadPlan> {
                for layer in &slot.layers {
                    let Some(entry) = layer.index.entries.get(sub_rel) else {
                        continue;
                    };
                    let IndexEntryKind::File = entry.kind else {
                        return Some(ReadPlan::NotFile);
                    };
                    if offset >= entry.size {
                        return Some(ReadPlan::Empty);
                    }
                    let want = ((entry.size - offset) as usize).min(size as usize);
                    return Some(ReadPlan::Hit {
                        layer: std::sync::Arc::clone(layer),
                        data_offset: entry.data_offset + offset,
                        want,
                    });
                }
                None
            })
            .flatten();
        let outcome = match plan {
            Some(ReadPlan::NotFile) => Some(ReadHit::NotFile),
            Some(ReadPlan::Empty) => Some(ReadHit::Bytes(Vec::new())),
            Some(ReadPlan::Hit {
                layer,
                data_offset,
                want,
            }) => match read_layer_range(&layer, data_offset, want) {
                Ok(buf) => Some(ReadHit::Bytes(buf)),
                Err(_) => Some(ReadHit::IsDir),
            },
            None => None,
        };
        match outcome {
            Some(ReadHit::Bytes(b)) => reply.data(&b),
            Some(ReadHit::IsDir) => reply.error(Errno::EIO),
            Some(ReadHit::NotFile) => reply.error(Errno::EISDIR),
            None => reply.error(Errno::ENOENT),
        }
    }

    fn readdir(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        mut reply: ReplyDirectory,
    ) {
        let raw = u64::from(ino);
        let Some(rel) = self.path_for(raw) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let mut seen: HashMap<OsString, FileType> = HashMap::new();
        let upper_dir = self.upper_abs(&rel);
        if let Ok(entries) = fs::read_dir(&upper_dir) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                let kind = match entry.file_type() {
                    Ok(ft) if ft.is_dir() => FileType::Directory,
                    Ok(ft) if ft.is_symlink() => FileType::Symlink,
                    Ok(_) => FileType::RegularFile,
                    Err(_) => continue,
                };
                seen.insert(name, kind);
            }
        }
        // If `rel` is inside a registered slot, add the children that the
        // slot's layers have there. If slots are below `rel` instead (e.g.
        // `rel = <pkg>/__target_<hash>` with slots at `.../ws` and
        // `.../exec_tools`), `ws` and `exec_tools` must be listed too. The
        // read of the upper dir above lists them, provided that the bridge
        // created those dirs on disk before it registered the slots.
        let _ = self.find_slot(&rel, |_prefix, slot, sub_rel| {
            for layer in &slot.layers {
                let Some(children) = layer.dirs.get(sub_rel) else {
                    continue;
                };
                for (name, kind) in children {
                    if seen.contains_key(name) {
                        continue;
                    }
                    let ft = match kind {
                        IndexEntryKind::File => FileType::RegularFile,
                        IndexEntryKind::Symlink(_) => FileType::Symlink,
                        IndexEntryKind::Dir => FileType::Directory,
                    };
                    seen.insert(name.clone(), ft);
                }
            }
        });

        let mut entries: Vec<(u64, FileType, OsString)> = Vec::new();
        entries.push((raw, FileType::Directory, OsString::from(".")));
        let parent_ino = if raw == u64::from(INodeNo::ROOT) {
            raw
        } else if let Some(parent) = rel.parent() {
            self.parent_ino(parent)
        } else {
            u64::from(INodeNo::ROOT)
        };
        entries.push((parent_ino, FileType::Directory, OsString::from("..")));
        for (name, kind) in seen.into_iter() {
            let child_path = rel.join(&name);
            if self.is_deleted(&child_path) {
                continue;
            }
            let child_ino = self.assign_inode(child_path);
            entries.push((child_ino, kind, name));
        }
        let skip = usize::try_from(offset).unwrap_or(0);
        for (i, (eino, etype, name)) in entries.into_iter().enumerate().skip(skip) {
            if reply.add(INodeNo(eino), (i + 1) as u64, etype, &name) {
                break;
            }
        }
        reply.ok();
    }

    fn open(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn opendir(&self, _req: &Request, _ino: INodeNo, _flags: OpenFlags, reply: ReplyOpen) {
        reply.opened(FileHandle(0), FopenFlags::empty());
    }

    fn create(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        _flags: i32,
        reply: ReplyCreate,
    ) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(name);
        match self.create_upper(&rel, (mode & 0o7777) as u16) {
            Ok(()) => {
                let ino = self.assign_inode(rel.clone());
                let Some(attr) = self.stat_path(&rel) else {
                    reply.error(Errno::EIO);
                    return;
                };
                reply.created(
                    &TTL,
                    &self.make_file_attr(ino, &attr),
                    Generation(0),
                    FileHandle(0),
                    FopenFlags::empty(),
                );
                self.invalidate_entry(parent, name);
            }
            Err(e) => reply.error(Errno::from(e)),
        }
    }

    fn mkdir(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        _umask: u32,
        reply: ReplyEntry,
    ) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(name);
        if let Err(e) = self.ensure_upper_parents(&rel) {
            reply.error(Errno::from(e));
            return;
        }
        let upper = self.upper_abs(&rel);
        match fs::create_dir(&upper) {
            Ok(()) => {
                if let Err(e) =
                    fs::set_permissions(&upper, fs::Permissions::from_mode(UPPER_DIR_MODE))
                {
                    reply.error(Errno::from(e));
                    return;
                }
                self.clear_deleted(&rel);
                self.set_mode_override(rel.clone(), (mode & 0o7777) as u16);
                let ino = self.assign_inode(rel.clone());
                let Some(attr) = self.stat_path(&rel) else {
                    reply.error(Errno::EIO);
                    return;
                };
                reply.entry(&TTL, &self.make_file_attr(ino, &attr), Generation(0));
                self.invalidate_entry(parent, name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => reply.error(Errno::EEXIST),
            Err(e) => reply.error(Errno::from(e)),
        }
    }

    fn write(
        &self,
        _req: &Request,
        ino: INodeNo,
        _fh: FileHandle,
        offset: u64,
        data: &[u8],
        _write_flags: WriteFlags,
        _flags: OpenFlags,
        _lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        let Some(rel) = self.path_for(u64::from(ino)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        match self.write_upper(&rel, offset, data) {
            Ok(n) => reply.written(n),
            Err(e) => reply.error(Errno::from(e)),
        }
    }

    fn setattr(
        &self,
        _req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        _uid: Option<u32>,
        _gid: Option<u32>,
        size: Option<u64>,
        _atime: Option<TimeOrNow>,
        _mtime: Option<TimeOrNow>,
        _ctime: Option<SystemTime>,
        _fh: Option<FileHandle>,
        _crtime: Option<SystemTime>,
        _chgtime: Option<SystemTime>,
        _bkuptime: Option<SystemTime>,
        _flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        let raw = u64::from(ino);
        let Some(rel) = self.path_for(raw) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let upper = self.upper_abs(&rel);
        if !upper.exists()
            && let Err(e) = self.copy_up(&rel)
        {
            reply.error(Errno::from(e));
            return;
        }
        if let Some(new_size) = size
            && let Err(e) = (|| -> std::io::Result<()> {
                let f = fs::OpenOptions::new().write(true).open(&upper)?;
                f.set_len(new_size)?;
                Ok(())
            })()
        {
            reply.error(Errno::from(e));
            return;
        }
        if let Some(m) = mode {
            // Record the requested mode for `getattr`, but leave the physical
            // mode at `UPPER_FILE_MODE`/`UPPER_DIR_MODE`. The FUSE process can
            // then reopen the file for later writes, even if the client
            // requested a read-only mode.
            self.set_mode_override(rel.clone(), (m & 0o7777) as u16);
        }
        let Some(attr) = self.stat_path(&rel) else {
            reply.error(Errno::EIO);
            return;
        };
        reply.attr(&TTL, &self.make_file_attr(raw, &attr));
    }

    fn unlink(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(name);
        let upper = self.upper_abs(&rel);
        if upper.exists()
            && let Err(e) = fs::remove_file(&upper)
            && e.kind() != std::io::ErrorKind::IsADirectory
        {
            reply.error(Errno::from(e));
            return;
        }
        self.clear_mode_override(&rel);
        if self.stat_path(&rel).is_some() {
            self.mark_deleted(rel);
        }
        reply.ok();
        self.invalidate_entry(parent, name);
    }

    fn rmdir(&self, _req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(name);
        let upper = self.upper_abs(&rel);
        if upper.exists()
            && let Err(e) = fs::remove_dir(&upper)
        {
            reply.error(Errno::from(e));
            return;
        }
        self.clear_mode_override(&rel);
        self.mark_deleted(rel);
        reply.ok();
        self.invalidate_entry(parent, name);
    }

    fn symlink(
        &self,
        _req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        let Some(parent_path) = self.path_for(u64::from(parent)) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let rel = parent_path.join(link_name);
        if let Err(e) = self.ensure_upper_parents(&rel) {
            reply.error(Errno::from(e));
            return;
        }
        let upper = self.upper_abs(&rel);
        match std::os::unix::fs::symlink(target, &upper) {
            Ok(()) => {
                self.clear_deleted(&rel);
                let ino = self.assign_inode(rel.clone());
                let Some(attr) = self.stat_path(&rel) else {
                    reply.error(Errno::EIO);
                    return;
                };
                reply.entry(&TTL, &self.make_file_attr(ino, &attr), Generation(0));
                self.invalidate_entry(parent, link_name);
            }
            Err(e) => reply.error(Errno::from(e)),
        }
    }

    fn rename(
        &self,
        _req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        _flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        let (Some(parent_path), Some(newparent_path)) = (
            self.path_for(u64::from(parent)),
            self.path_for(u64::from(newparent)),
        ) else {
            reply.error(Errno::ENOENT);
            return;
        };
        let src = parent_path.join(name);
        let dst = newparent_path.join(newname);
        let upper_src = self.upper_abs(&src);
        let upper_dst = self.upper_abs(&dst);
        if !upper_src.exists()
            && let Err(e) = self.copy_up(&src)
        {
            reply.error(Errno::from(e));
            return;
        }
        if let Err(e) = self.ensure_upper_parents(&dst) {
            reply.error(Errno::from(e));
            return;
        }
        match fs::rename(&upper_src, &upper_dst) {
            Ok(()) => {
                self.move_mode_override(&src, dst.clone());
                if self.stat_path(&src).is_some() {
                    self.mark_deleted(src);
                }
                self.clear_deleted(&dst);
                reply.ok();
                self.invalidate_entry(parent, name);
                self.invalidate_entry(newparent, newname);
            }
            Err(e) => reply.error(Errno::from(e)),
        }
    }

    fn fsync(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _datasync: bool,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn flush(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _fh: FileHandle,
        _lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    fn access(&self, _req: &Request, _ino: INodeNo, _mask: AccessFlags, reply: ReplyEmpty) {
        reply.ok();
    }

    /// Accept the xattr and discard it. macOS `cp` copies xattrs by default
    /// (`com.apple.quarantine`, `com.apple.macl`, etc.) and aborts with
    /// EPERM/EIO when the target rejects them. Sandbox files do not need
    /// their xattrs.
    fn setxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _value: &[u8],
        _flags: i32,
        _position: u32,
        reply: ReplyEmpty,
    ) {
        reply.ok();
    }

    /// Report "no such attribute" instead of ENOSYS, so that tools such as
    /// `cp` stop asking for xattrs, which are never stored.
    fn getxattr(
        &self,
        _req: &Request,
        _ino: INodeNo,
        _name: &OsStr,
        _size: u32,
        reply: ReplyXattr,
    ) {
        reply.error(Errno::from_i32(ENOATTR));
    }

    /// Report an empty list, so that the listxattr probe of `cp` succeeds.
    fn listxattr(&self, _req: &Request, _ino: INodeNo, size: u32, reply: ReplyXattr) {
        if size == 0 {
            reply.size(0);
        } else {
            reply.data(&[]);
        }
    }

    fn removexattr(&self, _req: &Request, _ino: INodeNo, _name: &OsStr, reply: ReplyEmpty) {
        reply.error(Errno::from_i32(ENOATTR));
    }
}

/// The "no such attribute" errno. On Linux it is `ENODATA`. The constant has
/// the macOS name because the xattr workaround is for macOS.
#[cfg(target_os = "macos")]
const ENOATTR: i32 = libc::ENOATTR;
#[cfg(not(target_os = "macos"))]
const ENOATTR: i32 = libc::ENODATA;

/// The `want` bytes of a layer's byte source at `data_offset`, fewer only at
/// the end of the source.
///
/// A FUSE reply shorter than the request reads as end of file, so a single
/// `read` is not enough: a reader may return short at any point (a seekable
/// zstd decoder does at every frame boundary), and the rest of the file would
/// come back as zeros.
fn read_layer_range(layer: &Layer, data_offset: u64, want: usize) -> std::io::Result<Vec<u8>> {
    match &layer.chunking {
        None => read_source(layer, data_offset, want),
        Some(chunking) => read_chunked(layer, chunking, data_offset, want),
    }
}

/// [`read_layer_range`] through the chunk cache: each chunk the range
/// touches is copied from the cache, loaded with one opener call on a miss.
fn read_chunked(
    layer: &Layer,
    chunking: &Chunking,
    data_offset: u64,
    want: usize,
) -> std::io::Result<Vec<u8>> {
    let size = chunking.size;
    let end = data_offset.saturating_add(want as u64);
    let mut out = Vec::with_capacity(want);
    let mut pos = data_offset;
    while pos < end {
        let index = pos / size;
        let start = index * size;
        let chunk = chunking
            .cache
            .get_or_load(layer.id, index, || read_source(layer, start, size as usize))?;
        let from = (pos - start) as usize;
        let to = ((end - start) as usize).min(chunk.len());
        let Some(bytes) = chunk.get(from..to) else {
            // `from` is past a short (final) chunk: end of the source.
            break;
        };
        out.extend_from_slice(bytes);
        if (chunk.len() as u64) < size {
            break;
        }
        pos = start + size;
    }
    Ok(out)
}

/// `len` bytes of the layer's source at `offset`, from a freshly opened
/// reader; fewer only at the end of the source.
fn read_source(layer: &Layer, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut reader =
        (layer.open)().map_err(|e| std::io::Error::other(format!("open layer reader: {e}")))?;
    reader.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    let n = read_full(&mut reader, &mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Fill `buf` from `reader`, stopping early only at end of input. Returns the
/// bytes read; `Interrupted` is retried.
fn read_full(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        #[expect(
            clippy::indexing_slicing,
            reason = "filled <= buf.len() loop invariant"
        )]
        let tail = &mut buf[filled..];
        match reader.read(tail) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn read_upper(path: &Path, offset: u64, size: u32) -> std::io::Result<Vec<u8>> {
    let mut f = fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; size as usize];
    let filled = read_full(&mut f, &mut buf)?;
    buf.truncate(filled);
    Ok(buf)
}

/// Shares a `LayeredFs` between the FUSE session, which takes ownership of
/// its filesystem, and callers that register and unregister slots while the
/// mount is live.
pub struct MountFs(pub std::sync::Arc<LayeredFs>);

impl Filesystem for MountFs {
    fn lookup(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEntry) {
        self.0.lookup(req, parent, name, reply)
    }
    fn getattr(&self, req: &Request, ino: INodeNo, fh: Option<FileHandle>, reply: ReplyAttr) {
        self.0.getattr(req, ino, fh, reply)
    }
    fn readlink(&self, req: &Request, ino: INodeNo, reply: ReplyData) {
        self.0.readlink(req, ino, reply)
    }
    fn read(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        size: u32,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyData,
    ) {
        self.0
            .read(req, ino, fh, offset, size, flags, lock_owner, reply)
    }
    fn readdir(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        reply: ReplyDirectory,
    ) {
        self.0.readdir(req, ino, fh, offset, reply)
    }
    fn open(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        self.0.open(req, ino, flags, reply)
    }
    fn opendir(&self, req: &Request, ino: INodeNo, flags: OpenFlags, reply: ReplyOpen) {
        self.0.opendir(req, ino, flags, reply)
    }
    fn create(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        flags: i32,
        reply: ReplyCreate,
    ) {
        self.0.create(req, parent, name, mode, umask, flags, reply)
    }
    fn mkdir(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        mode: u32,
        umask: u32,
        reply: ReplyEntry,
    ) {
        self.0.mkdir(req, parent, name, mode, umask, reply)
    }
    fn write(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        offset: u64,
        data: &[u8],
        write_flags: WriteFlags,
        flags: OpenFlags,
        lock_owner: Option<LockOwner>,
        reply: ReplyWrite,
    ) {
        self.0.write(
            req,
            ino,
            fh,
            offset,
            data,
            write_flags,
            flags,
            lock_owner,
            reply,
        )
    }
    fn setattr(
        &self,
        req: &Request,
        ino: INodeNo,
        mode: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        size: Option<u64>,
        atime: Option<TimeOrNow>,
        mtime: Option<TimeOrNow>,
        ctime: Option<SystemTime>,
        fh: Option<FileHandle>,
        crtime: Option<SystemTime>,
        chgtime: Option<SystemTime>,
        bkuptime: Option<SystemTime>,
        flags: Option<BsdFileFlags>,
        reply: ReplyAttr,
    ) {
        self.0.setattr(
            req, ino, mode, uid, gid, size, atime, mtime, ctime, fh, crtime, chgtime, bkuptime,
            flags, reply,
        )
    }
    fn unlink(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.0.unlink(req, parent, name, reply)
    }
    fn rmdir(&self, req: &Request, parent: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.0.rmdir(req, parent, name, reply)
    }
    fn symlink(
        &self,
        req: &Request,
        parent: INodeNo,
        link_name: &OsStr,
        target: &Path,
        reply: ReplyEntry,
    ) {
        self.0.symlink(req, parent, link_name, target, reply)
    }
    fn rename(
        &self,
        req: &Request,
        parent: INodeNo,
        name: &OsStr,
        newparent: INodeNo,
        newname: &OsStr,
        flags: RenameFlags,
        reply: ReplyEmpty,
    ) {
        self.0
            .rename(req, parent, name, newparent, newname, flags, reply)
    }
    fn fsync(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        datasync: bool,
        reply: ReplyEmpty,
    ) {
        self.0.fsync(req, ino, fh, datasync, reply)
    }
    fn flush(
        &self,
        req: &Request,
        ino: INodeNo,
        fh: FileHandle,
        lock_owner: LockOwner,
        reply: ReplyEmpty,
    ) {
        self.0.flush(req, ino, fh, lock_owner, reply)
    }
    fn access(&self, req: &Request, ino: INodeNo, mask: AccessFlags, reply: ReplyEmpty) {
        self.0.access(req, ino, mask, reply)
    }
    fn setxattr(
        &self,
        req: &Request,
        ino: INodeNo,
        name: &OsStr,
        value: &[u8],
        flags: i32,
        position: u32,
        reply: ReplyEmpty,
    ) {
        self.0
            .setxattr(req, ino, name, value, flags, position, reply)
    }
    fn getxattr(&self, req: &Request, ino: INodeNo, name: &OsStr, size: u32, reply: ReplyXattr) {
        self.0.getxattr(req, ino, name, size, reply)
    }
    fn listxattr(&self, req: &Request, ino: INodeNo, size: u32, reply: ReplyXattr) {
        self.0.listxattr(req, ino, size, reply)
    }
    fn removexattr(&self, req: &Request, ino: INodeNo, name: &OsStr, reply: ReplyEmpty) {
        self.0.removexattr(req, ino, name, reply)
    }
}

/// Handle for a mounted FUSE session. Dropping it unmounts, through the
/// teardown of `BackgroundSession`.
///
/// `Drop` first closes the notifier sender and joins the notifier thread,
/// which releases that thread's cloned fd of the FUSE channel. Only then is
/// `_session` dropped, which calls `unmount(2)`. macFUSE blocks the unmount
/// while any fd into the device is open, and in another order the process
/// hangs in the `?E+` (exit in progress) state.
pub struct Mount {
    notifier_thread: Option<std::thread::JoinHandle<()>>,
    fs: std::sync::Arc<LayeredFs>,
    _session: BackgroundSession,
}

impl Drop for Mount {
    fn drop(&mut self) {
        // 1. Drop the only `Sender`, in `LayeredFs.notifier_tx`. In the
        //    notifier thread `rx.recv()` then returns `Err`, and it exits.
        self.fs.close_notifier();
        // 2. Join the notifier thread, so that its `Notifier`, which holds a
        //    cloned fd of the channel, is dropped before `_session` unmounts.
        //    Without this, macFUSE's unmount blocks forever.
        if let Some(handle) = self.notifier_thread.take() {
            _ = handle.join();
        }
        // 3. `_session` is dropped after this body returns. No other fd is
        //    open then, so the unmount can complete.
    }
}

// SAFETY: `_session` is never accessed after construction. The only
// `BackgroundSession` method called here (`.notifier()`) runs before the
// value is stored, and `Drop` runs with exclusive `&mut self`. On Linux
// `fuser::mnt::fuse3::MountImpl` holds a `*mut c_void` owned by libfuse
// that this code never touches, so sharing the wrapper across threads is
// safe. On macOS both traits are derived automatically.
#[cfg(target_os = "linux")]
unsafe impl Send for Mount {}
// SAFETY: as for the `Send` impl above: the libfuse handle is never accessed
// after construction, so sharing it across threads is safe.
#[cfg(target_os = "linux")]
unsafe impl Sync for Mount {}

#[expect(
    clippy::self_named_constructors,
    reason = "verb matches the operation: mounting yields a Mount handle"
)]
impl Mount {
    /// Mount the given `LayeredFs`. It is an `Arc` so that the caller keeps a
    /// handle to register slots with, while the session thread owns its own.
    /// Dropping the returned `Mount` unmounts.
    pub fn mount(mountpoint: &Path, fs: std::sync::Arc<LayeredFs>) -> anyhow::Result<Self> {
        // With AutoUnmount, the kext or fusermount removes the mount if this
        // process dies without a drop (SIGKILL, OOM, a panic without unwind).
        // Otherwise the mount stays until a manual `umount` or the sweep of
        // the next startup, and child sandbox processes see a broken view.
        //
        // fuser refuses AutoUnmount when the acl is `Owner`, because
        // fusermount needs allow_other or allow_root for it. RootAndOwner
        // (allow_root) is the narrower of the two: only root and the owner of
        // the mount have access. On Linux an unprivileged mount then also
        // needs `user_allow_other` in /etc/fuse.conf.
        //
        // On Linux the session has several threads, so a slow read in one
        // layer does not block other ops. macOS keeps one thread: there fuser
        // refuses `n_threads != 1`, and `clone_fd` needs the Linux-only
        // `FUSE_DEV_IOC_CLONE`.
        let mut config = Config::default();
        config.acl = SessionACL::RootAndOwner;
        config.mount_options.push(fuser::MountOption::AutoUnmount);
        #[cfg(target_os = "linux")]
        {
            config.n_threads = Some(
                std::thread::available_parallelism()
                    .map(|n| n.get())
                    .unwrap_or(1),
            );
            config.clone_fd = true;
        }
        let fs_clone = fs.clone();
        let session = fuser::spawn_mount(MountFs(fs), mountpoint, &config)
            .with_context(|| format!("mount FUSE at {:?}", mountpoint))?;
        // The notifier lets the FS invalidate the kernel's cache after it
        // creates an entry. Without it, macFUSE 5.x keeps a cached negative
        // lookup and returns a stale ENOENT.
        let notifier_thread = fs_clone.set_notifier(session.notifier())?;
        Ok(Self {
            notifier_thread: Some(notifier_thread),
            fs: fs_clone,
            _session: session,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::tar::TarPacker;
    use std::io::Cursor;

    fn pack(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut p = TarPacker::new();
        for (path, data) in files {
            p.create_raw(data.to_vec(), (*path).to_string(), false);
        }
        let mut buf = Vec::new();
        p.pack(&mut buf).expect("pack");
        buf
    }

    fn layer_from_tar(bytes: Vec<u8>) -> std::sync::Arc<Layer> {
        let index = TarIndex::build(Cursor::new(bytes.clone())).expect("index");
        let opener: LayerOpener = Box::new(move || Ok(Box::new(Cursor::new(bytes.clone()))));
        std::sync::Arc::new(Layer::new(index, opener))
    }

    /// A reader that returns at most `max` bytes per `read`, the way
    /// `SeekableDecoder` stops at a frame boundary.
    struct ShortReads<R> {
        inner: R,
        max: usize,
    }

    impl<R: Read> Read for ShortReads<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.max);
            self.inner.read(&mut buf[..n])
        }
    }

    impl<R: Seek> Seek for ShortReads<R> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            self.inner.seek(pos)
        }
    }

    fn short_read_layer(bytes: Vec<u8>, max: usize) -> std::sync::Arc<Layer> {
        let index = TarIndex::build(Cursor::new(bytes.clone())).expect("index");
        let opener: LayerOpener = Box::new(move || {
            Ok(Box::new(ShortReads {
                inner: Cursor::new(bytes.clone()),
                max,
            }))
        });
        std::sync::Arc::new(Layer::new(index, opener))
    }

    /// Content that repeats only every 251 bytes, so a misplaced or
    /// zero-filled byte shows.
    fn patterned(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    #[test]
    fn layer_read_fills_the_request_across_short_reads() {
        let content = patterned(10_000);
        let layer = short_read_layer(pack(&[("f.bin", &content)]), 1000);
        let entry = layer.index.entries.get(Path::new("f.bin")).expect("entry");
        // Spans several 1000-byte short reads, starting mid-chunk.
        let (off, want) = (1500usize, 6000usize);
        let got = read_layer_range(&layer, entry.data_offset + off as u64, want).expect("read");
        assert_eq!(got.len(), want, "short read returned as EOF");
        assert_eq!(got, content[off..off + want]);
    }

    /// A chunked layer over `bytes` (served in short reads, as a decoder
    /// would) whose opener counts its calls.
    fn counting_chunked_layer(
        bytes: Vec<u8>,
        chunk: usize,
        cache: std::sync::Arc<ChunkCache>,
    ) -> (
        std::sync::Arc<Layer>,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        let opens = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let index = TarIndex::build(Cursor::new(bytes.clone())).expect("index");
        let counter = std::sync::Arc::clone(&opens);
        let opener: LayerOpener = Box::new(move || {
            counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(Box::new(ShortReads {
                inner: Cursor::new(bytes.clone()),
                max: 300,
            }))
        });
        let layer = Layer::new(index, opener).with_read_chunk_in(chunk, cache);
        (std::sync::Arc::new(layer), opens)
    }

    fn file_offset(layer: &Layer, path: &str) -> u64 {
        layer
            .index
            .entries
            .get(Path::new(path))
            .expect("entry")
            .data_offset
    }

    #[test]
    fn chunked_reads_within_a_chunk_open_once() {
        let content = patterned(20_000);
        let cache = std::sync::Arc::new(ChunkCache::new(1, 8));
        let (layer, opens) = counting_chunked_layer(pack(&[("f.bin", &content)]), 4096, cache);
        let base = file_offset(&layer, "f.bin");
        // The first chunk after the file's start, read in 512-byte pieces.
        let first = (base / 4096 + 1) * 4096 - base;
        for i in 0..8u64 {
            let off = first + i * 512;
            let got = read_layer_range(&layer, base + off, 512).expect("read");
            let off = off as usize;
            assert_eq!(got, content[off..off + 512]);
        }
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn chunked_read_across_chunks_opens_once_per_chunk() {
        let content = patterned(20_000);
        let cache = std::sync::Arc::new(ChunkCache::new(1, 8));
        let (layer, opens) = counting_chunked_layer(pack(&[("f.bin", &content)]), 4096, cache);
        let base = file_offset(&layer, "f.bin");
        // 10_000 bytes from file offset 100 touch chunks
        // (base+100)/4096 ..= (base+10_099)/4096.
        let got = read_layer_range(&layer, base + 100, 10_000).expect("read");
        assert_eq!(got, content[100..10_100]);
        let chunks = (base + 10_099) / 4096 - (base + 100) / 4096 + 1;
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst) as u64,
            chunks
        );
        // Read again: all from the cache.
        let again = read_layer_range(&layer, base + 100, 10_000).expect("read");
        assert_eq!(again, got);
        assert_eq!(
            opens.load(std::sync::atomic::Ordering::SeqCst) as u64,
            chunks
        );
    }

    #[test]
    fn chunked_read_stops_at_end_of_source() {
        let content = patterned(5000);
        let tar = pack(&[("f.bin", &content)]);
        let tar_len = tar.len() as u64;
        let cache = std::sync::Arc::new(ChunkCache::new(1, 8));
        let (layer, _) = counting_chunked_layer(tar, 4096, cache);
        // A request running past the source's end returns what is there.
        let got = read_layer_range(&layer, tar_len - 10, 100).expect("read");
        assert_eq!(got.len(), 10);
        assert!(
            read_layer_range(&layer, tar_len + 5000, 100)
                .expect("read")
                .is_empty()
        );
    }

    #[test]
    fn chunked_cache_is_bounded_and_evicts() {
        let content = patterned(40_000);
        let cache = std::sync::Arc::new(ChunkCache::new(1, 2));
        let (layer, opens) = counting_chunked_layer(
            pack(&[("f.bin", &content)]),
            4096,
            std::sync::Arc::clone(&cache),
        );
        let base = file_offset(&layer, "f.bin");
        let opens_now = || opens.load(std::sync::atomic::Ordering::SeqCst);
        // Read three distinct chunks, then the first again.
        for i in [0u64, 1, 2, 0] {
            let off = (base / 4096 + 1 + i) * 4096;
            let got = read_layer_range(&layer, off, 16).expect("read");
            let rel = (off - base) as usize;
            assert_eq!(got, content[rel..rel + 16]);
        }
        assert_eq!(opens_now(), 4, "the first chunk was evicted");
        drop(layer);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        // The dropped layer's chunks are gone: the cache holds nothing a
        // later load could be confused with.
        for i in 0..2 {
            cache
                .get_or_load(u64::MAX, i, || {
                    calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Ok(vec![0])
                })
                .expect("load");
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[test]
    fn chunked_concurrent_reads_return_correct_bytes() {
        let files: Vec<(String, Vec<u8>)> = (0..4)
            .map(|i| {
                let mut c = patterned(30_000 + i * 777);
                c.rotate_left(i * 13);
                (format!("f{i}.bin"), c)
            })
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, c)| (p.as_str(), c.as_slice()))
            .collect();
        // A cache smaller than the working set, so loads and evictions race.
        let cache = std::sync::Arc::new(ChunkCache::new(2, 2));
        let (layer, _) = counting_chunked_layer(pack(&refs), 4096, cache);
        std::thread::scope(|s| {
            for t in 0..8usize {
                let layer = &layer;
                let files = &files;
                s.spawn(move || {
                    for round in 0..200usize {
                        let (path, content) = &files[(t + round) % files.len()];
                        let base = file_offset(layer, path);
                        let off = (t * 1031 + round * 7919) % content.len();
                        let want = 1 + (round * 337 + t) % 9000;
                        let got = read_layer_range(layer, base + off as u64, want).expect("read");
                        let end = (off + want).min(content.len());
                        // The range may run past the file into the next
                        // tar entry; compare the file's own bytes.
                        assert_eq!(&got[..end - off], &content[off..end], "{path}@{off}+{want}");
                    }
                });
            }
        });
    }

    /// Whether `children` names `name`, found by the binary search its sort
    /// order promises.
    fn has_child(children: &LayerDirChildren, name: &str) -> bool {
        children
            .binary_search_by(|(n, _)| n.as_os_str().cmp(OsStr::new(name)))
            .is_ok()
    }

    #[test]
    fn build_layer_dirs_materializes_implicit_parents() {
        let layer = layer_from_tar(pack(&[("a/b/c.txt", b"x"), ("a/d.txt", b"y")]));
        let root_children = layer.dirs.get(Path::new("")).expect("root");
        assert!(has_child(root_children, "a"), "got {root_children:?}");
        let a_children = layer.dirs.get(Path::new("a")).expect("a dir");
        assert!(has_child(a_children, "b"));
        assert!(has_child(a_children, "d.txt"));
        assert!(
            !has_child(a_children, "c.txt"),
            "a grandchild is not a child"
        );
        let b_children = layer.dirs.get(Path::new("a/b")).expect("a/b dir");
        assert!(has_child(b_children, "c.txt"));
    }

    /// Each directory's children are sorted by name with no name twice, the
    /// order a binary search relies on, whatever order the tar lists them in.
    #[test]
    fn build_layer_dirs_sorts_each_directory_by_name() {
        let layer = layer_from_tar(pack(&[
            ("d/z.txt", b"1"),
            ("d/a.txt", b"2"),
            ("d/m/x.txt", b"3"),
            ("d/b.txt", b"4"),
            ("d/m/y.txt", b"5"),
        ]));
        let names: Vec<_> = layer
            .dirs
            .get(Path::new("d"))
            .expect("d dir")
            .iter()
            .map(|(n, _)| n.to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["a.txt", "b.txt", "m", "z.txt"]);
    }

    /// A directory named both by its own tar entry and as the parent of
    /// other entries is listed once, as a directory, and holds every child.
    #[test]
    fn build_layer_dirs_merges_explicit_and_implicit_dirs() {
        let mut buf = Vec::new();
        {
            let mut b = tar::Builder::new(&mut buf);
            let mut append_dir = |path: &str| {
                let mut h = tar::Header::new_gnu();
                h.set_entry_type(tar::EntryType::Directory);
                h.set_size(0);
                h.set_mode(0o755);
                b.append_data(&mut h, path, std::io::empty())
                    .expect("append dir");
            };
            append_dir("a/");
            append_dir("a/c/");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(1);
            h.set_mode(0o644);
            b.append_data(&mut h, "a/b.txt", &b"x"[..])
                .expect("append file");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Regular);
            h.set_size(1);
            h.set_mode(0o644);
            b.append_data(&mut h, "a/c/d.txt", &b"y"[..])
                .expect("append file");
            b.finish().expect("finish");
        }
        let layer = layer_from_tar(buf);
        let kinds = |dir: &str| -> Vec<(String, &'static str)> {
            layer
                .dirs
                .get(Path::new(dir))
                .unwrap_or_else(|| panic!("{dir:?} has no children"))
                .iter()
                .map(|(n, k)| {
                    let k = match k {
                        IndexEntryKind::File => "file",
                        IndexEntryKind::Symlink(_) => "symlink",
                        IndexEntryKind::Dir => "dir",
                    };
                    (n.to_string_lossy().into_owned(), k)
                })
                .collect()
        };
        assert_eq!(kinds(""), [("a".to_string(), "dir")]);
        assert_eq!(
            kinds("a"),
            [("b.txt".to_string(), "file"), ("c".to_string(), "dir")]
        );
        assert_eq!(kinds("a/c"), [("d.txt".to_string(), "file")]);
    }

    #[test]
    fn stat_path_resolves_through_layer() {
        let layer = layer_from_tar(pack(&[("a/b.txt", b"hi")]));
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());
        let attr = fs.stat_path(Path::new("a/b.txt")).expect("layer file");
        assert_eq!(attr.kind, FileType::RegularFile);
        assert_eq!(attr.size, 2);
        let dir = fs.stat_path(Path::new("a")).expect("layer dir");
        assert_eq!(dir.kind, FileType::Directory);
    }

    #[test]
    fn whiteout_hides_layer_file() {
        let layer = layer_from_tar(pack(&[("x.txt", b"hi")]));
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());
        assert!(fs.stat_path(Path::new("x.txt")).is_some());
        fs.mark_deleted(PathBuf::from("x.txt"));
        assert!(fs.stat_path(Path::new("x.txt")).is_none());
    }

    #[test]
    fn upper_wins_over_layer() {
        let layer = layer_from_tar(pack(&[("y.txt", b"layer")]));
        let upper = tempfile::tempdir().expect("upper");
        std::fs::write(upper.path().join("y.txt"), b"upperbytes").expect("write upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());
        let attr = fs.stat_path(Path::new("y.txt")).expect("upper file");
        assert_eq!(attr.size, "upperbytes".len() as u64);
        assert!(matches!(attr.origin, NodeOrigin::Upper));
    }

    #[test]
    fn copy_up_materializes_layer_file_to_upper() {
        let layer = layer_from_tar(pack(&[("dir/f.txt", b"layered")]));
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());
        fs.copy_up(Path::new("dir/f.txt")).expect("copy_up");
        let bytes = std::fs::read(upper.path().join("dir/f.txt")).expect("read upper");
        assert_eq!(bytes, b"layered");
    }

    #[test]
    fn copy_up_copies_whole_file_across_short_reads() {
        let content = patterned(10_000);
        let layer = short_read_layer(pack(&[("f.bin", &content)]), 1000);
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());
        fs.copy_up(Path::new("f.bin")).expect("copy_up");
        let bytes = std::fs::read(upper.path().join("f.bin")).expect("read upper");
        assert_eq!(bytes, content);
    }

    /// `find_slot` picks the deepest slot whose prefix is a whole-component
    /// ancestor of the path (or the path itself), and hands the rest over.
    #[test]
    fn find_slot_picks_the_deepest_covering_slot() {
        let upper = tempfile::tempdir().expect("upper");
        let fs = std::sync::Arc::new(LayeredFs::new_empty(upper.path().to_path_buf()));
        let lookup = |rel: &str| {
            fs.find_slot(Path::new(rel), |prefix, _, sub_rel| {
                (
                    prefix.to_string_lossy().into_owned(),
                    sub_rel.to_string_lossy().into_owned(),
                )
            })
        };
        let pair = |prefix: &str, sub: &str| Some((prefix.to_string(), sub.to_string()));

        let _p = fs.register_slot(PathBuf::from("p"), vec![]);
        let _pq = fs.register_slot(PathBuf::from("p/q"), vec![]);
        assert_eq!(lookup("x"), None, "no slot covers it");
        assert_eq!(lookup("pp"), None, "a name prefix is not a path prefix");

        let _root = fs.register_slot(PathBuf::new(), vec![]);
        assert_eq!(lookup("x/y"), pair("", "x/y"));
        assert_eq!(lookup("p"), pair("p", ""));
        assert_eq!(lookup("p/a"), pair("p", "a"));
        assert_eq!(lookup("p/qq"), pair("p", "qq"));
        assert_eq!(lookup("p/q"), pair("p/q", ""));
        assert_eq!(lookup("p/q/r/s"), pair("p/q", "r/s"));
    }

    /// `copy_up` must release the read lock of `slots`, which `find_slot`
    /// takes, before it opens and reads the layer. Otherwise a concurrent
    /// `register_slot`, which needs the write lock, waits for all of the
    /// layer's IO.
    ///
    /// The layer's `open()` here blocks until the test releases it. So a
    /// `register_slot` that completes while `open()` is still blocked proves
    /// that the read lock was released before the IO.
    #[test]
    fn copy_up_releases_slots_lock_before_layer_io() {
        let bytes = pack(&[("slow.txt", b"hi")]);
        let index = TarIndex::build(Cursor::new(bytes.clone())).expect("index");
        let (started_tx, started_rx) = unbounded::<()>();
        let (proceed_tx, proceed_rx) = unbounded::<()>();
        let opener: LayerOpener = Box::new(move || {
            started_tx.send(()).expect("send started");
            proceed_rx.recv().expect("recv proceed");
            Ok(Box::new(Cursor::new(bytes.clone())) as Box<dyn ReadSeek + Send>)
        });
        let layer = std::sync::Arc::new(Layer::new(index, opener));
        let upper = tempfile::tempdir().expect("upper");
        let fs = std::sync::Arc::new(LayeredFs::new(vec![layer], upper.path().to_path_buf()));

        let fs_copy = std::sync::Arc::clone(&fs);
        let copy_thread = std::thread::spawn(move || {
            fs_copy.copy_up(Path::new("slow.txt")).expect("copy_up");
        });

        // Wait until `copy_up` is blocked inside the layer opener. The read
        // guard of `find_slot` must be gone by then.
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("copy_up did not reach the layer opener");

        // The write lock must be free here. If `copy_up` held the read lock
        // during the opener call, this would block until the send on
        // `proceed_tx` below, and the `recv_timeout` would fail.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let fs_register = std::sync::Arc::clone(&fs);
        let register_thread = std::thread::spawn(move || {
            let _guard = fs_register.register_slot(PathBuf::from("other"), vec![]);
            done_tx.send(()).expect("send done");
        });
        done_rx
            .recv_timeout(Duration::from_millis(500))
            .expect("register_slot blocked on slots lock still held across layer IO");

        proceed_tx.send(()).expect("unblock opener");
        copy_thread.join().expect("copy_up thread panicked");
        register_thread
            .join()
            .expect("register_slot thread panicked");

        let bytes = std::fs::read(upper.path().join("slow.txt")).expect("read upper");
        assert_eq!(bytes, b"hi");
    }

    #[test]
    fn write_after_create_with_readonly_mode_succeeds() {
        // `cp -R` of a Go module cache creates files with mode 0o444, as in
        // the source. The FUSE write op reopens the upper file with O_WRONLY,
        // which fails with EACCES if its physical mode is 0o444. So the
        // logical mode, which `getattr` reports, is separate from the physical
        // mode, which the FUSE process can always write to.
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![], upper.path().to_path_buf());
        let rel = PathBuf::from("LICENSE");

        fs.create_upper(&rel, 0o444).expect("create");

        let reported = fs.stat_path(&rel).expect("stat");
        assert_eq!(reported.mode, 0o444, "getattr reports requested mode");

        let physical_md = std::fs::metadata(upper.path().join(&rel)).expect("metadata");
        assert_eq!(
            physical_md.mode() & 0o7777,
            UPPER_FILE_MODE,
            "upper file is FUSE-process-writable regardless of logical mode"
        );

        let n = fs.write_upper(&rel, 0, b"hello").expect("write");
        assert_eq!(n, 5);
        let bytes = std::fs::read(upper.path().join(&rel)).expect("read");
        assert_eq!(bytes, b"hello");
    }

    #[test]
    fn write_after_copy_up_of_readonly_layer_file_succeeds() {
        // A layer file whose tar entry has mode 0o444 must be copied up into a
        // writable upper file, or the write that follows fails with EACCES.
        // The reported mode must still match the layer entry.
        let mut p = TarPacker::new();
        p.create_raw(b"layered".to_vec(), "ro.txt".to_string(), false);
        let mut tar_bytes = Vec::new();
        p.pack(&mut tar_bytes).expect("pack");
        let mut index = TarIndex::build(Cursor::new(tar_bytes.clone())).expect("index");
        for entry in index.entries.values_mut() {
            entry.mode = 0o444;
        }
        let opener: LayerOpener = Box::new(move || Ok(Box::new(Cursor::new(tar_bytes.clone()))));
        let layer = std::sync::Arc::new(Layer::new(index, opener));
        let upper = tempfile::tempdir().expect("upper");
        let fs = LayeredFs::new(vec![layer], upper.path().to_path_buf());

        let rel = PathBuf::from("ro.txt");
        let n = fs.write_upper(&rel, 0, b"NEW").expect("write");
        assert_eq!(n, 3);

        let physical_md = std::fs::metadata(upper.path().join(&rel)).expect("metadata");
        assert_eq!(physical_md.mode() & 0o7777, UPPER_FILE_MODE);

        let reported = fs.stat_path(&rel).expect("stat");
        assert_eq!(reported.mode, 0o444, "getattr still reports layer mode");
    }
}
