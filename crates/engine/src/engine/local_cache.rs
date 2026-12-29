use crate::engine::Engine;
use crate::engine::cache_codec;
use crate::engine::driver::outputartifact;
use crate::engine::result::ArtifactMeta;
use anyhow::Context;
use borsh::{BorshDeserialize, BorshSerialize};
use chrono::Utc;
use enclose::enclose;
use hcore::hartifactcontent;
use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use std::fs::File;
use std::future::Future;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::{fmt, io, time};

struct CountingWriter<W: io::Write> {
    inner: W,
    count: u64,
}

impl<W: io::Write> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, count: 0 }
    }

    fn bytes_written(&self) -> u64 {
        self.count
    }

    /// Hand back the wrapped writer, so a caller that finished a pack can
    /// [`EntryWriter::commit`] it.
    fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: io::Write> io::Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize, PartialEq, Eq)]
pub enum ManifestArtifactContentType {
    Tar,
    Cpio,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize, PartialEq, Eq)]
pub enum ManifestArtifactEncoding {
    None,
    Gzip,
    Zstd,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize, PartialEq, Eq, PartialOrd, Ord)]
pub enum ManifestArtifactType {
    Output,
    Log,
    SupportFile,
}

impl ManifestArtifactType {
    /// Whether a dependent sees an artifact of this type: an Output (in `SRC`
    /// and the listings) or a SupportFile (materialized into its sandbox), and
    /// so whether its hashout is in the result's `artifacts_meta` and reaches
    /// the dependent's key. A log is kept in the cache but surfaced to no
    /// dependent.
    pub(crate) const fn reaches_dependents(&self) -> bool {
        match self {
            Self::Output | Self::SupportFile => true,
            Self::Log => false,
        }
    }

    /// The meta a dependent's key sees for an artifact of this type in
    /// `group`: `None` for a type that reaches no dependent
    /// ([`reaches_dependents`](Self::reaches_dependents)).
    pub(crate) fn meta(&self, hashout: String, group: String) -> Option<ArtifactMeta> {
        match self {
            Self::Output => Some(ArtifactMeta::output(hashout, group)),
            Self::SupportFile => Some(ArtifactMeta::support(hashout, group)),
            Self::Log => None,
        }
    }
}

impl Manifest {
    /// The metas of every Output and SupportFile of this revision, whatever a
    /// caller selected: the revision's contribution to its dependents' keys.
    /// Built once per revision, then shared by every caller.
    pub(crate) fn artifacts_meta(&self) -> Arc<[ArtifactMeta]> {
        self.artifacts
            .iter()
            .filter_map(|a| a.r#type.meta(a.hashout.clone(), a.group.clone()))
            .collect()
    }
}

impl From<&outputartifact::Type> for ManifestArtifactType {
    fn from(t: &outputartifact::Type) -> Self {
        match t {
            outputartifact::Type::Output => Self::Output,
            outputartifact::Type::Log => Self::Log,
            outputartifact::Type::SupportFile => Self::SupportFile,
        }
    }
}

/// Whether the caller already knows every needed blob is in the local cache.
///
/// The per-blob probe in [`Engine::artifacts_from_manifest`] is not free: a pooled
/// sqlite connection and one point lookup per needed artifact, on the hot path of
/// every cache hit. On the remote path it also has nothing to learn — the pull
/// just walked the same set.
///
/// Note this is a cost, not a hazard. Probing a key with a write still queued used
/// to park the calling thread on the writer thread's next batch commit, and that
/// probe runs on a tokio worker; [`Engine::exists_local`] now awaits the queue
/// instead, so skipping the probe saves lookups rather than rescuing the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlobResidency {
    /// Nothing has looked yet — probe each needed blob, and degrade the hit to a
    /// miss if one is gone. The state of a read that did not go through
    /// `Engine::materialize_blobs`, where the manifest may well outlive the blobs
    /// a GC reclaimed.
    Unknown,
    /// Every needed blob was just confirmed present or pulled, by
    /// `Engine::materialize_blobs` over exactly this artifact set
    /// ([`Engine::needed_artifacts`] is shared by both paths). Re-probing has
    /// nothing left to learn, and skipping it does not skip the wait so much as
    /// move it to whoever actually reads the bytes — `reader` does its own
    /// `wait_if_pending`. A caller that only needed the hashouts, the common case
    /// in a fully-cached build, then never waits at all.
    Established,
}

#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct ManifestArtifact {
    pub hashout: String,
    pub group: String,
    pub name: String,
    pub size: u64,
    pub r#type: ManifestArtifactType,
    pub content_type: ManifestArtifactContentType,
    pub encoding: ManifestArtifactEncoding,
}

/// A revision's manifest, whichever name it was read from (see
/// [`decode_manifest`]). Its borsh layout is the [`MANIFEST_V3`] one, which is
/// the only one this version writes: [`ManifestV2`]'s fields, then
/// `host_paths`.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub struct Manifest {
    pub version: String,
    pub target: String,
    pub created_at_nanos: i64,
    pub hashin: String,
    pub artifacts: Vec<ManifestArtifact>,
    /// The host paths the revision's outputs name, as its driver declared them
    /// (`hplugin::driver::HostPath`): sorted, deduplicated, at most
    /// `MAX_HOST_PATHS`. A local hit is served only while every one exists.
    /// Empty for a [`MANIFEST_V1`]/[`MANIFEST_V2`] revision and for one mirrored
    /// from a remote. Never part of any hash.
    pub host_paths: Vec<String>,
}

/// The borsh layout of a [`MANIFEST_V1`] and a [`MANIFEST_V2`], byte for byte
/// what an older heph writes. Read only through [`decode_manifest`]; this
/// version never writes it (tests plant older revisions with it).
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(crate) struct ManifestV2 {
    pub version: String,
    pub target: String,
    pub created_at_nanos: i64,
    pub hashin: String,
    pub artifacts: Vec<ManifestArtifact>,
}

impl From<ManifestV2> for Manifest {
    fn from(m: ManifestV2) -> Self {
        let ManifestV2 {
            version,
            target,
            created_at_nanos,
            hashin,
            artifacts,
        } = m;
        Self {
            version,
            target,
            created_at_nanos,
            hashin,
            artifacts,
            host_paths: Vec::new(),
        }
    }
}

/// Decode the bytes of the manifest called `name`. The one place that knows
/// which layout each name has: every reader goes through it. Bytes that do not
/// decode fail with an [`UndecodableManifest`].
pub(crate) fn decode_manifest(name: &str, bytes: &[u8]) -> anyhow::Result<Manifest> {
    match name {
        MANIFEST_V3 => borsh::from_slice::<Manifest>(bytes),
        MANIFEST_V2 | MANIFEST_V1 => borsh::from_slice::<ManifestV2>(bytes).map(Manifest::from),
        _ => anyhow::bail!("{name} is not a manifest name"),
    }
    .with_context(|| UndecodableManifest(name.to_owned()))
}

/// A manifest's bytes were read but are not one: corrupt, or of a layout this
/// version does not know. Typed so that gc can tell it from a failed read.
#[derive(Debug, thiserror::Error)]
#[error("cannot decode {0}")]
pub(crate) struct UndecodableManifest(String);

/// A revision's manifest as it was resolved — read from the durable tier or
/// written by this run — with what only its store entry says about it. Whoever
/// holds one can name every blob of that revision without reading its key
/// again, which another run may have replaced since.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedManifest {
    pub(crate) manifest: Manifest,
    /// The name it is stored under, one of [`MANIFESTS`]: it says how the
    /// blobs it names are named.
    pub(crate) name: &'static str,
    /// When this heph wrote it, in unix milliseconds; `None` for an older
    /// heph's, for one mirrored from a remote, and for one that did not land.
    pub(crate) written_at: Option<i64>,
}

impl ResolvedManifest {
    /// Whether `other` was read from the same write as this one. A rebuild
    /// stores its blobs under fresh names, so no two writes name the same ones;
    /// the times tell apart two that name none.
    fn is_same_write(&self, other: &Self) -> bool {
        let (mine, theirs) = (&self.manifest, &other.manifest);
        self.name == other.name
            && self.written_at == other.written_at
            && mine.created_at_nanos == theirs.created_at_nanos
            && (mine.artifacts.iter().map(|a| &a.name)).eq(theirs.artifacts.iter().map(|a| &a.name))
    }
}

impl std::ops::Deref for ResolvedManifest {
    type Target = Manifest;

    fn deref(&self) -> &Manifest {
        &self.manifest
    }
}

/// What [`Engine::cache_locally_with_host_paths`] stored.
pub(crate) struct StoredRevision {
    /// In the order the artifacts were given.
    pub(crate) artifacts: Vec<CacheArtifact>,
    /// The manifest naming them.
    pub(crate) manifest: Arc<ResolvedManifest>,
    /// The key stores blobs this write's manifest does not name, or did when it
    /// was written: see [`Landed::superseded`].
    pub(crate) superseded: bool,
}

/// What became of a manifest that was queued for a durable revision.
#[derive(Debug)]
pub(crate) struct Landed {
    /// Its write time, `None` when it did not land.
    pub(crate) written_at: Option<i64>,
    /// Blobs may be left under the key that no manifest of it names: an earlier
    /// build's, or this write's own when its manifest did not land.
    pub(crate) superseded: bool,
}

/// The write time a manifest is stored with.
enum WriteTime {
    /// The cache's clock at commit.
    Now,
    /// This one (unix milliseconds), or none at all.
    At(Option<i64>),
}

pub struct SizedReader {
    pub size: u64,
    pub reader: Box<dyn io::Read>,
    /// Set when `reader` is already backed by an in-memory buffer. Lets a
    /// caching layer skip the drain step and store the buffer directly.
    pub bytes: Option<Arc<[u8]>>,
}

/// Streaming iterator of target address keys. Boxed and `Send` so it can be held
/// across `.await` points by GC; `'static` because backends stream from an owned
/// connection/snapshot, not a borrow of the cache.
pub type TargetStream = Box<dyn Iterator<Item = anyhow::Result<String>> + Send>;

/// Resolves once a queued-but-uncommitted cache write has landed.
///
/// Only a backend with a write-behind queue produces one. The sqlite backend's
/// `writer` *queues* onto a single writer thread rather than committing, so a key
/// written moments ago is not yet readable, and `exists`/`reader` cover the gap by
/// parking the calling thread on an untimed condvar. That is the right thing on an
/// OS thread and ruinous on a tokio worker: `n` concurrent readers park `n`
/// workers on one batch commit, and the reactor, the timer wheel, every in-flight
/// remote transfer and the TUI stop with them — nothing deadlocked, the build
/// merely looks hung. Awaiting this suspends the *task* and leaves the worker
/// polling.
pub struct PendingWrite(Pin<Box<dyn Future<Output = ()> + Send>>);

impl PendingWrite {
    /// Wrap a backend's completion future. Boxed because the trait is used as
    /// `dyn LocalCache`; the allocation is only paid on the rare path where a
    /// write to the probed key is actually in flight.
    pub fn new(fut: impl Future<Output = ()> + Send + 'static) -> Self {
        Self(Box::pin(fut))
    }
}

impl Future for PendingWrite {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<()> {
        self.0.as_mut().poll(cx)
    }
}

impl fmt::Debug for PendingWrite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PendingWrite(..)")
    }
}

/// How many times [`Engine::exists_local`] will wait out a queued write for one
/// key before answering from committed state.
///
/// Enough for a key genuinely rewritten while it is being probed; far below what a
/// misbehaving backend would need to burn a worker on a ready-`Queued` spin.
const MAX_QUEUE_WAITS: usize = 8;

/// The answer to a presence check that refuses to wait for anything.
#[derive(Debug)]
pub enum Existence {
    /// Answered from the committed state of the cache.
    Committed(bool),
    /// A write to this key is queued but not committed, so there is no settled
    /// answer yet. Wait on the handle — `.await` from a task, and see
    /// [`PendingWrite`] for why that matters — then ask again.
    Queued(PendingWrite),
}

/// What [`LocalCache::read_stamped`] reads: an entry's bytes and its write
/// time, from one write.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StampedEntry {
    pub bytes: Vec<u8>,
    /// Unix milliseconds; `None` when the entry has no write time.
    pub written_at: Option<i64>,
}

/// [`LocalCache::read_stamped`]'s default: the bytes through `reader`, and no
/// write time.
pub(crate) fn read_unstamped<C: LocalCache + ?Sized>(
    cache: &C,
    addr: &Addr,
    hashin: &str,
    name: &str,
) -> anyhow::Result<Option<StampedEntry>> {
    let sized = match cache.reader(addr, hashin, name) {
        Ok(s) => s,
        Err(e) if e.is::<NotFoundError>() => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("read {name} for {addr} {hashin}")),
    };
    let bytes = match sized.bytes {
        Some(bytes) => bytes.to_vec(),
        None => {
            let mut buf = Vec::with_capacity(usize::try_from(sized.size).unwrap_or(0));
            sized
                .reader
                .take(sized.size)
                .read_to_end(&mut buf)
                .with_context(|| format!("read {name} for {addr} {hashin}"))?;
            buf
        }
    };
    Ok(Some(StampedEntry {
        bytes,
        written_at: None,
    }))
}

/// A cache-entry writer. The entry becomes durable only on [`commit`](Self::commit);
/// dropping without commit discards everything written. This is what keeps a
/// mid-stream failure or an abandoned attempt from ever surfacing as (or
/// replacing!) a readable entry: `hcore::blocking` jobs run to completion even
/// when their awaiting future is dropped, so "the caller stopped" must never
/// imply "the bytes landed".
pub trait EntryWriter: io::Write + Send {
    /// Make the entry durable. Consumes the writer; errors are the write's.
    fn commit(self: Box<Self>) -> anyhow::Result<()>;
}

pub trait LocalCache: Send + Sync {
    fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<SizedReader>;
    /// The bytes of a small entry, for a thread that must not wait for anything but the disk: no
    /// queued write, no permit, no connection that is in use. `None`, also for a failure: ask
    /// [`reader`](Self::reader), which may wait. A decorator forwards it.
    fn read_now(&self, _addr: &Addr, _hashin: &str, _name: &str) -> Option<Arc<[u8]>> {
        None
    }
    fn writer(&self, addr: &Addr, hashin: &str, name: &str)
    -> anyhow::Result<Box<dyn EntryWriter>>;
    /// [`writer`](Self::writer), recording `written_at` (unix milliseconds) as
    /// the entry's write time instead of the clock's now, or no write time at
    /// all for `None`. [`writer`](Self::writer) stamps now: this is for an
    /// entry whose content is older than its write — a copy keeps its
    /// source's age (the in_place fixpoint), a remote fill has none (D27).
    ///
    /// The default is [`writer`](Self::writer), right for a backend that
    /// records no write time at all. A decorator forwards it.
    fn writer_at(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
        _written_at: Option<i64>,
    ) -> anyhow::Result<Box<dyn EntryWriter>> {
        self.writer(addr, hashin, name)
    }
    /// The entry's bytes and when this heph wrote it (unix milliseconds),
    /// read together from the durable tier once any queued write of it has
    /// landed: one read, so the pair always comes from one write. What
    /// `max_age_local` judges a manifest by (D27). `Ok(None)` when absent; a
    /// `written_at` of `None` when the entry has no write time (an older heph
    /// or a remote fill wrote it).
    ///
    /// Meant for manifest-sized entries: the bytes are read whole. A memory
    /// tier never answers it — its copy may be of another write than the
    /// durable tier's stamp.
    ///
    /// The default reads [`reader`](Self::reader) with no write time — expired,
    /// the safe direction for a backend that records none. A decorator
    /// forwards it to the layer that holds manifests.
    fn read_stamped(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> anyhow::Result<Option<StampedEntry>> {
        read_unstamped(self, addr, hashin, name)
    }
    fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool>;
    /// [`exists`](Self::exists) asked of the durable tier alone. A memory tier
    /// can go on answering for a blob another process deleted, and evict it
    /// before the read that relied on the answer.
    ///
    /// The default is right for a backend with no memory tier above it. A
    /// decorator forwards it to the layer it wraps.
    fn exists_durable(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
        self.exists(addr, hashin, name)
    }
    /// [`exists`](Self::exists), minus the wait on the backend's write-behind
    /// queue — it reports the queue instead of blocking on it, so it is safe to
    /// call from a tokio worker. [`Engine::exists_local`] is the async wrapper
    /// that drives it to an answer.
    ///
    /// **Required, deliberately.** A default of
    /// `Ok(Existence::Committed(self.exists(..)?))` is correct only for a backend
    /// that commits inline, and wrong in the worst way for one that queues: it
    /// silently reinstates the worker-parking this method exists to remove, with
    /// nothing to see. A decorator that forwards `exists` and forgets this would
    /// inherit that default and re-park the runtime. Making it required means the
    /// compiler asks every impl — including test doubles — which one it is.
    ///
    /// An inline backend answers `Ok(Existence::Committed(self.exists(..)?))`
    /// explicitly; a decorator forwards to the layer that owns the queue.
    fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<Existence>;
    /// [`exists`](Self::exists) answered from the *committed* state alone, with
    /// no regard for the write-behind queue and no wait on it.
    ///
    /// The answer [`existence`](Self::existence) gives as
    /// `Existence::Committed`, available on its own. [`Engine::exists_local`]
    /// needs it for the one case `existence` cannot serve: having spent its
    /// retry budget on a key that keeps reporting `Queued`, it has to answer
    /// *something*, and the only non-waiting answer is the committed one.
    /// Falling back to `exists` there re-parked the caller on the very condvar
    /// the loop exists to avoid.
    ///
    /// **Required, for the same reason as `existence`.** A default of
    /// `self.exists(..)` is right for a backend that commits inline and silently
    /// reinstates the park for one that queues. A decorator must mirror its own
    /// `exists` — including any tier-local short-circuit, since an entry this
    /// layer can serve is committed as far as any caller is concerned — rather
    /// than delegate blind.
    fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool>;
    /// The bytes the blob for `(addr, hashin, name)` occupies at rest, which for
    /// an encoded blob is the compressed size, not the manifest's decoded
    /// `size`. `None` when the blob is absent. What `heph clean`/`gc` report as
    /// freed.
    ///
    /// The default opens a [`reader`](Self::reader) for its `size`, which is
    /// right for a backend whose reader is cheap to open and drop. A backend
    /// whose reader starts work (the sqlite one spawns a copy for a large blob)
    /// overrides it, and a decorator forwards it to the layer that holds the
    /// bytes.
    fn stored_size(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<Option<u64>> {
        match self.reader(addr, hashin, name) {
            Ok(r) => Ok(Some(r.size)),
            Err(e) if e.is::<NotFoundError>() => Ok(None),
            Err(e) => Err(e),
        }
    }
    fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<()>;
    /// [`delete`](Self::delete) every one of `names` in `(addr, hashin)`, in
    /// order; every delete has landed when this returns `Ok`, and an `Err` says
    /// at least one has not.
    ///
    /// The default deletes one at a time. A backend whose delete waits on a
    /// commit (the sqlite one) overrides it to queue them all and then wait on
    /// all, so a revision's artifacts cost one commit rather than one each, and
    /// a decorator forwards it.
    fn delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> anyhow::Result<()> {
        for name in names {
            self.delete(addr, hashin, name)?;
        }
        Ok(())
    }
    /// [`delete_all`](Self::delete_all) without waiting for a commit: a later
    /// call of this process that names one of `names` still sees the delete,
    /// another process sees it once it lands. For a caller that must let go of
    /// one of its locks before it waits. One that keeps no lock on the revision
    /// until the delete has landed lets another process find the entry first.
    /// Nothing reports a queued delete that did not commit: list the revision
    /// once the queue has drained to know.
    ///
    /// The default waits. A backend with a write queue overrides it, and a
    /// decorator forwards it.
    fn queue_delete_all(&self, addr: &Addr, hashin: &str, names: &[&str]) -> anyhow::Result<()> {
        self.delete_all(addr, hashin, names)
    }
    /// Stream the distinct target address keys (`Addr::format()`, parseable via
    /// `htaddr::parse_addr`) present in the cache. Streamed rather than collected
    /// because the target count can be very large; GC processes one at a time so
    /// the full set never has to live in memory. Defaults to empty so
    /// lightweight/test backends need not implement it.
    fn list_targets(&self) -> anyhow::Result<TargetStream> {
        Ok(Box::new(std::iter::empty()))
    }
    /// The distinct cache revisions (input hashes) for a single target. Bounded
    /// per target, so returning a `Vec` is fine. Defaults to empty.
    fn list_target_entries(&self, _addr: &Addr) -> anyhow::Result<Vec<String>> {
        Ok(Vec::new())
    }
    /// Every entry `(addr, hashin)` holds, blobs and manifests alike, once
    /// each, in no particular order: what gc deletes. It names what no manifest
    /// does — the blobs of a rebuild that replaced or never wrote one.
    ///
    /// Writes of the revision this process queued are waited out first, so it
    /// may park the thread, like [`delete`](Self::delete).
    ///
    /// **Required, deliberately.** An empty default would make a decorator that
    /// forgets to forward it a cache gc frees nothing from, silently.
    fn list_entry_names(&self, addr: &Addr, hashin: &str) -> anyhow::Result<Vec<String>>;
    /// Returns a seekable reader when the cache backend supports `O(1)`
    /// pread (sqlite blob, on-disk file). Defaults to `Ok(None)` so backends
    /// can opt in. Used by the FUSE sandbox path to index and read tar
    /// artifacts without copying their bytes to disk first.
    fn seekable_reader(
        &self,
        _addr: &Addr,
        _hashin: &str,
        _name: &str,
    ) -> anyhow::Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        Ok(None)
    }
    /// The on-disk path of a cached artifact when the backend is a real
    /// filesystem (so an in-process consumer can open it directly). `None` for
    /// non-file backends. Defaults to `None`.
    fn file_path(&self, _addr: &Addr, _hashin: &str, _name: &str) -> Option<std::path::PathBuf> {
        None
    }
    /// Take `src` whole as the blob for `(addr, hashin, name)`, by moving the
    /// file rather than reading it.
    ///
    /// `Ok(true)`: the blob is committed and `src` no longer exists. `Ok(false)`:
    /// the backend declined and `src` is untouched — the caller streams it
    /// through [`writer`](Self::writer) as it always did. Only a caller that owns
    /// `src` outright may offer it (see
    /// [`ContentPath::owned`](crate::engine::driver::outputartifact::ContentPath::owned)).
    ///
    /// **Defaults to declining, deliberately** — the opposite of
    /// [`existence`](Self::existence). Declining costs a copy and nothing else,
    /// so a backend that never overrides this is correct, just as fast as before,
    /// and a decorator that forwards `writer` without forwarding this is
    /// pessimal rather than wrong. Only a backend storing blobs as plain files
    /// has anything to accept with, and even then only when `src` is on the same
    /// filesystem — a cross-device rename is precisely what it declines on.
    fn adopt_file(
        &self,
        _addr: &Addr,
        _hashin: &str,
        _name: &str,
        _src: &std::path::Path,
    ) -> anyhow::Result<bool> {
        Ok(false)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("not found")]
pub struct NotFoundError;

/// Name of a revision's manifest blob.
///
/// The manifest records a revision's *identity* — its target, `hashin`, and every
/// artifact's `hashout`/size/type — not which of its blobs are resident. A
/// revision written by [`cache_locally`](Engine::cache_locally) does have all of
/// them (blobs first, manifest last); one mirrored from a remote
/// ([`probe_remote_revision`](Engine::probe_remote_revision)) may start with none
/// of them, and materializes per caller. Read paths therefore check residency
/// explicitly — see [`missing_local_blobs`](Engine::missing_local_blobs).
///
/// Every revision this version writes uses [`MANIFEST_CURRENT`]. A v1 manifest
/// was written by a heph that stores every blob raw, and a v2 one by a heph
/// that encodes blobs but records no host paths; both are still read (so an
/// upgrade keeps the local cache warm) and still collected by GC, but never
/// written.
pub(crate) const MANIFEST_V1: &str = "manifest-v1.borsh";

/// Name of the manifest of a revision whose blobs may be encoded (see
/// [`cache_codec`](crate::engine::cache_codec)). Each artifact's `encoding`
/// says how its blob is stored. A heph that predates encoding never reads this
/// name, which is what keeps it from reading zstd bytes as a tar.
pub(crate) const MANIFEST_V2: &str = "manifest-v2.borsh";

/// `Manifest::version` of a [`MANIFEST_V2`] manifest. Informational: the name,
/// not this string, is what readers branch on.
#[cfg(test)]
pub(crate) const MANIFEST_V2_VERSION: &str = "2.0.0";

/// Name of the manifest of a revision that records the host paths its outputs
/// name ([`Manifest::host_paths`]). Its blobs have their own names
/// ([`cache_codec::V3_PREFIX`]), never a v2 one, so an older heph rewriting the
/// same key cannot change the bytes behind a v3 `hashout`; and each write names
/// them anew ([`cache_codec::Generation`]), so neither can this one.
pub(crate) const MANIFEST_V3: &str = "manifest-v3.borsh";

/// `Manifest::version` of a [`MANIFEST_V3`] manifest. Informational, like
/// [`MANIFEST_V2_VERSION`].
pub(crate) const MANIFEST_V3_VERSION: &str = "3.0.0";

/// The manifest name every revision this version writes has: what a writer
/// writes, and what a barrier waits for after a write.
pub(crate) const MANIFEST_CURRENT: &str = MANIFEST_V3;

/// Every manifest name a revision can have, newest first: the read order.
pub(crate) const MANIFESTS: [&str; 3] = [MANIFEST_V3, MANIFEST_V2, MANIFEST_V1];

/// What [`Engine::probe_manifest_blocking`] needs to age an entry: the
/// target's `max_age_local`, and the root request's start it is measured to.
#[derive(Debug, Clone, Copy)]
pub(crate) struct MaxAgeProbe {
    pub max_age: hplugin::driver::MaxAgeLocal,
    pub request_start_ms: i64,
}

/// The durable cache's sqlite database under a heph `home`.
pub(crate) fn cache_db_path(home: &std::path::Path) -> std::path::PathBuf {
    home.join("cache").join("cache.db")
}

/// The durable cache's directory of spilled blobs under a heph `home`.
pub(crate) fn cache_blobs_dir(home: &std::path::Path) -> std::path::PathBuf {
    home.join("cache").join("blobs")
}

/// Whether `name` is a manifest rather than an artifact blob.
pub(crate) fn is_manifest_name(name: &str) -> bool {
    MANIFESTS.contains(&name)
}

/// Whether `name` is a manifest of a version this one does not know. Every
/// manifest is a `manifest-*`, and no blob is: a blob name starts with its
/// artifact type or with [`cache_codec::V3_PREFIX`].
pub(crate) fn is_unknown_manifest_name(name: &str) -> bool {
    name.starts_with("manifest-") && !is_manifest_name(name)
}

/// The key of a `tmp` revision of `hashin`: unique, so never a cache hit.
fn tmp_revision_key(hashin: &str, nanos: u128) -> String {
    format!("{hashin}_{nanos}")
}

/// Whether `key` is a [`tmp_revision_key`] rather than an input hash, which has
/// no `_`.
pub(crate) fn is_tmp_revision_key(key: &str) -> bool {
    key.rsplit_once('_')
        .is_some_and(|(_, nanos)| !nanos.is_empty() && nanos.bytes().all(|b| b.is_ascii_digit()))
}

#[derive(Clone)]
pub struct CacheArtifact {
    pub addr: Addr,
    pub hashin: String,
    pub name: String,
    pub cache: Arc<dyn LocalCache>,
    /// How the blob is stored. Reads decode it, the seekable reader through
    /// the seek table of the zstd seekable format; an encoded blob has no file
    /// path, since the file would not hold the decoded bytes.
    pub encoding: ManifestArtifactEncoding,
    pub content_type: hartifactcontent::Type,
    pub hashout: String,
    pub group: String,
    pub r#type: ManifestArtifactType,
    /// Decoded byte size from the manifest (what the artifact reads back as,
    /// not what its blob occupies at rest). Used by the engine auto-mode
    /// router to size FUSE vs unpack-copy decisions cheaply.
    pub size: u64,
}

impl CacheArtifact {
    /// The artifact a manifest entry of revision `(addr, hashin)` names, read
    /// through `cache`.
    pub(crate) fn from_manifest(
        addr: &Addr,
        hashin: &str,
        artifact: &ManifestArtifact,
        cache: Arc<dyn LocalCache>,
    ) -> Self {
        Self {
            addr: addr.clone(),
            hashin: hashin.to_string(),
            name: artifact.name.clone(),
            cache,
            encoding: artifact.encoding.clone(),
            content_type: match artifact.content_type {
                ManifestArtifactContentType::Tar => hartifactcontent::Type::Tar,
                ManifestArtifactContentType::Cpio => hartifactcontent::Type::Cpio,
            },
            r#type: artifact.r#type.clone(),
            hashout: artifact.hashout.clone(),
            group: artifact.group.clone(),
            size: artifact.size,
        }
    }
}

impl hartifactcontent::Content for CacheArtifact {
    fn reader(&self) -> anyhow::Result<Box<dyn io::Read>> {
        let stored = self
            .cache
            .reader(&self.addr, &self.hashin, &self.name)?
            .reader;
        cache_codec::decode_reader(stored, &self.encoding)
            .with_context(|| format!("decode cached artifact {} of {}", self.name, self.addr))
    }

    fn ready_reader(&self) -> Option<Box<dyn io::Read>> {
        let stored = self.cache.read_now(&self.addr, &self.hashin, &self.name)?;
        cache_codec::decode_reader(Box::new(io::Cursor::new(stored)), &self.encoding).ok()
    }

    fn walk(
        &self,
    ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<hartifactcontent::WalkEntry>> + '_>>
    {
        Ok(match &self.content_type {
            hartifactcontent::Type::Tar => Box::new(hcore::hartifactcontent::tar::TarWalker::new(
                self.reader()?,
            )?),
            #[expect(clippy::unimplemented, reason = "cpio format is not yet implemented")]
            hartifactcontent::Type::Cpio => unimplemented!("cpio is not implemented"),
        })
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.hashout.clone())
    }

    /// This entry, by revision key and hashout. For an uncached revision the
    /// key is the `{hashin}_{nanos}` one, and its bytes may still be only in
    /// the tmp tier's memory: see [`super::local_cache_tmp::LocalCacheTmp::persist_revision`].
    fn origin(&self) -> Option<hartifactcontent::Origin> {
        Some(hartifactcontent::Origin::Cache {
            addr: self.addr.format(),
            revision: self.hashin.clone(),
            hashout: self.hashout.clone(),
        })
    }

    fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
        match &self.content_type {
            // Header-only: index the tar over the seekable reader (seeks past
            // file data) instead of walking and reading every byte. For a
            // compressed blob that decodes only the frames holding a header;
            // a frame of nothing but file data is skipped. A backend with no
            // seekable reader walks the whole stream.
            hartifactcontent::Type::Tar => match self.seekable_reader()? {
                Some(reader) => {
                    Ok(hcore::hartifactcontent::tar_index::TarIndex::build(reader)?.entry_paths())
                }
                None => self.walk()?.map(|r| r.map(|e| e.path)).collect(),
            },
            // No index for cpio yet — fall back to the walk-based default.
            hartifactcontent::Type::Cpio => self.walk()?.map(|r| r.map(|e| e.path)).collect(),
        }
    }

    fn seekable_reader(
        &self,
    ) -> anyhow::Result<Option<Box<dyn hartifactcontent::ReadSeek + Send>>> {
        let Some(stored) = self
            .cache
            .seekable_reader(&self.addr, &self.hashin, &self.name)?
        else {
            return Ok(None);
        };
        cache_codec::decode_seekable(stored, &self.encoding).with_context(|| {
            format!(
                "open seekable decoder for cached artifact {} of {}",
                self.name, self.addr
            )
        })
    }

    fn byte_size(&self) -> Option<u64> {
        Some(self.size)
    }

    /// The path holds the blob's name, which differs on every write of the
    /// same bytes: a consumer opens it and must not record it (in an output, a
    /// hash, or a stage key).
    fn file_path(&self) -> Option<std::path::PathBuf> {
        if self.encoding != ManifestArtifactEncoding::None {
            return None;
        }
        self.cache.file_path(&self.addr, &self.hashin, &self.name)
    }
}

/// Whether a caller asking for `outputs` reads this revision's support files.
///
/// Support files materialize into a sandbox *alongside* an output group, so a
/// caller that requested none opens none of them — that is the hashout-only path,
/// which reads no bytes at all.
///
/// The exception is a revision with no Output artifact whatsoever: there, an
/// empty `outputs` is not "I want nothing", it is "there was nothing to ask
/// for" (`OutputMatcher::All` over a target that declares no output group
/// resolves to the same empty vec). Its support files are the only thing it
/// has, so they stay needed — a runtime dep on such a target still gets them
/// staged.
///
/// The rule itself is [`support_files_needed_for`], so the cached read path and
/// the freshly-executed path in `build_eresult` cannot drift apart — a caller
/// must be handed the same support files whether the target hit or built.
fn support_files_needed(manifest: &Manifest, outputs: &[String]) -> bool {
    let has_output = manifest
        .artifacts
        .iter()
        .any(|a| a.r#type == ManifestArtifactType::Output);
    support_files_needed_for(has_output, outputs)
}

/// [`support_files_needed`] over an artifact set that is not a manifest —
/// `has_output_artifact` is "does this revision have any Output at all".
pub(crate) fn support_files_needed_for(has_output_artifact: bool, outputs: &[String]) -> bool {
    !outputs.is_empty() || !has_output_artifact
}

/// Whether one manifest artifact is a blob a caller asking for `outputs` will
/// actually read — the single predicate behind [`Engine::needed_artifacts`] and
/// the per-artifact gate in [`Engine::artifacts_from_manifest`], so residency is
/// never decided against a different set than the one that gets read.
///
/// `support_needed` comes from [`support_files_needed`]; it is passed in rather
/// than recomputed so a per-artifact loop stays linear.
fn artifact_is_needed(a: &ManifestArtifact, outputs: &[String], support_needed: bool) -> bool {
    match a.r#type {
        ManifestArtifactType::Output => outputs.contains(&a.group),
        ManifestArtifactType::SupportFile => support_needed,
        ManifestArtifactType::Log => false,
    }
}

/// Concurrent local pack jobs (tar/copy of one artifact into the cache).
///
/// Same convention as `CODEC_SLOTS` (remote transfer copies) and `PKG_EVAL_SLOTS`
/// (Starlark eval): a class of hundreds-of-ms jobs on the shared, arrival-fair
/// `hcore::blocking` run slots caps itself at the core count so it cannot fill
/// every slot and put the sub-millisecond jobs (warm-hit manifest reads) behind
/// a queue of long ones. Before `cache_locally` fanned artifacts out this class
/// was implicitly bounded at one job per running target; the fan-out multiplies
/// that by artifacts-per-target, so the bound has to be explicit. It also caps
/// concurrent spool memory, which is allocated inside the job.
static LOCAL_PACK_SLOTS: std::sync::LazyLock<tokio::sync::Semaphore> =
    std::sync::LazyLock::new(|| tokio::sync::Semaphore::new(local_pack_slots()));

fn local_pack_slots() -> usize {
    std::thread::available_parallelism()
        .map(|p| p.get())
        .unwrap_or(8)
}

/// The base of the cache entry name an artifact's blob is stored under, before
/// its encoding's suffix and its write's generation. One place, used by both
/// the write arms and `cache_locally`'s duplicate check, so the two cannot
/// drift.
fn cache_entry_name(artifact: &outputartifact::OutputArtifact) -> String {
    let type_prefix = match artifact.r#type {
        outputartifact::Type::Output => "out",
        outputartifact::Type::Log => "log",
        outputartifact::Type::SupportFile => "support",
    };
    match &artifact.content {
        // Packed on the way in, so the entry carries the container suffix.
        outputartifact::Content::Raw(_)
        | outputartifact::Content::File(_)
        | outputartifact::Content::View(_)
        | outputartifact::Content::InProcess(_) => {
            format!("{}_{}.tar", type_prefix, artifact.name)
        }
        // Already a container on disk; copied verbatim.
        outputartifact::Content::TarPath(_) | outputartifact::Content::CpioPath(_) => {
            format!("{}_{}", type_prefix, artifact.name)
        }
    }
}

/// Write one blob heph packs itself (a raw, file or view artifact) and commit
/// it, returning its decoded size: `fill` writes the packed bytes through a
/// counter that sits above the encoder. `what` names the artifact kind in the
/// commit's error; `fill` carries its own.
fn write_packed(
    writer: Box<dyn EntryWriter>,
    what: &str,
    addr: &Addr,
    name: &str,
    fill: impl FnOnce(&mut CountingWriter<Box<dyn EntryWriter>>) -> anyhow::Result<()>,
) -> anyhow::Result<u64> {
    let mut cw = CountingWriter::new(writer);
    fill(&mut cw)?;
    let size = cw.bytes_written();
    cw.into_inner()
        .commit()
        .with_context(|| format!("commit {what} artifact {addr} {name}"))?;
    Ok(size)
}

/// Store a container (tar/cpio) the driver already wrote to disk, returning its
/// size.
///
/// Packing an output wrote every collected byte once, into a file that is
/// byte-for-byte the blob the cache is about to hold; streaming it in writes them
/// all a second time, on the same filesystem, for the same content. When the
/// producer hands the file over ([`ContentPath::owned`]) and the backend can take
/// it whole, the file *becomes* the blob — one `rename(2)`, no bytes read, and
/// nothing left for the sandbox teardown to delete.
///
/// Both halves are conditional on purpose: a container the producer still owns is
/// copied (it must survive this call), and a backend that declines — sqlite,
/// mem, or an FS store on the other side of an `EXDEV` — is copied into exactly
/// as before. The size is read before either, so it is the file's own size on
/// both paths.
///
/// Which of the two is decided by [`cache_codec::container_encoding`]: a
/// container whose payload is already compressed is stored verbatim (and so
/// can still be adopted); any other is compressed into the writer, which is a
/// copy by construction. With `compress` false (a `tmp` revision) it is stored
/// verbatim without a scan. Returns the decoded size, the encoding, and the
/// entry name the blob landed under, `generation`'s.
#[expect(
    clippy::too_many_arguments,
    reason = "one call per container kind, every argument distinct"
)]
fn store_container(
    cache: &dyn LocalCache,
    addr: &Addr,
    hashin: &str,
    generation: cache_codec::Generation,
    base_name: &str,
    content: &outputartifact::ContentPath,
    content_type: &ManifestArtifactContentType,
    compress: bool,
) -> anyhow::Result<(u64, ManifestArtifactEncoding, String)> {
    let kind = match content_type {
        ManifestArtifactContentType::Tar => "tar",
        ManifestArtifactContentType::Cpio => "cpio",
    };
    let src = std::path::Path::new(&content.path);
    let size = std::fs::metadata(src)
        .with_context(|| format!("stat {kind} artifact {}", content.path))?
        .size();
    let encoding = if compress {
        cache_codec::container_encoding(src, size, content_type)
    } else {
        ManifestArtifactEncoding::None
    };
    let name = generation.entry_name(base_name, &encoding);

    if encoding == ManifestArtifactEncoding::None
        && content.owned
        && cache
            .adopt_file(addr, hashin, &name, src)
            .with_context(|| format!("adopt {kind} artifact {} as {addr} {name}", content.path))?
    {
        return Ok((size, encoding, name));
    }

    let mut f =
        File::open(src).with_context(|| format!("open {kind} artifact {}", content.path))?;
    let mut w = cache_codec::open_writer(cache, addr, hashin, &name, &encoding)?;
    io::copy(&mut f, &mut w)
        .with_context(|| format!("copy {kind} artifact {} into {addr} {name}", content.path))?;
    w.commit()
        .with_context(|| format!("commit {kind} artifact {addr} {name}"))?;
    Ok((size, encoding, name))
}

impl Engine {
    /// Store one artifact of the revision write `generation`.
    async fn cache_artifact_locally(
        &self,
        cache: &Arc<dyn LocalCache>,
        addr: &Addr,
        hashin: &str,
        generation: cache_codec::Generation,
        artifact: outputartifact::OutputArtifact,
        compress: bool,
    ) -> anyhow::Result<(CacheArtifact, ManifestArtifact)> {
        let hashin = hashin.to_string();
        // Waited for in async-land, before queueing — parking a run slot to
        // wait for a run slot is the deadlock. The permit rides *into* the
        // job (released as the job ends) so a caller that stops being polled
        // cannot strand it; same discipline as `PKG_EVAL_SLOTS`.
        let slot = LOCAL_PACK_SLOTS
            .acquire()
            .await
            .context("acquiring a local pack slot")?;
        // Writing a revision tars and copies every output — the heaviest
        // synchronous work in a build, once per target. It goes through
        // `hcore::blocking::run`, never inline: inline parks a runtime worker
        // with the runtime unaware, and enough concurrent writes stop the
        // reactor entirely.
        // The artifact moves into the job: a Raw artifact's bytes go to the
        // packer as they are, never copied.
        hcore::blocking::run(enclose!((cache => local_cache, addr) move || {
            let _slot = slot;
            let base_name = cache_entry_name(&artifact);
            // What heph packs itself is always compressed in a durable
            // revision: its size is unknown until packed, and a tar of small
            // files is mostly padding. A `tmp` revision is read back once, in
            // this process, so compressing it is CPU spent for nothing.
            // Containers decide per file in `store_container`.
            let packed_encoding = if compress {
                ManifestArtifactEncoding::Zstd
            } else {
                ManifestArtifactEncoding::None
            };
            let packed_name = generation.entry_name(&base_name, &packed_encoding);
            let open_writer = |name: &str| -> anyhow::Result<Box<dyn EntryWriter>> {
                cache_codec::open_writer(&*local_cache, &addr, &hashin, name, &packed_encoding)
            };
            let name = &packed_name;

            // `size` is always the decoded size: the counter sits above the
            // encoder.
            let (size, content_type, encoding, name) = match artifact.content {
                outputartifact::Content::Raw(raw) => {
                    let size = write_packed(open_writer(name)?, "raw", &addr, name, |w| {
                        let mut p = hartifactcontent::tar::TarPacker::new();
                        p.create_raw(raw.data, raw.path, raw.x);
                        p.pack(w)
                            .with_context(|| format!("pack raw artifact into {addr} {name}"))
                    })?;
                    (size, ManifestArtifactContentType::Tar, packed_encoding.clone(), packed_name.clone())
                }
                outputartifact::Content::File(file) => {
                    let size = write_packed(open_writer(name)?, "file", &addr, name, |w| {
                        let mut p = hartifactcontent::tar::TarPacker::new();
                        p.create_file(file.source_path.clone(), file.out_path);
                        p.pack(w).with_context(|| {
                            format!(
                                "pack file artifact {} into {addr} {name}",
                                file.source_path
                            )
                        })
                    })?;
                    (size, ManifestArtifactContentType::Tar, packed_encoding.clone(), packed_name.clone())
                }
                // A view normally never arrives here: `is_passthrough` diverts it
                // before the cache write, because its whole point is to own no
                // bytes. It reaches this arm only if a driver returns one from a
                // *cacheable* target, and then the honest thing is to pack it —
                // a cached revision must own durable bytes, and a view's source
                // is free to change or be reclaimed underneath it. That costs a
                // full copy, which is the cost of having asked to cache it.
                outputartifact::Content::View(v) => {
                    let size = write_packed(open_writer(name)?, "view", &addr, name, |w| {
                        let mut r = hartifactcontent::Content::reader(v.view.as_ref())
                            .with_context(|| {
                                format!("open view artifact reader for {addr} {name}")
                            })?;
                        io::copy(&mut r, w).with_context(|| {
                            format!("pack view artifact into {addr} {name}")
                        })?;
                        Ok(())
                    })?;
                    (size, ManifestArtifactContentType::Tar, packed_encoding.clone(), packed_name.clone())
                }
                // Diverted by `is_passthrough` on the uncached path, the only
                // one its producers (the engine's plugin asset targets, never
                // cacheable) take: it is held by the engine, not the cache.
                outputartifact::Content::InProcess(_) => anyhow::bail!(
                    "{addr} {name}: an in-process artifact is never written to the cache; \
                     its target must not be cacheable"
                ),
                outputartifact::Content::TarPath(content) => {
                    let (size, encoding, name) = store_container(
                        &*local_cache,
                        &addr,
                        &hashin,
                        generation,
                        &base_name,
                        &content,
                        &ManifestArtifactContentType::Tar,
                        compress,
                    )?;
                    (size, ManifestArtifactContentType::Tar, encoding, name)
                }
                outputartifact::Content::CpioPath(content) => {
                    let (size, encoding, name) = store_container(
                        &*local_cache,
                        &addr,
                        &hashin,
                        generation,
                        &base_name,
                        &content,
                        &ManifestArtifactContentType::Cpio,
                        compress,
                    )?;
                    (size, ManifestArtifactContentType::Cpio, encoding, name)
                }
            };

            let manifest_artifact = ManifestArtifact {
                hashout: artifact.hashout,
                group: artifact.group,
                name,
                size,
                r#type: ManifestArtifactType::from(&artifact.r#type),
                content_type,
                encoding,
            };
            // The artifact a later hit reads back from this manifest entry, built
            // the same way, so the write and hit paths cannot disagree.
            let cache_artifact =
                CacheArtifact::from_manifest(&addr, &hashin, &manifest_artifact, local_cache);
            anyhow::Ok((cache_artifact, manifest_artifact))
        }))
        .await
    }

    /// [`cache_locally_with_host_paths`](Self::cache_locally_with_host_paths)
    /// for a revision that declares no host paths.
    #[cfg(test)]
    pub async fn cache_locally(
        &self,
        _ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        artifacts: Vec<outputartifact::OutputArtifact>,
        tmp: bool,
    ) -> anyhow::Result<Vec<CacheArtifact>> {
        self.cache_locally_with_host_paths(addr, hashin, artifacts, &[], tmp)
            .await
            .map(|stored| stored.artifacts)
    }

    /// Persist `artifacts` for `addr` under the input hash `hashin`, as a
    /// [`MANIFEST_CURRENT`] revision recording `host_paths`, the host paths its
    /// outputs name.
    ///
    /// Every blob gets a name no other write uses, so a revision already there
    /// stays whole until the manifest replaces it, and its blobs stay readable
    /// after. An error leaves the old revision in place, and at most blobs no
    /// manifest names, which gc deletes.
    pub(crate) async fn cache_locally_with_host_paths(
        &self,
        addr: &Addr,
        hashin: &str,
        artifacts: Vec<outputartifact::OutputArtifact>,
        host_paths: &[hplugin::driver::HostPath],
        tmp: bool,
    ) -> anyhow::Result<StoredRevision> {
        // Two artifacts mapping to one cache entry name used to resolve
        // deterministically (sequential loop — last one won); under the
        // concurrent fan-out the winner would be pool scheduling, i.e. the
        // committed bytes would vary run to run under a manifest that lists
        // both. A colliding name is a driver bug either way — reject it before
        // writing anything.
        {
            let mut seen = std::collections::HashSet::with_capacity(artifacts.len());
            for artifact in &artifacts {
                let name = cache_entry_name(artifact);
                if !seen.insert(name.clone()) {
                    anyhow::bail!(
                        "duplicate cache entry name `{name}` among the artifacts of {addr}: \
                         artifact names must be unique per (type, name) within a target"
                    );
                }
            }
            // Distinct bases already get distinct v2 entry names (see
            // `cache_codec::V2_SUFFIXES`). What is left is the older heph
            // sharing this cache: it stores `b<suffix>` under its bare name,
            // which is the name this version gives `b`.
            if let Some((base, suffixed)) = cache_codec::suffix_collision(&seen) {
                anyhow::bail!(
                    "cache entry names `{base}` and `{suffixed}` among the artifacts of {addr} \
                     collide: this version stores `{base}` as `{suffixed}`, the name an older \
                     heph sharing the cache gives `{suffixed}`. Rename one of the artifacts"
                );
            }
        }

        let key = if tmp {
            let nanos = time::SystemTime::now()
                .duration_since(time::UNIX_EPOCH)
                .expect("Time went backwards")
                .as_nanos();
            tmp_revision_key(hashin, nanos)
        } else {
            hashin.to_string()
        };
        let generation = cache_codec::Generation::fresh();

        // `tmp` (uncacheable/shell) revisions get a unique `{hashin}_{nanos}` key
        // and are never read back across runs, so route them to the mem-only
        // `local_cache_tmp` — small entries stay in memory and skip the SQLite
        // WAL write. `CacheArtifact` carries the cache it was written to, so
        // reads resolve against the same store.
        let tmp_cache: Arc<dyn LocalCache>;
        let cache = if tmp {
            tmp_cache = self.local_cache_tmp.clone();
            &tmp_cache
        } else {
            &self.local_cache
        };

        // All artifacts in flight at once, not one at a time: each write is a
        // whole tar/copy in a blocking job, so a multi-output target was
        // paying its writes back to back while its run slots sat idle. Order is
        // preserved (join over an ordered iterator), so the manifest's artifact
        // list stays equal to the input order regardless of which write finishes
        // first — the manifest must not become a function of pool scheduling.
        //
        // Wait-all, **never fail-fast**: a `hcore::blocking` job runs to
        // completion even when its awaiting future is dropped, so a fail-fast
        // join would return an error while sibling tar jobs are still *reading
        // the sandbox* — racing the sandbox cleanup that execute runs right
        // after cache_locally errors. Driving every write to completion keeps
        // "no artifact job outlives this call" for every *polled-to-completion*
        // call, and reports every failure rather than the first. Dropping this
        // future mid-join still detaches up to a pack-slot's worth of submitted
        // jobs — that is inherent to the pool's run-to-completion contract, and
        // it is safe because an uncommitted `EntryWriter` discards on drop: a
        // detached straggler can neither surface a partial blob nor replace a
        // retry's good one.
        let key_ref = &key;
        let written = crate::engine::fanout::join_all_failable(
            artifacts.into_iter().map(|artifact| async move {
                let name = artifact.name.clone();
                self.cache_artifact_locally(cache, addr, key_ref, generation, artifact, !tmp)
                    .await
                    .with_context(|| format!("cache artifact {name} for {addr}"))
            }),
            false,
        )
        .await?;
        let (res_artifacts, manifest_artifacts): (Vec<_>, Vec<_>) = written.into_iter().unzip();

        let manifest = Manifest {
            version: MANIFEST_V3_VERSION.to_string(),
            target: addr.format(),
            created_at_nanos: Utc::now().timestamp_nanos_opt().unwrap_or(0),
            hashin: hashin.to_string(),
            artifacts: manifest_artifacts,
            host_paths: host_paths.iter().map(|p| p.as_str().to_owned()).collect(),
        };

        // Every blob durable before the manifest is queued. `commit` only
        // *queues* onto the sqlite writer thread, which completes the slots of a
        // batch it failed to commit as well (see `writer_loop`), so waiting out
        // the queue is not enough: each blob is looked up. The names are this
        // write's alone, so nothing older can answer for them. A `tmp` revision
        // is never read back across processes, so it does not wait.
        if !tmp {
            for artifact in &manifest.artifacts {
                anyhow::ensure!(
                    self.exists_local(addr, &key, &artifact.name)
                        .await
                        .with_context(|| {
                            format!("waiting for the cache write of {} to commit", artifact.name)
                        })?,
                    "the local cache did not store {} of {addr}: its write failed \
                     (is the disk full?)",
                    artifact.name
                );
            }
        }

        // Manifest strictly last — it is the revision's commit record, so a
        // reader that finds it finds every artifact it names (same invariant as
        // the remote cache's manifest-last upload). Written inline: it lands in
        // the sqlite cache's spooled writer (a memcpy plus a channel send to the
        // writer thread), so queueing it behind the blocking pool's tar jobs
        // would only delay the moment dependents can read this result.
        let bytes = Self::queue_manifest(&**cache, addr, &key, &manifest, WriteTime::Now)?;

        // Durable before returning: the caller holds this target's locks and
        // releases them right after, and another `heph` cannot see this
        // process's queue. Once the locks are gone it reads the committed state,
        // which would be the revision as it was *before* this write: a second
        // process probes, finds nothing, and rebuilds a revision this one
        // already handed out. The same rule `LocalCache::delete` keeps by
        // parking until its batch commits.
        //
        // Exemption: if this future is dropped mid-wait (cancellation), the
        // caller's locks go with it while the manifest is still queued, and it
        // lands later when the cache flushes on drop. It names only blobs that
        // had landed. A cleanup in between may have deleted them, as no manifest
        // named them yet: whoever reads it then pulls or rebuilds them.
        let landed = if tmp {
            Landed {
                written_at: None,
                superseded: false,
            }
        } else {
            self.manifest_landed(addr, &key, bytes, &manifest).await?
        };

        // Remote push happens on a background task driven from the execute path
        // (see `Engine::spawn_remote_upload`), not here — it must not block the
        // build's critical path on the network.
        Ok(StoredRevision {
            artifacts: res_artifacts,
            manifest: Arc::new(ResolvedManifest {
                manifest,
                name: MANIFEST_CURRENT,
                written_at: landed.written_at,
            }),
            superseded: landed.superseded,
        })
    }

    /// Queue `manifest` as the current one of `(addr, key)` and return its
    /// bytes, which the caller confirms landed before it lets go of the
    /// target's gateway: a manifest still queued then can replace a newer
    /// rebuild's.
    fn queue_manifest(
        cache: &dyn LocalCache,
        addr: &Addr,
        key: &str,
        manifest: &Manifest,
        write_time: WriteTime,
    ) -> anyhow::Result<Vec<u8>> {
        let bytes = borsh::to_vec(manifest)
            .with_context(|| format!("encode the manifest for {addr} {key}"))?;
        let mut writer = match write_time {
            WriteTime::Now => cache.writer(addr, key, MANIFEST_CURRENT),
            WriteTime::At(at) => cache.writer_at(addr, key, MANIFEST_CURRENT, at),
        }
        .with_context(|| format!("open manifest writer for {addr} {key}"))?;
        io::Write::write_all(&mut writer, &bytes)
            .with_context(|| format!("write manifest for {addr} {key}"))?;
        writer
            .commit()
            .with_context(|| format!("commit manifest for {addr} {key}"))?;
        Ok(bytes)
    }

    /// Store a manifest mirrored from a remote cache, and say whether it
    /// landed. Call it under `addr`'s gateway.
    ///
    /// Unstamped: the entry was not built here, so it has no local age
    /// (`max_age_local` reads it as expired, D27).
    pub(crate) async fn commit_mirrored_manifest(
        &self,
        addr: &Addr,
        key: &str,
        manifest: &Manifest,
    ) -> anyhow::Result<bool> {
        let bytes =
            Self::queue_manifest(&*self.local_cache, addr, key, manifest, WriteTime::At(None))?;
        self.exists_local(addr, key, MANIFEST_CURRENT)
            .await
            .with_context(|| format!("waiting for the mirrored manifest of {addr} to commit"))?;
        let (cache, a, k) = (self.local_cache.clone(), addr.clone(), key.to_owned());
        hcore::blocking::run(move || Self::read_back_manifest(&*cache, &a, &k, &bytes))
            .await
            .map(|entry| entry.is_some())
    }

    /// The stored manifest of `(addr, key)` if it is `bytes`, `None` (logged)
    /// when that write did not land.
    fn read_back_manifest(
        cache: &dyn LocalCache,
        addr: &Addr,
        key: &str,
        bytes: &[u8],
    ) -> anyhow::Result<Option<StampedEntry>> {
        let entry = cache
            .read_stamped(addr, key, MANIFEST_CURRENT)
            .with_context(|| format!("reading back the manifest of {addr} {key}"))?
            .filter(|e| e.bytes == bytes);
        if entry.is_none() {
            // The writer thread dropped the batch (it logs why).
            tracing::warn!(
                %addr, hashin = key,
                "cache write did not land; the revision is not cached"
            );
        }
        Ok(entry)
    }

    /// Wait until `manifest`, just queued as `bytes` for `(addr, key)`, is the
    /// durable one.
    ///
    /// Compared whole, because a failed write leaves the manifest of the
    /// revision it meant to replace, which would answer an existence probe. The
    /// failure is logged, not returned: this write's blobs have landed and
    /// serve this run, and the key still holds a whole older revision or none,
    /// so a later run hits that or rebuilds.
    async fn manifest_landed(
        &self,
        addr: &Addr,
        key: &str,
        bytes: Vec<u8>,
        manifest: &Manifest,
    ) -> anyhow::Result<Landed> {
        // Suspends on the write queue, so the blocking read below does not park
        // a pool thread on it.
        self.exists_local(addr, key, MANIFEST_CURRENT)
            .await
            .with_context(|| format!("waiting for the cache write of {addr} to commit"))?;
        let (cache, a, k) = (self.local_cache.clone(), addr.clone(), key.to_owned());
        let blobs = manifest.artifacts.len();
        hcore::blocking::run(move || Self::manifest_landed_blocking(&*cache, &a, &k, &bytes, blobs))
            .await
    }

    /// [`manifest_landed`](Self::manifest_landed) for a blocking job: parks the
    /// thread on the cache's write queue. `blobs` is how many the manifest names.
    fn manifest_landed_blocking(
        cache: &dyn LocalCache,
        addr: &Addr,
        key: &str,
        bytes: &[u8],
        blobs: usize,
    ) -> anyhow::Result<Landed> {
        let Some(entry) = Self::read_back_manifest(cache, addr, key, bytes)? else {
            return Ok(Landed {
                written_at: None,
                superseded: true,
            });
        };
        // Its blobs and itself are the whole revision, unless something was
        // there before. A failed listing only leaves that to `heph gc`.
        let superseded = match cache.list_entry_names(addr, key) {
            Ok(names) => names.len() > blobs.saturating_add(1),
            Err(e) => {
                tracing::debug!(%addr, hashin = key, error = %format!("{e:#}"), "listing a stored revision");
                false
            }
        };
        Ok(Landed {
            written_at: entry.written_at,
            superseded,
        })
    }

    /// The `Log` artifact of the local cache entry for `addr` at `hashin`, as a
    /// readable artifact. `None` when there is no entry, or it keeps no log.
    #[cfg(any(test, feature = "test-support"))]
    pub fn cached_log(
        &self,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<Arc<dyn hartifactcontent::Content>>> {
        let Some(manifest) = self.read_manifest(addr, hashin)? else {
            return Ok(None);
        };
        Ok(manifest
            .artifacts
            .iter()
            .find(|a| matches!(a.r#type, ManifestArtifactType::Log))
            .map(|a| -> Arc<dyn hartifactcontent::Content> {
                Arc::new(CacheArtifact::from_manifest(
                    addr,
                    hashin,
                    a,
                    Arc::clone(&self.local_cache),
                ))
            }))
    }

    /// Read and deserialize a group's manifest. `Ok(None)` if it is absent.
    pub(crate) fn read_manifest(
        &self,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<Manifest>> {
        Self::read_manifest_from(&self.local_cache, addr, hashin)
    }

    /// [`read_manifest`](Self::read_manifest) against a cache handle rather than
    /// `&self`, so it can be moved into a blocking job (which must be `'static`
    /// — see [`read_resolved_manifest_blocking`](Self::read_resolved_manifest_blocking)).
    pub(crate) fn read_manifest_from(
        cache: &Arc<dyn LocalCache>,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<Manifest>> {
        Ok(Self::read_newest_manifest(cache, addr, hashin)?.map(|m| m.manifest))
    }

    /// The newest manifest `(addr, hashin)` has, with its name and write time.
    fn read_newest_manifest(
        cache: &Arc<dyn LocalCache>,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<ResolvedManifest>> {
        // Newest first: a revision both an older heph and this one wrote has
        // both manifests, each naming its own blobs, and either is complete.
        for name in MANIFESTS {
            if let Some(m) = Self::read_named_manifest(cache, addr, hashin, name)? {
                return Ok(Some(m));
            }
        }
        Ok(None)
    }

    /// Every manifest `(addr, hashin)` has, newest first. GC needs all of them:
    /// each names blobs the others do not.
    pub(crate) fn read_all_manifests(
        cache: &Arc<dyn LocalCache>,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Vec<ResolvedManifest>> {
        let mut out = Vec::new();
        for name in MANIFESTS {
            out.extend(Self::read_named_manifest(cache, addr, hashin, name)?);
        }
        Ok(out)
    }

    /// The one read behind every manifest read. Through
    /// [`LocalCache::read_stamped`], so always from the durable tier — another
    /// process may have replaced the manifest since this one last read it —
    /// and with the write time of the very bytes it returns.
    fn read_named_manifest(
        cache: &Arc<dyn LocalCache>,
        addr: &Addr,
        hashin: &str,
        name: &'static str,
    ) -> anyhow::Result<Option<ResolvedManifest>> {
        let Some(entry) = cache
            .read_stamped(addr, hashin, name)
            .with_context(|| format!("read {name} for {addr} {hashin}"))?
        else {
            return Ok(None);
        };
        let manifest = decode_manifest(name, &entry.bytes)
            .with_context(|| format!("deserialize manifest for {addr} {hashin}"))?;
        Ok(Some(ResolvedManifest {
            manifest,
            name,
            written_at: entry.written_at,
        }))
    }

    /// [`duplicate_cache_entry`](Self::duplicate_cache_entry) of whatever
    /// revision `src_key` holds. `false` (no-op) when the keys are equal or it
    /// holds none.
    #[cfg(test)]
    pub(crate) fn duplicate_cache_revision(
        &self,
        addr: &Addr,
        src_key: &str,
        dst_key: &str,
    ) -> anyhow::Result<bool> {
        if src_key == dst_key {
            return Ok(false);
        }
        let Some(source) = Self::read_newest_manifest(&self.local_cache, addr, src_key)? else {
            return Ok(false);
        };
        self.duplicate_cache_entry(addr, src_key, dst_key, &source)?;
        Ok(true)
    }

    /// The name a blob of a `manifest_name` revision has in the duplicate
    /// `generation` writes: its own entry name, with the encoding suffix a v1
    /// blob's bare name lacks, under the new generation in place of whatever
    /// told its write apart.
    fn duplicate_blob_name(
        generation: cache_codec::Generation,
        manifest_name: &str,
        artifact: &ManifestArtifact,
    ) -> String {
        match manifest_name {
            MANIFEST_V1 => generation.entry_name(&artifact.name, &artifact.encoding),
            _ => generation.name(cache_codec::logical_entry_name(&artifact.name)),
        }
    }

    /// Register the revision `source` of `src_key` under `dst_key` too: copy
    /// the blobs it names, then write it (rewritten with `hashin = dst_key`) as
    /// a [`MANIFEST_CURRENT`], with the source's host paths. Used by the
    /// in_place fixpoint path to file the revision this run resolved under the
    /// key a subsequent run will compute.
    ///
    /// `source` is what the caller resolved, never `src_key` read again:
    /// another run may have replaced the revision there since, and its output
    /// does not answer a key computed from this run's tree.
    ///
    /// Blob bytes are copied verbatim so the duplicate decodes to the primary;
    /// only the manifest's `hashin` differs so a reader keyed by `dst_key` sees
    /// a consistent revision. Each is a new blob under a new generation: see
    /// [`duplicate_blob_name`](Self::duplicate_blob_name).
    ///
    /// The duplicate keeps the source's `written_at` (none if it has none): it
    /// is the same content, so `max_age_local` ages it from when that content
    /// was written, not from the copy (D27).
    ///
    /// Callers must hold `addr`'s gateway, like every write of a durable
    /// revision, and a read of `src_key`. Parks the thread on the cache's write
    /// queue: call it from a blocking job.
    pub(crate) fn duplicate_cache_entry(
        &self,
        addr: &Addr,
        src_key: &str,
        dst_key: &str,
        source: &ResolvedManifest,
    ) -> anyhow::Result<Landed> {
        let ResolvedManifest {
            manifest,
            name: manifest_name,
            written_at,
        } = source;
        let generation = cache_codec::Generation::fresh();
        let mut copied = Vec::with_capacity(manifest.artifacts.len());
        let mut dup_artifacts = Vec::with_capacity(manifest.artifacts.len());
        for artifact in &manifest.artifacts {
            let dst_name = Self::duplicate_blob_name(generation, manifest_name, artifact);
            let mut reader = match self.local_cache.reader(addr, src_key, &artifact.name) {
                Ok(r) => r.reader,
                // A remote hit's log is fetched only when someone reads it,
                // so its blob may be absent: the duplicate names it as the
                // source does, and whether anyone read a log never changes
                // what a later run finds.
                Err(e)
                    if artifact.r#type == ManifestArtifactType::Log && e.is::<NotFoundError>() =>
                {
                    dup_artifacts.push(ManifestArtifact {
                        name: dst_name,
                        ..artifact.clone()
                    });
                    continue;
                }
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!("open source blob {} for {addr} {src_key}", artifact.name)
                    });
                }
            };
            let mut writer = self
                .local_cache
                .writer(addr, dst_key, &dst_name)
                .with_context(|| format!("open dest blob {dst_name} for {addr} {dst_key}"))?;
            io::copy(&mut reader, &mut writer)
                .with_context(|| format!("copy blob {dst_name} for {addr} into {dst_key}"))?;
            writer
                .commit()
                .with_context(|| format!("commit blob {dst_name} for {addr} into {dst_key}"))?;
            copied.push(dst_name.clone());
            dup_artifacts.push(ManifestArtifact {
                name: dst_name,
                ..artifact.clone()
            });
        }
        // Landed before the manifest is queued, as in
        // `cache_locally_with_host_paths`. After the loop, so the copies share
        // the writer's batches.
        for name in &copied {
            anyhow::ensure!(
                self.local_cache
                    .exists(addr, dst_key, name)
                    .with_context(|| format!("waiting for blob {name} of {addr} {dst_key}"))?,
                "the local cache did not store {name} of {addr} {dst_key}: its write failed"
            );
        }

        // Stamp the duplicate with a freshly-sampled, strictly-newer timestamp.
        // The fixpoint key is the most useful revision for a *subsequent* run
        // (it makes the already-transformed tree hit cache), so it must not be
        // the first thing the post-write history trim (`keep` newest) reclaims:
        // it has to outrank the primary on `created_at_nanos`. The primary is
        // independently protected by the trim, so both survive even at
        // `history = 1`.
        let dup_created = Utc::now()
            .timestamp_nanos_opt()
            .unwrap_or(0)
            .max(manifest.created_at_nanos.saturating_add(1));
        let dup_manifest = Manifest {
            version: MANIFEST_V3_VERSION.to_string(),
            target: manifest.target.clone(),
            hashin: dst_key.to_string(),
            created_at_nanos: dup_created,
            artifacts: dup_artifacts,
            host_paths: manifest.host_paths.clone(),
        };
        let bytes = Self::queue_manifest(
            &*self.local_cache,
            addr,
            dst_key,
            &dup_manifest,
            WriteTime::At(*written_at),
        )?;

        // Durable before the caller lets go of the gateway, for the reason
        // `cache_locally_with_host_paths` gives.
        Self::manifest_landed_blocking(&*self.local_cache, addr, dst_key, &bytes, copied.len())
    }

    /// Async wrapper over the sync [`read_manifest`](Self::read_manifest).
    #[cfg(test)]
    pub(crate) async fn read_manifest_blocking(
        &self,
        _ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<Manifest>> {
        let (local_cache, addr, hashin) =
            (self.local_cache.clone(), addr.clone(), hashin.to_string());
        hcore::blocking::run(move || Self::read_manifest_from(&local_cache, &addr, &hashin)).await
    }

    /// The manifest of `(addr, hashin)`, with what the store entry says about
    /// it, for the result hot path. The backend `reader` + `borsh::from_slice`
    /// is the expensive half of a cache lookup, so its result is stashed and
    /// reused across the presence-probe and the per-caller output read (see
    /// `GuardSlot`).
    ///
    /// Through `hcore::blocking::run` (see `hcore::blocking` for why not
    /// inline): this runs once per target on the hot path, and a backend read
    /// plus a borsh parse is more than a runtime worker should disappear into.
    pub(crate) async fn read_resolved_manifest_blocking(
        &self,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<ResolvedManifest>> {
        let (local_cache, addr, hashin) =
            (self.local_cache.clone(), addr.clone(), hashin.to_string());
        hcore::blocking::run(move || Self::read_newest_manifest(&local_cache, &addr, &hashin)).await
    }

    /// [`read_resolved_manifest_blocking`](Self::read_resolved_manifest_blocking), plus why the
    /// entry may not be served, in the same blocking job (I4): the read that
    /// decides a local hit. A host path it declares is gone; or, for a target
    /// with `max_age`, the manifest's `written_at` is too old for it (D27). An
    /// empty host-path list and no max age cost nothing past the read; host
    /// paths that all exist cost a second read.
    ///
    /// The manifest and its `written_at` come from one durable read, so the age
    /// judged is the one of the manifest served.
    pub(crate) async fn probe_manifest_blocking(
        &self,
        addr: &Addr,
        hashin: &str,
        max_age: Option<MaxAgeProbe>,
    ) -> anyhow::Result<Option<(ResolvedManifest, Option<crate::engine::result::StaleReason>)>>
    {
        use crate::engine::host_paths::Liveness;
        use crate::engine::result::StaleReason;
        let (local_cache, addr, hashin) =
            (self.local_cache.clone(), addr.clone(), hashin.to_string());
        let clock = self.wall_clock.clone();
        hcore::blocking::run(move || {
            let read = || Self::read_newest_manifest(&local_cache, &addr, &hashin);
            let Some(mut manifest) = read()? else {
                return Ok(None);
            };
            loop {
                if let Liveness::Stale { path } =
                    crate::engine::host_paths::liveness(&addr, &manifest.host_paths)?
                {
                    return Ok(Some((manifest, Some(StaleReason::HostPathGone { path }))));
                }
                if manifest.host_paths.is_empty() {
                    break;
                }
                // The paths may be there because a rebuild brought them back
                // since the read. It deleted this manifest before it did, so
                // one still in place was live all along.
                match read()? {
                    None => return Ok(None),
                    Some(now) if now.is_same_write(&manifest) => break,
                    Some(now) => manifest = now,
                }
            }
            if let Some(MaxAgeProbe {
                max_age,
                request_start_ms,
            }) = max_age
                && let Err(expired) = crate::engine::max_age_local::check(
                    manifest.written_at,
                    request_start_ms,
                    clock.now_ms(),
                    max_age,
                )
            {
                return Ok(Some((
                    manifest,
                    Some(StaleReason::MaxAgeLocal { expired, max_age }),
                )));
            }
            Ok(Some((manifest, None)))
        })
        .await
    }

    /// The blobs a caller asking for `outputs` will actually read: its Output
    /// groups plus — **when it asked for at least one group** — every SupportFile
    /// (which travels with the target wherever its outputs are referenced), and
    /// never a Log — logs are written to the cache but no read path surfaces them.
    ///
    /// A caller that requested **no** output group reads nothing at all. It wants
    /// the revision's `hashout`s (to fold into its own `hashin`), which the
    /// manifest already carries; the bytes behind them are never opened. Support
    /// files only ever materialize into a sandbox alongside an output group, so
    /// with no group requested there is no reader for them either. That is the
    /// whole hashout-only path of a cached build — and the reason it moves no
    /// bytes and, on a manifest mirrored from a remote, makes no network call.
    /// Their `ArtifactMeta` is still reported: see
    /// [`artifacts_from_manifest`](Self::artifacts_from_manifest).
    ///
    /// **One exception, and it costs the network call.** An empty `outputs` is
    /// ambiguous: `OutputMatcher::None` and `OutputMatcher::All` over a target
    /// that declares no output group both arrive here as an empty vec, and only
    /// the second still wants its support files staged. [`support_files_needed`]
    /// resolves it from the manifest, erring towards staging — so a hashout-only
    /// resolve of an **output-less target that carries support files** (the
    /// `go_lint_gate` / `go_format_check` shape) still needs those blobs, and
    /// still pays a lookup for them. Threading the caller's intent down here
    /// instead of inferring it would close that; see the PR that introduced this.
    ///
    /// The single definition of "needed", shared by the read path
    /// ([`artifacts_from_manifest`](Self::artifacts_from_manifest)), the residency
    /// check ([`missing_local_blobs`](Self::missing_local_blobs)) and the remote
    /// presence check — so a lazy pull can never be decided against a different
    /// set than the one that will be read.
    pub(crate) fn needed_artifacts<'a>(
        manifest: &'a Manifest,
        outputs: &'a [String],
    ) -> impl Iterator<Item = &'a ManifestArtifact> {
        let support_needed = support_files_needed(manifest, outputs);
        manifest
            .artifacts
            .iter()
            .filter(move |a| artifact_is_needed(a, outputs, support_needed))
    }

    /// Names of the blobs a caller asking for `outputs` needs that are not in the
    /// local cache yet — exactly what has to be pulled from a remote before
    /// [`artifacts_from_manifest`](Self::artifacts_from_manifest) can serve the
    /// read.
    ///
    /// A non-empty result is the normal state of a revision whose manifest came
    /// from a remote: the manifest records the revision's identity and hashouts,
    /// not which of its blobs happen to be resident.
    pub(crate) async fn missing_local_blobs(
        &self,
        _ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        manifest: &Manifest,
        outputs: &[String],
    ) -> anyhow::Result<Vec<String>> {
        // Stays on the calling worker rather than going to `hcore::blocking`: this
        // is a walk of an already-parsed manifest plus one indexed point lookup per
        // needed artifact — no bytes read, no compression — and a `'static` job
        // would force `manifest` and `outputs` to be cloned or re-plumbed as `Arc`s
        // through the whole read path to offload work that barely occupies the
        // worker. That is only defensible because `exists_local` never blocks; the
        // plain `exists` it replaced could park here for a whole batch commit.
        let mut missing = Vec::new();
        for artifact in Self::needed_artifacts(manifest, outputs) {
            if !self
                .exists_local(addr, hashin, &artifact.name)
                .await
                .with_context(|| {
                    format!("probe local blob {} for {addr} {hashin}", artifact.name)
                })?
            {
                missing.push(artifact.name.clone());
            }
        }
        Ok(missing)
    }

    /// [`LocalCache::exists`] for an async caller: the same answer, without ever
    /// waiting on the backend's write-behind queue.
    ///
    /// `exists` covers a queued-but-uncommitted write by blocking until the batch
    /// commits, which is right on an OS thread and wrong on every caller in this
    /// module — see [`PendingWrite`]. Awaiting the slot suspends the task instead.
    ///
    /// "Never waits on the queue" is the exact claim, not "never blocks": the
    /// probe underneath still checks a connection out of the sqlite read pool, and
    /// `r2d2::Pool::get` waits on a condvar when the pool is exhausted. That is
    /// reachable — the pipe-read path and every open `OwnedBlob` (FUSE) hold a
    /// connection — and it is the remaining bound on this call.
    ///
    /// It re-probes rather than answering after one wait because a *new* write to
    /// the key can be queued between the await and the next check. The retries are
    /// capped: an unbounded loop here would spin a worker at full tilt against a
    /// backend that kept handing back a ready [`Existence::Queued`], which is a
    /// worse failure than the park it replaced because nothing would show it. On
    /// exhaustion the committed answer is the right one to return — a reader has no
    /// happens-before against a write still in flight, so "absent" was always a
    /// legitimate answer, and the `warn!` says the backend is behaving oddly.
    ///
    /// That exhaustion answer comes from [`LocalCache::exists_committed`], not
    /// from `exists`. `exists` waits out the queue, so using it here re-parked
    /// the worker in precisely the case the cap exists to prevent, while the
    /// `warn!` claimed the opposite. The case is reachable rather than
    /// hypothetical: every write or delete queued for the key re-arms its
    /// pending slot, so writers of one key that keep queueing (a rewrite that
    /// spills and drops a stale primary copy queues a delete after the earlier
    /// write) can outlast any fixed number of waits.
    pub(crate) async fn exists_local(
        &self,
        addr: &Addr,
        hashin: &str,
        name: &str,
    ) -> anyhow::Result<bool> {
        for _ in 0..MAX_QUEUE_WAITS {
            match self.local_cache.existence(addr, hashin, name)? {
                Existence::Committed(found) => return Ok(found),
                Existence::Queued(pending) => pending.await,
            }
        }
        tracing::warn!(
            %addr,
            hashin,
            name,
            waits = MAX_QUEUE_WAITS,
            "local cache kept reporting a queued write for one key; answering from committed state"
        );
        self.local_cache.exists_committed(addr, hashin, name)
    }

    /// Build this caller's artifact set from an already-parsed `manifest`, gating
    /// the blobs to [`needed_artifacts`](Self::needed_artifacts). Returns `None`
    /// when a required blob is missing — treat as a miss. Splitting this from
    /// [`read_manifest`](Self::read_manifest) lets a confirmed hit reuse the parsed
    /// manifest instead of re-reading + re-deserializing it for each caller.
    ///
    /// The artifacts are only the needed ones — what this caller reads. The
    /// metas, which are *every* Output and SupportFile of the revision, are
    /// not built here but once per revision by [`Manifest::artifacts_meta`]:
    /// they are the target's contribution to its dependents' `hashin`, so they
    /// must depend on the revision alone. Were they narrowed to the requested
    /// groups, what a caller asked for would leak into the cache key — two
    /// dependents of the same revision would compute different keys, and the
    /// hit/miss decision would become an input to itself.
    ///
    /// `residency` says whether the per-blob probe is still needed — see
    /// [`BlobResidency`].
    pub(crate) async fn artifacts_from_manifest(
        &self,
        _ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        manifest: &Manifest,
        outputs: &[String],
        residency: BlobResidency,
    ) -> anyhow::Result<Option<Vec<CacheArtifact>>> {
        let local_cache = &self.local_cache;
        // Stays on the calling worker for the same reason as `missing_local_blobs`:
        // point lookups and struct building over a manifest already in memory, with
        // `exists_local` keeping the probe non-blocking.
        let mut results: Vec<CacheArtifact> = Vec::with_capacity(manifest.artifacts.len());
        let support_needed = support_files_needed(manifest, outputs);

        for artifact in &manifest.artifacts {
            // Outputs and SupportFiles both flow back to dependents — Output
            // populates SRC/list, SupportFile only materializes into the
            // sandbox. Logs and other types are kept in the cache but not
            // surfaced to callers here.
            if !artifact.r#type.reaches_dependents() {
                continue;
            }

            // Only what this caller actually reads is probed and handed back —
            // Outputs gated on the requested groups, SupportFiles gated on
            // there being a requested group at all.
            if !artifact_is_needed(artifact, outputs, support_needed) {
                continue;
            }

            if residency == BlobResidency::Unknown
                && !self
                    .exists_local(addr, hashin, artifact.name.as_ref())
                    .await
                    .with_context(|| {
                        format!("probe local blob {} for {addr} {hashin}", artifact.name)
                    })?
            {
                return Ok(None);
            }

            results.push(CacheArtifact::from_manifest(
                addr,
                hashin,
                artifact,
                local_cache.clone(),
            ));
        }

        Ok(Some(results))
    }

    /// This caller's artifacts of the revision `hashin`, read from its
    /// manifest, and the revision's metas ([`Manifest::artifacts_meta`]).
    #[cfg(test)]
    pub async fn artifacts_from_local_cache(
        &self,
        ctoken: &dyn Cancellable,
        def: &crate::engine::link::LinkedTargetDef,
        hashin: &str,
        outputs: Vec<String>,
    ) -> anyhow::Result<Option<(Vec<CacheArtifact>, Arc<[ArtifactMeta]>)>> {
        let Some(manifest) = self
            .read_manifest_blocking(ctoken, &def.target.addr, hashin)
            .await?
        else {
            return Ok(None);
        };
        let artifacts = self
            .artifacts_from_manifest(
                ctoken,
                &def.target.addr,
                hashin,
                &manifest,
                &outputs,
                // Nothing has established residency for this manifest: it may
                // name blobs a GC has since reclaimed.
                BlobResidency::Unknown,
            )
            .await?;
        Ok(artifacts.map(|artifacts| (artifacts, manifest.artifacts_meta())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::driver::outputartifact;
    use crate::engine::driver::targetdef::{CacheConfig, TargetDef};
    use crate::engine::link::LinkedTargetDef;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htpkg::PkgBuf;
    use std::collections::BTreeMap;

    fn test_engine() -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (engine, dir)
    }

    /// Engine whose durable cache spills to plain files above `threshold` bytes,
    /// so a test can exercise the file-backed route (the only one that can adopt
    /// an artifact file) without writing the 8 MiB the default would need.
    fn test_engine_spilling_at(threshold: u64) -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Engine::new(Config {
            parallelism: None,
            spill_threshold_bytes: threshold,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (engine, dir)
    }

    /// Engine wired to the remote cache at `remote_uri` (a `file://` dir shared
    /// across engines). Returns an `Arc` so the `self: &Arc<Self>` upload helper
    /// can be called.
    fn engine_with_remote(remote_uri: &str) -> (Arc<Engine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Engine::new(Config {
            parallelism: None,
            remote_caches: vec![crate::engine::RemoteCacheDef {
                name: "shared".to_string(),
                uri: remote_uri.to_string(),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            }],
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (Arc::new(engine), dir)
    }

    /// End-to-end: a revision cached by one engine (with its own local cache) is
    /// pushed to a shared remote, then pulled into a *second* engine's local
    /// cache on a miss — proving upload-on-write and download-on-miss, with the
    /// whole revision (manifest + blob) coming from the one remote.
    #[tokio::test]
    async fn remote_cache_round_trips_between_engines() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);

        // Engine A writes a revision locally, then pushes it to the remote
        // (the push the background task performs in production).
        let (engine_a, _a) = engine_with_remote(&remote_uri);
        engine_a
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN1",
                vec![raw_artifact("a", b"shared payload")],
                false,
            )
            .await
            .expect("cache_locally");
        engine_a.upload_to_remote(&addr, "HASHIN1").await;

        // Engine B has a cold local cache: a direct local read misses.
        let (engine_b, _b) = engine_with_remote(&remote_uri);
        assert!(
            engine_b
                .read_manifest_blocking(&ctoken, &addr, "HASHIN1")
                .await
                .expect("read")
                .is_none(),
            "engine B local cache must start cold"
        );

        // Probing the remote mirrors the manifest — and only the manifest.
        let needed = vec!["out".to_string()];
        let (manifest, rev) = engine_b
            .probe_remote_revision(&ctoken, &addr, "HASHIN1", &needed, &[])
            .await
            .expect("probe")
            .expect("remote hit");
        assert_eq!(manifest.artifacts.len(), 1);
        let blob_name = manifest.artifacts[0].name.clone();
        assert!(
            !engine_b
                .local_cache
                .exists(&addr, "HASHIN1", &blob_name)
                .expect("exists"),
            "probing the remote must not download any output blob"
        );

        // Pulling that one blob is what puts bytes in B's local cache.
        let blob = rev.blob(&manifest.artifacts[0]).expect("a remote blob");
        assert!(
            engine_b
                .pull_remote_blobs(&ctoken, &addr, "HASHIN1", &rev, &[blob])
                .await
                .expect("pull"),
            "the blob is served"
        );

        // The blob is now served from B's *local* cache, byte-identical.
        let (arts, _) = engine_b
            .artifacts_from_local_cache(&ctoken, &def, "HASHIN1", vec!["out".to_string()])
            .await
            .expect("read")
            .expect("present locally after download");
        assert_eq!(arts.len(), 1);
        let bytes = drain_reader(
            engine_b
                .local_cache
                .reader(&addr, "HASHIN1", &arts[0].name)
                .expect("local blob")
                .reader,
        );
        assert!(!bytes.is_empty());
    }

    /// After a remote materialization, the per-blob probe in
    /// `artifacts_from_manifest` has nothing left to learn — the same artifact set
    /// was just probed and pulled, `needed_artifacts` being shared by both paths.
    /// Skipping it saves a pooled connection and a point lookup per needed blob on
    /// the hot path of every remote hit.
    ///
    /// Asserted by the shape that separates the two answers: a manifest whose
    /// blob is *not* in the local cache. `Unknown` has to probe and therefore
    /// reports a miss; `Established` cannot be probing, because it serves the
    /// read.
    #[tokio::test]
    async fn established_residency_does_not_re_probe_the_local_cache() {
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let (engine, _dir) = engine_with_remote("file:///dev/null/unused");

        // A manifest that names a blob nobody ever wrote.
        let manifest = Manifest {
            version: "1.0.0".to_string(),
            target: addr.format(),
            created_at_nanos: 0,
            hashin: "HASHRES".to_string(),
            artifacts: vec![ManifestArtifact {
                hashout: "HO".to_string(),
                group: "out".to_string(),
                name: "absent.tar".to_string(),
                size: 1,
                r#type: ManifestArtifactType::Output,
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::None,
            }],
            host_paths: Vec::new(),
        };
        let outputs = vec!["out".to_string()];

        assert!(
            engine
                .artifacts_from_manifest(
                    &ctoken,
                    &addr,
                    "HASHRES",
                    &manifest,
                    &outputs,
                    BlobResidency::Unknown,
                )
                .await
                .expect("read")
                .is_none(),
            "an unprobed manifest whose blob is gone must degrade to a miss"
        );

        let arts = engine
            .artifacts_from_manifest(
                &ctoken,
                &addr,
                "HASHRES",
                &manifest,
                &outputs,
                BlobResidency::Established,
            )
            .await
            .expect("read")
            .expect("established residency must serve without probing");
        assert_eq!(arts.len(), 1, "the artifact set is still built in full");
        assert_eq!(manifest.artifacts_meta().len(), 1);
    }

    /// Every blob of a pushed revision is gzipped into its own temp file first.
    /// A real upload therefore creates N of them, and the only thing that
    /// reclaims them is the `TempBlob` guards travelling in `prepared` — there is
    /// no explicit cleanup left to notice if one of them stops being a guard.
    #[tokio::test]
    async fn a_completed_upload_leaves_no_temp_blobs_behind() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (engine, _dir) = engine_with_remote(&remote_uri);
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHTMP",
                vec![
                    raw_artifact("a", b"first payload"),
                    raw_artifact("b", b"second payload"),
                    raw_artifact("c", b"third payload"),
                ],
                false,
            )
            .await
            .expect("cache_locally");
        engine.upload_to_remote(&addr, "HASHTMP").await;

        let tmp_dir = engine.home.join("cache").join("remote-tmp");
        let leftovers: Vec<_> = std::fs::read_dir(&tmp_dir)
            .expect("the upload must have created the temp dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "blob"))
            .collect();
        assert!(
            leftovers.is_empty(),
            "a completed upload must reclaim every encode temp, found {leftovers:?}"
        );
    }

    /// The background upload bumps the request's `bg_pending` counter and drops
    /// it back to zero once the push finishes — the signal the CLI/TUI shutdown
    /// path waits on so it never exits with an upload in flight. The pushed
    /// revision is then visible to a fresh engine.
    #[tokio::test]
    async fn spawn_remote_upload_tracks_bg_pending_and_lands() {
        use std::sync::atomic::Ordering;

        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (engine, _e) = engine_with_remote(&remote_uri);
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHBG",
                vec![raw_artifact("a", b"bg payload")],
                false,
            )
            .await
            .expect("cache_locally");

        let rs = engine.new_state();
        let bg = rs.bg_pending();
        assert_eq!(bg.load(Ordering::Acquire), 0);
        engine.spawn_remote_upload(&rs, addr.clone(), "HASHBG".to_string());

        // Drains to zero once the detached upload completes.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bg.load(Ordering::Acquire) > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "bg_pending never drained"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }

        // The revision is now on the remote: a cold engine locates it.
        let (engine2, _e2) = engine_with_remote(&remote_uri);
        assert!(
            engine2
                .probe_remote_revision(&ctoken, &addr, "HASHBG", &["out".to_string()], &[])
                .await
                .expect("probe")
                .is_some(),
            "background upload must land on the remote"
        );
    }

    /// The background upload reads the revision under its own read lock: the
    /// build's read lasts only as long as the build's artifacts, so without one
    /// a `clean` or `--force` rebuild elsewhere could delete or replace the
    /// bytes mid-push. Observed as the upload waiting out a held write on the
    /// revision, and landing once it is released.
    #[tokio::test]
    async fn spawn_remote_upload_reads_under_a_read_lock() {
        use std::sync::atomic::Ordering;

        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (engine, _e) = engine_with_remote(&remote_uri);
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHLOCK",
                vec![raw_artifact("a", b"locked payload")],
                false,
            )
            .await
            .expect("cache_locally");

        let write = engine
            .result_lock()
            .try_write(&addr, "HASHLOCK")
            .expect("write lock")
            .expect("nobody reads the revision");
        let rs = engine.new_state();
        let bg = rs.bg_pending();
        engine.spawn_remote_upload(&rs, addr.clone(), "HASHLOCK".to_string());

        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(
            bg.load(Ordering::Acquire),
            1,
            "the upload must wait for the revision's write lock to go"
        );
        let (engine2, _e2) = engine_with_remote(&remote_uri);
        assert!(
            engine2
                .probe_remote_revision(&ctoken, &addr, "HASHLOCK", &["out".to_string()], &[])
                .await
                .expect("probe")
                .is_none(),
            "the upload read the revision while a writer held it"
        );

        drop(write);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while bg.load(Ordering::Acquire) > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "bg_pending never drained"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        assert!(
            engine2
                .probe_remote_revision(&ctoken, &addr, "HASHLOCK", &["out".to_string()], &[])
                .await
                .expect("probe")
                .is_some(),
            "the upload must land once the write is released"
        );
    }

    /// A missing remote entry yields `None` (→ execute), not an error.
    #[tokio::test]
    async fn remote_download_miss_is_none() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let (engine, _d) = engine_with_remote(&remote_uri);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        assert!(
            engine
                .probe_remote_revision(&ctoken, &addr, "NOPE", &["out".to_string()], &[])
                .await
                .expect("probe")
                .is_none()
        );
    }

    /// A revision whose manifest is on the remote but whose blob has been expired
    /// (an independent object-store lifecycle rule can do exactly that) must read
    /// as a **miss**, so the target executes. Accepting the hit on the manifest
    /// alone would strand the build: the pull would fail after the engine already
    /// decided "already built".
    #[tokio::test]
    async fn remote_probe_rejects_a_revision_whose_blob_is_gone() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (engine_a, _a) = engine_with_remote(&remote_uri);
        engine_a
            .cache_locally(
                &ctoken,
                &addr,
                "HASHEVICT",
                vec![raw_artifact("a", b"payload")],
                false,
            )
            .await
            .expect("cache_locally");
        engine_a.upload_to_remote(&addr, "HASHEVICT").await;

        // Expire every blob object, leaving the manifest behind.
        let needed = vec!["out".to_string()];
        let (_, rev) = engine_a
            .probe_remote_revision(&ctoken, &addr, "HASHEVICT", &needed, &[])
            .await
            .expect("probe")
            .expect("remote hit while intact");
        let blob_names: Vec<String> = rev
            .manifest
            .artifacts
            .iter()
            .map(|a| a.name.clone())
            .collect();
        let removed = evict_objects(remote.path(), &blob_names);
        assert!(removed > 0, "test must actually evict a blob");

        let (engine_b, _b) = engine_with_remote(&remote_uri);
        assert!(
            engine_b
                .probe_remote_revision(&ctoken, &addr, "HASHEVICT", &needed, &[])
                .await
                .expect("probe")
                .is_none(),
            "a revision the remote can no longer serve must read as a miss"
        );
    }

    /// Delete every file under `dir` (recursively) whose file name is in `names`.
    /// Mimics an object-store lifecycle rule expiring blobs while leaving the
    /// revision's manifest object in place. Returns how many were removed.
    fn evict_objects(dir: &std::path::Path, names: &[String]) -> usize {
        let mut removed = 0;
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                removed += evict_objects(&path, names);
            } else if let Some(file_name) = path.file_name().and_then(|n| n.to_str())
                && names.iter().any(|n| n == file_name)
            {
                std::fs::remove_file(&path).expect("evict blob");
                removed += 1;
            }
        }
        removed
    }

    /// The artifact writes fan out concurrently, so two properties that were
    /// implicit in the old sequential loop have to be pinned: the manifest's
    /// artifact list keeps the *input* order (not completion order — the
    /// manifest must not become a function of pool scheduling), and every
    /// artifact a manifest names is readable once the manifest is.
    #[tokio::test]
    async fn multi_artifact_revision_keeps_input_order() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        // Enough artifacts to actually overlap on the pool, with sizes varied
        // so completion order differs from input order.
        let artifacts: Vec<_> = (0..16)
            .map(|i| {
                let payload = vec![b'x'; if i % 2 == 0 { 512 * 1024 } else { 8 }];
                raw_artifact(&format!("a{i:02}"), &payload)
            })
            .collect();
        engine
            .cache_locally(&ctoken, &addr, "HASHIN_ORDER", artifacts, false)
            .await
            .expect("cache_locally");

        let manifest = engine
            .read_manifest(&addr, "HASHIN_ORDER")
            .expect("read manifest")
            .expect("manifest present");
        let names: Vec<_> = manifest
            .artifacts
            .iter()
            .map(|a| cache_codec::logical_entry_name(&a.name))
            .collect();
        // Raw artifacts are packed by heph and always compressed.
        let expected: Vec<_> = (0..16).map(|i| format!("out_a{i:02}.tar.zst")).collect();
        assert_eq!(
            names,
            expected.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }

    /// Manifest-last, the strong form: the manifest writer must not even be
    /// *opened* until every artifact's writer has been dropped (write complete).
    /// This is the test that reddens if the manifest write is ever folded into
    /// the artifact fan-out.
    #[tokio::test]
    async fn manifest_opens_only_after_every_artifact_write_completes() {
        let (mut engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        #[derive(Default)]
        struct Log {
            events: std::sync::Mutex<Vec<(String, &'static str)>>,
        }
        let log = Arc::new(Log::default());
        engine.local_cache = Arc::new(
            crate::engine::local_cache_test_double::ForwardingCache::new(Arc::clone(
                &engine.local_cache,
            ))
            .on_writer(enclose!((log) move |_, _, name| {
                log.events.lock().unwrap().push((name.to_string(), "open"));
            }))
            .on_writer_done(enclose!((log) move |_, _, name| {
                log.events.lock().unwrap().push((name.to_string(), "done"));
            })),
        );

        let artifacts: Vec<_> = (0..8)
            .map(|i| raw_artifact(&format!("a{i}"), &vec![b'x'; 256 * 1024]))
            .collect();
        engine
            .cache_locally(&ctoken, &addr, "HASHIN_LAST", artifacts, false)
            .await
            .expect("cache_locally");

        let events = log.events.lock().unwrap();
        let manifest_open = events
            .iter()
            .position(|(name, ev)| name == MANIFEST_CURRENT && *ev == "open")
            .expect("manifest opened");
        let artifact_dones = events
            .iter()
            .enumerate()
            .filter(|(_, (name, ev))| !is_manifest_name(name) && *ev == "done")
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        assert_eq!(artifact_dones.len(), 8, "events: {events:?}");
        assert!(
            artifact_dones.iter().all(|&i| i < manifest_open),
            "manifest opened before an artifact write finished: {events:?}"
        );
    }

    /// Wait-all fan-out: when several artifact writes fail, every failure is
    /// reported — not just the first. The behavior change from the old
    /// stop-at-first loop is deliberate and user-visible, so freeze it.
    #[tokio::test]
    async fn all_failing_artifacts_are_reported() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let missing = |name: &str| outputartifact::OutputArtifact {
            group: "out".to_string(),
            name: name.to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::TarPath(outputartifact::ContentPath::owned(format!(
                "/nonexistent/heph-{name}"
            ))),
            hashout: format!("hashout-{name}"),
        };
        let Err(err) = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_MULTIFAIL",
                vec![
                    missing("first"),
                    raw_artifact("ok", b"fine"),
                    missing("second"),
                ],
                false,
            )
            .await
        else {
            panic!("missing tar paths must fail the write");
        };
        let rendered = format!("{err:#}");
        assert!(rendered.contains("first"), "got: {rendered}");
        assert!(rendered.contains("second"), "got: {rendered}");
    }

    /// The pack cap gates the path to the blocking job: with every slot held,
    /// an artifact write must not reach the cache writer; releasing the slots
    /// lets it through. (Borrows a process-wide semaphore, so it briefly delays
    /// any concurrently-running test that writes to a cache.)
    #[tokio::test]
    async fn artifact_write_waits_for_a_pack_slot() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        // The full capacity, not `available_permits()`: a snapshot of what is
        // free right now races other tests' in-flight writes — one of them
        // returning its permit after the snapshot hands this test's gated write
        // a free slot and flakes the assertion. `acquire_many(capacity)` instead
        // waits for every straggler and then genuinely holds the whole class.
        let held = LOCAL_PACK_SLOTS
            .acquire_many(u32::try_from(local_pack_slots()).unwrap())
            .await
            .expect("hold every pack slot");

        let write = engine.cache_locally(
            &ctoken,
            &addr,
            "HASHIN_SLOT",
            vec![raw_artifact("gated", b"payload")],
            false,
        );
        tokio::pin!(write);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut write)
                .await
                .is_err(),
            "a write must not reach the pool while every pack slot is held",
        );

        drop(held);
        tokio::time::timeout(std::time::Duration::from_secs(30), write)
            .await
            .expect("releasing the slots must let the write through")
            .expect("cache_locally");
    }

    /// A durable write returns only once its revision is committed. The caller
    /// releases the revision's write lock right after, and another `heph`
    /// cannot see this process's write-behind queue — so returning while the
    /// manifest is still queued hands that process the revision as it was
    /// before this write. `crates/e2e`'s
    /// `a_revision_rebuilt_differently_while_unused_is_not_served` is the wrong
    /// build that follows.
    #[tokio::test]
    async fn a_durable_write_returns_only_once_committed() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let hold = engine.hold_local_cache_writes();
        let write = engine.cache_locally(
            &ctoken,
            &addr,
            "HASHIN_DURABLE",
            vec![raw_artifact("out", b"payload")],
            false,
        );
        tokio::pin!(write);
        if let Ok(returned) =
            tokio::time::timeout(std::time::Duration::from_millis(250), &mut write).await
        {
            panic!(
                "cache_locally returned with its manifest still in the write-behind queue: \
                 {:?}",
                returned.map(|written| written.len())
            );
        }

        drop(hold);
        tokio::time::timeout(std::time::Duration::from_secs(30), write)
            .await
            .expect("releasing the writer must let the write finish")
            .expect("cache_locally");
        assert!(
            engine
                .local_cache
                .exists_committed(&addr, "HASHIN_DURABLE", MANIFEST_CURRENT)
                .expect("exists_committed"),
            "the manifest is committed by the time cache_locally returns",
        );
    }

    /// Two artifacts that map to the same cache entry name must be rejected up
    /// front: under the concurrent fan-out the committed bytes would otherwise
    /// depend on pool scheduling.
    #[tokio::test]
    async fn duplicate_entry_names_are_rejected_before_any_write() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let Err(err) = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_DUP",
                vec![raw_artifact("same", b"a"), raw_artifact("same", b"b")],
                false,
            )
            .await
        else {
            panic!("duplicate entry names must fail");
        };
        assert!(format!("{err:#}").contains("same"), "got: {err:#}");
        assert!(
            engine
                .read_manifest(&addr, "HASHIN_DUP")
                .expect("read manifest")
                .is_none(),
            "nothing may be committed for a rejected revision"
        );
    }

    /// An empty artifact set still commits a manifest (an empty revision is a
    /// valid, readable result), unchanged by the fan-out.
    #[tokio::test]
    async fn empty_artifact_set_still_commits_a_manifest() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        engine
            .cache_locally(&ctoken, &addr, "HASHIN_EMPTY", vec![], false)
            .await
            .expect("cache_locally");
        let manifest = engine
            .read_manifest(&addr, "HASHIN_EMPTY")
            .expect("read manifest")
            .expect("manifest present");
        assert!(manifest.artifacts.is_empty());
    }

    /// Dropping `cache_locally` mid-fan-out must not wedge anything: already
    /// submitted pool jobs finish on their own, and a subsequent write of the
    /// same revision succeeds.
    #[tokio::test]
    async fn dropping_cache_locally_mid_write_leaves_the_engine_usable() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let artifacts: Vec<_> = (0..8)
            .map(|i| raw_artifact(&format!("a{i}"), &vec![b'x'; 512 * 1024]))
            .collect();
        {
            let write =
                engine.cache_locally(&ctoken, &addr, "HASHIN_DROP", artifacts.clone(), false);
            tokio::pin!(write);
            // Poll it exactly once to start the fan-out, then drop it.
            let _ = futures::poll!(&mut write);
        }

        engine
            .cache_locally(&ctoken, &addr, "HASHIN_DROP", artifacts, false)
            .await
            .expect("a fresh write after an abandoned one must succeed");
        assert!(
            engine
                .read_manifest(&addr, "HASHIN_DROP")
                .expect("read manifest")
                .is_some()
        );
    }

    /// Manifest-last: a failed artifact write must error out of `cache_locally`
    /// with *no* manifest committed — a reader that finds a manifest must find
    /// every artifact it names, so an incomplete revision has to stay invisible.
    #[tokio::test]
    async fn failed_artifact_write_commits_no_manifest() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let missing = outputartifact::OutputArtifact {
            group: "out".to_string(),
            name: "gone".to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::TarPath(outputartifact::ContentPath::owned(
                "/nonexistent/heph-test-tar",
            )),
            hashout: "hashout-gone".to_string(),
        };
        let Err(err) = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_FAIL",
                vec![raw_artifact("ok", b"fine"), missing],
                false,
            )
            .await
        else {
            panic!("missing tar path must fail the write");
        };
        assert!(
            format!("{err:#}").contains("gone"),
            "error names the artifact: {err:#}"
        );

        assert!(
            engine
                .read_manifest(&addr, "HASHIN_FAIL")
                .expect("read manifest")
                .is_none(),
            "a failed revision must not commit a manifest"
        );
    }

    fn test_addr() -> Addr {
        Addr::new(PkgBuf::from("pkg"), "tgt".to_string(), BTreeMap::new())
    }

    fn linked_def(addr: &Addr) -> LinkedTargetDef {
        let target = Arc::new(TargetDef {
            addr: addr.clone(),
            cache: CacheConfig::on(false),
            ..Default::default()
        });
        LinkedTargetDef {
            target,
            inputs: Vec::new(),
        }
    }

    fn raw_artifact(name: &str, data: &[u8]) -> outputartifact::OutputArtifact {
        outputartifact::OutputArtifact {
            group: "out".to_string(),
            name: name.to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                data: data.to_vec(),
                path: format!("{name}.txt"),
                x: false,
            }),
            hashout: format!("hashout-{name}"),
        }
    }

    /// A container artifact on disk, `owned` deciding whether the cache may
    /// consume the file or has to copy out of it.
    fn tar_artifact(
        name: &str,
        path: &std::path::Path,
        owned: bool,
    ) -> outputartifact::OutputArtifact {
        let path = path.to_string_lossy().into_owned();
        outputartifact::OutputArtifact {
            group: "out".to_string(),
            name: name.to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::TarPath(if owned {
                outputartifact::ContentPath::owned(path)
            } else {
                outputartifact::ContentPath::borrowed(path)
            }),
            hashout: format!("hashout-{name}"),
        }
    }

    /// A container the content scan classifies as already compressed (a tar of
    /// one gzip-magic member, over the scan's size gate), so it is stored
    /// verbatim and is eligible for adoption. Written under `dir/<sub>/c.tar`.
    fn precompressed_tar(dir: &std::path::Path, sub: &str) -> (std::path::PathBuf, Vec<u8>) {
        let parent = dir.join(sub);
        std::fs::create_dir_all(&parent).expect("mkdir");
        let (path, _) =
            crate::engine::cache_codec::tests::tar_of_one(&parent, b"\x1f\x8b", 2 * 1024 * 1024);
        let bytes = std::fs::read(&path).expect("read tar");
        (path, bytes)
    }

    /// Collecting a target's outputs already wrote every byte once, into a tar
    /// whose only purpose is this write — so the cache takes the file instead of
    /// reading it back and writing a second, byte-identical copy. The revision
    /// must be indistinguishable from the copied one: same bytes, same recorded
    /// size, and no leftover in the sandbox for the teardown to sweep.
    ///
    /// Only a container stored verbatim can be adopted (a compressed one is a
    /// copy through the encoder by construction), so the fixture is one the
    /// scan classifies as already compressed.
    #[tokio::test]
    async fn an_owned_container_is_moved_into_the_cache() {
        let (engine, dir) = test_engine_spilling_at(64);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (src, bytes) = precompressed_tar(dir.path(), "sandbox-collect");

        let arts = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_ADOPT",
                vec![tar_artifact("out.tar", &src, true)],
                false,
            )
            .await
            .expect("cache_locally");

        assert!(
            !src.exists(),
            "an owned container is handed over, not duplicated"
        );
        assert_eq!(arts[0].size, bytes.len() as u64);
        assert_eq!(
            drain_reader(
                engine
                    .local_cache
                    .reader(&addr, "HASHIN_ADOPT", &arts[0].name)
                    .expect("blob")
                    .reader
            ),
            bytes,
            "the adopted file is the blob"
        );

        let manifest = engine
            .read_manifest(&addr, "HASHIN_ADOPT")
            .expect("read manifest")
            .expect("manifest committed");
        assert_eq!(manifest.artifacts[0].size, bytes.len() as u64);
        assert_eq!(
            manifest.artifacts[0].encoding,
            ManifestArtifactEncoding::None
        );
        assert_eq!(
            cache_codec::logical_entry_name(&manifest.artifacts[0].name),
            "out_out.tar.raw",
            "a verbatim blob is adopted under its V3 name"
        );
    }

    /// What a write returns is what a later hit builds from the manifest it
    /// committed: every packed kind and a container, one of each artifact type.
    #[tokio::test]
    async fn written_artifacts_equal_their_manifest_entries() {
        let (engine, dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let file = dir.path().join("f.txt");
        std::fs::write(&file, b"file body").expect("write file");
        let tar = dir.path().join("c.tar");
        std::fs::write(&tar, vec![7u8; 4096]).expect("write tar");
        let artifacts = vec![
            raw_artifact("a", b"raw body"),
            sandbox_file("g", "f", outputartifact::Type::SupportFile, &file),
            tar_artifact("c.tar", &tar, false),
            outputartifact::OutputArtifact {
                r#type: outputartifact::Type::Log,
                ..raw_artifact("log", b"log body")
            },
        ];
        let written = engine
            .cache_locally(&ctoken, &addr, "HASHIN_FROM_MANIFEST", artifacts, false)
            .await
            .expect("cache_locally");
        let manifest = engine
            .read_manifest(&addr, "HASHIN_FROM_MANIFEST")
            .expect("read manifest")
            .expect("manifest committed");

        let fields = |a: &CacheArtifact| {
            let content_type = match a.content_type {
                hartifactcontent::Type::Tar => "tar",
                hartifactcontent::Type::Cpio => "cpio",
            };
            format!(
                "{} {} {} {:?} {content_type} {} {} {:?} {}",
                a.addr, a.hashin, a.name, a.encoding, a.hashout, a.group, a.r#type, a.size
            )
        };
        assert_eq!(written.len(), manifest.artifacts.len());
        for (w, m) in written.iter().zip(&manifest.artifacts) {
            let hit = CacheArtifact::from_manifest(
                &addr,
                "HASHIN_FROM_MANIFEST",
                m,
                Arc::clone(&engine.local_cache),
            );
            assert_eq!(fields(w), fields(&hit));
        }
    }

    /// A manifest decodes the same whether the backend hands back its bytes in
    /// memory (an inline sqlite blob) or only a stream (above the inline
    /// threshold).
    #[test]
    fn a_manifest_decodes_from_bytes_and_from_a_stream() {
        use crate::engine::local_cache_sqlite::{DEFAULT_MAX_CONCURRENT_PIPES, LocalCacheSQLite};

        let addr = test_addr();
        let manifest = Manifest {
            version: MANIFEST_V3_VERSION.to_string(),
            target: addr.format(),
            created_at_nanos: 42,
            hashin: "H".to_string(),
            artifacts: vec![ManifestArtifact {
                hashout: "ho".to_string(),
                group: "g".to_string(),
                name: "out_a.tar.zst".to_string(),
                size: 7,
                r#type: ManifestArtifactType::Output,
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::Zstd,
            }],
            host_paths: vec!["/nix/store/x".to_string()],
        };
        let encoded = borsh::to_vec(&manifest).expect("encode");

        for (path, inline_threshold, in_memory) in
            [("bytes", 1024 * 1024, true), ("stream", 0, false)]
        {
            let dir = tempfile::tempdir().expect("tempdir");
            let cache: Arc<dyn LocalCache> = Arc::new(
                LocalCacheSQLite::with_pipe_limit(
                    dir.path().join("cache.db"),
                    inline_threshold,
                    DEFAULT_MAX_CONCURRENT_PIPES,
                )
                .expect("sqlite"),
            );
            let mut w = cache.writer(&addr, "H", MANIFEST_V3).expect("writer");
            w.write_all(&encoded).expect("write");
            w.commit().expect("commit");
            assert_eq!(
                cache
                    .reader(&addr, "H", MANIFEST_V3)
                    .expect("reader")
                    .bytes
                    .is_some(),
                in_memory,
                "{path}: the fixture must take the intended path"
            );

            let read = Engine::read_named_manifest(&cache, &addr, "H", MANIFEST_V3)
                .expect("read")
                .expect("present");
            assert_eq!(
                borsh::to_vec(&read.manifest).expect("encode"),
                encoded,
                "{path}"
            );
        }
    }

    /// A `tmp` revision (uncacheable, `--shell`) is read back once, in this
    /// process, so it is stored verbatim — packed and container artifacts
    /// alike — and still reads back. A durable revision of the same artifact is
    /// compressed.
    #[tokio::test]
    async fn a_tmp_revision_is_stored_verbatim() {
        let (engine, dir) = test_engine_spilling_at(64);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let src = dir.path().join("plain.tar");
        let bytes = vec![7u8; 256 * 1024];
        std::fs::write(&src, &bytes).expect("write tar");
        let artifacts = || {
            vec![
                raw_artifact("a", b"hello"),
                tar_artifact("c.tar", &src, false),
            ]
        };

        let tmp = engine
            .cache_locally(&ctoken, &addr, "HASHIN_TMP", artifacts(), true)
            .await
            .expect("cache_locally tmp");
        let durable = engine
            .cache_locally(&ctoken, &addr, "HASHIN_DURABLE", artifacts(), false)
            .await
            .expect("cache_locally durable");

        for (tmp, durable) in tmp.iter().zip(&durable) {
            assert_eq!(tmp.encoding, ManifestArtifactEncoding::None, "{}", tmp.name);
            assert!(tmp.name.ends_with(cache_codec::RAW_SUFFIX), "{}", tmp.name);
            assert_eq!(
                durable.encoding,
                ManifestArtifactEncoding::Zstd,
                "{}",
                durable.name
            );
            assert_eq!(
                drain_reader(hartifactcontent::Content::reader(tmp).expect("tmp reader")),
                drain_reader(hartifactcontent::Content::reader(durable).expect("reader")),
                "{} reads back the same bytes",
                tmp.name
            );
        }
    }

    /// Two artifacts whose bases differ by a v2 suffix (`b` and `b.raw`) are
    /// refused before anything is written: this version stores `b` as `b.raw`,
    /// the bare name an older heph gives the other one.
    #[tokio::test]
    async fn a_base_and_its_suffixed_twin_are_refused() {
        let (engine, dir) = test_engine_spilling_at(64);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let src = dir.path().join("c.tar");
        std::fs::write(&src, b"x").expect("write");

        for suffix in cache_codec::V2_SUFFIXES {
            let Err(err) = engine
                .cache_locally(
                    &ctoken,
                    &addr,
                    "HASHIN_TWIN",
                    vec![
                        tar_artifact("b", &src, false),
                        tar_artifact(&format!("b{suffix}"), &src, false),
                    ],
                    false,
                )
                .await
            else {
                panic!("a suffixed twin must be refused");
            };
            assert!(
                format!("{err:#}").contains(&format!("`out_b{suffix}`")),
                "{err:#}"
            );
            assert!(
                engine
                    .read_manifest(&addr, "HASHIN_TWIN")
                    .expect("read manifest")
                    .is_none(),
                "nothing written"
            );
        }
    }

    /// The other side of the scan: an owned container of ordinary content is
    /// compressed — written through the encoder, so not adopted — and still
    /// reads back as the original bytes, with the decoded size recorded.
    #[tokio::test]
    async fn an_owned_plain_container_is_compressed_not_adopted() {
        let (engine, dir) = test_engine_spilling_at(64);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let src = dir.path().join("plain.tar");
        let bytes = vec![7u8; 256 * 1024];
        std::fs::write(&src, &bytes).expect("write tar");

        let arts = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_PLAIN",
                vec![tar_artifact("out.tar", &src, true)],
                false,
            )
            .await
            .expect("cache_locally");

        assert_eq!(arts[0].encoding, ManifestArtifactEncoding::Zstd);
        assert_eq!(
            cache_codec::logical_entry_name(&arts[0].name),
            "out_out.tar.zst"
        );
        assert_eq!(arts[0].size, bytes.len() as u64, "the decoded size");
        assert!(src.exists(), "a compressed container is copied, not moved");
        let stored = engine
            .local_cache
            .reader(&addr, "HASHIN_PLAIN", &arts[0].name)
            .expect("blob");
        assert!(
            stored.size < bytes.len() as u64 / 10,
            "stored {} bytes of {}",
            stored.size,
            bytes.len()
        );
        assert_eq!(
            drain_reader(hartifactcontent::Content::reader(&arts[0]).expect("reader")),
            bytes,
            "the artifact reads back decoded"
        );
    }

    /// The move is gated on the producer handing the file over. A container it
    /// still owns — anything reaching the engine across the plugin ABI, where
    /// ownership does not travel — is copied and left exactly where it was.
    ///
    /// The fixture is stored verbatim, so ownership is the only thing standing
    /// between it and an adopt.
    #[tokio::test]
    async fn a_borrowed_container_is_copied_and_left_alone() {
        let (engine, dir) = test_engine_spilling_at(64);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (src, bytes) = precompressed_tar(dir.path(), "kept");

        let arts = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_COPY",
                vec![tar_artifact("out.tar", &src, false)],
                false,
            )
            .await
            .expect("cache_locally");

        assert_eq!(
            std::fs::read(&src).expect("source survives"),
            bytes,
            "a borrowed container must outlive the write untouched"
        );
        assert_eq!(arts[0].encoding, ManifestArtifactEncoding::None);
        assert_eq!(
            drain_reader(
                engine
                    .local_cache
                    .reader(&addr, "HASHIN_COPY", &arts[0].name)
                    .expect("blob")
                    .reader
            ),
            bytes
        );
    }

    /// A container small enough to belong in sqlite is copied even when it is
    /// offered: the backend declines, and declining must cost a copy rather than
    /// the write. Same revision either way.
    ///
    /// "Small" is relative to the spill threshold, which is set above the
    /// fixture: the fixture has to clear the scan's size gate to be stored
    /// verbatim, which is the only way the adopt is offered at all.
    #[tokio::test]
    async fn an_owned_container_below_the_spill_threshold_still_lands() {
        let (engine, dir) = test_engine_spilling_at(16 * 1024 * 1024);
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();

        let (src, bytes) = precompressed_tar(dir.path(), "small");

        let arts = engine
            .cache_locally(
                &ctoken,
                &addr,
                "HASHIN_SMALL",
                vec![tar_artifact("out.tar", &src, true)],
                false,
            )
            .await
            .expect("cache_locally");

        assert_eq!(arts[0].size, bytes.len() as u64);
        assert_eq!(arts[0].encoding, ManifestArtifactEncoding::None);
        assert!(
            engine
                .local_cache
                .file_path(&addr, "HASHIN_SMALL", &arts[0].name)
                .is_none(),
            "the blob stayed in the primary: the adopt was declined"
        );
        assert_eq!(
            drain_reader(
                engine
                    .local_cache
                    .reader(&addr, "HASHIN_SMALL", &arts[0].name)
                    .expect("blob")
                    .reader
            ),
            bytes
        );
    }

    /// `duplicate_cache_revision` (the in_place fixpoint primitive) must copy both
    /// the manifest and every blob under the destination key, so a reader keyed by
    /// it finds a complete revision identical to the source; and it must no-op on
    /// equal keys or a missing source manifest.
    #[tokio::test]
    async fn duplicate_cache_revision_copies_manifest_and_blobs() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);

        engine
            .cache_locally(
                &ctoken,
                &addr,
                "PRIMARYHASH",
                vec![raw_artifact("a", b"hello fixpoint")],
                false,
            )
            .await
            .expect("cache_locally");

        // No-ops: equal keys and a missing source manifest.
        assert!(
            !engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "PRIMARYHASH")
                .expect("equal keys")
        );
        assert!(
            !engine
                .duplicate_cache_revision(&addr, "MISSINGHASH", "FIXPOINTKEY")
                .expect("missing source")
        );

        // Real duplication under a derived key.
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "FIXPOINTKEY")
                .expect("duplicate")
        );

        let (primary_arts, _) = engine
            .artifacts_from_local_cache(&ctoken, &def, "PRIMARYHASH", vec!["out".to_string()])
            .await
            .expect("read primary")
            .expect("primary present");
        let (extra_arts, _) = engine
            .artifacts_from_local_cache(&ctoken, &def, "FIXPOINTKEY", vec!["out".to_string()])
            .await
            .expect("read extra")
            .expect("extra present");

        assert_eq!(extra_arts.len(), 1);
        assert_eq!(
            cache_codec::logical_entry_name(&extra_arts[0].name),
            cache_codec::logical_entry_name(&primary_arts[0].name)
        );
        assert_eq!(extra_arts[0].hashout, primary_arts[0].hashout);

        // Blob bytes under the derived key match the primary's exactly.
        let primary_bytes = drain_reader(
            engine
                .local_cache
                .reader(&addr, "PRIMARYHASH", &primary_arts[0].name)
                .expect("primary blob")
                .reader,
        );
        let extra_bytes = drain_reader(
            engine
                .local_cache
                .reader(&addr, "FIXPOINTKEY", &extra_arts[0].name)
                .expect("extra blob")
                .reader,
        );
        assert_eq!(primary_bytes, extra_bytes);
        assert!(!primary_bytes.is_empty());
    }

    fn hour_max_age() -> hplugin::driver::MaxAgeLocal {
        hplugin::driver::MaxAgeLocal::from_millis(3_600_000).expect("non-zero")
    }

    fn max_age_probe(engine: &Engine) -> MaxAgeProbe {
        MaxAgeProbe {
            max_age: hour_max_age(),
            request_start_ms: engine.wall_clock.now_ms(),
        }
    }

    /// A max-age probe judges the manifest it serves by that manifest's own
    /// `written_at`. The memory tier holds a manifest written two hours ago;
    /// another process has since written a newer one, which the memory tier
    /// never saw. Pairing the memory tier's manifest with sqlite's newer stamp
    /// would serve the old content as fresh. The probe reads both from sqlite
    /// in one read, so it serves the newer manifest, judged by its own stamp.
    #[tokio::test]
    async fn a_max_age_probe_reads_the_manifest_and_its_written_at_together() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        engine
            .cache_locally(&ctoken, &addr, "H", vec![raw_artifact("a", b"old")], false)
            .await
            .expect("cache_locally");
        let old = engine
            .read_manifest(&addr, "H")
            .expect("read")
            .expect("present");

        engine.advance_wall_clock(std::time::Duration::from_secs(2 * 3600));

        // Another process, on the same database, writes a newer manifest.
        let other = crate::engine::local_cache_sqlite::LocalCacheSQLite::with_pipe_limit(
            cache_db_path(&engine.home),
            1 << 20,
            1,
        )
        .expect("open the database as another process")
        .with_clock(engine.wall_clock.clone());
        let newer = Manifest {
            created_at_nanos: old.created_at_nanos + 1,
            ..old.clone()
        };
        let mut w = other.writer(&addr, "H", MANIFEST_CURRENT).expect("writer");
        borsh::to_writer(&mut w, &newer).expect("encode");
        w.commit().expect("commit");
        // Waits out the other process's queued write.
        assert!(other.exists(&addr, "H", MANIFEST_CURRENT).expect("exists"));

        // Every manifest read is durable: this process read the old one above,
        // and does not keep it (I6).
        assert_eq!(
            engine
                .read_manifest(&addr, "H")
                .expect("read")
                .expect("present")
                .created_at_nanos,
            newer.created_at_nanos,
            "a read serves the manifest another process wrote"
        );

        let (served, stale) = engine
            .probe_manifest_blocking(&addr, "H", Some(max_age_probe(&engine)))
            .await
            .expect("probe")
            .expect("present");
        assert_eq!(
            served.created_at_nanos, newer.created_at_nanos,
            "the probe serves the manifest whose stamp it judged"
        );
        assert!(stale.is_none(), "the newer write is fresh: {stale:?}");
    }

    /// The in_place fixpoint copy keeps its source's `written_at`: an entry
    /// written two hours ago and copied now is two hours old under its new
    /// key too, not restarted by the copy.
    #[tokio::test]
    async fn a_fixpoint_copy_keeps_its_sources_written_at() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "PRIMARYHASH",
                vec![raw_artifact("a", b"hello fixpoint")],
                false,
            )
            .await
            .expect("cache_locally");

        engine.advance_wall_clock(std::time::Duration::from_secs(2 * 3600));
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "FIXPOINTKEY")
                .expect("duplicate")
        );

        for key in ["PRIMARYHASH", "FIXPOINTKEY"] {
            let (_, stale) = engine
                .probe_manifest_blocking(&addr, key, Some(max_age_probe(&engine)))
                .await
                .expect("probe")
                .expect("present");
            assert!(
                matches!(
                    stale,
                    Some(crate::engine::result::StaleReason::MaxAgeLocal {
                        expired: crate::engine::max_age_local::Expired::TooOld { .. },
                        ..
                    })
                ),
                "{key} is two hours old: {stale:?}"
            );
        }
    }

    /// A duplicate copies the source's `Log` blob only when it is present: a
    /// remote hit's log is fetched only when someone reads it, so whether
    /// anyone did must not decide whether an `in_place` fixpoint registers.
    /// The duplicate names the log either way, as the source does.
    #[tokio::test]
    async fn duplicate_cache_entry_copies_log_only_when_present() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let log = outputartifact::OutputArtifact {
            r#type: outputartifact::Type::Log,
            ..raw_artifact("log", b"the run's log\n")
        };
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "PRIMARYHASH",
                vec![raw_artifact("a", b"out"), log],
                false,
            )
            .await
            .expect("cache_locally");
        let log_name = |hashin: &str| {
            engine
                .read_manifest(&addr, hashin)
                .expect("read manifest")
                .expect("manifest")
                .artifacts
                .into_iter()
                .find(|a| a.r#type == ManifestArtifactType::Log)
                .expect("the manifest names its log")
                .name
        };
        let blob = |hashin: &str, name: &str| match engine.local_cache.reader(&addr, hashin, name) {
            Ok(r) => Some(drain_reader(r.reader)),
            Err(e) if e.is::<NotFoundError>() => None,
            Err(e) => panic!("reading {hashin}/{name}: {e:#}"),
        };

        // Present: copied byte for byte.
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "WITHLOG")
                .expect("duplicate")
        );
        let src = blob("PRIMARYHASH", &log_name("PRIMARYHASH")).expect("source log");
        assert_eq!(blob("WITHLOG", &log_name("WITHLOG")), Some(src));

        // Absent (a remote hit nobody read): the duplicate still registers,
        // names the log, and holds no blob for it.
        engine
            .local_cache
            .delete(&addr, "PRIMARYHASH", &log_name("PRIMARYHASH"))
            .expect("drop the log blob");
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "NOLOG")
                .expect("a missing log blob is no error")
        );
        assert_eq!(blob("NOLOG", &log_name("NOLOG")), None);
        let (outs, _) = engine
            .artifacts_from_local_cache(&ctoken, &linked_def(&addr), "NOLOG", vec!["out".into()])
            .await
            .expect("read duplicate")
            .expect("duplicate present");
        assert_eq!(outs.len(), 1);
    }

    /// Plant what an older heph wrote: a [`MANIFEST_V1`] (version "1.0.0")
    /// naming one raw tar output `name` of group `out`, and its blob under that
    /// bare name, written through the cache writer.
    fn write_v1_revision(engine: &Engine, addr: &Addr, hashin: &str, name: &str, data: &[u8]) {
        let mut w = cache_codec::open_writer(
            &*engine.local_cache,
            addr,
            hashin,
            name,
            &ManifestArtifactEncoding::None,
        )
        .expect("blob writer");
        io::Write::write_all(&mut w, data).expect("write blob");
        w.commit().expect("commit blob");
        let manifest = ManifestV2 {
            version: "1.0.0".to_string(),
            target: addr.format(),
            created_at_nanos: 100,
            hashin: hashin.to_string(),
            artifacts: vec![ManifestArtifact {
                hashout: "ho-v1".to_string(),
                group: "out".to_string(),
                name: name.to_string(),
                size: data.len() as u64,
                r#type: ManifestArtifactType::Output,
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::None,
            }],
        };
        let mut w = engine
            .local_cache
            .writer(addr, hashin, MANIFEST_V1)
            .expect("manifest writer");
        borsh::to_writer(&mut w, &manifest).expect("write manifest");
        w.commit().expect("commit manifest");
    }

    fn v1_tar(dir: &std::path::Path) -> Vec<u8> {
        let (path, _) = cache_codec::tests::tar_of_one(dir, b"v1 member", 4096);
        std::fs::read(path).expect("read tar")
    }

    /// An upgrade keeps the local cache warm: a revision an older heph wrote
    /// (v1 manifest, raw blob under its bare name) is served as is.
    #[tokio::test]
    async fn a_local_v1_revision_is_served() {
        let (engine, dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        let tar = v1_tar(dir.path());
        write_v1_revision(&engine, &addr, "V1HASH", "out_a.tar", &tar);

        let (arts, meta) = engine
            .artifacts_from_local_cache(&ctoken, &def, "V1HASH", vec!["out".to_string()])
            .await
            .expect("read v1 revision")
            .expect("v1 revision is a hit");

        assert_eq!(meta.len(), 1);
        let [art] = arts.as_slice() else {
            panic!("expected one artifact, got {}", arts.len());
        };
        assert_eq!(art.name, "out_a.tar");
        assert_eq!(art.encoding, ManifestArtifactEncoding::None);
        assert_eq!(
            drain_reader(hartifactcontent::Content::reader(art).expect("reader")),
            tar
        );
        let mut seekable = hartifactcontent::Content::seekable_reader(art)
            .expect("seekable reader")
            .expect("a raw v1 blob has a seekable reader");
        let mut via_seek = Vec::new();
        io::Read::read_to_end(&mut seekable, &mut via_seek).expect("read seekable");
        assert_eq!(via_seek, tar);
    }

    /// Duplicating a revision this version wrote keeps each blob's encoding and
    /// name, and the copy decodes to the original.
    #[tokio::test]
    async fn duplicating_a_v3_revision_keeps_its_encoding() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "PRIMARYHASH",
                vec![raw_artifact("a", b"compress me compress me compress me")],
                false,
            )
            .await
            .expect("cache_locally");
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "FIXPOINTKEY")
                .expect("duplicate")
        );

        let src = engine
            .read_manifest(&addr, "PRIMARYHASH")
            .expect("read")
            .expect("src");
        let dup = Engine::read_all_manifests(&engine.local_cache, &addr, "FIXPOINTKEY")
            .expect("read dup manifests");
        let [dup] = dup.as_slice() else {
            panic!("expected exactly one manifest for the duplicate");
        };
        assert_eq!(dup.name, MANIFEST_V3);
        assert_eq!(dup.version, MANIFEST_V3_VERSION);
        // A generation of its own, in place of the source's rather than on it.
        let (dup_blob, src_blob) = (&dup.artifacts[0].name, &src.artifacts[0].name);
        assert_ne!(dup_blob, src_blob);
        assert_eq!(cache_codec::logical_entry_name(dup_blob), "out_a.tar.zst");
        assert_eq!(cache_codec::logical_entry_name(src_blob), "out_a.tar.zst");
        assert_eq!(dup.artifacts[0].encoding, ManifestArtifactEncoding::Zstd);

        let primary = decoded_output(&engine, &def, "PRIMARYHASH").await;
        let copy = decoded_output(&engine, &def, "FIXPOINTKEY").await;
        assert!(!primary.is_empty());
        assert_eq!(copy, primary);
    }

    /// The decoded bytes of the one `out` artifact of `hashin`'s revision.
    async fn decoded_output(engine: &Engine, def: &LinkedTargetDef, hashin: &str) -> Vec<u8> {
        let (arts, _) = engine
            .artifacts_from_local_cache(
                &StdCancellationToken::new(),
                def,
                hashin,
                vec!["out".to_string()],
            )
            .await
            .expect("read")
            .expect("present");
        drain_reader(hartifactcontent::Content::reader(&arts[0]).expect("reader"))
    }

    /// Incompressible, so its stored blob is as large as asked for.
    fn noise(seed: u64, len: usize) -> Vec<u8> {
        let mut x = seed | 1;
        std::iter::repeat_with(|| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x.to_le_bytes()[0]
        })
        .take(len)
        .collect()
    }

    /// A reader that opened a revision's blob, or only knows its name, reads
    /// the bytes it resolved to the end across a committed rebuild to other
    /// bytes. In both backends, over the memory tier's per-entry limit.
    #[tokio::test]
    async fn a_rebuild_leaves_the_resolved_bytes_readable() {
        let ctoken = StdCancellationToken::new();
        let len = 3 << 20;
        for threshold in [u64::MAX, 1 << 20] {
            let (engine, _dir) = test_engine_spilling_at(threshold);
            let addr = test_addr();
            let def = linked_def(&addr);
            let first = engine
                .cache_locally(
                    &ctoken,
                    &addr,
                    "H",
                    vec![raw_artifact("a", &noise(1, len))],
                    false,
                )
                .await
                .expect("first");
            let want = drain_reader(hartifactcontent::Content::reader(&first[0]).expect("reader"));

            let mut open = hartifactcontent::Content::reader(&first[0]).expect("open");
            let mut head = vec![0; 1000];
            io::Read::read_exact(&mut open, &mut head).expect("head");

            engine
                .cache_locally(
                    &ctoken,
                    &addr,
                    "H",
                    vec![raw_artifact("a", &noise(2, len))],
                    false,
                )
                .await
                .expect("rebuild");
            assert_ne!(decoded_output(&engine, &def, "H").await, want);

            head.extend(drain_reader(open));
            assert!(head == want, "{threshold}: the open reader changed bytes");
            let again = drain_reader(hartifactcontent::Content::reader(&first[0]).expect("reopen"));
            assert!(again == want, "{threshold}: the name changed bytes");
        }
    }

    /// A write that did not land — here lost without an error, as in a batch
    /// the sqlite writer failed to commit — leaves the old revision whole. A
    /// lost blob fails the write before any manifest is queued, and what did
    /// land is collected with the revision; a lost manifest is not taken for
    /// the one already there.
    #[tokio::test]
    async fn a_lost_write_leaves_the_old_revision_whole() {
        for lost in ["out_b", MANIFEST_CURRENT] {
            let (mut engine, _dir) = test_engine();
            let ctoken = StdCancellationToken::new();
            let addr = test_addr();
            let def = linked_def(&addr);
            let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            engine.local_cache = Arc::new(
                crate::engine::local_cache_test_double::ForwardingCache::new(Arc::clone(
                    &engine.local_cache,
                ))
                .loses_write(enclose!((armed) move |_, _, name| {
                    armed.load(std::sync::atomic::Ordering::SeqCst) && name.contains(lost)
                })),
            );
            let both = |v: &[u8]| vec![raw_artifact("a", v), raw_artifact("b", v)];
            engine
                .cache_locally(&ctoken, &addr, "H", both(b"old"), false)
                .await
                .expect("first");
            let old = engine
                .read_manifest(&addr, "H")
                .expect("read")
                .expect("old");
            let bytes = decoded_output(&engine, &def, "H").await;

            armed.store(true, std::sync::atomic::Ordering::SeqCst);
            let rebuilt = engine
                .cache_locally_with_host_paths(&addr, "H", both(b"new"), &[], false)
                .await;
            match rebuilt {
                Err(e) => {
                    assert_eq!(lost, "out_b", "{e:#}");
                    assert!(format!("{e:#}").contains("did not store"), "{e:#}");
                }
                Ok(stored) => {
                    assert_eq!(lost, MANIFEST_CURRENT, "a lost blob must fail the write");
                    assert_eq!(stored.manifest.written_at, None);
                    // This run still reads what it built.
                    let own = hartifactcontent::Content::reader(&stored.artifacts[0]);
                    assert_ne!(drain_reader(own.expect("own blob")), bytes);
                }
            }

            let now = engine
                .read_manifest(&addr, "H")
                .expect("read")
                .expect("now");
            assert_eq!(now.created_at_nanos, old.created_at_nanos, "{lost}");
            assert_eq!(decoded_output(&engine, &def, "H").await, bytes, "{lost}");
            let stored = engine.local_cache.list_entry_names(&addr, "H");
            assert!(stored.expect("names").len() > 3, "{lost}: orphans landed");
            let entry = engine.gc_entry(&addr, "H").expect("gc");
            assert!(
                matches!(entry, crate::engine::gc::GcEntry::Deleted { .. }),
                "{entry:?}"
            );
            let left = engine.local_cache.list_entry_names(&addr, "H");
            assert_eq!(left.expect("names"), Vec::<String>::new(), "{lost}");
        }
    }

    /// A mirrored manifest that did not land is a miss: a hit on it would name
    /// a revision no later read finds.
    #[tokio::test]
    async fn a_mirrored_manifest_that_did_not_land_is_a_miss() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let (engine_a, _a) = engine_with_remote(&remote_uri);
        engine_a
            .cache_locally(&ctoken, &addr, "H", vec![raw_artifact("a", b"x")], false)
            .await
            .expect("cache_locally");
        engine_a.upload_to_remote(&addr, "H").await;

        let (engine_b, _b) = engine_with_remote(&remote_uri);
        let mut engine_b = Arc::into_inner(engine_b).expect("sole owner");
        let lost = Arc::new(std::sync::atomic::AtomicBool::new(true));
        engine_b.local_cache = Arc::new(
            crate::engine::local_cache_test_double::ForwardingCache::new(Arc::clone(
                &engine_b.local_cache,
            ))
            .loses_write(enclose!((lost) move |_, _, name| {
                lost.load(std::sync::atomic::Ordering::SeqCst) && name == MANIFEST_CURRENT
            })),
        );
        let needed = ["out".to_string()];
        for hit in [false, true] {
            lost.store(!hit, std::sync::atomic::Ordering::SeqCst);
            let probed = engine_b
                .probe_remote_revision(&ctoken, &addr, "H", &needed, &[])
                .await
                .expect("probe");
            assert_eq!(probed.is_some(), hit);
            let stored = engine_b.read_manifest(&addr, "H").expect("read");
            assert_eq!(stored.is_some(), hit);
        }
    }

    /// A duplicate holds the revision it was given, though its key was rebuilt
    /// to other bytes since.
    #[tokio::test]
    async fn a_duplicate_holds_the_revision_it_was_given() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        let ours = engine
            .cache_locally_with_host_paths(&addr, "P", vec![raw_artifact("a", b"ours")], &[], false)
            .await
            .expect("ours");
        let want = decoded_output(&engine, &def, "P").await;
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "P",
                vec![raw_artifact("a", b"theirs")],
                false,
            )
            .await
            .expect("theirs");

        engine
            .duplicate_cache_entry(&addr, "P", "F", &ours.manifest)
            .expect("duplicate");
        assert_eq!(decoded_output(&engine, &def, "F").await, want);
        assert_ne!(decoded_output(&engine, &def, "P").await, want);
    }

    /// A revision under yesterday's `v3.<entry>` names is a hit, and a rebuild
    /// writes beside its blobs rather than over them.
    #[tokio::test]
    async fn a_revision_with_plain_v3_names_hits_and_rebuilds() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        engine
            .cache_locally(&ctoken, &addr, "H", vec![raw_artifact("a", b"old")], false)
            .await
            .expect("store");
        // Rename the blob to what the previous heph called it.
        let mut manifest = engine.read_manifest(&addr, "H").expect("read").expect("m");
        let want = decoded_output(&engine, &def, "H").await;
        let plain = "v3.out_a.tar.zst";
        let current = std::mem::replace(&mut manifest.artifacts[0].name, plain.to_string());
        let blob = engine
            .local_cache
            .reader(&addr, "H", &current)
            .expect("blob");
        for (name, bytes) in [
            (plain, drain_reader(blob.reader)),
            (MANIFEST_V3, borsh::to_vec(&manifest).expect("encode")),
        ] {
            let mut w = engine.local_cache.writer(&addr, "H", name).expect("writer");
            io::Write::write_all(&mut w, &bytes).expect("write");
            w.commit().expect("commit");
        }
        engine
            .local_cache
            .delete(&addr, "H", &current)
            .expect("delete");
        assert_eq!(decoded_output(&engine, &def, "H").await, want);

        engine
            .cache_locally(&ctoken, &addr, "H", vec![raw_artifact("a", b"new")], false)
            .await
            .expect("rebuild");
        assert_ne!(decoded_output(&engine, &def, "H").await, want);
        assert!(
            engine
                .local_cache
                .exists(&addr, "H", plain)
                .expect("exists")
        );
        let entry = engine.gc_entry(&addr, "H").expect("gc");
        assert!(
            matches!(entry, crate::engine::gc::GcEntry::Deleted { .. }),
            "{entry:?}"
        );
        assert!(
            !engine
                .local_cache
                .exists(&addr, "H", plain)
                .expect("exists")
        );
    }

    /// Duplicating a v1 revision writes a v3 one: every blob is copied to its
    /// v3 name, since a v3 manifest naming a bare or a v2 blob would name an
    /// older heph's key.
    #[tokio::test]
    async fn duplicating_a_v1_revision_writes_v3_names() {
        let (engine, dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        let tar = v1_tar(dir.path());
        write_v1_revision(&engine, &addr, "V1HASH", "out_a.tar", &tar);

        assert!(
            engine
                .duplicate_cache_revision(&addr, "V1HASH", "FIXPOINTKEY")
                .expect("duplicate")
        );

        let dup = Engine::read_all_manifests(&engine.local_cache, &addr, "FIXPOINTKEY")
            .expect("read dup manifests");
        let [dup] = dup.as_slice() else {
            panic!("expected exactly one manifest for the duplicate");
        };
        assert_eq!(dup.name, MANIFEST_V3);
        assert_eq!(dup.version, MANIFEST_V3_VERSION);
        for a in &dup.artifacts {
            assert!(
                a.name.starts_with(cache_codec::V3_PREFIX)
                    && cache_codec::V2_SUFFIXES.iter().any(|s| a.name.ends_with(s)),
                "a v3 manifest names only v3 blobs: {}",
                a.name
            );
        }

        let (arts, _) = engine
            .artifacts_from_local_cache(&ctoken, &def, "FIXPOINTKEY", vec!["out".to_string()])
            .await
            .expect("read duplicate")
            .expect("duplicate present");
        assert_eq!(
            cache_codec::logical_entry_name(&arts[0].name),
            "out_a.tar.raw"
        );
        assert_eq!(
            drain_reader(hartifactcontent::Content::reader(&arts[0]).expect("reader")),
            tar
        );
    }

    /// The hashin a [`plant_v2_fixture`] revision is stored under.
    const V2_FIXTURE_HASHIN: &str = "V2FIXTURE";

    /// The bytes the v2 fixture's one raw artifact `a` (group `out`, path
    /// `a.txt`) was written from.
    const V2_FIXTURE_DATA: &[u8] = b"v2 fixture bytes";

    /// Plant what the previous heph wrote for `test_addr()` under
    /// [`V2_FIXTURE_HASHIN`]: its `manifest-v2.borsh` and its one zstd blob
    /// `out_a.tar.zst`, byte for byte as captured from it. Not rebuilt from
    /// today's types, so a change to the v2 layout fails the tests that read it.
    fn plant_v2_fixture(engine: &Engine) {
        let addr = test_addr();
        for (name, bytes) in [
            (
                "out_a.tar.zst",
                include_bytes!("testdata/v2_revision/out_a.tar.zst").as_slice(),
            ),
            (
                MANIFEST_V2,
                include_bytes!("testdata/v2_revision/manifest-v2.borsh").as_slice(),
            ),
        ] {
            let mut w = engine
                .local_cache
                .writer(&addr, V2_FIXTURE_HASHIN, name)
                .expect("fixture writer");
            io::Write::write_all(&mut w, bytes).expect("write fixture");
            w.commit().expect("commit fixture");
        }
    }

    /// A host path inside the test's own directory.
    fn host_path(dir: &std::path::Path, name: &str) -> hplugin::driver::HostPath {
        hplugin::driver::HostPath::from_path(&dir.join(name)).expect("host path")
    }

    /// An upgrade keeps a v2 cache warm: the bytes the previous heph wrote
    /// still decode, as a hit, to what its run produced.
    #[tokio::test]
    async fn v2_manifest_still_hits() {
        let (engine, _dir) = test_engine();
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let def = linked_def(&addr);
        plant_v2_fixture(&engine);

        let ResolvedManifest { name, manifest, .. } =
            Engine::read_newest_manifest(&engine.local_cache, &addr, V2_FIXTURE_HASHIN)
                .expect("read")
                .expect("v2 manifest present");
        assert_eq!(name, MANIFEST_V2);
        assert_eq!(manifest.version, MANIFEST_V2_VERSION);
        assert!(manifest.host_paths.is_empty());

        let (arts, _) = engine
            .artifacts_from_local_cache(&ctoken, &def, V2_FIXTURE_HASHIN, vec!["out".into()])
            .await
            .expect("read v2 revision")
            .expect("v2 revision is a hit");
        let [art] = arts.as_slice() else {
            panic!("expected one artifact, got {}", arts.len());
        };
        assert_eq!(art.name, "out_a.tar.zst");
        assert_eq!(art.hashout, "hashout-a");

        // The same artifact written today decodes to the same bytes.
        engine
            .cache_locally(
                &ctoken,
                &addr,
                "TODAY",
                vec![raw_artifact("a", V2_FIXTURE_DATA)],
                false,
            )
            .await
            .expect("cache_locally");
        let v2 = decoded_output(&engine, &def, V2_FIXTURE_HASHIN).await;
        assert_eq!(v2, decoded_output(&engine, &def, "TODAY").await);
        assert!(
            v2.windows(V2_FIXTURE_DATA.len())
                .any(|w| w == V2_FIXTURE_DATA),
            "the v2 blob decodes to the artifact's bytes"
        );
    }

    /// A key both the previous heph and this one wrote is read through its v3
    /// manifest, whose blobs are its own: the v2 blob stays the previous heph's
    /// bytes (I7).
    #[tokio::test]
    async fn v3_and_v2_both_present_reads_v3() {
        let (engine, dir) = test_engine();
        let addr = test_addr();
        let def = linked_def(&addr);
        plant_v2_fixture(&engine);
        engine
            .cache_locally_with_host_paths(
                &addr,
                V2_FIXTURE_HASHIN,
                vec![raw_artifact("a", b"v3 bytes, not the fixture's")],
                &[host_path(dir.path(), "store")],
                false,
            )
            .await
            .expect("cache_locally");

        let all = Engine::read_all_manifests(&engine.local_cache, &addr, V2_FIXTURE_HASHIN)
            .expect("read manifests");
        let [v3, v2] = all.as_slice() else {
            panic!("expected two manifests");
        };
        assert_eq!([v3.name, v2.name], [MANIFEST_V3, MANIFEST_V2]);
        assert_eq!(v3.host_paths.len(), 1);
        for a in &v3.artifacts {
            assert!(a.name.starts_with(cache_codec::V3_PREFIX), "{}", a.name);
            assert!(
                v2.artifacts.iter().all(|b| b.name != a.name),
                "v3 blob {} is a v2 name",
                a.name
            );
        }

        let newest = Engine::read_newest_manifest(&engine.local_cache, &addr, V2_FIXTURE_HASHIN)
            .expect("read")
            .expect("present");
        assert_eq!(newest.name, MANIFEST_V3);
        assert_eq!(newest.host_paths, v3.host_paths);
        let out = decoded_output(&engine, &def, V2_FIXTURE_HASHIN).await;
        assert!(
            out.windows(8).any(|w| w == b"v3 bytes"),
            "served the v3 blob"
        );

        // The v2 blob is untouched: still exactly the fixture's bytes.
        let v2_blob = drain_reader(
            engine
                .local_cache
                .reader(&addr, V2_FIXTURE_HASHIN, "out_a.tar.zst")
                .expect("v2 blob")
                .reader,
        );
        assert_eq!(
            v2_blob,
            include_bytes!("testdata/v2_revision/out_a.tar.zst").as_slice()
        );
    }

    /// The host path list survives a write and a read on both durable
    /// backends: sqlite rows, and files past the spill threshold.
    #[tokio::test]
    async fn v3_roundtrip_both_backends() {
        for (backend, (engine, dir)) in [
            ("sqlite", test_engine()),
            ("spill", test_engine_spilling_at(1)),
        ] {
            let addr = test_addr();
            let paths = hplugin::driver::HostPath::list([
                dir.path().join("b").to_str().expect("utf-8"),
                dir.path().join("a").to_str().expect("utf-8"),
            ])
            .expect("paths");
            engine
                .cache_locally_with_host_paths(
                    &addr,
                    "ROUNDTRIP",
                    vec![raw_artifact("a", &[5u8; 4096])],
                    &paths,
                    false,
                )
                .await
                .expect("cache_locally");

            let ResolvedManifest { name, manifest, .. } =
                Engine::read_newest_manifest(&engine.local_cache, &addr, "ROUNDTRIP")
                    .expect("read")
                    .expect("present");
            assert_eq!(name, MANIFEST_V3, "{backend}");
            assert_eq!(manifest.version, MANIFEST_V3_VERSION, "{backend}");
            assert_eq!(
                manifest.host_paths,
                paths
                    .iter()
                    .map(|p| p.as_str().to_owned())
                    .collect::<Vec<_>>(),
                "{backend}"
            );
            let out = decoded_output(&engine, &linked_def(&addr), "ROUNDTRIP").await;
            assert!(
                out.windows(64).any(|w| w == [5u8; 64]),
                "{backend}: the blob reads back"
            );
        }
    }

    /// A duplicate (an `in_place` fixpoint key) and a tmp revision persisted to
    /// the durable cache both keep the source's host paths: the list lives and
    /// dies with its entry (I7).
    #[tokio::test]
    async fn duplicate_and_persist_carry_host_paths() {
        let (engine, dir) = test_engine();
        let addr = test_addr();
        let paths = [host_path(dir.path(), "store")];
        let want = vec![paths[0].as_str().to_owned()];

        engine
            .cache_locally_with_host_paths(
                &addr,
                "PRIMARYHASH",
                vec![raw_artifact("a", b"dup me")],
                &paths,
                false,
            )
            .await
            .expect("cache_locally");
        assert!(
            engine
                .duplicate_cache_revision(&addr, "PRIMARYHASH", "FIXPOINTKEY")
                .expect("duplicate")
        );
        let dup = Engine::read_newest_manifest(&engine.local_cache, &addr, "FIXPOINTKEY")
            .expect("read")
            .expect("duplicate present");
        assert_eq!(dup.name, MANIFEST_V3);
        assert_eq!(dup.host_paths, want);

        let stored = engine
            .cache_locally_with_host_paths(
                &addr,
                "TMPHASH",
                vec![raw_artifact("a", b"persist me")],
                &paths,
                true,
            )
            .await
            .expect("cache_locally tmp");
        // A tmp revision is keyed `{hashin}_{nanos}`; its artifacts carry the
        // key, which is what the approval gate hands `persist_revision`.
        let key = stored.artifacts[0].hashin.as_str();
        assert!(is_tmp_revision_key(key), "a tmp revision gets a unique key");
        assert!(!is_tmp_revision_key("TMPHASH"));
        assert!(
            engine.read_manifest(&addr, key).expect("read").is_none(),
            "a tmp revision is not durable yet"
        );
        engine
            .local_cache_tmp
            .persist_revision(&addr, key)
            .expect("persist");
        let persisted = Engine::read_newest_manifest(&engine.local_cache, &addr, key)
            .expect("read")
            .expect("persisted");
        assert_eq!(persisted.name, MANIFEST_V3);
        assert_eq!(persisted.host_paths, want);
    }

    /// Duplicating a v2 revision writes a v3 one under v3 names, leaving the v2
    /// blobs as the previous heph wrote them.
    #[tokio::test]
    async fn duplicating_a_v2_revision_writes_v3_names() {
        let (engine, _dir) = test_engine();
        let addr = test_addr();
        let def = linked_def(&addr);
        plant_v2_fixture(&engine);
        assert!(
            engine
                .duplicate_cache_revision(&addr, V2_FIXTURE_HASHIN, "FIXPOINTKEY")
                .expect("duplicate")
        );
        let dup = Engine::read_newest_manifest(&engine.local_cache, &addr, "FIXPOINTKEY")
            .expect("read")
            .expect("duplicate present");
        assert_eq!(dup.name, MANIFEST_V3);
        let blob = cache_codec::LocalName::parse(&dup.artifacts[0].name);
        assert_eq!(
            blob,
            cache_codec::LocalName::Generation {
                entry: "out_a.tar.zst"
            }
        );
        assert!(dup.host_paths.is_empty());
        assert_eq!(
            decoded_output(&engine, &def, "FIXPOINTKEY").await,
            decoded_output(&engine, &def, V2_FIXTURE_HASHIN).await
        );
    }

    /// The upload backstop (I6): an entry that declares host paths never
    /// reaches the remote, whatever the target's `cache.remote` said.
    #[tokio::test]
    async fn an_entry_with_host_paths_is_never_uploaded() {
        let remote = tempfile::tempdir().expect("remote dir");
        let remote_uri = format!("file://{}", remote.path().display());
        let ctoken = StdCancellationToken::new();
        let addr = test_addr();
        let (engine, dir) = engine_with_remote(&remote_uri);
        engine
            .cache_locally_with_host_paths(
                &addr,
                "HOSTLOCAL",
                vec![raw_artifact("a", b"host-local payload")],
                &[host_path(dir.path(), "store")],
                false,
            )
            .await
            .expect("cache_locally");
        engine.upload_to_remote(&addr, "HOSTLOCAL").await;

        let (other, _o) = engine_with_remote(&remote_uri);
        assert!(
            other
                .remote_caches
                .fetch_manifest(&ctoken, &addr, "HOSTLOCAL")
                .await
                .expect("fetch")
                .is_none(),
            "the remote holds no manifest for a host-local entry"
        );
        let mut stored = Vec::new();
        let mut stack = vec![remote.path().to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).expect("read remote dir") {
                let p = e.expect("entry").path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    stored.push(p);
                }
            }
        }
        assert!(stored.is_empty(), "the remote received {stored:?}");
    }

    fn drain_reader(mut r: Box<dyn io::Read>) -> Vec<u8> {
        let mut out = Vec::new();
        io::Read::read_to_end(&mut r, &mut out).expect("read");
        out
    }

    /// A backend that reports the write queue a fixed number of times before
    /// settling — a key rewritten while it is being probed, or a backend that has
    /// gone wrong and keeps claiming a queue forever.
    ///
    /// `exists` **blocks**, standing in for the real backend's
    /// `wait_if_pending`: `exists_local` must never reach it, and a double that
    /// answered instantly would let a regression through unnoticed.
    struct QueuedTimes {
        queued_answers: std::sync::Mutex<usize>,
        committed: bool,
        existence_calls: Arc<std::sync::atomic::AtomicUsize>,
        exists_calls: Arc<std::sync::atomic::AtomicUsize>,
        exists_committed_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl LocalCache for QueuedTimes {
        fn reader(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<SizedReader> {
            Err(anyhow::anyhow!(NotFoundError))
        }
        fn writer(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<Box<dyn EntryWriter>> {
            unreachable!("the probe path never writes")
        }
        fn exists(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<bool> {
            self.exists_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The waiting variant: `LocalCacheSQLite::exists` parks on the
            // pending slot's untimed condvar. Sleeping rather than blocking
            // forever so a regression ends with the counters intact instead of
            // hanging the suite — comfortably past the caller's 5s timeout, but
            // not so long that a failing run is painful. Never reached while the
            // fallback goes through `exists_committed`, so it costs nothing.
            std::thread::sleep(std::time::Duration::from_secs(10));
            Ok(self.committed)
        }
        fn exists_committed(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<bool> {
            self.exists_committed_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(self.committed)
        }
        fn existence(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<Existence> {
            self.existence_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut left = self.queued_answers.lock().expect("queued answers");
            if *left > 0 {
                *left -= 1;
                // Ready on the first poll: the point is the loop's control flow,
                // not the waiting, and a ready future is also the shape that would
                // spin a worker without the cap.
                return Ok(Existence::Queued(PendingWrite::new(std::future::ready(()))));
            }
            Ok(Existence::Committed(self.committed))
        }
        fn delete(&self, _: &Addr, _: &str, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn list_entry_names(&self, _: &Addr, _: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    fn engine_with_cache(cache: Arc<dyn LocalCache>) -> (Engine, tempfile::TempDir) {
        let (mut engine, dir) = test_engine();
        engine.local_cache = cache;
        (engine, dir)
    }

    /// The invariant the whole probe path rests on: a write that is queued but not
    /// yet committed must be reported *present*. If `exists_local` answered from
    /// committed state while a write was in flight, every freshly-written blob
    /// would look absent and a cache hit would silently become a rebuild.
    #[tokio::test]
    async fn exists_local_reports_a_queued_write_as_present() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (engine, _dir) = engine_with_cache(Arc::new(QueuedTimes {
            queued_answers: std::sync::Mutex::new(2),
            committed: true,
            existence_calls: calls.clone(),
            exists_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            exists_committed_calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }));

        assert!(
            engine
                .exists_local(&test_addr(), "h", "blob")
                .await
                .expect("probe"),
            "a queued write must resolve to present, not to the committed miss"
        );
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            3,
            "two queued answers must be waited out, then the settled one taken"
        );
    }

    /// A backend that never settles must not spin a worker. The loop gives up
    /// after a bounded number of waits and answers from committed state, which is
    /// a legitimate answer for a reader with no happens-before against the write.
    ///
    /// And it must reach that answer **without waiting**. `exists` is the
    /// backend's waiting probe — on sqlite it parks on `PendingSlot`'s untimed
    /// condvar — so falling back to it here re-parks the worker in exactly the
    /// case the cap exists to prevent, while the `warn!` claims the opposite.
    /// The double's `exists` therefore blocks: swap `exists_committed` back to
    /// `exists` in `exists_local` and this test fails on the call counters
    /// below. Not on the `timeout` — `#[tokio::test]` is current-thread, so the
    /// double's `sleep` blocks the runtime and the timer never fires; the sleep
    /// is there to make the park *real* rather than to trip a deadline, and the
    /// counters are what catch it.
    #[tokio::test]
    async fn exists_local_gives_up_without_ever_waiting_on_the_queue() {
        let existence_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let exists_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let exists_committed_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (engine, _dir) = engine_with_cache(Arc::new(QueuedTimes {
            queued_answers: std::sync::Mutex::new(usize::MAX),
            committed: false,
            existence_calls: existence_calls.clone(),
            exists_calls: exists_calls.clone(),
            exists_committed_calls: exists_committed_calls.clone(),
        }));

        let found = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.exists_local(&test_addr(), "h", "blob"),
        )
        .await
        .expect("a never-settling backend must not hang the probe")
        .expect("probe");

        assert!(!found);
        assert_eq!(
            existence_calls.load(std::sync::atomic::Ordering::SeqCst),
            MAX_QUEUE_WAITS,
            "the retries must be capped"
        );
        assert_eq!(
            exists_committed_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the capped-out answer comes from one committed-state probe"
        );
        assert_eq!(
            exists_calls.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the capped-out path must never call the queue-waiting probe"
        );
    }

    /// Fails while `fail` is set, carrying everything a failed run can: its
    /// log and a diagnostic on `FailureArtifacts`, and a fix on
    /// `FailureWriteBack`. The diagnostic and the fix are typed `Output`, in
    /// the target's own output group under the name a pass uses — the
    /// shape most likely to be mistaken for a run's outputs. Passes otherwise.
    struct FailingDriver {
        fail: Arc<std::sync::atomic::AtomicBool>,
    }

    fn sandbox_file(
        group: &str,
        name: &str,
        r#type: outputartifact::Type,
        path: &std::path::Path,
    ) -> outputartifact::OutputArtifact {
        outputartifact::OutputArtifact {
            group: group.to_string(),
            name: name.to_string(),
            r#type,
            content: outputartifact::Content::File(outputartifact::ContentFile {
                source_path: path.to_string_lossy().into_owned(),
                out_path: name.to_string(),
                x: false,
                passthrough: false,
            }),
            hashout: format!("hashout-{name}"),
        }
    }

    #[async_trait::async_trait]
    impl crate::engine::driver::Driver for FailingDriver {
        fn config(
            &self,
            _r: crate::engine::driver::ConfigRequest,
        ) -> anyhow::Result<crate::engine::driver::ConfigResponse> {
            Ok(crate::engine::driver::ConfigResponse {
                name: "failing".to_string(),
            })
        }
        fn schema(&self) -> crate::engine::driver::DriverSchema {
            crate::engine::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            r: crate::engine::driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<crate::engine::driver::ParseResponse> {
            Ok(crate::engine::driver::ParseResponse {
                target_def: TargetDef {
                    addr: r.target_spec.addr.clone(),
                    outputs: vec![crate::engine::driver::targetdef::Output {
                        group: "main".to_string(),
                        paths: vec![],
                    }],
                    cache: CacheConfig::on(false),
                    hash: b"failing-def".to_vec(),
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            r: crate::engine::driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<crate::engine::driver::ApplyTransitiveResponse> {
            Ok(crate::engine::driver::ApplyTransitiveResponse {
                target_def: r.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            r: crate::engine::driver::RunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<crate::engine::driver::RunResponse> {
            use outputartifact::Type;
            std::fs::create_dir_all(&r.sandbox_dir)?;
            let out = r.sandbox_dir.join("out.txt");
            if !self.fail.load(std::sync::atomic::Ordering::SeqCst) {
                std::fs::write(&out, b"pass")?;
                return Ok(crate::engine::driver::RunResponse {
                    artifacts: vec![sandbox_file("main", "out", Type::Output, &out)],
                    ..Default::default()
                });
            }
            let log = r.sandbox_dir.join("log.txt");
            std::fs::write(&log, b"boom\n")?;
            let report = r.sandbox_dir.join("report.txt");
            std::fs::write(&report, b"trace")?;
            std::fs::write(&out, b"fixed")?;
            let err = anyhow::Error::new(hplugin::error::ProcessFailed::new(
                "exit status: 1",
                Some(hplugin::error::Exit::Code(1)),
            ));
            let err = hplugin::error::with_failure_artifacts(
                err,
                vec![
                    hplugin::error::log_file_artifact(&log).expect("utf-8 path"),
                    sandbox_file("main", "report", Type::Output, &report),
                ],
            );
            Err(hplugin::error::with_failure_write_back(
                err,
                vec![sandbox_file("main", "out", Type::Output, &out)],
            ))
        }
        async fn run_shell<'a, 'io>(
            &self,
            _r: crate::engine::driver::RunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<crate::engine::driver::RunResponse> {
            anyhow::bail!("not used")
        }
    }

    /// D6: what a failed run carries — diagnostics on `FailureArtifacts`, fixes
    /// on `FailureWriteBack` — never lands in a cache manifest, nor as a blob.
    ///
    /// Drives the real path: `result_addr` → execute → the failure arm. The
    /// key is the one the failure slot recorded, and the control is the same
    /// target passing at that key, which does file a manifest, holding only
    /// what the pass returned.
    #[tokio::test]
    async fn failure_artifacts_never_reach_a_manifest() -> anyhow::Result<()> {
        use crate::engine::result::{OutputMatcher, ResultOptions};
        let dir = tempfile::tempdir()?;
        let fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        engine.register_driver({
            let fail = Arc::clone(&fail);
            move |_| Box::new(FailingDriver { fail })
        })?;
        let provider = crate::engine::fault_provider::FaultProvider::new(
            vec![hbuiltins::pluginstatictarget::Target {
                addr: "//pkg:tgt".to_string(),
                driver: "failing".to_string(),
                ..Default::default()
            }],
            Default::default(),
        )?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);
        let addr = hmodel::htaddr::parse_addr("//pkg:tgt")?;

        let err = match Arc::clone(&engine)
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
        {
            Ok(_) => panic!("the run must fail"),
            Err(e) => e,
        };
        assert!(format!("{err:#}").contains("exit status 1"), "{err:#}");
        let hashin = engine
            .failure_slots()
            .read(&addr)
            .expect("the failure filled its slot")
            .hashin
            .expect("a run's slot names its revision");
        assert!(
            engine.read_manifest(&addr, &hashin)?.is_none(),
            "a failed run filed a manifest"
        );
        assert_eq!(
            engine.local_cache.list_entry_names(&addr, &hashin)?,
            Vec::<String>::new(),
            "a failed run stored blobs"
        );

        // Control: the same target passing files its manifest at that key, so
        // the absence above was looked for in the right place.
        fail.store(false, std::sync::atomic::Ordering::SeqCst);
        Arc::clone(&engine)
            .result_addr(
                engine.new_state(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        let manifest = engine
            .read_manifest(&addr, &hashin)?
            .expect("a pass at the same key files a manifest");
        let names: Vec<(&str, &str)> = manifest
            .artifacts
            .iter()
            .map(|a| (a.group.as_str(), cache_codec::logical_entry_name(&a.name)))
            .collect();
        assert_eq!(
            names,
            [("main", "out_out.tar.zst")],
            "only what the pass returned"
        );
        Ok(())
    }

    /// A resolution keeps every other process from deleting superseded blobs
    /// for as long as it runs, and not for as long as its request lives: one
    /// that returned, still holding its artifacts, lets them go ahead.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_home_is_held_for_a_resolution_and_not_for_its_request() -> anyhow::Result<()> {
        use crate::engine::home_lock::HomeLock;
        use crate::engine::result::{OutputMatcher, ResultOptions};
        let dir = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        engine.register_driver(|_| {
            Box::new(FailingDriver {
                fail: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            })
        })?;
        let provider = crate::engine::fault_provider::FaultProvider::new(
            vec![hbuiltins::pluginstatictarget::Target {
                addr: "//pkg:tgt".to_string(),
                driver: "failing".to_string(),
                ..Default::default()
            }],
            Default::default(),
        )?;
        engine.register_provider(move |_| Box::new(provider))?;
        // As another process has it: its own instance over the same file.
        engine.home_lock = HomeLock::new(crate::engine::LockBackend::Fs, &engine.home.join("lock"));
        let other = HomeLock::new(crate::engine::LockBackend::Fs, &engine.home.join("lock"));
        let engine = Arc::new(engine);
        let addr = hmodel::htaddr::parse_addr("//pkg:tgt")?;

        // Stops the resolution halfway: it waits here to build.
        let ctoken = StdCancellationToken::new();
        let gateway = engine.result_lock().lock_target(&addr, &ctoken).await?;
        let rs = engine.new_state();
        let resolving = tokio::spawn(enclose::enclose!((engine, rs, addr) async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
        }));
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while other.try_reclaim()?.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(1)).await;
            }
            anyhow::Ok(())
        })
        .await
        .context("the resolution never took the home lock")??;
        assert!(!resolving.is_finished());

        drop(gateway);
        let result = resolving.await??;
        assert!(
            other.try_reclaim()?.is_some(),
            "a request that resolved and lives on must not keep cleanup out"
        );
        assert_eq!(result.artifacts.len(), 1);
        drop((result, rs));
        Ok(())
    }
}
