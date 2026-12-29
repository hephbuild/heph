//! Remote (shared) cache: an ordered set of object-store backends fronting the
//! local cache. Configured via the `caches:` map in `.hephconfig2`.
//!
//! Semantics (see [`RemoteCacheSet`]):
//! - **write** — push to every writable cache in parallel; within each cache the
//!   manifest is written *last*, so a manifest that appears was complete at
//!   upload time. Blobs are independent objects, though, and a bucket lifecycle
//!   rule can expire them out from under a surviving manifest — hence the
//!   presence check in [`RemoteCacheSet::blobs_exist`].
//! - **read** — try caches one-by-one in ascending-latency order. The first
//!   cache whose manifest is present serves the revision: every blob comes from
//!   that same cache, never spliced across caches.
//!
//! **Reads are lazy.** A remote hit is a *manifest* — it carries every
//! artifact's `hashout`, which is all a dependent needs to compute its own
//! `hashin`. Output blobs transfer only when a caller actually reads
//! them, and only the groups it asked for (see [`Engine::pull_remote_blobs`]).
//! The blobs are still proven obtainable before the hit is announced: by one
//! listing, or by the download itself when the caller reads all of them and they
//! are small (see [`Engine::probe_remote_revision`]).
//! A target resolved purely to feed a dependent's hash — the common case in a
//! fully-cached build — therefore moves a few hundred manifest bytes, not its
//! outputs.
//!
//! **Separate manifest, same bytes.** The remote uses its own [`RemoteManifest`]
//! (object `manifest-v2.borsh`), distinct from the local [`Manifest`]. Each
//! remote artifact records its `encoding`, which is the local blob's: the local
//! cache already compressed what is worth compressing when it wrote it (see
//! [`cache_codec`](crate::engine::cache_codec)), so upload and download copy
//! blobs verbatim and spend no CPU on encoding. Entries an older heph wrote
//! (`manifest-v1.borsh`, gzip) are not read.
//!
//! **Only the manifest is overwritten.** A blob's object name carries the digest
//! of its bytes (`c<digest>.<entry>`, see
//! [`remote_entry_name`](crate::engine::cache_codec::remote_entry_name)), so two
//! uploads of one revision never write different bytes to one object, whichever
//! manifest ends up last names blobs that are all its own, and a download
//! whose bytes do not hash to the name is a miss. The digest differs between
//! two builds of the same output, so nothing looks a blob up by name across
//! manifests: a local artifact is matched with the remote entry describing the
//! same content ([`RemoteRevision::blob`]). A manifest an older heph uploaded
//! names plain `<entry>` objects, which that heph overwrites in place; those are
//! still read, unverified. That read stays for `heph log` on an entry which an
//! older heph mirrored here and whose log is still on the remote only
//! (`Engine::fetch_remote_log`). No build gets there: every key it asks for
//! begins with the name of today's key format, which such an entry's never does.
//!
//! **Streaming.** No blob is ever held whole in memory. Each blob moves through a
//! temp file: on upload the engine copies the local blob into a temp file
//! (synchronous, on the blocking pool — see [`run_codec`]) and the set streams
//! that file to the backend via object_store multipart; on download the set
//! streams the backend object into a temp file and the engine copies it into the
//! local cache. The async path only ever touches `Send` temp files and backend
//! streams, so the synchronous (and partly non-`Send`) local-cache I/O never
//! crosses an `await`.
//!
//! **Background upload.** The engine pushes to the remote on a detached task,
//! tracked by the request's `bg_pending` counter (the same one sandbox cleanup
//! uses), so the CLI/TUI stays open until every upload drains — but the build's
//! critical path doesn't wait on the network.
//!
//! **Scale.** Everything here is sized for a wide fan-out — hundreds of targets
//! pulling and pushing at once — and every unbounded queue in that path is an
//! opportunity to look hung. Three bounds keep it honest:
//! [`REVISION_BLOB_CONCURRENCY`] (blobs in flight per revision),
//! [`MAX_CONCURRENT_UPLOADS`] (background push tasks process-wide), and
//! [`CODEC_SLOTS`] (concurrent compress/decompress, off the runtime workers).
//!
//! Above them sits the per-cache request ceiling
//! ([`RemoteCacheDef::concurrency`]), and that ceiling is **split in two** —
//! metadata requests and bulk blob transfers each get their own slice (see
//! [`META_SLOT_RESERVE`]). They are not interchangeable: a blob stream occupies a
//! request slot for its whole multi-second transfer, while a manifest read is a
//! few hundred bytes on the critical path under the target's per-addr write lock
//! and bounded by [`METADATA_TIMEOUT`]. Sharing one budget lets bulk traffic
//! starve the metadata a build is actually blocked on.

use crate::engine::Engine;
use crate::engine::cache_backend_registry::{
    CORE_SCHEMES, CacheBackendRegistry, MissingBackend, valid_scheme,
};
use crate::engine::cache_codec::{
    self, DigestWriter, Generation, LocalName, local_entry_name_of_remote, logical_entry_name,
    parse_remote_entry_name, remote_entry_name,
};
use crate::engine::cache_credential::{CacheCredentialCell, CacheCredentialState, CacheNeed};
use crate::engine::local_cache::{
    MANIFEST_V3_VERSION, Manifest, ManifestArtifact, ManifestArtifactContentType,
    ManifestArtifactEncoding, ManifestArtifactType,
};
use crate::engine::output_case;
use crate::engine::remote_cache_credential::HTTP_ACCEPTS;
use crate::engine::remote_cache_latency::{UNREACHABLE, load_order, store_order};
use crate::engine::remote_cache_objstore::{self, StoreOptions, cache_env_prefix};
use crate::engine::remote_cache_plugin::PluginCacheBackend;
use anyhow::Context;
use borsh::{BorshDeserialize, BorshSerialize};
use chrono::Utc;
use futures::future::join_all;
use futures::stream::{self, StreamExt, TryStreamExt};
use hconfig::shown_cache_uri;
use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use hplugin::cache_backend::{BackendFailure, CacheBackend, FailureKind};
use hplugin::credential::source::MaterialKindDecl;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync::{OnceCell, Semaphore};
use tracing::{debug, info, warn};

/// Max blobs of a *single* revision transferred concurrently, on both the pull
/// and the push side.
///
/// Fanning a revision out is what makes a multi-output target fast, but it must
/// stay bounded: each in-flight download holds an open temp file plus a live
/// response stream, and each in-flight upload holds an `object_store` multipart
/// buffer (10 MiB per in-flight part; the writer is pinned to one part, so 10
/// MiB). A target with thousands of artifacts, multiplied by the
/// engine's own target-level parallelism, would otherwise run the process out of
/// file descriptors or memory. Requests past this bound simply queue.
pub(crate) const REVISION_BLOB_CONCURRENCY: usize = 32;

/// Max background upload *tasks* in flight process-wide.
///
/// [`Engine::spawn_remote_upload`] detaches one task per newly-cached target, so
/// without a bound a wide build spawns hundreds at once. Each holds a copy of
/// every one of its blobs as a temp file for its whole lifetime, and competes with the
/// critical-path *pulls* for the same per-cache request budget
/// ([`RemoteCacheDef::concurrency`]). Capping the task count bounds temp-disk use
/// and keeps pushes — which are pure background work — from crowding out the
/// pulls a blocked target is actually waiting on. Uploads are network-bound and
/// each fans out to [`REVISION_BLOB_CONCURRENCY`] blobs, so a modest cap still
/// saturates the link.
const MAX_CONCURRENT_UPLOADS: usize = 16;

static UPLOAD_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_UPLOADS));

/// Backstop on one background push, queue wait included.
///
/// Generous — a legitimately large revision over a slow link should finish, not
/// get cut off. It exists only so a wedged push can't hold the process open
/// forever (see [`Engine::spawn_remote_upload`]); abandoning one costs nothing
/// but a remote cache miss next time, since the revision is already local.
const UPLOAD_DEADLINE: Duration = Duration::from_secs(30 * 60);

/// The error of a push that ended without every writable cache having the
/// revision. heph's log says why, for each of them.
const NOT_STORED: &str = "not stored in every remote cache";

/// What became of a revision that was to be pushed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Upload {
    /// Every writable cache has it.
    Stored,
    /// There was nothing to push: no writable cache, no revision, or one that
    /// stays on this host.
    Skipped,
    /// A writable cache has not got it.
    NotStored,
}

/// Age past which a file under `remote-tmp` cannot belong to a live transfer,
/// used by [`sweep_abandoned_temps`].
///
/// The floor is derived: [`UPLOAD_DEADLINE`] bounds the push end to end, queue
/// wait included, and the temp is created inside that bound; the pull side has no
/// deadline of its own but stays fresh because a progressing transfer keeps
/// advancing the temp's mtime, and a *stalled* one is killed by the backend's
/// inactivity bound (see [`CacheBackend::get_to_file`]). Past that, plus the gap between
/// the last byte and the copy into the local cache, a file can only be residue from a run
/// hard-killed before its [`TempBlob`] could be dropped.
///
/// The value sits far above that floor on purpose, because the two directions are
/// not symmetric. Too *large* only delays reclaiming residue — disk, bounded by
/// time rather than by crash count, so a crash loop retains at most this much no
/// matter how often it crashes. Too *small* unlinks a live temp out from under a
/// concurrent heph against the same home, which on the pull side is a hard error
/// rather than a miss. The mtime-freshness premise also assumes the peer is
/// *running*: a suspended laptop or a `SIGSTOP`ed process stops advancing mtime
/// while its transfer is still perfectly live, and only a margin this wide keeps
/// that from looking abandoned.
///
/// Because the `.blob` naming is unchanged, the first run of this binary reclaims
/// what every pre-fix run left behind.
pub(crate) const TEMP_SWEEP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Permits for the synchronous local-cache I/O that brackets every transfer
/// (blobs cross verbatim; nothing is compressed or decompressed here).
///
/// That work is blocking and runs on the blocking pool (see
/// [`run_codec`]), so it is capped at the core count: enough to keep every core
/// busy, few enough that it can't drain the blocking pool that `tokio::fs` also
/// draws from.
static CODEC_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
    Semaphore::new(
        std::thread::available_parallelism()
            .map(|p| p.get())
            .unwrap_or(8),
    )
});

/// Run the synchronous transfer step (copying a blob between the local cache
/// and a temp file) through `hcore::blocking::run`, bounded by [`CODEC_SLOTS`].
///
/// It must **not** run on a runtime worker. Copying a revision's blobs is
/// blocking I/O that takes hundreds of milliseconds to seconds; with
/// hundreds of targets pulling and pushing at once, doing it inline occupies
/// every worker thread and the runtime stops polling *everything* — in-flight
/// transfers, their inactivity deadlines, the TUI. The build looks hung even
/// though no lock is actually deadlocked. (The previous `block_or_inline` did
/// exactly that: inline on Linux, `block_in_place` on macOS.)
///
/// `hcore::blocking` rather than a bare `spawn_blocking` for its concurrency
/// bound — `CODEC_SLOTS` caps this class tighter still.
///
/// The closure is `Send`, but the values it builds are not required to be — the
/// non-`Send` local-cache reader/writer is created and dropped entirely inside
/// it and never crosses an `await`.
async fn run_codec<F, R>(what: &'static str, f: F) -> anyhow::Result<R>
where
    F: FnOnce() -> anyhow::Result<R> + Send + 'static,
    R: Send + 'static,
{
    // Observe before queueing, so "saturated" times the wait rather than the
    // moment a permit came free. `codec` is declared by `diag::global()` and was
    // never fed, so its saturation was structurally unreportable.
    let d = crate::engine::diag::global();
    let codec = d.limiter("codec");
    // Idempotent, so arming it here costs one atomic load per call and saves a
    // separate one-time hook. `CODEC_SLOTS` is a process-wide static, so the
    // closure captures nothing.
    codec.attach_gauge(|| CODEC_SLOTS.available_permits());
    codec.observe(CODEC_SLOTS.available_permits(), d.now_ms());
    let _permit = CODEC_SLOTS
        .acquire()
        .await
        .with_context(|| format!("acquire remote cache codec slot for {what}"))?;
    hcore::blocking::run(f)
        .await
        .with_context(|| format!("remote cache {what}"))
}

/// Extension every transient blob under `remote-tmp` carries, so the sweep can
/// tell its own residue from anything else that ends up in the directory.
const TEMP_BLOB_EXT: &str = "blob";

/// A transient file under `remote-tmp`, unlinked when dropped.
///
/// Every temp here is consumed and discarded within the operation that made it —
/// none is ever promoted to a final path — so the guard is unconditional and
/// needs no disarm, and the directory may sit on any filesystem: nothing is
/// renamed out of it. A scratch snapshot's archive is one too
/// (`scratch_remote`): packed here and uploaded by path, or downloaded here
/// and unpacked from it.
///
/// It has to be RAII rather than a `remove_file` on each exit, because most of
/// the exits are not `return`s. The future can be dropped at any `await`: a
/// sibling in the same [`REVISION_BLOB_CONCURRENCY`] `buffered` stream failed,
/// the request was cancelled, or the whole background push was abandoned at
/// [`UPLOAD_DEADLINE`]. A [`run_codec`] closure that nobody is waiting for is the
/// sharp case — it still runs to completion on the blocking pool, so the
/// abandoned copy leaves behind a *complete* file. Nothing else deletes these
/// (the age-gated [`sweep_abandoned_temps`] is a crash backstop, not a mechanism),
/// so a missed path is disk that leaks past the process.
#[derive(Debug)]
pub(crate) struct TempBlob(PathBuf);

impl TempBlob {
    /// A fresh unique path under `dir`. The file itself is created by the caller;
    /// dropping a `TempBlob` whose file was never created is a no-op.
    pub(crate) fn new(dir: &Path) -> Self {
        Self(dir.join(format!("{}.{TEMP_BLOB_EXT}", uuid::Uuid::new_v4())))
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempBlob {
    fn drop(&mut self) {
        // A guard that cannot unlink is the exact failure this type exists to
        // prevent, and the sweep won't look at the file for another
        // `TEMP_SWEEP_AGE` — say so rather than swallowing it. `NotFound` is
        // ordinary: the path is reserved before the file is created.
        if let Err(e) = std::fs::remove_file(&self.0)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            debug!(
                error = %e,
                path = %self.0.display(),
                "could not reclaim a remote cache temp blob",
            );
        }
    }
}

/// Remove temp blobs left by runs that died before their [`TempBlob`] could be
/// dropped (SIGKILL, panic-abort, power loss) — nothing else reclaims those.
///
/// Age-gated on purpose, and best-effort throughout: the temp dir is shared by
/// every heph process against this home, so an unconditional sweep would delete a
/// concurrent run's live temps — and for a pull, a temp vanishing mid-transfer is
/// a fatal error, not a miss. See [`TEMP_SWEEP_AGE`].
pub(crate) fn sweep_abandoned_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // "Now" comes from the directory's own filesystem, not the process clock.
    // The two can disagree — an NFS server running behind, a laptop resumed from
    // sleep — and comparing across them can read a *live* temp as provably old.
    // Deleting one out from under a transfer is not a miss on that pull, it is a
    // hard error. Same clock on both sides, and any skew cancels.
    let now = match sweep_clock(dir) {
        Some(now) => now,
        None => {
            debug!(dir = %dir.display(), "no usable mtime clock; skipping temp sweep");
            return;
        }
    };
    let (mut swept, mut kept, mut failed) = (0usize, 0usize, 0usize);
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != TEMP_BLOB_EXT) {
            continue;
        }
        // Unreadable metadata or an mtime in the future both read as "not
        // provably old" — keep it.
        let abandoned = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age >= TEMP_SWEEP_AGE);
        if !abandoned {
            kept += 1;
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => swept += 1,
            // A `.blob` directory, EPERM, an immutable flag: nothing will ever
            // reclaim it and the sweep is the only thing that looks, so it has to
            // be said out loud rather than counted as kept.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                failed += 1;
                debug!(
                    error = %e,
                    path = %path.display(),
                    "could not reclaim an abandoned remote cache temp blob",
                );
            }
        }
    }
    if swept > 0 || failed > 0 {
        debug!(
            swept,
            kept,
            failed,
            dir = %dir.display(),
            "reclaimed abandoned remote cache temp blobs",
        );
    }
}

/// The current time as `dir`'s own filesystem records it, by writing a file there
/// and reading back its mtime.
///
/// Deliberately not [`std::time::SystemTime::now`] — see [`sweep_abandoned_temps`].
/// The name is outside [`TEMP_BLOB_EXT`], so a concurrent sweep never treats it as
/// residue; two processes racing on it only overwrite each other's timestamp,
/// which is all either one wanted.
fn sweep_clock(dir: &Path) -> Option<std::time::SystemTime> {
    let probe = dir.join(".sweep-clock");
    let now = std::fs::File::create(&probe)
        .and_then(|f| f.metadata()?.modified())
        .ok();
    drop(std::fs::remove_file(&probe));
    now
}

/// One cache entry from `caches:` — name plus URI, permissions, and request cap.
///
/// Credentials are not part of it: they come from the cache's `credential`, or
/// the environment — the backend's own namespace, or this cache's own
/// `HEPH_CACHE_<NAME>_*` namespace, which is why `name` is load-bearing beyond
/// diagnostics.
/// Plain data so it can live in [`crate::engine::Config`] (Clone/Debug/PartialEq).
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteCacheDef {
    pub name: String,
    pub uri: String,
    pub read: bool,
    pub write: bool,
    /// Max in-flight requests to this cache (object_store `LimitStore`).
    pub concurrency: usize,
    /// `caches.<name>.endpoint`: passed to the plugin's backend as the
    /// option `endpoint` ([`Self::backend_options`]). Core's own schemes
    /// take none — see [`StoreOptions`].
    pub endpoint: Option<String>,
    /// `caches.<name>.region`: as `endpoint`, the option `region`.
    pub region: Option<String>,
    /// The credential whose material signs this cache's requests, in place of
    /// the environment. Fetched lazily at the cache's first remote lookup; see
    /// `cache_credential`.
    pub credential: Option<Addr>,
}

/// Every key [`RemoteCacheDef::backend_options`] can hand a backend: a
/// backend's https host rewrite may name no other option, since a cache could
/// never be written with it.
pub(crate) const BACKEND_OPTION_KEYS: [&str; 2] = ["endpoint", "region"];

impl RemoteCacheDef {
    /// The options a plugin backend gets, by key: each of the cache's
    /// backend settings that is set, under its `.hephconfig` key. Opaque to
    /// core; the backend parses them and refuses a key it does not take.
    pub fn backend_options(&self) -> std::collections::BTreeMap<String, String> {
        let [endpoint, region] = BACKEND_OPTION_KEYS;
        [(endpoint, &self.endpoint), (region, &self.region)]
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_owned(), value.clone()?)))
            .collect()
    }

    /// Coarse kind of core's own backend for the URI scheme — `http`, `file`,
    /// `memory`, or `other` for a scheme core does not serve (a plugin
    /// backend's kind is its declaration's `kind_label`; see
    /// [`Engine::remote_cache_kinds`]). The bucket/host/path is dropped, so
    /// this is non-PII and safe to report in telemetry.
    pub fn backend_kind(&self) -> &'static str {
        match self.scheme().as_str() {
            "http" | "https" => "http",
            "file" => "file",
            "memory" => "memory",
            _ => "other",
        }
    }

    /// The URI's scheme, lower case; empty when it has none.
    pub(crate) fn scheme(&self) -> String {
        self.uri
            .split_once("://")
            .map(|(s, _)| s.to_ascii_lowercase())
            .unwrap_or_default()
    }

    /// The URI's scheme when a plugin must serve it: not one of core's
    /// ([`CORE_SCHEMES`]). `None` for a URI with no scheme, which core's own
    /// backend refuses with its own message. So is text that cannot be a
    /// scheme: in `user:password@host/?to=a://b` it is a login, and the error
    /// for a missing backend names the scheme.
    pub(crate) fn plugin_scheme(&self) -> Option<String> {
        self.uri
            .split_once("://")
            .map(|(s, _)| s.to_ascii_lowercase())
            .filter(|s| valid_scheme(s) && !CORE_SCHEMES.contains(&s.as_str()))
    }
}

/// The URI and the endpoint without what may be a password
/// ([`shown_cache_uri`]).
impl std::fmt::Debug for RemoteCacheDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            name,
            uri,
            read,
            write,
            concurrency,
            endpoint,
            region,
            credential,
        } = self;
        f.debug_struct("RemoteCacheDef")
            .field("name", name)
            .field("uri", &shown_cache_uri(uri))
            .field("read", read)
            .field("write", write)
            .field("concurrency", concurrency)
            .field("endpoint", &endpoint.as_deref().map(shown_cache_uri))
            .field("region", region)
            .field("credential", credential)
            .finish()
    }
}

/// Requests reserved for *metadata* — manifest reads and blob presence checks,
/// including the small downloads that stand in for one
/// ([`Engine::download_as_proof`]) — out of a cache's request budget
/// ([`RemoteCacheDef::concurrency`]).
///
/// Metadata and bulk blob transfers are not interchangeable, so they must not
/// share one budget. A blob download holds its request slot for the entire
/// stream — seconds to minutes; a manifest read is a few hundred bytes, sits on
/// the critical path under the target's per-addr **write** lock, and is bounded
/// by [`METADATA_TIMEOUT`].
///
/// Pooled together the bulk traffic wins and the build loses: a wide `//...` over
/// a fully-cached graph resolves thousands of targets at once, every request slot
/// fills with blob streams, and each queued manifest read waits out its whole
/// 60s timeout *without ever reaching the network*. Three of those in a row trip
/// the breaker below and a perfectly healthy cache drops out of the run — the
/// build then rebuilds everything from scratch and looks hung.
///
/// So metadata gets a reserve of its own that a blob stream can never occupy.
///
/// This is a **floor, not a ceiling**. An earlier version partitioned the budget
/// outright — metadata could use only these slots even while every bulk slot sat
/// idle. That inverts on a metadata-heavy run: resolving a fully-cached graph is
/// almost entirely manifest reads and presence checks (a target whose manifest is
/// local but whose blobs are not still has to ask the remote), so a build would
/// serialize thousands of targets through 32 slots while 224 went unused. See
/// [`ConfiguredCache::meta_op`] for how the floor is preserved without the cap.
const META_SLOT_RESERVE: usize = 32;

/// Split a cache's request budget into `(metadata reserve, shared pool)` slot
/// counts.
///
/// The reserve is [`META_SLOT_RESERVE`], or half the budget when that is smaller,
/// so a deliberately tiny `concurrency` still leaves room for both classes.
///
/// The two sum to the budget, so the store's own request cap (`LimitStore`) is
/// never the binding constraint and therefore never a place where the two
/// classes contend again — but that holds only while **one slot means one store
/// request**. A multipart writer left at `object_store`'s default concurrency
/// takes a store permit per in-flight part, and one blob slot silently becomes
/// eight; see `ObjStoreBackend`'s multipart writer, which pins it to one.
fn split_request_budget(concurrency: usize) -> (usize, usize) {
    let total = concurrency.max(2);
    let reserve = META_SLOT_RESERVE.min(total / 2).max(1);
    (reserve, (total - reserve).max(1))
}

/// After this many consecutive failures a cache is circuit-broken: skipped
/// without further network calls or log lines. Stops a down or misconfigured
/// (e.g. auth-failing) cache from slowing every target and flooding the logs on a
/// wide build.
const FAILURE_THRESHOLD: usize = 3;

/// How long the breaker stays open the first time it trips, doubling on each
/// consecutive trip up to [`BREAKER_COOLDOWN_MAX`].
///
/// The breaker is a *pause*, not a death sentence. Tripping it permanently means
/// three transient errors early in a long build cost the remote cache for the
/// whole run — every later target rebuilds and re-uploads, which is far more
/// expensive than retrying. Backing off exponentially keeps a genuinely dead or
/// misconfigured cache cheap (a handful of probes over the run) while letting a
/// blip heal.
const BREAKER_COOLDOWN: Duration = Duration::from_secs(15);

/// Ceiling on the exponential breaker backoff.
const BREAKER_COOLDOWN_MAX: Duration = Duration::from_secs(5 * 60);

/// Monotonic base for the breaker's cooldown arithmetic. `tokio::time::Instant`
/// (not `std`) so `tokio::time::pause` can drive it in tests.
static PROCESS_START: LazyLock<tokio::time::Instant> = LazyLock::new(tokio::time::Instant::now);

fn elapsed_ms() -> u64 {
    u64::try_from(PROCESS_START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The one-line warning for an auth failure that disables cache `cache`: what
/// failed and why, as briefly as the error allows; what that costs; and the
/// backend's [`auth_remedy`] when it has one, last, so the command copies
/// cleanly.
///
/// The full cause chain is logged separately at debug. A refusal's reason is
/// the response body the server sent — a token endpoint's multi-line JSON, an
/// object store's XML error document — which otherwise dominates the warning; when the
/// warning shows less than the whole chain it says how to see the rest.
///
/// The [`BackendFailure`] marker that typed the failure is left out of the
/// chain: it is the kind, not a cause, and the backend's own words say the
/// same thing.
///
/// A cache with no `credential:` is sent unsigned, so a refusal may be a
/// store that wants signing: the warning ends with what `unsigned` says
/// about it ([`Unsigned`]). The hint comes after the error text, which alone
/// is cut to [`WARNING_DETAIL_MAX_CHARS`], so a long error never cuts it.
///
/// [`auth_remedy`]: ConfiguredCache::auth_remedy
pub(crate) fn auth_warning(
    cache: &str,
    e: &anyhow::Error,
    remedy: Option<&str>,
    unsigned: &Unsigned,
) -> String {
    let (reason, condensed) = match refusal_reason(e) {
        Some(reason) => (reason, true),
        None => scrubbed_line(&chain_without_marker(e)),
    };
    let mut msg = format!(
        "remote cache {cache:?}: authentication failed ({reason}); \
         builds continue without it for the rest of this run"
    );
    if condensed {
        msg.push_str(" (HEPH_LOG=debug shows the full error)");
    }
    msg.push('.');
    if let Some(remedy) = remedy {
        msg.push_str(" To sign in again, run `");
        // A backend's own words of when it was opened, and heph may know more secrets by now.
        msg.push_str(&crate::engine::failure_record::scrub_live(remedy));
        msg.push('`');
    }
    match unsigned {
        Unsigned::No => {}
        Unsigned::Https => msg.push_str(UNSIGNED_HTTPS_HINT),
        Unsigned::Plugin { accepts } => {
            msg.push_str(UNSIGNED_PLUGIN_HINT);
            push_credential_remedy(&mut msg, accepts);
        }
    }
    msg
}

/// The one-line warning for the first failure of a cache at `op` that is not
/// an auth failure.
///
/// `chain_message` is the cause chain with each cause once, no backtrace
/// (`{e:?}` would dump the full `Caused by:` ladder plus a process backtrace);
/// `scrubbed_line` keeps a response body it carries from taking over the
/// warning. The whole chain goes to debug.
fn unavailable_warning(op: &str, e: &anyhow::Error) -> String {
    let (detail, cut) = scrubbed_line(&hcore::hmemoizer::chain_message(e));
    let more = if cut {
        " (HEPH_LOG=debug shows the full error)"
    } else {
        ""
    };
    format!(
        "remote cache unavailable, skipping it for {op}: {detail}{more}. Further errors for \
         this cache are suppressed."
    )
}

/// How to sign a plugin cache's requests: name a credential yielding one of
/// `accepts`, the material kinds its backend takes, in its order.
fn push_credential_remedy(msg: &mut String, accepts: &[String]) {
    msg.push_str("name an `auth.credential` target with ");
    for (i, kind) in accepts.iter().enumerate() {
        if i > 0 {
            msg.push_str(" or ");
        }
        msg.push('`');
        msg.push_str(kind);
        msg.push('`');
    }
    msg.push_str(" material as `credential:` under the cache in .hephconfig");
}

/// A cache with `write: true` and no `credential:`, served by a plugin
/// backend that takes one ([`Unsigned::Plugin`]): its uploads would go out
/// unsigned ([`OpenRequest::credentialed`]), the store would refuse the first,
/// and the cache would be off for the rest of every run. Refused when the
/// caches are built instead, before any target runs: fatal, or the cache left
/// out with a warning, as [`MissingBackend`] says.
///
/// Core's own `https://` backend is not refused: a self-hosted HTTP cache may
/// take anonymous writes.
///
/// [`OpenRequest::credentialed`]: hplugin::cache_backend::OpenRequest::credentialed
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsignedWriteCache {
    /// The cache's name in `caches:`.
    pub cache: String,
    /// The material kinds its backend takes from a credential, in its order
    /// of preference.
    pub accepts: Vec<String>,
}

impl UnsignedWriteCache {
    /// The refusal for `def`, served by a plugin backend taking `accepts`.
    pub(crate) fn of(def: &RemoteCacheDef, accepts: &[String]) -> Option<Self> {
        if !def.write {
            return None;
        }
        match Unsigned::of(def, Some(accepts)) {
            Unsigned::Plugin { accepts } => Some(Self {
                cache: def.name.clone(),
                accepts,
            }),
            Unsigned::No | Unsigned::Https => None,
        }
    }

    /// What is wrong, without the remedy.
    pub fn headline(&self) -> String {
        format!(
            "remote cache `{}` has `write: true` but no `credential:`, so its uploads would go \
             out unsigned",
            self.cache
        )
    }

    /// The two ways out: a credential, or a cache that only reads.
    fn remedy(&self) -> String {
        let mut msg = String::from("to sign them, ");
        push_credential_remedy(&mut msg, &self.accepts);
        msg.push_str(", or set `write: false` on the cache to only read from it");
        msg
    }

    /// The short warning for a cache a lenient command leaves out: the
    /// remedy is the fatal message's, which the commands that need the cache
    /// print.
    pub(crate) fn skipped(&self) -> String {
        format!(
            "remote cache `{}` skipped: it has `write: true` but no `credential:`",
            self.cache
        )
    }
}

impl std::fmt::Display for UnsignedWriteCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.headline(), self.remedy())
    }
}

impl std::error::Error for UnsignedWriteCache {}

/// Whether a cache's requests go out unsigned, and so what the end of its
/// [`auth_warning`] says about signing them. Worked out once, when the cache
/// is configured.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unsigned {
    /// Signed with the cache's credential, or a store with nothing to sign
    /// (`file://`, `memory://`, plain `http://`): no hint.
    No,
    /// Core's HTTP backend over `https://` with no `credential:`: the host
    /// may be a cloud object store whose plugin is not configured (one that
    /// is refuses such a URI at startup).
    Https,
    /// A plugin's backend with no `credential:`. The backend sends it
    /// unsigned ([`OpenRequest::credentialed`]); `accepts` are the material
    /// kinds it takes from a credential, in its order of preference.
    ///
    /// [`OpenRequest::credentialed`]: hplugin::cache_backend::OpenRequest::credentialed
    Plugin { accepts: Vec<String> },
}

impl Unsigned {
    /// What `def` sends unsigned. `accepts`: the material kinds of the plugin
    /// backend serving it, `None` for core's own backend.
    fn of(def: &RemoteCacheDef, accepts: Option<&[String]>) -> Self {
        if def.credential.is_some() {
            return Self::No;
        }
        match accepts {
            // A backend that takes no credential has nothing to suggest.
            Some([]) => Self::No,
            Some(accepts) => Self::Plugin {
                accepts: accepts.to_vec(),
            },
            None if def
                .uri
                .get(..8)
                .is_some_and(|s| s.eq_ignore_ascii_case("https://")) =>
            {
                Self::Https
            }
            None => Self::No,
        }
    }
}

/// The end of [`auth_warning`] for an `https://` cache sent unsigned.
const UNSIGNED_HTTPS_HINT: &str = " The cache has no `credential:`, so its requests are \
    unsigned: if its host is a cloud object store, write the URI on the scheme the store's \
    plugin serves and add that plugin to `plugins:` (`heph tool plugin list` lists the schemes \
    each configured plugin serves)";

/// The start of [`auth_warning`]'s end for a plugin cache sent unsigned;
/// the kinds the backend accepts follow.
const UNSIGNED_PLUGIN_HINT: &str = " The cache has no `credential:`, so its requests are \
    unsigned: to sign them, ";

/// Longest error text a warning carries, in chars. A response body the
/// reason parser does not recognize (a proxy's HTML page) can be kilobytes.
const WARNING_DETAIL_MAX_CHARS: usize = 300;

/// [`one_line`] of a text scrubbed of the secrets this process holds, before
/// the cut can halve one: a store, a backend or a login command may quote the
/// credential it refuses. For where no request is at hand to say what it knows.
pub(crate) fn scrubbed_line(text: &str) -> (String, bool) {
    one_line(&crate::engine::failure_record::scrub_live(text))
}

/// `e`'s whole cause chain, for a line at debug. `HEPH_LOG` shows that to a person, and writes it to
/// a log that they may send on, so it is scrubbed as [`scrubbed_line`].
fn scrubbed_chain(e: &anyhow::Error) -> String {
    crate::engine::failure_record::scrub_live(&hcore::hmemoizer::chain_message(e)).into_owned()
}

/// `text` on one line, cut to [`WARNING_DETAIL_MAX_CHARS`] with a trailing `…`;
/// and whether anything was cut.
pub(crate) fn one_line(text: &str) -> (String, bool) {
    let mut out = String::with_capacity(text.len().min(WARNING_DETAIL_MAX_CHARS * 4));
    let mut chars = 0;
    for word in text.split_whitespace() {
        let sep = (!out.is_empty()).then_some(' ');
        for c in sep.into_iter().chain(word.chars()) {
            if chars >= WARNING_DETAIL_MAX_CHARS {
                out.push('…');
                return (out, true);
            }
            out.push(c);
            chars += 1;
        }
    }
    (out, false)
}

/// The server's own words for a refusal, read from the response body at the
/// tail of the innermost link (object_store reports a refused request as
/// `…400 Bad Request: <body>`), in the shapes the supported stores answer with:
///
/// - an OAuth 2.0 token endpoint (RFC 6749 §5.2):
///   `{"error": "invalid_grant", "error_description": "…"}`;
/// - a JSON API error envelope: `{"error": {"code": 403, "message": "…"}}`;
/// - an XML error document: `<Error><Code>…</Code><Message>…</Message></Error>`.
///
/// `None` for anything else, and the caller falls back to the cause chain.
fn refusal_reason(e: &anyhow::Error) -> Option<String> {
    let last = e.chain().last()?.to_string();
    let reason = json_reason(&last).or_else(|| xml_reason(&last))?;
    // Collapse the body's line breaks and indentation: the warning is one line.
    Some(scrubbed_line(&reason).0)
}

fn json_reason(text: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum ErrorField {
        OAuth(String),
        Api { message: String },
    }
    #[derive(serde::Deserialize)]
    struct Body {
        error: ErrorField,
        error_description: Option<String>,
    }
    let body: Body = serde_json::from_str(text.get(text.find('{')?..)?).ok()?;
    Some(match (body.error, body.error_description) {
        (ErrorField::OAuth(code), Some(d)) if !d.trim().is_empty() => format!("{code}: {d}"),
        (ErrorField::OAuth(code), _) => code,
        (ErrorField::Api { message }, _) => message,
    })
}

fn xml_reason(text: &str) -> Option<String> {
    let element = |name: &str| {
        let (_, rest) = text.split_once(&format!("<{name}>"))?;
        let (value, _) = rest.split_once(&format!("</{name}>"))?;
        Some(value.trim()).filter(|v| !v.is_empty())
    };
    let code = element("Code")?;
    Some(match element("Message") {
        Some(message) => format!("{code}: {message}"),
        None => code.to_owned(),
    })
}

/// `e`'s cause chain joined with `": "`, as
/// [`hcore::hmemoizer::chain_message`] writes it, without the
/// [`BackendFailure`] wrapper's own link: the contexts around it, then the
/// backend's error it wraps (its `source`). The link is recognized by type,
/// never by its text.
fn chain_without_marker(e: &anyhow::Error) -> String {
    let mut out = String::new();
    for link in e.chain() {
        if link.is::<BackendFailure>() {
            continue;
        }
        let text = link.to_string();
        if text.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str(": ");
        }
        out.push_str(&text);
    }
    out
}

/// Whether the store refused the credential: the backend typed `e` as
/// [`FailureKind::Auth`] (a 401/403, or a credential that could not be
/// obtained for a reason other than the network — an expired login, a revoked
/// key, an unreadable credential file).
///
/// Unlike every other failure this does not heal within a run — the user has to
/// log in again — so the breaker does not back off and re-probe on it: the
/// first one disables the cache for the rest of the run.
pub(crate) fn is_auth_failure(e: &anyhow::Error) -> bool {
    BackendFailure::kind_of(e) == FailureKind::Auth
}

/// Per-cache failure tracking. The first error for a cache is logged once, then
/// every later error is suppressed; after [`FAILURE_THRESHOLD`] consecutive
/// failures the cache is paused for a backing-off cooldown so we stop hitting it
/// at all. A success resets the consecutive-failure run *and* the backoff.
///
/// An [auth failure](is_auth_failure) skips all of that: the cache is disabled
/// for the rest of the run on the first one, and no later success re-arms it.
#[derive(Default)]
struct CacheHealth {
    warned: AtomicBool,
    /// Set by the first auth failure; the cache is skipped from then on.
    auth_failed: AtomicBool,
    consecutive_failures: AtomicUsize,
    /// Milliseconds since [`PROCESS_START`] until which the breaker stays open;
    /// `0` when the cache has never tripped.
    disabled_until_ms: AtomicU64,
    /// Cooldown to apply on the next trip, in milliseconds; `0` before the first.
    cooldown_ms: AtomicU64,
}

/// A configured cache: its definition, the constructed backend, its health, and
/// its request budget (see [`META_SLOT_RESERVE`]).
struct ConfiguredCache {
    def: RemoteCacheDef,
    backend: Arc<dyn CacheBackend>,
    /// The command that renews the backend's credential (`cloud login`), shown
    /// when it is refused. Only for a credential with a known way to renew it
    /// — a CLI login — and `None` otherwise: a remedy that is a guess sends the
    /// user the wrong way. Shared with a plugin backend, which learns it when
    /// it opens, on the cache's first operation.
    remedy: Arc<std::sync::OnceLock<String>>,
    health: CacheHealth,
    /// Metadata-only permits. Nothing bulk may take one, so a manifest read can
    /// always find a slot that no blob stream is sitting on.
    meta_reserve: Semaphore,
    /// The rest of the budget. Blob transfers draw only from here; metadata
    /// borrows from here first, so idle bulk capacity is usable.
    shared_slots: Semaphore,
    /// Set when the cache names a credential: the cache is skipped until the
    /// credential's first fetch enables it.
    credential: Option<Arc<CacheCredentialCell>>,
    /// Whether its requests go out unsigned, for its auth warning.
    unsigned: Unsigned,
}

impl ConfiguredCache {
    /// A cache over `backend`, with a fresh credential cell when `def` names a
    /// credential. A test's backend reads no cell; production goes through
    /// [`Self::with_credential`] so the backend's client and the set share one.
    #[cfg(test)]
    fn new(def: RemoteCacheDef, backend: impl stub::IntoBackend) -> Self {
        let credential = def.credential.as_ref().map(|addr| {
            CacheCredentialCell::new(
                &def.name,
                addr,
                crate::engine::remote_cache_credential::Accepts::http_for_tests(),
            )
        });
        Self::with_credential(
            def,
            backend.into_backend(),
            Arc::default(),
            credential,
            None,
        )
    }

    /// A cache over `backend`, whose client reads `credential` (the cell made
    /// by [`CacheCredentialCell::for_def`] for `def`), with the backend's
    /// sign-in `remedy`. `accepts`: the material kinds of the plugin backend
    /// serving it, `None` for core's own.
    fn with_credential(
        def: RemoteCacheDef,
        backend: Arc<dyn CacheBackend>,
        remedy: Arc<std::sync::OnceLock<String>>,
        credential: Option<Arc<CacheCredentialCell>>,
        accepts: Option<&[String]>,
    ) -> Self {
        let (reserve, shared) = split_request_budget(def.concurrency);
        let unsigned = Unsigned::of(&def, accepts);
        Self {
            def,
            backend,
            remedy,
            health: CacheHealth::default(),
            meta_reserve: Semaphore::new(reserve),
            shared_slots: Semaphore::new(shared),
            credential,
            unsigned,
        }
    }

    /// Run one metadata request — manifest read/write, revision listing, blob
    /// presence — under the cache's metadata reserve and a hard
    /// [`METADATA_TIMEOUT`].
    ///
    /// The slot is taken **before** the clock starts. The timeout is a liveness
    /// bound on the request; charging it for time spent queued turns ordinary
    /// backpressure into a fake failure, and three of those trip the breaker and
    /// cost the whole run its cache. Queue time is bounded instead by *where* we
    /// queue, below.
    ///
    /// Slot order — the shared pool first, the reserve only as a fallback:
    ///
    /// - `try_acquire` on the shared pool, never `acquire`. A success means bulk
    ///   capacity was idle and we borrow it, which is what lets a metadata-heavy
    ///   run use the whole budget instead of [`META_SLOT_RESERVE`] of it. It is a
    ///   non-blocking barge, so we never *wait* behind a blob stream.
    /// - On failure — bulk is saturated — fall back to the metadata reserve and
    ///   wait there. Nothing bulk can hold one of those, so anything ahead of us
    ///   is another short metadata request. That is the [`META_SLOT_RESERVE`]
    ///   guarantee, and it is the reason the fallback order is not the other way
    ///   round: draining the reserve first would leave later metadata queued on
    ///   the shared pool, behind exactly the multi-GiB transfers this reserve
    ///   exists to avoid.
    ///
    /// The timeout also has to be *ours*: object_store's own budget
    /// (`retry_config`) is sized for resuming multi-GiB blobs, so left to it a
    /// wedged metadata request parks the target — and everything waiting on it —
    /// for minutes.
    async fn meta_op<T, F>(&self, what: &str, fut: F) -> anyhow::Result<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        let _slot = match self.shared_slots.try_acquire() {
            Ok(slot) => slot,
            Err(_) => {
                // Bulk is full and we are about to queue on the reserve. This is
                // the limiter worth reporting: metadata never *waits* on
                // `shared_slots` (it barges with `try_acquire`), so a gauge there
                // reads zero during exactly the metadata starvation it would be
                // meant to catch.
                let d = crate::engine::diag::global();
                d.limiter("remote-cache-metadata")
                    .observe(self.meta_reserve.available_permits(), d.now_ms());
                self.meta_reserve
                    .acquire()
                    .await
                    .with_context(|| format!("acquire remote cache metadata slot for {what}"))?
            }
        };
        tokio::time::timeout(METADATA_TIMEOUT, fut)
            .await
            .with_context(|| format!("{what} timed out after {METADATA_TIMEOUT:?}"))?
    }

    /// A slot from the bulk half of the request budget, for a transfer of the
    /// object `id`, held for as long as its bytes move. Reported to the
    /// saturation watchdog before queueing (see [`observe_transfer_slots`]).
    ///
    /// Keeping transfers out of the metadata reserve is what stops a wide pull
    /// from starving the manifest reads and presence checks that decide every
    /// other target's hit (see [`META_SLOT_RESERVE`]).
    async fn bulk_slot(&self, id: &str) -> anyhow::Result<tokio::sync::SemaphorePermit<'_>> {
        observe_transfer_slots(self);
        self.shared_slots
            .acquire()
            .await
            .with_context(|| format!("acquire remote cache blob slot for {id}"))
    }

    /// Whether the cache's breaker is currently open and it should be skipped.
    fn broken(&self) -> bool {
        if self.health.auth_failed.load(Ordering::Relaxed) {
            return true;
        }
        // Not yet enabled is a skip, not an error: nothing here reaches
        // `note_err`, so it never counts toward the breaker.
        if self.awaiting_credential() {
            return true;
        }
        let until = self.health.disabled_until_ms.load(Ordering::Relaxed);
        until != 0 && elapsed_ms() < until
    }

    /// The command that renews what this cache signs with: its credential's
    /// sign-in when it names one, else the backend's own.
    fn auth_remedy(&self) -> Option<&str> {
        match &self.credential {
            Some(cell) => Some(cell.remedy()),
            None => self.remedy.get().map(String::as_str),
        }
    }

    /// Whether a credentialed cache is still waiting for its first fetch, or
    /// was disabled by it: skipped, never counted as a failure.
    fn awaiting_credential(&self) -> bool {
        self.credential.as_ref().is_some_and(|c| !c.enabled())
    }

    /// A successful op clears the consecutive-failure run and re-arms the
    /// breaker: the cache has demonstrably recovered, so the next outage starts
    /// its backoff from scratch rather than inheriting the old one.
    fn note_ok(&self) {
        self.health.consecutive_failures.store(0, Ordering::Relaxed);
        self.health.disabled_until_ms.store(0, Ordering::Relaxed);
        self.health.cooldown_ms.store(0, Ordering::Relaxed);
    }

    /// Record a failed op: warn exactly once per cache, suppress the rest, and
    /// trip the breaker after [`FAILURE_THRESHOLD`] consecutive failures — or
    /// disable the cache outright on an [auth failure](is_auth_failure).
    fn note_err(&self, op: &str, e: &anyhow::Error) {
        // An operation the cache's credential made it skip says nothing about
        // the cache: it is counted on the credential's cell, never here (D33).
        if crate::engine::cache_credential::is_credential_skip(e) {
            return;
        }
        if is_auth_failure(e) {
            // Retrying cannot fix a rejected credential, so there is no
            // backoff: every probe would fail the same way, add its latency to
            // a target, and repeat the warning. Ops already in flight land here
            // too and stay quiet.
            self.health.warned.store(true, Ordering::Relaxed);
            if !self.health.auth_failed.swap(true, Ordering::Relaxed) {
                // `auth_warning` stays one tested string; the fields carry
                // what a log filter needs.
                warn!(
                    cache = %self.def.name,
                    op,
                    "{}",
                    auth_warning(&self.def.name, e, self.auth_remedy(), &self.unsigned),
                );
                debug!(
                    cache = %self.def.name,
                    op,
                    error = %scrubbed_chain(e),
                    "remote cache authentication failure",
                );
            }
            return;
        }
        if !self.health.warned.swap(true, Ordering::Relaxed) {
            warn!(cache = %self.def.name, op, "{}", unavailable_warning(op, e));
            debug!(
                cache = %self.def.name,
                op,
                error = %scrubbed_chain(e),
                "remote cache unavailable",
            );
        }
        let n = self
            .health
            .consecutive_failures
            .fetch_add(1, Ordering::Relaxed)
            + 1;
        if n >= FAILURE_THRESHOLD && !self.broken() {
            // Double the previous cooldown (starting at `BREAKER_COOLDOWN`), so a
            // cache that keeps failing is probed ever more rarely while a blip
            // costs one short pause.
            let prev = self.health.cooldown_ms.load(Ordering::Relaxed);
            let cooldown = if prev == 0 {
                u64::try_from(BREAKER_COOLDOWN.as_millis()).unwrap_or(u64::MAX)
            } else {
                prev.saturating_mul(2)
            }
            .min(u64::try_from(BREAKER_COOLDOWN_MAX.as_millis()).unwrap_or(u64::MAX));
            self.health.cooldown_ms.store(cooldown, Ordering::Relaxed);
            self.health
                .disabled_until_ms
                .store(elapsed_ms().saturating_add(cooldown), Ordering::Relaxed);
            // Start the next window clean so recovery needs only one success, and
            // a still-broken cache needs another full run of failures to re-trip.
            self.health.consecutive_failures.store(0, Ordering::Relaxed);
            warn!(
                cache = %self.def.name,
                "remote cache paused for {:?} after {n} consecutive failures",
                Duration::from_millis(cooldown),
            );
        }
    }

    /// Probe round-trip latency: one warmup call (discarded — it pays the
    /// connection/TLS setup cost that would otherwise skew the first sample),
    /// then [`LATENCY_SAMPLES`] consecutive measured calls reduced to their
    /// median (resists a one-off spike). Any probe failing aborts the whole
    /// measurement with that error.
    async fn probe_latency(&self) -> anyhow::Result<Duration> {
        self.probe_once().await.context("latency warmup probe")?;
        let mut samples = Vec::with_capacity(LATENCY_SAMPLES);
        for _ in 0..LATENCY_SAMPLES {
            let started = Instant::now();
            self.probe_once().await.context("latency probe")?;
            samples.push(started.elapsed());
        }
        samples.sort_unstable();
        samples
            .into_iter()
            .nth(LATENCY_SAMPLES / 2)
            .context("latency probe collected no samples")
    }

    /// One probe request, hard-bounded by [`LATENCY_PROBE_TIMEOUT`].
    ///
    /// The bound is the point: `read_order` is a one-shot init that *every*
    /// target's first remote read waits on, each already holding its per-addr
    /// write lock. Left to the backend's own budget a probe against a hung
    /// endpoint rides 20 retries over 30 minutes, and the whole build sits behind
    /// it. Timing out just sorts that cache last (or, from `measure_latency`,
    /// reports it unreachable).
    async fn probe_once(&self) -> anyhow::Result<()> {
        tokio::time::timeout(
            LATENCY_PROBE_TIMEOUT,
            self.backend.exists(LATENCY_PROBE_KEY),
        )
        .await
        .with_context(|| {
            format!("remote cache probe timed out after {LATENCY_PROBE_TIMEOUT:?}")
        })??;
        Ok(())
    }
}

/// Object key probed to measure cache latency. Never expected to exist; the
/// backend round-trip is what we time.
const LATENCY_PROBE_KEY: &str = "__heph_latency_probe__";

/// Measured (non-warmup) latency calls per cache. Odd so the median is a single
/// sample, not an average of two.
const LATENCY_SAMPLES: usize = 3;

/// Hard cap on one latency probe. A probe is a `HEAD` of a key that never
/// exists — sub-second on any healthy cache, so a generous bound still fires
/// only on a genuinely stuck endpoint.
const LATENCY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard cap on one metadata request: manifest read or write, revision listing,
/// blob presence check (a listing, or a download of at most
/// [`DOWNLOAD_AS_PROOF_MAX_BYTES`]).
///
/// All of them move little, so one that hasn't answered in a
/// minute is stuck rather than slow. The bound matters because every one of them
/// happens under a target's per-addr lock: left to the backend's own budget
/// (`retry_config`, sized for resuming multi-GiB blobs) a single wedged request
/// parks that target — and everything waiting on it — for minutes.
///
/// Applied by [`ConfiguredCache::meta_op`], which takes the request's slot before
/// starting the clock.
const METADATA_TIMEOUT: Duration = Duration::from_secs(60);

/// Per-cache latency probe result, surfaced by `heph tool cache measure-latency`.
#[derive(Debug, Clone)]
pub struct CacheLatency {
    pub name: String,
    /// As it may be printed ([`shown_cache_uri`]): no user part, query or
    /// fragment.
    pub uri: String,
    pub readable: bool,
    pub writable: bool,
    /// Round-trip of a single probe request; `None` if the cache was unreachable.
    pub latency: Option<Duration>,
}

/// The remote cache's own manifest — deliberately distinct from the local
/// [`Manifest`], so the two layers can evolve separately. Today they store the
/// same bytes: each entry's [`encoding`](RemoteManifestArtifact::encoding) is the
/// local blob's, and upload and download copy blobs verbatim (see
/// [`cache_codec`](crate::engine::cache_codec)).
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(crate) struct RemoteManifest {
    pub version: String,
    pub target: String,
    pub hashin: String,
    pub artifacts: Vec<RemoteManifestArtifact>,
}

/// One artifact as stored on the remote, including how its bytes are encoded.
#[derive(Debug, Clone, BorshSerialize, BorshDeserialize)]
pub(crate) struct RemoteManifestArtifact {
    pub hashout: String,
    pub group: String,
    /// The object's name: `c<digest>.<entry>`, or the plain `<entry>` an older
    /// heph uploads. That heph reads either as an opaque name.
    pub name: String,
    /// Decoded (local) byte size — what the artifact unpacks to.
    pub size: u64,
    pub r#type: ManifestArtifactType,
    pub content_type: ManifestArtifactContentType,
    /// How this artifact's object is stored on the remote: the local blob's
    /// encoding (`None` or `Zstd`), since the remote stores it verbatim.
    pub encoding: ManifestArtifactEncoding,
}

/// Remote manifest format version — independent of the local manifest's, so the
/// two can evolve separately. Informational, like the local one: the object
/// name ([`REMOTE_MANIFEST`]) is what keeps an older heph from reading it.
const REMOTE_MANIFEST_VERSION: &str = "2.0.0";

/// The object name of a revision's manifest on the remote. Its own constant,
/// not the local [`MANIFEST_CURRENT`]: the local manifest moved to v3 (host
/// paths, v3 blob names) while the remote format did not, so every heph reads
/// and writes the remote manifest under the same key. The blobs are read under
/// whatever name it gives them (see [`remote_entry_name`]), so naming them by
/// digest needed no new version.
pub(crate) const REMOTE_MANIFEST: &str = "manifest-v2.borsh";

/// Whether the local artifact `a` and the remote one `b` are the same content:
/// everything the two manifests say about it, except how each names the blob.
///
/// The hashout is what ties them: with the names alone, an entry another run
/// of the same inputs uploaded would pass for this one's.
pub(crate) fn same_artifact(a: &ManifestArtifact, b: &RemoteManifestArtifact) -> bool {
    a.r#type == b.r#type
        && a.group == b.group
        && logical_entry_name(&a.name) == parse_remote_entry_name(&b.name).1
        && a.hashout == b.hashout
        && a.size == b.size
        && a.encoding == b.encoding
        && a.content_type == b.content_type
}

/// One blob to transfer from a [`RemoteRevision`]: the object that holds it and
/// the local name it is stored under. Only [`RemoteRevision::blob`] makes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteBlob {
    local: String,
    remote: String,
    size: u64,
    encoding: ManifestArtifactEncoding,
}

impl RemoteBlob {
    /// The name the blob is stored under locally.
    pub(crate) fn local_name(&self) -> &str {
        &self.local
    }
}

/// A revision *located* on one remote cache — the decision half of a remote hit.
///
/// Holds no blob bytes. The manifest names the revision's artifacts, records
/// each one's `hashout` (enough to answer "already built" and to feed a
/// dependent's `hashin`) and its on-remote [`encoding`](RemoteManifestArtifact::encoding),
/// so individual blobs can be pulled later, on demand, from the same cache the
/// manifest came from (manifest affinity).
pub(crate) struct RemoteRevision {
    /// The cache that served the manifest. Every blob of this revision is pulled
    /// from it, so a revision is never spliced across caches.
    cache_idx: usize,
    pub manifest: RemoteManifest,
}

impl RemoteRevision {
    /// The blob holding the content of the local artifact `artifact`, or `None`
    /// if this revision has no such content: the blob is not available here.
    ///
    /// A local name that carries a digest names its object by itself, whatever
    /// this manifest says: another run may have uploaded over the manifest, but
    /// never over that object. Asking for it is one request that finds nothing
    /// if the remote dropped it, and the bytes are checked against the digest.
    ///
    /// Any other is matched by content ([`same_artifact`]), never by name. A
    /// local manifest and a remote one for the same `(addr, hashin)` can describe different
    /// runs: another machine rebuilt the target and uploaded over the entry this
    /// one mirrored. Its blobs stored under this manifest's names would be served
    /// with this manifest's hashouts. Likewise a `manifest-v1.borsh` an older
    /// heph mirrored names bare blobs the remote no longer has. The caller
    /// rebuilds either way.
    ///
    /// One content can be stored as different bytes. A digest name promises
    /// one of them, so only a remote blob of that digest may be saved under
    /// it: any other would fail every later check of the name.
    pub(crate) fn blob(&self, artifact: &ManifestArtifact) -> Option<RemoteBlob> {
        if let LocalName::Digest { digest, entry } = LocalName::parse(&artifact.name) {
            return Some(RemoteBlob {
                local: artifact.name.clone(),
                remote: format!("c{digest}.{entry}"),
                size: artifact.size,
                encoding: artifact.encoding.clone(),
            });
        }
        let found = self
            .manifest
            .artifacts
            .iter()
            .find(|a| same_artifact(artifact, a))?;
        Some(RemoteBlob {
            local: artifact.name.clone(),
            remote: found.name.clone(),
            size: found.size,
            encoding: found.encoding.clone(),
        })
    }
}

/// Buffer a scratch snapshot is streamed through, both ways: what a pull or a
/// push holds in memory instead of the whole archive.
pub(crate) const SNAPSHOT_STREAM_BUF: usize = 128 * 1024;

/// One readable cache as the scratch lineage reads it, handed out by
/// [`RemoteCacheSet::scratch_sources`].
///
/// Each read is bounded the way the matching artifact read is — a listing or a
/// `.meta` read as a metadata request, a snapshot as a blob — and its outcome
/// feeds the cache's breaker, so scratch and artifact reads see one health
/// record: either path's failures pause the cache for both.
pub struct ScratchSource<'a> {
    cache: &'a ConfiguredCache,
}

impl std::fmt::Debug for ScratchSource<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScratchSource")
            .field("cache", &self.cache.def.name)
            .finish()
    }
}

impl ScratchSource<'_> {
    /// The cache's configured name.
    pub fn name(&self) -> &str {
        &self.cache.def.name
    }

    /// Every object name under `prefix`.
    pub async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let what = format!("list remote scratch heads under {prefix}");
        self.checked(
            "scratch list",
            self.cache
                .meta_op(&what, self.cache.backend.list_names(prefix)),
        )
        .await
    }

    /// A small object, whole — a snapshot's `.meta`. `None` when it is absent.
    ///
    /// Open and body share one [`METADATA_TIMEOUT`]: the object is a few
    /// hundred bytes, so a body that outlasts the bound is a wedged connection,
    /// not a large transfer.
    pub async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let what = format!("read remote scratch meta {key}");
        self.checked(
            "scratch meta read",
            self.cache.meta_op(&what, read_small_inner(self.cache, key)),
        )
        .await
    }

    /// A snapshot, downloaded to the file at `dest` (absolute, created or
    /// truncated): the number of bytes written, or `None` when it is absent.
    ///
    /// To a file rather than returned whole because a snapshot is a whole
    /// compressed cache, and holding one in memory makes the peak RSS of a pull
    /// the size of the cache.
    ///
    /// Read as a blob is ([`get_to_file_checked`]): a bulk slot held for the
    /// transfer, failed by the host's stall watchdog once `dest` stops
    /// growing, which a large snapshot on a slow link does not do and a
    /// stalled one does.
    ///
    /// A local side that cannot take the file fails before the remote is
    /// asked, and is not held against the cache.
    pub async fn read_snapshot_into(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        create_dest(dest)
            .await
            .with_context(|| format!("create the file for remote scratch snapshot {key}"))?;
        let read = async {
            let _slot = self.cache.bulk_slot(key).await?;
            get_to_file_checked(self.cache.backend.as_ref(), key, dest)
                .await
                .with_context(|| format!("download remote scratch snapshot {key}"))
        };
        self.checked("scratch pull", read).await
    }

    /// Run `fut` unless the breaker opened since this source was handed out,
    /// and record its outcome on the breaker.
    ///
    /// Rechecked per read because a head walk makes several in a row — a list
    /// and a `.meta` per entry, for each scope — and a cache that trips partway
    /// through must stop costing a timeout per remaining request.
    async fn checked<T>(
        &self,
        op: &str,
        fut: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        if self.cache.broken() {
            anyhow::bail!(
                "remote cache `{}` is paused after repeated failures",
                self.cache.def.name
            );
        }
        let res = fut.await;
        match &res {
            Ok(_) => self.cache.note_ok(),
            Err(e) => self.cache.note_err(op, e),
        }
        res
    }
}

/// The ordered set of remote caches. Empty when no `caches:` are configured, in
/// which case every method is a cheap no-op and the engine behaves exactly as
/// before.
pub struct RemoteCacheSet {
    caches: Vec<ConfiguredCache>,
    home: PathBuf,
    /// Identifies the exact definition set; ties the persisted latency order to
    /// the config it was measured against.
    config_hash: String,
    /// Readable cache indices, fastest-first. Computed once (probe or load from
    /// disk) on first read.
    read_order: OnceCell<Vec<usize>>,
    /// Set when heph stopped uploading to the remote caches because a plugin
    /// from a local file provides drivers or runners, whose code no cache key
    /// covers. Holds the warning text. Downloads go on.
    uploads_off: OnceLock<String>,
}

impl RemoteCacheSet {
    /// Build the set from definitions. Backend construction is synchronous (no
    /// network), so a bad URI fails here, at engine startup, with context.
    /// Only core's own schemes: no plugin backend is registered here, so any
    /// other scheme is [`CacheBackendRegistry::missing`]; nor any material kind, so a
    /// cache that names a credential is never enabled.
    pub fn new(defs: &[RemoteCacheDef], home: PathBuf) -> anyhow::Result<Arc<Self>> {
        Self::build(
            defs,
            home,
            false,
            &CacheBackendRegistry::default(),
            &[],
            MissingBackend::Fail,
        )
    }

    /// [`Self::new`] over the registered plugin `cache_backends`;
    /// `allow_http_for_tests` lifts the plaintext-HTTP block on `http://`
    /// caches (see [`StoreOptions::allow_http`]).
    ///
    /// Which backend serves a cache, by its URI's scheme:
    /// 1. core's own ([`CORE_SCHEMES`]: `file`, `memory`, `http`, `https`),
    ///    on the in-engine object store; no plugin may claim one;
    /// 2. a registered plugin backend that declares the scheme, opened on the
    ///    cache's first operation;
    /// 3. otherwise [`CacheBackendRegistry::missing`]: fatal, or the cache left out with
    ///    a warning, as `missing` says.
    ///
    /// A plugin cache that writes unsigned ([`UnsignedWriteCache`]) is refused
    /// the same way.
    pub(crate) fn build(
        defs: &[RemoteCacheDef],
        home: PathBuf,
        allow_http_for_tests: bool,
        cache_backends: &CacheBackendRegistry,
        kinds: &[MaterialKindDecl],
        missing: MissingBackend,
    ) -> anyhow::Result<Arc<Self>> {
        // Each cache reads credentials from a namespace derived from its name.
        // The derivation is not injective — `a-b` and `a_b` both flatten to
        // `HEPH_CACHE_A_B_` — so two caches can end up sharing one namespace.
        // That is always a config mistake, and the cost of not catching it is a
        // cache silently signing with another cache's credentials, so it is
        // rejected by name rather than resolved by position.
        let mut namespaces: std::collections::HashMap<String, &str> =
            std::collections::HashMap::with_capacity(defs.len());
        for def in defs {
            let prefix = cache_env_prefix(&def.name);
            if let Some(other) = namespaces.insert(prefix.clone(), &def.name) {
                anyhow::bail!(
                    "caches `{other}` and `{}` both read their credentials from `{prefix}*`; \
                     rename one so each cache has an environment namespace of its own",
                    def.name
                );
            }
        }

        let mut caches = Vec::with_capacity(defs.len());
        let mut kept = Vec::with_capacity(defs.len());
        for def in defs {
            let cache_env_prefix = cache_env_prefix(&def.name);
            let plugin = def.plugin_scheme().map(|s| {
                let registered = cache_backends.get(&s);
                (s, registered)
            });
            match plugin {
                Some((_, Some(registered))) => {
                    if let Some(err) = UnsignedWriteCache::of(def, &registered.decl.accepts) {
                        match missing {
                            MissingBackend::Fail => return Err(err.into()),
                            MissingBackend::Skip => {
                                warn!(cache = %def.name, "{}", err.skipped());
                                continue;
                            }
                        }
                    }
                    // One cell, read by the backend through its context and
                    // settled by the engine, against what the backend accepts.
                    let credential =
                        CacheCredentialCell::for_def(def, &registered.decl.accepts, kinds)?;
                    let remedy: Arc<std::sync::OnceLock<String>> = Arc::default();
                    let backend = PluginCacheBackend::new(
                        Arc::clone(registered),
                        hplugin::cache_backend::OpenRequest {
                            uri: def.uri.clone(),
                            concurrency: def.concurrency,
                            options: def.backend_options(),
                            cache_env_prefix,
                            // A plugin reads no process environment of its
                            // own: the host hands it the whole of it, so a
                            // backend's ambient variables keep working without
                            // core knowing their names.
                            env: remote_cache_objstore::utf8_env(std::env::vars_os()).collect(),
                            credentialed: def.credential.is_some(),
                        },
                        credential.clone(),
                        Arc::clone(&remedy),
                    );
                    caches.push(ConfiguredCache::with_credential(
                        def.clone(),
                        Arc::new(backend),
                        remedy,
                        credential,
                        Some(&registered.decl.accepts),
                    ));
                    kept.push(def.clone());
                    continue;
                }
                // Core serves only its own schemes: every other one is a
                // plugin's to provide (D23).
                Some((scheme, None)) => {
                    let err = cache_backends.missing(&def.name, scheme);
                    match missing {
                        MissingBackend::Fail => return Err(err.into()),
                        MissingBackend::Skip => {
                            warn!(cache = %def.name, scheme = %err.scheme, "{}", err.skipped());
                            continue;
                        }
                    }
                }
                None => {}
            }
            // An `https://` host a plugin's store answers on would be read
            // unsigned: refused, with the URI that plugin writes it as.
            if let Ok(url) = url::Url::parse(&def.uri)
                && let Some(refused) = cache_backends.claim_https(&def.uri, &url)
            {
                return Err(anyhow::Error::new(refused))
                    .with_context(|| format!("configure remote cache `{}`", def.name));
            }
            // Core's own backend: `http(s)://` signs with a bearer token or a
            // username and password, `file://` and `memory://` with nothing.
            let accepts = match def.backend_kind() {
                "http" => HTTP_ACCEPTS,
                _ => &[],
            };
            let credential = CacheCredentialCell::for_def(def, accepts, kinds)?;
            let backend = remote_cache_objstore::from_uri(
                &def.uri,
                def.concurrency,
                &StoreOptions {
                    endpoint: def.endpoint.as_deref(),
                    region: def.region.as_deref(),
                    cache_env_prefix: Some(&cache_env_prefix),
                    credential: credential.as_ref(),
                    allow_http: allow_http_for_tests,
                },
            )
            .with_context(|| format!("configure remote cache `{}`", def.name))?;
            // Core's own backend has no sign-in of its own to suggest: a
            // credentialed cache's remedy is its credential's.
            caches.push(ConfiguredCache::with_credential(
                def.clone(),
                Arc::new(backend),
                Arc::default(),
                credential,
                None,
            ));
            kept.push(def.clone());
        }
        // Over the caches kept: a cache left out does not move the measured
        // latency order of the others.
        let config_hash = config_hash(&kept);
        Ok(Arc::new(Self {
            caches,
            home,
            config_hash,
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        }))
    }

    /// Test-only: a set of exactly one readable+writable cache over `backend`, so
    /// a test can drive the read path against a stub object store.
    #[cfg(test)]
    pub(crate) fn with_backend(backend: impl stub::IntoBackend, home: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            caches: vec![ConfiguredCache::new(
                RemoteCacheDef {
                    name: "stub".to_string(),
                    uri: "memory:///stub".to_string(),
                    read: true,
                    write: true,
                    concurrency: 4,
                    endpoint: None,
                    region: None,
                    credential: None,
                },
                backend,
            )],
            home,
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        })
    }

    /// [`Self::with_backend`], as the engine holds it.
    #[cfg(test)]
    pub(crate) fn backend_slot(
        backend: impl stub::IntoBackend,
        home: PathBuf,
    ) -> crate::engine::cache_backend_registry::RemoteCacheSlot {
        Self::with_backend(backend, home).into()
    }

    /// An empty set with no home. Test-only: production builds every set through
    /// [`Self::new`] with the resolved home, even when no cache is configured.
    #[cfg(any(test, feature = "test-support"))]
    pub fn empty() -> Arc<Self> {
        Self::none(PathBuf::new())
    }

    /// No cache, over `home`.
    pub(crate) fn none(home: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            caches: Vec::new(),
            home,
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        })
    }

    /// Readable caches, fastest-first, as `(name, backend)`.
    ///
    /// Exposed for the scratch lineage, which lives in its own key namespace
    /// (`scratch/v1/…`) and cannot go through the revision/manifest paths above —
    /// a scratch is keyed by a declaration and a branch, not by an input hash, so
    /// none of the addr/hashin plumbing applies to it.
    ///
    /// A [`ScratchSource`], not the bare backend: every read through it takes
    /// the same breaker, metadata bound and request budget as an artifact read.
    /// Handing out the backend let a scratch pull go around all three, so a
    /// cache whose artifact reads had already timed out and tripped the breaker
    /// still held a scratch prepare — and the slot lock under it — for as long
    /// as object_store kept retrying.
    pub async fn scratch_sources(&self) -> Vec<ScratchSource<'_>> {
        let order = self.read_order().await;
        order
            .iter()
            .filter_map(|&i| self.caches.get(i))
            .filter(|c| !c.broken())
            .map(|cache| ScratchSource { cache })
            .collect()
    }

    /// Writable caches, as `(name, backend)`, for the scratch lineage as
    /// [`scratch_sources`](Self::scratch_sources) is. A credentialed cache
    /// is left out until its credential enabled it, and nothing here says so:
    /// a caller outside a target's run fetches first, with
    /// [`Engine::fetch_cache_credentials`](crate::engine::Engine::fetch_cache_credentials).
    pub fn writable_backends(&self) -> Vec<(String, Arc<dyn CacheBackend>)> {
        self.caches
            .iter()
            .filter(|c| self.writes_to(c) && !c.awaiting_credential())
            .map(|c| (c.def.name.clone(), Arc::clone(&c.backend)))
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.caches.is_empty()
    }

    /// The credential cells of the caches that name a credential.
    pub(crate) fn credential_cells(&self) -> impl Iterator<Item = &Arc<CacheCredentialCell>> {
        self.caches.iter().filter_map(|c| c.credential.as_ref())
    }

    /// [`credential_cells`](Self::credential_cells) without the caches turned
    /// off for reads and writes both: a run never fetches for those.
    pub(crate) fn used_credential_cells(&self) -> impl Iterator<Item = &Arc<CacheCredentialCell>> {
        self.caches
            .iter()
            .filter(|c| c.def.read || c.def.write)
            .filter_map(|c| c.credential.as_ref())
    }

    /// [`credential_cells`](Self::credential_cells), of the caches configured
    /// for `need` only.
    pub(crate) fn credential_cells_for(
        &self,
        need: CacheNeed,
    ) -> impl Iterator<Item = &Arc<CacheCredentialCell>> {
        self.caches
            .iter()
            .filter(move |c| match need {
                CacheNeed::Read => c.def.read,
                CacheNeed::Write => c.def.write,
            })
            .filter_map(|c| c.credential.as_ref())
    }

    /// Where the named cache's credential stands; `None` for a cache that
    /// names none (or no such cache). What `heph auth explain` reports (D28).
    pub fn credential_state(&self, cache: &str) -> Option<CacheCredentialState> {
        self.caches
            .iter()
            .find(|c| c.def.name == cache)
            .and_then(|c| c.credential.as_ref())
            .map(|cell| cell.state())
    }

    /// Every configured cache that names `credential`, in config order, with
    /// where it stands in this engine. What `heph auth explain` lists (D28).
    pub fn caches_naming(
        &self,
        credential: &hmodel::htaddr::Addr,
    ) -> Vec<(String, CacheCredentialState)> {
        self.caches
            .iter()
            .filter(|c| c.def.credential.as_ref() == Some(credential))
            .filter_map(|c| Some((c.def.name.clone(), c.credential.as_ref()?.state())))
            .collect()
    }

    /// How many lookups and operations skipped the named cache while its
    /// credential could not serve, by reason (every [`CacheSkipReason`]);
    /// `None` for a cache that names no credential. Feeds the end-of-run
    /// summary (D28).
    ///
    /// [`CacheSkipReason`]: crate::engine::cache_credential::CacheSkipReason
    pub fn credential_skips(
        &self,
        cache: &str,
    ) -> Option<crate::engine::cache_credential::CacheCredentialSkips> {
        self.caches
            .iter()
            .find(|c| c.def.name == cache)
            .and_then(|c| c.credential.as_ref())
            .map(|cell| cell.skips())
    }

    pub(crate) fn has_writable(&self) -> bool {
        self.caches.iter().any(|c| self.writes_to(c))
    }

    /// Whether this engine writes to `cache`: its definition allows it and no
    /// plugin has turned uploads off.
    fn writes_to(&self, cache: &ConfiguredCache) -> bool {
        cache.def.write && self.uploads_off.get().is_none()
    }

    /// Stops uploads for the rest of this engine's life; `why` is the warning
    /// text. Returns whether any cache was configured to be uploaded to; the
    /// first reason stands.
    pub(crate) fn turn_uploads_off(&self, why: String) -> bool {
        let had_writes = self.has_writable();
        let _first = self.uploads_off.set(why);
        had_writes
    }

    /// The warning text, if a plugin's local drivers or runners turned uploads
    /// off.
    pub fn uploads_off(&self) -> Option<&str> {
        self.uploads_off.get().map(String::as_str)
    }

    /// Whether any cache is readable — the gate for the download/read path.
    pub(crate) fn has_readable(&self) -> bool {
        self.caches.iter().any(|c| c.def.read)
    }

    /// Object key for a cached blob: the target address rendered as a path, so a
    /// bucket browses like the source tree — `//pkg/path:name@v=x` with `hashin`
    /// `abc` and object `manifest-v2.borsh` becomes
    /// `pkg/path/name@v=x/abc/manifest-v2.borsh`, its blobs beside it.
    ///
    /// Readability never costs uniqueness: [`key_segment`] keeps a segment
    /// verbatim only when it is unambiguously safe, otherwise it appends a hash
    /// of the original (see there). Two distinct addresses therefore always
    /// produce distinct key prefixes, so targets sharing a `hashin` never alias.
    fn key(addr: &Addr, hashin: &str, name: &str) -> String {
        let mut key = Self::revision_prefix(addr, hashin);
        key.push('/');
        key.push_str(&key_segment(name));
        key
    }

    /// Key prefix shared by every object of one revision — [`Self::key`] without
    /// the artifact segment. One `list_names` of this prefix enumerates the whole
    /// revision, which is how presence is checked without a request per artifact.
    fn revision_prefix(addr: &Addr, hashin: &str) -> String {
        let mut key = String::new();
        for c in addr.package.components() {
            key.push_str(&key_segment(c));
            key.push('/');
        }
        key.push_str(&key_segment(&addr_name_segment(addr)));
        key.push('/');
        key.push_str(&key_segment(hashin));
        key
    }

    /// Probe every cache's round-trip latency once, concurrently, and report it.
    /// Drives `heph tool cache measure-latency`; also persists the resulting read
    /// order so subsequent runs skip the probe.
    pub async fn measure_latency(&self) -> Vec<CacheLatency> {
        let probes = self.caches.iter().map(|c| async move {
            // A credentialed cache is never probed: nothing here fetches its
            // credential, and without one the probe could only fail.
            let probed = match c.credential {
                Some(_) => Ok(None),
                None => c.probe_latency().await.map(Some),
            };
            let latency = match probed {
                Ok(d) => d,
                Err(e) => {
                    let cache = &c.def.name;
                    let (error, _) = scrubbed_line(&hcore::hmemoizer::chain_message(&e));
                    warn!(%cache, error, "remote cache latency probe failed");
                    debug!(%cache, error = %scrubbed_chain(&e), "remote cache latency probe failed");
                    None
                }
            };
            CacheLatency {
                name: c.def.name.clone(),
                uri: shown_cache_uri(&c.def.uri).into_owned(),
                readable: c.def.read,
                writable: self.writes_to(c),
                latency,
            }
        });
        let mut results: Vec<CacheLatency> = join_all(probes).await;
        results.sort_by_key(|r| r.latency.unwrap_or(UNREACHABLE));

        // Persist the read order (readable caches, fastest first) so the next run
        // doesn't have to re-probe.
        let order: Vec<String> = results
            .iter()
            .filter(|r| r.readable)
            .map(|r| r.name.clone())
            .collect();
        if let Err(e) = store_order(&self.home, &self.config_hash, &order) {
            warn!(error = ?e, "persist remote cache latency order");
        }
        results
    }

    /// Readable cache indices in ascending-latency order. Loads the persisted
    /// order when it matches the current config, otherwise probes every readable
    /// cache once (in parallel) and persists the result.
    async fn read_order(&self) -> &[usize] {
        self.read_order
            .get_or_init(|| async { self.compute_read_order().await })
            .await
    }

    /// The probed caches fastest first, then every readable credentialed
    /// cache in config order. A credentialed cache is never probed (nothing
    /// here may fetch its credential) and is skipped until it is enabled.
    async fn compute_read_order(&self) -> Vec<usize> {
        let mut order = self.probed_read_order().await;
        order.extend(
            self.caches
                .iter()
                .enumerate()
                .filter(|(_, c)| c.def.read && c.credential.is_some())
                .map(|(i, _)| i),
        );
        order
    }

    /// [`Self::compute_read_order`] over the caches that name no credential.
    async fn probed_read_order(&self) -> Vec<usize> {
        let probed = |c: &ConfiguredCache| c.def.read && c.credential.is_none();
        let readable: Vec<usize> = self
            .caches
            .iter()
            .enumerate()
            .filter(|(_, c)| probed(c))
            .map(|(i, _)| i)
            .collect();
        if readable.len() <= 1 {
            return readable;
        }

        // Reuse a previously-measured order when the definitions are unchanged.
        if let Some(names) = load_order(&self.home, &self.config_hash) {
            let mut ordered: Vec<usize> = Vec::with_capacity(readable.len());
            for name in &names {
                if let Some((i, _)) = self
                    .caches
                    .iter()
                    .enumerate()
                    .find(|(i, c)| probed(c) && &c.def.name == name && !ordered.contains(i))
                {
                    ordered.push(i);
                }
            }
            for &i in &readable {
                if !ordered.contains(&i) {
                    ordered.push(i);
                }
            }
            return ordered;
        }

        let probes = self
            .caches
            .iter()
            .enumerate()
            .filter(|(_, c)| probed(c))
            .map(|(i, c)| async move {
                let lat = match c.probe_latency().await {
                    Ok(d) => d,
                    Err(e) => {
                        // Log-once + breaker via shared health; a probe that fails
                        // sorts the cache last (and may trip the breaker).
                        c.note_err("latency probe", &e);
                        UNREACHABLE
                    }
                };
                (i, lat)
            });
        let mut measured: Vec<(usize, Duration)> = join_all(probes).await;
        measured.sort_by_key(|&(_, lat)| lat);
        let ordered: Vec<usize> = measured.iter().map(|&(i, _)| i).collect();

        let names: Vec<String> = ordered
            .iter()
            .filter_map(|&i| self.caches.get(i).map(|c| c.def.name.clone()))
            .collect();
        if let Err(e) = store_order(&self.home, &self.config_hash, &names) {
            warn!(error = ?e, "persist remote cache latency order");
        }
        ordered
    }

    /// Drain a small object (the manifest) fully into memory. Manifests are tiny
    /// by design, so buffering one is fine; blobs never take this path.
    ///
    /// A timeout surfaces as an ordinary error, which the caller already treats as
    /// "this cache didn't serve it", so a wedged cache falls through to the next
    /// one instead of parking the target. See [`ConfiguredCache::meta_op`] for the
    /// slot/timeout ordering.
    async fn read_small(&self, cache_idx: usize, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let cache = self
            .caches
            .get(cache_idx)
            .context("remote cache index out of range")?;
        cache
            .meta_op(
                &format!("read remote object {key}"),
                read_small_inner(cache, key),
            )
            .await
    }

    /// Stream a full revision to every writable cache. `blobs` gives each
    /// artifact's remote name and the temp file holding its bytes as the local cache
    /// stores them. Within a cache all blobs upload concurrently and the manifest is
    /// written *last*; across caches the work runs in parallel. Best-effort: a
    /// failing cache logs a warning and does not fail the build. Whether every one
    /// of them now has it.
    pub(crate) async fn put_revision(
        &self,
        addr: &Addr,
        hashin: &str,
        manifest_bytes: &[u8],
        blobs: &[(String, PathBuf)],
    ) -> bool {
        let writers = self.caches.iter().filter(|c| self.writes_to(c));
        let per_cache = writers.map(|cache| async move {
            // Skip caches the breaker has already tripped — no point hitting (or
            // re-logging) a cache that's down.
            if cache.broken() {
                return false;
            }
            // Collected eagerly rather than left as a lazy `Map`: feeding a
            // closure-returning-async-block straight into `stream::iter` makes
            // rustc demand a higher-ranked `FnOnce` impl it can't prove.
            let blob_puts: Vec<_> = blobs
                .iter()
                .map(|(name, path)| {
                    let key = Self::key(addr, hashin, name);
                    async move {
                        // Uploads are bulk too, and background: they must never
                        // hold a slot a critical-path metadata read needs.
                        // The backend bounds a stalled write itself; the push
                        // as a whole is under `UPLOAD_DEADLINE`.
                        let _slot = cache.bulk_slot(&key).await?;
                        cache
                            .backend
                            .put_from_file(&key, path)
                            .await
                            .with_context(|| format!("upload remote object {key}"))
                    }
                })
                .collect();
            // Bounded fan-out: each in-flight put holds a multipart buffer, so a
            // revision with thousands of artifacts must not open them all at
            // once. Unordered, so a slow blob does not hold the next one back
            // from a free slot. Returning on the first error drops the stream,
            // abandoning the rest — a cache that just failed isn't worth
            // finishing.
            let uploaded: anyhow::Result<()> = stream::iter(blob_puts)
                .buffer_unordered(REVISION_BLOB_CONCURRENCY)
                .try_collect()
                .await;
            if let Err(e) = uploaded {
                cache.note_err("blob upload", &e);
                return false;
            }
            // Manifest last: its presence implies every blob is already stored.
            let manifest_key = Self::key(addr, hashin, REMOTE_MANIFEST);
            let written = cache
                .meta_op(
                    &format!("write remote manifest {manifest_key}"),
                    cache.backend.write_small(&manifest_key, manifest_bytes),
                )
                .await;
            match &written {
                Ok(()) => cache.note_ok(),
                Err(e) => cache.note_err("manifest upload", e),
            }
            written.is_ok()
        });
        join_all(per_cache).await.into_iter().all(|stored| stored)
    }

    /// Locate `(addr, hashin)` on the first readable cache (latency order) that
    /// holds its manifest — **manifest only, no blob transfer**.
    ///
    /// The manifest carries every artifact's `hashout`, so a dependent's
    /// `hashin` is computable without moving a single output byte. Whether its
    /// blobs can still be served is [`Engine::probe_remote_revision`]'s to prove.
    ///
    /// `None` on a miss (no readable cache has it) or on an unparseable manifest.
    pub(crate) async fn fetch_manifest(
        &self,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
    ) -> anyhow::Result<Option<RemoteRevision>> {
        if !self.has_readable() {
            return Ok(None);
        }
        // v2 only. A v1 entry (written gzip by an older heph) is not read: a
        // fallback would cost a second round trip on every miss, which is most
        // lookups of a cold build, to save one rebuild per target on upgrade.
        let manifest_key = Self::key(addr, hashin, REMOTE_MANIFEST);

        // Locate the manifest in the fastest cache that has it. Skip caches the
        // breaker has tripped; record success/failure so a flaky cache trips.
        let mut found: Option<(usize, Vec<u8>)> = None;
        for &i in self.read_order().await {
            if ctoken.is_cancelled() {
                return Ok(None);
            }
            let Some(cache) = self.caches.get(i) else {
                continue;
            };
            if cache.broken() {
                continue;
            }
            match self.read_small(i, &manifest_key).await {
                Ok(Some(bytes)) => {
                    cache.note_ok();
                    found = Some((i, bytes));
                    break;
                }
                Ok(None) => {
                    cache.note_ok();
                    continue;
                }
                Err(e) => {
                    cache.note_err("manifest read", &e);
                    continue;
                }
            }
        }
        let Some((cache_idx, manifest_bytes)) = found else {
            return Ok(None);
        };
        let manifest = match borsh::from_slice::<RemoteManifest>(&manifest_bytes) {
            Ok(m) => m,
            Err(e) => {
                warn!(error = ?e, %addr, "deserialize remote manifest; treating as miss");
                return Ok(None);
            }
        };
        // D31: a manifest is read under its target's and hashin's key, so one
        // naming anything else is the backend answering for another entry.
        // Never trusted: a miss, held against the cache.
        let refusal = if manifest.target != addr.format() {
            Some(SeamRefusal::ManifestTarget {
                expected: addr.format(),
                found: manifest.target.clone(),
            })
        } else if manifest.hashin != hashin {
            Some(SeamRefusal::ManifestHashin {
                expected: hashin.to_owned(),
                found: manifest.hashin.clone(),
            })
        } else {
            None
        };
        if let Some(refusal) = refusal {
            if let Some(cache) = self.caches.get(cache_idx) {
                cache.note_err(
                    "manifest read",
                    &anyhow::Error::new(refusal)
                        .context(format!("check remote manifest {manifest_key}")),
                );
            }
            return Ok(None);
        }
        // Downloads store the remote bytes verbatim, so the local cache must be
        // able to decode every encoding the manifest names. No heph writes gzip
        // under this manifest name; refuse it rather than store bytes nothing
        // can read.
        if let Some(a) = manifest
            .artifacts
            .iter()
            .find(|a| a.encoding == ManifestArtifactEncoding::Gzip)
        {
            warn!(%addr, blob = a.name, "remote manifest names a gzip blob; treating as miss");
            return Ok(None);
        }
        Ok(Some(RemoteRevision {
            cache_idx,
            manifest,
        }))
    }

    /// Hold `e` against the cache `rev` was located on, as any failure of it.
    fn note_err(&self, rev: &RemoteRevision, op: &str, e: &anyhow::Error) {
        if let Some(cache) = self.caches.get(rev.cache_idx) {
            cache.note_err(op, e);
        }
    }

    /// The configured name of the cache `rev` was located on.
    pub(crate) fn cache_name(&self, rev: &RemoteRevision) -> Option<&str> {
        self.caches.get(rev.cache_idx).map(|c| c.def.name.as_str())
    }

    /// Whether `rev`'s cache still holds every one of `blobs` — presence only, no
    /// bytes transferred.
    ///
    /// This is what keeps a lazy pull fail-*soft*. The hit is decided from the
    /// manifest, but the blobs it names are separate objects that a bucket
    /// lifecycle rule can expire independently, so "manifest present" alone does
    /// not prove the revision is still servable. Checking presence up front, at
    /// decision time, turns an evicted revision back into an ordinary cache miss
    /// (the target executes) instead of a failure discovered later, mid-read,
    /// after the engine already committed to "already built".
    ///
    /// Any error (or cancellation) answers `false`: unproven presence must never
    /// be reported as a hit.
    ///
    /// **One request, not one per blob.** A revision is exactly one key prefix
    /// (see [`Self::revision_prefix`]), so a single listing answers for every
    /// artifact. A `HEAD` per artifact instead makes this cost
    /// `outputs × targets` metadata requests — on a graph of thousands of targets
    /// that is tens of thousands of round trips, every one of them on the critical
    /// path under a per-addr lock, which is enough to make a healthy cache look
    /// broken. Listing keeps the fail-soft guarantee at O(1) per revision.
    pub(crate) async fn blobs_exist(
        &self,
        ctoken: &dyn Cancellable,
        rev: &RemoteRevision,
        addr: &Addr,
        hashin: &str,
        blobs: &[RemoteBlob],
    ) -> bool {
        if blobs.is_empty() {
            return true;
        }
        let Some(cache) = self.caches.get(rev.cache_idx) else {
            return false;
        };
        if ctoken.is_cancelled() {
            return false;
        }
        let prefix = Self::revision_prefix(addr, hashin);
        let present = match cache
            .meta_op(
                &format!("list remote revision {prefix}"),
                cache.backend.list_names(&prefix),
            )
            .await
        {
            Ok(names) => names,
            Err(e) => {
                cache.note_err("revision listing", &e);
                return false;
            }
        };
        cache.note_ok();
        // Compare in key space: the listing returns the segment `Self::key` wrote,
        // which is `key_segment` of the blob's remote name, not the name itself.
        let present: std::collections::HashSet<&str> = present.iter().map(String::as_str).collect();
        blobs
            .iter()
            .all(|blob| present.contains(key_segment(&blob.remote).as_str()))
    }

    /// Stream one blob of `rev`, by its remote `name`, from the cache that
    /// served its manifest into a temp file under `dest_dir`, as stored (the
    /// engine checks it and copies it verbatim into the local cache — see
    /// [`Engine::pull_remote_blobs`]).
    ///
    /// `Ok(None)` when the cache no longer has the object, the transfer failed
    /// (already noted on the cache), or the request was cancelled — all of which
    /// mean "this cache cannot serve the blob". Local temp-file I/O failures are
    /// genuinely fatal and propagate.
    pub(crate) async fn fetch_blob(
        &self,
        ctoken: &dyn Cancellable,
        rev: &RemoteRevision,
        addr: &Addr,
        hashin: &str,
        name: &str,
        dest_dir: &Path,
    ) -> anyhow::Result<Option<TempBlob>> {
        let cache = self
            .caches
            .get(rev.cache_idx)
            .context("remote cache index out of range")?;
        // Bulk half of the request budget, held for the whole stream — the
        // download *is* the slot's occupancy.
        let _slot = cache.bulk_slot(name).await?;
        Self::download_blob(cache, ctoken, addr, hashin, name, dest_dir).await
    }

    /// [`Self::fetch_blob`] for a small blob ([`DOWNLOAD_AS_PROOF_MAX_BYTES`])
    /// that a hit/miss decision waits for: a metadata request, so it never queues
    /// behind bulk transfers and is bounded by [`METADATA_TIMEOUT`] (see
    /// [`ConfiguredCache::meta_op`]).
    async fn fetch_small_blob(
        &self,
        ctoken: &dyn Cancellable,
        rev: &RemoteRevision,
        addr: &Addr,
        hashin: &str,
        name: &str,
        dest_dir: &Path,
    ) -> anyhow::Result<Option<TempBlob>> {
        let cache = self
            .caches
            .get(rev.cache_idx)
            .context("remote cache index out of range")?;
        // The download's own result is nested: its errors are the local side's,
        // fatal, and the outer one is the request's, a miss held against the
        // cache.
        let download = async {
            anyhow::Ok(Self::download_blob(cache, ctoken, addr, hashin, name, dest_dir).await)
        };
        match cache
            .meta_op(&format!("download small remote blob {name}"), download)
            .await
        {
            Ok(downloaded) => downloaded,
            Err(e) => {
                cache.note_err("blob download", &e);
                Ok(None)
            }
        }
    }

    /// The transfer itself, under whichever request slot the caller holds.
    async fn download_blob(
        cache: &ConfiguredCache,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        name: &str,
        dest_dir: &Path,
    ) -> anyhow::Result<Option<TempBlob>> {
        let key = Self::key(addr, hashin, name);
        // Every early exit below — and every point the caller can drop this
        // future — unlinks the partial temp through `TempBlob`'s drop.
        let temp = TempBlob::new(dest_dir);
        // Created here, so a temp dir that cannot take the file is the local,
        // genuinely fatal failure it is (propagated) rather than a miss held
        // against the cache. The backend truncates and fills it.
        create_dest(temp.path())
            .await
            .with_context(|| format!("create temp for remote blob {name}"))?;
        // Race the transfer against cancellation. Without this a Ctrl-C during a
        // large pull is ignored until the transfer ends — and the transfer is
        // exactly where a wedged connection sits, so the run the user just
        // cancelled keeps hanging. A stall without a cancel is the watchdog's
        // inside `get_to_file_checked`.
        let fetched = tokio::select! {
            biased;
            () = ctoken.cancelled() => return Ok(None),
            r = get_to_file_checked(cache.backend.as_ref(), &key, temp.path()) => r,
        };
        match fetched {
            Ok(Some(_)) => {}
            // Manifest names a blob the cache no longer has → incomplete.
            Ok(None) => return Ok(None),
            Err(e) => {
                // A network error from the cache → best-effort miss.
                cache.note_err(
                    "blob download",
                    &e.context(format!("stream remote blob {name}")),
                );
                return Ok(None);
            }
        }
        cache.note_ok();
        Ok(Some(temp))
    }
}

/// Report the bulk transfer budget's free slots to the saturation watchdog,
/// immediately before queueing on it.
///
/// `remote-cache-transfer` was registered with the [`Limiter`] set and never
/// observed, so the one diagnostic that would have named a saturated blob budget
/// reported nothing — the metadata half was wired, the bulk half was not. Read
/// *before* the `acquire`, so a full budget shows as zero rather than as the one
/// slot this caller is about to take.
///
/// [`Limiter`]: crate::engine::diag::Limiter
fn observe_transfer_slots(cache: &ConfiguredCache) {
    let d = crate::engine::diag::global();
    d.limiter("remote-cache-transfer")
        .observe(cache.shared_slots.available_permits(), d.now_ms());
}

/// The unbounded body of [`RemoteCacheSet::read_small`] and
/// [`ScratchSource::read_small`], split out so the timeout can wrap it as a
/// single future. Its bytes are counted here, as a download's are in
/// [`watch_growth`], whatever the backend.
async fn read_small_inner(cache: &ConfiguredCache, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
    let got = cache
        .backend
        .read_small(key)
        .await
        .with_context(|| format!("read remote object {key}"))?;
    if let Some(bytes) = &got {
        crate::engine::diag::global().add_bytes(
            crate::engine::diag::Op::RemoteCacheRead,
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
        );
    }
    Ok(got)
}

/// Copy `reader` verbatim into a new file at `dest`: the digest of the bytes
/// copied.
fn copy_to_file(mut reader: impl std::io::Read, dest: &Path) -> anyhow::Result<blake3::Hash> {
    let file =
        std::fs::File::create(dest).with_context(|| format!("create temp {}", dest.display()))?;
    let mut file = DigestWriter::new(file);
    std::io::copy(&mut reader, &mut file).context("copy")?;
    Ok(file.digest())
}

/// Copy the file at `src` verbatim into `writer`: how many bytes, and their
/// digest.
fn copy_file_to(src: &Path, writer: impl std::io::Write) -> anyhow::Result<(u64, blake3::Hash)> {
    let mut file =
        std::fs::File::open(src).with_context(|| format!("open temp {}", src.display()))?;
    let mut writer = DigestWriter::new(writer);
    let copied = std::io::copy(&mut file, &mut writer).context("copy")?;
    Ok((copied, writer.digest()))
}

/// How long a download may go without its file growing before the host fails
/// it. A backend writes bytes as they arrive (the `CacheBackend` contract), so
/// a file that stops growing is a transfer that stopped: one that never
/// opened, or one wedged mid-stream.
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the watchdog stats the file.
const DOWNLOAD_STALL_POLL: Duration = Duration::from_secs(5);

/// What the host refuses of a backend's answer, or of its own request, at the
/// seam (D31). Every one is a miss, held against the cache like any backend
/// failure: the entry is not trusted, nothing reaches the local cache.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub(crate) enum SeamRefusal {
    /// A download's destination must be absolute: a backend does not share the
    /// host's working directory.
    #[error("the destination {0:?} is not an absolute path")]
    RelativeDest(PathBuf),
    /// The backend reported `reported` bytes written; the file holds `on_disk`.
    #[error("the backend reported {reported} bytes written, the file holds {on_disk}")]
    BytesWritten { reported: u64, on_disk: u64 },
    /// A manifest fetched under one target's key names another target.
    #[error("the manifest is for target {found:?}, not {expected:?}")]
    ManifestTarget { expected: String, found: String },
    /// A manifest fetched under one hashin names another.
    #[error("the manifest is for hashin {found:?}, not {expected:?}")]
    ManifestHashin { expected: String, found: String },
    /// A blob's size differs from its manifest entry's.
    #[error("blob {name} holds {actual} bytes, its manifest entry says {expected}")]
    BlobSize {
        name: String,
        expected: u64,
        actual: u64,
    },
    /// A blob's bytes do not hash to the digest in its name.
    #[error("blob {name} holds bytes whose digest is {actual}")]
    BlobDigest { name: String, actual: String },
    /// The download's file did not grow for [`DOWNLOAD_STALL_TIMEOUT`].
    #[error("no bytes arrived for {}s", .0.as_secs())]
    Stalled(Duration),
}

/// Create (or truncate) the file a download lands in, refusing a relative
/// path: the host's own side, before the backend is asked.
async fn create_dest(dest: &Path) -> anyhow::Result<()> {
    if !dest.is_absolute() {
        return Err(SeamRefusal::RelativeDest(dest.to_path_buf()).into());
    }
    tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("create {}", dest.display()))?;
    Ok(())
}

/// [`CacheBackend::get_to_file`] with the host's side of the contract (D31):
/// `dest` must be absolute, the transfer fails once `dest` stops growing for
/// [`DOWNLOAD_STALL_TIMEOUT`], and an `Ok(Some(n))` must match the file's
/// length. Every refusal is a [`SeamRefusal`].
pub(crate) async fn get_to_file_checked(
    backend: &dyn CacheBackend,
    key: &str,
    dest: &Path,
) -> anyhow::Result<Option<u64>> {
    if !dest.is_absolute() {
        return Err(SeamRefusal::RelativeDest(dest.to_path_buf()).into());
    }
    let counted = |bytes| {
        crate::engine::diag::global().add_bytes(crate::engine::diag::Op::RemoteCacheRead, bytes);
    };
    let Some(reported) = watch_growth(dest, backend.get_to_file(key, dest), counted).await? else {
        return Ok(None);
    };
    let on_disk = tokio::fs::metadata(dest)
        .await
        .with_context(|| format!("stat downloaded {}", dest.display()))?
        .len();
    if on_disk != reported {
        return Err(SeamRefusal::BytesWritten { reported, on_disk }.into());
    }
    Ok(Some(reported))
}

/// Drive `transfer`, failing it with [`SeamRefusal::Stalled`] once `dest`'s
/// length has not changed for [`DOWNLOAD_STALL_TIMEOUT`].
///
/// Each growth it sees goes to `counted`, the rest at the end, so a download's
/// bytes are counted here for every backend: a plugin's transfer happens where
/// no host counter reaches.
///
/// A sync stat on purpose: it is one syscall every few seconds, and it keeps
/// the poll deterministic under a paused test clock.
async fn watch_growth<T>(
    dest: &Path,
    transfer: impl Future<Output = anyhow::Result<T>>,
    counted: impl Fn(u64),
) -> anyhow::Result<T> {
    let len = || std::fs::metadata(dest).map_or(0, |m| m.len());
    let mut tick = tokio::time::interval(DOWNLOAD_STALL_POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last = len();
    let mut grew_at = tokio::time::Instant::now();
    tokio::pin!(transfer);
    loop {
        tokio::select! {
            biased;
            r = &mut transfer => {
                if r.is_ok() {
                    counted(len().saturating_sub(last));
                }
                return r;
            }
            now = tick.tick() => {
                let current = len();
                if current != last {
                    counted(current.saturating_sub(last));
                    last = current;
                    grew_at = now;
                } else if now.duration_since(grew_at) >= DOWNLOAD_STALL_TIMEOUT {
                    return Err(SeamRefusal::Stalled(DOWNLOAD_STALL_TIMEOUT).into());
                }
            }
        }
    }
}

/// Stable hash of the definition set (order-independent) used to invalidate the
/// persisted latency order when caches are added, removed, or re-pointed —
/// including re-pointed at a different `endpoint`/`region`, which changes what
/// host a cache talks to and so what its measured latency means.
/// `concurrency` is excluded — it does not affect which caches exist or how fast
/// they are, so changing it must not force a re-measure.
///
/// `credential` is included: the persisted order holds only uncredentialed
/// caches, so a cache that loses its credential has never been measured and
/// must not be appended to a stale order. It is hashed only when set, so a
/// definition set with no credential keeps the hash it had before credentials.
fn config_hash(defs: &[RemoteCacheDef]) -> String {
    let mut sorted: Vec<&RemoteCacheDef> = defs.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    let mut h = xxhash_rust::xxh3::Xxh3::new();
    for d in sorted {
        h.update(d.name.as_bytes());
        h.update(&[0]);
        h.update(d.uri.as_bytes());
        h.update(&[0]);
        h.update(d.endpoint.as_deref().unwrap_or_default().as_bytes());
        h.update(&[0]);
        h.update(d.region.as_deref().unwrap_or_default().as_bytes());
        h.update(&[d.read as u8, d.write as u8]);
        if let Some(credential) = &d.credential {
            // An address is UTF-8, so it never holds the 0xff terminator.
            h.update(b"credential\0");
            h.update(credential.format().as_bytes());
        }
        h.update(&[0xff]);
    }
    format!("{:016x}", h.digest())
}

/// Longest a readable key segment may be before it is truncated and hashed.
/// Object stores cap the whole key (some at 1024 bytes), and a segment past this
/// has stopped being readable anyway.
const KEY_SEGMENT_MAX: usize = 96;

/// Marker separating the readable part of a rewritten segment from its hash.
/// A segment containing it is never kept verbatim, so the *last* occurrence in
/// an emitted segment is always the marker — that keeps the mapping injective.
const KEY_HASH_MARKER: &str = "--";

/// The address's target name plus its args, as one segment: `name@k=v,k=v`.
fn addr_name_segment(addr: &Addr) -> String {
    if addr.args.is_empty() {
        return addr.name.clone();
    }
    let mut s = addr.name.clone();
    s.push('@');
    for (i, (k, v)) in addr.args.iter().enumerate() {
        if i > 0 {
            s.push(',');
        }
        s.push_str(k);
        s.push('=');
        s.push_str(v);
    }
    s
}

/// Whether a segment can be used verbatim in an object key.
fn key_segment_is_plain(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= KEY_SEGMENT_MAX
        && raw != "."
        && raw != ".."
        && !raw.contains(KEY_HASH_MARKER)
        && raw
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '=' | ','))
}

/// Render one path component readable but unambiguous. A plain segment passes
/// through untouched; anything else has its unsafe characters replaced, is
/// truncated, and carries a hash of the *original* so two distinct inputs can
/// never collapse onto the same segment.
fn key_segment(raw: &str) -> String {
    if key_segment_is_plain(raw) {
        return raw.to_string();
    }
    let mut out: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | '=' | ',') {
                c
            } else {
                '_'
            }
        })
        .take(KEY_SEGMENT_MAX)
        .collect();
    out.push_str(KEY_HASH_MARKER);
    out.push_str(&format!(
        "{:016x}",
        xxhash_rust::xxh3::xxh3_64(raw.as_bytes())
    ));
    out
}

impl Engine {
    pub fn remote_caches(&self) -> &Arc<RemoteCacheSet> {
        &self.remote_caches
    }

    /// Push a just-cached revision to the writable remote caches on a detached
    /// background task. The request's `bg_pending` counter (the same one sandbox
    /// cleanup uses) is bumped for the lifetime of the task, so the CLI/TUI stays
    /// open until the upload drains — but the build's critical path never waits
    /// on the network. The upload is bracketed by `RemoteCacheWrite{Start,End}`
    /// events so a long push surfaces in the TUI's slow-target breakdown.
    ///
    /// The task takes its own read lock on the revision while it reads it, and
    /// releases it before letting go of the request: the build's read lasts only
    /// as long as the build's artifacts, which can be gone before the push starts.
    ///
    /// **The task must always finish.** Both exit paths spin until `bg_pending`
    /// hits zero (`tui/backend/ci.rs`, `tui/backend/interactive.rs`) with no
    /// timeout of their own, and the CI backend has no `q` escape — so a push
    /// that never returns means `heph` never exits. Hence the two escapes below:
    /// the request's cancellation token, and [`UPLOAD_DEADLINE`] as a backstop.
    ///
    /// No-op when no caches are configured or none are writable.
    pub(crate) fn spawn_remote_upload(
        self: &Arc<Self>,
        rs: &Arc<crate::engine::request_state::RequestState>,
        addr: Addr,
        hashin: String,
    ) {
        use std::sync::atomic::Ordering;
        if self.remote_caches.is_empty() || !self.remote_caches.has_writable() {
            return;
        }
        let bg_pending = rs.bg_pending();
        // Count before spawning so shutdown can never observe the task as already
        // drained; the guard below drops it back once the upload finishes (or the
        // task panics).
        bg_pending.fetch_add(1, Ordering::AcqRel);
        let engine = Arc::clone(self);
        let rs = Arc::clone(rs);
        tokio::spawn(async move {
            struct Decrement(crate::engine::sandbox_cleaner::PendingCounter);
            impl Drop for Decrement {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::AcqRel);
                }
            }
            let _dec = Decrement(bg_pending);

            rs.emit(
                crate::engine::event::BuildEventKind::RemoteCacheWriteStart {
                    addr: addr.format(),
                },
            );
            // Queue for one of the `MAX_CONCURRENT_UPLOADS` slots. Taken *after*
            // the start event so a push waiting its turn still shows as an
            // in-flight `↑` op — the wait is real time the upload is pending.
            // A closed semaphore is impossible (it is a process-lifetime static),
            // but treat it as "skip the push" rather than unwrapping: an upload is
            // best-effort and must never fail the build.
            //
            // The whole thing — queueing included — races cancellation and a
            // deadline, so this task can never be what keeps the process alive.
            let ctoken = rs.ctoken().clone_arc();
            let push = async {
                // A target whose lookup skipped a credentialed cache while its
                // closure walk ran fetches the credential now, once the walk
                // is done and finds it outside the set (D36). Before the slot
                // and the read: waiting here holds nothing.
                engine
                    .bootstrap_cache_credentials_for_upload(&rs, &addr)
                    .await;
                let _permit = match UPLOAD_SLOTS.acquire().await {
                    Ok(permit) => permit,
                    Err(e) => {
                        warn!(error = ?e, %addr, "remote cache upload slot unavailable");
                        return Upload::NotStored;
                    }
                };
                // The upload reads the revision's manifest and blobs, so it
                // holds its own read on the revision for exactly that long —
                // the build's read lives only as long as the build's artifacts,
                // and without one a `clean` in another process could delete
                // the bytes mid-push. A rebuild cannot replace them: it names
                // its blobs anew. Taken
                // after the slot, so a queued push pins nothing. Only a delete
                // of this revision can make it wait.
                let read = match engine.result_lock().read(&addr, &hashin, rs.ctoken()).await {
                    Ok(read) => read,
                    Err(e) => {
                        warn!(error = ?e, %addr, "remote cache upload could not lock the revision");
                        return Upload::NotStored;
                    }
                };
                let upload = engine.upload_to_remote(&addr, &hashin).await;
                drop(read);
                upload
            };
            let error = tokio::select! {
                biased;
                () = ctoken.cancelled() => Some(crate::engine::event::STOPPED),
                r = tokio::time::timeout(UPLOAD_DEADLINE, push) => match r {
                    Ok(Upload::Stored | Upload::Skipped) => None,
                    Ok(Upload::NotStored) => Some(NOT_STORED),
                    Err(_) => {
                        warn!(
                            %addr,
                            "remote cache upload abandoned after {UPLOAD_DEADLINE:?}; \
                             the revision stays in the local cache",
                        );
                        Some(crate::engine::event::STOPPED)
                    }
                }
            };
            rs.emit(crate::engine::event::BuildEventKind::RemoteCacheWriteEnd {
                addr: addr.format(),
                error: error.map(str::to_owned),
            });

            // Release the request before `_dec` gives its slot back. This task
            // can be the last owner of the `RequestStateData` — it outlives the
            // app future — and dropping it is what submits the request's
            // deferred cache-history trims (`RequestState::defer_trim`). Letting
            // `_dec` go first would leave a window where the counter reads zero
            // and the shutdown drain exits with those trims never enqueued.
            drop(rs);
        });
    }

    /// The directory for transient transfer temp files — alongside the cache, so temp
    /// and final live on the same filesystem — created, and swept once per engine
    /// of anything a previous run abandoned.
    ///
    /// The path is only reachable through here, so it cannot be named without
    /// having been created. The sweep runs once, not per transfer: it is a
    /// `read_dir` plus a `stat` per entry, and this sits on the path of every
    /// upload and every pull — at a hundred thousand targets, re-walking the
    /// directory each time would cost far more than the residue it reclaims.
    ///
    /// It is also *detached*, so the first transfer of the run does not wait on
    /// it. Nothing depends on the sweep having finished — its whole job is
    /// deleting files this process will never look at — and a directory holding a
    /// large backlog is precisely the case where it is slow and the case where
    /// waiting would be most visible. Both it and the `create_dir_all` go to the
    /// blocking pool.
    pub(crate) async fn remote_tmp_dir(&self) -> anyhow::Result<&Path> {
        let dir = self
            .remote_tmp_ready
            .get_or_try_init(|| {
                let dir = self.home.join("cache").join("remote-tmp");
                async move {
                    let dir = hcore::blocking::run(move || {
                        std::fs::create_dir_all(&dir)
                            .with_context(|| format!("create remote temp dir {}", dir.display()))?;
                        // Absolute, so every download's destination is (D31).
                        std::path::absolute(&dir)
                            .with_context(|| format!("resolve remote temp dir {}", dir.display()))
                    })
                    .await?;
                    tokio::spawn(enclose::enclose!((dir) async move {
                        hcore::blocking::run(move || sweep_abandoned_temps(&dir)).await;
                    }));
                    anyhow::Ok(dir)
                }
            })
            .await?;
        Ok(dir.as_path())
    }

    /// Push a just-cached revision to the writable remote caches. Reads the
    /// local manifest + blobs, copies each blob as stored into a temp file, and
    /// streams them up. Best-effort — never fails the build.
    pub(crate) async fn upload_to_remote(self: &Arc<Self>, addr: &Addr, hashin: &str) -> Upload {
        if self.remote_caches.is_empty() || !self.remote_caches.has_writable() {
            return Upload::Skipped;
        }
        match self.upload_to_remote_inner(addr, hashin).await {
            Ok(upload) => upload,
            Err(e) => {
                let (error, _) = scrubbed_line(&hcore::hmemoizer::chain_message(&e));
                warn!(error, %addr, "remote cache upload failed");
                debug!(error = %scrubbed_chain(&e), %addr, "remote cache upload failed");
                Upload::NotStored
            }
        }
    }

    async fn upload_to_remote_inner(&self, addr: &Addr, hashin: &str) -> anyhow::Result<Upload> {
        // Off the worker, not the synchronous `read_manifest`: this task is spawned
        // the moment `cache_locally` returns, so the manifest key it reads is the
        // one just *queued* to the sqlite writer, and `reader` parks on that
        // commit. Up to `MAX_CONCURRENT_UPLOADS` of these run at once on plain
        // runtime workers — the exact shape that stalls the reactor.
        let manifest = {
            let (local_cache, addr, hashin) =
                (self.local_cache.clone(), addr.clone(), hashin.to_string());
            hcore::blocking::run(move || Self::read_manifest_from(&local_cache, &addr, &hashin))
                .await?
        };
        let Some(manifest) = manifest else {
            return Ok(Upload::Skipped);
        };
        // A revision whose outputs name host paths is valid only on a host that
        // has them, so it never leaves this one (I6). The run already fails a
        // target that declares paths with `cache.remote` on; this refuses an
        // entry that reached here anyway, whatever `cache.remote` says.
        if !manifest.host_paths.is_empty() {
            info!(
                %addr,
                hashin,
                host_paths = manifest.host_paths.len(),
                "not uploading a cache entry that declares host paths",
            );
            return Ok(Upload::Skipped);
        }

        let tmp_dir = self.remote_tmp_dir().await?;

        // Copy every blob, as stored, to a temp file (synchronous local I/O, off
        // the runtime workers via `run_codec`; the non-`Send` local reader stays
        // on that thread and never crosses an await). The local cache already
        // chose each blob's encoding when it wrote it (see `cache_codec`), so
        // the remote takes the stored bytes verbatim, and the remote manifest
        // records the local encoding: no blob is encoded here. The copy also
        // hashes them, which is what the blob's remote name is made of.
        //
        // One `run_codec` **per artifact**, not one for the whole revision: a
        // single closure over every artifact holds one [`CODEC_SLOTS`] permit for
        // the entire revision and copies it serially, so a wide revision would
        // use one core while a critical-path download queues behind it.
        let copies: Vec<_> = manifest
            .artifacts
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let (local_cache, addr, hashin, tmp_dir) = (
                    self.local_cache.clone(),
                    addr.clone(),
                    hashin.to_string(),
                    tmp_dir.to_path_buf(),
                );
                let name = a.name.clone();
                async move {
                    run_codec("upload copy", move || {
                        use std::io::Read;
                        let sized = local_cache
                            .reader(&addr, &hashin, &name)
                            .with_context(|| format!("open local blob {name}"))?;
                        // Guarded from the moment the path exists: this closure
                        // runs to completion on the blocking pool even when the
                        // awaiting future is long gone, and the `TempBlob` it
                        // returns is then dropped with the unwanted answer.
                        let temp = TempBlob::new(&tmp_dir);
                        let reader = sized.reader.take(sized.size);
                        let digest = copy_to_file(reader, temp.path())
                            .with_context(|| format!("copy local blob {name}"))?;
                        Ok((i, remote_entry_name(&name, &digest), temp))
                    })
                    .await
                }
            })
            .collect();
        // Bounded so a revision with thousands of artifacts doesn't open a temp
        // file per artifact at once; `CODEC_SLOTS` bounds the CPU underneath.
        // Unordered, so a slow copy holds none back, then sorted back into
        // manifest order.
        let mut prepared: Vec<(usize, String, TempBlob)> = stream::iter(copies)
            .buffer_unordered(REVISION_BLOB_CONCURRENCY)
            .try_collect()
            .await?;
        prepared.sort_unstable_by_key(|(i, ..)| *i);

        // Build the remote manifest from the local one, in its order, each
        // artifact keeping the encoding its blob is stored in, under its remote
        // name.
        let remote_manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: manifest.target.clone(),
            hashin: hashin.to_string(),
            artifacts: manifest
                .artifacts
                .iter()
                .zip(&prepared)
                .map(|(a, (_, name, _))| RemoteManifestArtifact {
                    hashout: a.hashout.clone(),
                    group: a.group.clone(),
                    name: name.clone(),
                    size: a.size,
                    r#type: a.r#type.clone(),
                    content_type: a.content_type.clone(),
                    encoding: a.encoding.clone(),
                })
                .collect(),
        };
        let manifest_bytes =
            borsh::to_vec(&remote_manifest).context("serialize remote manifest")?;

        let temps: Vec<(String, PathBuf)> = prepared
            .iter()
            .map(|(_, name, temp)| (name.clone(), temp.path().to_path_buf()))
            .collect();
        let stored = self
            .remote_caches
            .put_revision(addr, hashin, &manifest_bytes, &temps)
            .await;

        // `prepared` still owns every `TempBlob`, so the copies are unlinked
        // here — and equally on each `?` above, and if this whole push is
        // abandoned at `UPLOAD_DEADLINE` mid-`put_revision`.
        drop(prepared);
        Ok(if stored {
            Upload::Stored
        } else {
            Upload::NotStored
        })
    }

    /// Locate a revision on the remote and, if every blob a caller could ask for
    /// is still there, mirror its manifest into the local cache.
    ///
    /// This is the remote half of the hit/miss decision. `output_groups` are the
    /// groups the target's callers may ask for; the blobs backing them (plus
    /// support files, never logs — see [`Engine::needed_artifacts`]) are
    /// proven obtainable before the hit is accepted, so a revision whose blobs
    /// the remote has expired degrades to a miss (execute) instead of failing
    /// later, mid-read. The proof is one of two:
    ///
    /// - **A listing** ([`RemoteCacheSet::blobs_exist`]): no output blob is
    ///   downloaded.
    /// - **The download itself** ([`Self::download_as_proof`]), when the caller
    ///   this resolution runs for is about to read every one of them (`reads`,
    ///   the groups it asked for) and they are few and small
    ///   ([`DOWNLOAD_AS_PROOF_MAX_BYTES`]). The listing would only repeat what
    ///   the GETs say, one round trip earlier.
    ///
    /// `reads` picks the proof. The two can disagree (a blob that lists and
    /// cannot be read), so it can turn a hit into a miss; either answer is one
    /// whole revision, shared by every caller, and `reads` reaches no hash.
    ///
    /// Returns the mirrored local manifest plus the located
    /// [`RemoteRevision`], which callers keep to pull their own outputs on demand
    /// via [`Self::pull_remote_blobs`].
    ///
    /// Must be called under the target's gateway: it writes the manifest into
    /// the local cache, and the gateway excludes GC and other writers.
    ///
    /// The mirrored manifest may name blobs that are not local yet — it
    /// records the revision's identity and hashouts, not its residency. Every
    /// read path materializes what it needs first (see
    /// [`Engine::missing_local_blobs`]).
    pub(crate) async fn probe_remote_revision(
        &self,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        output_groups: &[String],
        reads: &[String],
    ) -> anyhow::Result<Option<(Manifest, RemoteRevision)>> {
        let Some(rev) = self
            .remote_caches
            .fetch_manifest(ctoken, addr, hashin)
            .await?
        else {
            return Ok(None);
        };

        let local_manifest = local_manifest_from_remote(&rev.manifest, hashin);
        // Resolve groups to blob names through the same "needed" rule the read
        // path uses, so presence is checked against exactly what will be read.
        let needed: Vec<RemoteBlob> = Self::needed_artifacts(&local_manifest, output_groups)
            .map(|a| {
                rev.blob(a)
                    .with_context(|| format!("{addr}: a mirrored blob is not its remote's"))
            })
            .collect::<anyhow::Result<_>>()?;
        // No manifest vouched for this entry, and reads go by name alone, so
        // mirroring the manifest adopts any blob already under one of its names.
        if !self
            .found_blobs_verify(addr, hashin, &local_manifest)
            .await?
        {
            return Ok(None);
        }

        let obtainable = if download_proves_presence(&local_manifest, output_groups, reads) {
            self.download_as_proof(ctoken, addr, hashin, &rev, &needed)
                .await?
        } else {
            self.remote_caches
                .blobs_exist(ctoken, &rev, addr, hashin, &needed)
                .await
        };
        if !obtainable {
            return Ok(None);
        }

        // Landed before the caller lets go of the gateway: still queued then, it
        // could replace the manifest of a rebuild that came after.
        let landed = self
            .commit_mirrored_manifest(addr, hashin, &local_manifest)
            .await
            .with_context(|| format!("mirror remote manifest for {addr} {hashin}"))?;
        if !landed {
            return Ok(None);
        }
        debug!(
            %addr,
            hashin,
            "mirrored a remote revision with no host paths; its local hits are unchecked",
        );

        Ok(Some((local_manifest, rev)))
    }

    /// Whether every blob already stored under a name `manifest` gives holds the
    /// bytes the name says. Called for an entry that has no manifest this heph
    /// reads.
    ///
    /// Only a digest name can be found: any other is of this mirror's own fresh
    /// generation. It is there because an earlier mirror was cut short, or
    /// because a newer heph's manifest names it. An older heph stores such a
    /// blob without checking it, hence the check here.
    ///
    /// Never a delete: someone else may be reading the blob, and a revision
    /// whose name holds the wrong bytes can only be a miss. The build it leads
    /// to names its own.
    async fn found_blobs_verify(
        &self,
        addr: &Addr,
        hashin: &str,
        manifest: &Manifest,
    ) -> anyhow::Result<bool> {
        let named: Vec<(String, String)> = manifest
            .artifacts
            .iter()
            .filter_map(|a| match LocalName::parse(&a.name) {
                LocalName::Digest { digest, .. } => Some((a.name.clone(), digest.to_owned())),
                LocalName::Generation { .. } | LocalName::Legacy { .. } => None,
            })
            .collect();
        if named.is_empty() {
            return Ok(true);
        }
        let (cache, a, h) = (self.local_cache.clone(), addr.clone(), hashin.to_owned());
        // One job for the lot: a wide revision is many lookups.
        hcore::blocking::run(move || {
            for (name, digest) in &named {
                if !cache
                    .exists(&a, &h, name)
                    .with_context(|| format!("probe local blob {name}"))?
                {
                    continue;
                }
                let mut stored = cache
                    .reader(&a, &h, name)
                    .with_context(|| format!("open local blob {name}"))?;
                let mut hashed = DigestWriter::new(std::io::sink());
                std::io::copy(&mut stored.reader, &mut hashed)
                    .with_context(|| format!("read local blob {name}"))?;
                let actual = hashed.digest().to_hex();
                if actual.as_str() != digest {
                    warn!(
                        addr = %a, hashin = %h, blob = name, actual = actual.as_str(),
                        "a cached blob does not hold the bytes its name says; \
                         not using the remote entry that names it"
                    );
                    return Ok(false);
                }
            }
            anyhow::Ok(true)
        })
        .await
        .with_context(|| format!("checking the local entry of {addr} {hashin}"))
    }

    /// Download `blobs` into the local cache as the proof that the remote can
    /// serve them: `true` once all are stored, `false` when one is not
    /// obtainable.
    ///
    /// Every blob is downloaded to a temp file before any is stored, so an
    /// expired blob, a dead remote or a cancellation stores nothing.
    ///
    /// A blob refused, or a store that fails, can leave the others' behind, and
    /// a store still queued when this future is dropped can land later. Neither
    /// is undone: each blob is under a name that stands for its bytes, so it is
    /// never served for others, and a digest name may be one another process
    /// reads. They go with the revision, whose every entry is listed when it is
    /// deleted.
    async fn download_as_proof(
        &self,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        rev: &RemoteRevision,
        blobs: &[RemoteBlob],
    ) -> anyhow::Result<bool> {
        if blobs.is_empty() {
            return Ok(true);
        }
        let tmp_dir = self.remote_tmp_dir().await?;
        // Unbounded: `download_proves_presence` caps how many there are.
        let fetches: Vec<_> = blobs
            .iter()
            .map(|blob| {
                self.remote_caches.fetch_small_blob(
                    ctoken,
                    rev,
                    addr,
                    hashin,
                    &blob.remote,
                    tmp_dir,
                )
            })
            .collect();
        // Raced against cancellation as a whole: the wait for a request slot
        // does not watch it.
        let fetched = tokio::select! {
            biased;
            () = ctoken.cancelled() => return Err(crate::engine::error::CancelledError.into()),
            r = futures::future::try_join_all(fetches) => r?,
        };
        if ctoken.is_cancelled() {
            return Err(crate::engine::error::CancelledError.into());
        }
        let Some(temps) = fetched.into_iter().collect::<Option<Vec<TempBlob>>>() else {
            debug!(%addr, hashin, "remote cache could not serve every blob; a miss");
            return Ok(false);
        };

        let stores: Vec<_> = blobs
            .iter()
            .zip(temps)
            .map(|(blob, temp)| self.store_remote_blob(addr, hashin, rev, blob, temp))
            .collect();
        let stored: Vec<bool> = join_all(stores)
            .await
            .into_iter()
            .collect::<anyhow::Result<_>>()?;
        Ok(stored.into_iter().all(|ok| ok))
    }

    /// Pull exactly `blobs` of `rev` into the local cache, each stored verbatim
    /// under the local name it was matched for ([`RemoteRevision::blob`]).
    /// Nothing else transfers — this is where a lazy read materializes, so it
    /// must stay scoped to the blobs the caller asked for.
    ///
    /// Runs under the per-addr riding **read** lock (which excludes GC's
    /// `try_write_revision`, so the revision cannot be reclaimed underneath). Pulls are
    /// single-flighted per blob by the caller, so two output groups needing the
    /// same support file transfer it once.
    ///
    /// `Ok(false)` when the remote could not serve one of them — the object was
    /// evicted between the presence check and the read, its transfer failed, or
    /// its bytes are not the ones its name and its manifest entry describe. That is **not** an error: the caller falls back to executing the target,
    /// exactly as it would have on a plain cache miss. Only genuinely fatal
    /// failures (local temp/codec I/O) and cancellation propagate as `Err`.
    pub(crate) async fn pull_remote_blobs(
        &self,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        rev: &RemoteRevision,
        blobs: &[RemoteBlob],
    ) -> anyhow::Result<bool> {
        if blobs.is_empty() {
            return Ok(true);
        }
        let tmp_dir = self.remote_tmp_dir().await?;

        // Bounded fan-out — see `REVISION_BLOB_CONCURRENCY`. A target whose caller
        // asks for many output groups must not open every stream at once.
        // Unordered, so one slow blob does not keep the next from a free slot.
        // Collected eagerly — see the note in `put_revision`.
        let pulls: Vec<_> = blobs
            .iter()
            .map(|blob| self.pull_remote_blob(ctoken, addr, hashin, rev, blob, tmp_dir))
            .collect();
        let served: Vec<bool> = stream::iter(pulls)
            .buffer_unordered(REVISION_BLOB_CONCURRENCY)
            .try_collect()
            .await?;
        Ok(served.into_iter().all(|ok| ok))
    }

    /// Stream one blob into a temp file, then copy it verbatim into the local
    /// cache. The temp file is dropped on both paths. `Ok(false)` if the remote
    /// could not serve it — see [`Self::pull_remote_blobs`].
    ///
    /// The [`TempBlob`] is handed **into** the copy closure rather than held
    /// here. Once [`run_codec`] has queued the job it runs whatever the caller
    /// does, so a guard left on this side would unlink the temp out from under a
    /// copy that is about to read it — turning a served blob into a spurious
    /// read failure. (The local-cache writer commits only on success, so the
    /// failed copy at least discards rather than publishing a truncated blob.)
    async fn pull_remote_blob(
        &self,
        ctoken: &dyn Cancellable,
        addr: &Addr,
        hashin: &str,
        rev: &RemoteRevision,
        blob: &RemoteBlob,
        tmp_dir: &Path,
    ) -> anyhow::Result<bool> {
        let Some(temp) = self
            .remote_caches
            .fetch_blob(ctoken, rev, addr, hashin, &blob.remote, tmp_dir)
            .await?
        else {
            if ctoken.is_cancelled() {
                return Err(crate::engine::error::CancelledError.into());
            }
            // Evicted between the presence check and the read, or the transfer
            // failed (already noted on the cache). Degrade to a miss.
            debug!(
                %addr,
                hashin,
                blob = blob.remote,
                "remote cache could not serve blob; rebuilding target",
            );
            return Ok(false);
        };
        self.store_remote_blob(addr, hashin, rev, blob, temp).await
    }

    /// Check a downloaded blob against its name and its entry in `rev`'s
    /// manifest, and copy it verbatim into the local cache. `Ok(false)` if a
    /// check refuses it, held against the cache. The copy runs to its end once
    /// queued, whatever the caller does.
    async fn store_remote_blob(
        &self,
        addr: &Addr,
        hashin: &str,
        rev: &RemoteRevision,
        blob: &RemoteBlob,
        temp: TempBlob,
    ) -> anyhow::Result<bool> {
        let RemoteBlob {
            local,
            remote,
            size: expected,
            encoding,
        } = blob.clone();
        let local_cache = self.local_cache.clone();
        let addr_owned = addr.clone();
        let hashin_owned = hashin.to_string();
        // Stored verbatim: the remote holds the bytes in the encoding the local
        // manifest (mirrored from the remote one) records, so nothing decodes.
        //
        // D31: the blob's decoded size must be the manifest entry's, checked
        // before anything is committed. A zstd blob's from its seek table (no
        // decode pass); a raw one's counted on the copy, its writer dropped
        // uncommitted on a mismatch. So is one whose bytes do not hash to the
        // digest in its remote name. A plain name (an older heph's) has none:
        // that heph overwrites the object in place, and only the size check
        // stands between a rewrite and this entry. The outer error is the
        // local side's, fatal; the inner one a refusal, a miss held against
        // the cache.
        let checked = run_codec(
            "download copy",
            move || -> anyhow::Result<Result<(), anyhow::Error>> {
                // `temp` is captured by value, so it is unlinked when this closure
                // ends — whether it ran, or was dropped un-run because the caller
                // went away before the pool picked the job up.
                let size_refusal = |actual| SeamRefusal::BlobSize {
                    name: remote.clone(),
                    expected,
                    actual,
                };
                if encoding == ManifestArtifactEncoding::Zstd {
                    let file = std::fs::File::open(temp.path()).with_context(|| {
                        format!("open downloaded blob {}", temp.path().display())
                    })?;
                    match cache_codec::SeekableDecoder::open(Box::new(file)) {
                        Ok(d) if d.decoded_len() == expected => {}
                        Ok(d) => return Ok(Err(size_refusal(d.decoded_len()).into())),
                        Err(e) => {
                            return Ok(Err(e.context(format!(
                                "read the seek table of downloaded blob {remote}"
                            ))));
                        }
                    }
                }
                let mut w = local_cache
                    .writer(&addr_owned, &hashin_owned, &local)
                    .with_context(|| format!("open local writer for downloaded blob {local}"))?;
                let (copied, digest) = copy_file_to(temp.path(), &mut w)
                    .with_context(|| format!("write downloaded blob {local}"))?;
                if encoding != ManifestArtifactEncoding::Zstd && copied != expected {
                    return Ok(Err(size_refusal(copied).into()));
                }
                let digest = digest.to_hex();
                if let (Some(named), _) = parse_remote_entry_name(&remote)
                    && named != digest.as_str()
                {
                    return Ok(Err(SeamRefusal::BlobDigest {
                        name: remote.clone(),
                        actual: digest.to_string(),
                    }
                    .into()));
                }
                // Before the commit: the local cache never holds what a Mac
                // cannot unpack, and no later read has to look again.
                if hcore::case_clash::refused_here() {
                    output_case::check_downloaded(&addr_owned, temp.path(), &encoding)?;
                }
                w.commit()
                    .with_context(|| format!("commit downloaded blob {local}"))?;
                Ok(Ok(()))
            },
        )
        .await?;
        match checked {
            Ok(()) => Ok(true),
            Err(refusal) => {
                self.remote_caches.note_err(
                    rev,
                    "blob check",
                    &refusal.context(format!("check remote blob {} of {addr}", blob.remote)),
                );
                Ok(false)
            }
        }
    }
}

/// The most output bytes, decoded, that [`Engine::probe_remote_revision`]
/// downloads to prove a revision is obtainable.
///
/// The probe holds the target's write lock, and every other caller of the
/// target waits for it: a dependent that only wants its `hashout` must not wait
/// for a large download to save one listing. The downloads also take metadata
/// slots, which must stay short (see [`META_SLOT_RESERVE`]).
const DOWNLOAD_AS_PROOF_MAX_BYTES: u64 = 1024 * 1024;

/// The most blobs it downloads. One listing is saved however many there are,
/// while the wait is that of the slowest.
const DOWNLOAD_AS_PROOF_MAX_BLOBS: usize = 8;

/// Whether a caller reading the groups `reads` is about to download every blob
/// the groups `output_groups` need, and those are few and small enough to
/// download under the gateway (see [`DOWNLOAD_AS_PROOF_MAX_BYTES`]).
fn download_proves_presence(
    manifest: &Manifest,
    output_groups: &[String],
    reads: &[String],
) -> bool {
    let read: std::collections::HashSet<&str> = Engine::needed_artifacts(manifest, reads)
        .map(|a| a.name.as_str())
        .collect();
    let (mut blobs, mut bytes) = (0usize, 0u64);
    for a in Engine::needed_artifacts(manifest, output_groups) {
        blobs += 1;
        bytes = bytes.saturating_add(a.size);
        if blobs > DOWNLOAD_AS_PROOF_MAX_BLOBS
            || bytes > DOWNLOAD_AS_PROOF_MAX_BYTES
            || !read.contains(a.name.as_str())
        {
            return false;
        }
    }
    true
}

/// The local view of a remote manifest: a [`MANIFEST_CURRENT`] revision with the
/// same artifacts and encodings, since a download stores the remote bytes
/// verbatim, each under its local v3 name ([`local_entry_name_of_remote`]). Plain
/// remote names share one fresh generation, so two calls name them differently:
/// this makes the manifest to mirror, not one to compare with.
///
/// It declares no host paths: the remote carries none (an entry that declares
/// some is never uploaded), so a mirrored revision is served without a liveness
/// check.
fn local_manifest_from_remote(remote: &RemoteManifest, hashin: &str) -> Manifest {
    let generation = Generation::fresh();
    Manifest {
        version: MANIFEST_V3_VERSION.to_string(),
        target: remote.target.clone(),
        created_at_nanos: Utc::now().timestamp_nanos_opt().unwrap_or(0),
        hashin: hashin.to_string(),
        artifacts: remote
            .artifacts
            .iter()
            .map(|a| ManifestArtifact {
                hashout: a.hashout.clone(),
                group: a.group.clone(),
                name: local_entry_name_of_remote(&a.name, generation),
                size: a.size,
                r#type: a.r#type.clone(),
                content_type: a.content_type.clone(),
                encoding: a.encoding.clone(),
            })
            .collect(),
        host_paths: Vec::new(),
    }
}

#[cfg(test)]
#[path = "remote_cache_golden.rs"]
mod golden;

#[cfg(test)]
#[path = "remote_cache_stub.rs"]
pub(crate) mod stub;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cache_backend_registry::MissingCacheBackend;
    use crate::engine::local_cache::MANIFEST_CURRENT;
    use async_trait::async_trait;
    use hconfig::DEFAULT_CACHE_CONCURRENCY;
    use std::pin::Pin;
    use tokio::io::{AsyncRead, AsyncWrite};

    fn def(name: &str, uri: &str, read: bool, write: bool) -> RemoteCacheDef {
        RemoteCacheDef {
            name: name.to_string(),
            uri: uri.to_string(),
            read,
            write,
            concurrency: DEFAULT_CACHE_CONCURRENCY,
            endpoint: None,
            region: None,
            credential: None,
        }
    }

    /// A cache that cannot be built is told by its name, with none of the
    /// login or the query its URI may hold: one core opens itself, and one
    /// whose text before `://` is no scheme but a login.
    #[test]
    fn a_refused_cache_is_named_without_its_uris_secrets() {
        for (uri, says) in [
            ("https://SECRETu:SECRETp@h:8443/a//b?k=SECRETq", "h:8443"),
            ("SECRETu:SECRETp@h/p?next=a://b", "no host"),
            ("st://SECRETu:SECRETp@h/p?k=SECRETq", "`st://`"),
        ] {
            let e = RemoteCacheSet::new(&[def("corp", uri, true, true)], PathBuf::new())
                .err()
                .expect("refused");
            for text in [format!("{e:#}"), format!("{e:?}")] {
                assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
                assert!(text.contains("`corp`") && text.contains(says), "{text}");
            }
        }
    }

    /// What `heph tool cache measure-latency` prints of a cache, and its
    /// debug output. A URI with nothing to hide is told as it was written.
    #[tokio::test]
    async fn a_cache_is_shown_without_its_uris_secrets() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = dir.path().join("store@1");
        std::fs::create_dir(&store).expect("store");
        let at = format!("file://{}", store.display());
        for (uri, shown) in [
            (format!("{at}?k=SECRETq#SECRETf"), at.as_str()),
            (at.clone(), at.as_str()),
            ("memory:///repo-a/".to_owned(), "memory:///repo-a/"),
        ] {
            let set =
                RemoteCacheSet::new(&[def("corp", &uri, true, true)], dir.path().to_path_buf())
                    .expect("set");
            let rows = set.measure_latency().await;
            assert_eq!(rows.first().expect("a row").uri, shown);
        }

        let def = RemoteCacheDef {
            endpoint: Some("https://SECRETu:SECRETp@e.example".to_owned()),
            ..def("corp", "https://SECRETu:SECRETp@h/p?k=SECRETq", true, true)
        };
        let text = format!("{def:?}");
        assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
        for says in ["corp", "https://h/p", "https://e.example"] {
            assert!(text.contains(says), "{text}");
        }
    }

    /// Each cache reads credentials from a namespace derived from its name, and
    /// the derivation flattens everything a shell cannot spell — so two names
    /// can land on one namespace. Resolving that by position would have one
    /// cache silently signing with the other's credentials; name both and stop.
    #[test]
    fn caches_that_share_an_environment_namespace_are_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = RemoteCacheSet::new(
            &[
                def("build-cache", "memory:///a", true, true),
                def("build.cache", "memory:///b", true, true),
            ],
            dir.path().to_path_buf(),
        )
        .err()
        .expect("a shared namespace must not be accepted");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("build-cache") && msg.contains("build.cache"),
            "{msg}"
        );
        assert!(msg.contains("HEPH_CACHE_BUILD_CACHE_"), "{msg}");

        // Distinct namespaces are of course fine.
        RemoteCacheSet::new(
            &[
                def("build-cache", "memory:///a", true, true),
                def("other", "memory:///b", true, true),
            ],
            dir.path().to_path_buf(),
        )
        .expect("distinct namespaces");
    }

    /// A token that is never cancelled — the default for tests that aren't
    /// exercising cancellation.
    fn never() -> hcore::hasync::StdCancellationToken {
        hcore::hasync::StdCancellationToken::new()
    }

    fn addr() -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from("p"),
            "t".to_string(),
            Default::default(),
        )
    }

    fn mk_addr(pkg: &str, name: &str, args: &[(&str, &str)]) -> Addr {
        Addr::new(
            hmodel::htpkg::PkgBuf::from(pkg),
            name.to_string(),
            args.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    /// `remote-cache-transfer` was registered with the saturation watchdog and
    /// never observed, so the diagnostic that would name a saturated blob budget
    /// reported nothing — the metadata half was wired, the bulk half was not.
    /// Which meant the one failure this tooling exists to explain, a wide pull or
    /// push eating the whole request budget, showed up as a build that had simply
    /// gone quiet.
    #[tokio::test]
    async fn a_saturated_transfer_budget_is_reported_to_the_watchdog() {
        let cache = ConfiguredCache::new(
            def("probe", "memory:///probe", true, true),
            Arc::new(FailBackend),
        );
        let bulk = cache.shared_slots.available_permits();
        assert!(bulk > 0, "the cache must start with a bulk budget");

        let d = crate::engine::diag::global();
        // Not saturated while slots are free — an observation must clear, too.
        observe_transfer_slots(&cache);
        assert!(
            !d.saturated(d.now_ms())
                .iter()
                .any(|(name, _)| *name == "remote-cache-transfer"),
            "an available budget must not read as saturated",
        );

        let _held = cache
            .shared_slots
            .acquire_many(u32::try_from(bulk).expect("budget fits"))
            .await
            .expect("take the whole bulk budget");
        observe_transfer_slots(&cache);
        assert!(
            d.saturated(d.now_ms() + 1_000)
                .iter()
                .any(|(name, _)| *name == "remote-cache-transfer"),
            "an exhausted bulk budget must be visible to the watchdog",
        );

        // Leave the global as we found it: it is process-wide.
        drop(_held);
        observe_transfer_slots(&cache);
    }

    #[test]
    fn key_mirrors_the_target_address() {
        assert_eq!(
            RemoteCacheSet::key(&mk_addr("some/pkg", "tgt", &[]), "h1", "out.tar"),
            "some/pkg/tgt/h1/out.tar"
        );
        assert_eq!(
            RemoteCacheSet::key(&mk_addr("", "root_tgt", &[]), "h1", "out.tar"),
            "root_tgt/h1/out.tar",
            "root package contributes no segments"
        );
        assert_eq!(
            RemoteCacheSet::key(
                &mk_addr("some/pkg", "tgt", &[("v", "linux"), ("vp", "arm64")]),
                "h1",
                "out.tar"
            ),
            "some/pkg/tgt@v=linux,vp=arm64/h1/out.tar",
            "args stay readable on the name segment"
        );
    }

    #[test]
    fn key_distinguishes_addrs_that_would_alias_after_sanitizing() {
        // `:` and ` ` are both rewritten to `_`, so the readable part collides —
        // the appended hash is what keeps the two keys apart.
        let a = RemoteCacheSet::key(&mk_addr("p", "a:b", &[]), "h", "o");
        let b = RemoteCacheSet::key(&mk_addr("p", "a b", &[]), "h", "o");
        assert_ne!(a, b);
        assert!(a.starts_with("p/a_b--"), "unexpected key {a}");

        // A package boundary shift must not alias with a deeper package.
        assert_ne!(
            RemoteCacheSet::key(&mk_addr("a", "b", &[]), "h", "o"),
            RemoteCacheSet::key(&mk_addr("a/b", "h", &[]), "o", "o"),
        );
    }

    #[test]
    fn key_segment_never_confuses_a_plain_name_with_a_rewritten_one() {
        // A raw segment that already looks like `<text>--<hash>` must not be kept
        // verbatim, or it could collide with the rewrite of some other segment.
        let forged = format!(
            "a_b{KEY_HASH_MARKER}{:016x}",
            xxhash_rust::xxh3::xxh3_64(b"a b")
        );
        assert_ne!(key_segment(&forged), key_segment("a b"));
    }

    #[test]
    fn key_segment_truncates_and_hashes_long_segments() {
        let long = "x".repeat(KEY_SEGMENT_MAX + 50);
        let seg = key_segment(&long);
        assert!(seg.len() < long.len(), "long segment must shrink");
        assert!(seg.starts_with(&"x".repeat(KEY_SEGMENT_MAX)));
        assert_ne!(seg, key_segment(&"x".repeat(KEY_SEGMENT_MAX + 51)));
    }

    #[test]
    fn config_hash_is_order_independent_and_change_sensitive() {
        let a = vec![
            def("x", "memory:///x", true, true),
            def("y", "memory:///y", true, false),
        ];
        let b = vec![
            def("y", "memory:///y", true, false),
            def("x", "memory:///x", true, true),
        ];
        assert_eq!(config_hash(&a), config_hash(&b), "order must not matter");

        let c = vec![
            def("x", "memory:///x", true, true),
            def("y", "memory:///CHANGED", true, false),
        ];
        assert_ne!(config_hash(&a), config_hash(&c), "uri change must matter");
    }

    /// Endpoint and region decide which host a cache actually talks to, so a
    /// change to either has to invalidate the persisted latency order the same
    /// way a uri change does — otherwise a cache re-pointed at a different
    /// service keeps the read position it earned against the old one.
    #[test]
    fn config_hash_covers_endpoint_and_region() {
        let base = vec![def("x", "objstore://bucket/p", true, true)];

        let mut with_endpoint = base.clone();
        with_endpoint[0].endpoint = Some("https://accountid.store.example".to_string());
        assert_ne!(
            config_hash(&base),
            config_hash(&with_endpoint),
            "endpoint change must matter"
        );

        let mut other_endpoint = with_endpoint.clone();
        other_endpoint[0].endpoint = Some("http://localhost:9000".to_string());
        assert_ne!(
            config_hash(&with_endpoint),
            config_hash(&other_endpoint),
            "a different endpoint must matter"
        );

        let mut with_region = base.clone();
        with_region[0].region = Some("auto".to_string());
        assert_ne!(
            config_hash(&base),
            config_hash(&with_region),
            "region change must matter"
        );
    }

    /// The persisted order holds only uncredentialed caches: a cache that
    /// gains or loses a credential, or moves to another one, re-measures
    /// rather than being appended unmeasured to an order that predates it.
    #[test]
    fn config_hash_covers_credential() {
        let base = vec![def("x", "objstore://bucket/p", true, true)];
        let unchanged = config_hash(&base);

        let mut with_cred = base.clone();
        with_cred[0].credential = Some(hmodel::htaddr::parse_addr("//auth:cache").expect("addr"));
        assert_ne!(
            unchanged,
            config_hash(&with_cred),
            "gaining or losing a credential must matter"
        );

        let mut other_cred = base.clone();
        other_cred[0].credential = Some(hmodel::htaddr::parse_addr("//auth:other").expect("addr"));
        assert_ne!(
            config_hash(&with_cred),
            config_hash(&other_cred),
            "a different credential must matter"
        );
    }

    #[test]
    fn backend_kind_maps_scheme() {
        let k = |uri: &str| def("c", uri, true, true).backend_kind();
        // A plugin's scheme is not core's: its label is the declaration's.
        assert_eq!(k("objstore://bucket/p"), "other");
        assert_eq!(k("blob://bucket/p"), "other");
        assert_eq!(k("https://example.com/cache"), "http");
        assert_eq!(k("HTTP://example.com/cache"), "http");
        assert_eq!(k("file:///tmp/c"), "file");
        assert_eq!(k("memory:///x"), "memory");
        assert_eq!(k("weird:///x"), "other");
    }

    /// Backend whose every operation fails — stands in for an auth/credential
    /// failure or an unreachable endpoint.
    struct FailBackend;

    #[async_trait]
    impl stub::StreamStub for FailBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            anyhow::bail!("auth failed")
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("auth failed")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            anyhow::bail!("auth failed")
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("auth failed")
        }
    }

    /// Backend whose listings fail, counting how many it was asked for.
    #[derive(Default)]
    struct CountingFailBackend {
        lists: AtomicUsize,
    }

    #[async_trait]
    impl stub::StreamStub for CountingFailBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            anyhow::bail!("unreachable")
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("unreachable")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            anyhow::bail!("unreachable")
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("unreachable")
        }
    }

    /// Scratch reads share the cache's breaker in both directions: their
    /// failures count towards pausing it, and a paused cache is not handed to
    /// the scratch lineage at all — not even by a source taken out before the
    /// breaker opened.
    ///
    /// Without both halves a dead cache costs every scratch prepare its full
    /// timeout, under the slot lock, after the artifact path has already given
    /// up on it.
    #[tokio::test]
    async fn scratch_reads_share_the_breaker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = Arc::new(CountingFailBackend::default());
        let set = RemoteCacheSet::with_backend(backend.clone(), dir.path().to_path_buf());

        let early = set.scratch_sources().await;
        assert_eq!(early.len(), 1, "a healthy cache is a scratch source");
        for _ in 0..FAILURE_THRESHOLD {
            early[0]
                .list_names("scratch/v1/")
                .await
                .expect_err("the backend fails every listing");
        }

        assert!(
            set.scratch_sources().await.is_empty(),
            "scratch failures must pause the cache for scratch reads",
        );
        let late = early[0]
            .list_names("scratch/v1/")
            .await
            .expect_err("a paused cache must refuse without asking the backend");
        assert!(
            format!("{late:#}").contains("paused"),
            "the refusal names the pause: {late:#}",
        );
        assert_eq!(
            backend.lists.load(Ordering::SeqCst),
            FAILURE_THRESHOLD,
            "no request reaches a paused cache",
        );
    }

    /// Backend serving one healthy object for every key.
    struct OneBodyBackend(Vec<u8>);

    #[async_trait]
    impl stub::StreamStub for OneBodyBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(Some(Box::pin(std::io::Cursor::new(self.0.clone()))))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// A snapshot pull whose local side cannot take the file names the local
    /// create, and is not held against the cache: the remote was never asked,
    /// so the breaker must not count it.
    ///
    /// Counted, `FAILURE_THRESHOLD` broken temp dirs in a row would pause a
    /// healthy cache for every artifact and scratch read in the run. (A local
    /// write failure *during* the transfer happens inside the backend, which
    /// the host cannot tell from a remote one: that is a miss, counted.)
    #[tokio::test]
    async fn a_local_write_failure_on_a_snapshot_pull_spares_the_breaker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let body = vec![7u8; 3 * SNAPSHOT_STREAM_BUF];
        let set =
            RemoteCacheSet::with_backend(Arc::new(OneBodyBackend(body)), dir.path().to_path_buf());
        let sources = set.scratch_sources().await;
        assert_eq!(sources.len(), 1);

        let dest = dir.path().join("missing").join("k.tar.gz");
        for _ in 0..FAILURE_THRESHOLD {
            let err = sources[0]
                .read_snapshot_into("k.tar.gz", &dest)
                .await
                .expect_err("the local dir is missing");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("create") && msg.contains("remote scratch snapshot k.tar.gz"),
                "the error names the local create: {msg}",
            );
        }

        let cache = set.caches.first().expect("one cache");
        assert_eq!(
            cache.health.consecutive_failures.load(Ordering::Relaxed),
            0,
            "a local write failure is not a remote failure",
        );
        assert!(!cache.broken(), "the breaker stays closed");
        assert_eq!(
            set.scratch_sources().await.len(),
            1,
            "the cache is still handed to the scratch lineage",
        );
    }

    fn failing_set(home: PathBuf) -> Arc<RemoteCacheSet> {
        Arc::new(RemoteCacheSet {
            caches: vec![ConfiguredCache::new(
                def("broken", "memory:///broken", true, true),
                Arc::new(FailBackend),
            )],
            home,
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        })
    }

    /// A failing remote is best-effort: reads return a miss (never a hard error
    /// that would fail the build), and after repeated failures the cache trips
    /// its breaker and is skipped.
    #[tokio::test]
    async fn failing_backend_is_best_effort_and_trips_breaker() {
        let dir = tempfile::tempdir().expect("tempdir");
        let set = failing_set(dir.path().to_path_buf());
        let addr = addr();

        for _ in 0..FAILURE_THRESHOLD {
            assert!(
                !set.caches.first().expect("cache").broken(),
                "should not break before the threshold"
            );
            let res = set
                .fetch_manifest(&never(), &addr, "h")
                .await
                .expect("fetch must be best-effort (Ok), never a hard error");
            assert!(res.is_none(), "a failing remote read is a miss");
        }
        assert!(
            set.caches.first().expect("cache").broken(),
            "cache must be circuit-broken after {FAILURE_THRESHOLD} consecutive failures"
        );
    }

    /// A bulk open that fails is routed by its caller: a blob fetch notes it on
    /// the cache and degrades to "cannot serve" (`Ok(None)`), while a scratch
    /// snapshot read returns the error.
    #[tokio::test]
    async fn a_failed_bulk_open_is_a_blob_miss_and_a_snapshot_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Not an auth failure, which would disable the cache at once.
        let set = RemoteCacheSet::with_backend(
            Arc::new(CountingFailBackend::default()),
            dir.path().to_path_buf(),
        );
        let addr = addr();
        let rev = RemoteRevision {
            cache_idx: 0,
            manifest: RemoteManifest {
                version: REMOTE_MANIFEST_VERSION.to_string(),
                target: addr.format(),
                hashin: "h".to_string(),
                artifacts: vec![probe_artifact(0)],
            },
        };

        let sources = set.scratch_sources().await;
        let err = sources[0]
            .read_snapshot_into("scratch/v1/snap", &dir.path().join("snap"))
            .await
            .expect_err("a failed snapshot open is an error");
        assert!(format!("{err:#}").contains("unreachable"), "{err:#}");

        for _ in 1..FAILURE_THRESHOLD {
            assert!(!set.caches[0].broken(), "broken before the threshold");
            let temp = set
                .fetch_blob(&never(), &rev, &addr, "h", "blob-0", dir.path())
                .await
                .expect("a failed blob open is not a hard error");
            assert!(temp.is_none(), "a failed blob open cannot serve the blob");
        }
        assert!(
            set.caches[0].broken(),
            "both reads count towards the cache's breaker"
        );
    }

    /// D33: more skips of every reason than the breaker's threshold, through
    /// each wrapper a client puts around them, leave the cache up, unwarned
    /// and with no failure counted.
    #[test]
    fn a_skip_never_trips_the_breaker() {
        use crate::engine::cache_credential::{CacheCredentialCell, CacheSkipReason};
        let credential = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = CacheCredentialCell::enabled_for_tests("x", &credential);
        let cache = ConfiguredCache::with_credential(
            RemoteCacheDef {
                credential: Some(credential),
                ..def("x", "memory:///x", true, true)
            },
            stub::IntoBackend::into_backend(Arc::new(FailBackend)),
            Arc::default(),
            Some(Arc::clone(&cell)),
            None,
        );
        for reason in CacheSkipReason::ALL {
            for _ in 0..FAILURE_THRESHOLD * 2 {
                let skip = cell.skip_for_tests(reason);
                cache.note_err(
                    "manifest read",
                    &anyhow::Error::new(skip).context("read remote manifest"),
                );
                let wrapped = std::io::Error::other(cell.skip_for_tests(reason));
                cache.note_err(
                    "blob upload",
                    &anyhow::Error::new(wrapped).context("upload blob"),
                );
            }
            assert_eq!(
                cell.skip_count(reason),
                u64::try_from(FAILURE_THRESHOLD * 4).expect("small"),
                "{reason:?} skips are counted on the cell"
            );
        }
        assert!(!cache.broken(), "the cache stays up");
        assert_eq!(cache.health.consecutive_failures.load(Ordering::Relaxed), 0);
        assert!(
            !cache.health.warned.load(Ordering::Relaxed),
            "no warning names a skip as an outage"
        );
    }

    /// A plugin backend that signs with the context's material and fails as
    /// a seam-crossed failure does: the kind and the text, never the type.
    struct SignsWithContext(Arc<dyn hplugin::cache_backend::BackendContext>);

    impl SignsWithContext {
        async fn sign(&self) -> anyhow::Result<()> {
            self.0.material().await.map(drop).map_err(|e| {
                let kind = BackendFailure::kind_of(&e);
                BackendFailure::new(kind, anyhow::anyhow!("{e:#}")).into()
            })
        }
    }

    #[async_trait]
    impl CacheBackend for SignsWithContext {
        async fn get_to_file(&self, _: &str, _: &Path) -> anyhow::Result<Option<u64>> {
            self.sign().await.map(|()| None)
        }
        async fn put_from_file(&self, _: &str, _: &Path) -> anyhow::Result<()> {
            self.sign().await
        }
        async fn read_small(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.sign().await.map(|()| None)
        }
        async fn write_small(&self, _: &str, _: &[u8]) -> anyhow::Result<()> {
            self.sign().await
        }
        async fn exists(&self, _: &str) -> anyhow::Result<bool> {
            self.sign().await.map(|()| false)
        }
        async fn list_names(&self, _: &str) -> anyhow::Result<Vec<String>> {
            self.sign().await.map(|()| Vec::new())
        }
    }

    struct SignsWithContextFactory;

    #[async_trait]
    impl hplugin::cache_backend::CacheBackendFactory for SignsWithContextFactory {
        fn name(&self) -> &str {
            "signs"
        }
        fn declaration(&self) -> hplugin::cache_backend::BackendDecl {
            hplugin::cache_backend::BackendDecl::default()
        }
        async fn open(
            &self,
            ctx: Arc<dyn hplugin::cache_backend::BackendContext>,
            _: hplugin::cache_backend::OpenRequest,
        ) -> anyhow::Result<hplugin::cache_backend::Opened> {
            Ok(hplugin::cache_backend::Opened {
                backend: Arc::new(SignsWithContext(ctx)),
                remedy: None,
            })
        }
    }

    /// D33 through a plugin backend: a lapsed credential's skips reach the
    /// backend through its context and come back on its ops' failures as
    /// their kind alone, as across the seam. More of them than the breaker's
    /// threshold leave the cache unbroken, unwarned, and counted on the cell.
    #[tokio::test]
    async fn a_skip_through_a_plugin_backend_never_trips_the_breaker() {
        use crate::engine::cache_backend_registry::RegisteredBackend;
        use crate::engine::cache_credential::{CacheCredentialCell, CacheSkipReason};
        use crate::engine::remote_cache_plugin::PluginCacheBackend;
        let home = tempfile::tempdir().expect("home");
        let credential = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = CacheCredentialCell::lapsed_for_tests("x", &credential);
        let registered = Arc::new(RegisteredBackend {
            plugin: "signs".into(),
            origin: crate::engine::plugin_claims::Origin::Loaded,
            component: "signs".into(),
            factory: Arc::new(SignsWithContextFactory),
            decl: hplugin::cache_backend::BackendDecl::default(),
        });
        let remedy: Arc<std::sync::OnceLock<String>> = Arc::default();
        let backend = PluginCacheBackend::new(
            registered,
            hplugin::cache_backend::OpenRequest::default(),
            Some(Arc::clone(&cell)),
            Arc::clone(&remedy),
        );
        let cache = ConfiguredCache::with_credential(
            RemoteCacheDef {
                credential: Some(credential),
                ..def("x", "signs://bucket/x", true, true)
            },
            Arc::new(backend),
            remedy,
            Some(Arc::clone(&cell)),
            None,
        );
        // Each op straight at the backend: past the first skip the cell is
        // not enabled, and the cache's own entry points would skip it
        // before the backend is asked.
        let ops = FAILURE_THRESHOLD * 3;
        for _ in 0..ops {
            let e = cache.backend.read_small("k").await.expect_err("skipped");
            cache.note_err("manifest read", &e);
            let e = cache.backend.put_from_file("k", home.path()).await;
            cache.note_err("blob upload", &e.expect_err("skipped"));
        }
        assert!(!cache.health.auth_failed.load(Ordering::Relaxed));
        assert_eq!(cache.health.disabled_until_ms.load(Ordering::Relaxed), 0);
        assert_eq!(cache.health.consecutive_failures.load(Ordering::Relaxed), 0);
        assert!(
            !cache.health.warned.load(Ordering::Relaxed),
            "no warning names a skip as an outage"
        );
        assert_eq!(
            cell.skip_count(CacheSkipReason::LapsedUnderLock),
            u64::try_from(ops * 2).expect("small"),
            "every op skipped on the cell"
        );
    }

    /// A rejected credential cannot heal within a run, so the first one
    /// disables the cache for good: no threshold, no cooldown to wait out, and
    /// a straggling in-flight success does not re-arm it.
    #[tokio::test(start_paused = true)]
    async fn auth_failure_disables_the_cache_for_the_run() {
        let cache =
            ConfiguredCache::new(def("x", "memory:///x", true, true), Arc::new(FailBackend));
        let e = BackendFailure::auth(anyhow::anyhow!("invalid_grant")).context("manifest read");
        assert!(is_auth_failure(&e));
        cache.note_err("op", &e);
        assert!(cache.broken(), "one auth failure must disable the cache");
        tokio::time::advance(BREAKER_COOLDOWN_MAX * 2).await;
        assert!(cache.broken(), "an auth failure has no cooldown");
        cache.note_ok();
        assert!(cache.broken(), "a later success must not re-arm the cache");
    }

    /// The server's reason, read from each response shape the stores refuse
    /// with, and the inputs that must fall back to the cause chain instead.
    #[test]
    fn refusal_reason_reads_each_stores_response() {
        let reason = |innermost: &str| {
            refusal_reason(&anyhow::anyhow!(innermost.to_owned()).context("open remote object k"))
        };
        let ok = |innermost: &str, want: &str| {
            assert_eq!(reason(innermost).as_deref(), Some(want), "{innermost:?}");
        };
        // OAuth 2.0 token endpoints. Pretty-printed bodies
        // collapse to one line.
        ok(
            "400 Bad Request: {\n  \"error\": \"invalid_grant\",\n  \
             \"error_description\": \"reauth related error (invalid_rapt)\"\n}",
            "invalid_grant: reauth related error (invalid_rapt)",
        );
        ok("401: {\"error\": \"invalid_client\"}", "invalid_client");
        ok(
            "401: {\"error\": \"invalid_client\", \"error_description\": \"  \"}",
            "invalid_client",
        );
        ok(
            "400: {\"error\":\"invalid_client\",\"error_description\":\"AADSTS7000215: \
             Invalid client secret.\\r\\nTrace ID: 1\"}",
            "invalid_client: AADSTS7000215: Invalid client secret. Trace ID: 1",
        );
        // A JSON API error envelope (a cloud store's own 401/403).
        ok(
            "403 Forbidden: {\"error\": {\"code\": 403, \"message\": \"a@b.c does not have \
             storage.objects.get access\", \"errors\": []}}",
            "a@b.c does not have storage.objects.get access",
        );
        // XML error documents (object stores).
        ok(
            "400: <?xml version=\"1.0\"?><Error><Code>ExpiredToken</Code>\
             <Message>The provided token has expired.</Message></Error>",
            "ExpiredToken: The provided token has expired.",
        );
        ok(
            "403: <Error><Code>AccessDenied</Code></Error>",
            "AccessDenied",
        );
        ok(
            "403: <Error><Code>AuthenticationFailed</Code><Message>Server failed\n\
             to authenticate the request.\nRequestId:é1</Message></Error>",
            "AuthenticationFailed: Server failed to authenticate the request. RequestId:é1",
        );

        // Not a response the stores send: the caller writes the chain instead.
        for innermost in [
            "",
            "401 Unauthorized",
            "{}",
            "{\"error\": 3}",
            "{\"message\": \"no error field\"}",
            "{\"error\": \"x\"} trailing",
            "{not json",
            "<Code></Code>",
            "<Code>unterminated",
            "<Message>only</Message>",
        ] {
            assert_eq!(reason(innermost), None, "{innermost:?}");
        }
    }

    /// A store or a backend quotes the credential it refused, in its error or in the body of its
    /// answer. The last one is where the text is cut, at 300 characters.
    #[test]
    fn no_warning_of_a_cache_quotes_its_secret() {
        const SECRET: &str = "refused-cache-secret";
        hplugin_runtime::logs::add_log_redaction("cache-warnings", [SECRET]);
        let auth = |text: String| {
            let e = BackendFailure::auth(anyhow::Error::msg(text));
            auth_warning("main", &e, None, &Unsigned::No)
        };
        let cut = format!("{} {SECRET}", "x".repeat(285));
        for warning in [
            auth(format!("no access with {SECRET}")),
            auth(format!(r#"{{"error":"no access with {SECRET}"}}"#)),
            auth(format!("<Code>no access with {SECRET}</Code>")),
            auth(cut.clone()),
            unavailable_warning("read", &anyhow::Error::msg(format!("bad {SECRET}"))),
            unavailable_warning("read", &anyhow::Error::msg(cut)),
        ] {
            assert!(!warning.contains("refused-cache"), "{warning}");
            assert!(warning.contains("[redacted]"), "{warning}");
        }
    }

    /// The command to sign in again is a backend's own words, said when the cache was opened. heph
    /// may have learned the secret in it since.
    #[test]
    fn the_command_to_sign_in_again_quotes_no_secret() {
        const SECRET: &str = "secret/of/a/remedy";
        let refused = BackendFailure::auth(anyhow::anyhow!("no access"));
        let remedy =
            format!("login --token {SECRET} --url https://host/?t=secret%2Fof%2Fa%2Fremedy");
        let warning = || auth_warning("main", &refused, Some(&remedy), &Unsigned::No);
        assert!(warning().contains(SECRET), "heph does not know it");
        hplugin_runtime::logs::add_log_redaction("cache-remedy", [SECRET]);
        let warning = warning();
        let blanked = "run `login --token [redacted] --url https://host/?t=[redacted]`";
        assert!(warning.ends_with(blanked), "{warning}");
    }

    /// The lines themselves, as the log has them: at debug too, which `HEPH_LOG` shows to a person.
    #[tokio::test]
    async fn no_log_line_of_a_cache_quotes_its_secret() {
        const SECRET: &str = "logged-cache-secret";
        struct QuotingBackend;
        #[async_trait]
        impl stub::StreamStub for QuotingBackend {
            async fn open_read(
                &self,
                _key: &str,
            ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
                anyhow::bail!("no read with {SECRET}")
            }
            async fn open_write(
                &self,
                _key: &str,
            ) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
                anyhow::bail!("no write with {SECRET}")
            }
            async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
                anyhow::bail!("no look with {SECRET}")
            }
            async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
                anyhow::bail!("no list with {SECRET}")
            }
        }

        hplugin_runtime::logs::add_log_redaction("cache-log-lines", [SECRET]);
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        // The upload fails before it has a cache, and says the path that it could not make.
        let home = dir.path().join(SECRET);
        let engine = engine_with_set(&home, set_with(Arc::new(QuotingBackend), home.clone()));
        engine
            .cache_locally(&never(), &addr(), "h", Vec::new(), false)
            .await
            .expect("cache_locally");
        let cache = engine.home.join("cache");
        std::fs::create_dir_all(&cache).expect("a directory");
        std::fs::write(cache.join("remote-tmp"), "a file").expect("block the temps");

        let debug = tracing_subscriber::filter::LevelFilter::DEBUG;
        let lines = async {
            let caches = &engine.remote_caches;
            caches.measure_latency().await;
            engine.upload_to_remote(&addr(), "h").await;
            let cache = caches.caches.first().expect("one cache");
            let refused = || anyhow::anyhow!("no access with {SECRET}");
            cache.note_err("read", &refused());
            cache.note_err("read", &BackendFailure::auth(refused()));
        };
        let ((), log) = crate::engine::result::tests::capture_logs(debug, lines).await;

        let leaks: Vec<_> = log.lines().filter(|l| l.contains(SECRET)).collect();
        assert!(leaks.is_empty(), "{leaks:#?}");
        for (level, said) in [
            ("WARN", "remote cache latency probe failed"),
            ("DEBUG", "remote cache latency probe failed"),
            ("WARN", "remote cache upload failed"),
            ("DEBUG", "remote cache upload failed"),
            ("WARN", "remote cache unavailable"),
            ("DEBUG", "remote cache unavailable"),
            ("WARN", "authentication failed"),
            ("DEBUG", "remote cache authentication failure"),
        ] {
            let line = log
                .lines()
                .find(|l| l.contains(level) && l.contains(said))
                .unwrap_or_else(|| panic!("no {level} line says {said:?}: {log}"));
            assert!(line.contains("[redacted]"), "{line}");
        }
    }

    /// The warning without a reason in the body: the cause chain, once, and the
    /// backend's remedy when it has one.
    #[test]
    fn auth_warning_falls_back_to_the_chain() {
        // As a backend reports it: its own words, then the typed marker,
        // which the warning leaves out.
        let e = BackendFailure::auth(
            anyhow::anyhow!("token file unreadable").context("authentication failed"),
        )
        .context("open remote object k");
        assert_eq!(
            auth_warning("main", &e, None, &Unsigned::No),
            "remote cache \"main\": authentication failed (open remote object k: \
             authentication failed: token file unreadable); builds continue without it \
             for the rest of this run.",
        );
        assert_eq!(
            auth_warning("main", &e, Some("cloud login"), &Unsigned::No),
            "remote cache \"main\": authentication failed (open remote object k: \
             authentication failed: token file unreadable); builds continue without it \
             for the rest of this run. To sign in again, run `cloud login`",
        );

        // A body nothing recognizes (a proxy's HTML page) is one line, capped,
        // and says where the rest is.
        let page = format!("<html>\n<body>{}</body>\n</html>", "denied ".repeat(100));
        let e = BackendFailure::auth(anyhow::anyhow!(page).context("authentication failed"))
            .context("open remote object k");
        let msg = auth_warning("main", &e, None, &Unsigned::No);
        assert!(!msg.contains('\n'), "{msg}");
        assert!(msg.contains("…); builds continue"), "{msg}");
        assert!(
            msg.contains("(HEPH_LOG=debug shows the full error)"),
            "{msg}"
        );
    }

    /// A 401/403 on an `https://` cache sent unsigned may be a cloud store's
    /// own host with its plugin not configured (nothing refused it at
    /// startup): the warning says so, naming no store.
    #[test]
    fn an_unsigned_https_refusal_hints_at_a_plugin_scheme() {
        let e =
            BackendFailure::auth(anyhow::anyhow!("403 Forbidden")).context("open remote object k");
        let msg = auth_warning("main", &e, None, &Unsigned::Https);
        assert!(
            msg.starts_with("remote cache \"main\": authentication failed ("),
            "{msg}"
        );
        assert!(
            msg.ends_with(
                "for the rest of this run. The cache has no `credential:`, so its requests \
                 are unsigned: if its host is a cloud object store, write the URI on the \
                 scheme the store's plugin serves and add that plugin to `plugins:` (`heph \
                 tool plugin list` lists the schemes each configured plugin serves)"
            ),
            "{msg}"
        );
        assert!(!auth_warning("main", &e, None, &Unsigned::No).contains("credential:"));
    }

    /// Which caches go out unsigned, and the hint each one's warning ends
    /// with: core's HTTP backend only over `https://`, a plugin's backend
    /// whenever the cache names no credential and the backend takes one.
    #[test]
    fn unsigned_is_worked_out_from_the_credential_and_the_backend() {
        let cache = |uri: &str, credential: bool| RemoteCacheDef {
            credential: credential.then(|| hmodel::htaddr::parse_addr("//auth:c").expect("addr")),
            ..def("main", uri, true, false)
        };
        let bearer = ["bearer".to_owned()];
        let plugin = Unsigned::Plugin {
            accepts: bearer.to_vec(),
        };
        for (def, accepts, want) in [
            (
                cache("https://store.example/c", false),
                None,
                Unsigned::Https,
            ),
            (
                cache("HTTPS://store.example/c", false),
                None,
                Unsigned::Https,
            ),
            (cache("https://store.example/c", true), None, Unsigned::No),
            (cache("http://store.example/c", false), None, Unsigned::No),
            (cache("memory:///c", false), None, Unsigned::No),
            (
                cache("blob://c/p", false),
                Some(&bearer[..]),
                plugin.clone(),
            ),
            (cache("blob://c/p", true), Some(&bearer[..]), Unsigned::No),
            // A backend that takes no credential: nothing to suggest.
            (cache("blob://c/p", false), Some(&[][..]), Unsigned::No),
        ] {
            assert_eq!(Unsigned::of(&def, accepts), want, "{}", def.uri);
        }
    }

    /// A plugin cache sent unsigned and refused: the warning ends by naming
    /// `credential:` and the material kinds its backend takes, after the
    /// error text and whatever its cut left of it.
    #[test]
    fn an_unsigned_plugin_refusal_names_credential_and_the_kinds() {
        let e = BackendFailure::auth(anyhow::anyhow!("403 Forbidden")).context("get k");
        let one = Unsigned::Plugin {
            accepts: vec!["bearer".to_owned()],
        };
        assert_eq!(
            auth_warning("master", &e, None, &one),
            "remote cache \"master\": authentication failed (get k: 403 Forbidden); builds \
             continue without it for the rest of this run. The cache has no `credential:`, \
             so its requests are unsigned: to sign them, name an `auth.credential` target \
             with `bearer` material as `credential:` under the cache in .hephconfig",
        );
        let two = Unsigned::Plugin {
            accepts: vec!["kv".to_owned(), "bearer".to_owned()],
        };
        assert!(auth_warning("master", &e, None, &two).ends_with(
            "with `kv` or `bearer` material as `credential:` under the cache in .hephconfig"
        ),);

        // A signing setting refused at open, as the kit types it: the
        // variable, then the same hint.
        let refused = BackendFailure::auth(anyhow::Error::new(cache_objstore::SigningSetting {
            variable: "HEPH_OBJSTORE_KEY_FILE".to_owned(),
        }))
        .context("open the cache backend `objstore` of plugin \"fixture\"");
        let msg = auth_warning("master", &refused, None, &one);
        assert!(
            msg.contains("`HEPH_OBJSTORE_KEY_FILE` would choose who signs"),
            "{msg}"
        );
        assert!(!msg.contains('…'), "{msg}");
        assert!(
            msg.ends_with("with `bearer` material as `credential:` under the cache in .hephconfig"),
            "{msg}"
        );

        // An error long enough to be cut keeps the hint whole.
        let long = BackendFailure::auth(anyhow::anyhow!("x ".repeat(1000))).context("get k");
        let msg = auth_warning("master", &long, None, &one);
        assert!(msg.contains("…); builds continue"), "{msg}");
        assert!(
            msg.ends_with("as `credential:` under the cache in .hephconfig"),
            "{msg}"
        );
    }

    #[test]
    fn one_line_collapses_and_caps_on_a_char_boundary() {
        assert_eq!(one_line("a\n  b\tc "), ("a b c".to_owned(), false));
        assert_eq!(one_line(""), (String::new(), false));
        let at_cap = "é".repeat(WARNING_DETAIL_MAX_CHARS);
        assert_eq!(one_line(&at_cap), (at_cap.clone(), false));
        let (cut, was_cut) = one_line(&format!("{at_cap}é"));
        assert!(was_cut);
        assert_eq!(cut, format!("{at_cap}…"));
        // The cap reached exactly at a word's end still cuts what follows.
        assert_eq!(
            one_line(&format!("{at_cap} x")),
            (format!("{at_cap}…"), true)
        );
    }

    /// The breaker reads the backend's typed kind, under any wrapping, and
    /// nothing else: an error that merely reads like a refusal is not one.
    #[test]
    fn auth_failure_is_the_backends_typed_kind() {
        let typed = BackendFailure::auth(anyhow::anyhow!("401")).context("open remote object");
        assert!(is_auth_failure(&typed));
        assert!(is_auth_failure(&typed.context("manifest read")));
        assert!(!is_auth_failure(&anyhow::anyhow!("authentication failed")));
        assert!(!is_auth_failure(&anyhow::Error::new(
            object_store::Error::Unauthenticated {
                path: "p".into(),
                source: "401".into(),
            }
        )));
    }

    #[test]
    fn note_ok_resets_consecutive_failures() {
        let cache =
            ConfiguredCache::new(def("x", "memory:///x", true, true), Arc::new(FailBackend));
        let e = anyhow::anyhow!("boom");
        // One short of the threshold, then a success → the run resets.
        for _ in 0..FAILURE_THRESHOLD - 1 {
            cache.note_err("op", &e);
        }
        assert!(!cache.broken());
        cache.note_ok();
        // The counter restarts, so it takes a full threshold run again to trip.
        for _ in 0..FAILURE_THRESHOLD - 1 {
            cache.note_err("op", &e);
        }
        assert!(
            !cache.broken(),
            "note_ok must reset the consecutive-failure run"
        );
        cache.note_err("op", &e);
        assert!(cache.broken());
    }

    /// The budget split always leaves both classes at least one slot and never
    /// oversubscribes the cache's request ceiling — oversubscribing would push
    /// the contention back down into the store's own request cap, which is
    /// exactly the pool the split exists to keep metadata out of.
    #[test]
    fn request_budget_split_reserves_metadata_without_oversubscribing() {
        for concurrency in [0, 1, 2, 3, 4, 8, 64, DEFAULT_CACHE_CONCURRENCY, 4096] {
            let (meta, blob) = split_request_budget(concurrency);
            assert!(meta >= 1 && blob >= 1, "concurrency {concurrency} starved");
            assert!(
                meta + blob <= concurrency.max(2),
                "concurrency {concurrency} oversubscribed: {meta} + {blob}"
            );
            assert!(
                meta <= META_SLOT_RESERVE,
                "concurrency {concurrency} over-reserved metadata: {meta}"
            );
        }
        // A large budget gives metadata its full reserve and bulk the rest.
        assert_eq!(
            split_request_budget(DEFAULT_CACHE_CONCURRENCY),
            (
                META_SLOT_RESERVE,
                DEFAULT_CACHE_CONCURRENCY - META_SLOT_RESERVE
            ),
        );
    }

    /// The breaker is a pause, not a death sentence: after its cooldown the cache
    /// is retried, and a consecutive trip backs off further.
    ///
    /// Tripping permanently is what turned three transient errors into a whole
    /// run without a remote cache — every later target rebuilding and re-pushing,
    /// which costs far more than a retry.
    #[tokio::test(start_paused = true)]
    async fn breaker_reopens_after_a_cooldown_and_backs_off() {
        let cache =
            ConfiguredCache::new(def("x", "memory:///x", true, true), Arc::new(FailBackend));
        let e = anyhow::anyhow!("boom");

        for _ in 0..FAILURE_THRESHOLD {
            cache.note_err("op", &e);
        }
        assert!(cache.broken(), "threshold failures must trip the breaker");

        tokio::time::sleep(BREAKER_COOLDOWN + Duration::from_secs(1)).await;
        assert!(
            !cache.broken(),
            "the breaker must reopen so a recovered cache rejoins the run"
        );

        // Still failing → trips again, this time for twice as long.
        for _ in 0..FAILURE_THRESHOLD {
            cache.note_err("op", &e);
        }
        assert!(cache.broken());
        tokio::time::sleep(BREAKER_COOLDOWN + Duration::from_secs(1)).await;
        assert!(
            cache.broken(),
            "a consecutive trip must back off beyond the first cooldown"
        );

        // A success re-arms it completely: the next outage starts from the base
        // cooldown rather than inheriting the accumulated backoff.
        cache.note_ok();
        assert!(!cache.broken());
        for _ in 0..FAILURE_THRESHOLD {
            cache.note_err("op", &e);
        }
        tokio::time::sleep(BREAKER_COOLDOWN + Duration::from_secs(1)).await;
        assert!(
            !cache.broken(),
            "note_ok must reset the backoff, not just the failure run"
        );
    }

    /// Backend that counts requests per operation, so a test can assert how many
    /// round trips a presence check costs.
    #[derive(Default)]
    struct CountingListBackend {
        present: std::collections::HashSet<String>,
        lists: AtomicUsize,
        heads: AtomicUsize,
    }

    #[async_trait]
    impl stub::StreamStub for CountingListBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(None)
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            self.heads.fetch_add(1, Ordering::SeqCst);
            Ok(self.present.contains(key))
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            self.lists.fetch_add(1, Ordering::SeqCst);
            Ok(self
                .present
                .iter()
                .filter_map(|k| k.strip_prefix(prefix)?.strip_prefix('/'))
                .map(str::to_string)
                .collect())
        }
    }

    /// A revision's presence costs **one** request regardless of how many
    /// artifacts it has.
    ///
    /// One `HEAD` per artifact makes the fail-soft check cost `outputs × targets`
    /// metadata round trips. Across thousands of targets that is tens of thousands
    /// of requests, all on the critical path under per-addr locks — enough on its
    /// own to make a healthy cache unusable. The check must scale with revisions,
    /// not with artifacts.
    #[tokio::test]
    async fn revision_presence_costs_one_request_per_revision() {
        let addr = addr();
        let names: Vec<String> = (0..64).map(|i| format!("out-{i}.tar")).collect();
        let prefix = RemoteCacheSet::revision_prefix(&addr, "h");

        let backend = Arc::new(CountingListBackend {
            present: names
                .iter()
                .map(|n| RemoteCacheSet::key(&addr, "h", n))
                .collect(),
            ..Default::default()
        });
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::with_backend(backend.clone(), dir.path().to_path_buf());
        let rev = RemoteRevision {
            cache_idx: 0,
            manifest: RemoteManifest {
                version: REMOTE_MANIFEST_VERSION.to_string(),
                target: addr.format(),
                hashin: "h".to_string(),
                artifacts: names
                    .iter()
                    .map(String::as_str)
                    .chain(["absent.tar"])
                    .map(|name| remote_artifact(name, 1, ManifestArtifactEncoding::None))
                    .collect(),
            },
        };
        let blobs = all_blobs(&rev);
        let (_absent, present) = blobs.split_last().expect("blobs");

        assert!(
            set.blobs_exist(&never(), &rev, &addr, "h", present).await,
            "every listed blob is present"
        );
        assert_eq!(
            backend.lists.load(Ordering::SeqCst),
            1,
            "presence must cost one listing for the whole revision"
        );
        assert_eq!(
            backend.heads.load(Ordering::SeqCst),
            0,
            "presence must not fall back to a request per artifact"
        );
        assert!(
            prefix.starts_with("p/t/"),
            "revision prefix should mirror the addr, got {prefix}"
        );

        // A revision missing even one blob is not servable.
        assert!(!set.blobs_exist(&never(), &rev, &addr, "h", &blobs).await);
    }

    /// `AsyncRead` that holds a request permit for its whole lifetime — how
    /// `object_store`'s `LimitStore` accounts a GET, where the permit rides the
    /// response stream.
    struct HeldReader<R> {
        inner: R,
        _permit: tokio::sync::OwnedSemaphorePermit,
    }

    impl<R: AsyncRead + Unpin> AsyncRead for HeldReader<R> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }

    /// A stream that never delivers a byte and never ends — a blob transfer in
    /// progress, occupying its request slot.
    struct NeverReader;

    impl AsyncRead for NeverReader {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Pending
        }
    }

    /// Backend with one shared request budget for every operation, where a blob
    /// GET holds its permit for the whole stream — a faithful stand-in for
    /// `LimitStore`. This is the shape that let a build starve itself: with a
    /// single pool, in-flight blob streams take every slot and a manifest read
    /// waits out its timeout without ever reaching the network.
    struct SharedBudgetBackend {
        budget: Arc<Semaphore>,
        manifest: Vec<u8>,
    }

    #[async_trait]
    impl stub::StreamStub for SharedBudgetBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            let permit = Arc::clone(&self.budget)
                .acquire_owned()
                .await
                .context("budget closed")?;
            if key.ends_with(REMOTE_MANIFEST) {
                return Ok(Some(Box::pin(HeldReader {
                    inner: std::io::Cursor::new(self.manifest.clone()),
                    _permit: permit,
                })));
            }
            Ok(Some(Box::pin(HeldReader {
                inner: NeverReader,
                _permit: permit,
            })))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("unused")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            let _permit = self.budget.acquire().await.context("budget closed")?;
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            let _permit = self.budget.acquire().await.context("budget closed")?;
            Ok(Vec::new())
        }
    }

    /// In-flight blob transfers must never consume the slots a manifest read
    /// needs.
    ///
    /// The regression: one pooled request budget per cache, with a blob GET
    /// holding its slot for the entire transfer. A wide build resolves thousands
    /// of targets at once, every slot fills with blob streams, and each queued
    /// manifest read — a few hundred bytes, on the critical path under the addr's
    /// write lock — burns its whole [`METADATA_TIMEOUT`] in the queue. Three
    /// of those trip the breaker and a healthy, fast cache drops out of the run.
    ///
    /// Paused time auto-advances only when every task is idle, so a manifest read
    /// stuck behind the blob streams resolves as a timeout here rather than
    /// hanging the test.
    #[tokio::test(start_paused = true)]
    async fn saturated_blob_transfers_do_not_starve_a_manifest_read() {
        const CONCURRENCY: usize = 8;
        let (meta_reserve, shared_slots) = split_request_budget(CONCURRENCY);

        let addr = addr();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: vec![RemoteManifestArtifact {
                hashout: "ho".to_string(),
                group: "out".to_string(),
                name: "out".to_string(),
                size: 1,
                r#type: ManifestArtifactType::Output,
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::None,
            }],
        };
        let budget = Arc::new(Semaphore::new(CONCURRENCY));
        let backend = Arc::new(SharedBudgetBackend {
            budget: Arc::clone(&budget),
            manifest: borsh::to_vec(&manifest).expect("serialize"),
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let mut cache_def = def("slow", "memory:///slow", true, true);
        cache_def.concurrency = CONCURRENCY;
        let set = Arc::new(RemoteCacheSet {
            caches: vec![ConfiguredCache::new(cache_def, backend)],
            home: dir.path().to_path_buf(),
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        });

        // More blob pulls than there are bulk slots, so the bulk half is
        // saturated *and* has a queue behind it.
        let rev = Arc::new(RemoteRevision {
            cache_idx: 0,
            manifest,
        });
        let tmp = tempfile::tempdir().expect("tempdir");
        for i in 0..shared_slots + 4 {
            let (set, rev, addr, tmp) = (
                Arc::clone(&set),
                Arc::clone(&rev),
                addr.clone(),
                tmp.path().to_path_buf(),
            );
            tokio::spawn(async move {
                drop(
                    set.fetch_blob(&never(), &rev, &addr, "h", &format!("blob{i}"), &tmp)
                        .await,
                );
            });
        }

        // Wait for the bulk half to actually fill before reading the manifest —
        // otherwise the test could pass without ever reproducing contention.
        for _ in 0..10_000 {
            if budget.available_permits() <= meta_reserve {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(
            budget.available_permits() <= meta_reserve,
            "blob transfers never saturated their half of the budget"
        );

        let found = set
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("a manifest read must not be starved by in-flight blob transfers")
            .is_some();
        assert!(found, "manifest read must resolve to a hit");
    }

    /// Backend that parks every read on `gate` and records how many were in
    /// flight at once, so a test can observe the real metadata concurrency
    /// rather than infer it from timing.
    struct ConcurrencyProbeBackend {
        gate: Arc<Semaphore>,
        in_flight: Arc<std::sync::atomic::AtomicUsize>,
        peak: Arc<std::sync::atomic::AtomicUsize>,
        manifest: Vec<u8>,
    }

    #[async_trait]
    impl stub::StreamStub for ConcurrencyProbeBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak.fetch_max(now, Ordering::SeqCst);
            let _open = self.gate.acquire().await.context("gate closed")?;
            self.in_flight.fetch_sub(1, Ordering::SeqCst);
            Ok(Some(Box::pin(std::io::Cursor::new(self.manifest.clone()))))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("unused")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Metadata must be able to use idle bulk capacity, not just its reserve.
    ///
    /// The regression this guards: the reserve was implemented as a partition, so
    /// metadata could never exceed [`META_SLOT_RESERVE`] slots even with every
    /// bulk slot idle. Resolving a fully-cached graph is almost entirely metadata
    /// — a target whose manifest is local but whose blobs are not still has to ask
    /// the remote — so a wide build serialized thousands of targets through 32
    /// slots while the other 224 went unused, and the run looked hung.
    ///
    /// With no blob transfer in flight, `CONCURRENCY` concurrent manifest reads
    /// must all be in flight together. Under the old split the peak would pin to
    /// the reserve.
    #[tokio::test]
    async fn metadata_uses_idle_bulk_capacity() {
        const CONCURRENCY: usize = 8;
        let (meta_reserve, _shared) = split_request_budget(CONCURRENCY);

        let addr = addr();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: Vec::new(),
        };

        // No permits: every read parks inside the backend until released, so all
        // of them pile up and the peak is observable.
        let gate = Arc::new(Semaphore::new(0));
        let peak = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = Arc::new(ConcurrencyProbeBackend {
            gate: Arc::clone(&gate),
            in_flight: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            peak: Arc::clone(&peak),
            manifest: borsh::to_vec(&manifest).expect("serialize"),
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let mut cache_def = def("probe", "memory:///probe", true, true);
        cache_def.concurrency = CONCURRENCY;
        let set = Arc::new(RemoteCacheSet {
            caches: vec![ConfiguredCache::new(cache_def, backend)],
            home: dir.path().to_path_buf(),
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        });

        let reads: Vec<_> = (0..CONCURRENCY)
            .map(|i| {
                let (set, addr) = (Arc::clone(&set), addr.clone());
                tokio::spawn(async move {
                    drop(set.fetch_manifest(&never(), &addr, &format!("h{i}")).await);
                })
            })
            .collect();

        for _ in 0..10_000 {
            if peak.load(Ordering::SeqCst) >= CONCURRENCY {
                break;
            }
            tokio::task::yield_now().await;
        }
        let observed = peak.load(Ordering::SeqCst);

        // Release before asserting so a failure doesn't leave the reads parked.
        gate.add_permits(CONCURRENCY);
        for r in reads {
            drop(r.await);
        }

        assert!(
            observed > meta_reserve,
            "metadata peaked at {observed} concurrent reads, capped by the {meta_reserve}-slot \
             reserve — idle bulk capacity is not being borrowed"
        );
        assert_eq!(
            observed, CONCURRENCY,
            "metadata should reach the cache's full request budget when no blob transfer is \
             holding slots"
        );
    }

    /// Backend that records how many times `exists` was called and sleeps a
    /// scripted duration per call, so a latency probe is deterministic.
    struct ScriptedBackend {
        calls: AtomicUsize,
        /// Sleep applied to call N (clamped to the last entry once exhausted).
        delays: Vec<Duration>,
    }

    #[async_trait]
    impl stub::StreamStub for ScriptedBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            anyhow::bail!("unused")
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("unused")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            let d = self.delays.get(n).or_else(|| self.delays.last()).copied();
            if let Some(d) = d {
                tokio::time::sleep(d).await;
            }
            Ok(false)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// A latency probe discards one warmup call, then times exactly
    /// [`LATENCY_SAMPLES`] calls and reports their median.
    #[tokio::test]
    async fn probe_latency_warms_up_then_medians() {
        // Warmup is slowest so it would dominate a naive single-shot probe; the
        // three measured samples are 30/10/20ms → median 20ms.
        let backend = Arc::new(ScriptedBackend {
            calls: AtomicUsize::new(0),
            delays: vec![
                Duration::from_millis(80),
                Duration::from_millis(30),
                Duration::from_millis(10),
                Duration::from_millis(20),
            ],
        });
        let cache = ConfiguredCache::new(def("x", "memory:///x", true, true), backend.clone());

        let lat = cache.probe_latency().await.expect("probe");

        assert_eq!(
            backend.calls.load(Ordering::Relaxed),
            LATENCY_SAMPLES + 1,
            "one warmup call plus {LATENCY_SAMPLES} measured calls"
        );
        // Median is the 20ms sample — well clear of both the 10ms floor and the
        // 80ms warmup, with slack for scheduler jitter.
        assert!(
            lat >= Duration::from_millis(15) && lat < Duration::from_millis(60),
            "median sample expected ~20ms, got {lat:?}"
        );
    }

    /// A probe whose warmup fails surfaces the error rather than reporting a
    /// bogus latency.
    #[tokio::test]
    async fn probe_latency_propagates_failure() {
        let cache = ConfiguredCache::new(
            def("broken", "memory:///broken", true, true),
            Arc::new(FailBackend),
        );
        assert!(cache.probe_latency().await.is_err());
    }

    /// A probe against a cache that accepts the connection and then never
    /// answers must not hang. `read_order` is a one-shot init every target's
    /// first remote read waits on — each already holding its per-addr write lock
    /// — so an unbounded probe stalls the whole build.
    #[tokio::test(start_paused = true)]
    async fn probe_latency_times_out_on_a_hung_cache() {
        struct HungBackend;

        #[async_trait]
        impl stub::StreamStub for HungBackend {
            async fn open_read(
                &self,
                _key: &str,
            ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
                anyhow::bail!("unused")
            }
            async fn open_write(
                &self,
                _key: &str,
            ) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
                anyhow::bail!("unused")
            }
            async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
                std::future::pending().await
            }
            async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
                std::future::pending().await
            }
        }

        let cache = ConfiguredCache::new(
            def("hung", "memory:///hung", true, true),
            Arc::new(HungBackend),
        );

        // Paused time auto-advances only when every task is idle, so this
        // resolves as soon as the timeout is the sole pending thing — it cannot
        // pass by simply waiting the probe out.
        let err = cache
            .probe_latency()
            .await
            .expect_err("a hung probe must time out, not hang");
        assert!(
            format!("{err:#}").contains("timed out"),
            "error should name the timeout, got: {err:#}"
        );
    }

    /// Backend serving a fixed key→bytes map that records the peak number of
    /// simultaneously-open reads. Each `open_read` holds its slot across a sleep
    /// so overlapping calls are observable.
    struct ReadProbeBackend {
        objects: std::collections::HashMap<String, Vec<u8>>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    /// Backend that accepts (and discards) every write, recording the peak number
    /// of simultaneously-open writes.
    struct WriteProbeBackend {
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    /// Bump `in_flight`, record it against `peak`, sleep so concurrent callers
    /// overlap, then release. Returns the peak-recording that `assert`s read.
    async fn hold_slot(in_flight: &AtomicUsize, peak: &AtomicUsize) {
        let now = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(20)).await;
        in_flight.fetch_sub(1, Ordering::SeqCst);
    }

    #[async_trait]
    impl stub::StreamStub for ReadProbeBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            hold_slot(&self.in_flight, &self.peak).await;
            Ok(self.objects.get(key).map(|b| {
                Box::pin(std::io::Cursor::new(b.clone())) as Pin<Box<dyn AsyncRead + Send>>
            }))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("read-only probe backend")
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            Ok(self.objects.contains_key(key))
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(self
                .objects
                .keys()
                .filter_map(|k| k.strip_prefix(prefix)?.strip_prefix('/'))
                .map(str::to_string)
                .collect())
        }
    }

    #[async_trait]
    impl stub::StreamStub for WriteProbeBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(None)
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            hold_slot(&self.in_flight, &self.peak).await;
            Ok(Box::pin(tokio::io::sink()))
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    fn set_with(backend: impl stub::IntoBackend, home: PathBuf) -> Arc<RemoteCacheSet> {
        Arc::new(RemoteCacheSet {
            caches: vec![ConfiguredCache::new(
                def("probe", "memory:///probe", true, true),
                backend,
            )],
            home,
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        })
    }

    /// Artifact count used by the fan-out tests — comfortably above the bound so
    /// an unbounded implementation would show it.
    const FANOUT_ARTIFACTS: usize = REVISION_BLOB_CONCURRENCY * 3;

    fn probe_artifact(i: usize) -> RemoteManifestArtifact {
        RemoteManifestArtifact {
            hashout: format!("ho-{i}"),
            group: "out".to_string(),
            name: format!("blob-{i}"),
            size: 4,
            r#type: ManifestArtifactType::Output,
            content_type: ManifestArtifactContentType::Tar,
            encoding: ManifestArtifactEncoding::None,
        }
    }

    /// Blobs download in parallel, but never more than
    /// [`REVISION_BLOB_CONCURRENCY`] at a time: sequential pulls made a wide
    /// fan-out crawl, while an unbounded one would hold an open temp file and a
    /// live response stream per artifact.
    #[tokio::test]
    async fn blob_pulls_fan_out_within_the_blob_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        let artifacts: Vec<RemoteManifestArtifact> =
            (0..FANOUT_ARTIFACTS).map(probe_artifact).collect();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: artifacts.clone(),
        };

        let mut objects = std::collections::HashMap::new();
        objects.insert(
            RemoteCacheSet::key(&addr, "h", REMOTE_MANIFEST),
            borsh::to_vec(&manifest).expect("serialize manifest"),
        );
        for a in &artifacts {
            objects.insert(RemoteCacheSet::key(&addr, "h", &a.name), b"data".to_vec());
        }

        let backend = Arc::new(ReadProbeBackend {
            objects,
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let set = set_with(backend.clone(), dir.path().to_path_buf());

        let rev = set
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("hit");
        // Collected eagerly — see the note in `put_revision`.
        let ctoken = never();
        let fetches: Vec<_> = artifacts
            .iter()
            .map(|a| set.fetch_blob(&ctoken, &rev, &addr, "h", &a.name, dir.path()))
            .collect();
        let temps: Vec<Option<TempBlob>> = stream::iter(fetches)
            .buffered(REVISION_BLOB_CONCURRENCY)
            .try_collect()
            .await
            .expect("fetch blobs");
        assert_eq!(
            temps.iter().filter(|t| t.is_some()).count(),
            FANOUT_ARTIFACTS,
            "every blob must be fetched"
        );

        // The manifest read is serial and precedes the blobs, so the peak is
        // attributable to the blob fan-out alone.
        let peak = backend.peak.load(Ordering::SeqCst);
        assert!(
            peak > 1,
            "blobs must download in parallel, saw peak concurrency {peak}"
        );
        assert!(
            peak <= REVISION_BLOB_CONCURRENCY,
            "blob fan-out must stay bounded, saw peak concurrency {peak}"
        );
    }

    /// The same bound applies on the push side, where each in-flight put also
    /// holds an `object_store` multipart buffer.
    #[tokio::test]
    async fn put_revision_fans_out_within_the_blob_bound() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();

        // One shared temp file is enough — the bound is on how many puts are open
        // at once, not on their contents.
        let blob_src = dir.path().join("src.blob");
        std::fs::write(&blob_src, b"data").expect("write blob");
        let blobs: Vec<(String, PathBuf)> = (0..FANOUT_ARTIFACTS)
            .map(|i| (format!("blob-{i}"), blob_src.clone()))
            .collect();

        let backend = Arc::new(WriteProbeBackend {
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let set = set_with(backend.clone(), dir.path().to_path_buf());

        set.put_revision(&addr, "h", b"manifest", &blobs).await;

        let peak = backend.peak.load(Ordering::SeqCst);
        assert!(
            peak > 1,
            "blobs must upload in parallel, saw peak concurrency {peak}"
        );
        assert!(
            peak <= REVISION_BLOB_CONCURRENCY,
            "blob fan-out must stay bounded, saw peak concurrency {peak}"
        );
    }

    /// Fails the first blob's write at once and holds every other blob's open
    /// forever, recording each key it is asked to open.
    #[derive(Default)]
    struct FirstBlobFailsBackend {
        opened: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait]
    impl stub::StreamStub for FirstBlobFailsBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(None)
        }
        async fn open_write(&self, key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            self.opened.lock().expect("opened").push(key.to_string());
            if key.ends_with("/blob-0") {
                anyhow::bail!("injected blob write failure");
            }
            std::future::pending().await
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// A failed blob ends the cache's push: the puts still in flight are
    /// dropped, no blob past the fan-out bound is started, and the manifest is
    /// never written. Driving every put to completion first would hang here,
    /// since the other blobs never finish.
    #[tokio::test]
    async fn a_failed_blob_stops_the_revision_upload() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        let blob_src = dir.path().join("src.blob");
        std::fs::write(&blob_src, b"data").expect("write blob");
        let blobs: Vec<(String, PathBuf)> = (0..FANOUT_ARTIFACTS)
            .map(|i| (format!("blob-{i}"), blob_src.clone()))
            .collect();
        let backend = Arc::new(FirstBlobFailsBackend::default());
        let set = set_with(backend.clone(), dir.path().to_path_buf());

        let stored = tokio::time::timeout(
            Duration::from_secs(30),
            set.put_revision(&addr, "h", b"manifest", &blobs),
        )
        .await
        .expect("a failed blob must end the upload, not wait for the others");
        assert!(!stored, "the cache has not got the revision");

        let opened = backend.opened.lock().expect("opened").clone();
        assert!(
            opened.len() <= REVISION_BLOB_CONCURRENCY,
            "no blob past the fan-out bound may start after a failure: {} opened",
            opened.len()
        );
        assert!(
            !opened.iter().any(|k| k.ends_with(REMOTE_MANIFEST)),
            "the manifest must not be written after a failed blob"
        );
    }

    /// The end of a push says whether it stored the revision: not when a cache
    /// refused a blob, nor when the build was stopped first. A revision that
    /// stays on this host, or is gone, is no failure.
    #[tokio::test]
    async fn the_end_of_an_upload_says_whether_it_stored_the_revision() {
        use crate::engine::driver::outputartifact;
        use crate::engine::event::{BuildEvent, BuildEventKind, STOPPED};

        #[derive(Default)]
        struct Ends(std::sync::Mutex<Vec<Option<String>>>);
        impl crate::engine::hook::Hook for Ends {
            fn name(&self) -> String {
                "ends".into()
            }
            fn on_event(&self, ev: &BuildEvent) {
                if let BuildEventKind::RemoteCacheWriteEnd { error, .. } = &ev.kind {
                    self.0.lock().expect("ends").push(error.clone());
                }
            }
            fn on_close(&self) {}
        }

        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Case {
            Taken,
            Refused,
            Stopped,
            /// By a cache that would refuse it, so only a skip has no error.
            HostPaths,
            /// The same, of a revision nothing stored.
            NoManifest,
        }
        let cases = [
            (Case::Taken, None),
            (Case::Refused, Some(NOT_STORED)),
            (Case::Stopped, Some(STOPPED)),
            (Case::HostPaths, None),
            (Case::NoManifest, None),
        ];
        for (case, want) in cases {
            let dir = tempfile::tempdir().expect("tempdir");
            let home = dir.path().join("remote");
            let set = if !matches!(case, Case::Taken | Case::Stopped) {
                set_with(Arc::new(RefusesWrites), home)
            } else {
                let backend = WriteProbeBackend {
                    in_flight: AtomicUsize::new(0),
                    peak: AtomicUsize::new(0),
                };
                set_with(Arc::new(backend), home)
            };
            let mut engine = engine_with_set(dir.path(), set);
            let ends = Arc::new(Ends::default());
            Arc::get_mut(&mut engine)
                .expect("engine must not be shared yet")
                .register_hook(Arc::clone(&ends) as Arc<dyn crate::engine::hook::Hook>)
                .expect("a hook");
            let output = outputartifact::OutputArtifact {
                group: "out".to_owned(),
                name: "a".to_owned(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                    data: b"a".to_vec(),
                    path: "a.txt".to_owned(),
                    x: false,
                }),
                hashout: "hashout-a".to_owned(),
            };
            let host_paths = match case {
                Case::HostPaths => {
                    vec![hplugin::driver::HostPath::new("/nix/store/x").expect("a host path")]
                }
                _ => Vec::new(),
            };
            if case != Case::NoManifest {
                engine
                    .cache_locally_with_host_paths(&addr(), "h", vec![output], &host_paths, false)
                    .await
                    .expect("cache locally");
            }
            let rs = engine.new_state();
            if case == Case::Stopped {
                rs.ctoken().cancel();
            }
            engine.spawn_remote_upload(&rs, addr(), "h".to_owned());
            let bg = rs.bg_pending();
            tokio::time::timeout(Duration::from_secs(30), async {
                while bg.load(Ordering::Acquire) > 0 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the push ends");
            assert_eq!(
                *ends.0.lock().expect("ends"),
                [want.map(str::to_owned)],
                "{case:?}"
            );
        }
    }

    /// Refuses every write.
    struct RefusesWrites;

    #[async_trait]
    impl stub::StreamStub for RefusesWrites {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(None)
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("injected write failure")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Serves a manifest and its blobs, but holds the first blob's open until
    /// every other blob has been opened.
    struct SlowHeadBackend {
        objects: std::collections::HashMap<String, Vec<u8>>,
        head: String,
        others_opened: tokio::sync::watch::Sender<usize>,
        others: usize,
    }

    #[async_trait]
    impl stub::StreamStub for SlowHeadBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            if key == self.head {
                let mut opened = self.others_opened.subscribe();
                opened
                    .wait_for(|n| *n >= self.others)
                    .await
                    .context("others_opened closed")?;
            } else if !key.ends_with(REMOTE_MANIFEST) {
                self.others_opened.send_modify(|n| *n += 1);
            }
            Ok(self.objects.get(key).map(|b| {
                Box::pin(std::io::Cursor::new(b.clone())) as Pin<Box<dyn AsyncRead + Send>>
            }))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("read-only backend")
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            Ok(self.objects.contains_key(key))
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// An engine over `dir` whose remote set is `remote`.
    fn engine_with_set(dir: &Path, remote: Arc<RemoteCacheSet>) -> Arc<crate::engine::Engine> {
        let mut engine = Arc::new(
            crate::engine::Engine::new(crate::engine::Config::for_tests(dir)).expect("engine"),
        );
        Arc::get_mut(&mut engine)
            .expect("engine must not be shared yet")
            .remote_caches = remote.into();
        engine
    }

    /// A pull of more blobs than the fan-out bound completes while its first
    /// blob is slow: the blobs behind it take the slots the others free. The
    /// first blob is released only once every other one has been opened, so
    /// an ordered fan-out, which starts nothing past the bound until the first
    /// blob is done, never gets there.
    #[tokio::test]
    async fn a_slow_first_blob_does_not_hold_the_pull_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        let count = REVISION_BLOB_CONCURRENCY + 1;
        let artifacts: Vec<RemoteManifestArtifact> = (0..count).map(probe_artifact).collect();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: artifacts.clone(),
        };
        let mut objects = std::collections::HashMap::new();
        objects.insert(
            RemoteCacheSet::key(&addr, "h", REMOTE_MANIFEST),
            borsh::to_vec(&manifest).expect("serialize manifest"),
        );
        for a in &artifacts {
            objects.insert(RemoteCacheSet::key(&addr, "h", &a.name), b"data".to_vec());
        }
        let backend = Arc::new(SlowHeadBackend {
            objects,
            head: RemoteCacheSet::key(&addr, "h", "blob-0"),
            others_opened: tokio::sync::watch::Sender::new(0),
            others: count - 1,
        });
        let engine = engine_with_set(dir.path(), set_with(backend, dir.path().to_path_buf()));

        let rev = engine
            .remote_caches
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("hit");
        let blobs = all_blobs(&rev);
        let served = tokio::time::timeout(
            Duration::from_secs(30),
            engine.pull_remote_blobs(&never(), &addr, "h", &rev, &blobs),
        )
        .await
        .expect("the pull must not wait on its first blob to start the rest")
        .expect("pull");
        assert!(served, "every blob must be served");
    }

    /// The remote manifest an upload writes lists the local manifest's
    /// artifacts in the local order, each with its local encoding — whatever
    /// order the blob copies finish in.
    #[tokio::test]
    async fn the_uploaded_manifest_mirrors_the_local_one() {
        use crate::engine::driver::outputartifact;

        let dir = tempfile::tempdir().expect("tempdir");
        let remote = RemoteCacheSet::new(
            &[def("m", "memory:///m", true, true)],
            dir.path().to_path_buf(),
        )
        .expect("remote set");
        let engine = engine_with_set(dir.path(), remote);
        let addr = addr();
        // Sizes far apart, so the copies need not finish in manifest order and
        // the large one is stored compressed while the small ones are not.
        let artifacts: Vec<outputartifact::OutputArtifact> = [
            ("big", vec![b'x'; 512 * 1024]),
            ("tiny", b"t".to_vec()),
            ("mid", vec![b'm'; 4096]),
        ]
        .into_iter()
        .map(|(name, data)| outputartifact::OutputArtifact {
            group: format!("g-{name}"),
            name: name.to_string(),
            r#type: outputartifact::Type::Output,
            content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                data,
                path: format!("{name}.txt"),
                x: false,
            }),
            hashout: format!("hashout-{name}"),
        })
        .collect();
        engine
            .cache_locally(&never(), &addr, "h", artifacts, false)
            .await
            .expect("cache_locally");
        engine.upload_to_remote(&addr, "h").await;

        let local = engine
            .read_manifest_blocking(&never(), &addr, "h")
            .await
            .expect("read local manifest")
            .expect("local manifest");
        let rev = engine
            .remote_caches
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("uploaded");
        let want = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: local.target.clone(),
            hashin: "h".to_string(),
            artifacts: local
                .artifacts
                .iter()
                .map(|a| RemoteManifestArtifact {
                    hashout: a.hashout.clone(),
                    group: a.group.clone(),
                    name: remote_entry_name(&a.name, &blake3::hash(&local_bytes(&engine, &a.name))),
                    size: a.size,
                    r#type: a.r#type.clone(),
                    content_type: a.content_type.clone(),
                    encoding: a.encoding.clone(),
                })
                .collect(),
        };
        assert_eq!(local.artifacts.len(), 3);
        assert_eq!(
            borsh::to_vec(&rev.manifest).expect("borsh"),
            borsh::to_vec(&want).expect("borsh"),
            "remote manifest {:?} != local {:?}",
            rev.manifest,
            local
        );
    }

    /// Serves a manifest, then never delivers a single blob byte.
    struct StalledBlobBackend {
        manifest_key: String,
        manifest: Vec<u8>,
    }

    impl StalledBlobBackend {
        /// A set whose one cache serves `addr`'s manifest and stalls on its blobs.
        fn set(addr: &Addr, home: PathBuf) -> Arc<RemoteCacheSet> {
            let manifest = RemoteManifest {
                version: REMOTE_MANIFEST_VERSION.to_string(),
                target: addr.format(),
                hashin: "h".to_string(),
                artifacts: vec![probe_artifact(0)],
            };
            set_with(
                Arc::new(Self {
                    manifest_key: RemoteCacheSet::key(addr, "h", REMOTE_MANIFEST),
                    manifest: borsh::to_vec(&manifest).expect("serialize manifest"),
                }),
                home,
            )
        }
    }

    #[async_trait]
    impl stub::StreamStub for StalledBlobBackend {
        async fn open_read(
            &self,
            key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            if key == self.manifest_key {
                return Ok(Some(Box::pin(std::io::Cursor::new(self.manifest.clone()))));
            }
            // A reader that is forever pending: the copy can only end via
            // cancellation.
            struct Never;
            impl AsyncRead for Never {
                fn poll_read(
                    self: Pin<&mut Self>,
                    _cx: &mut std::task::Context<'_>,
                    _buf: &mut tokio::io::ReadBuf<'_>,
                ) -> std::task::Poll<std::io::Result<()>> {
                    std::task::Poll::Pending
                }
            }
            Ok(Some(Box::pin(Never)))
        }
        async fn open_write(&self, _key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            anyhow::bail!("read-only")
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(false)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Temp blobs currently sitting in `dir`.
    fn temp_blobs(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("read temp dir")
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == TEMP_BLOB_EXT))
            .collect()
    }

    /// A pull in progress must abort when the run is cancelled. The blob copy is
    /// exactly where a wedged connection parks, and it happens under the
    /// target's per-addr write lock — so an uninterruptible copy means Ctrl-C
    /// leaves the build hanging on the very transfer the user gave up on.
    #[tokio::test]
    async fn blob_fetch_aborts_on_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        let set = StalledBlobBackend::set(&addr, dir.path().to_path_buf());

        let ctoken = never();
        let rev = set
            .fetch_manifest(&ctoken, &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("hit");
        let fetch = set.fetch_blob(&ctoken, &rev, &addr, "h", "blob-0", dir.path());
        // Cancel once the copy is underway; without the wiring this never
        // resolves and the test times out.
        let cancel = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            ctoken.cancel();
        };
        let (res, ()) = tokio::join!(fetch, cancel);

        assert!(
            res.expect("cancellation is a miss, not a hard error")
                .is_none(),
            "a cancelled pull must report a miss"
        );
        // The abandoned temp must not be left behind.
        let leftovers = temp_blobs(dir.path());
        assert!(
            leftovers.is_empty(),
            "cancelling must not leak partial temp files, found {leftovers:?}"
        );
    }

    /// Cancellation is only one of the ways a pull ends early — the plainer one
    /// is the future simply being dropped at its `await`, which is what happens
    /// to every other blob in a `buffered` fan-out the moment one sibling fails.
    /// No code runs on that path, so only `TempBlob`'s drop can reclaim the
    /// partial file.
    #[tokio::test]
    async fn a_dropped_blob_fetch_reclaims_its_partial_temp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        let set = StalledBlobBackend::set(&addr, dir.path().to_path_buf());

        let ctoken = never();
        let rev = set
            .fetch_manifest(&ctoken, &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("hit");
        // `Box::pin`, not `tokio::pin!`: the latter shadows the future with a
        // `Pin<&mut _>`, so `drop`ping that name is a no-op and the future — and
        // its guard — would outlive the assertion below.
        let mut fetch = Box::pin(set.fetch_blob(&ctoken, &rev, &addr, "h", "blob-0", dir.path()));

        // Poll it far enough to have created the temp and parked on the copy.
        // The budget is generous rather than tight: this is waiting on a
        // `tokio::fs::File::create` to land, and on a loaded 2-core runner a
        // one-second deadline is a coin flip, not a signal.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while temp_blobs(dir.path()).is_empty() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the fetch never created its temp file",
            );
            tokio::select! {
                _ = &mut fetch => panic!("a stalled backend must never complete the copy"),
                () = tokio::time::sleep(Duration::from_millis(5)) => {}
            }
        }
        assert_eq!(
            temp_blobs(dir.path()).len(),
            1,
            "the fetch should have exactly one temp file open"
        );

        drop(fetch);

        let leftovers = temp_blobs(dir.path());
        assert!(
            leftovers.is_empty(),
            "dropping a pull mid-copy must not leak its temp, found {leftovers:?}"
        );
    }

    /// The sharp edge of the blocking pool: a `run_codec` closure runs to
    /// completion whether or not anyone still wants the answer, so an abandoned
    /// copy finishes writing a *complete* temp file after its future is gone.
    /// Nothing async is left to clean that up — the guard has to travel with the
    /// value, so that dropping the unwanted answer is what unlinks the file.
    // Multi-thread: the handshake with the closure is a blocking `recv`, so the
    // runtime needs a worker other than the one parked on it to drive the task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_encode_reclaims_its_finished_temp() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tmp_dir = dir.path().to_path_buf();
        let (created_tx, created_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();

        let encode = tokio::spawn(async move {
            run_codec("test encode", move || {
                let temp = TempBlob::new(&tmp_dir);
                std::fs::write(temp.path(), b"encoded").expect("write temp");
                created_tx.send(()).expect("signal created");
                // Hold the closure open past the point the caller gives up.
                release_rx.recv().expect("await release");
                // The other half of the contract: a job still holding its guard
                // keeps its file. This is what `pull_remote_blob`'s decode reads
                // — a guard the *caller* held would have unlinked it by now.
                assert_eq!(
                    std::fs::read(temp.path()).expect("temp must outlive the caller"),
                    b"encoded",
                );
                Ok(temp)
            })
            .await
        });

        created_rx.recv().expect("encode should start");
        assert_eq!(
            temp_blobs(dir.path()).len(),
            1,
            "the encode should have written its temp"
        );

        // The caller gives up while the blocking closure is still running.
        encode.abort();
        drop(encode.await);
        release_tx.send(()).expect("release the encode");

        // The closure now finishes and hands back a `TempBlob` nobody wants; it
        // is dropped on the blocking thread, which is where the unlink happens.
        for _ in 0..200 {
            if temp_blobs(dir.path()).is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!(
            "an abandoned encode leaked its temp: {:?}",
            temp_blobs(dir.path())
        );
    }

    /// A run killed outright (SIGKILL, panic-abort) never gets to drop anything,
    /// so the sweep is the only thing that reclaims what it left. It is age-gated
    /// because the directory is shared with any concurrent heph process, whose
    /// live temps must survive untouched — for a pull, one vanishing mid-transfer
    /// is fatal, not a miss.
    #[test]
    fn the_sweep_reclaims_only_provably_abandoned_temps() {
        let dir = tempfile::tempdir().expect("tempdir");

        let plant = |name: &str, age: Option<Duration>| {
            let path = dir.path().join(name);
            let f = std::fs::File::create(&path).expect("create planted file");
            if let Some(age) = age {
                let when = std::time::SystemTime::now() - age;
                f.set_times(std::fs::FileTimes::new().set_modified(when))
                    .expect("backdate planted file");
            }
            path
        };

        let stale = plant("stale.blob", Some(TEMP_SWEEP_AGE + Duration::from_secs(60)));
        // Well past any transfer's own bound, but still inside the sweep window —
        // it could belong to a suspended peer, so the margin says keep it.
        let borderline = plant("borderline.blob", Some(TEMP_SWEEP_AGE / 2));
        let fresh = plant("fresh.blob", None);
        let foreign = plant("notours.txt", Some(TEMP_SWEEP_AGE * 10));
        // Clock skew the other way. `duration_since` fails rather than going
        // negative, and that has to read as "keep" — a refactor to
        // `elapsed().unwrap_or(MAX)` would silently invert it into "delete
        // everything".
        let future = {
            let path = dir.path().join("future.blob");
            let f = std::fs::File::create(&path).expect("create planted file");
            let when = std::time::SystemTime::now() + Duration::from_secs(60 * 60);
            f.set_times(std::fs::FileTimes::new().set_modified(when))
                .expect("post-date planted file");
            path
        };

        sweep_abandoned_temps(dir.path());

        assert!(!stale.exists(), "an abandoned temp must be reclaimed");
        assert!(
            future.exists(),
            "an mtime in the future is not evidence of abandonment"
        );
        assert!(
            borderline.exists(),
            "a temp that could still belong to a live transfer must be left alone"
        );
        assert!(fresh.exists(), "a live temp must be left alone");
        assert!(
            foreign.exists(),
            "the sweep must only touch files it could have written"
        );
    }

    /// The codec step must not run on a runtime worker. On a single-worker
    /// runtime an inline (or `block_in_place`-free) implementation would freeze
    /// every other task for the whole compress/decompress; `run_codec` hands it
    /// to the blocking pool, so unrelated tasks keep being polled.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn run_codec_does_not_block_the_runtime() {
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticker = tokio::spawn(enclose::enclose!((ticks) async move {
            loop {
                ticks.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }));

        let before = ticks.load(Ordering::SeqCst);
        run_codec("test", || {
            std::thread::sleep(Duration::from_millis(200));
            Ok(())
        })
        .await
        .expect("codec");
        let after = ticks.load(Ordering::SeqCst);

        ticker.abort();
        assert!(
            after > before,
            "the runtime must keep polling other tasks while the codec runs \
             (ticks {before} -> {after})"
        );
    }

    #[tokio::test]
    async fn empty_set_is_noop() {
        let set = RemoteCacheSet::empty();
        assert!(set.is_empty());
        assert!(
            set.fetch_manifest(&never(), &addr(), "h")
                .await
                .expect("fetch")
                .is_none()
        );
    }

    fn remote_artifact(
        name: &str,
        size: u64,
        encoding: ManifestArtifactEncoding,
    ) -> RemoteManifestArtifact {
        RemoteManifestArtifact {
            hashout: format!("ho-{name}"),
            group: "out".to_string(),
            name: name.to_string(),
            size,
            r#type: ManifestArtifactType::Output,
            content_type: ManifestArtifactContentType::Tar,
            encoding,
        }
    }

    /// Round-trip a revision through two memory caches: the manifest is found
    /// under `manifest-v2.borsh` with each artifact's encoding intact, and every
    /// blob streams back byte-identical — the remote neither encodes nor decodes.
    #[tokio::test]
    async fn put_then_fetch_revision_roundtrips() {
        let defs = vec![
            def("a", "memory:///a", true, true),
            def("b", "memory:///b", true, true),
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::new(&defs, dir.path().to_path_buf()).expect("set");
        let addr = addr();

        // One zstd blob as the local cache stores it, one stored verbatim.
        let zst = zstd::encode_all(&vec![b'x'; 5000][..], 1).expect("zstd");
        let zst_tmp = dir.path().join("zst.blob");
        std::fs::write(&zst_tmp, &zst).expect("write");
        let plain = b"tiny".to_vec();
        let plain_tmp = dir.path().join("plain.blob");
        std::fs::write(&plain_tmp, &plain).expect("write");

        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h1".to_string(),
            artifacts: vec![
                remote_artifact("out_z.tar.zst", 5000, ManifestArtifactEncoding::Zstd),
                remote_artifact("out_p.tar", 4, ManifestArtifactEncoding::None),
            ],
        };
        let manifest_bytes = borsh::to_vec(&manifest).expect("borsh");
        set.put_revision(
            &addr,
            "h1",
            &manifest_bytes,
            &[
                ("out_z.tar.zst".to_string(), zst_tmp),
                ("out_p.tar".to_string(), plain_tmp),
            ],
        )
        .await;

        let fetch_dir = dir.path().join("fetched");
        std::fs::create_dir_all(&fetch_dir).expect("mkdir");
        let rev = set
            .fetch_manifest(&never(), &addr, "h1")
            .await
            .expect("fetch")
            .expect("present");
        let encodings: Vec<_> = rev
            .manifest
            .artifacts
            .iter()
            .map(|a| a.encoding.clone())
            .collect();
        assert_eq!(
            encodings,
            [
                ManifestArtifactEncoding::Zstd,
                ManifestArtifactEncoding::None
            ]
        );

        for (name, want) in [("out_z.tar.zst", &zst), ("out_p.tar", &plain)] {
            let temp = set
                .fetch_blob(&never(), &rev, &addr, "h1", name, &fetch_dir)
                .await
                .expect("fetch blob")
                .expect("blob present");
            assert_eq!(&std::fs::read(temp.path()).expect("read"), want, "{name}");
        }
    }

    /// A blob larger than the temp file's write buffer, whose size is not a
    /// multiple of it, lands whole: the buffered tail is flushed before the
    /// temp is handed back.
    #[tokio::test]
    async fn a_blob_larger_than_the_write_buffer_lands_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        // Several MiB: the objstore backend's write buffer is one.
        let len = 3 * (1 << 20) + 12_345;
        let blob: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: vec![remote_artifact(
                "big.tar",
                len as u64,
                ManifestArtifactEncoding::None,
            )],
        };
        let mut objects = std::collections::HashMap::new();
        objects.insert(
            RemoteCacheSet::key(&addr, "h", REMOTE_MANIFEST),
            borsh::to_vec(&manifest).expect("serialize manifest"),
        );
        objects.insert(RemoteCacheSet::key(&addr, "h", "big.tar"), blob.clone());
        let backend = Arc::new(ReadProbeBackend {
            objects,
            in_flight: AtomicUsize::new(0),
            peak: AtomicUsize::new(0),
        });
        let set = set_with(backend, dir.path().to_path_buf());

        let rev = set
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("hit");
        let temp = set
            .fetch_blob(&never(), &rev, &addr, "h", "big.tar", dir.path())
            .await
            .expect("fetch blob")
            .expect("blob present");
        let got = std::fs::read(temp.path()).expect("read temp");
        assert_eq!(got.len(), len, "every byte, the buffered tail included");
        assert!(got == blob, "blob bytes must round-trip unchanged");
    }

    /// A v2 manifest naming a gzip blob is a miss: downloads store bytes
    /// verbatim, and the local cache cannot read gzip.
    #[tokio::test]
    async fn a_gzip_blob_in_a_v2_manifest_is_a_miss() {
        let defs = vec![def("a", "memory:///a", true, true)];
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::new(&defs, dir.path().to_path_buf()).expect("set");
        let addr = addr();
        let blob = dir.path().join("b");
        std::fs::write(&blob, b"x").expect("write");
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h1".to_string(),
            artifacts: vec![remote_artifact(
                "out.tar",
                1,
                ManifestArtifactEncoding::Gzip,
            )],
        };
        set.put_revision(
            &addr,
            "h1",
            &borsh::to_vec(&manifest).expect("borsh"),
            &[("out.tar".to_string(), blob)],
        )
        .await;
        assert!(
            set.fetch_manifest(&never(), &addr, "h1")
                .await
                .expect("fetch")
                .is_none()
        );
    }

    /// An entry an older heph wrote (`manifest-v1.borsh`, gzip blobs) is not
    /// read: that heph never reads v2 either, so the two never exchange bytes
    /// the other cannot decode.
    #[tokio::test]
    async fn a_v1_remote_entry_is_not_read() {
        let defs = vec![def("a", "memory:///a", true, true)];
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::new(&defs, dir.path().to_path_buf()).expect("set");
        let addr = addr();
        let manifest = RemoteManifest {
            version: "1.0.0".to_string(),
            target: addr.format(),
            hashin: "h1".to_string(),
            artifacts: vec![],
        };
        let cache = &set.caches[0];
        cache
            .backend
            .write_small(
                &RemoteCacheSet::key(&addr, "h1", "manifest-v1.borsh"),
                &borsh::to_vec(&manifest).expect("borsh"),
            )
            .await
            .expect("write v1 manifest");
        assert!(
            set.fetch_manifest(&never(), &addr, "h1")
                .await
                .expect("fetch")
                .is_none()
        );
    }

    /// Backend whose blob writes block on a shared barrier, so the upload only
    /// completes if every blob across every cache is in flight at the same time.
    struct BarrierBackend {
        barrier: Arc<tokio::sync::Barrier>,
    }

    #[async_trait]
    impl stub::StreamStub for BarrierBackend {
        async fn open_read(
            &self,
            _key: &str,
        ) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
            Ok(None)
        }
        async fn open_write(&self, key: &str) -> anyhow::Result<Pin<Box<dyn AsyncWrite + Send>>> {
            // Manifests are written after their cache's blobs, so they must not
            // join the blob rendezvous — only blob writes do.
            if !key.ends_with(REMOTE_MANIFEST) {
                self.barrier.wait().await;
            }
            Ok(Box::pin(tokio::io::sink()))
        }
        async fn exists(&self, _key: &str) -> anyhow::Result<bool> {
            Ok(true)
        }
        async fn list_names(&self, _prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(Vec::new())
        }
    }

    /// Proves every artifact is uploaded to every cache in parallel: the barrier
    /// only releases when all `caches × blobs` blob writes are concurrently in
    /// flight. Any serialization (blobs within a cache, or caches between each
    /// other) would leave fewer than that at the barrier, so it never releases
    /// and the bounded wait fails the test.
    #[tokio::test]
    async fn uploads_every_blob_to_every_cache_in_parallel() {
        const CACHES: usize = 3;
        const BLOBS: usize = 4;

        let dir = tempfile::tempdir().expect("tempdir");
        let barrier = Arc::new(tokio::sync::Barrier::new(CACHES * BLOBS));
        let caches = (0..CACHES)
            .map(|i| {
                ConfiguredCache::new(
                    def(&format!("c{i}"), &format!("memory:///c{i}"), true, true),
                    Arc::new(BarrierBackend {
                        barrier: barrier.clone(),
                    }),
                )
            })
            .collect();
        let set = RemoteCacheSet {
            caches,
            home: dir.path().to_path_buf(),
            config_hash: String::new(),
            read_order: OnceCell::new(),
            uploads_off: OnceLock::new(),
        };

        let blobs: Vec<(String, PathBuf)> = (0..BLOBS)
            .map(|i| {
                let path = dir.path().join(format!("b{i}.gz"));
                std::fs::write(&path, b"x").expect("write");
                (format!("o{i}.tar"), path)
            })
            .collect();

        tokio::time::timeout(
            Duration::from_secs(5),
            set.put_revision(&addr(), "h1", b"m", &blobs),
        )
        .await
        .expect("all blob uploads across all caches must be in flight together");
    }

    #[tokio::test]
    async fn read_only_cache_is_not_written() {
        let defs = vec![def("ro", "memory:///ro", true, false)];
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::new(&defs, dir.path().to_path_buf()).expect("set");
        let addr = addr();

        let blob_tmp = dir.path().join("b.gz");
        std::fs::write(&blob_tmp, b"x").expect("write");
        set.put_revision(&addr, "h1", b"m", &[("o.tar".to_string(), blob_tmp)])
            .await;
        assert!(
            set.fetch_manifest(&never(), &addr, "h1")
                .await
                .expect("fetch")
                .is_none()
        );
    }

    // ---- D31: what the host checks of a backend at the seam ----

    /// A backend over a map, path-based, its `get_to_file` scriptable: it can
    /// report more bytes than it wrote, or fail once it has written the body.
    #[derive(Default)]
    struct MapBackend {
        objects: std::sync::Mutex<std::collections::HashMap<String, Vec<u8>>>,
        report_extra: u64,
        fail_after_body: bool,
        gets: AtomicUsize,
    }

    impl MapBackend {
        fn with(objects: impl IntoIterator<Item = (String, Vec<u8>)>) -> Self {
            Self {
                objects: std::sync::Mutex::new(objects.into_iter().collect()),
                ..Self::default()
            }
        }
        fn get(&self, key: &str) -> Option<Vec<u8>> {
            self.objects.lock().expect("lock").get(key).cloned()
        }
    }

    #[async_trait]
    impl CacheBackend for MapBackend {
        async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
            self.gets.fetch_add(1, Ordering::SeqCst);
            let Some(body) = self.get(key) else {
                return Ok(None);
            };
            std::fs::write(dest, &body).context("write dest")?;
            if self.fail_after_body {
                anyhow::bail!("connection reset after the body");
            }
            Ok(Some(body.len() as u64 + self.report_extra))
        }
        async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
            let body = std::fs::read(src).context("read src")?;
            self.objects
                .lock()
                .expect("lock")
                .insert(key.to_owned(), body);
            Ok(())
        }
        async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.get(key))
        }
        async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
            self.objects
                .lock()
                .expect("lock")
                .insert(key.to_owned(), bytes.to_vec());
            Ok(())
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            Ok(self.get(key).is_some())
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            Ok(self
                .objects
                .lock()
                .expect("lock")
                .keys()
                .filter_map(|k| k.strip_prefix(prefix)?.strip_prefix('/'))
                .map(str::to_owned)
                .collect())
        }
    }

    /// `artifact` under the name an upload of `stored` gives it.
    fn digest_named(artifact: RemoteManifestArtifact, stored: &[u8]) -> RemoteManifestArtifact {
        RemoteManifestArtifact {
            name: remote_entry_name(&artifact.name, &blake3::hash(stored)),
            ..artifact
        }
    }

    /// Two 4-byte outputs in one group, each `data`, as an upload names them,
    /// and the local names of their mirrored blobs.
    fn two_blobs() -> (Vec<RemoteManifestArtifact>, Vec<String>) {
        let artifacts: Vec<_> = (0..2)
            .map(|i| digest_named(probe_artifact(i), b"data"))
            .collect();
        let local = artifacts.iter().map(|a| format!("v3.{}", a.name)).collect();
        (artifacts, local)
    }

    /// Every blob of `rev`, each under the local name a mirror gives it.
    fn all_blobs(rev: &RemoteRevision) -> Vec<RemoteBlob> {
        local_manifest_from_remote(&rev.manifest, "h")
            .artifacts
            .iter()
            .map(|a| rev.blob(a).expect("a mirror matches its remote"))
            .collect()
    }

    /// The names stored locally under `addr()`/`h`, manifests and blobs.
    fn stored_names(engine: &crate::engine::Engine) -> Vec<String> {
        engine
            .local_cache
            .list_entry_names(&addr(), "h")
            .expect("list entry")
    }

    /// The bytes of the only entry stored locally under `addr()`/`h`.
    fn one_stored(engine: &crate::engine::Engine) -> Vec<u8> {
        match stored_names(engine).as_slice() {
            [name] => local_bytes(engine, name),
            names => panic!("expected one entry, got {names:?}"),
        }
    }

    async fn probe(
        engine: &crate::engine::Engine,
        ctoken: &hcore::hasync::StdCancellationToken,
        reads: &[String],
    ) -> anyhow::Result<Option<(Manifest, RemoteRevision)>> {
        tokio::time::timeout(
            Duration::from_secs(30),
            engine.probe_remote_revision(ctoken, &addr(), "h", &["out".to_owned()], reads),
        )
        .await
        .expect("the probe ends")
    }

    fn local_bytes(engine: &crate::engine::Engine, name: &str) -> Vec<u8> {
        use std::io::Read as _;
        let mut got = Vec::new();
        engine
            .local_cache
            .reader(&addr(), "h", name)
            .expect("local blob")
            .reader
            .read_to_end(&mut got)
            .expect("read");
        got
    }

    /// A blob that is gone, or whose bytes are not the ones its entry and its
    /// name describe, makes the download prove nothing: a miss, with no
    /// manifest mirrored and the bad bytes never stored.
    #[tokio::test]
    async fn a_download_that_proves_nothing_is_a_miss() {
        let (artifacts, local) = two_blobs();
        let [first, second] = artifacts.as_slice() else {
            panic!("two artifacts");
        };
        let good = || (first.name.as_str(), b"data".to_vec());
        for (case, blobs) in [
            ("expired", vec![good()]),
            (
                "wrong size",
                vec![good(), (second.name.as_str(), b"longer data".to_vec())],
            ),
            (
                "wrong digest",
                vec![good(), (second.name.as_str(), b"DATA".to_vec())],
            ),
        ] {
            let dir = hcore::fsutil::tempdir().expect("tempdir");
            let backend: Arc<dyn CacheBackend> =
                Arc::new(seam_backend(&addr().format(), "h", &artifacts, &blobs));
            let engine = engine_with_set(dir.path(), set_with(backend, dir.path().to_path_buf()));
            let found = probe(&engine, &never(), &["out".to_owned()])
                .await
                .expect("probe");
            assert!(found.is_none(), "{case}: must be a miss");
            assert!(!cached(&engine, &local[1]), "{case}: the bad blob");
            assert!(!cached(&engine, MANIFEST_CURRENT), "{case}: manifest");
            // The good blob may stay: its name says what it holds. One that is
            // gone is known before any is stored.
            if cached(&engine, &local[0]) {
                assert_ne!(case, "expired");
                assert_eq!(local_bytes(&engine, &local[0]), b"data", "{case}");
            }
        }
    }

    /// A cancellation while one blob is still downloading ends the probe as
    /// cancelled, with the other one not stored either.
    #[tokio::test]
    async fn a_download_cancelled_midway_stores_nothing() {
        let (artifacts, local) = two_blobs();
        let addr = addr();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: addr.format(),
            hashin: "h".to_string(),
            artifacts: artifacts.clone(),
        };
        let mut objects = std::collections::HashMap::from([(
            RemoteCacheSet::key(&addr, "h", REMOTE_MANIFEST),
            borsh::to_vec(&manifest).expect("serialize manifest"),
        )]);
        for a in &artifacts {
            objects.insert(RemoteCacheSet::key(&addr, "h", &a.name), b"data".to_vec());
        }
        let backend = Arc::new(SlowHeadBackend {
            objects,
            head: RemoteCacheSet::key(&addr, "h", &artifacts[0].name),
            others_opened: tokio::sync::watch::Sender::new(0),
            // Never reached: the head blob hangs.
            others: usize::MAX,
        });
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_with_set(
            dir.path(),
            set_with(backend.clone(), dir.path().to_path_buf()),
        );
        let ctoken = never();
        let mut opened = backend.others_opened.subscribe();
        let reads = ["out".to_owned()];
        let (res, ()) = tokio::join!(probe(&engine, &ctoken, &reads), async {
            opened.wait_for(|n| *n > 0).await.expect("other blob");
            ctoken.cancel();
        });
        let err = res.err().expect("cancelled");
        assert!(
            err.is::<crate::engine::error::CancelledError>(),
            "must read as a cancellation: {err:#}"
        );
        for name in &local {
            assert!(!cached(&engine, name), "{name} was left behind");
        }
    }

    fn put_local(engine: &crate::engine::Engine, name: &str, bytes: &[u8]) {
        use std::io::Write as _;
        let mut w = engine
            .local_cache
            .writer(&addr(), "h", name)
            .expect("writer");
        w.write_all(bytes).expect("write");
        w.commit().expect("commit");
    }

    /// A blob already under a digest name the manifest gives, in an entry no
    /// manifest vouched for, is adopted when it holds the bytes the name says.
    /// When it does not, the remote entry is a miss. Either way the blob is
    /// not touched: a reader may hold it.
    #[tokio::test]
    async fn a_mirrored_manifest_adopts_only_a_blob_that_verifies() {
        let (artifacts, local) = two_blobs();
        let blobs: Vec<_> = artifacts
            .iter()
            .map(|a| (a.name.as_str(), b"data".to_vec()))
            .collect();
        for reads in [vec![], vec!["out".to_owned()]] {
            for (found, hit) in [(b"data", true), (b"old!", false)] {
                let dir = hcore::fsutil::tempdir().expect("tempdir");
                let backend: Arc<dyn CacheBackend> =
                    Arc::new(seam_backend(&addr().format(), "h", &artifacts, &blobs));
                let engine =
                    engine_with_set(dir.path(), set_with(backend, dir.path().to_path_buf()));
                put_local(&engine, &local[0], found);

                let located = probe(&engine, &never(), &reads).await.expect("probe");
                assert_eq!(located.is_some(), hit, "{reads:?}");
                assert_eq!(cached(&engine, MANIFEST_CURRENT), hit, "{reads:?}");
                assert_eq!(local_bytes(&engine, &local[0]), found, "{reads:?}");
            }
        }
    }

    /// A plain-named remote entry (an older heph's) is mirrored under a
    /// generation of its own, so nothing already stored can pass for its blobs
    /// and nothing it stores can replace someone's.
    #[tokio::test]
    async fn a_plain_named_remote_is_mirrored_under_a_fresh_generation() {
        let artifacts: Vec<_> = (0..2).map(probe_artifact).collect();
        let blobs = [("blob-0", b"data".to_vec()), ("blob-1", b"data".to_vec())];
        for reads in [vec![], vec!["out".to_owned()]] {
            let dir = hcore::fsutil::tempdir().expect("tempdir");
            let backend: Arc<dyn CacheBackend> =
                Arc::new(seam_backend(&addr().format(), "h", &artifacts, &blobs));
            let engine = engine_with_set(dir.path(), set_with(backend, dir.path().to_path_buf()));
            let strays = ["v3.blob-0", "blob-0", "v3.g0123456789abcdef.blob-0"];
            for stray in strays {
                put_local(&engine, stray, b"old!");
            }

            let (manifest, rev) = probe(&engine, &never(), &reads)
                .await
                .expect("probe")
                .expect("a hit");
            for (a, entry) in manifest.artifacts.iter().zip(["blob-0", "blob-1"]) {
                assert_eq!(LocalName::parse(&a.name), LocalName::Generation { entry });
                assert!(!strays.contains(&a.name.as_str()), "{}", a.name);
                let blob = rev.blob(a).expect("still there");
                assert_eq!(cached(&engine, &a.name), !reads.is_empty());
                assert!(
                    engine
                        .pull_remote_blobs(&never(), &addr(), "h", &rev, &[blob])
                        .await
                        .expect("pull")
                );
                assert_eq!(local_bytes(&engine, &a.name), b"data", "{reads:?}");
            }
            for stray in strays {
                assert_eq!(local_bytes(&engine, stray), b"old!", "{stray}");
            }
        }
    }

    /// The names a build, a mirror and an older heph's mirror give one entry
    /// all find its remote blob; any difference in the content finds none. A
    /// digest name finds its own object.
    #[test]
    fn a_blob_is_matched_by_its_content_not_its_name() {
        let entry = "out_a.tar.zst";
        let uploaded = digest_named(
            sized_artifact(entry, 4, ManifestArtifactEncoding::Zstd),
            b"data",
        );
        let local = |name: String| {
            let mut m = local_manifest_from_remote(
                &RemoteManifest {
                    version: REMOTE_MANIFEST_VERSION.to_string(),
                    target: addr().format(),
                    hashin: "h".to_string(),
                    artifacts: vec![uploaded.clone()],
                },
                "h",
            );
            let mut a = m.artifacts.remove(0);
            a.name = name;
            a
        };
        for remote_name in [uploaded.name.as_str(), entry] {
            let rev = RemoteRevision {
                cache_idx: 0,
                manifest: RemoteManifest {
                    version: REMOTE_MANIFEST_VERSION.to_string(),
                    target: addr().format(),
                    hashin: "h".to_string(),
                    artifacts: vec![
                        sized_artifact("out_b.tar.zst", 4, ManifestArtifactEncoding::Zstd),
                        RemoteManifestArtifact {
                            name: remote_name.to_owned(),
                            ..uploaded.clone()
                        },
                    ],
                },
            };
            for name in [
                Generation::fresh().name(entry),
                format!("v3.{entry}"),
                entry.to_owned(),
            ] {
                let blob = rev.blob(&local(name.clone())).expect("matched");
                assert_eq!(blob.local_name(), name);
                assert_eq!(blob.remote, remote_name, "{name}");
            }
            // A digest name asks for the bytes it promises and no others,
            // whatever a re-upload of the same content is stored as.
            let promised = format!("c{}.{entry}", "0a".repeat(32));
            for remote in [promised.as_str(), uploaded.name.as_str()] {
                let blob = rev.blob(&local(format!("v3.{remote}"))).expect("named");
                assert_eq!(blob.remote, remote, "{remote_name}");
            }

            let a = local(Generation::fresh().name(entry));
            for (what, other) in [
                (
                    "hashout",
                    ManifestArtifact {
                        hashout: "another".to_owned(),
                        ..a.clone()
                    },
                ),
                (
                    "group",
                    ManifestArtifact {
                        group: "g2".to_owned(),
                        ..a.clone()
                    },
                ),
                (
                    "type",
                    ManifestArtifact {
                        r#type: ManifestArtifactType::Log,
                        ..a.clone()
                    },
                ),
                (
                    "size",
                    ManifestArtifact {
                        size: 5,
                        ..a.clone()
                    },
                ),
                (
                    "encoding",
                    ManifestArtifact {
                        encoding: ManifestArtifactEncoding::None,
                        ..a.clone()
                    },
                ),
                (
                    "content type",
                    ManifestArtifact {
                        content_type: ManifestArtifactContentType::Cpio,
                        ..a.clone()
                    },
                ),
                // A v1 entry an older heph mirrored names the bare base.
                (
                    "name",
                    ManifestArtifact {
                        name: "out_a.tar".to_owned(),
                        ..a.clone()
                    },
                ),
            ] {
                assert_eq!(rev.blob(&other), None, "another {what}");
            }
        }
    }

    /// An older heph mirrors a remote name behind `v3.` and maps it back by
    /// stripping that alone. A digest name survives it, so that heph pulls what
    /// this one uploads.
    #[test]
    fn an_older_heph_maps_a_digest_name_back_to_its_object() {
        let (artifacts, local) = two_blobs();
        for (a, local) in artifacts.iter().zip(local) {
            assert_eq!(local.strip_prefix("v3."), Some(a.name.as_str()));
        }
        // And what an older heph mirrored is what this one would name it.
        let mirrored = local_manifest_from_remote(
            &RemoteManifest {
                version: REMOTE_MANIFEST_VERSION.to_string(),
                target: addr().format(),
                hashin: "h".to_string(),
                artifacts: artifacts.clone(),
            },
            "h",
        );
        for (a, m) in artifacts.iter().zip(mirrored.artifacts) {
            assert_eq!(m.name.strip_prefix("v3."), Some(a.name.as_str()));
        }
    }

    /// A [`MapBackend`] whose manifest writes wait to be let through.
    struct HeldManifest {
        inner: Arc<MapBackend>,
        reached: tokio::sync::Semaphore,
        release: tokio::sync::Semaphore,
    }

    #[async_trait]
    impl CacheBackend for HeldManifest {
        async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
            self.inner.get_to_file(key, dest).await
        }
        async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
            self.inner.put_from_file(key, src).await
        }
        async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
            self.inner.read_small(key).await
        }
        async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
            self.reached.add_permits(1);
            let _go = self.release.acquire().await.context("closed")?;
            self.inner.write_small(key, bytes).await
        }
        async fn exists(&self, key: &str) -> anyhow::Result<bool> {
            self.inner.exists(key).await
        }
        async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
            self.inner.list_names(prefix).await
        }
    }

    /// Build a revision of `addr()`/`h` whose one output is `data`.
    async fn build(engine: &crate::engine::Engine, data: &str) {
        use crate::engine::driver::outputartifact;
        engine
            .cache_locally(
                &never(),
                &addr(),
                "h",
                vec![outputartifact::OutputArtifact {
                    group: "out".to_owned(),
                    name: "a".to_owned(),
                    r#type: outputartifact::Type::Output,
                    content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                        data: data.as_bytes().to_vec(),
                        path: "a.txt".to_owned(),
                        x: false,
                    }),
                    hashout: format!("hashout of {data}"),
                }],
                false,
            )
            .await
            .expect("cache_locally");
    }

    /// The bytes of the one blob `engine` has stored for `addr()`/`h`.
    async fn built_blob(engine: &crate::engine::Engine) -> (String, Vec<u8>) {
        let manifest = engine
            .read_manifest_blocking(&never(), &addr(), "h")
            .await
            .expect("read manifest")
            .expect("a manifest");
        let a = manifest.artifacts.first().expect("one artifact");
        (a.hashout.clone(), local_bytes(engine, &a.name))
    }

    /// Two machines built one revision differently and upload at once: one
    /// whole upload lands between the other's blobs and its manifest. Whichever
    /// manifest ends up last, its hashouts and its blobs are one build's.
    #[tokio::test]
    async fn concurrent_uploads_of_two_builds_leave_one_consistent_revision() {
        let shared = Arc::new(MapBackend::default());
        let slow = Arc::new(HeldManifest {
            inner: Arc::clone(&shared),
            reached: Semaphore::new(0),
            release: Semaphore::new(0),
        });
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine_over = |name: &str, backend: Arc<dyn CacheBackend>| {
            let home = dir.path().join(name);
            engine_with_set(&home, set_with(backend, home.clone()))
        };
        let first = engine_over("first", slow.clone());
        let second = engine_over("second", shared.clone());
        build(&first, "one").await;
        // The same length, so only the bytes tell them apart.
        build(&second, "two").await;
        let (one, two) = (built_blob(&first).await, built_blob(&second).await);
        assert_ne!(one, two);

        let reader = |name: &'static str| {
            let engine = engine_over(name, shared.clone());
            async move {
                probe(&engine, &never(), &["out".to_owned()])
                    .await
                    .expect("probe")
                    .expect("a hit");
                built_blob(&engine).await
            }
        };
        let addr = addr();
        let race = async {
            tokio::join!(first.upload_to_remote(&addr, "h"), async {
                let _reached = slow.reached.acquire().await.expect("open");
                second.upload_to_remote(&addr, "h").await;
                assert_eq!(reader("mid").await, two, "the whole upload is served");
                slow.release.add_permits(1);
            })
        };
        tokio::time::timeout(Duration::from_secs(30), race)
            .await
            .expect("both uploads end");
        assert_eq!(reader("after").await, one, "the last manifest's own blobs");
    }

    /// A local entry mirrored from one build, its blob never fetched, while the
    /// remote was overwritten by another build of the same revision. A digest
    /// name's own object is still there beside the other build's, and is served;
    /// once it is gone, or under a plain name, the blob is not available. The
    /// other build's bytes are never stored under its name.
    #[tokio::test]
    async fn a_mirror_never_takes_the_bytes_of_a_later_upload() {
        for (plain, kept) in [(false, true), (false, false), (true, false)] {
            let named = |a: RemoteManifestArtifact, data: &[u8]| {
                if plain { a } else { digest_named(a, data) }
            };
            let m1 = named(probe_artifact(0), b"data");
            let m2 = named(
                RemoteManifestArtifact {
                    hashout: "another build's".to_owned(),
                    ..probe_artifact(0)
                },
                b"DATA",
            );
            let dir = hcore::fsutil::tempdir().expect("tempdir");
            let backend = Arc::new(seam_backend(
                &addr().format(),
                "h",
                std::slice::from_ref(&m1),
                &[(&m1.name, b"data".to_vec())],
            ));
            let engine = engine_with_set(
                dir.path(),
                set_with(
                    backend.clone() as Arc<dyn CacheBackend>,
                    dir.path().to_path_buf(),
                ),
            );
            let (manifest, _) = probe(&engine, &never(), &[])
                .await
                .expect("probe")
                .expect("a hit");

            let mut stored = vec![(m2.name.as_str(), b"DATA".to_vec())];
            if kept {
                stored.push((&m1.name, b"data".to_vec()));
            }
            let later = seam_backend(&addr().format(), "h", std::slice::from_ref(&m2), &stored);
            *backend.objects.lock().expect("lock") = later.objects.into_inner().expect("lock");
            let rev = engine
                .remote_caches
                .fetch_manifest(&never(), &addr(), "h")
                .await
                .expect("fetch manifest")
                .expect("the later upload");
            let mirrored = manifest.artifacts.first().expect("one artifact");
            let served = match rev.blob(mirrored) {
                Some(blob) => engine
                    .pull_remote_blobs(&never(), &addr(), "h", &rev, &[blob])
                    .await
                    .expect("pull"),
                None => false,
            };
            assert_eq!(served, kept, "plain: {plain}");
            if kept {
                assert_eq!(local_bytes(&engine, &mirrored.name), b"data");
            } else {
                assert_eq!(
                    stored_names(&engine),
                    [MANIFEST_CURRENT],
                    "plain: {plain}: only the mirrored manifest"
                );
            }
        }
    }

    /// Bytes that do not hash to the digest in the blob's name are refused
    /// before the local cache commits them, raw and zstd, right size or not.
    #[tokio::test]
    async fn a_blob_whose_digest_differs_is_refused() {
        let zstd = zstd_stored(b"data");
        let mut other_zstd = zstd_stored(b"DATA");
        assert_ne!(zstd, other_zstd);
        for (named_for, served, encoding, ok) in [
            (
                b"data".to_vec(),
                b"data".to_vec(),
                ManifestArtifactEncoding::None,
                true,
            ),
            (
                b"data".to_vec(),
                b"DATA".to_vec(),
                ManifestArtifactEncoding::None,
                false,
            ),
            (
                zstd.clone(),
                zstd.clone(),
                ManifestArtifactEncoding::Zstd,
                true,
            ),
            (
                zstd.clone(),
                std::mem::take(&mut other_zstd),
                ManifestArtifactEncoding::Zstd,
                false,
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let a = digest_named(sized_artifact("b", 4, encoding), &named_for);
            let backend = seam_backend(
                &addr().format(),
                "h",
                std::slice::from_ref(&a),
                &[(&a.name, served)],
            );
            let (all_served, engine, failures) = pull_all(dir.path(), backend).await;
            assert_eq!(all_served, ok);
            assert_eq!(cached(&engine, &format!("v3.{}", a.name)), ok);
            assert_eq!(failures, usize::from(!ok), "held against the cache");
        }
    }

    /// The proof is a metadata request: with every bulk slot taken by long
    /// transfers it still resolves, as the listing does.
    #[tokio::test]
    async fn a_download_as_proof_does_not_wait_behind_bulk_transfers() {
        let (artifacts, local) = two_blobs();
        let blobs: Vec<_> = artifacts
            .iter()
            .map(|a| (a.name.as_str(), b"data".to_vec()))
            .collect();
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let backend: Arc<dyn CacheBackend> =
            Arc::new(seam_backend(&addr().format(), "h", &artifacts, &blobs));
        let set = set_with(backend, dir.path().to_path_buf());
        let cache = set.caches.first().expect("one cache");
        let slots = u32::try_from(cache.shared_slots.available_permits()).expect("slots");
        let _bulk = cache
            .shared_slots
            .try_acquire_many(slots)
            .expect("every bulk slot");
        let engine = engine_with_set(dir.path(), Arc::clone(&set));
        let found = probe(&engine, &never(), &["out".to_owned()])
            .await
            .expect("probe");
        assert!(found.is_some(), "a hit");
        for name in &local {
            assert!(cached(&engine, name), "{name} was not downloaded");
        }
    }

    #[test]
    fn a_download_proves_presence_only_for_few_small_blobs_all_read() {
        let max = DOWNLOAD_AS_PROOF_MAX_BYTES;
        let artifact = |group: &str, size: u64, r#type: ManifestArtifactType| {
            let i = usize::try_from(size).expect("size");
            RemoteManifestArtifact {
                name: format!("{group}-{type:?}-{i}"),
                group: group.to_owned(),
                size,
                r#type,
                ..probe_artifact(0)
            }
        };
        let output = |group: &str, size| artifact(group, size, ManifestArtifactType::Output);
        let log = artifact("", max * 2, ManifestArtifactType::Log);
        let support = |size| artifact("", size, ManifestArtifactType::SupportFile);
        let many = |n: usize| -> Vec<_> {
            (0..n)
                .map(|i| output("a", u64::try_from(i).expect("i")))
                .collect()
        };
        for (case, artifacts, groups, reads, want) in [
            ("at the limit", vec![output("a", max)], "a", "a", true),
            ("over it", vec![output("a", max + 1)], "a", "a", false),
            (
                "over it together",
                vec![output("a", max), output("b", 1)],
                "a b",
                "a b",
                false,
            ),
            (
                "a log is not read",
                vec![output("a", 1), log],
                "a",
                "a",
                true,
            ),
            (
                "support files count",
                vec![output("a", 1), support(max)],
                "a",
                "a",
                false,
            ),
            (
                "one group of two",
                vec![output("a", 1), output("b", 1)],
                "a b",
                "a",
                false,
            ),
            ("only hashouts", vec![output("a", 1)], "a", "", false),
            ("support files alone", vec![support(1)], "", "", true),
            (
                "as many as allowed",
                many(DOWNLOAD_AS_PROOF_MAX_BLOBS),
                "a",
                "a",
                true,
            ),
            (
                "one more",
                many(DOWNLOAD_AS_PROOF_MAX_BLOBS + 1),
                "a",
                "a",
                false,
            ),
        ] {
            let manifest = local_manifest_from_remote(
                &RemoteManifest {
                    version: REMOTE_MANIFEST_VERSION.to_string(),
                    target: addr().format(),
                    hashin: "h".to_string(),
                    artifacts,
                },
                "h",
            );
            let split =
                |s: &str| -> Vec<String> { s.split_whitespace().map(str::to_owned).collect() };
            assert_eq!(
                download_proves_presence(&manifest, &split(groups), &split(reads)),
                want,
                "{case}"
            );
        }
    }

    /// A remote holding a manifest for `target` at `addr()`/`h` naming
    /// `artifacts`, and `blobs` under their keys.
    fn seam_backend(
        target: &str,
        hashin: &str,
        artifacts: &[RemoteManifestArtifact],
        blobs: &[(&str, Vec<u8>)],
    ) -> MapBackend {
        let addr = addr();
        let manifest = RemoteManifest {
            version: REMOTE_MANIFEST_VERSION.to_string(),
            target: target.to_owned(),
            hashin: hashin.to_owned(),
            artifacts: artifacts.to_vec(),
        };
        let mut objects = vec![(
            RemoteCacheSet::key(&addr, "h", REMOTE_MANIFEST),
            borsh::to_vec(&manifest).expect("serialize manifest"),
        )];
        for (name, body) in blobs {
            objects.push((RemoteCacheSet::key(&addr, "h", name), body.clone()));
        }
        MapBackend::with(objects)
    }

    /// Pull every blob of `backend`'s manifest through `pull_remote_blobs`:
    /// whether every one was served, the engine, and the cache's consecutive
    /// failures.
    async fn pull_all(
        dir: &Path,
        backend: MapBackend,
    ) -> (bool, Arc<crate::engine::Engine>, usize) {
        let backend: Arc<dyn CacheBackend> = Arc::new(backend);
        let engine = engine_with_set(dir, set_with(backend, dir.to_path_buf()));
        let addr = addr();
        let rev = engine
            .remote_caches
            .fetch_manifest(&never(), &addr, "h")
            .await
            .expect("fetch manifest")
            .expect("the manifest is served");
        let served = engine
            .pull_remote_blobs(&never(), &addr, "h", &rev, &all_blobs(&rev))
            .await
            .expect("pull");
        let failures = engine
            .remote_caches
            .caches
            .first()
            .expect("one cache")
            .health
            .consecutive_failures
            .load(Ordering::Relaxed);
        (served, engine, failures)
    }

    fn cached(engine: &crate::engine::Engine, name: &str) -> bool {
        engine
            .local_cache
            .exists(&addr(), "h", name)
            .expect("local exists")
    }

    fn sized_artifact(
        name: &str,
        size: u64,
        encoding: ManifestArtifactEncoding,
    ) -> RemoteManifestArtifact {
        RemoteManifestArtifact {
            name: name.to_owned(),
            size,
            encoding,
            ..probe_artifact(0)
        }
    }

    /// `data` as the zstd writer stores it (seekable, with a seek table).
    fn zstd_stored(data: &[u8]) -> Vec<u8> {
        use crate::engine::local_cache::LocalCache as _;
        use std::io::{Read as _, Write as _};
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = crate::engine::local_cache_fs::LocalCacheFS::new(dir.path().to_path_buf())
            .expect("cache");
        let a = addr();
        let mut w = cache_codec::open_writer(&cache, &a, "h", "b", &ManifestArtifactEncoding::Zstd)
            .expect("writer");
        w.write_all(data).expect("write");
        w.commit().expect("commit");
        let mut stored = Vec::new();
        cache
            .reader(&a, "h", "b")
            .expect("reader")
            .reader
            .read_to_end(&mut stored)
            .expect("read");
        stored
    }

    /// An entry that Linux made, with two files that are one on a Mac. Linux
    /// stores it; a Mac fails for the target, names both, and keeps nothing, so
    /// that the next build fails too and none reads one file as the other.
    #[tokio::test]
    async fn an_entry_with_two_names_of_one_file_is_for_linux_only() {
        let mut tar = hcore::hartifactcontent::tar::TarPacker::new();
        tar.create_raw(b"upper".to_vec(), "t/2/2621A", false);
        tar.create_raw(b"lower".to_vec(), "t/2/2621a", false);
        let mut plain = Vec::new();
        tar.pack(&mut plain).expect("an archive");
        let size = plain.len() as u64;
        for (encoding, body) in [
            (ManifestArtifactEncoding::Zstd, zstd_stored(&plain)),
            (ManifestArtifactEncoding::None, plain),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let blob = dir.path().join("blob");
            std::fs::write(&blob, &body).expect("the blob");
            let why = output_case::check_downloaded(&addr(), &blob, &encoding);
            let why = format!("{:#}", why.expect_err("a Mac's answer, on either system"));
            assert!(why.contains(&addr().format()), "{why}");
            assert!(why.contains("holds t/2/2621A and t/2/2621a,"), "{why}");

            let artifact = RemoteManifestArtifact {
                size,
                encoding,
                ..probe_artifact(0)
            };
            let backend = seam_backend(&addr().format(), "h", &[artifact], &[("blob-0", body)]);
            let backend: Arc<dyn CacheBackend> = Arc::new(backend);
            let engine = engine_with_set(dir.path(), set_with(backend, dir.path().to_path_buf()));
            for _ in 0..2 {
                let rev = engine
                    .remote_caches
                    .fetch_manifest(&never(), &addr(), "h")
                    .await
                    .expect("fetch manifest")
                    .expect("the manifest is served");
                let pulled = engine
                    .pull_remote_blobs(&never(), &addr(), "h", &rev, &all_blobs(&rev))
                    .await;
                if hcore::case_clash::refused_here() {
                    let refused = format!("{:#}", pulled.expect_err("refused"));
                    assert!(refused.ends_with(&why), "{refused}");
                    assert!(stored_names(&engine).is_empty());
                } else {
                    assert!(pulled.expect("pulled"));
                    assert!(!stored_names(&engine).is_empty());
                }
            }
        }
    }

    /// A transfer that fails after writing its whole body leaves nothing in
    /// the local cache and no temp behind: the body is never trusted.
    #[tokio::test]
    async fn get_to_file_failure_leaves_nothing_cached() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut backend = seam_backend(
            &addr().format(),
            "h",
            &[probe_artifact(0)],
            &[("blob-0", b"data".to_vec())],
        );
        backend.fail_after_body = true;
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(!served, "a failed transfer is a miss");
        assert!(
            stored_names(&engine).is_empty(),
            "nothing reaches the local cache"
        );
        assert_eq!(failures, 1, "the failure is held against the cache");
        let tmp = engine.remote_tmp_dir().await.expect("remote tmp dir");
        let left: Vec<_> = std::fs::read_dir(tmp)
            .expect("ls remote-tmp")
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .collect();
        assert!(left.is_empty(), "the partial temp is unlinked: {left:?}");
    }

    /// A raw blob shorter than its manifest entry is refused before the local
    /// cache commits it.
    #[tokio::test]
    async fn a_short_blob_is_refused_before_the_local_cache() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = seam_backend(
            &addr().format(),
            "h",
            &[probe_artifact(0)],
            &[("blob-0", b"dat".to_vec())],
        );
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(!served, "a short blob is a miss");
        assert!(
            stored_names(&engine).is_empty(),
            "the writer is dropped uncommitted"
        );
        assert_eq!(failures, 1, "the refusal is held against the cache");
    }

    /// A blob longer than its entry is refused too, raw (counted on the copy)
    /// and zstd (read from the seek table, before the writer opens).
    #[tokio::test]
    async fn a_long_blob_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let backend = seam_backend(
            &addr().format(),
            "h",
            &[probe_artifact(0)],
            &[("blob-0", b"data!".to_vec())],
        );
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(!served, "a long raw blob is a miss");
        assert!(stored_names(&engine).is_empty());
        assert_eq!(failures, 1);

        let dir = tempfile::tempdir().expect("tempdir");
        let body = vec![b'z'; 10_000];
        let lying = sized_artifact("big", 9_999, ManifestArtifactEncoding::Zstd);
        let backend = seam_backend(
            &addr().format(),
            "h",
            &[lying],
            &[("big", zstd_stored(&body))],
        );
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(!served, "a zstd blob decoding past its entry is a miss");
        assert!(stored_names(&engine).is_empty());
        assert_eq!(failures, 1);

        // The same blob under an honest entry is served: the check reads the
        // seek table right.
        let dir = tempfile::tempdir().expect("tempdir");
        let honest = sized_artifact("big", 10_000, ManifestArtifactEncoding::Zstd);
        let backend = seam_backend(
            &addr().format(),
            "h",
            &[honest],
            &[("big", zstd_stored(&body))],
        );
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(served, "an honest zstd blob is served");
        assert_eq!(one_stored(&engine), zstd_stored(&body));
        assert_eq!(failures, 0);
    }

    /// An empty blob under a size-0 entry is a hit, not a stall or a short
    /// read: the file never grows, and need not.
    #[tokio::test]
    async fn a_zero_size_blob_and_manifest_entry_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = sized_artifact("empty", 0, ManifestArtifactEncoding::None);
        let backend = seam_backend(&addr().format(), "h", &[empty], &[("empty", Vec::new())]);
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(served, "an empty blob is served");
        assert_eq!(failures, 0);
        assert!(one_stored(&engine).is_empty(), "the empty blob is cached");
    }

    /// A manifest read under one target's key that names another target, or
    /// another hashin, is a miss held against the cache.
    #[tokio::test]
    async fn a_manifest_for_another_target_is_refused() {
        let own = addr().format();
        for (target, hashin) in [("//elsewhere:t", "h"), (own.as_str(), "h2")] {
            let dir = tempfile::tempdir().expect("tempdir");
            let backend: Arc<dyn CacheBackend> = Arc::new(seam_backend(
                target,
                hashin,
                &[probe_artifact(0)],
                &[("blob-0", b"data".to_vec())],
            ));
            let set = set_with(backend, dir.path().to_path_buf());
            let rev = set
                .fetch_manifest(&never(), &addr(), "h")
                .await
                .expect("fetch manifest");
            assert!(rev.is_none(), "{target} {hashin}: refused, a miss");
            assert_eq!(
                set.caches
                    .first()
                    .expect("one cache")
                    .health
                    .consecutive_failures
                    .load(Ordering::Relaxed),
                1,
                "{target} {hashin}: held against the cache",
            );
        }
    }

    /// The host never hands a backend a relative destination: refused before
    /// the backend is called, typed.
    #[tokio::test]
    async fn a_relative_dest_path_is_refused_by_the_host() {
        let backend = MapBackend::with([("k".to_owned(), b"data".to_vec())]);
        let err = get_to_file_checked(&backend, "k", Path::new("relative/blob"))
            .await
            .expect_err("a relative dest is refused");
        assert_eq!(
            err.downcast_ref::<SeamRefusal>(),
            Some(&SeamRefusal::RelativeDest(PathBuf::from("relative/blob"))),
            "{err:#}",
        );
        assert_eq!(
            backend.gets.load(Ordering::SeqCst),
            0,
            "the backend is never asked"
        );
    }

    /// An `Ok` whose byte count is not the file's length is refused: neither
    /// figure is trusted, so the blob is a miss held against the cache.
    #[tokio::test]
    async fn an_ok_whose_bytes_written_differ_from_the_file_is_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("blob");
        let mut backend = MapBackend::with([("k".to_owned(), b"data".to_vec())]);
        backend.report_extra = 1;
        let err = get_to_file_checked(&backend, "k", &dest)
            .await
            .expect_err("a lying count is refused");
        assert_eq!(
            err.downcast_ref::<SeamRefusal>(),
            Some(&SeamRefusal::BytesWritten {
                reported: 5,
                on_disk: 4
            }),
            "{err:#}",
        );

        let mut backend = seam_backend(
            &addr().format(),
            "h",
            &[probe_artifact(0)],
            &[("blob-0", b"data".to_vec())],
        );
        backend.report_extra = 1;
        let (served, engine, failures) = pull_all(dir.path(), backend).await;
        assert!(stored_names(&engine).is_empty());
        assert!(!served, "a miss");
        assert_eq!(failures, 1, "held against the cache");
    }

    /// A transfer whose file stops growing is failed by the host after
    /// [`DOWNLOAD_STALL_TIMEOUT`], whatever the backend does: here one that
    /// never returns.
    #[tokio::test(start_paused = true)]
    async fn a_download_that_stops_growing_is_failed_by_the_host() {
        struct Never;
        #[async_trait]
        impl CacheBackend for Never {
            async fn get_to_file(&self, _: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
                std::fs::write(dest, b"partial").context("write")?;
                std::future::pending().await
            }
            async fn put_from_file(&self, _: &str, _: &Path) -> anyhow::Result<()> {
                Ok(())
            }
            async fn read_small(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
                Ok(None)
            }
            async fn write_small(&self, _: &str, _: &[u8]) -> anyhow::Result<()> {
                Ok(())
            }
            async fn exists(&self, _: &str) -> anyhow::Result<bool> {
                Ok(false)
            }
            async fn list_names(&self, _: &str) -> anyhow::Result<Vec<String>> {
                Ok(Vec::new())
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let started = tokio::time::Instant::now();
        let err = get_to_file_checked(&Never, "k", &dir.path().join("blob"))
            .await
            .expect_err("a stalled transfer fails");
        assert_eq!(
            err.downcast_ref::<SeamRefusal>(),
            Some(&SeamRefusal::Stalled(DOWNLOAD_STALL_TIMEOUT)),
        );
        let waited = started.elapsed();
        assert!(
            waited >= DOWNLOAD_STALL_TIMEOUT
                && waited <= DOWNLOAD_STALL_TIMEOUT + 2 * DOWNLOAD_STALL_POLL,
            "{waited:?}",
        );
    }

    /// A download's bytes are counted by the host as the file grows, and the
    /// rest when it ends: a plugin's transfer has no counter of the host's.
    #[tokio::test(start_paused = true)]
    async fn a_download_is_counted_as_its_file_grows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("blob");
        let total = Arc::new(AtomicU64::new(0));
        let mid_flight = Arc::new(AtomicU64::new(0));
        let transfer = async {
            use std::io::Write as _;
            let mut f = std::fs::File::create(&dest).context("create")?;
            f.write_all(&[0; 100]).context("write")?;
            tokio::time::sleep(DOWNLOAD_STALL_POLL * 2).await;
            mid_flight.store(total.load(Ordering::SeqCst), Ordering::SeqCst);
            f.write_all(&[0; 250]).context("write")?;
            Ok(Some(350_u64))
        };
        let got = watch_growth(&dest, transfer, |n| {
            total.fetch_add(n, Ordering::SeqCst);
        })
        .await
        .expect("transfer");
        assert_eq!(got, Some(350));
        assert_eq!(mid_flight.load(Ordering::SeqCst), 100, "counted mid-flight");
        assert_eq!(total.load(Ordering::SeqCst), 350, "the rest at the end");
    }

    /// Every backend's reads reach the diag table: a plugin backend's (a
    /// bare `CacheBackend` here) through the host's own count, blobs and
    /// small objects alike.
    #[tokio::test]
    async fn reads_through_any_backend_are_counted_in_the_diag_table() {
        const BLOB: usize = 3 * 1024 * 1024 + 7;
        let d = crate::engine::diag::global();
        let read_total = || {
            d.bytes(crate::engine::diag::Op::RemoteCacheRead, d.now_ms())
                .1
        };
        let backend = MapBackend::with([
            ("blob".to_owned(), vec![0; BLOB]),
            ("small".to_owned(), vec![0; 11]),
        ]);
        let dir = tempfile::tempdir().expect("tempdir");
        let before = read_total();
        get_to_file_checked(&backend, "blob", &dir.path().join("blob"))
            .await
            .expect("download");
        let after_blob = read_total();
        assert!(
            after_blob - before >= BLOB as u64,
            "{} counted",
            after_blob - before
        );
        let cache = ConfiguredCache::new(
            def("map", "memory:///map", true, true),
            Arc::new(backend) as Arc<dyn CacheBackend>,
        );
        read_small_inner(&cache, "small").await.expect("read");
        assert!(read_total() - after_blob >= 11, "a small read is counted");
    }

    /// A registry with one plugin, `alpha`, declaring `schemes` through a
    /// backend that cannot open.
    fn registry_of(schemes: &[&str]) -> CacheBackendRegistry {
        registry_accepting(schemes, &[])
    }

    /// [`registry_of`], its backend taking `accepts` from a credential.
    fn registry_accepting(schemes: &[&str], accepts: &[&str]) -> CacheBackendRegistry {
        use crate::engine::cache_backend_registry::tests::DeclOnly;
        let mut reg = CacheBackendRegistry::default();
        let prepared = reg
            .prepare(
                "alpha",
                vec![Arc::new(DeclOnly {
                    name: "store",
                    schemes: schemes.iter().map(|s| (*s).to_owned()).collect(),
                    accepts: accepts.iter().map(|s| (*s).to_owned()).collect(),
                })],
                |local| Ok(format!("alpha.{local}")),
            )
            .expect("prepare");
        reg.insert(prepared);
        reg
    }

    /// D23: a scheme no registered plugin provides fails the build, typed,
    /// naming the cache and the scheme.
    #[test]
    fn a_scheme_without_its_plugin_fails_at_startup_naming_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = RemoteCacheSet::build(
            &[def("ci", "Blob://bucket/x", true, true)],
            dir.path().to_path_buf(),
            false,
            &CacheBackendRegistry::default(),
            &[],
            MissingBackend::Fail,
        )
        .err()
        .expect("a missing backend is fatal");
        assert_eq!(
            err.downcast_ref::<MissingCacheBackend>(),
            Some(&MissingCacheBackend {
                cache: "ci".into(),
                scheme: "blob".into(),
                left_out: Vec::new(),
            }),
            "{err:#}"
        );
    }

    /// D23, lenient: the cache is left out; the others are kept.
    #[test]
    fn a_skipped_missing_backend_keeps_the_other_caches() {
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::build(
            &[
                def("ci", "blob://bucket/x", true, true),
                def("local", "memory:///y", true, true),
            ],
            dir.path().to_path_buf(),
            false,
            &CacheBackendRegistry::default(),
            &[],
            MissingBackend::Skip,
        )
        .expect("skipped");
        let names: Vec<&str> = set.caches.iter().map(|c| c.def.name.as_str()).collect();
        assert_eq!(names, ["local"]);
    }

    /// A cache that writes with no `credential:`, on a plugin backend that
    /// signs with one, would send its uploads unsigned and lose the cache at
    /// the first one: refused when the caches are built, naming the cache,
    /// the kinds the backend takes, and both ways out.
    #[test]
    fn an_unsigned_writing_plugin_cache_is_refused_at_startup() {
        let dir = tempfile::tempdir().expect("tempdir");
        let err = RemoteCacheSet::build(
            &[def("ci", "blob://bucket/x", true, true)],
            dir.path().to_path_buf(),
            false,
            &registry_accepting(&["blob"], &["kv", "bearer"]),
            &[],
            MissingBackend::Fail,
        )
        .err()
        .expect("an unsigned writing cache is refused");
        assert_eq!(
            err.downcast_ref::<UnsignedWriteCache>(),
            Some(&UnsignedWriteCache {
                cache: "ci".into(),
                accepts: vec!["kv".into(), "bearer".into()],
            }),
            "{err:#}"
        );
        assert_eq!(
            format!("{err:#}"),
            "remote cache `ci` has `write: true` but no `credential:`, so its uploads would go \
             out unsigned: to sign them, name an `auth.credential` target with `kv` or `bearer` \
             material as `credential:` under the cache in .hephconfig, or set `write: false` on \
             the cache to only read from it"
        );
    }

    /// Lenient, the unsigned writing cache is left out like a missing
    /// backend; the others are kept.
    #[test]
    fn a_lenient_build_leaves_an_unsigned_writing_cache_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::build(
            &[
                def("ci", "blob://bucket/x", true, true),
                def("local", "memory:///y", true, true),
            ],
            dir.path().to_path_buf(),
            false,
            &registry_accepting(&["blob"], &["bearer"]),
            &[],
            MissingBackend::Skip,
        )
        .expect("skipped");
        let names: Vec<&str> = set.caches.iter().map(|c| c.def.name.as_str()).collect();
        assert_eq!(names, ["local"]);
    }

    /// Only that combination is refused: a credential named, `write: false`,
    /// a backend that takes no credential, and core's own `https://` backend
    /// (a self-hosted HTTP cache may take anonymous writes) all build.
    #[test]
    fn what_an_unsigned_write_refusal_leaves_alone() {
        let kinds = [MaterialKindDecl::new("bearer", &["token"], &[])];
        let signed = RemoteCacheDef {
            credential: Some(hmodel::htaddr::parse_addr("//auth:cache").expect("addr")),
            ..def("signed", "blob://bucket/x", true, true)
        };
        for (defs, accepts) in [
            (vec![signed], &["bearer"][..]),
            (vec![def("ro", "blob://bucket/x", true, false)], &["bearer"]),
            (vec![def("open", "blob://bucket/x", true, true)], &[]),
            (
                vec![def("http", "https://cache.example.com/x", true, true)],
                &["bearer"],
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let set = RemoteCacheSet::build(
                &defs,
                dir.path().to_path_buf(),
                false,
                &registry_accepting(&["blob"], accepts),
                &kinds,
                MissingBackend::Fail,
            )
            .unwrap_or_else(|e| panic!("{}: {e:#}", defs[0].name));
            assert_eq!(set.caches.len(), 1, "{}", defs[0].name);
        }
    }

    /// A registered plugin serves its schemes, opened on the first operation,
    /// an object store's included: core builds no object store itself, so the
    /// scheme is a plugin's like any other.
    #[tokio::test]
    async fn a_plugin_backend_serves_its_schemes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let set = RemoteCacheSet::build(
            &[
                def("custom", "blob://bucket/x", true, true),
                def("both", "objstore://bucket/y", true, true),
            ],
            dir.path().to_path_buf(),
            false,
            &registry_of(&["blob", "objstore"]),
            &[],
            MissingBackend::Fail,
        )
        .expect("built with no call into the plugin");
        for cache in &set.caches {
            let err = cache.backend.exists("k").await.expect_err("cannot open");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("`alpha.store`") && msg.contains("not openable"),
                "{}: {msg}",
                cache.def.name
            );
        }
    }
}
