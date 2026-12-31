//! Remote (shared) cache: an ordered set of object-store backends behind the
//! local cache. Configured by the `caches:` map in `.hephconfig`.
//!
//! What [`RemoteCacheSet`] does:
//! - **write**: push to every writable cache in parallel. Within each cache the
//!   manifest is written *last*, so a manifest that appears was complete at
//!   upload time. A bucket lifecycle rule can still delete blobs and leave the
//!   manifest, so [`RemoteCacheSet::blobs_exist`] checks that they are there.
//! - **read**: try the caches one by one, lowest latency first. The first
//!   cache that has the manifest serves the revision: every blob comes from
//!   that same cache, never from two caches.
//!
//! **Reads are lazy.** A remote hit is a *manifest*. It carries every
//! artifact's `hashout`, which is all a dependent needs to compute its own
//! `hashin`. Output blobs transfer only when a caller reads them, and only the
//! groups it asked for (see [`Engine::pull_remote_blobs`]).
//! The blobs are still proven obtainable before the hit is announced: by one
//! listing, or by the download itself when the caller reads all of them and they
//! are small (see [`Engine::probe_remote_revision`]).
//! In a fully cached build most targets are resolved only for a dependent's
//! hash. Such a target moves a few hundred manifest bytes, not its outputs.
//!
//! **Separate manifest, same bytes.** The remote uses its own [`RemoteManifest`]
//! (object `manifest-v2.borsh`), distinct from the local [`Manifest`]. Each
//! remote artifact records its `encoding`, which is the local blob's. The local
//! cache already compressed what is worth compressing when it wrote it (see
//! [`cache_codec`](crate::engine::cache_codec)). Upload and download therefore
//! copy blobs verbatim and spend no CPU on encoding. Entries an older heph wrote
//! (`manifest-v1.borsh`, gzip) are not read.
//!
//! **Only the manifest is overwritten.** A blob's object name carries the digest
//! of its bytes (`c<digest>.<entry>`, see
//! [`remote_entry_name`](crate::engine::cache_codec::remote_entry_name)). So:
//! - two uploads of one revision never write different bytes to one object;
//! - whichever manifest is written last names only blobs of its own upload;
//! - a download whose bytes do not hash to the name is a miss.
//!
//! The digest differs between two builds of the same output, so nothing looks a
//! blob up by name across manifests. A local artifact is matched with the remote
//! entry that describes the same content ([`RemoteRevision::blob`]).
//!
//! A manifest an older heph uploaded names plain `<entry>` objects, which that
//! heph overwrites in place. Those are still read, unverified. Only `heph log`
//! needs that read: an older heph may have mirrored an entry here whose log is on
//! the remote only (`Engine::fetch_remote_log`). No build gets there: every key a
//! build asks for begins with the name of the current key format, and the key of
//! such an entry never does.
//!
//! **Streaming.** No blob is ever held whole in memory. Each blob moves through a
//! temp file. On upload, the engine copies the local blob into a temp file
//! (synchronous, on the blocking pool, see [`run_codec`]) and the set streams
//! that file to the backend with an object_store multipart upload. On download,
//! the set streams the backend object into a temp file and the engine copies it
//! into the local cache. The async path only touches `Send` temp files and
//! backend streams, so the synchronous (and partly non-`Send`) local-cache I/O
//! never crosses an `await`.
//!
//! **Background upload.** The engine pushes to the remote on a detached task,
//! tracked by the request's `bg_pending` counter (the same one sandbox cleanup
//! uses). The CLI/TUI stays open until every upload ends, but no target waits
//! for the upload.
//!
//! **Scale.** Hundreds of targets pull and push at once, and any unbounded queue
//! in that path can make the build look hung. Three bounds prevent it:
//! [`REVISION_BLOB_CONCURRENCY`] (blobs in flight per revision),
//! [`MAX_CONCURRENT_UPLOADS`] (background push tasks process-wide), and
//! [`CODEC_SLOTS`] (concurrent local-cache copies, off the runtime workers).
//!
//! Each cache also has a request limit ([`RemoteCacheDef::concurrency`]). Part
//! of it is reserved for metadata requests, and blob transfers can never use
//! that part (see [`META_SLOT_RESERVE`]). A blob stream holds a request slot for
//! its whole transfer, which takes seconds. A manifest read is a few hundred
//! bytes, but the build waits for it under the target's per-addr write lock, and
//! it is bounded by [`METADATA_TIMEOUT`]. With one shared budget, blob traffic
//! would starve the metadata that the build is blocked on.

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
/// Parallel transfers make a multi-output target fast, but each one costs
/// resources. A download holds an open temp file and a live response stream. An
/// upload holds one 10 MiB `object_store` multipart buffer (the writer is pinned
/// to one part in flight). Without a bound, many targets with thousands of
/// artifacts each would run the process out of file descriptors or memory.
/// Requests past this bound queue.
pub(crate) const REVISION_BLOB_CONCURRENCY: usize = 32;

/// Max background upload *tasks* in flight process-wide.
///
/// [`Engine::spawn_remote_upload`] detaches one task per newly-cached target, so
/// without a bound a wide build spawns hundreds at once. Each task holds a temp
/// copy of every one of its blobs until it ends. It also competes for the
/// per-cache request budget ([`RemoteCacheDef::concurrency`]) with the *pulls*
/// that blocked targets wait for. The cap bounds the temp disk use and leaves
/// room for those pulls. Each upload sends up to [`REVISION_BLOB_CONCURRENCY`]
/// blobs at once, so a small cap still saturates the network link.
const MAX_CONCURRENT_UPLOADS: usize = 16;

static UPLOAD_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_UPLOADS));

/// Time limit on one background push, queue wait included.
///
/// It is long so that a large revision over a slow link can finish. It exists
/// only so that a stuck push cannot hold the process open forever (see
/// [`Engine::spawn_remote_upload`]). An abandoned push costs only a remote cache
/// miss next time, because the revision is already local.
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
/// The minimum safe value follows from how long a live temp can go without a
/// write:
/// - On a push, [`UPLOAD_DEADLINE`] bounds the whole task, and the temp is
///   created inside that bound.
/// - A pull has no deadline, but a transfer that progresses keeps advancing the
///   temp's mtime. The backend's inactivity bound ends one that stalls (see
///   [`CacheBackend::get_to_file`]). A short gap follows, between the last byte
///   and the copy into the local cache.
///
/// An older file can only come from a run that was killed before it could drop its
/// [`TempBlob`].
///
/// The value is far above that minimum on purpose. Too *large* only delays the
/// cleanup: a file stays at most this long, however often heph crashes. Too
/// *small* deletes a live temp of a concurrent heph on the same home, and on a
/// pull that is a hard error, not a miss. A suspended laptop or a `SIGSTOP`ed
/// process also stops advancing mtime while its transfer is still live, and only a
/// wide margin covers that.
pub(crate) const TEMP_SWEEP_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// Permits for the synchronous local-cache I/O before or after every transfer.
/// Blobs are copied verbatim: nothing is compressed or decompressed here.
///
/// That work runs on the blocking pool (see [`run_codec`]). The cap is the core
/// count: enough to keep every core busy, and few enough to leave threads of the
/// pool for `tokio::fs`.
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
/// blocking I/O that takes from hundreds of milliseconds to seconds. With
/// hundreds of targets pulling and pushing at once, inline copies occupy every
/// worker thread. The runtime then stops polling *everything*: transfers in
/// flight, their inactivity deadlines, the TUI. The build looks hung although
/// nothing is deadlocked.
///
/// `hcore::blocking` has a concurrency bound, which a bare `spawn_blocking` does
/// not. `CODEC_SLOTS` caps this work at a lower number.
///
/// The closure is `Send`, but the values it builds need not be. The non-`Send`
/// local-cache reader or writer is created and dropped inside the closure and
/// never crosses an `await`.
async fn run_codec<F, R>(what: &'static str, f: F) -> anyhow::Result<R>
where
    F: FnOnce() -> anyhow::Result<R> + Send + 'static,
    R: Send + 'static,
{
    // Observe before queueing, so that "saturated" measures the wait and not the
    // moment a permit came free.
    let d = crate::engine::diag::global();
    let codec = d.limiter("codec");
    // Attaching is idempotent, so doing it on every call costs one atomic load
    // and needs no separate one-time hook.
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

/// Extension of every transient blob under `remote-tmp`, so that the sweep can
/// tell them from any other file in the directory.
const TEMP_BLOB_EXT: &str = "blob";

/// A transient file under `remote-tmp`, unlinked when dropped.
///
/// The operation that makes a temp file also consumes it, and no temp file is
/// ever renamed to a final path. So the guard always deletes, and the directory
/// may be on any filesystem. The archive of a scratch snapshot is one too
/// (`scratch_remote`): packed here and uploaded by path, or downloaded here
/// and unpacked from it.
///
/// A drop guard is necessary, because a `remove_file` at each `return` misses
/// most exits. The future can be dropped at any `await`: a sibling in the same
/// [`REVISION_BLOB_CONCURRENCY`] `buffered` stream failed, the request was
/// cancelled, or the background push was abandoned at [`UPLOAD_DEADLINE`]. A
/// [`run_codec`] closure still runs to its end on the blocking pool when nobody
/// waits for it, so an abandoned copy leaves a *complete* file. Only
/// [`sweep_abandoned_temps`] would delete a file that the guard misses, and only
/// after [`TEMP_SWEEP_AGE`].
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
        // Log a failed delete: the file stays on disk until the sweep, at least
        // `TEMP_SWEEP_AGE` later. `NotFound` is normal, because the path is
        // reserved before the file is created.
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
/// dropped (SIGKILL, panic-abort, power loss). Nothing else deletes those.
///
/// Every heph process on this home shares the temp dir, so the sweep takes only
/// files older than [`TEMP_SWEEP_AGE`]. Otherwise it would delete the live temps
/// of a concurrent run, and a pull whose temp disappears fails with an error, not
/// a miss. The sweep is best-effort: it never fails.
pub(crate) fn sweep_abandoned_temps(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    // "Now" comes from the directory's own filesystem, not the process clock.
    // The two can disagree (an NFS server that runs behind, a laptop resumed from
    // sleep), and then a *live* temp can look old. Deleting it makes that pull
    // fail with an error. With one clock on both sides, the skew cancels out.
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
        // A file with unreadable metadata or an mtime in the future is not
        // provably old, so keep it.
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
            // Any other error (a `.blob` directory, EPERM, an immutable flag) is
            // logged below, not counted as kept: only the sweep looks at these
            // files, so nothing else would report one that cannot be deleted.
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
/// Not [`std::time::SystemTime::now`], for the reason [`sweep_abandoned_temps`]
/// gives. The file does not have the extension [`TEMP_BLOB_EXT`], so a concurrent
/// sweep never deletes it. Two processes that race on it only overwrite each
/// other's timestamp, which is harmless.
fn sweep_clock(dir: &Path) -> Option<std::time::SystemTime> {
    let probe = dir.join(".sweep-clock");
    let now = std::fs::File::create(&probe)
        .and_then(|f| f.metadata()?.modified())
        .ok();
    drop(std::fs::remove_file(&probe));
    now
}

/// One cache entry from `caches:`: name, URI, permissions, and request cap.
///
/// It holds no secret. Credentials come from the target that `credential` names,
/// or from the environment: the backend's own variables, or this cache's
/// `HEPH_CACHE_<NAME>_*` variables. So `name` matters beyond diagnostics.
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
    /// take none (see [`StoreOptions`]).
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
    /// backend settings that is set, under its `.hephconfig` key. Core does not
    /// interpret them: the backend parses them and refuses a key it does not take.
    pub fn backend_options(&self) -> std::collections::BTreeMap<String, String> {
        let [endpoint, region] = BACKEND_OPTION_KEYS;
        [(endpoint, &self.endpoint), (region, &self.region)]
            .into_iter()
            .filter_map(|(key, value)| Some((key.to_owned(), value.clone()?)))
            .collect()
    }

    /// Coarse kind of core's own backend for the URI scheme: `http`, `file`,
    /// `memory`, or `other` for a scheme core does not serve (a plugin
    /// backend's kind is its declaration's `kind_label`; see
    /// [`Engine::remote_cache_kinds`]). It leaves out the bucket, host and path,
    /// so it holds no personal data and telemetry may report it.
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

/// Requests of a cache's budget ([`RemoteCacheDef::concurrency`]) that are
/// reserved for *metadata*: manifest reads and blob presence checks, including
/// the small downloads that replace a presence check
/// ([`Engine::download_as_proof`]).
///
/// A blob stream can never occupy a reserved slot. A blob download holds its slot
/// for the entire stream, from seconds to minutes. A manifest read is a few
/// hundred bytes, but the build waits for it under the target's per-addr
/// **write** lock, and it is bounded by [`METADATA_TIMEOUT`].
///
/// With one shared budget, a wide `//...` over a fully cached graph resolves
/// thousands of targets at once and blob streams fill every slot. Each queued
/// manifest read then waits out its whole 60s timeout *without ever reaching the
/// network*. Three of those in a row trip the breaker below, and the run stops
/// using a healthy cache. The build then rebuilds everything and looks hung.
///
/// This is a **minimum, not a maximum**: metadata may also use idle slots of the
/// shared pool (see [`ConfiguredCache::meta_op`]). Resolving a fully cached graph
/// is almost entirely manifest reads and presence checks, because a target whose
/// manifest is local but whose blobs are not still has to ask the remote. With
/// these 32 slots as a maximum, a budget of 256 would leave 224 unused.
const META_SLOT_RESERVE: usize = 32;

/// Split a cache's request budget into `(metadata reserve, shared pool)` slot
/// counts.
///
/// The reserve is [`META_SLOT_RESERVE`], or half the budget when that is smaller,
/// so a very small `concurrency` still leaves room for both classes.
///
/// The two sum to the budget, so no request ever waits on the store's own request
/// cap (`LimitStore`), where the two classes would compete again. That holds only
/// while **one slot means one store request**. At `object_store`'s default
/// concurrency, a multipart writer takes a store permit per part in flight, so one
/// blob slot becomes eight. `ObjStoreBackend`'s multipart writer therefore pins it
/// to one.
fn split_request_budget(concurrency: usize) -> (usize, usize) {
    let total = concurrency.max(2);
    let reserve = META_SLOT_RESERVE.min(total / 2).max(1);
    (reserve, (total - reserve).max(1))
}

/// After this many consecutive failures the breaker of a cache opens: heph skips
/// the cache, with no network call and no log line. Otherwise a cache that is down
/// or misconfigured would slow every target and flood the logs of a wide build.
const FAILURE_THRESHOLD: usize = 3;

/// How long the breaker stays open the first time it trips, doubling on each
/// consecutive trip up to [`BREAKER_COOLDOWN_MAX`].
///
/// The breaker only *pauses* the cache. If it opened for good, three transient
/// errors early in a long build would cost the remote cache for the whole run.
/// Every later target would rebuild and upload again, which costs far more than a
/// retry. With an exponential backoff, a cache that is really down costs only a
/// few probes per run, and one with a short outage comes back.
const BREAKER_COOLDOWN: Duration = Duration::from_secs(15);

/// Ceiling on the exponential breaker backoff.
const BREAKER_COOLDOWN_MAX: Duration = Duration::from_secs(5 * 60);

/// Monotonic base for the breaker's cooldown arithmetic. `tokio::time::Instant`
/// (not `std`) so `tokio::time::pause` can drive it in tests.
static PROCESS_START: LazyLock<tokio::time::Instant> = LazyLock::new(tokio::time::Instant::now);

fn elapsed_ms() -> u64 {
    u64::try_from(PROCESS_START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// The one-line warning for an auth failure that disables cache `cache`. It says
/// what failed and why, as briefly as the error allows, and what that costs. The
/// backend's [`auth_remedy`], when it has one, comes last, so that the command is
/// easy to copy.
///
/// The full cause chain is logged separately at debug. A refusal's reason is the
/// response body of the server (a token endpoint's multi-line JSON, an object
/// store's XML error document), which would fill the warning. When the warning
/// shows less than the whole chain, it says how to see the rest.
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
        // The backend wrote this text when it opened, and heph may have learned more secrets since.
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
/// `chain_message` gives each cause once and no backtrace. `{e:?}` would print
/// the full `Caused by:` list and a process backtrace. `scrubbed_line` cuts a long
/// response body. The whole chain goes to debug.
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
/// backend that takes one ([`Unsigned::Plugin`]). Its uploads would go out
/// unsigned ([`OpenRequest::credentialed`]), the store would refuse the first,
/// and the cache would be off for the rest of every run. So heph refuses it when
/// it builds the caches, before any target runs. The refusal is fatal, or leaves
/// the cache out with a warning, as [`MissingBackend`] says.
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

    /// The short warning for a cache that a lenient command leaves out. It has no
    /// remedy: the fatal message has it, and the commands that need the cache
    /// print that one.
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
/// [`auth_warning`] says about signing them. Computed once, when the cache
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

/// [`one_line`] of a text, scrubbed of the secrets this process holds: a store, a
/// backend or a login command may quote the credential it refuses. The scrub comes
/// before the cut, because half a secret would not be recognized. For callers that
/// have no request to say which secrets it knows.
pub(crate) fn scrubbed_line(text: &str) -> (String, bool) {
    one_line(&crate::engine::failure_record::scrub_live(text))
}

/// `e`'s whole cause chain, for a line at debug. `HEPH_LOG` can write that line to
/// a log that a person sends to others, so it is scrubbed like [`scrubbed_line`].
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
/// [`FailureKind::Auth`]: a 401/403, or a credential that could not be
/// obtained for a reason other than the network (an expired login, a revoked
/// key, an unreadable credential file).
///
/// Unlike every other failure, this one lasts for the whole run, because the user
/// has to log in again. So the breaker does not back off and probe again: the
/// first auth failure disables the cache for the rest of the run.
pub(crate) fn is_auth_failure(e: &anyhow::Error) -> bool {
    BackendFailure::kind_of(e) == FailureKind::Auth
}

/// Per-cache failure tracking. The first error for a cache is logged, and every
/// later error is suppressed. After [`FAILURE_THRESHOLD`] consecutive failures the
/// cache is paused for a cooldown that grows with each trip. A success resets the
/// count of consecutive failures *and* the cooldown.
///
/// The first [auth failure](is_auth_failure) disables the cache for the rest of
/// the run, and no later success enables it again.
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
    /// when it is refused. Set only for a credential with a known way to renew it
    /// (a CLI login), because a guess would mislead the user. Shared with a plugin
    /// backend, which learns it when it opens, on the cache's first operation.
    remedy: Arc<std::sync::OnceLock<String>>,
    health: CacheHealth,
    /// Metadata-only permits. No blob transfer may take one, so a manifest read
    /// never waits here behind a blob stream.
    meta_reserve: Semaphore,
    /// The rest of the budget. Blob transfers take slots only from here. Metadata
    /// tries here first, so that it can use slots no transfer needs.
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

    /// Run one metadata request (manifest read or write, revision listing, blob
    /// presence) under the cache's metadata reserve and a hard
    /// [`METADATA_TIMEOUT`].
    ///
    /// The slot is taken **before** the clock starts, because the timeout bounds
    /// the request and not the wait in the queue. If it counted the wait, a busy
    /// cache would look like a failing one: three timeouts trip the breaker, and
    /// the run loses its cache. The slot order below keeps the wait short.
    ///
    /// The shared pool comes first, and the reserve is only a fallback:
    ///
    /// - `try_acquire` on the shared pool, never `acquire`, so a metadata request
    ///   never *waits* behind a blob stream. A success uses a slot that was idle.
    ///   So a run with mostly metadata can use the whole budget, not only
    ///   [`META_SLOT_RESERVE`] of it.
    /// - When the shared pool is full, wait on the metadata reserve. No blob
    ///   transfer can hold a slot there, so only short metadata requests are ahead.
    ///   The opposite order would use up the reserve first and leave later
    ///   metadata waiting on the shared pool, behind multi-GiB transfers.
    ///
    /// object_store's own time budget (`retry_config`) is too long here: it is
    /// sized for resuming multi-GiB blobs. With it alone, a stuck metadata request
    /// would block the target, and everything that waits on it, for minutes.
    async fn meta_op<T, F>(&self, what: &str, fut: F) -> anyhow::Result<T>
    where
        F: Future<Output = anyhow::Result<T>>,
    {
        let _slot = match self.shared_slots.try_acquire() {
            Ok(slot) => slot,
            Err(_) => {
                // The shared pool is full, so this request queues on the reserve.
                // Report the reserve: metadata never *waits* on `shared_slots`,
                // so a gauge there would not show that metadata is starved.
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

    /// A slot from the shared pool of the request budget, for a transfer of the
    /// object `id`, held for as long as its bytes move. Reported to the
    /// saturation watchdog before queueing (see [`observe_transfer_slots`]).
    ///
    /// Transfers stay out of the metadata reserve. Otherwise a wide pull would
    /// starve the manifest reads and presence checks that decide every other
    /// target's hit (see [`META_SLOT_RESERVE`]).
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
        // A cache that is not enabled yet is skipped, which is not an error:
        // nothing here reaches `note_err`, so it never counts toward the breaker.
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

    /// A successful op clears the count of consecutive failures and closes the
    /// breaker. The cache has recovered, so the next outage starts its backoff
    /// from the shortest cooldown.
    fn note_ok(&self) {
        self.health.consecutive_failures.store(0, Ordering::Relaxed);
        self.health.disabled_until_ms.store(0, Ordering::Relaxed);
        self.health.cooldown_ms.store(0, Ordering::Relaxed);
    }

    /// Record a failed op: warn exactly once per cache, suppress the rest, and
    /// trip the breaker after [`FAILURE_THRESHOLD`] consecutive failures. An
    /// [auth failure](is_auth_failure) disables the cache at once.
    fn note_err(&self, op: &str, e: &anyhow::Error) {
        // An operation the cache's credential made it skip says nothing about
        // the cache: it is counted on the credential's cell, never here.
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
            // cache that keeps failing is probed less and less often, and a short
            // outage costs one short pause.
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
            // Reset the count, so a cache that still fails after the cooldown trips
            // the breaker again only after another `FAILURE_THRESHOLD` failures.
            self.health.consecutive_failures.store(0, Ordering::Relaxed);
            warn!(
                cache = %self.def.name,
                "remote cache paused for {:?} after {n} consecutive failures",
                Duration::from_millis(cooldown),
            );
        }
    }

    /// Probe round-trip latency. One warmup call comes first and is not measured,
    /// because it pays for the connection and TLS setup. The result is the median
    /// of [`LATENCY_SAMPLES`] consecutive calls, so one slow call does not change
    /// it. A probe that fails ends the whole measurement with its error.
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
    /// `read_order` is initialized once, and *every* target's first remote read
    /// waits for it while it holds its per-addr write lock. With only the
    /// backend's own budget, a probe of a hung endpoint makes 20 retries over 30
    /// minutes, and the whole build waits. A timeout only sorts that cache last
    /// (or, from `measure_latency`, reports it unreachable).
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

/// Object key probed to measure cache latency. It need not exist: only the
/// round-trip to the backend is measured.
const LATENCY_PROBE_KEY: &str = "__heph_latency_probe__";

/// Measured (non-warmup) latency calls per cache. Odd so the median is a single
/// sample, not an average of two.
const LATENCY_SAMPLES: usize = 3;

/// Hard cap on one latency probe. A probe is a `HEAD` of a key that never
/// exists, which takes less than a second on a healthy cache. So this bound is
/// reached only on an endpoint that is stuck.
const LATENCY_PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Hard cap on one metadata request: manifest read or write, revision listing,
/// blob presence check (a listing, or a download of at most
/// [`DOWNLOAD_AS_PROOF_MAX_BYTES`]).
///
/// All of them move few bytes, so one that has not answered in a minute is stuck,
/// not slow. Every one of them happens under a target's per-addr lock. The
/// backend's own budget (`retry_config`) is sized for resuming multi-GiB blobs.
/// With it alone, one stuck request would block that target, and everything that
/// waits on it, for minutes.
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

/// The remote cache's own manifest, distinct from the local [`Manifest`] so that
/// the two formats can change separately. Both caches store the same blob bytes:
/// each entry's [`encoding`](RemoteManifestArtifact::encoding) is the local
/// blob's, and upload and download copy blobs verbatim (see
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
    /// Decoded byte size: what the artifact unpacks to.
    pub size: u64,
    pub r#type: ManifestArtifactType,
    pub content_type: ManifestArtifactContentType,
    /// How this artifact's object is stored on the remote: the local blob's
    /// encoding (`None` or `Zstd`), since the remote stores it verbatim.
    pub encoding: ManifestArtifactEncoding,
}

/// Remote manifest format version, independent of the local manifest's.
/// Informational, like the local one: the object name ([`REMOTE_MANIFEST`]) is
/// what keeps an older heph from reading it.
const REMOTE_MANIFEST_VERSION: &str = "2.0.0";

/// The object name of a revision's manifest on the remote. Its own constant, not
/// the local [`MANIFEST_CURRENT`]: the local manifest is at v3 (host paths, v3
/// blob names) and the remote format is still v2. So an older heph and this one
/// read and write the remote manifest under the same key. Both read a blob under
/// whatever name the manifest gives it (see [`remote_entry_name`]), so a digest
/// in the name needs no new version.
pub(crate) const REMOTE_MANIFEST: &str = "manifest-v2.borsh";

/// Whether the local artifact `a` and the remote one `b` are the same content:
/// everything the two manifests say about it, except how each names the blob.
///
/// The hashout must match too. With the names alone, an entry that another run of
/// the same inputs uploaded would pass for this one's.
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

/// A revision *located* on one remote cache. It is enough to decide a remote hit.
///
/// Holds no blob bytes. The manifest names the revision's artifacts and records
/// each one's `hashout`, enough to answer "already built" and to feed a
/// dependent's `hashin`. It also records each one's
/// [`encoding`](RemoteManifestArtifact::encoding) on the remote, so single blobs
/// can be pulled later, on demand, from the same cache.
pub(crate) struct RemoteRevision {
    /// The cache that served the manifest. Every blob of this revision is pulled
    /// from it, so a revision never mixes blobs of two caches.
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
    /// Any other name is matched by content ([`same_artifact`]), never by name. A
    /// local manifest and a remote one for the same `(addr, hashin)` can describe
    /// different runs, when another machine rebuilt the target and uploaded over
    /// the entry this machine mirrored. Matched by name, the blobs of that run
    /// would be stored here and served with the hashouts of the local manifest.
    /// Likewise, a `manifest-v1.borsh` that an older heph mirrored names bare
    /// blobs which the remote does not have. In both cases the caller rebuilds.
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
/// Each read has the bounds of the matching artifact read: a listing or a `.meta`
/// read those of a metadata request, a snapshot those of a blob. Scratch and
/// artifact reads share the cache's breaker, so failures of either pause the
/// cache for both.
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

    /// A small object, whole: a snapshot's `.meta`. `None` when it is absent.
    ///
    /// Open and body share one [`METADATA_TIMEOUT`]: the object is a few
    /// hundred bytes, so a body that takes longer is a stuck connection, not a
    /// large transfer.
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
    /// It goes to a file because a snapshot is a whole compressed cache: held in
    /// memory, it would make the peak RSS of a pull the size of the cache.
    ///
    /// It is read like a blob ([`get_to_file_checked`]) and holds a slot of the
    /// shared pool for the whole transfer. The host's stall watchdog fails it once
    /// `dest` stops growing, so a large snapshot on a slow link is safe.
    ///
    /// If `dest` cannot be created, this fails before the remote is asked, and
    /// does not count as a failure of the cache.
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
    /// Each read checks again, because a head walk makes several in a row: for
    /// each scope, a list and a `.meta` per entry. When the breaker trips partway,
    /// the remaining requests must not each cost a timeout.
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

/// The ordered set of remote caches. Empty when no `caches:` are configured, and
/// then every method is a cheap no-op.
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
        // Two names can give one namespace: `a-b` and `a_b` both become
        // `HEPH_CACHE_A_B_`. That is always a config mistake. Without this check
        // a cache would sign with another cache's credentials and nobody would
        // know, so both names are reported in an error.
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
                            // A plugin does not read the process environment
                            // itself. The host passes all of it, so the
                            // variables a backend reads work without core
                            // knowing their names.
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
                // plugin's to provide.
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
            // Core would read an `https://` host of a plugin's store unsigned.
            // Refuse it, and name the URI to write for that plugin instead.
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

    /// Readable caches, fastest-first.
    ///
    /// For the scratch lineage, which has its own key namespace (`scratch/v1/…`).
    /// It cannot use the revision and manifest methods, because a scratch is keyed
    /// by a declaration and a branch, not by an address and an input hash.
    ///
    /// Every read through a [`ScratchSource`] takes the same breaker, metadata
    /// bound and request budget as an artifact read. The bare backend would go
    /// around all three. Then a cache that already tripped the breaker would still
    /// hold a scratch prepare, and the slot lock under it, for as long as
    /// object_store retries.
    pub async fn scratch_sources(&self) -> Vec<ScratchSource<'_>> {
        let order = self.read_order().await;
        order
            .iter()
            .filter_map(|&i| self.caches.get(i))
            .filter(|c| !c.broken())
            .map(|cache| ScratchSource { cache })
            .collect()
    }

    /// Writable caches, as `(name, backend)`, for the scratch lineage like
    /// [`scratch_sources`](Self::scratch_sources). A cache whose credential has not
    /// enabled it yet is left out without a message. So a caller outside a target's
    /// run fetches the credentials first, with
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
    /// names none (or no such cache). What `heph auth explain` reports.
    pub fn credential_state(&self, cache: &str) -> Option<CacheCredentialState> {
        self.caches
            .iter()
            .find(|c| c.def.name == cache)
            .and_then(|c| c.credential.as_ref())
            .map(|cell| cell.state())
    }

    /// Every configured cache that names `credential`, in config order, with
    /// where it stands in this engine. What `heph auth explain` lists.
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
    /// `None` for a cache that names no credential. Used by the end-of-run
    /// summary.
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

    /// Whether any cache is readable. If none is, heph skips the read path.
    pub(crate) fn has_readable(&self) -> bool {
        self.caches.iter().any(|c| c.def.read)
    }

    /// Object key for a cached blob: the target address as a path, so that a
    /// bucket has the layout of the source tree. `//pkg/path:name@v=x` with
    /// `hashin` `abc` and object `manifest-v2.borsh` becomes
    /// `pkg/path/name@v=x/abc/manifest-v2.borsh`, with its blobs beside it.
    ///
    /// Two distinct addresses always give distinct key prefixes, so two targets
    /// with the same `hashin` never share an object. For that, [`key_segment`]
    /// keeps a segment verbatim only when it is safe, and otherwise appends a hash
    /// of the original.
    fn key(addr: &Addr, hashin: &str, name: &str) -> String {
        let mut key = Self::revision_prefix(addr, hashin);
        key.push('/');
        key.push_str(&key_segment(name));
        key
    }

    /// Key prefix shared by every object of one revision: [`Self::key`] without
    /// the artifact segment. One `list_names` of this prefix lists the whole
    /// revision, so a presence check needs no request per artifact.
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
    /// Used by `heph tool cache measure-latency`. It also saves the resulting read
    /// order, so that later runs skip the probe.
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

        // Save the read order (readable caches, fastest first) so that the next run
        // does not probe again.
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
                        // A failed probe counts toward the breaker like any other
                        // failure, and sorts the cache last.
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

    /// Read a small object (the manifest) fully into memory. Blobs never take this
    /// path.
    ///
    /// A timeout is an ordinary error, which the caller treats as "this cache did
    /// not serve it". So the target goes on to the next cache instead of waiting for
    /// a stuck one. See [`ConfiguredCache::meta_op`] for the order of slot and
    /// timeout.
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
    /// failing cache logs a warning and does not fail the build. Returns whether
    /// every writable cache has the revision.
    pub(crate) async fn put_revision(
        &self,
        addr: &Addr,
        hashin: &str,
        manifest_bytes: &[u8],
        blobs: &[(String, PathBuf)],
    ) -> bool {
        let writers = self.caches.iter().filter(|c| self.writes_to(c));
        let per_cache = writers.map(|cache| async move {
            if cache.broken() {
                return false;
            }
            // Collected into a `Vec`, not passed on as a lazy `Map`: with a closure
            // that returns an async block, `stream::iter` makes rustc demand a
            // higher-ranked `FnOnce` impl that it cannot prove.
            let blob_puts: Vec<_> = blobs
                .iter()
                .map(|(name, path)| {
                    let key = Self::key(addr, hashin, name);
                    async move {
                        // An upload must never hold a slot that a metadata read
                        // needs. The backend bounds a stalled write itself, and
                        // `UPLOAD_DEADLINE` bounds the push as a whole.
                        let _slot = cache.bulk_slot(&key).await?;
                        cache
                            .backend
                            .put_from_file(&key, path)
                            .await
                            .with_context(|| format!("upload remote object {key}"))
                    }
                })
                .collect();
            // Bounded, because each put in flight holds a multipart buffer, and a
            // revision can have thousands of artifacts. Unordered, so a slow blob
            // does not keep the next one from a free slot. The first error drops
            // the stream and abandons the other puts: without all its blobs, the
            // revision is of no use on this cache.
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
    /// holds its manifest. It transfers **the manifest only, no blob**.
    ///
    /// The manifest carries every artifact's `hashout`, so a dependent's
    /// `hashin` can be computed without any output byte.
    /// [`Engine::probe_remote_revision`] proves that the blobs can still be served.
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
        // v2 only. A v1 entry (written gzip by an older heph) is not read. A
        // fallback would save one rebuild per target on upgrade, but cost a second
        // round trip on every miss, which is most lookups of a cold build.
        let manifest_key = Self::key(addr, hashin, REMOTE_MANIFEST);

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
        // A manifest is read under the key of its target and hashin. If it names
        // another target or hashin, the backend answered for another entry. Never
        // trust it: it is a miss, and counts as a failure of the cache.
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

    /// Record `e` as a failure of the cache `rev` was located on.
    fn note_err(&self, rev: &RemoteRevision, op: &str, e: &anyhow::Error) {
        if let Some(cache) = self.caches.get(rev.cache_idx) {
            cache.note_err(op, e);
        }
    }

    /// The configured name of the cache `rev` was located on.
    pub(crate) fn cache_name(&self, rev: &RemoteRevision) -> Option<&str> {
        self.caches.get(rev.cache_idx).map(|c| c.def.name.as_str())
    }

    /// Whether `rev`'s cache still holds every one of `blobs`. Transfers no blob
    /// bytes.
    ///
    /// The hit is decided from the manifest, but its blobs are separate objects
    /// that a bucket lifecycle rule can delete on their own. So the manifest alone
    /// does not prove that the revision can be served. With this check, a revision
    /// that lost blobs is an ordinary cache miss and the target executes. Without
    /// it, a later read would fail, after the engine decided "already built".
    ///
    /// Any error (or cancellation) answers `false`: unproven presence must never
    /// be reported as a hit.
    ///
    /// **One request, not one per blob.** A revision is exactly one key prefix
    /// (see [`Self::revision_prefix`]), so a single listing answers for every
    /// artifact. A `HEAD` per artifact would cost `outputs × targets` metadata
    /// requests. On a graph of thousands of targets that is tens of thousands of
    /// round trips, each under a per-addr lock, which is enough to make a healthy
    /// cache look broken.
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
    /// served its manifest into a temp file under `dest_dir`, as stored. The
    /// engine checks it and copies it verbatim into the local cache (see
    /// [`Engine::pull_remote_blobs`]).
    ///
    /// `Ok(None)` means "this cache cannot serve the blob": it does not have the
    /// object, the transfer failed (already noted on the cache), or the request was
    /// cancelled. A failure to create the local temp file is fatal and propagates.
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
        // Held for the whole stream.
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
        // Two results, one inside the other. An error of the inner one comes from
        // the local side and is fatal. An error of the outer one comes from the
        // request: it is a miss, and counts as a failure of the cache.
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
        // `TempBlob`'s drop deletes the partial file on every early exit below, and
        // when the caller drops this future.
        let temp = TempBlob::new(dest_dir);
        // Created here, so that a temp dir that cannot take the file is a fatal
        // local error, not a miss that counts as a failure of the cache. The
        // backend truncates and fills the file.
        create_dest(temp.path())
            .await
            .with_context(|| format!("create temp for remote blob {name}"))?;
        // Race the transfer against cancellation. Without this, a Ctrl-C has no
        // effect until the transfer ends, and on a stuck connection the cancelled
        // run hangs. Without a cancel, the watchdog in `get_to_file_checked` ends
        // a transfer that stalls.
        let fetched = tokio::select! {
            biased;
            () = ctoken.cancelled() => return Ok(None),
            r = get_to_file_checked(cache.backend.as_ref(), &key, temp.path()) => r,
        };
        match fetched {
            Ok(Some(_)) => {}
            // The manifest names a blob that the cache does not have.
            Ok(None) => return Ok(None),
            Err(e) => {
                // An error from the cache is a miss, not a build failure.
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

/// Report the free slots of the shared pool, which blob transfers use, to the
/// saturation watchdog ([`Limiter`]).
///
/// Call it *before* the `acquire`, so that a full pool shows as zero and not as
/// the one slot this caller is about to take.
///
/// [`Limiter`]: crate::engine::diag::Limiter
fn observe_transfer_slots(cache: &ConfiguredCache) {
    let d = crate::engine::diag::global();
    d.limiter("remote-cache-transfer")
        .observe(cache.shared_slots.available_permits(), d.now_ms());
}

/// The body of [`RemoteCacheSet::read_small`] and [`ScratchSource::read_small`],
/// without a time limit: they wrap it in the timeout as a single future. It counts
/// the bytes read for every backend, as [`watch_growth`] does for a download.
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

/// Copy `reader` verbatim into a new file at `dest`. Returns the digest of the
/// bytes copied.
fn copy_to_file(mut reader: impl std::io::Read, dest: &Path) -> anyhow::Result<blake3::Hash> {
    let file =
        std::fs::File::create(dest).with_context(|| format!("create temp {}", dest.display()))?;
    let mut file = DigestWriter::new(file);
    std::io::copy(&mut reader, &mut file).context("copy")?;
    Ok(file.digest())
}

/// Copy the file at `src` verbatim into `writer`. Returns the number of bytes
/// and their digest.
fn copy_file_to(src: &Path, writer: impl std::io::Write) -> anyhow::Result<(u64, blake3::Hash)> {
    let mut file =
        std::fs::File::open(src).with_context(|| format!("open temp {}", src.display()))?;
    let mut writer = DigestWriter::new(writer);
    let copied = std::io::copy(&mut file, &mut writer).context("copy")?;
    Ok((copied, writer.digest()))
}

/// How long a download may go without its file growing before the host fails
/// it. A backend writes bytes as they arrive (the `CacheBackend` contract), so
/// a file that stops growing is a transfer that never opened, or one that is
/// stuck.
const DOWNLOAD_STALL_TIMEOUT: Duration = Duration::from_secs(60);

/// How often the watchdog stats the file.
const DOWNLOAD_STALL_POLL: Duration = Duration::from_secs(5);

/// What the host refuses in a backend's answer, or in its own request to the
/// backend. Every refusal is a miss and counts as a failure of the cache, like any
/// backend failure. The entry is not trusted, and nothing of it reaches the local
/// cache.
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

/// Create (or truncate) the file a download is written to, and refuse a relative
/// path. Callers do this before they ask the backend, so a local error does not
/// count as a failure of the cache.
async fn create_dest(dest: &Path) -> anyhow::Result<()> {
    if !dest.is_absolute() {
        return Err(SeamRefusal::RelativeDest(dest.to_path_buf()).into());
    }
    tokio::fs::File::create(dest)
        .await
        .with_context(|| format!("create {}", dest.display()))?;
    Ok(())
}

/// [`CacheBackend::get_to_file`] with the host's side of the contract:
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
/// It gives `counted` the bytes of each growth it sees, and the rest at the end.
/// So the bytes of a download are counted for every backend. A plugin's transfer
/// runs in the plugin, where the host cannot count.
///
/// The stat is synchronous on purpose: it is one syscall every few seconds, and
/// the poll stays deterministic under a paused test clock.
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

/// Stable hash of the definition set (order-independent). It invalidates the
/// persisted latency order when caches are added, removed, or changed. A new
/// `endpoint` or `region` counts, because the cache then talks to another host.
/// `concurrency` is left out: it does not change which caches exist or how fast
/// they are, so a new value must not force a new measurement.
///
/// `credential` is included: the persisted order holds only caches without a
/// credential, so a cache that loses its credential has never been measured and
/// must not be appended to a stale order. It is hashed only when set, so that
/// an order saved by a heph without cache credentials stays valid.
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
/// Object stores cap the whole key (some at 1024 bytes), and a longer segment is
/// not readable anyway.
const KEY_SEGMENT_MAX: usize = 96;

/// Marker separating the readable part of a rewritten segment from its hash.
/// A segment containing it is never kept verbatim, so the *last* occurrence in
/// an emitted segment is always the marker. So two different segments never give
/// the same result.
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

/// Render one path component readable but unambiguous. A plain segment stays
/// unchanged. Any other has its unsafe characters replaced, is truncated, and
/// carries a hash of the *original*, so that two distinct inputs never give the
/// same segment.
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
    /// cleanup uses) counts the task while it runs. The CLI/TUI stays open until
    /// the upload ends, but no target waits for it. The events
    /// `RemoteCacheWrite{Start,End}` around the upload make a long push visible in
    /// the TUI's slow-target breakdown.
    ///
    /// The task takes its own read lock on the revision while it reads it, and
    /// releases it before it drops the request. The build's read lasts only as
    /// long as the build's artifacts, which can be gone before the push starts.
    ///
    /// **The task must always finish.** Both exit paths wait until `bg_pending` is
    /// zero (`tui/backend/ci.rs`, `tui/backend/interactive.rs`). They have no
    /// timeout, and the CI backend has no `q` key to leave early. So with a push
    /// that never returns, `heph` never exits. Two things end the task early: the
    /// request's cancellation token, and [`UPLOAD_DEADLINE`].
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
        // Count before spawning, so that shutdown never reads zero before the task
        // starts. The guard below subtracts it once the upload finishes (or the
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
            // Queue for one of the `MAX_CONCURRENT_UPLOADS` slots, *after* the start
            // event, so that a push which waits its turn also shows as an `↑` op.
            // The semaphore is a static and is never closed. If it were, the push
            // would be skipped, because an upload must never fail the build.
            //
            // The queue wait and the upload together race cancellation and a
            // deadline, so this task cannot keep the process alive forever.
            let ctoken = rs.ctoken().clone_arc();
            let push = async {
                // The target's lookup may have skipped a cache because the walk
                // over its credential's closure was still running. This waits for
                // the walk, and fetches the credential unless the target is in
                // that closure. It comes before the slot and the read lock, so
                // the wait holds nothing.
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
                // The upload holds its own read lock on the revision while it
                // reads the manifest and blobs. The build's read lives only as
                // long as the build's artifacts, and without a read lock a `clean`
                // in another process could delete the bytes during the push. A
                // rebuild cannot replace them, because it gives its blobs new
                // names. The lock comes after the slot, so a queued push blocks no
                // delete. Only a delete of this revision can make it wait.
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

            // Drop the request before `_dec` lowers the counter. This task outlives
            // the app future, so it can be the last owner of the
            // `RequestStateData`. Dropping that submits the request's deferred
            // cache-history trims (`RequestState::defer_trim`). If `_dec` went
            // first, the counter could read zero and the process could exit before
            // those trims are enqueued.
            drop(rs);
        });
    }

    /// The directory for the temp files of transfers, inside the cache directory.
    /// The first call creates it and starts the sweep of files that an earlier run
    /// abandoned.
    ///
    /// Always get the path from here, so that the directory exists. The sweep runs
    /// once per engine, not per transfer: it is a `read_dir` plus a `stat` per
    /// entry, and every upload and every pull calls this. With a hundred thousand
    /// targets, a sweep each time would cost far more than the files it deletes.
    ///
    /// The sweep is *detached*, so the first transfer does not wait for it, which
    /// matters most when many files are left. Nothing depends on its end, because
    /// it only deletes files that this process never reads. Both the sweep and the
    /// `create_dir_all` run on the blocking pool.
    pub(crate) async fn remote_tmp_dir(&self) -> anyhow::Result<&Path> {
        let dir = self
            .remote_tmp_ready
            .get_or_try_init(|| {
                let dir = self.home.join("cache").join("remote-tmp");
                async move {
                    let dir = hcore::blocking::run(move || {
                        std::fs::create_dir_all(&dir)
                            .with_context(|| format!("create remote temp dir {}", dir.display()))?;
                        // Absolute, because a download's destination must be: a
                        // backend does not share the host's working directory.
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
    /// local manifest and blobs, copies each blob as stored into a temp file, and
    /// streams them up. Best-effort: it never fails the build.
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
        // Read the manifest off the runtime worker, not with the synchronous
        // `read_manifest`. This task starts as soon as `cache_locally` returns, so
        // the manifest is only *queued* to the sqlite writer, and `reader` blocks
        // until that commit. Up to `MAX_CONCURRENT_UPLOADS` of these run at once,
        // which would block that many runtime workers and stall the reactor.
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
        // has them, so it is never uploaded. The run already fails a target that
        // declares paths with `cache.remote` on. This check refuses an entry that
        // reached here anyway, whatever `cache.remote` says.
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

        // Copy every blob, as stored, to a temp file. This is synchronous local
        // I/O, so `run_codec` runs it off the runtime workers, and the non-`Send`
        // local reader stays on that thread and never crosses an await. The local
        // cache already chose each blob's encoding when it wrote it (see
        // `cache_codec`). The remote takes the stored bytes verbatim, and its
        // manifest records the local encoding. The copy also hashes the bytes, for
        // the blob's remote name.
        //
        // One `run_codec` **per artifact**, not one for the whole revision. A
        // single closure would copy the artifacts one after another and hold one
        // [`CODEC_SLOTS`] permit the whole time, while a download that a target
        // waits for queues behind it.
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
                        // Guarded before the file exists. This closure runs to its
                        // end on the blocking pool even when the future that
                        // waits for it is gone. The `TempBlob` it returns is then
                        // dropped, which deletes the file.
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
        // Bounded, so that a revision with thousands of artifacts does not open a
        // temp file for each at once. `CODEC_SLOTS` bounds the copies that run.
        // Unordered, so that a slow copy does not hold others back, then sorted
        // back into manifest order.
        let mut prepared: Vec<(usize, String, TempBlob)> = stream::iter(copies)
            .buffer_unordered(REVISION_BLOB_CONCURRENCY)
            .try_collect()
            .await?;
        prepared.sort_unstable_by_key(|(i, ..)| *i);

        // The remote manifest has the artifacts of the local one, in its order. Each
        // keeps the encoding of its stored blob and gets its remote name.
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

        // `prepared` owns every `TempBlob`, so the copies are deleted here, on each
        // `?` above, and when `UPLOAD_DEADLINE` ends the push in `put_revision`.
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
    /// groups the target's callers may ask for. Their blobs, plus support files
    /// but never logs (see [`Engine::needed_artifacts`]), are proven obtainable
    /// before the hit is accepted. So a revision whose blobs the remote has
    /// expired is a miss, and the target executes, instead of a failure in the
    /// middle of a later read. The proof is one of two:
    ///
    /// - **A listing** ([`RemoteCacheSet::blobs_exist`]): no output blob is
    ///   downloaded.
    /// - **The download itself** ([`Self::download_as_proof`]), when the caller
    ///   this resolution runs for is about to read every one of them (`reads`,
    ///   the groups it asked for) and they are few and small
    ///   ([`DOWNLOAD_AS_PROOF_MAX_BYTES`]). A listing would only add a round trip
    ///   before the GETs, which give the same answer.
    ///
    /// `reads` picks the proof. The two can disagree (a blob that lists and
    /// cannot be read), so `reads` can turn a hit into a miss. Either answer is
    /// one whole revision, shared by every caller, and `reads` reaches no hash.
    ///
    /// Returns the mirrored local manifest plus the located
    /// [`RemoteRevision`], which callers keep to pull their own outputs on demand
    /// via [`Self::pull_remote_blobs`].
    ///
    /// Must be called under the target's gateway: it writes the manifest into
    /// the local cache, and the gateway excludes GC and other writers.
    ///
    /// The mirrored manifest may name blobs that are not local yet: it records
    /// the revision's identity and hashouts, not which blobs are local. Every
    /// read path first downloads what it needs (see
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

        // The write finishes before the caller releases the gateway. A write still
        // queued then could replace the manifest of a later rebuild.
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
    /// Only a blob with a digest name can already be there: any other name has
    /// this mirror's own fresh generation. Such a blob exists because an earlier
    /// mirror was interrupted, or because a newer heph's manifest names it. An
    /// older heph stores such a blob without checking it, hence the check here.
    ///
    /// This never deletes a blob, because another process may be reading it. A
    /// revision whose name holds the wrong bytes can only be a miss, and the
    /// build that follows uses its own names.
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
        // One blocking job for all blobs: a wide revision is many lookups.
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
    /// When one blob is refused or fails to store, the others can stay in the
    /// local cache. A store still queued when this future is dropped can finish
    /// later. Neither is undone. Each blob is under a name that stands for its
    /// bytes, so it is never served for others, and another process may be
    /// reading a digest name. Deleting the revision lists its every entry, so it
    /// deletes these blobs too.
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
    /// Nothing else is transferred: a lazy read downloads here, so this must stay
    /// limited to the blobs the caller asked for.
    ///
    /// Runs under the per-addr riding **read** lock. That lock excludes GC's
    /// `try_write_revision`, so GC cannot delete the revision during the pull.
    /// The caller runs one pull per blob at a time, so two output groups that
    /// need the same support file transfer it once.
    ///
    /// `Ok(false)` when the remote could not serve one of them: the object was
    /// evicted between the presence check and the read, its transfer failed, or
    /// its bytes are not the ones its name and its manifest entry describe. That
    /// is **not** an error: the caller executes the target, as it does on any
    /// cache miss. Only fatal failures (local temp/codec I/O) and cancellation
    /// propagate as `Err`.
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

        // At most `REVISION_BLOB_CONCURRENCY` pulls at once: a target whose caller
        // asks for many output groups must not open every stream at once.
        // Unordered, so one slow blob does not keep the next from a free slot.
        // Collected into a `Vec` first, for the reason given in `put_revision`.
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
    /// could not serve it (see [`Self::pull_remote_blobs`]).
    ///
    /// The copy closure owns the [`TempBlob`]. Once [`run_codec`] has queued the
    /// job, the job runs whatever the caller does. A guard held here could
    /// unlink the temp file before the copy reads it, and a served blob would
    /// become a read failure. The local-cache writer commits only on success, so
    /// such a copy would publish no truncated blob.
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
            // failed (already noted on the cache). Either is a miss.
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
    /// check refuses it, which counts as a failure of the cache. The copy runs
    /// to its end once queued, whatever the caller does.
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
        // The blob's decoded size must be the manifest entry's, checked before
        // anything is committed. The size of a zstd blob comes from its seek
        // table, without decoding it. The size of a raw blob is counted during
        // the copy. On a mismatch, the writer is dropped uncommitted.
        //
        // The writer is also dropped when the bytes do not hash to the digest in
        // the blob's remote name. A plain name (an older heph's) has no digest.
        // That heph overwrites the object in place, and only the size check can
        // detect that the object was rewritten.
        //
        // The outer error is a local failure and is fatal. The inner error is a
        // refusal: a miss that counts as a failure of the cache.
        let checked = run_codec(
            "download copy",
            move || -> anyhow::Result<Result<(), anyhow::Error>> {
                // `temp` is captured by value, so its file is unlinked when this
                // closure ends. That also holds for a closure dropped before the
                // pool ran it, because the caller went away.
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

/// The most blobs that [`Engine::probe_remote_revision`] downloads as proof. The
/// download saves one listing however many blobs there are, but the wait is that
/// of the slowest blob.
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
/// same artifacts and encodings, because a download stores the remote bytes
/// verbatim. Each artifact has its local v3 name ([`local_entry_name_of_remote`]).
/// Plain remote names share one fresh generation, so two calls name them
/// differently. The result is the manifest to mirror, not one to compare with.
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

    /// The error for a cache that cannot be built names the cache, and holds
    /// none of the login or the query of its URI. The cases include a URI of a
    /// scheme that core opens itself, and one whose text before `://` is a login
    /// and not a scheme.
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
    /// debug output. A URI with nothing to hide is shown as it was written.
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

    /// Each cache reads credentials from a namespace derived from its name. The
    /// derivation replaces every character that a shell variable name cannot
    /// hold, so two names can give one namespace. If position decided between
    /// them, one cache would silently sign with the other's credentials. The
    /// error names both caches instead.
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

        RemoteCacheSet::new(
            &[
                def("build-cache", "memory:///a", true, true),
                def("other", "memory:///b", true, true),
            ],
            dir.path().to_path_buf(),
        )
        .expect("distinct namespaces");
    }

    /// A token that is never cancelled, for tests that do not test cancellation.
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

    /// The saturation watchdog reports a full shared pool as
    /// `remote-cache-transfer`. Without this, a wide pull or push that takes
    /// every slot looks like a build that stopped for no reason.
    #[tokio::test]
    async fn a_saturated_transfer_budget_is_reported_to_the_watchdog() {
        let cache = ConfiguredCache::new(
            def("probe", "memory:///probe", true, true),
            Arc::new(FailBackend),
        );
        let bulk = cache.shared_slots.available_permits();
        assert!(bulk > 0, "the cache must start with a bulk budget");

        let d = crate::engine::diag::global();
        // Free slots are not saturation: an observation must also clear it.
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

        // Restore the global state: it is process-wide.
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
        // `:` and ` ` are both rewritten to `_`, so the readable part is the same.
        // Only the appended hash makes the two keys differ.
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

    /// Endpoint and region decide which host a cache talks to, so a change to
    /// either must invalidate the persisted latency order, as a URI change does.
    /// Otherwise a cache that moves to another service keeps the read position
    /// measured against the old one.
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

    /// The persisted order holds only caches without a credential. A cache that
    /// gains, loses or changes a credential causes a new measurement. Otherwise
    /// it would be appended, unmeasured, to an order made without it.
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

    /// Backend whose every operation fails, as with a credential failure or an
    /// unreachable endpoint.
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

    /// Scratch reads share the cache's breaker in both directions. Their
    /// failures count towards pausing the cache, and scratch reads never use a
    /// paused cache. That includes a source taken before the breaker opened.
    ///
    /// Without both, a dead cache costs every scratch prepare its full timeout,
    /// under the slot lock, when artifact reads already skip that cache.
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

    /// A snapshot pull that cannot create its local file says so in its error.
    /// It does not count as a failure of the cache, because the remote was never
    /// asked.
    ///
    /// If it counted, `FAILURE_THRESHOLD` failed creates in a row would pause a
    /// healthy cache for every artifact and scratch read in the run. A local
    /// write failure *during* the transfer happens inside the backend. The host
    /// cannot tell it from a remote failure, so it is a miss and it counts.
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

    /// A failing remote never fails the build: reads return a miss, not an error.
    /// After repeated failures the breaker opens and the cache is skipped.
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

    /// The caller decides what a failed bulk open means. A blob fetch notes it on
    /// the cache and returns `Ok(None)`, "cannot serve". A scratch snapshot read
    /// returns the error.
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

    /// A skip is not a failure of the cache. For every skip reason, and through
    /// each wrapper that a client puts around it, more skips than the breaker's
    /// threshold leave the cache in use, with no warning and no failure counted.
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

    /// A plugin backend that signs with the context's material. Its failures are
    /// like those of a loaded plugin: they have the kind and the text, never the
    /// Rust type.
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

    /// A skip is not a failure of the cache, through a plugin backend too. The
    /// skips of an expired credential reach the backend through its context. They
    /// come back in the failures of its operations as their kind alone, as from a
    /// loaded plugin. More skips than the breaker's threshold leave the cache in
    /// use, with no warning, and the credential cell counts them.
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
        // Call the backend directly. After the first skip the cell is not
        // enabled, and the cache's own functions would skip the cache before
        // they ask the backend.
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

    /// A rejected credential stays rejected for the whole run, so the first
    /// rejection disables the cache until the run ends. There is no threshold and
    /// no cooldown, and a request that succeeds later does not enable it again.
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

    /// The server's reason is read from each form of refusal that the stores
    /// send. Any other input must fall back to the cause chain.
    #[test]
    fn refusal_reason_reads_each_stores_response() {
        let reason = |innermost: &str| {
            refusal_reason(&anyhow::anyhow!(innermost.to_owned()).context("open remote object k"))
        };
        let ok = |innermost: &str, want: &str| {
            assert_eq!(reason(innermost).as_deref(), Some(want), "{innermost:?}");
        };
        // OAuth 2.0 token endpoints. A body on several lines becomes one line.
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

    /// A store or a backend may quote the credential it refused, in its error or in the body of its
    /// answer. In the last case, the secret is where the text is cut, at 300 characters.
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

    /// The command to sign in again is text that the backend gave when the cache was opened. heph
    /// may learn only later that a part of it is a secret.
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

    /// Checks the lines of the log itself, debug lines included: `HEPH_LOG` shows those to a person.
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
        // The upload fails before it has a cache, and its error names the path it could not create.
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

    /// When the body gives no reason, the warning holds the cause chain, once,
    /// and the backend's remedy when it has one.
    #[test]
    fn auth_warning_falls_back_to_the_chain() {
        // As a backend reports it: its own text, then the typed marker, which
        // the warning leaves out.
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

        // A body in an unknown format (a proxy's HTML page) becomes one line of
        // limited length, and the warning says where the rest is.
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

    /// A 401/403 on an unsigned `https://` cache may come from the host of a cloud
    /// store whose plugin is not configured. Nothing refuses that URI at startup,
    /// so the warning gives the hint, and names no store.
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

    /// Which caches send unsigned requests, and so which hint ends their warning.
    /// Core's HTTP backend gets a hint only over `https://`. A plugin's backend
    /// gets one when the cache names no credential and the backend takes one.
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

    /// When a store refuses an unsigned plugin cache, the warning ends with
    /// `credential:` and the material kinds its backend takes. That hint comes
    /// after the error text, which may be cut.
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

        // A signing setting refused at open, with the type that `cache_objstore`
        // gives it: the variable, then the same hint.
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
        // When a word ends exactly at the limit, what follows is still cut.
        assert_eq!(
            one_line(&format!("{at_cap} x")),
            (format!("{at_cap}…"), true)
        );
    }

    /// The breaker reads only the backend's typed kind, under any wrapping. An
    /// error whose text looks like a refusal is not one.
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
        // One failure less than the threshold, then a success: the count resets.
        for _ in 0..FAILURE_THRESHOLD - 1 {
            cache.note_err("op", &e);
        }
        assert!(!cache.broken());
        cache.note_ok();
        // The count starts again from zero, so this is not enough to trip.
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

    /// The budget split always gives the metadata reserve and the shared pool at
    /// least one slot each. Their sum never exceeds the cache's request limit.
    /// Otherwise requests would queue at the store's own limit, where metadata
    /// waits behind blob transfers.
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
        // A large budget gives metadata its full reserve and the shared pool the rest.
        assert_eq!(
            split_request_budget(DEFAULT_CACHE_CONCURRENCY),
            (
                META_SLOT_RESERVE,
                DEFAULT_CACHE_CONCURRENCY - META_SLOT_RESERVE
            ),
        );
    }

    /// The breaker only pauses the cache. After its cooldown the cache is tried
    /// again, and each consecutive trip pauses it for longer.
    ///
    /// If a trip were permanent, three transient errors would leave the whole run
    /// without a remote cache. Every later target would rebuild and upload again,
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

        // Still failing: it trips again, for twice as long.
        for _ in 0..FAILURE_THRESHOLD {
            cache.note_err("op", &e);
        }
        assert!(cache.broken());
        tokio::time::sleep(BREAKER_COOLDOWN + Duration::from_secs(1)).await;
        assert!(
            cache.broken(),
            "a consecutive trip must back off beyond the first cooldown"
        );

        // A success resets the breaker completely: the next outage starts from the
        // base cooldown, not from the longer one.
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
    /// One `HEAD` per artifact would make the check cost `outputs × targets`
    /// metadata round trips. Across thousands of targets that is tens of thousands
    /// of requests, all on the critical path under per-addr locks. That alone
    /// makes a healthy cache unusable.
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

    /// `AsyncRead` that holds a request permit for its whole lifetime.
    /// `object_store`'s `LimitStore` does the same for a GET: the response stream
    /// holds the permit.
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

    /// A stream that never delivers a byte and never ends, as a blob transfer in
    /// progress that holds its request slot.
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

    /// Backend with one request budget for every operation, where a blob GET holds
    /// its permit for the whole stream, as with `LimitStore`. If heph did not
    /// reserve slots for metadata, blob streams could take the whole budget. A
    /// manifest read would then time out without ever reaching the network.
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
    /// A blob GET holds its slot for the entire transfer, and a wide build resolves
    /// thousands of targets at once. With one pool for both, blob streams fill
    /// every slot. Each manifest read is a few hundred bytes, on the critical path
    /// under the addr's write lock, and it spends its whole [`METADATA_TIMEOUT`]
    /// in the queue. Three such timeouts trip the breaker, and the run loses a
    /// healthy, fast cache.
    ///
    /// Paused time advances only when every task is idle. So a manifest read stuck
    /// behind the blob streams times out here and does not hang the test.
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

        // More blob pulls than the shared pool has slots, so the pool is full
        // *and* has a queue.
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

        // Wait until the shared pool is full before reading the manifest.
        // Otherwise the test could pass with no contention at all.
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

    /// Backend that blocks every read on `gate` and records how many were in
    /// flight at once. A test then sees the real metadata concurrency and does
    /// not infer it from timing.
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

    /// Metadata must be able to use idle slots of the shared pool, not only its
    /// reserve.
    ///
    /// Resolving a fully cached graph is almost entirely metadata: a target whose
    /// manifest is local but whose blobs are not must still ask the remote. If
    /// metadata were limited to its [`META_SLOT_RESERVE`] slots, a wide build
    /// would send thousands of targets through 32 slots while the other 224 stay
    /// unused, and the run would look hung.
    ///
    /// With no blob transfer in flight, `CONCURRENCY` manifest reads must all be
    /// in flight together. With that limit, the peak would be the reserve.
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

        // No permits: every read blocks inside the backend until released, so the
        // peak counts all of them.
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

        // Release before asserting, so a failure does not leave the reads blocked.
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
        /// Sleep applied to call N. Calls past the end use the last entry.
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
        // The warmup call is the slowest, so a probe that measured it would report
        // too much. The three measured samples are 30, 10 and 20ms: median 20ms.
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
        // The median is the 20ms sample. The bounds exclude the 10ms sample and the
        // 80ms warmup, and leave room for scheduler delays.
        assert!(
            lat >= Duration::from_millis(15) && lat < Duration::from_millis(60),
            "median sample expected ~20ms, got {lat:?}"
        );
    }

    /// A probe whose warmup fails returns the error, not a wrong latency.
    #[tokio::test]
    async fn probe_latency_propagates_failure() {
        let cache = ConfiguredCache::new(
            def("broken", "memory:///broken", true, true),
            Arc::new(FailBackend),
        );
        assert!(cache.probe_latency().await.is_err());
    }

    /// A probe against a cache that accepts the connection and then never
    /// answers must not hang. `read_order` is initialized once, and the first
    /// remote read of every target waits for it, under the target's per-addr
    /// write lock. So a probe without a limit stalls the whole build.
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

        // Paused time advances only when every task is idle, so this resolves as
        // soon as nothing but the timeout is pending. The probe itself never ends.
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

    /// Add one to `in_flight`, raise `peak` to it, sleep so that concurrent callers
    /// overlap, then subtract one.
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

    /// Artifact count of the fan-out tests. It is far above the bound, so an
    /// implementation without a bound fails them.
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
    /// [`REVISION_BLOB_CONCURRENCY`] at a time. One at a time is slow for a
    /// revision of many blobs. Without a bound, each artifact would hold an open
    /// temp file and a live response stream.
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
        // Collected into a `Vec` first, for the reason given in `put_revision`.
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

        // The manifest read ends before the blob reads start, so the peak comes
        // from the blobs alone.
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

        // One shared temp file is enough: the bound is on how many puts are open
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

    /// The end event of a push says whether the push stored the revision. It has
    /// an error when a cache refused a blob, or when the build was stopped first.
    /// A revision that must stay on this host, or that is gone, is no failure.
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
            /// The revision declares host paths. The cache refuses every write, so
            /// no error means that the push was skipped.
            HostPaths,
            /// The same cache, and a revision that was never stored locally.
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
    /// blob is slow: the later blobs take the slots that the others free. The
    /// first blob is released only once every other one has been opened. An
    /// ordered fan-out starts nothing past the bound until the first blob is
    /// done, so it would never complete.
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

    /// The remote manifest that an upload writes lists the local manifest's
    /// artifacts in the local order, each with its local encoding. The order in
    /// which the blob copies finish does not matter.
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
            // A reader that is always pending: only a cancellation can end the
            // copy.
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

    /// A pull in progress must abort when the run is cancelled. A connection that
    /// stops responding blocks the blob copy, which runs under the target's
    /// per-addr write lock. If the copy could not be interrupted, the build would
    /// still wait for that transfer after Ctrl-C.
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
        // Cancel once the copy has started. If the copy ignores the cancellation,
        // the fetch never resolves and the test times out.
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
        let leftovers = temp_blobs(dir.path());
        assert!(
            leftovers.is_empty(),
            "cancelling must not leak partial temp files, found {leftovers:?}"
        );
    }

    /// A pull also ends early when its future is dropped at an `await`. In a
    /// `buffered` fan-out, that happens to every other blob when one fails. No
    /// code runs then, so only `TempBlob`'s drop can delete the partial file.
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
        // `Pin<&mut _>`, so a `drop` of that name does nothing. The future and its
        // guard would then outlive the assertion below.
        let mut fetch = Box::pin(set.fetch_blob(&ctoken, &rev, &addr, "h", "blob-0", dir.path()));

        // Poll it until it has created the temp file and waits on the copy. The
        // deadline is long because this waits for a `tokio::fs::File::create`,
        // which can take more than a second on a loaded 2-core runner.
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

    /// A `run_codec` closure runs to its end even when its caller has gone away.
    /// So an abandoned copy still writes a *complete* temp file after its future
    /// is dropped, and no async code is left to delete the file. The returned
    /// value must therefore hold the guard: dropping that value unlinks the file.
    // Multi-thread: the test waits for the closure with a blocking `recv`, so the
    // runtime needs another worker to run the task.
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
                // Keep the closure running until the caller has gone away.
                release_rx.recv().expect("await release");
                // A job that still holds its guard keeps its file. The copy of
                // `pull_remote_blob` relies on this to read its temp file. A guard
                // held by the *caller* would have unlinked the file by this point.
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

        // The closure finishes and returns a `TempBlob` that nobody receives. It is
        // dropped on the blocking thread, and that drop unlinks the file.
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

    /// A killed run (SIGKILL, panic-abort) drops nothing, so only the sweep deletes
    /// the temp files it left. The sweep deletes only old files, because other
    /// heph processes share the directory and their live temp files must stay. A
    /// temp file that disappears during a pull is a fatal error, not a miss.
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
        // Older than any transfer can last, but younger than the sweep age. It
        // could belong to a suspended process, so the sweep keeps it.
        let borderline = plant("borderline.blob", Some(TEMP_SWEEP_AGE / 2));
        let fresh = plant("fresh.blob", None);
        let foreign = plant("notours.txt", Some(TEMP_SWEEP_AGE * 10));
        // A file from the future, because of clock skew. `duration_since` fails
        // instead of giving a negative age, and the sweep must then keep the file.
        // An `elapsed().unwrap_or(MAX)` would delete it.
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

    /// The codec step must not run on a runtime worker. On a runtime with one
    /// worker, a codec step that runs inline blocks every other task until it
    /// ends. `run_codec` sends it to the blocking pool, so other tasks are still
    /// polled.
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

    /// Round-trip a revision through two memory caches. The manifest is found
    /// under `manifest-v2.borsh` with each artifact's encoding intact. Every blob
    /// comes back byte-identical: the remote neither encodes nor decodes.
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
    /// multiple of it, is written whole: the last buffered bytes are flushed
    /// before the temp file is returned.
    #[tokio::test]
    async fn a_blob_larger_than_the_write_buffer_lands_whole() {
        let dir = tempfile::tempdir().expect("tempdir");
        let addr = addr();
        // Several MiB: the write buffer of the objstore backend is 1 MiB.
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
            // Only blob writes wait at the barrier: a manifest is written after
            // its cache's blobs.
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

    /// Every artifact is uploaded to every cache in parallel. The barrier only
    /// releases when all `caches × blobs` blob writes are in flight at once. If
    /// the blobs of a cache, or the caches, went one after the other, fewer writes
    /// would reach the barrier. It would never release, and the wait would time
    /// out.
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

    // ---- What the host checks of the answers of a backend ----

    /// A path-based backend over a map. A test can make its `get_to_file` report
    /// more bytes than it wrote, or fail once it has written the body.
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

    /// The download proves nothing when a blob is gone, or when its bytes are not
    /// the ones its entry and its name describe. The result is a miss: no manifest
    /// is mirrored, and the bad bytes are never stored.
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
            // The good blob may stay: its name says what it holds. In the
            // `expired` case nothing is stored, because the missing blob is known
            // before any store.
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

    /// A local entry can hold a blob but no manifest. When the remote manifest
    /// gives that blob's digest name, the blob is adopted if it holds the bytes
    /// the name says. If it does not, the remote entry is a miss. Either way the
    /// blob is not touched: a reader may hold it.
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

    /// A remote entry with plain names (an older heph's) is mirrored under a
    /// generation of its own. So no blob already stored can be taken for one of
    /// its blobs, and none of its blobs can replace a stored one.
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

    /// A build, a mirror and an older heph's mirror give one entry different
    /// names, and each name finds its remote blob. An entry whose content differs
    /// in any way finds none. A digest name finds its own object.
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
            // A digest name asks only for the bytes with that digest, even when a
            // later upload of the same content has another name.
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
                // A v1 entry that an older heph mirrored has the name without the
                // encoding suffix.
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

    /// An older heph puts `v3.` before a remote name when it mirrors it, and
    /// removes only that to get the remote name back. That works for a digest name
    /// too, so an older heph can pull what this one uploads.
    #[test]
    fn an_older_heph_maps_a_digest_name_back_to_its_object() {
        let (artifacts, local) = two_blobs();
        for (a, local) in artifacts.iter().zip(local) {
            assert_eq!(local.strip_prefix("v3."), Some(a.name.as_str()));
        }
        // This heph gives a mirrored blob the same name as an older heph does.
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

    /// A [`MapBackend`] whose manifest writes wait until the test releases them.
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

    /// Two machines build different bytes for one revision and upload at once. One
    /// whole upload happens between the blobs and the manifest of the other.
    /// Whichever manifest is written last, its hashouts and its blobs are from one
    /// build.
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

    /// A local entry is mirrored from one build and its blob is never fetched. Then
    /// another build of the same revision overwrites the remote. With a digest
    /// name, the first build's object is still there beside the other one, and is
    /// served. Once that object is gone, or with a plain name, the blob is not
    /// available. The other build's bytes are never stored under its name.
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

    /// Bytes that do not hash to the digest in the blob's name are refused before
    /// the local cache commits them. That holds for raw and zstd blobs, whether
    /// or not the size is right.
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

    /// A download as proof is a metadata request. When long transfers hold every
    /// slot of the shared pool, it still resolves, as the listing does.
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

    /// Pull every blob of `backend`'s manifest through `pull_remote_blobs`.
    /// Returns whether every one was served, the engine, and the number of
    /// consecutive failures of the cache.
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

    /// An entry made on Linux can hold two files whose names are one name on a
    /// Mac. Linux stores the entry. On a Mac the target fails, with an error that
    /// names both files, and nothing is stored. So the next build fails too, and
    /// no build reads one file as the other.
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

    /// A transfer that fails after writing its whole body leaves nothing in the
    /// local cache and no temp file: the body is never trusted.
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

    /// A blob longer than its entry is refused too. The size of a raw blob is
    /// counted during the copy. The size of a zstd blob is read from the seek
    /// table, before the writer opens.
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

        // The same blob under an entry with the right size is served, so the check
        // reads the seek table correctly.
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

    /// An empty blob under an entry of size 0 is a hit. Its file never grows, and
    /// that must not look like a stall or a short read.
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
    /// another hashin, is a miss that counts as a failure of the cache.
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

    /// The host never gives a backend a relative destination. It refuses one with
    /// a typed error before it calls the backend.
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

    /// An `Ok` whose byte count is not the file's length is refused. Neither number
    /// is trusted, so the blob is a miss that counts as a failure of the cache.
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

    /// The host fails a transfer whose file has not grown for
    /// [`DOWNLOAD_STALL_TIMEOUT`], whatever the backend does. This backend never
    /// returns.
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

    /// The host counts a download's bytes as the file grows, and the rest when the
    /// download ends. It must, because a plugin's transfer cannot update a counter
    /// of the host.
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

    /// The reads of every backend reach the diag table, blobs and small objects
    /// alike. The host counts those of a plugin backend itself. A bare
    /// `CacheBackend` takes its place here.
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

    /// As [`registry_of`], with a backend that takes the material kinds `accepts`
    /// from a credential.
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

    /// A scheme that no registered plugin provides fails the build, with a typed
    /// error that names the cache and the scheme.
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

    /// A lenient build leaves out a cache whose scheme no registered plugin
    /// provides, and keeps the others.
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

    /// A cache that writes with no `credential:`, on a plugin backend that signs
    /// with one, would send its uploads unsigned. The first refused upload would
    /// disable the cache. So it is refused when the caches are built. The error
    /// names the cache, the kinds the backend takes, and both ways to fix it.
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

    /// A lenient build leaves out an unsigned cache that writes, as it does a
    /// cache whose backend is missing, and keeps the others.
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

    /// Only a cache that writes, names no credential and has a plugin backend that
    /// takes one is refused. A cache with a credential, with `write: false`, or
    /// with a backend that takes no credential is accepted. So is one on core's
    /// own `https://` backend: a self-hosted HTTP cache may take anonymous writes.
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

    /// A registered plugin serves its schemes, and its backend is opened on the
    /// first operation. That includes the scheme of an object store, because core
    /// builds no object store itself.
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
