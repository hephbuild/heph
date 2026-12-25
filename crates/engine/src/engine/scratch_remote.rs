//! The remote scratch lineage: publishing a cache and picking one up.
//!
//! This is what makes scratch worth anything in CI, where every runner starts
//! cold. A slot's contents are published as immutable snapshots under
//! `scratch/v1/<slot>/<scope>/<gen>.<hash>.tar.gz`, and a cold runner picks the
//! newest one for its branch — falling back to the branch it forked from.
//!
//! # Why "latest" is not a pointer
//!
//! The tempting design is a mutable `HEAD` object naming the newest snapshot. It
//! is wrong here twice over, and the first reason is the one that matters:
//!
//! **One cache serves many branches at once.** A remote holds a live lineage for
//! `master`, one for each open PR, one for each long-running branch — all
//! advancing concurrently and all legitimately different. There is no single
//! "latest" for a pointer to name. A pointer *per* branch models that and creates
//! two new problems: an unbounded set of mutable objects, and no way to relate the
//! heads that a cross-branch restore has to compare.
//!
//! **And the store could not maintain one safely anyway.** A cache backend
//! can get, put, check and list objects — no compare-and-swap
//! and no delete. So even for a single branch, two jobs finishing together race,
//! and the *loser* can be the one that finishes last: a job that started from an
//! older cache would overwrite the pointer with older content. "Latest" would mean
//! "written most recently", which is not the same as "descended from the most
//! work".
//!
//! So entries are **immutable and ordering is carried in the key**. Resolution is
//! a prefix list and a max: no mutation, no coordination, correct under concurrent
//! writers, and it extends to many branches by listing more than one prefix.
//!
//! # Generations, not timestamps
//!
//! A snapshot records the generation it descends from, and a publish is
//! `parent + 1`. That is deliberately not a clock. A slow runner that picked up
//! generation 5 an hour ago and finishes now publishes 6, which correctly *loses*
//! to a chain that has since reached 12 — a timestamp would have that backwards,
//! and clock skew across runners makes it worse. Generations need no clock and no
//! coordinator, only the parent each writer already picked up.
//!
//! Generations advance at **publish** time, not build time, which makes the model
//! exactly git's: the local directory is a working tree, its meta records the
//! parent it was last seeded from, and `heph tool scratch push` is the commit.

use crate::engine::Engine;
use crate::engine::cache_credential::{CacheNeed, CacheOff};
use crate::engine::remote_cache::{SNAPSHOT_STREAM_BUF, ScratchSource, TempBlob};
use crate::engine::request_state::RequestState;
use crate::engine::scratch_store::head_meta_path;
use anyhow::Context as _;
use borsh::{BorshDeserialize, BorshSerialize};
use futures::StreamExt as _;
use hcore::hasync::StdCancellationToken;
use std::path::Path;
use std::sync::Arc;

/// Key-layout version. Bumping it makes every older entry invisible rather than
/// misread, which is the right failure for a cache.
const KEY_PREFIX: &str = "scratch/v1";

/// Payload-format version, independent of the key layout above: one covers where
/// entries live, the other what is inside them.
pub(crate) const SNAPSHOT_FORMAT: u32 = 1;

/// What a published snapshot is, beside its bytes.
///
/// Small (a few hundred bytes) and fetched on its own, so resolving a head costs
/// one list plus one tiny GET and never pulls a tarball to find out it is the
/// wrong one.
#[derive(Debug, Clone, PartialEq, Eq, BorshSerialize, BorshDeserialize)]
pub struct SnapshotMeta {
    pub format: u32,
    /// Lineage this entry belongs to.
    pub scope: String,
    /// How far along that lineage.
    pub generation: u64,
    /// Lineage the entry descended from — the same scope in the ordinary case, a
    /// different one on the first publish after a branch fork.
    pub parent_scope: String,
    /// Generation within `parent_scope` this descended from.
    pub parent_generation: u64,
    /// Uncompressed size, for reporting.
    pub bytes: u64,
    /// Producing heph version, for diagnosis.
    pub heph_version: String,
    /// Free-form producer id (`--producer`, typically a CI run id).
    pub producer: String,
    /// Hash of the packed bytes. Recorded locally so a re-publish of unchanged
    /// contents can be skipped — the archive is deterministic (entries are
    /// sorted), so identical contents hash identically. Empty only in the
    /// local record of a publish that missed a cache, which no contents match.
    pub content_hash: String,
    /// Absolute path the snapshot was produced at.
    ///
    /// Recorded because a cache whose entries embed absolute paths — Go's action
    /// IDs are the standing example — restores fine at a different path and is
    /// then *inert*: present, and useless. That is the worst failure mode
    /// available here, because it looks like a hit. Naming both paths in a log
    /// line is what makes it diagnosable instead of mysterious.
    pub produced_at: String,
}

/// A candidate head: its key stem, its meta, and which cache it came from.
#[derive(Debug, Clone)]
pub struct RemoteHead {
    pub cache: String,
    /// Key stem, i.e. everything before `.tar.gz` / `.meta`.
    pub stem: String,
    pub meta: SnapshotMeta,
}

fn scope_prefix(slot: &str, scope: &str) -> String {
    format!(
        "{KEY_PREFIX}/{slot}/{}/",
        crate::engine::config::sanitize_scope(scope)
    )
}

/// Order two entries in one lineage, best first.
///
/// `(generation, bytes, stem)` descending. Generation is the real order; `bytes`
/// breaks a same-generation fork — two runners both publishing `parent + 1` — by
/// preferring the fuller cache, which among two equally-derived ones has more
/// warm entries and is the better inheritance. `stem` last makes the order total,
/// so every reader converges on the same head instead of oscillating.
fn better(a: &RemoteHead, b: &RemoteHead) -> std::cmp::Ordering {
    b.meta
        .generation
        .cmp(&a.meta.generation)
        .then(b.meta.bytes.cmp(&a.meta.bytes))
        .then(a.stem.cmp(&b.stem))
}

/// A writer that hashes and counts everything written through it.
///
/// What lets [`pack`] stream the archive out while still knowing its content
/// hash: the digest of the streamed bytes is the digest of the whole archive.
struct Digesting<W> {
    inner: W,
    hasher: xxhash_rust::xxh3::Xxh3,
    len: u64,
}

impl<W> Digesting<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hasher: xxhash_rust::xxh3::Xxh3::new(),
            len: 0,
        }
    }

    /// The content hash, as the snapshot key and meta spell it.
    fn hash(&self) -> String {
        format!("{:016x}", self.hasher.digest())
    }
}

impl<W: std::io::Write> std::io::Write for Digesting<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        let written = buf
            .get(..n)
            .ok_or_else(|| std::io::Error::other("writer reported more bytes than it was given"))?;
        self.hasher.update(written);
        self.len += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Pack a directory tree into a gzipped tar written to `out`: the digesting
/// writer it was written through, and the uncompressed size.
///
/// Symlinks are archived as symlinks rather than followed, so a slot that has
/// acquired a link out of the tree does not publish whatever it points at to
/// every machine that picks the snapshot up.
fn pack<W: std::io::Write>(dir: &Path, out: W) -> anyhow::Result<(Digesting<W>, u64)> {
    let mut bytes = 0u64;
    let enc = flate2::write::GzEncoder::new(Digesting::new(out), flate2::Compression::default());
    let mut tar = tar::Builder::new(enc);
    tar.follow_symlinks(false);

    append_dir(&mut tar, dir, Path::new(""), &mut bytes)?;
    let enc = tar.into_inner().context("finish scratch tar")?;
    Ok((enc.finish().context("finish scratch gzip")?, bytes))
}

/// A snapshot packed into a temp blob under `remote-tmp`, which the upload
/// reads by path; removed when this drops.
struct Packed {
    archive: TempBlob,
    /// Content hash of the archive, as the key and meta spell it.
    hash: String,
    /// Compressed size: what the upload moves.
    len: u64,
    /// Uncompressed size, for the meta.
    bytes: u64,
}

/// A writer that fails once `ctoken` is cancelled.
///
/// Packing runs as a blocking job, which outlives the future that awaits it:
/// without this a Ctrl-C would hold the process until the archive is whole.
struct StopOnCancel<W> {
    inner: W,
    ctoken: StdCancellationToken,
}

impl<W: std::io::Write> std::io::Write for StopOnCancel<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if self.ctoken.is_cancelled() {
            // Not `Interrupted`, which `write_all` retries.
            return Err(std::io::Error::other(hplugin::error::CancelledError));
        }
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Pack `dir` into a temp blob under `tmp_dir` (the engine's `remote-tmp`),
/// hashing the archive on the way out. Fails soon after `ctoken` is cancelled.
fn pack_to_temp(
    dir: &Path,
    tmp_dir: &Path,
    ctoken: StdCancellationToken,
) -> anyhow::Result<Packed> {
    // The guard exists before the file does, so an error past this point
    // unlinks whatever was written.
    let archive = TempBlob::new(tmp_dir);
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(archive.path())
        .with_context(|| format!("create scratch snapshot temp file {:?}", archive.path()))?;
    // Outside the buffer, so the token is read on every chunk the encoder
    // emits rather than on every flush.
    let out = StopOnCancel {
        inner: std::io::BufWriter::with_capacity(SNAPSHOT_STREAM_BUF, file),
        ctoken,
    };
    let (digest, bytes) = pack(dir, out)?;
    let hash = digest.hash();
    digest
        .inner
        .inner
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)
        .context("flush scratch snapshot temp file")?;
    Ok(Packed {
        archive,
        hash,
        len: digest.len,
        bytes,
    })
}

/// Download `key` from `source` and unpack it into `dir`: the bytes
/// downloaded.
///
/// The archive goes to a temp blob under `tmp_dir` (the engine's `remote-tmp`)
/// first and is unpacked only once the download completed, so a transfer that
/// dies part way leaves `dir` exactly as it was.
///
/// Under `remote-tmp` rather than beside `dir`, because a process killed
/// mid-transfer leaves a whole compressed cache behind, and only that
/// directory is swept by age. Its filesystem does not matter: the archive is
/// read from where it landed, never renamed into `dir`.
async fn pull_snapshot(
    source: &ScratchSource<'_>,
    key: &str,
    dir: &Path,
    tmp_dir: &Path,
) -> anyhow::Result<u64> {
    let temp = TempBlob::new(tmp_dir);
    let n = source
        .read_snapshot_into(key, temp.path())
        .await
        .with_context(|| format!("read scratch snapshot {key}"))?
        .ok_or_else(|| anyhow::anyhow!("scratch snapshot {key} vanished"))?;

    let dir = dir.to_path_buf();
    hcore::blocking::run(move || {
        // Opened by path: the backend wrote the path, whatever handle it used.
        std::fs::File::open(temp.path())
            .with_context(|| format!("open scratch snapshot temp file {:?}", temp.path()))
            .and_then(|file| unpack(file, &dir))
            .map_err(std::io::Error::other)
    })
    .await
    .context("unpack scratch snapshot")?;
    Ok(n)
}

/// Recursively append `dir`'s contents to `tar` under `rel`.
///
/// Hand-rolled rather than pulling in a directory walker: this needs symlinks
/// archived *as symlinks* and everything that is not a file, dir or symlink
/// skipped, which is a per-entry decision either way.
fn append_dir<W: std::io::Write>(
    tar: &mut tar::Builder<W>,
    dir: &Path,
    rel: &Path,
    bytes: &mut u64,
) -> anyhow::Result<()> {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .with_context(|| format!("read scratch dir {dir:?}"))?
        .collect::<Result<_, _>>()?;
    // Sorted, so the same tree always produces the same archive — and therefore
    // the same content hash, which is what makes a re-publish of unchanged
    // contents recognizable rather than a fresh blob every time.
    entries.sort_by_key(std::fs::DirEntry::file_name);

    for entry in entries {
        let path = entry.path();
        let rel = rel.join(entry.file_name());
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            // Checked first: a symlink to a directory reports as a directory
            // under `metadata`, and following it is exactly what must not happen.
            let target = std::fs::read_link(&path)?;
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            header.set_mode(0o777);
            tar.append_link(&mut header, &rel, target)?;
        } else if ft.is_dir() {
            tar.append_dir(&rel, &path)?;
            append_dir(tar, &path, &rel, bytes)?;
        } else if ft.is_file() {
            let mut f = std::fs::File::open(&path)?;
            *bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
            tar.append_file(&rel, &mut f)?;
        }
        // Sockets, fifos and devices are skipped: they are not cache contents,
        // and a tar member for one is meaningless where it is unpacked.
    }
    Ok(())
}

/// Unpack a gzipped tar into `dir`, which is created if absent.
fn unpack(archive: impl std::io::Read, dir: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir)?;
    let dec = flate2::read::GzDecoder::new(archive);
    let mut archive = tar::Archive::new(dec);
    archive.set_overwrite(true);
    archive
        .unpack(dir)
        .with_context(|| format!("unpack scratch snapshot into {dir:?}"))
}

impl Engine {
    /// The best head available for `slot`, trying `scope` then each fallback.
    ///
    /// First lineage with anything wins, then the best entry within it — mirroring
    /// GitHub Actions' `key`-then-`restore-keys` precedence, so the behaviour is
    /// one a CI author already knows. Generations are compared **only within a
    /// scope**: `feat` at generation 40 is not "ahead of" `master` at 12, and
    /// asking would be a category error.
    ///
    /// Looks only in caches already on: a build calls this under its write
    /// lock, where no credential may be fetched. It fetched at its pre-lock
    /// point ([`Self::wants_remote_scratch`]); a command fetches first, with
    /// [`Self::fetch_cache_credentials`].
    pub async fn scratch_remote_head(
        &self,
        slot: &str,
        scope: &str,
        fallbacks: &[String],
    ) -> Option<RemoteHead> {
        let sources = self.remote_caches().scratch_sources().await;
        if sources.is_empty() {
            return None;
        }
        for scope in std::iter::once(scope).chain(fallbacks.iter().map(String::as_str)) {
            if let Some(best) = best_in_scope(&sources, slot, scope).await {
                return Some(best);
            }
        }
        None
    }

    /// Every candidate scope that would be consulted, with the head found in it.
    ///
    /// The resolution in [`scratch_remote_head`](Self::scratch_remote_head) stops
    /// at the first scope with anything, which is right for resolving and useless
    /// for explaining. This returns the whole walk so a person can see *why* a
    /// build started cold: which lineages were looked at, in what order, and what
    /// each held.
    pub async fn scratch_remote_trace(
        &self,
        slot: &str,
        scope: &str,
        fallbacks: &[String],
    ) -> Vec<(String, Option<RemoteHead>)> {
        let sources = self.remote_caches().scratch_sources().await;
        let mut scopes = vec![scope.to_string()];
        scopes.extend(fallbacks.iter().cloned());

        let mut out = Vec::with_capacity(scopes.len());
        for scope in scopes {
            let best = best_in_scope(&sources, slot, &scope).await;
            out.push((scope, best));
        }
        out
    }

    /// Fetch a head's snapshot and unpack it into `dir`.
    pub async fn scratch_pull(&self, head: &RemoteHead, dir: &Path) -> anyhow::Result<u64> {
        let sources = self.remote_caches().scratch_sources().await;
        let source = sources
            .iter()
            .find(|s| s.name() == head.cache)
            .ok_or_else(|| anyhow::anyhow!("remote cache `{}` is gone or paused", head.cache))?;

        let tmp_dir = self.remote_tmp_dir().await?;
        pull_snapshot(source, &format!("{}.tar.gz", head.stem), dir, tmp_dir).await
    }

    /// Publish `dir` as the next generation of `scope`'s lineage.
    ///
    /// Writes into `scope` and **never** into a fallback, even the one the
    /// directory was seeded from. That is the isolation: a PR job cannot advance
    /// the lineage its base builds from.
    ///
    /// Fetches the credential of each writable cache that names one: a push
    /// runs no target, so nothing before it did. A cache whose credential or
    /// upload fails makes the push an error naming it, after the snapshot went
    /// to the caches that work. While some cache lacks the snapshot, one that
    /// has it is recorded locally with no content hash, before the next upload
    /// starts, so a push dropped midway leaves the record too: the next push is
    /// a new generation, so it wins over this one, and is never taken for
    /// unchanged, so it goes to every cache again.
    pub async fn scratch_push(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        slot: &str,
        scope: &str,
        dir: &Path,
        parent: Option<&SnapshotMeta>,
        producer: &str,
    ) -> anyhow::Result<(u64, u64)> {
        let off = self.fetch_cache_credentials(rs, CacheNeed::Write).await?;
        let backends = self.remote_caches().writable_backends();
        if backends.is_empty() {
            if !off.is_empty() {
                anyhow::bail!("{}", CacheOff::list(&off));
            }
            anyhow::bail!("no writable remote cache is configured");
        }

        let d = dir.to_path_buf();
        let tmp_dir = self.remote_tmp_dir().await?.to_path_buf();
        let ctoken = rs.ctoken().clone();
        let packed = hcore::blocking::run(move || pack_to_temp(&d, &tmp_dir, ctoken)).await;
        // However the packing ended: what it failed with is the stop itself.
        if rs.ctoken().is_cancelled() {
            return Err(hplugin::error::CancelledError.into());
        }
        let Packed {
            archive,
            hash,
            len: blob_len,
            bytes,
        } = packed?;

        // `parent + 1` within this scope. A first publish — or one whose parent
        // came from another lineage — starts this scope at 0, because a
        // generation only means anything relative to the lineage it is in.
        let generation = match parent {
            Some(p) if p.scope == scope => p.generation + 1,
            _ => 0,
        };
        let meta = SnapshotMeta {
            format: SNAPSHOT_FORMAT,
            scope: scope.to_string(),
            generation,
            parent_scope: parent.map(|p| p.scope.clone()).unwrap_or_default(),
            parent_generation: parent.map(|p| p.generation).unwrap_or(0),
            bytes,
            heph_version: hcore::version::current().to_string(),
            producer: producer.to_string(),
            content_hash: String::new(),
            produced_at: dir.to_string_lossy().into_owned(),
        };

        // Nothing to publish: this lineage already holds exactly these bytes.
        // Skipping keeps a no-op CI run from adding a generation that says
        // nothing, which would otherwise make the chain grow with every build.
        if parent.is_some_and(|p| p.content_hash == hash && p.scope == scope) {
            return Ok((parent.map(|p| p.generation).unwrap_or(0), 0));
        }
        let stem = format!("{}{:016x}.{hash}", scope_prefix(slot, scope), generation);
        let meta = SnapshotMeta {
            content_hash: hash.clone(),
            ..meta
        };
        let meta_bytes = borsh::to_vec(&meta).context("encode scratch snapshot meta")?;

        let partial = SnapshotMeta {
            content_hash: String::new(),
            ..meta.clone()
        };

        // Why each cache without the snapshot does not have it.
        let mut missed: Vec<anyhow::Error> = off.iter().map(|o| anyhow::anyhow!("{o}")).collect();
        let mut published: Vec<String> = Vec::with_capacity(backends.len());
        for (name, backend) in &backends {
            // Payload first, meta last. A reader only ever discovers an entry via
            // its meta, so a half-finished publish is invisible rather than a
            // head pointing at bytes that are not there yet.
            let upload = async {
                backend
                    .put_from_file(&format!("{stem}.tar.gz"), archive.path())
                    .await
                    .with_context(|| format!("upload scratch snapshot to `{name}`"))?;
                backend
                    .write_small(&format!("{stem}.meta"), &meta_bytes)
                    .await
                    .with_context(|| format!("upload scratch meta to `{name}`"))
            };
            match upload.await {
                Ok(()) => {
                    published.push(format!("`{name}`"));
                    // Recorded locally so the next publish knows its parent, and
                    // so an unchanged re-publish is recognized above. Before the
                    // next upload, which may be stopped and never return.
                    let everywhere = off.is_empty() && published.len() == backends.len();
                    let record = if everywhere { &meta } else { &partial };
                    write_local_meta(&self.home, slot, scope, record);
                }
                Err(err) => missed.push(err),
            }
            // Whatever the upload ended with: a stop is not the cache's failure.
            if rs.ctoken().is_cancelled() {
                return Err(hplugin::error::CancelledError.into());
            }
        }

        let err = match missed.len() {
            0 => return Ok((generation, blob_len)),
            // Alone, it keeps its chain.
            1 => missed.remove(0),
            _ => {
                let all: Vec<String> = missed.iter().map(|e| format!("{e:#}")).collect();
                anyhow::anyhow!("{}", all.join("; "))
            }
        };
        if published.is_empty() {
            return Err(err);
        }
        Err(err.context(format!("published to {} only", published.join(", "))))
    }
}

/// The best head in one lineage across every source, by [`better`].
///
/// Shared by resolution and its explanation, so the trace can never name a
/// different head than the one a build would restore. Of equally good heads the
/// first found wins: the earlier source, then the earlier listing entry.
async fn best_in_scope(
    sources: &[ScratchSource<'_>],
    slot: &str,
    scope: &str,
) -> Option<RemoteHead> {
    let mut heads = Vec::new();
    for source in sources {
        heads.extend(heads_in(source, slot, scope).await);
    }
    heads.into_iter().min_by(better)
}

/// `.meta` reads in flight at once while walking one lineage.
///
/// A lineage is never pruned, so its entry count grows with every publish; one
/// read at a time made a cold resolve cost a round trip per generation.
const META_READ_CONCURRENCY: usize = 8;

/// Every readable head in one lineage of one cache.
///
/// A meta that will not decode, or one from a format this build does not know, is
/// skipped rather than failing the listing: it is a cache, and one bad entry must
/// not make the rest unreachable.
async fn heads_in(source: &ScratchSource<'_>, slot: &str, scope: &str) -> Vec<RemoteHead> {
    let prefix = scope_prefix(slot, scope);
    let Ok(names) = source.list_names(&prefix).await else {
        return Vec::new();
    };
    let stems = names.iter().filter_map(|name| {
        let stem = name.strip_suffix(".meta")?;
        // `list_names` may return a bare name or a full key depending on backend;
        // normalize to a full key so `open_read` finds it either way.
        Some(if stem.starts_with(KEY_PREFIX) {
            stem.to_string()
        } else {
            format!("{prefix}{stem}")
        })
    });
    // Collected before streaming: a closure in the stream's type makes the
    // future not `Send` to the engine's `async_recursion` callers.
    let reads: Vec<_> = stems.map(|stem| read_head(source, stem)).collect();
    // `buffered`, so the heads come out in listing order, as they did when the
    // metas were read one at a time.
    let heads: Vec<Option<RemoteHead>> = futures::stream::iter(reads)
        .buffered(META_READ_CONCURRENCY)
        .collect()
        .await;
    heads.into_iter().flatten().collect()
}

/// The head whose meta is `<stem>.meta`, or `None` when it is absent, will not
/// decode, or is from a format this build does not know.
async fn read_head(source: &ScratchSource<'_>, stem: String) -> Option<RemoteHead> {
    let buf = source.read_small(&format!("{stem}.meta")).await.ok()??;
    let meta = SnapshotMeta::try_from_slice(&buf).ok()?;
    (meta.format == SNAPSHOT_FORMAT).then(|| RemoteHead {
        cache: source.name().to_string(),
        stem,
        meta,
    })
}

/// Read the snapshot a local lineage was last seeded from or published as.
pub fn read_local_meta(home: &Path, slot: &str, scope: &str) -> Option<SnapshotMeta> {
    let bytes = std::fs::read(head_meta_path(home, slot, scope)).ok()?;
    let meta = SnapshotMeta::try_from_slice(&bytes).ok()?;
    (meta.format == SNAPSHOT_FORMAT).then_some(meta)
}

/// Record what a local lineage descends from. Best-effort: losing it costs a
/// generation reset, never a wrong build.
///
/// Write-then-rename through a uniquely named temp file, so a concurrent reader
/// never sees half a meta and two writers never share a temp file.
pub fn write_local_meta(home: &Path, slot: &str, scope: &str, meta: &SnapshotMeta) {
    let path = head_meta_path(home, slot, scope);
    let write = || -> anyhow::Result<()> {
        let parent = path.parent().context("scratch head meta has no parent")?;
        std::fs::create_dir_all(parent).with_context(|| format!("create {parent:?}"))?;
        let mut tmp = tempfile::NamedTempFile::new_in(parent)
            .with_context(|| format!("create a temp file in {parent:?}"))?;
        let bytes = borsh::to_vec(meta).context("encode the meta")?;
        std::io::Write::write_all(&mut tmp, &bytes)
            .with_context(|| format!("write {:?}", tmp.path()))?;
        tmp.persist(&path)
            .with_context(|| format!("rename into {path:?}"))?;
        Ok(())
    };
    if let Err(err) = write() {
        tracing::debug!(slot, scope, error = %format!("{err:#}"), "recording scratch lineage meta");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(scope: &str, generation: u64, bytes: u64) -> SnapshotMeta {
        SnapshotMeta {
            format: SNAPSHOT_FORMAT,
            scope: scope.to_string(),
            generation,
            parent_scope: scope.to_string(),
            parent_generation: generation.saturating_sub(1),
            bytes,
            heph_version: "test".to_string(),
            producer: String::new(),
            content_hash: format!("h{generation}"),
            produced_at: "/tmp".to_string(),
        }
    }

    fn head(stem: &str, m: SnapshotMeta) -> RemoteHead {
        RemoteHead {
            cache: "c".to_string(),
            stem: stem.to_string(),
            meta: m,
        }
    }

    #[test]
    fn a_higher_generation_always_wins() {
        let a = head("a", meta("m", 12, 1));
        let b = head("b", meta("m", 11, 999_999));
        assert!(better(&a, &b).is_lt(), "generation beats size");
    }

    /// A same-generation fork — two runners both publishing `parent + 1` — is
    /// expected, not an error. The tie-break only has to be deterministic so every
    /// reader converges; preferring the fuller cache makes it a useful choice too.
    #[test]
    fn a_same_generation_fork_prefers_the_fuller_cache() {
        let a = head("a", meta("m", 12, 900));
        let b = head("b", meta("m", 12, 100));
        assert!(better(&a, &b).is_lt());
    }

    #[test]
    fn the_order_is_total_so_readers_converge() {
        let a = head("aaa", meta("m", 12, 100));
        let b = head("bbb", meta("m", 12, 100));
        assert!(better(&a, &b).is_lt());
        assert!(better(&b, &a).is_gt());
    }

    /// Zero-padded generation in the key means lexicographic order *is* generation
    /// order, so a listing can be sorted without fetching anything.
    #[test]
    fn keys_sort_by_generation_across_the_padding_width() {
        let p = scope_prefix("slot", "master");
        let k = |g: u64| format!("{p}{g:016x}.hash");
        assert!(k(9) < k(10));
        assert!(k(255) < k(256));
        assert!(k(u32::MAX as u64) < k(u32::MAX as u64 + 1));
    }

    /// A branch name is one key component, or two branches collide the moment one
    /// is a path prefix of another.
    #[test]
    fn a_branch_name_stays_one_key_component() {
        let p = scope_prefix("slot", "feature/x");
        assert_eq!(p, "scratch/v1/slot/feature_x/");
        // The point: `feature/x` must not become two components, or it would
        // collide with a branch literally called `x` under `feature`, and a
        // prefix list for one would sweep up the other.
        assert!(!p.contains("feature/x"), "{p}");
        assert_eq!(
            scope_prefix("slot", "feature/x").matches('/').count(),
            scope_prefix("slot", "featurex").matches('/').count(),
            "a slash in a branch name must not add a level"
        );
    }

    #[test]
    fn pack_and_unpack_round_trip_including_symlinks() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let (src, dst) = (tmp.path().join("s"), tmp.path().join("d"));
        std::fs::create_dir_all(src.join("sub")).expect("mkdir");
        std::fs::write(src.join("sub").join("f"), b"contents").expect("write");
        std::os::unix::fs::symlink("elsewhere", src.join("link")).expect("symlink");

        let (blob, bytes) = pack(&src, Vec::new()).expect("pack");
        assert_eq!(bytes, 8);
        unpack(blob.inner.as_slice(), &dst).expect("unpack");

        assert_eq!(
            std::fs::read(dst.join("sub").join("f")).expect("read"),
            b"contents"
        );
        // A link must arrive as a link — following it on the way out would publish
        // whatever it points at to every machine that picks the snapshot up.
        let md = std::fs::symlink_metadata(dst.join("link")).expect("stat");
        assert!(md.file_type().is_symlink());
        assert_eq!(
            std::fs::read_link(dst.join("link")).expect("readlink"),
            Path::new("elsewhere")
        );
    }

    /// The hash of the streamed archive is the hash of the whole archive, so a
    /// snapshot's key and meta are what hashing it in memory gave.
    #[test]
    fn the_streamed_digest_is_the_digest_of_the_whole_archive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("lineage").join("head");
        std::fs::create_dir_all(src.join("sub")).expect("mkdir");
        for i in 0..64 {
            // Enough incompressible-ish content to span many writes.
            let body: Vec<u8> = (0..4096u32).map(|b| (b * 31 + i) as u8).collect();
            std::fs::write(src.join("sub").join(format!("f{i}")), body).expect("write");
        }

        let (digest, _) = pack(&src, Vec::new()).expect("pack");
        assert_eq!(
            digest.hash(),
            format!("{:016x}", xxhash_rust::xxh3::xxh3_64(&digest.inner))
        );
        assert_eq!(digest.len, digest.inner.len() as u64);

        let remote_tmp = tmp.path().join("remote-tmp");
        std::fs::create_dir_all(&remote_tmp).expect("mkdir remote-tmp");
        let packed =
            pack_to_temp(&src, &remote_tmp, StdCancellationToken::new()).expect("pack to temp");
        assert_eq!(packed.hash, digest.hash(), "same tree, same archive");
        assert_eq!(packed.len, digest.len);
        let path = packed.archive.path().to_path_buf();
        assert_eq!(
            path.parent(),
            Some(remote_tmp.as_path()),
            "under remote-tmp"
        );
        let on_disk = std::fs::read(&path).expect("read temp");
        assert_eq!(on_disk, digest.inner, "the temp file holds the archive");
        drop(packed);
        assert_eq!(
            std::fs::read_dir(&remote_tmp)
                .expect("ls remote-tmp")
                .count(),
            0,
            "the temp file goes with the guard",
        );
        assert_eq!(
            std::fs::read_dir(tmp.path().join("lineage"))
                .expect("ls lineage")
                .count(),
            1,
            "nothing but `head` in the lineage",
        );
    }

    /// A cancel part way stops the packing where it is, and leaves no archive.
    #[test]
    fn a_cancelled_packing_stops_part_way() {
        /// Cancels once `after` bytes went through.
        struct CancelAfter {
            after: usize,
            written: Arc<std::sync::atomic::AtomicUsize>,
            ctoken: StdCancellationToken,
        }
        impl std::io::Write for CancelAfter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                use std::sync::atomic::Ordering::Relaxed;
                if self.written.fetch_add(buf.len(), Relaxed) + buf.len() >= self.after {
                    self.ctoken.cancel();
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("head");
        std::fs::create_dir_all(&src).expect("mkdir");
        let mut x = 1u32;
        let body: Vec<u8> = (0..4 * 1024 * 1024)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        std::fs::write(src.join("bulk"), &body).expect("write");

        let written = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let ctoken = StdCancellationToken::new();
        let out = StopOnCancel {
            inner: CancelAfter {
                after: 256 * 1024,
                written: Arc::clone(&written),
                ctoken: ctoken.clone(),
            },
            ctoken: ctoken.clone(),
        };
        assert!(pack(&src, out).is_err(), "the packing must stop");
        let written = written.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            written < body.len() / 2,
            "stopped soon after the cancel: {written} bytes"
        );

        let remote_tmp = tmp.path().join("remote-tmp");
        std::fs::create_dir_all(&remote_tmp).expect("mkdir remote-tmp");
        assert!(pack_to_temp(&src, &remote_tmp, ctoken).is_err());
        assert_eq!(
            std::fs::read_dir(&remote_tmp)
                .expect("ls remote-tmp")
                .count(),
            0,
            "no archive is left behind",
        );
    }

    /// A heph killed between packing a snapshot and finishing its upload never
    /// drops the guard, and leaves a whole compressed cache behind. It lands
    /// under `remote-tmp`, where the age-gated sweep reclaims it like any blob
    /// temp; beside the lineage dir, nothing ever would.
    #[test]
    fn an_abandoned_snapshot_temp_is_reclaimed_by_the_remote_tmp_sweep() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let src = tmp.path().join("lineage").join("head");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("f"), b"cache contents").expect("write");
        let remote_tmp = tmp.path().join("remote-tmp");
        std::fs::create_dir_all(&remote_tmp).expect("mkdir remote-tmp");

        // The kill: no destructor runs.
        let packed = std::mem::ManuallyDrop::new(
            pack_to_temp(&src, &remote_tmp, StdCancellationToken::new()).expect("pack to temp"),
        );
        let path = packed.archive.path().to_path_buf();
        assert!(path.exists(), "the killed run left its archive behind");

        // A live run's temp is left alone...
        crate::engine::remote_cache::sweep_abandoned_temps(&remote_tmp);
        assert!(path.exists(), "a fresh snapshot temp may be live");

        // ...and one past the sweep age is reclaimed.
        let when = std::time::SystemTime::now()
            - crate::engine::remote_cache::TEMP_SWEEP_AGE
            - std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .expect("open abandoned temp")
            .set_times(std::fs::FileTimes::new().set_modified(when))
            .expect("backdate abandoned temp");
        crate::engine::remote_cache::sweep_abandoned_temps(&remote_tmp);
        assert!(!path.exists(), "an abandoned snapshot temp is reclaimed");
        assert_eq!(
            std::fs::read_dir(tmp.path().join("lineage"))
                .expect("ls lineage")
                .count(),
            1,
            "and none was ever written beside `head`",
        );
    }

    /// Backend serving one object, optionally dying after `fail_after` bytes of
    /// its body.
    struct OneObject {
        body: Vec<u8>,
        fail_after: Option<usize>,
    }

    /// A body that errors on its first read.
    struct Broken;

    impl tokio::io::AsyncRead for Broken {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("connection reset")))
        }
    }

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for OneObject {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            let r: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>> = match self.fail_after {
                None => Box::pin(std::io::Cursor::new(self.body.clone())),
                Some(n) => Box::pin(tokio::io::AsyncReadExt::chain(
                    std::io::Cursor::new(self.body.get(..n).expect("prefix").to_vec()),
                    Broken,
                )),
            };
            Ok(Some(r))
        }
        async fn open_write(
            &self,
            _key: &str,
        ) -> anyhow::Result<std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Backend holding a flat set of objects under one lineage, recording how
    /// many reads were in flight at once.
    #[derive(Default)]
    struct Lineage {
        objects: std::collections::BTreeMap<String, Vec<u8>>,
        in_flight: std::sync::atomic::AtomicUsize,
        peak: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl crate::engine::remote_cache::stub::StreamStub for Lineage {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>>> {
            use std::sync::atomic::Ordering::SeqCst;
            let now = self.in_flight.fetch_add(1, SeqCst) + 1;
            self.peak.fetch_max(now, SeqCst);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            self.in_flight.fetch_sub(1, SeqCst);
            let name = key.rsplit('/').next().unwrap_or(key);
            Ok(self.objects.get(name).map(|b| {
                Box::pin(std::io::Cursor::new(b.clone()))
                    as std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>
            }))
        }
        async fn open_write(
            &self,
            _key: &str,
        ) -> anyhow::Result<std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(self.objects.keys().cloned().collect())
        }
    }

    /// The metas are read concurrently, the heads still come out in listing
    /// order, and an entry that will not decode or is from another format is
    /// skipped without hiding the rest.
    #[tokio::test]
    async fn heads_in_reads_metas_concurrently_and_skips_bad_ones() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut objects = std::collections::BTreeMap::new();
        let enc = |m: &SnapshotMeta| borsh::to_vec(m).expect("encode");
        for g in 0..16u64 {
            objects.insert(format!("{g:016x}.h.meta"), enc(&meta("master", g, 1)));
            objects.insert(format!("{g:016x}.h.tar.gz"), b"payload".to_vec());
        }
        objects.insert("garbage.meta".to_string(), b"not borsh".to_vec());
        let mut foreign = meta("master", 99, 1);
        foreign.format = SNAPSHOT_FORMAT + 1;
        objects.insert(format!("{:016x}.h.meta", 99), enc(&foreign));

        let backend = std::sync::Arc::new(Lineage {
            objects,
            ..Lineage::default()
        });
        let set = crate::engine::remote_cache::RemoteCacheSet::with_backend(
            backend.clone(),
            tmp.path().to_path_buf(),
        );
        let sources = set.scratch_sources().await;

        let heads = heads_in(&sources[0], "slot", "master").await;
        let generations: Vec<_> = heads.iter().map(|h| h.meta.generation).collect();
        assert_eq!(generations, (0..16).collect::<Vec<_>>());
        assert_eq!(
            heads[3].stem,
            format!("{}{:016x}.h", scope_prefix("slot", "master"), 3),
            "a bare listed name is normalized to a full key",
        );
        let peak = backend.peak.load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            (2..=META_READ_CONCURRENCY).contains(&peak),
            "metas are read concurrently, within the bound: peak {peak}",
        );
    }

    /// The newest generation wins, a same-generation fork goes to the fuller
    /// cache, and an empty lineage has no head.
    #[tokio::test]
    async fn best_in_scope_picks_what_better_ranks_first() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let enc = |m: &SnapshotMeta| borsh::to_vec(m).expect("encode");
        let objects = [
            ("0000000000000004.a.meta", enc(&meta("master", 4, 900))),
            ("0000000000000005.b.meta", enc(&meta("master", 5, 100))),
            ("0000000000000005.c.meta", enc(&meta("master", 5, 300))),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
        let set = crate::engine::remote_cache::RemoteCacheSet::with_backend(
            std::sync::Arc::new(Lineage {
                objects,
                ..Lineage::default()
            }),
            tmp.path().to_path_buf(),
        );
        let sources = set.scratch_sources().await;

        let best = best_in_scope(&sources, "slot", "master")
            .await
            .expect("a head");
        assert!(best.stem.ends_with("0000000000000005.c"), "{}", best.stem);
        assert!(best_in_scope(&[], "slot", "master").await.is_none());
    }

    fn packed_tree(root: &Path) -> Vec<u8> {
        let src = root.join("src");
        std::fs::create_dir_all(&src).expect("mkdir");
        std::fs::write(src.join("new"), b"from the snapshot").expect("write");
        pack(&src, Vec::new()).expect("pack").0.inner
    }

    #[tokio::test]
    async fn a_pull_unpacks_what_it_downloaded() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = packed_tree(tmp.path());
        let len = body.len() as u64;
        let set = crate::engine::remote_cache::RemoteCacheSet::with_backend(
            std::sync::Arc::new(OneObject {
                body,
                fail_after: None,
            }),
            tmp.path().to_path_buf(),
        );
        let sources = set.scratch_sources().await;
        let dir = tmp.path().join("lineage").join("head");
        // A tree of its own, unrelated to `dir`'s: the archive is unpacked from
        // where it landed and never renamed into `dir`, so `remote-tmp` may be
        // on another filesystem than the scratch store.
        let remote_tmp = tempfile::tempdir().expect("remote-tmp");

        let n = pull_snapshot(&sources[0], "k.tar.gz", &dir, remote_tmp.path())
            .await
            .expect("pull");
        assert_eq!(n, len, "reports the bytes downloaded");
        assert_eq!(
            std::fs::read(dir.join("new")).expect("read"),
            b"from the snapshot"
        );
        assert_eq!(
            std::fs::read_dir(tmp.path().join("lineage"))
                .expect("ls lineage")
                .count(),
            1,
            "no temp file is left beside `head`",
        );
        assert_eq!(
            std::fs::read_dir(remote_tmp.path())
                .expect("ls remote-tmp")
                .count(),
            0,
            "the downloaded archive is unlinked once unpacked",
        );
    }

    /// A transfer that dies part way must leave the directory exactly as it was:
    /// the archive is unpacked only once it is whole.
    #[tokio::test]
    async fn a_download_that_dies_midway_leaves_the_dir_untouched() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let body = packed_tree(tmp.path());
        let half = body.len() / 2;
        let set = crate::engine::remote_cache::RemoteCacheSet::with_backend(
            std::sync::Arc::new(OneObject {
                body,
                fail_after: Some(half),
            }),
            tmp.path().to_path_buf(),
        );
        let sources = set.scratch_sources().await;
        let lineage = tmp.path().join("lineage");
        let dir = lineage.join("head");
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("old"), b"was here").expect("write");
        let remote_tmp = tmp.path().join("remote-tmp");
        std::fs::create_dir_all(&remote_tmp).expect("mkdir remote-tmp");

        let err = pull_snapshot(&sources[0], "k.tar.gz", &dir, &remote_tmp)
            .await
            .expect_err("the body fails half way");
        assert!(format!("{err:#}").contains("connection reset"), "{err:#}");

        let names: Vec<_> = std::fs::read_dir(&dir)
            .expect("ls head")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["old"], "nothing was unpacked");
        assert_eq!(std::fs::read(dir.join("old")).expect("read"), b"was here");
        assert_eq!(
            std::fs::read_dir(&lineage).expect("ls lineage").count(),
            1,
            "no temp file is left beside `head`",
        );
        assert_eq!(
            std::fs::read_dir(&remote_tmp)
                .expect("ls remote-tmp")
                .count(),
            0,
            "the partial download is unlinked",
        );
    }

    #[test]
    fn local_meta_round_trips_and_rejects_a_foreign_format() {
        let tmp = tempfile::tempdir().expect("tempdir");
        write_local_meta(tmp.path(), "s", "master", &meta("master", 3, 10));
        assert_eq!(
            read_local_meta(tmp.path(), "s", "master"),
            Some(meta("master", 3, 10))
        );
        // Overwritten in place, through a temp file that does not outlive it.
        write_local_meta(tmp.path(), "s", "master", &meta("master", 5, 10));
        assert_eq!(
            read_local_meta(tmp.path(), "s", "master").map(|m| m.generation),
            Some(5)
        );
        let lineage = crate::engine::scratch_store::lineage_dir(tmp.path(), "s", "master");
        let names: Vec<_> = std::fs::read_dir(&lineage)
            .expect("ls lineage")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(names, ["head.meta"]);

        let mut future = meta("master", 4, 10);
        future.format = SNAPSHOT_FORMAT + 1;
        let p = head_meta_path(tmp.path(), "s", "master");
        std::fs::write(&p, borsh::to_vec(&future).expect("ser")).expect("write");
        assert_eq!(read_local_meta(tmp.path(), "s", "master"), None);
    }

    #[test]
    fn an_absent_local_meta_is_none_rather_than_an_error() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(read_local_meta(tmp.path(), "nope", "master"), None);
    }
}
