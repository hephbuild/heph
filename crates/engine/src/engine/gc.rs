//! Cache garbage collection.
//!
//! Two entry points, both keyed per-addr and serialized through
//! [`ResultLock`](crate::engine::result_lock::ResultLock) so GC never deletes a
//! revision another request/process is reading or rebuilding:
//!
//! - [`Engine::gc_all`] — the `heph gc` sweep. For every `(addr, hashin)` group
//!   in the cache: if the target no longer resolves (`get_spec` →
//!   `TargetNotFoundError`) every revision is dropped; otherwise the target is
//!   trimmed to its `cache.history` newest revisions.
//! - [`Engine::try_trim_after_write`] — the post-write trim. Non-blocking: it
//!   trims the just-written target only if its lock is free, and never deletes
//!   the revision that was just written. Deferred to the end of the request
//!   that wrote the revision (see `RequestState::defer_trim`) — inline, the
//!   writing request still holds the target lock it would need. Revisions some
//!   request is still reading are skipped, not waited on. The whole request's
//!   batch is drained by
//!   [`Engine::run_trim_batch_with_delay`], which retries the contended subset.
//!
//! Revision recency comes from each group's manifest (`created_at_nanos`,
//! newest manifest version first); the blobs to delete are all those stored
//! under the revision, the ones a rebuild superseded or never finished
//! included (see [`Engine::gc_entry`]).
//!
//! The blobs a rebuild superseded in a revision that stays are deleted after
//! either, under the stricter rules of [`superseded`](crate::engine::superseded).
//!
//! After the sweep, [`Engine::gc_all`] gives `cache.db`'s free pages back to
//! the filesystem (see `cache_db_space`), converting a database created before
//! incremental auto-vacuum with a full `VACUUM`. That conversion rewrites the
//! whole file — minutes, on a large one — under its write lock and the schema
//! migration lock. Another heph process's cache writes wait meanwhile, retried
//! for up to `local_cache_sqlite::WRITE_BUSY_RETRY_TOTAL` in all (see
//! `commit_with_retry`); a process that exits first, or outlasts that
//! deadline, loses the writes still queued. Each is normally a miss, but can
//! leave a mixed revision on a `--force` rebuild of a non-reproducible target
//! (see `cache_db_space`, and the gap documented in
//! `Engine::cache_locally`). The temporary copy goes to
//! sqlite's temp directory (`SQLITE_TMPDIR`, `TMPDIR`, …), which on Linux may
//! be a tmpfs, i.e. RAM; the conversion's free-space check covers it.

use crate::engine::Engine;
use crate::engine::cache_db_space::{CompactAction, CompactReport};
use crate::engine::error::TargetNotFoundError;
use crate::engine::event::BuildEventKind;
use crate::engine::local_cache::{
    Existence, MANIFEST_CURRENT, UndecodableManifest, is_manifest_name, is_tmp_revision_key,
    is_unknown_manifest_name,
};
use crate::engine::request_state::RequestState;
use crate::engine::result_lock::TargetGuard;
use crate::engine::superseded::BusyHome;
use anyhow::{Context, Result};
use hcore::hmemoizer::downcast_chain_ref;
use hmodel::htaddr::{Addr, parse_addr};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;

/// How long a [`Engine::run_trim_batch_with_delay`] waits before its one delayed
/// retry, when an immediate re-probe of the contended subset has already failed.
///
/// **This is a hedge, not a synchronization edge, and it is best-effort.** The
/// batch is submitted by `RequestStateData`'s drop, and the read guards its
/// trims contend with are released by whatever still owns them letting go.
/// No memoized value owns one: a read lives as long as the artifacts that carry
/// it (and a remote upload holds its own while it reads the revision, released
/// before that task lets go of the request). So what remains is artifacts still
/// alive somewhere — chiefly the task-backed memoizer's abort cascade tearing
/// down the request's abandoned chains, whose in-flight futures may still hold
/// them, which lands when the runtime processes the aborts, unordered with
/// respect to the `try_write` this batch is about to attempt — or a task
/// mid-poll on a runtime worker. A trim can still be lost, and a lost trim
/// leaves a revision on disk until the next write's trim or the next `heph gc`.
///
/// (This used to be where the blocking pool's backstop registry got flushed:
/// a registered `Waker`'s `Arc` chain could own the riding read past its
/// wait's end, so the batch had to force the registry to let go. That registry
/// is gone — `blocking::run` awaits a `JoinHandle`, whose waker lives in the
/// task's join slot for exactly the wait's lifetime — so nothing retains a
/// guard that its owning task hasn't kept alive itself, and there is nothing
/// left to flush.)
///
/// So the delay is sized against the cases the wait can actually recover: an
/// abort cascade or a finishing task that needs a scheduler hop or two to
/// reach its drop. Both are typically microseconds to low milliseconds —
/// usually shorter still, which is why the batch re-probes *before* sleeping
/// and skips the delay entirely when the release has already landed — and
/// long-tailed under load, so single-digit milliseconds would be too tight for
/// the tail. The ceiling is that the wait is charged to the cleaner thread
/// that gates process exit, *after* the user has their output, ahead of every
/// sandbox rmdir still queued behind it — so it has to stay well under the
/// ~100ms at which an exit stall becomes noticeable.
pub(crate) const TRIM_RETRY_DELAY: Duration = Duration::from_millis(25);

/// What one [`Engine::try_trim_after_write`] attempt did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TrimOutcome {
    /// Nothing further is owed for this target: either it was already within
    /// budget (no lock taken) or the lock was free and the trim ran.
    Settled { removed: usize, bytes: u64 },
    /// `try_lock_target` reported the target lock held by another request or process. The
    /// **only** outcome worth retrying — a holder exists, and it may let go.
    Contended,
    /// Something else went wrong and was logged at the site: without the lock,
    /// the pre-count or the `existence` probe that corrects it; an `Err` from
    /// `try_lock_target` itself (a vanished or unwritable lock dir, `EMFILE`,
    /// `ENOLCK`); or, with the lock held, the barrier, the enumerate, or the
    /// trim.
    ///
    /// Never retried. Not because these faults are permanent — `EMFILE` and
    /// `ENOLCK` are exactly the transient ones, and fd exhaustion at the end of a
    /// large build is precisely when a batch runs — but because the retry's only
    /// mechanism is *waiting for a lock holder to let go*, and an `Err` is not
    /// evidence that a holder exists. Waiting buys nothing here, and reporting an
    /// IO fault as contention would send an operator looking for a concurrent
    /// `heph` that is not there.
    Failed,
}

impl TrimOutcome {
    /// Settled having deleted nothing — the within-budget early return.
    pub(crate) const SETTLED_NOTHING: Self = Self::Settled {
        removed: 0,
        bytes: 0,
    };
}

/// What one batch of deferred post-write trims did.
///
/// Logged by the caller. A silent drain is how `cache.history` went unenforced
/// for so long, and these are the states a bare success count collapses into one.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TrimBatchReport {
    /// Targets in the batch.
    pub batch: usize,
    /// Targets contended after the first pass — the size of the subset the batch
    /// re-probed. Not a count of passes.
    pub retried: usize,
    /// Targets still contended after the immediate re-probe, i.e. the subset the
    /// batch actually paid [`TRIM_RETRY_DELAY`] for. Zero here with `retried`
    /// non-zero is the good case: the release edge landed before the re-probe
    /// and no delay was charged.
    pub delayed: usize,
    /// Targets still contended after the final attempt. Their `cache.history`
    /// was not enforced by this run.
    pub still_contended: usize,
    /// Targets whose trim failed outright (see [`TrimOutcome::Failed`]), summed
    /// over every pass.
    pub failed: usize,
    /// Revisions actually reclaimed, and their bytes.
    pub removed: usize,
    pub bytes: u64,
}

/// Outcome of a [`Engine::gc_all`] sweep.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct GcStats {
    /// Targets whose spec no longer resolves; all their revisions were removed.
    pub orphan_targets_removed: usize,
    /// Cache revisions deleted (orphan drops + history trims).
    pub revisions_removed: usize,
    /// Cache revisions retained on live targets.
    pub revisions_kept: usize,
    /// Total bytes freed (summed from the manifests of deleted revisions).
    pub bytes_removed: u64,
    /// Targets that could not be processed (resolve/delete failed). GC logs each
    /// and keeps going — a single bad target never aborts the sweep.
    pub errored: usize,
    /// Rows pruned from the shared filesystem-walk cache (stale past the TTL or
    /// orphaned because their path no longer exists).
    pub fswalk_rows_removed: usize,
    /// Staged read-only input entries (`<home>/stage/`) reclaimed because their
    /// content hash is no longer referenced by any surviving manifest.
    pub stage_entries_removed: usize,
    /// Entrypoint invocation sandboxes a killed heph left behind
    /// (`<home>/sandbox/<pkg>/__invoke/<name>/<random>` whose `.owner` lock
    /// was free).
    pub invoke_sandboxes_removed: usize,
    /// `<home>/runs/<id>/` run-log directories of hephs that ended without
    /// removing them (their `lock` was free), and stale `.new-`/tomb leftovers.
    pub run_log_dirs_removed: usize,
    /// The sweep's last step, over `cache.db` itself: converting a database
    /// with `auto_vacuum = NONE` or vacuuming an `INCREMENTAL` one. `None` when
    /// the pass failed (logged, never fatal).
    pub cache_db: Option<CompactReport>,
}

/// Per-target result of a GC pass, accumulated into [`GcStats`].
#[derive(Debug, Default)]
struct TargetOutcome {
    removed: usize,
    kept: usize,
    bytes: u64,
    orphan: bool,
    /// The kept revisions with superseded blobs, for the pass after the sweep.
    superseded: Vec<String>,
}

/// What phase 1 decided for a target; applied under its lock in phase 2.
#[derive(Debug, Clone, Copy)]
enum Decision {
    /// Spec no longer resolves — drop every revision.
    Orphan,
    /// Live target — keep its `history` newest revisions.
    Trim(u32),
    /// Resolution failed — leave the target untouched (counted as errored).
    Skip,
}

/// What [`Engine::gc_entry`] did with a revision. One it kept may still be
/// needed by something this version cannot see.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum GcEntry {
    /// Gone, with the bytes freed: the stored size of every blob deleted, which
    /// for a compressed blob is less than the manifest's decoded `size`.
    Deleted { bytes: u64 },
    /// Kept: an uncacheable revision with no manifest here. Its entries over
    /// the memory limits are in this cache, its manifest is in the memory of
    /// the process that wrote it, and no lock says that process is done.
    MaybeInUse,
    /// Kept: it has a manifest this version does not know the name of, or
    /// cannot decode (a newer heph's, sharing this cache). Says which and why.
    Unreadable(String),
}

impl Engine {
    /// Delete one cache revision: every blob stored under it, whether a manifest
    /// names it or not, then its manifests. Not the ones [`GcEntry`] lists.
    ///
    /// Shared with [`Engine::clean`]: both commands delete revisions, and only
    /// the *choice* of which ones differs. Callers must hold the addr's target
    /// lock and this revision's write lock
    /// (`ResultLock::try_write_revision`). Parks the thread on the cache's write queue.
    pub(crate) fn gc_entry(&self, addr: &Addr, hashin: &str) -> Result<GcEntry> {
        // Listed first, so an entry stored since is never deleted unseen.
        let names = self
            .local_cache
            .list_entry_names(addr, hashin)
            .with_context(|| format!("list the cache entry {addr} {hashin}"))?;
        if let Some(name) = names.iter().find(|n| is_unknown_manifest_name(n)) {
            return Ok(GcEntry::Unreadable(format!("unknown manifest {name}")));
        }
        let known = match Self::read_all_manifests(&self.local_cache, addr, hashin) {
            Ok(manifests) => manifests.len(),
            Err(e) if e.is::<UndecodableManifest>() => {
                return Ok(GcEntry::Unreadable(format!("{e:#}")));
            }
            Err(e) => return Err(e),
        };
        if known == 0 && is_tmp_revision_key(hashin) && !names.is_empty() {
            tracing::debug!(%addr, hashin, "gc: uncacheable revision may be in use, kept");
            return Ok(GcEntry::MaybeInUse);
        }
        let (manifests, blobs): (Vec<&str>, Vec<&str>) = names
            .iter()
            .map(String::as_str)
            .partition(|name| is_manifest_name(name));
        // Blobs before manifests, each as one batch: a manifest's presence
        // still implies its blobs until the manifest itself is gone.
        let bytes = self.delete_blobs(addr, hashin, &blobs)?;
        self.local_cache
            .delete_all(addr, hashin, &manifests)
            .with_context(|| format!("delete manifests for {addr} {hashin}"))?;
        Ok(GcEntry::Deleted { bytes })
    }

    /// Store a revision this version cannot read, as a newer heph sharing the
    /// cache leaves one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn store_unreadable_revision(&self, addr: &Addr, hashin: &str) -> Result<()> {
        let name = "manifest-v9999.borsh";
        let mut w = self.local_cache.writer(addr, hashin, name)?;
        std::io::Write::write_all(&mut w, b"a newer heph's")?;
        w.commit()?;
        // Waits for the write to land.
        anyhow::ensure!(self.local_cache.exists(addr, hashin, name)?, "not stored");
        Ok(())
    }

    /// Delete `blobs` of one revision as one batch. Returns their stored bytes.
    /// Same requirements as [`gc_entry`](Self::gc_entry).
    pub(crate) fn delete_blobs(&self, addr: &Addr, hashin: &str, blobs: &[&str]) -> Result<u64> {
        let bytes = self.stored_bytes(addr, hashin, blobs)?;
        self.local_cache
            .delete_all(addr, hashin, blobs)
            .with_context(|| format!("delete cached artifacts for {addr} {hashin}"))?;
        Ok(bytes)
    }

    /// The bytes `blobs` of one revision take in the cache.
    pub(crate) fn stored_bytes(&self, addr: &Addr, hashin: &str, blobs: &[&str]) -> Result<u64> {
        let mut bytes = 0u64;
        for name in blobs {
            let stored = self
                .local_cache
                .stored_size(addr, hashin, name)
                .with_context(|| format!("probe cached artifact {name} for {addr}"))?;
            bytes = bytes.saturating_add(stored.unwrap_or(0));
        }
        Ok(bytes)
    }

    /// Clear all staged read-only inputs under `<home>/stage/`. Delegates to
    /// [`hdriver_support::stage::clear_stage`] — the staging mechanism and its
    /// teardown live together in `driver-support`. Returns
    /// `(entries_removed, bytes_freed)`.
    fn gc_stage(&self) -> (usize, u64) {
        hdriver_support::stage::clear_stage(&self.home.join("stage"))
    }

    /// Trim `addr`'s revisions to the `keep` newest (by `created_at_nanos`),
    /// deleting the rest. `protect` is never deleted regardless of age. Returns
    /// `(removed, kept, bytes_freed)`.
    ///
    /// Takes `target` as proof the caller holds `addr`'s gateway: no build of
    /// the target can run, so none can write a fresh revision between the
    /// enumerate that decided what to trim and the delete. The guard is held by
    /// the caller (not acquired here) so it also covers that enumerate.
    ///
    /// Each deletion additionally takes that revision's write lock, without
    /// waiting. A revision something is still reading — a request riding its
    /// artifacts, possibly a command that runs for hours — is not garbage yet:
    /// it is skipped and counted as kept, and the next trim or `heph gc` takes
    /// it once released.
    fn trim_addr_history(
        &self,
        target: &TargetGuard,
        addr: &Addr,
        hashins: &[String],
        keep: u32,
        protect: Option<&str>,
    ) -> Result<(usize, usize, u64)> {
        let mut with_ts: Vec<(&str, i64)> = Vec::with_capacity(hashins.len());
        if keep == 0 && protect.is_none() {
            // Every revision goes: their order is irrelevant, so skip reading
            // each manifest just to sort them (`gc_entry` reads it anyway).
            with_ts.extend(hashins.iter().map(|h| (h.as_str(), 0)));
        } else {
            for hashin in hashins {
                // A revision with no manifest sorts oldest (ts 0) so it is the
                // first to be reclaimed. So does one whose manifest does not
                // decode, which `gc_entry` keeps: it takes no other's place in
                // the budget.
                let ts = match self.read_manifest(addr, hashin) {
                    Ok(manifest) => manifest.map_or(0, |m| m.created_at_nanos),
                    Err(e) if e.is::<UndecodableManifest>() => 0,
                    Err(e) => return Err(e),
                };
                with_ts.push((hashin.as_str(), ts));
            }
            // Newest first.
            with_ts.sort_by_key(|(_, ts)| std::cmp::Reverse(*ts));
        }

        let keep = keep as usize;
        let mut removed = 0;
        let mut kept = 0;
        let mut bytes = 0u64;
        for (i, (hashin, _)) in with_ts.iter().enumerate() {
            if i < keep || protect == Some(*hashin) {
                kept += 1;
                continue;
            }
            match self.gc_revision(target, addr, hashin)? {
                Some(freed) => {
                    bytes = bytes.saturating_add(freed);
                    removed += 1;
                }
                None => kept += 1,
            }
        }
        Ok((removed, kept, bytes))
    }

    /// Delete one revision under its own write lock, taken without waiting.
    /// `Ok(None)` when it was left alone: in use, or for a reason of
    /// [`gc_entry`](Self::gc_entry)'s. See
    /// [`trim_addr_history`](Self::trim_addr_history).
    fn gc_revision(&self, target: &TargetGuard, addr: &Addr, hashin: &str) -> Result<Option<u64>> {
        let Some(_revision) = self
            .result_lock()
            .try_write_revision(target, addr, hashin)
            .with_context(|| format!("locking revision {hashin} of {addr}"))?
        else {
            tracing::debug!(%addr, hashin, "gc: revision in use, kept");
            return Ok(None);
        };
        let entry = self
            .gc_entry(addr, hashin)
            .with_context(|| format!("drop revision {hashin} of {addr}"))?;
        Ok(match entry {
            GcEntry::Deleted { bytes } => Some(bytes),
            GcEntry::MaybeInUse => None,
            GcEntry::Unreadable(why) => {
                tracing::warn!(%addr, hashin, why, "kept a cached revision this heph cannot read");
                None
            }
        })
    }

    /// The target's cached revisions, logged under `stage` when the read fails.
    ///
    /// `None` rather than the error: every caller here turns a failure into
    /// [`TrimOutcome::Failed`] after logging, and threading an `anyhow::Error`
    /// through only to drop it invites a caller to propagate one instead — this is
    /// a fire-and-forget background lane.
    fn revisions(&self, addr: &Addr, stage: &'static str) -> Option<Vec<String>> {
        self.local_cache
            .list_target_entries(addr)
            .inspect_err(|e| {
                tracing::debug!(error = %format!("{e:#}"), %addr, stage, "post-write gc enumerate");
            })
            .ok()
    }

    /// Synchronous post-write trim: keep the target's `keep` newest revisions,
    /// always preserving `written_hashin`. Runs only if `addr`'s lock is free —
    /// returns immediately (trimming nothing) when contended, never blocking.
    /// Fire-and-forget from the background cleaner; errors are logged, not
    /// propagated.
    ///
    /// Ordered cheapest-first, mirroring [`gc_apply`](Self::gc_apply): a single
    /// *unlocked* revision count decides whether there is anything to do at all,
    /// and only a target genuinely over budget pays for the write lock, the
    /// write barrier and the per-revision manifest reads. The steady state — a
    /// target rebuilt within its `cache.history` budget — is the common case on
    /// every warm run, and it costs one `list_target_entries`, plus at most one
    /// non-blocking `existence` probe, instead of a lock acquire plus one
    /// manifest read per revision.
    ///
    /// The unlocked count is safe precisely because it can only *skip*: it never
    /// deletes, so it needs no lock, and a revision that lands between the count
    /// and the lock is reclaimed by the next write's trim or by `heph gc`. The
    /// authoritative enumeration is re-taken under the write lock below.
    ///
    /// **The one revision that must not be missing from that count is our own.**
    /// `list_target_entries` is a plain `SELECT DISTINCT` with no
    /// [`wait_if_pending`](crate::engine::local_cache_sqlite) — unlike `exists`,
    /// which waits — so the revision this call was handed can still be sitting in
    /// the sqlite writer's queue and be absent here. Then `pre.len() <= keep`
    /// fires on a target that is genuinely over budget, and the trim returns
    /// having *never asked for the lock*: not contention, not an error, nothing to
    /// retry, and indistinguishable in any log from a target that was legitimately
    /// within budget. That is a systematic, every-run undercount by exactly one —
    /// self-inflicted, unlike another writer's revision landing late. Any other
    /// revision arriving late is somebody else's write, and the paragraph above
    /// covers it.
    ///
    /// So the count is *corrected* for our own write before it is trusted — with
    /// [`existence`](LocalCache::existence), which reports the write-behind queue
    /// rather than blocking on it. A queued-or-committed manifest counts as a
    /// revision, and that is all the budget decision needs. Deliberately not
    /// `exists` here: `exists` parks the caller until the sqlite writer has
    /// drained *everything queued ahead of our entry* — at the end of a large
    /// build, the whole remaining write backlog — and this runs on the
    /// bookkeeping lane's one FIFO thread, whose `bg_pending` gates process exit
    /// and whose every later trim queues behind this one. Paying that before knowing whether there is anything to delete would charge
    /// every within-budget target for a decision it does not need. The wait stays
    /// where it has always been, inside the lock branch, where the enumeration
    /// that actually chooses what to delete has to be ordered against our write.
    ///
    /// Deliberately `try_lock_target` and not a blocking `lock_target`: the lock is a
    /// cross-process `flock`, so a blocking acquire can wait on another `heph`
    /// arbitrarily long — on the bookkeeping lane's one FIFO thread (sandbox
    /// removals have their own lane, `sandbox_cleaner::Lane::Reclaim`), on the
    /// path that gates exit, and with no runtime to await the async
    /// `lock_target` on anyway. A skip is recoverable; an unbounded stall
    /// of every trim queued behind it, and of exit, is not. [`Engine::run_trim_batch_with_delay`] hedges
    /// the skip instead, with one immediate re-probe and one delayed retry.
    pub(crate) fn try_trim_after_write(
        &self,
        addr: &Addr,
        keep: u32,
        written_hashin: &str,
    ) -> TrimOutcome {
        let Some(pre) = self.revisions(addr, "pre-count") else {
            return TrimOutcome::Failed;
        };
        // Correct the count for our own write only when it cannot already see it.
        // When it can, there is nothing to ask about and a warm run pays a `Vec`
        // scan rather than a cache round-trip.
        let count = if pre.iter().any(|h| h == written_hashin) {
            pre.len()
        } else {
            match self
                .local_cache
                .existence(addr, written_hashin, MANIFEST_CURRENT)
            {
                // Queued or committed, the revision exists as far as a budget
                // decision is concerned. `Queued` is dropped without awaiting: it
                // is the answer, not something to wait on.
                Ok(Existence::Queued(_) | Existence::Committed(true)) => pre.len() + 1,
                // Neither queued nor committed: the write we were handed never
                // landed (the writer thread is gone, or it dropped an oversized
                // entry). Say so rather than silently trimming to a count that is
                // missing a revision — the silence is the bug this guards.
                Ok(Existence::Committed(false)) => {
                    tracing::debug!(
                        %addr,
                        hashin = %written_hashin,
                        "post-write gc: the written revision is neither queued nor committed"
                    );
                    pre.len()
                }
                Err(e) => {
                    tracing::debug!(error = %format!("{e:#}"), %addr, "post-write gc existence");
                    return TrimOutcome::Failed;
                }
            }
        };
        // Undercount by another writer is safe (see above): a target at exactly
        // `keep` has nothing to delete anyway. `Settled`, not `Contended` — the
        // lock was never asked for, so there is nothing for a retry to win.
        if count as u32 <= keep {
            return TrimOutcome::SETTLED_NOTHING;
        }

        match self.result_lock().try_lock_target(addr) {
            Ok(Some(guard)) => {
                // Barrier, here and not above: the enumeration that decides *what
                // to delete* must observe our write, and this is the one path that
                // deletes. `exists` is the read that waits —
                // `LocalCacheSQLite::exists` calls `wait_if_pending` on this key,
                // `LocalCacheSpill::exists` evaluates its sqlite primary first, and
                // `LocalCacheMem::writer` invalidates rather than populates, so the
                // mem tier cannot answer from a stale resident entry. Each of those
                // three is pinned by its own test; without them this is not a
                // barrier at all, and the failure is silent.
                if let Err(e) = self
                    .local_cache
                    .exists(addr, written_hashin, MANIFEST_CURRENT)
                {
                    tracing::debug!(error = %format!("{e:#}"), %addr, "post-write gc barrier");
                    return TrimOutcome::Failed;
                }
                // Re-listed under the lock: authoritative, and it may have grown
                // since the unlocked pre-count above.
                let Some(hashins) = self.revisions(addr, "locked") else {
                    return TrimOutcome::Failed;
                };
                match self.trim_addr_history(&guard, addr, &hashins, keep, Some(written_hashin)) {
                    Ok((removed, _kept, bytes)) => TrimOutcome::Settled { removed, bytes },
                    Err(e) => {
                        tracing::debug!(error = %format!("{e:#}"), %addr, "post-write gc trim");
                        TrimOutcome::Failed
                    }
                }
            }
            // Contended — another request or process holds the lock. Skip
            // without blocking, but say so: a silent skip here is exactly how
            // `cache.history` went unenforced for so long. `debug`, not `warn`,
            // because a concurrent build of the same target is ordinary and this
            // fires per addr; the caller retries once, and anything it still
            // cannot take is reclaimed by the next write's trim or by `heph gc`.
            Ok(None) => {
                tracing::debug!(%addr, "post-write gc contended");
                TrimOutcome::Contended
            }
            Err(e) => {
                tracing::debug!(error = %format!("{e:#}"), %addr, "post-write gc try_lock_target");
                TrimOutcome::Failed
            }
        }
    }

    /// Drain one request's batch of deferred post-write trims.
    ///
    /// Runs on the background cleaner thread, from `DeferredTrims::drop`. Three
    /// bounded attempts per target and **at most one sleep for the whole batch**:
    ///
    /// 1. one pass over the batch;
    /// 2. an *immediate* re-probe of whatever came back contended — free, and
    ///    it wins whenever the release edge (see [`TRIM_RETRY_DELAY`]) landed
    ///    between the two probes;
    /// 3. only if that still loses: sleep once, and try that subset a final
    ///    time.
    ///
    /// Never a loop, and never a blocking `write`: either would trade a
    /// recoverable skip for an unbounded stall of the bookkeeping lane, which
    /// gates process exit. The same job then deletes superseded blobs, which
    /// does loop and waits for its deletes to commit: what bounds that, and
    /// what stops it, is [`Engine::reclaim_superseded`]'s to say.
    ///
    /// `delay` is [`TRIM_RETRY_DELAY`] in production, carried in by the request
    /// (`DeferredTrims::retry_delay_nanos`) rather than read from the constant
    /// here — so a test can widen the window it has to release a guard in instead
    /// of racing 25ms on a loaded runner. A flaky test here gets quarantined, and
    /// then the retry has no coverage at all.
    pub(crate) fn run_trim_batch_with_delay(
        &self,
        trims: impl IntoIterator<Item = (Addr, u32, String)>,
        delay: Duration,
    ) -> TrimBatchReport {
        let mut report = TrimBatchReport::default();

        // Nothing to flush before the first pass: the release edge is the
        // memoizer's abort cascade, which this thread cannot force and does
        // not need to — see [`TRIM_RETRY_DELAY`]. The passes below are what
        // absorb its being asynchronous to us.

        // Consumed lazily; the `Vec` is allocated only if something is contended
        // and is *moved* into, never cloned into. Not pre-sized: the expected
        // subset is a straggler or two, and reserving the whole batch would cost
        // the full footprint on every run with a single one.
        let mut contended: Vec<(Addr, u32, String)> = Vec::new();
        for trim in trims {
            report.batch += 1;
            self.attempt_trim(trim, &mut report, &mut contended);
        }
        if contended.is_empty() {
            // The overwhelmingly common case: no retry, and so no sleep. The
            // delay is charged only to a run that actually lost a lock.
            return report;
        }
        report.retried = contended.len();

        // Re-probe *before* sleeping. The release edge is asynchronous to this
        // thread (see above), so a guard whose owner was torn down during the
        // first pass may already be free. One non-blocking `flock` per
        // contended addr to find out is a good trade against sleeping 25ms.
        let mut delayed: Vec<(Addr, u32, String)> = Vec::new();
        for trim in contended {
            self.attempt_trim(trim, &mut report, &mut delayed);
        }
        if delayed.is_empty() {
            return report;
        }
        report.delayed = delayed.len();

        // A slower release edge, then: give it one bounded wait and a final
        // attempt.
        std::thread::sleep(delay);

        for (addr, keep, hashin) in delayed {
            match self.trim_contained(&addr, keep, &hashin) {
                TrimOutcome::Settled { removed, bytes } => {
                    report.removed += removed;
                    report.bytes = report.bytes.saturating_add(bytes);
                }
                TrimOutcome::Contended => {
                    report.still_contended += 1;
                    // Only worth printing when it is *not* us: `holder_pid`
                    // reports whoever holds the gateway or last held it, and this
                    // process stamps it on its own acquires, so our own pid here
                    // is the uninformative default rather than a finding.
                    let holder = self.result_lock().holder_pid(&addr);
                    tracing::debug!(
                        %addr,
                        other_holder_pid = ?holder.filter(|p| *p != std::process::id()),
                        "post-write gc still contended after retry; history not enforced this run",
                    );
                }
                TrimOutcome::Failed => report.failed += 1,
            }
        }

        report
    }

    /// One attempt, folding a settled or failed outcome into `report` and
    /// moving a contended one onto `again` for the next pass — moved, not
    /// cloned, so a batch that never contends allocates nothing beyond the
    /// (empty) `Vec`.
    fn attempt_trim(
        &self,
        trim: (Addr, u32, String),
        report: &mut TrimBatchReport,
        again: &mut Vec<(Addr, u32, String)>,
    ) {
        match self.trim_contained(&trim.0, trim.1, &trim.2) {
            TrimOutcome::Settled { removed, bytes } => {
                report.removed += removed;
                report.bytes = report.bytes.saturating_add(bytes);
            }
            TrimOutcome::Contended => again.push(trim),
            TrimOutcome::Failed => report.failed += 1,
        }
    }

    /// One trim with its panic contained.
    ///
    /// The cleaner's own `catch_unwind` wraps the whole job, so an uncontained
    /// panic here would discard every trim after it with nothing to say which
    /// one it was. A panicked trim reports [`TrimOutcome::Failed`], never
    /// `Contended` — retrying it would only panic again, and charge the whole
    /// batch the delay for the privilege.
    fn trim_contained(&self, addr: &Addr, keep: u32, hashin: &str) -> TrimOutcome {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.try_trim_after_write(addr, keep, hashin)
        })) {
            Ok(outcome) => outcome,
            Err(_) => {
                tracing::error!(%addr, "post-write gc trim panicked, continuing");
                TrimOutcome::Failed
            }
        }
    }

    /// Sweep the whole local cache in two phases.
    ///
    /// **Phase 1 (resolve)** decides each target's fate — `Orphan` (spec no
    /// longer resolves), `Trim(history)`, or `Skip` (resolution failed) — under a
    /// *single shared* request state. Resolution executes shared, uncacheable
    /// deps (e.g. `_golist`, `go.mod`); memoizing across the whole sweep runs
    /// each a handful of times instead of once per dependent target — otherwise
    /// GC would re-create the very (tmp-keyed) revisions it is trying to reclaim.
    /// The read guards resolution takes live in that request state and are
    /// released when it drops at the end of phase 1.
    ///
    /// **Phase 2 (apply)** acquires each target's target lock and trims/deletes revisions not being read.
    /// It does *no* resolution and holds no request state, so a per-addr write
    /// lock can never invert against a read lock the sweep still holds (the
    /// deadlock that a one-state sweep would hit). Targets are independent
    /// (distinct addrs → distinct locks) and processed with bounded concurrency.
    ///
    /// A per-target failure is logged and counted (`GcStats::errored`), never
    /// aborts the sweep, and every task is joined before the next step.
    pub async fn gc_all(self: Arc<Self>, rs: Arc<RequestState>) -> Result<GcStats> {
        let decisions = Arc::clone(&self).gc_resolve_decisions(&rs).await;

        // Targets whose resolution failed are left untouched but still counted.
        let mut stats = GcStats {
            errored: decisions
                .iter()
                .filter(|(_, d)| matches!(d, Decision::Skip))
                .count(),
            ..GcStats::default()
        };

        let applied = decisions.into_iter().filter(|(_, decision)| {
            let skip = matches!(decision, Decision::Skip);
            if skip {
                // Skipped target: count already recorded; advance the explored
                // count without taking its lock. Emitted as the sweep reaches
                // it, so the events keep the decisions' order.
                emit_target_swept(&rs, 0, 0);
            }
            !skip
        });
        let mut superseded: Vec<(Addr, String)> = Vec::new();
        bounded_join(
            applied,
            self.fan_out,
            |(addr, decision)| {
                let engine = Arc::clone(&self);
                let crs = rs.clone();
                async move {
                    let mut out = Arc::clone(&engine).gc_apply(crs, &addr, decision).await;
                    if let Ok(out) = &mut out
                        && out.kept > 0
                    {
                        out.superseded = engine.superseded_revisions(&addr).await;
                    }
                    (addr, out)
                }
            },
            |joined| {
                if let Ok((addr, Ok(out))) = &joined {
                    superseded.extend(out.superseded.iter().map(|h| (addr.clone(), h.clone())));
                }
                fold_gc_outcome(joined, &rs, &mut stats);
            },
        )
        .await;

        // One pass at a time, whatever the fan-out: each hold keeps every
        // resolution on this home waiting.
        if !superseded.is_empty() {
            let engine = Arc::clone(&self);
            let ctoken = rs.ctoken().clone();
            let reclaimed = hcore::blocking::run(move || {
                engine.reclaim_superseded(
                    superseded,
                    BusyHome::DeleteOld,
                    TRIM_RETRY_DELAY,
                    &|| !ctoken.is_cancelled(),
                )
            })
            .await;
            tracing::debug!(?reclaimed, "gc: superseded blobs");
            rs.emit(crate::engine::event::BuildEventKind::GcReplacedBlobsSwept {
                removed: reclaimed.blobs,
                bytes_removed: reclaimed.bytes,
                revisions_left: reclaimed.busy,
            });
            stats.bytes_removed = stats.bytes_removed.saturating_add(reclaimed.bytes);
            stats.errored += reclaimed.failed;
        }

        // Prune the shared filesystem-walk cache: drop rows untouched past the
        // TTL and rows whose path no longer exists. Best-effort — a prune failure
        // never fails the artifact GC.
        let walker = self.walker.clone();
        match hcore::blocking::run(move || walker.prune(hwalk::cached_walker::DEFAULT_TTL, true))
            .await
        {
            Ok(n) => stats.fswalk_rows_removed = n,
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "fswalk prune failed"),
        }

        // Clear staged read-only inputs — a pure cache, re-materialized on
        // demand — respecting each entry's advisory lock.
        let engine = Arc::clone(&self);
        let (stage_removed, stage_bytes) = hcore::blocking::run(move || engine.gc_stage()).await;
        stats.stage_entries_removed = stage_removed;
        stats.bytes_removed = stats.bytes_removed.saturating_add(stage_bytes);

        // Invocation sandboxes a SIGKILLed heph left; a live one holds its
        // `.owner` lock and is skipped.
        let sandbox_root = self.home.join(hcore::sandbox_layout::SANDBOX_DIR);
        stats.invoke_sandboxes_removed =
            hcore::blocking::run(move || crate::engine::invoke_sandbox::sweep_all(&sandbox_root))
                .await;

        // Run logs of hephs that have ended (or were killed): a live one
        // holds its directory's lock and is skipped.
        stats.run_log_dirs_removed = hcore::blocking::run(self.run_logs.sweeper()).await;

        // Last, so the pages every deletion above freed are returned too.
        // Never fatal: the sweep's work is done whether the file shrinks or not.
        let engine = Arc::clone(&self);
        let ctoken = rs.ctoken().clone();
        let compacted = hcore::blocking::run(move || {
            engine
                .sqlite_writes
                .compact_for_gc(Box::new(move || !ctoken.is_cancelled()))
        })
        .await;
        match compacted {
            Ok(report) => {
                rs.emit(cache_db_event(&report));
                stats.cache_db = Some(report);
            }
            Err(e) => {
                let detail = format!("{e:#}");
                tracing::warn!(error = %detail, "cache.db vacuum failed");
                rs.emit(BuildEventKind::GcCacheDb {
                    file_bytes: 0,
                    wal_bytes: 0,
                    live_bytes: 0,
                    free_bytes: 0,
                    mode: String::new(),
                    action: "failed".to_string(),
                    freed_bytes: 0,
                    needed_bytes: 0,
                    available_bytes: 0,
                    detail: Some(detail),
                });
            }
        }

        Ok(stats)
    }

    /// The end-of-request reclaim, run by the deferred trim batch once it has
    /// removed something: vacuum `cache.db` if it is `INCREMENTAL` and the
    /// [`ReclaimPolicy`](crate::engine::ReclaimPolicy) says it is due. Never
    /// fails the run; a failure is logged and the next request tries again.
    pub(crate) fn reclaim_cache_db_after_trim(&self) {
        match self.sqlite_writes.reclaim_after_trim() {
            Ok(report) => {
                if report.action != CompactAction::Unchanged {
                    tracing::debug!(
                        action = ?report.action,
                        file_bytes = report.after.file_bytes,
                        free_bytes = report.after.free_bytes,
                        "cache.db reclaimed after the history trim",
                    );
                }
            }
            Err(e) => tracing::warn!(
                error = %format!("{e:#}"),
                "cache.db reclaim after the history trim failed; the next request retries",
            ),
        }
    }

    /// Phase 1: resolve every cached target's [`Decision`] under one shared,
    /// memoizing request state, with bounded concurrency. Resolution failures
    /// become [`Decision::Skip`] (logged), never aborting. The shared state — and
    /// every read lock resolution took — is dropped before this returns, so phase
    /// 2's write locks are safe.
    async fn gc_resolve_decisions(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
    ) -> Vec<(Addr, Decision)> {
        let resolve_rs = self.sweep_resolve_state(rs);
        let addrs = match self.cached_addrs("gc", "resolving") {
            Ok(a) => a,
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "gc: listing cache targets failed");
                return Vec::new();
            }
        };

        let mut decisions: Vec<(Addr, Decision)> = Vec::new();
        bounded_join(
            addrs,
            self.fan_out,
            |addr| {
                let engine = Arc::clone(&self);
                let rrs = resolve_rs.clone();
                async move {
                    let d = engine.gc_decide(rrs, &addr).await;
                    (addr, d)
                }
            },
            |joined| match joined {
                Ok(entry) => decisions.push(entry),
                // Logged and dropped — the target is simply left untouched in
                // phase 2.
                Err(join_err) => {
                    tracing::warn!(error = %join_err, "gc: resolve task panicked, skipping target")
                }
            },
        )
        .await;

        decisions
        // `resolve_rs` drops here → releases every read lock resolution took.
    }

    /// The request state a sweep resolves targets under before it takes any
    /// write lock — gc's phase 1, `clean`'s graph selection, the failure-slot
    /// sweep. Private to the sweep (no fail-fast, no approval), sharing the
    /// caller's event sink and background-work counter.
    ///
    /// **It exists to avoid a deadlock, and only works if the caller drops it
    /// before deleting.** Resolving executes shared deps, and each execution
    /// leaves a riding *read* lock in the state that performed it, released
    /// only when that state drops. A delete takes the addr's *write* lock. Do
    /// both on one state and a target whose read the resolution still holds
    /// deadlocks against its own write. So: resolve under this state, drop it,
    /// then delete.
    ///
    /// It also suppresses deferred trims. The executions resolution performs
    /// would otherwise record post-write trims that fire when this state drops
    /// — concurrently with the write locks the sweep then takes. The sweep is
    /// the authoritative trim; it does not need a second one racing it.
    pub(super) fn sweep_resolve_state(self: &Arc<Self>, rs: &RequestState) -> Arc<RequestState> {
        let resolve_rs = self.new_state_full(
            false,
            rs.events_sender(),
            rs.bg_pending(),
            Self::DEFAULT_LOG_TAIL_LINES,
            None,
        );
        resolve_rs.suppress_deferred_trims();
        resolve_rs
    }

    /// Every addr the local cache holds an entry for, streamed from its own
    /// enumeration. `who` prefixes the warnings; `then` says what the caller
    /// does with a listing that fails mid-stream (`"resolving"`, `"cleaning"`):
    /// the addrs seen so far are still yielded, and the stream ends. A key that
    /// does not parse as an addr is logged and skipped.
    ///
    /// An error opening the enumeration is returned for the caller to handle.
    pub(super) fn cached_addrs(
        &self,
        who: &'static str,
        then: &'static str,
    ) -> Result<impl Iterator<Item = Addr> + use<>> {
        let targets = self.local_cache.list_targets()?;
        Ok(targets
            .map_while(move |target| match target {
                Ok(k) => Some(k),
                Err(e) => {
                    tracing::warn!(
                        who,
                        then,
                        error = %format!("{e:#}"),
                        "listing targets failed mid-stream; going on with what was seen"
                    );
                    None
                }
            })
            .filter_map(move |addr_key| match parse_addr(&addr_key) {
                Ok(a) => Some(a),
                Err(e) => {
                    tracing::warn!(
                        who,
                        addr = %addr_key,
                        error = %format!("{e:#}"),
                        "skip unparseable cache addr"
                    );
                    None
                }
            }))
    }

    /// Resolve one target's [`Decision`]. Never errors: a resolution failure maps
    /// to [`Decision::Skip`] (logged) so the sweep keeps going.
    async fn gc_decide(self: Arc<Self>, rrs: Arc<RequestState>, addr: &Addr) -> Decision {
        match Arc::clone(&self).get_spec(rrs.clone(), addr).await {
            Err(e) if downcast_chain_ref::<TargetNotFoundError>(&e).is_some() => Decision::Orphan,
            Err(e) => {
                tracing::warn!(%addr, error = %format!("{e:#}"), "gc: get_spec failed, skipping target");
                Decision::Skip
            }
            Ok(_) => match self.get_direct_def(rrs, addr).await {
                Ok(def) => Decision::Trim(def.target_def.cache.history),
                Err(e) => {
                    tracing::warn!(%addr, error = %format!("{e:#}"), "gc: get_def failed, skipping target");
                    Decision::Skip
                }
            },
        }
    }

    /// The revisions of `addr` that keep superseded blobs. A failure is logged:
    /// the next sweep looks again.
    async fn superseded_revisions(self: &Arc<Self>, addr: &Addr) -> Vec<String> {
        let (engine, a) = (Arc::clone(self), addr.clone());
        let found = hcore::blocking::run(move || {
            let mut hashins = engine
                .local_cache
                .list_target_entries(&a)
                .with_context(|| format!("list the cached revisions of {a}"))?;
            let mut failed = None;
            hashins.retain(|hashin| {
                engine.has_superseded(&a, hashin).unwrap_or_else(|e| {
                    failed = Some(e);
                    false
                })
            });
            if let Some(e) = failed {
                tracing::warn!(addr = %a, error = %format!("{e:#}"), "gc: looking for superseded blobs");
            }
            anyhow::Ok(hashins)
        })
        .await;
        found.unwrap_or_else(|e| {
            tracing::warn!(%addr, error = %format!("{e:#}"), "gc: looking for superseded blobs");
            Vec::new()
        })
    }

    /// Phase 2: apply a resolved [`Decision`].
    ///
    /// First does a *cheap, unlocked* revision count. A target that is already
    /// within budget — a live target with `count <= history`, or an orphan with
    /// no entries — has nothing to delete, so it is returned without ever taking
    /// the per-addr write lock. That lock's file open/`unlink`/close churn is the
    /// dominant cost of a steady-state sweep (profiled ~31% of gc CPU when
    /// nothing was freed), so skipping it for already-clean targets is the big
    /// lever. The skip is race-safe: skipping deletes nothing, so no lock is
    /// needed; a revision a build adds after the check is reclaimed next sweep.
    ///
    /// Only when work is actually needed is the write lock acquired
    /// (`acquire_with_notice` surfaces a contended lock as a TUI notice) and the
    /// entry set re-listed under it (authoritative — it may have changed since
    /// the unlocked pre-check).
    async fn gc_apply(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        decision: Decision,
    ) -> Result<TargetOutcome> {
        let pre = self
            .local_cache
            .list_target_entries(addr)
            .with_context(|| format!("gc: list entries for {addr}"))?;
        let needs_lock = match decision {
            Decision::Orphan => !pre.is_empty(),
            Decision::Trim(history) => pre.len() as u32 > history,
            Decision::Skip => false,
        };
        if !needs_lock {
            // Nothing to delete — retained as-is, no lock taken.
            let kept = if matches!(decision, Decision::Orphan) {
                0
            } else {
                pre.len()
            };
            return Ok(TargetOutcome {
                removed: 0,
                kept,
                ..TargetOutcome::default()
            });
        }

        let guard = self
            .acquire_with_notice(
                &rs,
                addr,
                None,
                self.result_lock().lock_target(addr, rs.ctoken()),
            )
            .await?;

        let hashins = self
            .local_cache
            .list_target_entries(addr)
            .with_context(|| format!("gc: list entries for {addr}"))?;

        // Everything below deletes, and `LocalCache::delete` parks the calling
        // thread until the sqlite writer thread commits its batch. `gc_apply` is a
        // plain `tokio::spawn`ed task and phase 2 runs `fan_out` of them at
        // once, so parking here parks that many runtime workers on a batch commit —
        // taking the reactor, the timer wheel and the TUI with them. Onto the
        // blocking pool, where parking a thread is the contract. The write guard
        // moves in with the job so the lock still spans every delete it covers.
        let engine = Arc::clone(&self);
        let addr_owned = addr.clone();
        match decision {
            Decision::Orphan => {
                // Every revision goes — except one still being read, which
                // `trim_addr_history` keeps (see there). The target counts as an
                // orphan removed only once nothing of it is left.
                let (removed, kept, bytes) = hcore::blocking::run(move || {
                    engine
                        .trim_addr_history(&guard, &addr_owned, &hashins, 0, None)
                        .with_context(|| format!("gc: drop orphan {addr_owned}"))
                })
                .await?;
                Ok(TargetOutcome {
                    removed,
                    kept,
                    bytes,
                    orphan: kept == 0,
                    superseded: Vec::new(),
                })
            }
            Decision::Trim(history) => {
                let (removed, kept, bytes) = hcore::blocking::run(move || {
                    engine.trim_addr_history(&guard, &addr_owned, &hashins, history, None)
                })
                .await?;
                Ok(TargetOutcome {
                    removed,
                    kept,
                    bytes,
                    orphan: false,
                    superseded: Vec::new(),
                })
            }
            // Skipped targets never reach phase 2 (filtered in gc_all).
            Decision::Skip => Ok(TargetOutcome::default()),
        }
    }
}

/// Fold one finished phase-2 task into `stats`. Per-target errors (and task
/// panics) are logged and counted, never propagated, so the sweep continues.
/// Emits one `GcTargetSwept` per target so the TUI's "targets explored" count
/// advances even for failures.
fn fold_gc_outcome(
    joined: std::result::Result<(Addr, Result<TargetOutcome>), tokio::task::JoinError>,
    rs: &RequestState,
    stats: &mut GcStats,
) {
    match joined {
        Ok((_, Ok(o))) => {
            stats.revisions_removed += o.removed;
            stats.revisions_kept += o.kept;
            stats.bytes_removed = stats.bytes_removed.saturating_add(o.bytes);
            if o.orphan {
                stats.orphan_targets_removed += 1;
            }
            emit_target_swept(rs, o.removed, o.bytes);
        }
        Ok((addr, Err(e))) => {
            tracing::warn!(%addr, error = %format!("{e:#}"), "gc: target failed, continuing");
            stats.errored += 1;
            emit_target_swept(rs, 0, 0);
        }
        Err(join_err) => {
            // A panicked task must not take down the sweep.
            tracing::warn!(error = %join_err, "gc: target task panicked, continuing");
            stats.errored += 1;
        }
    }
}

/// Spawn `spawn(item)` for each of `items`, at most `limit` (at least 1) in
/// flight, and hand each finished task's join result to `fold` as it
/// completes. Returns once every task has been joined.
///
/// Every sweep (gc's two phases, `clean`, the failure-slot sweep) fans out
/// through this. Two properties they rely on:
///
/// - **Backpressure.** Before each spawn it waits for a slot, so a source that
///   yields far faster than the tasks finish — a big cache's enumeration, a
///   big graph — never queues the whole selection. `items` is pulled one at a
///   time: an item is pulled, then held until a slot is free for it, so at
///   most one item waits outside the set. A `limit` of 0 runs one at a time.
/// - **Abort on drop.** The tasks live in a [`JoinSet`], so dropping this
///   future (a cancelled command) aborts every task still waiting at an
///   await. Detaching them instead — `buffer_unordered` over spawned handles —
///   would let a dropped sweep go on deleting.
///
/// A task that panics reaches `fold` as an `Err`; the others keep going.
pub(super) async fn bounded_join<I, T, Fut>(
    items: I,
    limit: usize,
    mut spawn: impl FnMut(I::Item) -> Fut,
    mut fold: impl FnMut(std::result::Result<T, tokio::task::JoinError>),
) where
    I: IntoIterator,
    Fut: Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let limit = limit.max(1);
    let mut set = JoinSet::new();
    for item in items {
        while set.len() >= limit {
            if let Some(joined) = set.join_next().await {
                fold(joined);
            }
        }
        set.spawn(spawn(item));
    }
    while let Some(joined) = set.join_next().await {
        fold(joined);
    }
}

/// The `GcCacheDb` event for `report`: the file as the pass left it, and what
/// the pass did.
fn cache_db_event(report: &CompactReport) -> BuildEventKind {
    let s = &report.after;
    let (action, freed_bytes, needed_bytes, available_bytes, detail) = match &report.action {
        CompactAction::Unchanged => ("unchanged", 0, 0, 0, None),
        CompactAction::Vacuumed {
            freed_bytes,
            complete,
        } => (
            "vacuumed",
            *freed_bytes,
            0,
            0,
            (!complete).then(|| "stopped early; the next gc continues".to_string()),
        ),
        CompactAction::Converted { freed_bytes } => ("converted", *freed_bytes, 0, 0, None),
        CompactAction::SkippedLocked { reason } => (
            "skipped",
            0,
            0,
            0,
            Some(format!(
                "conversion needs the cache's migration lock: {reason}"
            )),
        ),
        CompactAction::SkippedNeedsSpace { short } => {
            let worst = short
                .iter()
                .max_by_key(|s| s.needed_bytes.saturating_sub(s.available_bytes));
            let detail = short
                .iter()
                .map(|s| {
                    format!(
                        "needs {} free in {}, has {}",
                        hcore::units::human_bytes(s.needed_bytes),
                        s.dir.display(),
                        hcore::units::human_bytes(s.available_bytes),
                    )
                })
                .collect::<Vec<_>>()
                .join("; ");
            (
                "skipped",
                0,
                worst.map_or(0, |s| s.needed_bytes),
                worst.map_or(0, |s| s.available_bytes),
                Some(detail),
            )
        }
    };
    // Steps that failed after the pages moved ride along with the action's
    // own detail; they never turn the pass into a failure.
    let detail = match (detail, report.notes.is_empty()) {
        (detail, true) => detail,
        (None, false) => Some(report.notes.join("; ")),
        (Some(d), false) => Some(format!("{d}; {}", report.notes.join("; "))),
    };
    BuildEventKind::GcCacheDb {
        file_bytes: s.file_bytes,
        wal_bytes: s.wal_bytes,
        live_bytes: s.live_bytes,
        free_bytes: s.free_bytes,
        mode: s.mode.as_str().to_string(),
        action: action.to_string(),
        freed_bytes,
        needed_bytes,
        available_bytes,
        detail,
    }
}

/// Emit one `GcTargetSwept` so the TUI's "targets explored" count advances.
pub(super) fn emit_target_swept(rs: &RequestState, revisions_removed: usize, bytes_removed: u64) {
    rs.emit(crate::engine::event::BuildEventKind::GcTargetSwept {
        revisions_removed,
        bytes_removed,
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::cache_test_support::{addr, present, test_engine, wlock, write_revision};
    use crate::engine::local_cache::{
        EntryWriter, Existence, LocalCache, MANIFEST_V1, MANIFEST_V2, MANIFEST_V3, Manifest,
        ManifestArtifact, ManifestArtifactContentType, ManifestArtifactEncoding,
        ManifestArtifactType, ManifestV2, PendingWrite, SizedReader, TargetStream,
        is_manifest_name,
    };
    use crate::engine::local_cache_test_double::ForwardingCache;
    use hcore::hasync::StdCancellationToken;
    use std::io::Write as _;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// The most tasks `bounded_join` had running at once, over 20 items that
    /// each hold their slot across a sleep, and how many results it folded.
    async fn bounded_join_peak(limit: usize) -> (usize, usize) {
        let running = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut folded = 0;
        bounded_join(
            0..20,
            limit,
            |_| {
                let (running, peak) = (Arc::clone(&running), Arc::clone(&peak));
                async move {
                    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(now, Ordering::SeqCst);
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                    running.fetch_sub(1, Ordering::SeqCst);
                }
            },
            |joined| {
                joined.expect("task");
                folded += 1;
            },
        )
        .await;
        (peak.load(Ordering::SeqCst), folded)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bounded_join_runs_exactly_limit_at_once() {
        assert_eq!(bounded_join_peak(3).await, (3, 20));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn bounded_join_with_a_zero_limit_runs_one_at_a_time() {
        assert_eq!(bounded_join_peak(0).await, (1, 20));
    }

    /// Engine whose durable cache spills any blob over `spill` bytes to the FS
    /// store, so GC tests can exercise reclaiming filesystem-spilled blobs
    /// without writing megabytes.
    fn test_engine_spill(spill: u64) -> (Arc<Engine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config {
            parallelism: None,
            spill_threshold_bytes: spill,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (Arc::new(engine), dir)
    }

    /// A cache that reproduces the one asymmetry the post-write trim depends on,
    /// deterministically.
    ///
    /// On the real sqlite backend `exists` waits for an in-flight write of its key
    /// (`PendingTracker::wait_if_pending`) and `list_target_entries` — a plain
    /// `SELECT DISTINCT hashin` — does not. So a revision whose manifest write is
    /// still queued is *invisible to an enumeration and visible to a barrier*, and
    /// nothing in a CI log distinguishes a trim that skipped because of that from
    /// a trim that skipped because the target really was within budget.
    ///
    /// `queued` names such revisions: each is filtered out of every enumeration
    /// until an `exists` on its manifest clears it, exactly as a real
    /// `wait_if_pending` would, and is reported by `existence` as
    /// [`Existence::Queued`] — the non-blocking answer the budget decision uses.
    /// Everything else is forwarded to a genuine sqlite cache, so the trim under
    /// test is running against the real backend.
    ///
    /// The *asymmetry itself* — that the real `exists` waits and the real
    /// `list_target_entries` does not — is not taken on trust from this double.
    /// It is pinned directly against `LocalCacheSQLite` by
    /// `queued_write_is_invisible_to_list_target_entries_and_awaited_by_exists`,
    /// and against the tiers above it by `LocalCacheMem` /  `LocalCacheSpill`'s
    /// own delegation tests. Without those, a double like this one would be free
    /// to assert a property the backend had stopped having.
    struct QueuedWriteCache {
        inner: Arc<dyn LocalCache>,
        /// `(addr, hashin)` of every revision whose write is "in flight".
        queued: std::sync::Mutex<Vec<(String, String)>>,
        barrier_reads: Arc<AtomicUsize>,
    }

    impl QueuedWriteCache {
        /// Hide `hashin` from enumerations until it is barriered.
        ///
        /// Consumed by *any* `exists` on that manifest — including the one inside
        /// `write_revision` and the one inside `present`. So setup writes must
        /// happen before `queue`, and `present` probes after any `barrier_reads`
        /// assertion, or the test silently stops testing anything.
        fn queue(&self, addr: &Addr, hashin: &str) {
            self.queued
                .lock()
                .expect("queued")
                .push((addr.format(), hashin.to_string()));
        }

        /// Whether `(addr, hashin)` is still in flight. Observes; never clears.
        fn is_queued(&self, addr: &Addr, hashin: &str) -> bool {
            self.queued
                .lock()
                .expect("queued")
                .iter()
                .any(|(a, h)| *a == addr.format() && h == hashin)
        }

        /// Drop `(addr, hashin)` from the in-flight set, the way a completed
        /// write does. Returns whether it was there.
        fn land(&self, addr: &Addr, hashin: &str) -> bool {
            let mut q = self.queued.lock().expect("queued");
            let before = q.len();
            q.retain(|(a, h)| !(*a == addr.format() && h == hashin));
            q.len() != before
        }
    }

    impl LocalCache for QueuedWriteCache {
        fn reader(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<SizedReader> {
            self.inner.reader(addr, hashin, name)
        }
        fn writer(
            &self,
            addr: &Addr,
            hashin: &str,
            name: &str,
        ) -> anyhow::Result<Box<dyn EntryWriter>> {
            self.inner.writer(addr, hashin, name)
        }
        // The in-flight revision is one this version wrote, so its manifest —
        // and the post-write barrier's key — is `MANIFEST_CURRENT`.
        fn exists(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
            if name == MANIFEST_CURRENT {
                self.barrier_reads.fetch_add(1, Ordering::SeqCst);
                // The wait: once this returns, the write has landed and every
                // later enumeration sees it.
                self.land(addr, hashin);
            }
            self.inner.exists(addr, hashin, name)
        }
        fn existence(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<Existence> {
            // Reports the queue, never waits on it, and never clears it — the
            // whole point of `existence` is that it settles nothing.
            if name == MANIFEST_CURRENT && self.is_queued(addr, hashin) {
                return Ok(Existence::Queued(PendingWrite::new(std::future::ready(()))));
            }
            self.inner.existence(addr, hashin, name)
        }
        /// Mirrors *this* layer's `exists`, as the trait requires — not
        /// `inner`'s. The bytes really are in the sqlite cache underneath (the
        /// writes are forwarded), so a blind delegation would answer `true` for
        /// a revision this double is pretending is still in flight, and the
        /// asymmetry the double exists to model would only hold for `exists`
        /// and `existence`. Committed-only, so no `land` and no
        /// `barrier_reads`: this settles nothing and waits for nothing.
        fn exists_committed(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<bool> {
            if name == MANIFEST_CURRENT && self.is_queued(addr, hashin) {
                return Ok(false);
            }
            self.inner.exists_committed(addr, hashin, name)
        }
        fn stored_size(
            &self,
            addr: &Addr,
            hashin: &str,
            name: &str,
        ) -> anyhow::Result<Option<u64>> {
            self.inner.stored_size(addr, hashin, name)
        }
        fn delete(&self, addr: &Addr, hashin: &str, name: &str) -> anyhow::Result<()> {
            self.inner.delete(addr, hashin, name)
        }
        fn list_targets(&self) -> anyhow::Result<TargetStream> {
            self.inner.list_targets()
        }
        fn list_target_entries(&self, addr: &Addr) -> anyhow::Result<Vec<String>> {
            let mut entries = self.inner.list_target_entries(addr)?;
            let q = self.queued.lock().expect("queued");
            entries.retain(|e| !q.iter().any(|(a, h)| *a == addr.format() && h == e));
            Ok(entries)
        }
        fn list_entry_names(&self, addr: &Addr, hashin: &str) -> anyhow::Result<Vec<String>> {
            self.inner.list_entry_names(addr, hashin)
        }
        fn seekable_reader(
            &self,
            addr: &Addr,
            hashin: &str,
            name: &str,
        ) -> anyhow::Result<Option<Box<dyn hcore::hartifactcontent::ReadSeek + Send>>> {
            self.inner.seekable_reader(addr, hashin, name)
        }
        fn file_path(&self, addr: &Addr, hashin: &str, name: &str) -> Option<std::path::PathBuf> {
            self.inner.file_path(addr, hashin, name)
        }
    }

    /// Engine whose cache can hide just-written revisions from enumerations.
    /// `cache.barrier_reads` is the manifest-barrier counter.
    fn test_engine_queued() -> (Arc<Engine>, Arc<QueuedWriteCache>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let cache = Arc::new(QueuedWriteCache {
            inner: Arc::clone(&engine.local_cache),
            queued: std::sync::Mutex::new(Vec::new()),
            barrier_reads: Arc::new(AtomicUsize::new(0)),
        });
        engine.local_cache = Arc::clone(&cache) as Arc<dyn LocalCache>;
        (Arc::new(engine), cache, dir)
    }

    /// Engine whose cache counts manifest barrier/recency reads. Returns the two
    /// counters alongside it.
    fn test_engine_counting() -> (
        Arc<Engine>,
        Arc<AtomicUsize>,
        Arc<AtomicUsize>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let barrier_reads = Arc::new(AtomicUsize::new(0));
        let manifest_reads = Arc::new(AtomicUsize::new(0));
        // Counts the two cache round-trips the post-write trim must not make
        // when the target is already inside its history budget: the write
        // barrier (`exists` on the manifest key) and the per-revision recency
        // reads (`reader` on the manifest key, one per revision). Everything
        // else is forwarded verbatim to the real backend, so the target under
        // test is a genuine sqlite cache rather than a stub.
        //
        // Reads count every manifest name, misses included: a probe of a v1
        // manifest that is not there is still a round-trip. The barrier is on
        // `MANIFEST_CURRENT`, the name of the revision this version just wrote.
        engine.local_cache = Arc::new(
            ForwardingCache::new(Arc::clone(&engine.local_cache))
                .on_reader({
                    let manifest_reads = Arc::clone(&manifest_reads);
                    move |_, _, name| {
                        if is_manifest_name(name) {
                            manifest_reads.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                })
                .on_exists({
                    let barrier_reads = Arc::clone(&barrier_reads);
                    move |_, _, name| {
                        if name == MANIFEST_CURRENT {
                            barrier_reads.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                }),
        );
        (Arc::new(engine), barrier_reads, manifest_reads, dir)
    }

    #[tokio::test]
    async fn trim_keeps_newest_and_deletes_artifacts() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out_x.tar"]);
        write_revision(&engine, &a, "h2", 200, &["out_x.tar"]);
        write_revision(&engine, &a, "h3", 300, &["out_x.tar"]);

        let guard = wlock(&engine, &a).await;
        let hashins = engine.local_cache.list_target_entries(&a).expect("hashins");
        let (removed, kept, bytes) = engine
            .trim_addr_history(&guard, &a, &hashins, 1, None)
            .expect("trim");

        assert_eq!((removed, kept), (2, 1));
        // Each trimmed revision held one 4-byte artifact (manifest size).
        assert_eq!(bytes, 8);
        assert!(present(&engine, &a, "h3"), "newest revision kept");
        assert!(!present(&engine, &a, "h1"));
        assert!(!present(&engine, &a, "h2"));
        // The trimmed revision's artifacts are deleted too, not just the manifest.
        assert!(
            !engine
                .local_cache
                .exists(&a, "h1", "out_x.tar")
                .expect("exists")
        );
    }

    #[tokio::test]
    async fn trim_history_two_keeps_two_newest() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        write_revision(&engine, &a, "h3", 300, &["o.tar"]);

        let guard = wlock(&engine, &a).await;
        let hashins = engine.local_cache.list_target_entries(&a).expect("hashins");
        let (removed, kept, _bytes) = engine
            .trim_addr_history(&guard, &a, &hashins, 2, None)
            .expect("trim");

        assert_eq!((removed, kept), (1, 2));
        assert!(present(&engine, &a, "h3"));
        assert!(present(&engine, &a, "h2"));
        assert!(!present(&engine, &a, "h1"), "oldest dropped");
    }

    #[tokio::test]
    async fn trim_protects_named_revision() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "old", 100, &["o.tar"]);
        write_revision(&engine, &a, "new", 300, &["o.tar"]);

        // keep=1 would normally drop "old", but protecting it keeps both.
        let guard = wlock(&engine, &a).await;
        let hashins = engine.local_cache.list_target_entries(&a).expect("hashins");
        let (removed, kept, _bytes) = engine
            .trim_addr_history(&guard, &a, &hashins, 1, Some("old"))
            .expect("trim");

        assert_eq!((removed, kept), (0, 2));
        assert!(present(&engine, &a, "new"));
        assert!(present(&engine, &a, "old"), "protected revision survives");
    }

    /// A revision something is still reading — another command riding its
    /// artifacts — is not garbage yet: the trim keeps it and takes the rest,
    /// instead of either deleting it from under the reader or giving up on the
    /// whole target.
    #[tokio::test]
    async fn trim_keeps_a_revision_that_is_being_read() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        write_revision(&engine, &a, "h3", 300, &["o.tar"]);

        let _riding = engine
            .result_lock()
            .read(&a, "h1", &StdCancellationToken::new())
            .await
            .expect("read");
        let guard = wlock(&engine, &a).await;
        let hashins = engine.local_cache.list_target_entries(&a).expect("hashins");
        let (removed, kept, _bytes) = engine
            .trim_addr_history(&guard, &a, &hashins, 1, None)
            .expect("trim");

        assert_eq!((removed, kept), (1, 2));
        assert!(
            present(&engine, &a, "h1"),
            "the revision being read survives"
        );
        assert!(!present(&engine, &a, "h2"), "the idle stale revision goes");
        assert!(present(&engine, &a, "h3"));
    }

    #[tokio::test]
    async fn try_trim_after_write_trims_when_lock_free() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);

        assert_eq!(
            engine.try_trim_after_write(&a, 1, "h2"),
            TrimOutcome::Settled {
                removed: 1,
                bytes: 4
            },
            "the outcome carries what it reclaimed, not just that it ran",
        );

        assert!(present(&engine, &a, "h2"), "just-written revision kept");
        assert!(!present(&engine, &a, "h1"), "stale revision trimmed");
    }

    #[tokio::test]
    async fn try_trim_after_write_skips_when_lock_held() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);

        // Hold the target lock, as a build would; the non-blocking trim must skip.
        let ctoken = StdCancellationToken::new();
        let _held = engine
            .result_lock()
            .lock_target(&a, &ctoken)
            .await
            .expect("write lock");

        assert_eq!(
            engine.try_trim_after_write(&a, 1, "h2"),
            TrimOutcome::Contended,
            "a held lock is contention, the one outcome worth retrying",
        );

        assert!(
            present(&engine, &a, "h1"),
            "contended lock → nothing trimmed"
        );
        assert!(present(&engine, &a, "h2"));
    }

    /// The no-op case — a target rebuilt while still inside its history budget —
    /// must cost exactly one unlocked enumeration. No write barrier, no manifest
    /// recency reads: those only exist to decide *what* to delete, and there is
    /// nothing to delete.
    #[tokio::test]
    async fn try_trim_after_write_skips_reads_when_within_budget() {
        let (engine, barrier_reads, manifest_reads, _dir) = test_engine_counting();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // Setup wrote and barriered its own revisions; only the trim is measured.
        barrier_reads.store(0, Ordering::SeqCst);
        manifest_reads.store(0, Ordering::SeqCst);

        // 2 revisions, history 2 → within budget, nothing to trim. `Settled`,
        // not `Contended`: the lock was never asked for, so a retry has nothing
        // to win and must not be charged the delay for it.
        assert_eq!(
            engine.try_trim_after_write(&a, 2, "h2"),
            TrimOutcome::SETTLED_NOTHING,
        );

        assert_eq!(
            barrier_reads.load(Ordering::SeqCst),
            0,
            "within budget: no post-write barrier read"
        );
        assert_eq!(
            manifest_reads.load(Ordering::SeqCst),
            0,
            "within budget: no per-revision manifest read"
        );
        assert!(present(&engine, &a, "h1"), "nothing trimmed");
        assert!(present(&engine, &a, "h2"));
    }

    /// The mirror of the above: over budget, the trim *does* pay for the
    /// per-revision recency reads. Without this the skip assertion could pass on a
    /// trim that had stopped working entirely.
    ///
    /// Still no barrier read: setup barriered its own writes, so the pre-count
    /// already contains `h2` and there is nothing to order against. The case that
    /// *does* barrier is the test below.
    #[tokio::test]
    async fn try_trim_after_write_reads_manifests_when_over_budget() {
        let (engine, barrier_reads, manifest_reads, _dir) = test_engine_counting();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        barrier_reads.store(0, Ordering::SeqCst);
        manifest_reads.store(0, Ordering::SeqCst);

        engine.try_trim_after_write(&a, 1, "h2");

        assert_eq!(
            barrier_reads.load(Ordering::SeqCst),
            1,
            "over budget: the just-written manifest is barriered once, under the lock"
        );
        assert_eq!(
            manifest_reads.load(Ordering::SeqCst),
            5,
            "over budget: one recency read per revision, plus the artifact lists \
             of the one revision actually deleted (its v3 manifest, and the probes \
             for the v2 and v1 ones an older heph may have left beside it)"
        );
        assert!(!present(&engine, &a, "h1"), "stale revision trimmed");
    }

    /// **A pre-count that cannot see its own revision must not be believed.**
    ///
    /// `list_target_entries` is a plain `SELECT DISTINCT` with no
    /// `wait_if_pending` — unlike `exists`, which waits — so the revision this
    /// trim was handed can still be queued in the sqlite writer and absent from
    /// the count. Then `pre.len() <= keep` fires on a target that is genuinely
    /// over budget and the trim returns having never asked for the lock: not
    /// `Contended`, so #222's retry deliberately never revisits it ("the lock was
    /// never asked for, so there is nothing for a retry to win" — true for a
    /// within-budget target, false for a stale count). `cache.history` silently
    /// goes unenforced for the run, and the log is identical to the legitimate
    /// case.
    ///
    /// Constructed, not raced: [`QueuedWriteCache`] hides `h2` from every
    /// enumeration until the manifest barrier runs, which is exactly what the real
    /// backend does while a write sits in the queue. Drop the `existence`
    /// correction and this fails every time rather than one run in N.
    #[tokio::test]
    async fn try_trim_after_write_counts_a_revision_its_pre_count_cannot_see() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // `h2` is this run's write and its commit is not yet observable to an
        // unbarriered enumeration. Queued *after* the setup writes, whose own
        // `exists` barriers would consume it.
        cache.queue(&a, "h2");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // Uncorrected the count is `["h1"]`, `1 <= keep`, and the answer is
        // SETTLED_NOTHING with `h1` still on disk.
        assert_eq!(
            engine.try_trim_after_write(&a, 1, "h2"),
            TrimOutcome::Settled {
                removed: 1,
                bytes: 4
            },
            "a queued revision is still a revision: the target is over budget",
        );
        assert_eq!(
            cache.barrier_reads.load(Ordering::SeqCst),
            1,
            "the budget decision used the non-blocking `existence`; the one \
             barrier is the `exists` under the lock"
        );
        assert!(!present(&engine, &a, "h1"), "the stale revision is trimmed");
        assert!(present(&engine, &a, "h2"), "the just-written one is kept");
    }

    /// A revision that is queued but *within* budget must not be trimmed, and
    /// must not park the cleaner thread finding that out.
    ///
    /// This is the case the earlier shape of this fix mispriced: barriering
    /// before the budget decision made every within-budget target wait on the
    /// sqlite writer's whole backlog, on the thread that gates process exit.
    /// `existence` reports the queue instead of blocking on it.
    #[tokio::test]
    async fn try_trim_after_write_counts_a_queued_revision_without_barriering() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        cache.queue(&a, "h2");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // 2 revisions (one of them invisible to the enumeration), history 2.
        assert_eq!(
            engine.try_trim_after_write(&a, 2, "h2"),
            TrimOutcome::SETTLED_NOTHING,
            "the queued revision counts, so the target is inside its budget",
        );
        assert_eq!(
            cache.barrier_reads.load(Ordering::SeqCst),
            0,
            "within budget: nothing is deleted, so nothing waits on the writer"
        );
        assert!(present(&engine, &a, "h1"), "nothing trimmed");
    }

    /// Only *our* revision is corrected for. Another writer's in-flight write
    /// stays uncounted — that undercount is the pre-existing, non-systematic one
    /// the unlocked count has always tolerated, and correcting it would mean
    /// waiting on a writer this call knows nothing about.
    #[tokio::test]
    async fn try_trim_after_write_corrects_only_for_its_own_write() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        write_revision(&engine, &a, "h3", 300, &["o.tar"]);
        // Ours, and a foreign writer's.
        cache.queue(&a, "h3");
        cache.queue(&a, "h1");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // Visible: ["h2"]. Ours (h3) is corrected in, h1 is not → count 2 > 1.
        assert_eq!(
            engine.try_trim_after_write(&a, 1, "h3"),
            TrimOutcome::Settled {
                removed: 1,
                bytes: 4
            },
            "corrected for h3 only; h1 stays invisible and is not counted",
        );
        assert!(present(&engine, &a, "h3"), "the written revision is kept");
    }

    /// A write we were handed that never landed is *said out loud* in the count,
    /// not silently trimmed around. `existence` answering `Committed(false)`
    /// means the writer thread dropped it; the count then genuinely has one fewer
    /// revision, and the trim must behave as though it does.
    #[tokio::test]
    async fn try_trim_after_write_does_not_invent_a_revision_that_never_landed() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        // "h2" was never written at all: not in the enumeration, not queued,
        // not committed.
        cache.barrier_reads.store(0, Ordering::SeqCst);

        assert_eq!(
            engine.try_trim_after_write(&a, 1, "h2"),
            TrimOutcome::SETTLED_NOTHING,
            "one real revision against keep=1: nothing to do",
        );
        assert_eq!(
            cache.barrier_reads.load(Ordering::SeqCst),
            0,
            "no lock, so no barrier"
        );
        assert!(present(&engine, &a, "h1"));
    }

    /// Take `addr`'s target lock synchronously, the way the trim itself asks for
    /// it. Synchronous on purpose: these tests model the cleaner thread, which
    /// has no tokio runtime.
    fn hold_write(engine: &Engine, addr: &Addr) -> TargetGuard {
        engine
            .result_lock()
            .try_lock_target(addr)
            .expect("try_lock_target")
            .expect("lock must be free")
    }

    /// Two revisions of `name`, the older one over any `keep = 1` budget.
    fn two_revisions(engine: &Engine, name: &str) -> Addr {
        let a = addr(name);
        write_revision(engine, &a, "h1", 100, &["o.tar"]);
        write_revision(engine, &a, "h2", 200, &["o.tar"]);
        a
    }

    /// **The point of the retry.** A target whose write lock is held when the
    /// batch first reaches it must still be trimmed once the guard lands.
    ///
    /// Constructed, not raced. Batch order is load-bearing: `busy` is probed
    /// first and `sentinel` second, so `sentinel`'s stale revision disappearing
    /// *proves* the first pass already asked for `busy`'s lock and lost it. Only
    /// then is the guard released, inside the (deliberately wide) delay. With no
    /// retry there is no later attempt and `busy` keeps its stale revision.
    ///
    /// That ordering is a property of the `Vec` this test passes, not of
    /// production — `DeferredTrims` hands over an `FxHashMap` whose iteration
    /// order is arbitrary.
    ///
    /// `thread::scope` rather than a detached `spawn`: on an assertion failure
    /// the scope still joins the worker, so it cannot outlive the `TempDir` it is
    /// deleting out of.
    #[test]
    fn trim_batch_retries_the_contended_subset_and_reclaims() {
        let (engine, _dir) = test_engine();
        let busy = two_revisions(&engine, "busy");
        let sentinel = two_revisions(&engine, "sentinel");

        let mut held = Some(hold_write(&engine, &busy));
        let batch = vec![
            (busy.clone(), 1, "h2".to_string()),
            (sentinel.clone(), 1, "h2".to_string()),
        ];

        let report = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                // Wide enough that releasing the guard below is never a race
                // against the clock; the production constant is banded
                // separately.
                engine.run_trim_batch_with_delay(batch, Duration::from_secs(2))
            });

            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while present(&engine, &sentinel, "h1") {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the first pass never reached the sentinel",
                );
                std::thread::sleep(Duration::from_millis(2));
            }
            assert!(
                present(&engine, &busy, "h1"),
                "the first pass must have lost the contended target's lock",
            );

            drop(held.take());
            worker.join().expect("trim batch thread")
        });

        assert!(
            !present(&engine, &busy, "h1"),
            "a later attempt must reclaim the revision the first pass could not",
        );
        assert!(
            present(&engine, &busy, "h2"),
            "the just-written revision is still protected on the retry",
        );
        assert_eq!(
            (report.batch, report.retried, report.still_contended),
            (2, 1, 0),
            "exactly the contended target was retried, and it succeeded: {report:?}",
        );
        assert_eq!(
            report.removed, 2,
            "both stale revisions reclaimed: {report:?}"
        );
    }

    /// The batch lane, with a revision the enumeration cannot see — the shape
    /// `e2e::cache_history_is_enforced_by_the_end_of_the_run` actually runs.
    ///
    /// Every other assertion about the invisible-revision case calls
    /// `try_trim_after_write` directly. This one goes through
    /// `run_trim_batch_with_delay`, which is what `DeferredTrims::drop` submits
    /// and what the flaking test exercises: without the `existence` correction the
    /// batch reports `removed: 0` and the run ends with `cache.history`
    /// unenforced, exactly as CI sees it.
    #[test]
    fn trim_batch_reclaims_a_target_whose_revision_is_still_queued() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // Queued after the setup writes, whose `exists` barriers would consume it.
        cache.queue(&a, "h2");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        let report = engine.run_trim_batch_with_delay(
            vec![(a.clone(), 1, "h2".to_string())],
            Duration::from_millis(1),
        );

        assert_eq!(
            (
                report.batch,
                report.removed,
                report.still_contended,
                report.failed
            ),
            (1, 1, 0, 0),
            "the batch reclaimed the stale revision on its first pass: {report:?}",
        );
        assert_eq!(
            report.retried, 0,
            "an invisible revision is not contention and must not spend the \
             batch's one delay: {report:?}",
        );
        assert_eq!(
            cache.barrier_reads.load(Ordering::SeqCst),
            1,
            "barriered once, under the lock, on the single attempt that ran"
        );
        assert!(!present(&engine, &a, "h1"), "the stale revision is trimmed");
        assert!(present(&engine, &a, "h2"), "the just-written one is kept");
    }

    /// The retry re-enumerates under the lock it newly acquired rather than
    /// reusing anything decided before the delay, and it still protects the
    /// revision the request wrote.
    ///
    /// `keep = 1` is what makes that second half load-bearing: a revision written
    /// during the delay sorts newest and takes the only budgeted slot, so the
    /// recorded `written_hashin` survives *only* because it is passed as
    /// `protect`. Dropping `protect` deletes a revision the request is still
    /// handing out.
    #[test]
    fn trim_batch_retry_sees_revisions_written_during_the_delay() {
        let (engine, _dir) = test_engine();
        let busy = two_revisions(&engine, "busy");
        let sentinel = two_revisions(&engine, "sentinel");

        let mut held = Some(hold_write(&engine, &busy));
        let batch = vec![
            (busy.clone(), 1, "h2".to_string()),
            (sentinel.clone(), 1, "h2".to_string()),
        ];

        let report = std::thread::scope(|scope| {
            let worker =
                scope.spawn(|| engine.run_trim_batch_with_delay(batch, Duration::from_secs(2)));

            // Same ordered-batch signal as above. Watched through the cache
            // rather than through the lock — asking for the sentinel's lock here
            // would contend the pass under test for it.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while present(&engine, &sentinel, "h1") {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the first pass never reached the sentinel",
                );
                std::thread::sleep(Duration::from_millis(2));
            }

            // A third party lands a newer revision while the batch waits.
            write_revision(&engine, &busy, "h3", 300, &["o.tar"]);
            drop(held.take());
            worker.join().expect("trim batch thread")
        });

        assert_eq!(report.retried, 1, "{report:?}");
        assert_eq!(report.still_contended, 0, "{report:?}");
        assert!(
            present(&engine, &busy, "h3"),
            "a revision written during the delay is enumerated and kept as newest",
        );
        assert!(
            present(&engine, &busy, "h2"),
            "the recorded written revision is protected even though it is no longer newest",
        );
        assert!(
            !present(&engine, &busy, "h1"),
            "the oldest revision is still reclaimed",
        );
    }

    /// A batch that loses nothing must not pay the delay. This is the common
    /// case — every clean run — so the cost has to be zero, not small.
    #[test]
    fn trim_batch_pays_nothing_when_nothing_is_contended() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "a");
        let b = two_revisions(&engine, "b");

        // A delay this long is never survivable if the delayed pass is entered.
        let delay = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let report = engine.run_trim_batch_with_delay(
            vec![
                (a.clone(), 1, "h2".to_string()),
                (b.clone(), 1, "h2".to_string()),
            ],
            delay,
        );

        assert!(
            started.elapsed() < delay,
            "an uncontended batch must not sleep",
        );
        assert_eq!(
            (report.batch, report.retried, report.delayed, report.failed),
            (2, 0, 0, 0),
            "{report:?}",
        );
        assert_eq!((report.removed, report.bytes), (2, 8), "{report:?}");
        assert!(!present(&engine, &a, "h1"));
        assert!(!present(&engine, &b, "h1"));
    }

    /// An empty batch costs nothing at all. Pinned here rather than relying on
    /// `DeferredTrims::drop`'s own early return, which is a different guard in a
    /// different file.
    #[test]
    fn trim_batch_is_free_when_empty() {
        let (engine, _dir) = test_engine();
        let delay = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let report = engine.run_trim_batch_with_delay(Vec::new(), delay);
        assert!(started.elapsed() < delay);
        assert_eq!(
            (report.batch, report.retried, report.delayed, report.removed),
            (0, 0, 0, 0),
            "{report:?}",
        );
    }

    /// One delayed attempt, not a loop. A target whose lock is held for the whole
    /// batch is given up on — and the elapsed time proves it was given up after
    /// exactly one wait, which the counts alone cannot: a three-attempt loop
    /// reports identical counts.
    #[test]
    fn trim_batch_gives_up_after_a_single_delay() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "a");
        let b = two_revisions(&engine, "b");

        let _ha = hold_write(&engine, &a);
        let _hb = hold_write(&engine, &b);

        let delay = Duration::from_millis(300);
        let started = std::time::Instant::now();
        let report = engine.run_trim_batch_with_delay(
            vec![
                (a.clone(), 1, "h2".to_string()),
                (b.clone(), 1, "h2".to_string()),
            ],
            delay,
        );
        let elapsed = started.elapsed();

        assert_eq!(
            (
                report.batch,
                report.retried,
                report.delayed,
                report.still_contended
            ),
            (2, 2, 2, 2),
            "the counts are per *target*, and both stayed contended throughout: {report:?}",
        );
        assert!(
            elapsed >= delay,
            "the delayed pass must have waited: {elapsed:?}"
        );
        assert!(
            elapsed < delay * 2,
            "a second wait means this is a loop, not one delayed attempt: {elapsed:?}",
        );
        assert!(
            present(&engine, &a, "h1"),
            "nothing trimmed under contention"
        );
        assert!(present(&engine, &b, "h1"));
        assert_eq!(report.removed, 0, "{report:?}");
    }

    /// A trim that fails while *holding* the lock is not contention: waiting
    /// cannot help, and charging the batch a delay for it would turn a permanent
    /// fault into a per-run cost that reads as flakiness.
    #[test]
    fn trim_batch_does_not_retry_a_failure() {
        let a = addr("t");
        // A blob that cannot be deleted makes `trim_addr_history` fail with the
        // lock held — `Failed`, not `Contended`.
        let (engine, _dir) = test_engine_over(|c| c.fails_delete(|_, hashin, _| hashin == "h1"));
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);

        let delay = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let report =
            engine.run_trim_batch_with_delay(vec![(a.clone(), 1, "h2".to_string())], delay);

        assert!(
            started.elapsed() < delay,
            "a failure must not charge the batch the retry delay",
        );
        assert_eq!(
            (report.batch, report.retried, report.failed),
            (1, 0, 1),
            "{report:?}",
        );
    }

    /// The same for a lock that cannot be *asked for* at all. An `Err` from
    /// `try_write` is not evidence that a holder exists, so there is nothing for
    /// a wait to win — the batch must charge no delay and report `failed`, not
    /// `still_contended`, so an operator is not sent looking for a concurrent
    /// `heph` that is not there.
    ///
    /// Provoked by replacing the lock directory with a regular file, so creating
    /// the per-addr lock file fails with `ENOTDIR` — which, unlike a permission
    /// bit, also holds when the suite runs as root.
    #[test]
    fn trim_batch_does_not_retry_an_unaskable_lock() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "t");

        let lock_dir = engine.home.join("lock");
        std::fs::remove_dir_all(&lock_dir).expect("remove lock dir");
        std::fs::write(&lock_dir, b"not a directory").expect("write file over lock dir");

        let delay = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let report =
            engine.run_trim_batch_with_delay(vec![(a.clone(), 1, "h2".to_string())], delay);

        assert!(
            started.elapsed() < delay,
            "an unaskable lock must not charge the batch the retry delay",
        );
        assert_eq!(
            (
                report.batch,
                report.retried,
                report.still_contended,
                report.failed
            ),
            (1, 0, 0, 1),
            "{report:?}",
        );
    }

    /// An uncontended batch settles on its first pass: no retry, no delay,
    /// and the revision is reclaimed. This is the overwhelmingly common case,
    /// and the timing bound is what keeps the delay from ever being charged
    /// to a run that lost nothing.
    #[test]
    fn trim_batch_settles_without_delay_when_nothing_is_contended() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "t");

        let delay = Duration::from_secs(30);
        let started = std::time::Instant::now();
        let report =
            engine.run_trim_batch_with_delay(vec![(a.clone(), 1, "h2".to_string())], delay);

        assert!(
            started.elapsed() < delay,
            "an uncontended batch must not charge the delay",
        );
        assert_eq!(
            (report.retried, report.delayed, report.removed),
            (0, 0, 1),
            "{report:?}",
        );
        assert!(!present(&engine, &a, "h1"));
    }

    /// A guard released while the batch sleeps is recovered by the final
    /// attempt — the case the delay exists to buy.
    ///
    /// **Timed, because nothing else is left to drive.** The batch used to be
    /// steppable: each phase flushed the blocking pool's backstop, so a waker
    /// that released on its Nth wake named exactly which flush recovered the
    /// guard. With the flushes gone the batch has no in-process hook at all —
    /// it probes, re-probes and sleeps behind a single synchronous call — so
    /// the release edge can only be placed in time.
    ///
    /// The margins are therefore wide rather than tight, in both directions:
    /// the two probes before the sleep are a pair of `flock` attempts plus a
    /// revision count (tens of microseconds, unloaded), and they get 500ms;
    /// the release then has 1.5s of the sleep left to land in. An earlier
    /// 50ms/3s version of this test failed once under a concurrent `lint`,
    /// where the probes lost their scheduling slice and the guard was already
    /// free by the first one — the failure this widening is sized against.
    #[test]
    fn trim_batch_recovers_a_guard_released_during_the_delay() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "t");

        let guard = hold_write(&engine, &a);
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            drop(guard);
        });
        let report = engine.run_trim_batch_with_delay(
            vec![(a.clone(), 1, "h2".to_string())],
            Duration::from_secs(2),
        );
        releaser.join().expect("releaser thread");

        assert_eq!(
            (
                report.retried,
                report.delayed,
                report.still_contended,
                report.removed
            ),
            (1, 1, 0, 1),
            "contended through both probes, reclaimed by the delayed attempt: {report:?}",
        );
        assert!(!present(&engine, &a, "h1"));
    }

    /// The delay is exit latency paid by every run whose contention outlives
    /// the re-probe, so it is held to a band rather than left to drift. Below ~10ms it
    /// cannot cover a scheduler hop on a loaded runner and the wait is theatre;
    /// above ~50ms it is a visible stall after the user already has their output,
    /// on the thread that also owes every queued sandbox rmdir.
    #[test]
    fn trim_retry_delay_stays_in_its_band() {
        assert!(
            (Duration::from_millis(10)..=Duration::from_millis(50)).contains(&TRIM_RETRY_DELAY),
            "TRIM_RETRY_DELAY is {TRIM_RETRY_DELAY:?}; re-justify it before moving it out of band",
        );
    }

    #[tokio::test]
    async fn gc_all_drops_orphan_target_entries() {
        let (engine, _dir) = test_engine();
        // No provider knows this addr → get_spec yields TargetNotFoundError.
        let a = addr("ghost");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine).gc_all(rs).await.expect("gc_all");

        assert_eq!(stats.orphan_targets_removed, 1);
        assert_eq!(stats.revisions_removed, 2);
        assert_eq!(stats.revisions_kept, 0);
        // Two revisions × one 4-byte artifact each.
        assert_eq!(stats.bytes_removed, 8);
        assert!(!present(&engine, &a, "h1"));
        assert!(!present(&engine, &a, "h2"));
    }

    /// An orphan revision something is still reading survives the sweep — `heph
    /// gc` neither deletes it from under the reader nor waits on it — and the
    /// target is not counted as removed until a later sweep takes the rest.
    #[tokio::test]
    async fn gc_all_keeps_a_read_orphan_revision_until_released() {
        let (engine, _dir) = test_engine();
        let a = addr("ghost");
        write_revision(&engine, &a, "read", 100, &["o.tar"]);
        write_revision(&engine, &a, "idle", 200, &["o.tar"]);

        let riding = engine
            .result_lock()
            .read(&a, "read", &StdCancellationToken::new())
            .await
            .expect("read");
        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all");
        assert_eq!(stats.orphan_targets_removed, 0, "something of it is left");
        assert_eq!((stats.revisions_removed, stats.revisions_kept), (1, 1));
        assert!(present(&engine, &a, "read"));
        assert!(!present(&engine, &a, "idle"));

        drop(riding);
        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all");
        assert_eq!(stats.orphan_targets_removed, 1);
        assert!(!present(&engine, &a, "read"));
    }

    #[tokio::test]
    async fn gc_all_processes_many_targets_concurrently() {
        let (engine, _dir) = test_engine();
        for i in 0..8 {
            let a = addr(&format!("ghost{i}"));
            write_revision(&engine, &a, "h1", 100, &["o.tar"]);
            write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        }

        let rs = engine.new_state();
        let stats = Arc::clone(&engine).gc_all(rs).await.expect("gc_all");

        // Every target is visited and reclaimed regardless of fan-out order.
        assert_eq!(stats.orphan_targets_removed, 8);
        assert_eq!(stats.revisions_removed, 16);
        assert_eq!(stats.errored, 0);
    }

    #[tokio::test]
    async fn gc_all_keeps_going_when_a_target_fails() {
        let bad = addr("bad");
        let (engine, _dir) = test_engine_over({
            let bad = bad.clone();
            move |c| c.fails_delete(move |a, _, _| *a == bad)
        });
        // Healthy orphan: must still be reclaimed.
        let good = addr("good");
        write_revision(&engine, &good, "h1", 100, &["o.tar"]);

        // Broken orphan: its deletion fails. The sweep must record the error
        // and carry on, not abort.
        write_revision(&engine, &bad, "h1", 100, &["o.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .gc_all(rs)
            .await
            .expect("gc_all completes despite a failing target");

        assert!(
            stats.errored >= 1,
            "expected the bad target counted: {stats:?}"
        );
        assert!(
            !present(&engine, &good, "h1"),
            "healthy orphan reclaimed despite the other target failing"
        );
    }

    /// End-to-end: a revision whose artifact spilled to the FS blob store is
    /// fully reclaimed by an orphan sweep — the large blob is no longer readable
    /// through the cache after GC, proving `delete` reached the FS backend.
    #[tokio::test]
    async fn gc_reclaims_fs_spilled_blob() {
        // Threshold 16B; the artifact below is well over it, so it spills to FS.
        let (engine, _dir) = test_engine_spill(16);
        let a = addr("ghost"); // unknown to any provider → orphan on sweep
        let big = vec![0xABu8; 4096];

        let name = "out_big.tar";
        {
            let mut w = engine.local_cache.writer(&a, "h1", name).expect("writer");
            w.write_all(&big).expect("write blob");
            w.commit().expect("commit blob");
        }
        let manifest = ManifestV2 {
            version: "1.0.0".to_string(),
            target: a.format(),
            created_at_nanos: 100,
            hashin: "h1".to_string(),
            artifacts: vec![ManifestArtifact {
                hashout: "ho".to_string(),
                group: String::new(),
                name: name.to_string(),
                size: big.len() as u64,
                r#type: ManifestArtifactType::Output,
                content_type: ManifestArtifactContentType::Tar,
                encoding: ManifestArtifactEncoding::None,
            }],
        };
        {
            let mut w = engine
                .local_cache
                .writer(&a, "h1", MANIFEST_V1)
                .expect("manifest writer");
            borsh::to_writer(&mut w, &manifest).expect("write manifest");
            w.commit().expect("commit manifest");
        }
        // Barrier + precondition: both the spilled blob and the manifest must
        // have landed before GC. `gc_all` enumerates targets via `list_targets`
        // on a fresh read connection that does *not* wait on in-flight writes, so
        // without barriering the manifest write the sweep can observe zero
        // targets and reclaim nothing (raced on linux).
        assert!(engine.local_cache.exists(&a, "h1", name).expect("exists"));
        assert!(present(&engine, &a, "h1"), "manifest landed before GC");

        let rs = engine.new_state();
        let stats = Arc::clone(&engine).gc_all(rs).await.expect("gc_all");

        assert_eq!(stats.orphan_targets_removed, 1);
        assert_eq!(stats.revisions_removed, 1);
        assert_eq!(stats.bytes_removed, big.len() as u64);
        // The FS-spilled blob and its manifest are gone from the cache.
        assert!(!engine.local_cache.exists(&a, "h1", name).expect("exists"));
        assert!(!present(&engine, &a, "h1"));
    }

    /// Create a stage entry `<home>/stage/<group>/<hash>/blob` plus its
    /// `<hash>.ready` witness, returning the entry dir.
    fn stage_entry(engine: &Engine, group: &str, hash: &str) -> std::path::PathBuf {
        let gdir = engine.home.join("stage").join(group);
        let entry = gdir.join(hash);
        std::fs::create_dir_all(&entry).expect("mkdir stage entry");
        std::fs::write(entry.join("blob"), b"staged-bytes").expect("write blob");
        std::fs::write(gdir.join(format!("{hash}.ready")), b"").expect("ready");
        entry
    }

    #[tokio::test]
    async fn gc_all_clears_stage() {
        let (engine, _dir) = test_engine();
        let staged = stage_entry(&engine, "__pkg_ghost", "abcd");

        let rs = engine.new_state();
        let stats = Arc::clone(&engine).gc_all(rs).await.expect("gc_all");

        assert_eq!(stats.stage_entries_removed, 1);
        assert!(!staged.exists(), "stage cleared by sweep");
    }

    #[tokio::test]
    async fn gc_apply_skips_when_within_history() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);

        // 1 revision, history 2 → nothing to trim. The lock is never taken; the
        // revision is retained.
        let rs = engine.new_state();
        let out = Arc::clone(&engine)
            .gc_apply(rs, &a, Decision::Trim(2))
            .await
            .expect("apply");

        assert_eq!((out.removed, out.kept), (0, 1));
        assert!(present(&engine, &a, "h1"), "revision within budget kept");
    }

    #[tokio::test]
    async fn gc_apply_trims_when_over_history() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        write_revision(&engine, &a, "h3", 300, &["o.tar"]);

        // 3 revisions, history 1 → over budget, lock taken, trims to newest.
        let rs = engine.new_state();
        let out = Arc::clone(&engine)
            .gc_apply(rs, &a, Decision::Trim(1))
            .await
            .expect("apply");

        assert_eq!((out.removed, out.kept), (2, 1));
        assert!(present(&engine, &a, "h3"), "newest kept");
        assert!(!present(&engine, &a, "h1"));
    }

    /// Store `data` for `(addr, hashin, name)` encoded as `encoding`, through
    /// the same writer `cache_locally` uses, and commit it.
    fn write_encoded(
        engine: &Engine,
        a: &Addr,
        hashin: &str,
        name: &str,
        encoding: &ManifestArtifactEncoding,
        data: &[u8],
    ) {
        let mut w = crate::engine::cache_codec::open_writer(
            &*engine.local_cache,
            a,
            hashin,
            name,
            encoding,
        )
        .expect("writer");
        w.write_all(data).expect("write blob");
        w.commit().expect("commit blob");
    }

    /// A Tar output `name` of `size` decoded bytes.
    fn tar_artifact(name: &str, size: u64, encoding: ManifestArtifactEncoding) -> ManifestArtifact {
        ManifestArtifact {
            hashout: "ho".to_string(),
            group: String::new(),
            name: name.to_string(),
            size,
            r#type: ManifestArtifactType::Output,
            content_type: ManifestArtifactContentType::Tar,
            encoding,
        }
    }

    /// One manifest, `manifest_name`, naming `artifact` alone, in that name's
    /// layout. A v3 one records a host path.
    fn write_manifest(
        engine: &Engine,
        a: &Addr,
        hashin: &str,
        manifest_name: &str,
        version: &str,
        artifact: ManifestArtifact,
    ) {
        let manifest = ManifestV2 {
            version: version.to_string(),
            target: a.format(),
            created_at_nanos: 100,
            hashin: hashin.to_string(),
            artifacts: vec![artifact],
        };
        let mut w = engine
            .local_cache
            .writer(a, hashin, manifest_name)
            .expect("manifest writer");
        if manifest_name == MANIFEST_V3 {
            let v3 = Manifest {
                host_paths: vec!["/nix/store/x".to_string()],
                ..Manifest::from(manifest)
            };
            borsh::to_writer(&mut w, &v3).expect("write manifest");
        } else {
            borsh::to_writer(&mut w, &manifest).expect("write manifest");
        }
        w.commit().expect("commit manifest");
    }

    /// [`test_engine`], over its real cache wrapped by `wrap`.
    fn test_engine_over(
        wrap: impl FnOnce(ForwardingCache) -> ForwardingCache,
    ) -> (Arc<Engine>, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let inner = Arc::clone(&engine.local_cache);
        engine.local_cache = Arc::new(wrap(ForwardingCache::new(inner)));
        (Arc::new(engine), dir)
    }

    fn put(engine: &Engine, a: &Addr, hashin: &str, name: &str, data: &[u8]) {
        let mut w = engine.local_cache.writer(a, hashin, name).expect("writer");
        w.write_all(data).expect("write");
        w.commit().expect("commit");
    }

    fn names(engine: &Engine, a: &Addr, hashin: &str) -> Vec<String> {
        let mut names = engine
            .local_cache
            .list_entry_names(a, hashin)
            .expect("list names");
        names.sort();
        names
    }

    /// A revision with a manifest this version cannot read is kept whole: what
    /// it names is unknown. It neither fails the target's trim nor takes the
    /// place of a revision within the budget.
    #[tokio::test]
    async fn a_revision_with_an_unreadable_manifest_is_left_alone() {
        for (manifest, bytes) in [
            ("manifest-v4.borsh", b"a newer heph's".as_slice()),
            (MANIFEST_V3, b"not a valid borsh manifest"),
        ] {
            let (engine, _dir) = test_engine();
            let a = addr("t");
            put(&engine, &a, "h1", "v3.g0123456789abcdef.o.raw", b"blob");
            put(&engine, &a, "h1", manifest, bytes);
            write_revision(&engine, &a, "h2", 100, &["o.tar"]);
            write_revision(&engine, &a, "h3", 200, &["o.tar"]);
            let before = names(&engine, &a, "h1");
            assert_eq!(before.len(), 2);

            let entry = engine.gc_entry(&a, "h1").expect("gc_entry");
            assert!(
                matches!(&entry, GcEntry::Unreadable(why) if why.contains(manifest)),
                "{entry:?}"
            );
            engine.try_trim_after_write(&a, 1, "h3");

            assert_eq!(names(&engine, &a, "h1"), before, "{manifest}");
            assert!(!present(&engine, &a, "h2"), "{manifest}: h2 is trimmed");
            assert!(present(&engine, &a, "h3"), "{manifest}: h3 is kept");
        }
    }

    /// An uncacheable run's spilled blobs are in the durable cache while its
    /// manifest is in that run's memory: no other process can tell them from an
    /// orphan's, so they are kept. Persisted, it is a revision like any other.
    #[test]
    fn an_uncacheable_revision_without_a_manifest_is_left_alone() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        put(&engine, &a, "h1_123", "v3.g0123456789abcdef.o.raw", b"blob");
        assert_eq!(
            engine.gc_entry(&a, "h1_123").expect("gc_entry"),
            GcEntry::MaybeInUse
        );
        assert_eq!(names(&engine, &a, "h1_123").len(), 1);

        write_revision(&engine, &a, "h1_123", 100, &["o.tar"]);
        assert_eq!(
            engine.gc_entry(&a, "h1_123").expect("gc_entry"),
            GcEntry::Deleted { bytes: 8 }
        );
        assert!(names(&engine, &a, "h1_123").is_empty());
    }

    /// Everything stored under a revision goes with it, named or not and in
    /// either backend; and a revision of large blobs alone, cut short before
    /// its manifest, is found and collected.
    #[tokio::test]
    async fn blobs_no_manifest_names_are_collected() {
        let (engine, _dir) = test_engine_spill(16);
        let a = addr("t");
        let large = [7u8; 64];
        put(&engine, &a, "h1", "v3.g0123456789abcdef.o.raw", &large);
        put(&engine, &a, "h1", "v3.g0123456789abcdef.p.raw", b"p");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        put(&engine, &a, "h0", "v3.g0123456789abcdef.o.raw", &large);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);

        assert_eq!(
            engine.gc_entry(&a, "h1").expect("gc_entry"),
            GcEntry::Deleted { bytes: 69 }
        );
        assert!(names(&engine, &a, "h1").is_empty());

        engine.try_trim_after_write(&a, 1, "h2");
        assert!(names(&engine, &a, "h0").is_empty(), "FS-only orphan");
        assert!(present(&engine, &a, "h2"));
    }

    /// GC reports what it frees on disk: the stored, compressed bytes of a
    /// `Zstd` blob, not the decoded `size` its manifest records.
    #[test]
    fn gc_entry_reports_stored_bytes_of_a_compressed_blob() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        let decoded = vec![b'x'; 256 * 1024];
        let name = "out_.tar.zst";
        write_encoded(
            &engine,
            &a,
            "h1",
            name,
            &ManifestArtifactEncoding::Zstd,
            &decoded,
        );
        write_manifest(
            &engine,
            &a,
            "h1",
            MANIFEST_V2,
            crate::engine::local_cache::MANIFEST_V2_VERSION,
            tar_artifact(name, decoded.len() as u64, ManifestArtifactEncoding::Zstd),
        );
        let stored = engine
            .local_cache
            .stored_size(&a, "h1", name)
            .expect("stored size")
            .expect("blob present");
        assert!(
            stored < decoded.len() as u64,
            "a run of one byte compresses: stored {stored}"
        );

        let entry = engine.gc_entry(&a, "h1").expect("gc_entry");

        assert_eq!(
            entry,
            GcEntry::Deleted { bytes: stored },
            "GC reports the stored bytes it freed"
        );
        assert!(!present(&engine, &a, "h1"));
        assert!(!engine.local_cache.exists(&a, "h1", name).expect("exists"));
    }

    /// A revision both an older heph and this one wrote has two manifests, each
    /// naming its own blobs. Reads prefer v2; GC removes both manifests and both
    /// sets of blobs.
    #[test]
    fn revision_with_both_manifests_reads_v2_and_gc_removes_both() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        let (v1_name, v2_name) = ("a.tar", "a.tar.zst");
        let (v1_data, v2_data) = (b"older heph payload".as_slice(), b"v2 payload".as_slice());
        write_encoded(
            &engine,
            &a,
            "h1",
            v1_name,
            &ManifestArtifactEncoding::None,
            v1_data,
        );
        write_manifest(
            &engine,
            &a,
            "h1",
            MANIFEST_V1,
            "1.0.0",
            tar_artifact(
                v1_name,
                v1_data.len() as u64,
                ManifestArtifactEncoding::None,
            ),
        );
        write_encoded(
            &engine,
            &a,
            "h1",
            v2_name,
            &ManifestArtifactEncoding::Zstd,
            v2_data,
        );
        write_manifest(
            &engine,
            &a,
            "h1",
            MANIFEST_V2,
            crate::engine::local_cache::MANIFEST_V2_VERSION,
            tar_artifact(
                v2_name,
                v2_data.len() as u64,
                ManifestArtifactEncoding::Zstd,
            ),
        );

        let read = engine
            .read_manifest(&a, "h1")
            .expect("read manifest")
            .expect("manifest present");
        assert_eq!(read.artifacts[0].name, v2_name, "v2 is read first");

        engine.gc_entry(&a, "h1").expect("gc_entry");

        for name in [MANIFEST_V1, MANIFEST_V2, v1_name, v2_name] {
            assert!(
                !engine.local_cache.exists(&a, "h1", name).expect("exists"),
                "{name} must be deleted"
            );
        }
    }

    /// The bytes GC reports are the sum of what each blob stored, each blob
    /// counted once: one named by both manifests is not freed twice.
    #[test]
    fn gc_entry_sums_each_freed_blob_once() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        let (shared, own) = ("shared.tar", "own.tar.zst");
        write_encoded(
            &engine,
            &a,
            "h1",
            shared,
            &ManifestArtifactEncoding::None,
            b"in both manifests",
        );
        write_encoded(
            &engine,
            &a,
            "h1",
            own,
            &ManifestArtifactEncoding::Zstd,
            &[b'y'; 4096],
        );
        write_manifest(
            &engine,
            &a,
            "h1",
            MANIFEST_V1,
            "1.0.0",
            tar_artifact(shared, 17, ManifestArtifactEncoding::None),
        );
        // Two artifacts, which `write_manifest` does not write.
        let manifest = ManifestV2 {
            version: crate::engine::local_cache::MANIFEST_V2_VERSION.to_string(),
            target: a.format(),
            created_at_nanos: 100,
            hashin: "h1".to_string(),
            artifacts: vec![
                tar_artifact(shared, 17, ManifestArtifactEncoding::None),
                tar_artifact(own, 4096, ManifestArtifactEncoding::Zstd),
            ],
        };
        let mut w = engine
            .local_cache
            .writer(&a, "h1", MANIFEST_V2)
            .expect("manifest writer");
        borsh::to_writer(&mut w, &manifest).expect("write manifest");
        w.commit().expect("commit manifest");
        let stored: u64 = [shared, own]
            .iter()
            .map(|name| {
                engine
                    .local_cache
                    .stored_size(&a, "h1", name)
                    .expect("stored size")
                    .expect("blob present")
            })
            .sum();

        let entry = engine.gc_entry(&a, "h1").expect("gc_entry");

        assert_eq!(
            entry,
            GcEntry::Deleted { bytes: stored },
            "each blob's stored bytes, once"
        );
        for name in [MANIFEST_V1, MANIFEST_V2, shared, own] {
            assert!(
                !engine.local_cache.exists(&a, "h1", name).expect("exists"),
                "{name} must be deleted"
            );
        }
    }

    /// GC knows v3: a key holding a v1, a v2 and a v3 manifest, each naming its
    /// own blob, loses all six; the post-write barrier waits on the v3 manifest,
    /// the one this version writes; and a v3 write that left only its blob
    /// still has its manifest key deleted by the hedge.
    #[test]
    fn gc_handles_v3_and_barrier() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        let blobs = [
            (
                MANIFEST_V1,
                "1.0.0",
                "a.tar",
                ManifestArtifactEncoding::None,
            ),
            (
                MANIFEST_V2,
                crate::engine::local_cache::MANIFEST_V2_VERSION,
                "a.tar.zst",
                ManifestArtifactEncoding::Zstd,
            ),
            (
                MANIFEST_V3,
                crate::engine::local_cache::MANIFEST_V3_VERSION,
                "v3.a.tar.zst",
                ManifestArtifactEncoding::Zstd,
            ),
        ];
        for (manifest, version, blob, encoding) in &blobs {
            write_encoded(&engine, &a, "h1", blob, encoding, b"payload");
            write_manifest(
                &engine,
                &a,
                "h1",
                manifest,
                version,
                tar_artifact(blob, 7, encoding.clone()),
            );
        }
        let read = engine
            .read_manifest(&a, "h1")
            .expect("read manifest")
            .expect("manifest present");
        assert_eq!(read.artifacts[0].name, "v3.a.tar.zst", "v3 is read first");
        assert!(!read.host_paths.is_empty(), "the v3 layout was decoded");

        engine.gc_entry(&a, "h1").expect("gc_entry");
        for (manifest, _, blob, _) in &blobs {
            for name in [*manifest, *blob] {
                assert!(
                    !engine.local_cache.exists(&a, "h1", name).expect("exists"),
                    "{name} must be deleted"
                );
            }
        }

        // The barrier key is the name this version writes.
        assert_eq!(MANIFEST_CURRENT, MANIFEST_V3);
        let (counting, barrier_reads, _manifest_reads, _cdir) = test_engine_counting();
        write_revision(&counting, &a, "h1", 100, &["o.tar"]);
        write_revision(&counting, &a, "h2", 200, &["o.tar"]);
        assert!(
            counting
                .local_cache
                .exists(&a, "h2", MANIFEST_V3)
                .expect("exists"),
            "a revision this version writes is a v3 one"
        );
        barrier_reads.store(0, Ordering::SeqCst);
        counting.try_trim_after_write(&a, 1, "h2");
        assert_eq!(barrier_reads.load(Ordering::SeqCst), 1);
        assert!(!present(&counting, &a, "h1"), "stale revision trimmed");

        // A v3 write cut short after its blob: no manifest names it, and it is
        // deleted all the same.
        let deleted = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let hdir = tempfile::tempdir().expect("tempdir");
        let mut hedged = {
            let _rt = crate::engine::test_rt_enter();
            Engine::new(Config {
                parallelism: None,
                ..Config::for_tests(hdir.path())
            })
            .expect("engine")
        };
        hedged.local_cache = Arc::new(
            ForwardingCache::new(Arc::clone(&hedged.local_cache)).on_delete({
                let deleted = Arc::clone(&deleted);
                move |_, hashin, name| {
                    if hashin == "h3" {
                        deleted.lock().expect("lock").push(name.to_owned());
                    }
                }
            }),
        );
        write_encoded(
            &hedged,
            &a,
            "h3",
            "v3.o.tar.zst",
            &ManifestArtifactEncoding::Zstd,
            b"partial",
        );
        hedged.gc_entry(&a, "h3").expect("gc_entry");
        assert_eq!(
            *deleted.lock().expect("lock"),
            vec!["v3.o.tar.zst".to_owned()],
            "the blob no manifest names, and only that"
        );
    }

    // --- cache.db conversion and vacuum -----------------------------------

    use crate::engine::{CacheDbSpace, MaintenanceOverrides, VacuumMode};
    use std::time::Duration;

    fn db_pragma(path: &std::path::Path, name: &str) -> i64 {
        rusqlite::Connection::open(path)
            .expect("open cache.db")
            .query_row(&format!("PRAGMA {name}"), [], |r| r.get(0))
            .expect("read pragma")
    }

    /// The database's size on disk, main file plus WAL.
    fn db_bytes(path: &std::path::Path) -> u64 {
        let mut wal = path.as_os_str().to_owned();
        wal.push("-wal");
        std::fs::metadata(path).map_or(0, |m| m.len())
            + std::fs::metadata(&wal).map_or(0, |m| m.len())
    }

    /// An engine over a `cache.db` written by hand before it opens: schema
    /// version 1, `auto_vacuum` as `mode` (`NONE` is every database from before
    /// the switch), and ~1.3 MiB of rows inserted then deleted, so its pages
    /// are free. `free_space` overrides what the conversion's space check sees.
    fn engine_over_db(
        mode: &str,
        free_space: Option<u64>,
    ) -> (Arc<Engine>, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg = Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        };
        let db = cfg.home_dir.join("cache").join("cache.db");
        std::fs::create_dir_all(db.parent().expect("parent")).expect("cache dir");
        let conn = rusqlite::Connection::open(&db).expect("create cache.db");
        conn.execute_batch(&format!(
            "PRAGMA page_size = 8192;
             PRAGMA auto_vacuum = {mode};
             PRAGMA journal_mode = WAL;
             CREATE TABLE artifacts (
                 addr       TEXT NOT NULL,
                 hashin     TEXT NOT NULL,
                 name       TEXT NOT NULL,
                 data       BLOB NOT NULL,
                 written_at INTEGER,
                 PRIMARY KEY (addr, hashin, name)
             );
             CREATE INDEX idx_artifacts_addr_hashin ON artifacts (addr, hashin);
             PRAGMA user_version = 2;"
        ))
        .expect("schema");
        let blob = vec![0x5a_u8; 32 * 1024];
        for i in 0..40 {
            conn.execute(
                "INSERT INTO artifacts (addr, hashin, name, data) VALUES ('//bulk:x', 'h', ?1, ?2)",
                rusqlite::params![format!("b{i}"), blob],
            )
            .expect("insert");
        }
        conn.execute("DELETE FROM artifacts", []).expect("delete");
        drop(conn);
        assert!(db_pragma(&db, "freelist_count") >= 160, "pages left free");

        let _rt = crate::engine::test_rt_enter();
        let engine = Arc::new(Engine::new(cfg).expect("engine"));
        engine.set_cache_db_maintenance(MaintenanceOverrides {
            free_space,
            ..MaintenanceOverrides::default()
        });
        (engine, dir, db)
    }

    /// The `detail` of the `GcCacheDb` event for `report`.
    fn event_detail(report: &CompactReport) -> Option<String> {
        let BuildEventKind::GcCacheDb { detail, .. } = cache_db_event(report) else {
            panic!("a GcCacheDb event");
        };
        detail
    }

    /// Another process holding the migration lock past gc's wait skips the
    /// conversion, and the skip carries the lock's own error, not a guess.
    #[tokio::test]
    async fn gc_all_skips_the_conversion_while_the_migration_lock_is_held() {
        let (engine, _dir, db) = engine_over_db("NONE", Some(u64::MAX));
        engine.set_cache_db_maintenance(MaintenanceOverrides {
            free_space: Some(u64::MAX),
            migrate_lock_timeout: Some(Duration::from_millis(50)),
            ..MaintenanceOverrides::default()
        });
        let held = hwalk::migrate_lock::lock_migration(&db, Duration::from_secs(5))
            .expect("hold the migration lock");

        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all, even with the lock held");
        drop(held);

        let report = stats.cache_db.expect("cache.db pass reported");
        let CompactAction::SkippedLocked { reason } = &report.action else {
            panic!("expected SkippedLocked: {report:?}");
        };
        assert!(
            reason.contains("timed out") && reason.contains("-migrate.lock"),
            "{reason}"
        );
        assert_eq!(db_pragma(&db, "auto_vacuum"), 0, "still NONE");
        let detail = event_detail(&report).expect("a skip says why");
        assert!(detail.contains(reason.as_str()), "{detail}");
    }

    /// A gc cancelled before its vacuum is done stops at a chunk boundary:
    /// the pass reports `complete: false` and the event says so, free pages
    /// remain, nothing is recorded — and the next gc finishes the job.
    #[tokio::test]
    async fn a_cancelled_gc_vacuum_stops_early_and_the_next_one_finishes() {
        let (engine, _dir, db) = engine_over_db("INCREMENTAL", Some(0));
        let sidecar = crate::engine::cache_db_space::sidecar_path(&db);
        let free_before = db_pragma(&db, "freelist_count");
        let ctoken = StdCancellationToken::new();
        ctoken.cancel();

        let report = engine
            .sqlite_writes
            .compact_for_gc(Box::new(move || !ctoken.is_cancelled()))
            .expect("a cancelled pass still reports");

        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed {
                    complete: false,
                    ..
                }
            ),
            "{report:?}"
        );
        assert_eq!(
            db_pragma(&db, "freelist_count"),
            free_before,
            "no chunk ran"
        );
        assert!(!sidecar.exists(), "an unfinished vacuum records nothing");
        let detail = event_detail(&report).expect("detail");
        assert!(detail.contains("stopped early"), "{detail}");

        let report = engine
            .sqlite_writes
            .compact_for_gc(Box::new(|| true))
            .expect("the next pass");
        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed { complete: true, .. }
            ),
            "{report:?}"
        );
        assert_eq!(db_pragma(&db, "freelist_count"), 0);
        assert!(sidecar.exists(), "the finished vacuum is recorded");
        assert_eq!(event_detail(&report), None);
    }

    /// A step that failed after the pages moved rides along in the event's
    /// detail, next to the action's own.
    #[test]
    fn notes_ride_along_in_the_event_detail() {
        let report = CompactReport {
            before: CacheDbSpace::default(),
            after: CacheDbSpace::default(),
            action: CompactAction::Vacuumed {
                freed_bytes: 1,
                complete: false,
            },
            notes: vec!["recording the vacuum failed: denied".to_string()],
        };
        assert_eq!(
            event_detail(&report).as_deref(),
            Some("stopped early; the next gc continues; recording the vacuum failed: denied")
        );
        let complete = CompactReport {
            action: CompactAction::Vacuumed {
                freed_bytes: 1,
                complete: true,
            },
            ..report
        };
        assert_eq!(
            event_detail(&complete).as_deref(),
            Some("recording the vacuum failed: denied")
        );
    }

    /// `heph tool gc` converts a `NONE` database to `INCREMENTAL` when the disk
    /// has room: the file shrinks to its live pages, and what gc kept (a
    /// revision being read) reads back.
    #[tokio::test]
    async fn gc_all_converts_a_none_database() {
        let (engine, _dir, db) = engine_over_db("NONE", Some(u64::MAX));
        assert_eq!(db_pragma(&db, "auto_vacuum"), 0);
        let a = addr("ghost");
        write_revision(&engine, &a, "read", 100, &["o.tar"]);
        let riding = engine
            .result_lock()
            .read(&a, "read", &StdCancellationToken::new())
            .await
            .expect("read");
        let before = db_bytes(&db);

        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all");

        let report = stats.cache_db.expect("cache.db pass reported");
        assert_eq!(report.before.mode, VacuumMode::None);
        assert_eq!(report.after.mode, VacuumMode::Incremental);
        assert!(
            matches!(report.action, CompactAction::Converted { freed_bytes } if freed_bytes > 0),
            "{report:?}"
        );
        assert_eq!(report.after.free_bytes, 0, "{report:?}");
        assert_eq!(db_pragma(&db, "auto_vacuum"), 2, "INCREMENTAL on disk");
        let after = db_bytes(&db);
        assert!(after < before, "file shrank: {before} → {after}");
        assert!(present(&engine, &a, "read"), "the kept revision survives");
        let mut data = Vec::new();
        std::io::Read::read_to_end(
            &mut engine
                .local_cache
                .reader(&a, "read", "o.tar")
                .expect("reader")
                .reader,
            &mut data,
        )
        .expect("read artifact");
        assert_eq!(data, b"data");
        drop(riding);
    }

    /// Without room for the copies `VACUUM` writes, the conversion is skipped
    /// — the database stays `NONE` — and the event says how much it needs.
    #[tokio::test]
    async fn gc_all_skips_the_conversion_without_space() {
        let (engine, _dir, db) = engine_over_db("NONE", Some(0));
        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all, even without space");

        let report = stats.cache_db.expect("cache.db pass reported");
        let CompactAction::SkippedNeedsSpace { short } = &report.action else {
            panic!("expected SkippedNeedsSpace: {report:?}");
        };
        assert!(!short.is_empty());
        assert!(
            short
                .iter()
                .all(|s| s.needed_bytes > report.before.live_bytes && s.available_bytes == 0),
            "{short:?}"
        );
        assert_eq!(db_pragma(&db, "auto_vacuum"), 0, "still NONE");
        assert_eq!(report.after, report.before, "nothing changed");

        let BuildEventKind::GcCacheDb {
            action,
            needed_bytes,
            available_bytes,
            detail,
            ..
        } = cache_db_event(&report)
        else {
            panic!("a GcCacheDb event");
        };
        assert_eq!(action, "skipped");
        assert!(needed_bytes > 0 && available_bytes == 0);
        assert!(detail.is_some_and(|d| d.contains("needs")));
    }

    /// An `INCREMENTAL` database is vacuumed completely: no free page is left.
    #[tokio::test]
    async fn gc_all_vacuums_an_incremental_database() {
        let (engine, _dir, db) = engine_over_db("INCREMENTAL", Some(0));
        assert_eq!(db_pragma(&db, "auto_vacuum"), 2);
        let before = db_bytes(&db);

        let stats = Arc::clone(&engine)
            .gc_all(engine.new_state())
            .await
            .expect("gc_all");

        let report = stats.cache_db.expect("cache.db pass reported");
        assert!(
            matches!(
                report.action,
                CompactAction::Vacuumed { complete: true, freed_bytes } if freed_bytes > 0
            ),
            "{report:?}"
        );
        assert_eq!(report.after.free_bytes, 0);
        assert_eq!(db_pragma(&db, "freelist_count"), 0);
        assert!(db_bytes(&db) < before);
    }
}
