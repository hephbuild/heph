//! Cache garbage collection.
//!
//! There are two entry points. Both work per addr and take the locks of
//! [`ResultLock`](crate::engine::result_lock::ResultLock), so GC never deletes a
//! revision that another request or process is reading or rebuilding:
//!
//! - [`Engine::gc_all`] is the `heph gc` sweep. It visits every target in the
//!   cache. If the target does not resolve (`get_spec` returns
//!   `TargetNotFoundError`), it drops every revision. Otherwise it trims the
//!   target to its `cache.history` newest revisions.
//! - [`Engine::try_trim_after_write`] is the post-write trim. It never waits: it
//!   trims the target only if the target's lock is free, and skips a revision
//!   that some request is still reading. It never deletes the revision that was
//!   just written. It runs at the end of the request that wrote the revision
//!   (see `RequestState::defer_trim`), because during the write the request
//!   itself holds the target lock. [`Engine::run_trim_batch_with_delay`] runs
//!   all the trims of a request, and retries the contended ones.
//!
//! The age of a revision comes from its manifest (`created_at_nanos`, newest
//! manifest version first). Deleting a revision deletes every blob stored under
//! it, also those that a rebuild superseded or never finished (see
//! [`Engine::gc_entry`]).
//!
//! After either one, the superseded blobs of the revisions that stay are
//! deleted, under the stricter rules of
//! [`superseded`](crate::engine::superseded).
//!
//! After the sweep, [`Engine::gc_all`] gives the free pages of `cache.db` back
//! to the filesystem (see `cache_db_space`). A database created without
//! incremental auto-vacuum is converted with a full `VACUUM`. The conversion
//! rewrites the whole file, which takes minutes on a large one, under the
//! file's write lock and the schema migration lock. Meanwhile the cache writes
//! of another heph process wait. They are retried for up to
//! `local_cache_sqlite::WRITE_BUSY_RETRY_TOTAL` in all (see
//! `commit_with_retry`). A process that exits first, or waits longer than that,
//! loses the writes still queued. A lost write is normally a miss. On a
//! `--force` rebuild of a non-reproducible target it can leave a mixed revision
//! (see `cache_db_space` and `Engine::cache_locally`).
//!
//! The temporary copy goes to sqlite's temp directory (`SQLITE_TMPDIR`,
//! `TMPDIR`, …). On Linux that may be a tmpfs, which is RAM. The free-space
//! check of the conversion covers it.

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

/// How long [`Engine::run_trim_batch_with_delay`] waits before its one delayed
/// retry, after an immediate second attempt on the contended trims has failed.
///
/// **The wait is best-effort: nothing guarantees that the locks are free after
/// it.** The drop of `RequestStateData` submits the batch, but artifacts that
/// are still alive can hold the read guards that block its trims. No memoized
/// value holds one. A remote upload holds its own while it reads the revision,
/// and releases it before its task lets go of the request. Two cases remain:
///
/// - The memoizer aborted the request's abandoned tasks, and their futures still
///   hold artifacts. They drop when the runtime processes the aborts, in no
///   order with the `try_write` of this batch.
/// - A task is in the middle of a poll on a runtime worker.
///
/// So a trim can still be lost. Its revision then stays on disk until the trim
/// of the next write, or the next `heph gc`.
///
/// Both cases typically end within microseconds to a few milliseconds, so the
/// batch tries again *before* it sleeps. Under load they can take much longer,
/// so a delay below 10ms would be too short. The upper limit comes from process
/// exit: the cleaner thread waits after the user has their output, and exit
/// waits for that thread. The delay must stay well under the ~100ms at which a
/// slow exit becomes noticeable.
pub(crate) const TRIM_RETRY_DELAY: Duration = Duration::from_millis(25);

/// What one [`Engine::try_trim_after_write`] attempt did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TrimOutcome {
    /// Nothing further is owed for this target: either it was already within
    /// budget (no lock taken) or the lock was free and the trim ran.
    Settled { removed: usize, bytes: u64 },
    /// `try_lock_target` reported that another request or process holds the
    /// target lock. This is the **only** outcome worth a retry: a holder exists,
    /// and it may let go.
    Contended,
    /// Something else went wrong, and was logged where it happened:
    ///
    /// - before the lock: the first count, or the `existence` probe that
    ///   corrects it;
    /// - `try_lock_target` itself returned an `Err` (a missing or unwritable
    ///   lock directory, `EMFILE`, `ENOLCK`);
    /// - under the lock: the barrier, the listing or the trim.
    ///
    /// Never retried, although `EMFILE` and `ENOLCK` can be transient. The retry
    /// only waits for a lock holder to let go, and an `Err` does not show that
    /// there is a holder. An IO fault reported as contention would also send the
    /// user looking for a concurrent `heph` that does not exist.
    Failed,
}

impl TrimOutcome {
    /// The target is within its budget, so nothing was deleted.
    pub(crate) const SETTLED_NOTHING: Self = Self::Settled {
        removed: 0,
        bytes: 0,
    };
}

/// What one batch of deferred post-write trims did.
///
/// The caller logs it. Without the log, or with only a count of successes, a run
/// that never enforces `cache.history` looks like one that does.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct TrimBatchReport {
    /// Targets in the batch.
    pub batch: usize,
    /// Targets contended after the first pass, which the batch tried again. Not
    /// a count of passes.
    pub retried: usize,
    /// Targets still contended after the immediate second attempt, for which the
    /// batch waited [`TRIM_RETRY_DELAY`]. Zero here with a non-zero `retried` is
    /// the good case: the locks were free in time, and the batch did not sleep.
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
    /// Targets whose spec does not resolve; all their revisions were removed.
    pub orphan_targets_removed: usize,
    /// Cache revisions deleted (orphan drops + history trims).
    pub revisions_removed: usize,
    /// Cache revisions retained on live targets.
    pub revisions_kept: usize,
    /// Total bytes freed: the stored size of every blob deleted, plus the staged
    /// entries.
    pub bytes_removed: u64,
    /// Targets that could not be processed, because the resolve or the delete
    /// failed. GC logs each and continues: one bad target never aborts the sweep.
    pub errored: usize,
    /// Rows pruned from the shared filesystem-walk cache: older than the TTL, or
    /// for a path that does not exist.
    pub fswalk_rows_removed: usize,
    /// Staged read-only input entries (`<home>/stage/`) removed. The sweep
    /// removes every entry whose lock is free, because a later run stages again
    /// what it needs.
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
    /// The spec does not resolve: drop every revision.
    Orphan,
    /// A live target: keep its `history` newest revisions.
    Trim(u32),
    /// Resolution failed: leave the target untouched, counted as errored.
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
    /// Kept: it has a manifest whose name this version does not know, or that it
    /// cannot decode. A newer heph that shares this cache writes those. The text
    /// says which manifest and why.
    Unreadable(String),
}

impl Engine {
    /// Delete one cache revision: every blob stored under it, whether a manifest
    /// names it or not, then its manifests. [`GcEntry`] lists the revisions it
    /// keeps.
    ///
    /// Shared with [`Engine::clean`]: both commands delete revisions, and only
    /// the *choice* of which ones differs. Callers must hold the addr's target
    /// lock and this revision's write lock (`ResultLock::try_write_revision`).
    /// Parks the thread on the cache's write queue.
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

    /// Clear all staged read-only inputs under `<home>/stage/`. Returns
    /// `(entries_removed, bytes_freed)`.
    fn gc_stage(&self) -> (usize, u64) {
        hdriver_support::stage::clear_stage(&self.home.join("stage"))
    }

    /// Trim `addr`'s revisions to the `keep` newest (by `created_at_nanos`),
    /// deleting the rest. `protect` is never deleted regardless of age. Returns
    /// `(removed, kept, bytes_freed)`.
    ///
    /// `target` is the proof that the caller holds `addr`'s target lock. While it
    /// is held, no build of the target can write a new revision between the
    /// listing that decided what to trim and the delete. The caller takes the
    /// lock, not this function, so that the lock covers the listing too.
    ///
    /// Each deletion also takes that revision's write lock, without waiting. A
    /// revision that a request is still reading is skipped and counted as kept.
    /// The command that reads it can run for hours. The next trim or `heph gc`
    /// deletes the revision once it is released.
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
            // Every revision goes, so their order does not matter: do not read
            // each manifest only to sort them. `gc_entry` reads it anyway.
            with_ts.extend(hashins.iter().map(|h| (h.as_str(), 0)));
        } else {
            for hashin in hashins {
                // A revision with no manifest sorts oldest (ts 0), so it is the
                // first to be deleted. One whose manifest does not decode also
                // sorts oldest: `gc_entry` keeps it, and it must not take the
                // place of another revision in the budget.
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
    /// `Ok(None)` when it was kept: it is in use, or [`gc_entry`](Self::gc_entry)
    /// kept it. See [`trim_addr_history`](Self::trim_addr_history).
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
    /// Returns `None` rather than the error, because every caller turns a failure
    /// into [`TrimOutcome::Failed`]. The trim runs in the background, so no
    /// caller may propagate an error.
    fn revisions(&self, addr: &Addr, stage: &'static str) -> Option<Vec<String>> {
        self.local_cache
            .list_target_entries(addr)
            .inspect_err(|e| {
                tracing::debug!(error = %format!("{e:#}"), %addr, stage, "post-write gc enumerate");
            })
            .ok()
    }

    /// Synchronous post-write trim: keep the target's `keep` newest revisions,
    /// and always `written_hashin`. When `addr`'s target lock is held elsewhere,
    /// it returns at once and trims nothing. It runs on the background cleaner,
    /// so errors are logged, not propagated.
    ///
    /// Like [`gc_apply`](Self::gc_apply), it first counts the revisions *without
    /// the lock*. Only a target over its budget pays for the target lock, the
    /// write barrier and one manifest read per revision. On a warm run most
    /// targets are within budget. Each costs one `list_target_entries` and at
    /// most one non-blocking `existence` probe.
    ///
    /// The count needs no lock, because it can only *skip* the trim. A revision
    /// that lands between the count and the lock is deleted by the trim of the
    /// next write or by `heph gc`. The listing that decides what to delete is
    /// taken again under the lock.
    ///
    /// **The count must include the revision this request wrote.**
    /// `list_target_entries` is a plain `SELECT DISTINCT` that does not
    /// [wait for queued writes](crate::engine::local_cache_sqlite), so that
    /// revision can still be in the sqlite writer's queue and missing from the
    /// list. The count is then one too low on every run. A target over its budget
    /// looks like one within it, and the trim returns without asking for the
    /// lock, with no error and nothing to retry.
    ///
    /// So the count is corrected with [`existence`](LocalCache::existence), which
    /// reports a queued write without waiting for it. `exists` would park this
    /// thread until the sqlite writer has written *everything queued before our
    /// entry*. At the end of a large build that is the whole write backlog.
    /// This is the one FIFO thread of the bookkeeping lane: every later trim
    /// waits behind this one, and process exit waits for its `bg_pending`. Only
    /// the branch that holds the lock calls `exists`, because the listing that
    /// chooses what to delete must see our write.
    ///
    /// It calls `try_lock_target` and not `lock_target` for the same reason. The
    /// lock is a cross-process `flock`, so another `heph` could make this thread
    /// wait for any length of time. There is also no runtime here to await the
    /// async `lock_target` on. A skipped trim can be made up later, but such a
    /// wait would stop every later trim and process exit.
    /// [`Engine::run_trim_batch_with_delay`] tries a skipped trim again: once at
    /// once, and once after a delay.
    pub(crate) fn try_trim_after_write(
        &self,
        addr: &Addr,
        keep: u32,
        written_hashin: &str,
    ) -> TrimOutcome {
        let Some(pre) = self.revisions(addr, "pre-count") else {
            return TrimOutcome::Failed;
        };
        // Probe for our own write only when the listing does not have it. A warm
        // run then usually pays a `Vec` scan, not a cache round-trip.
        let count = if pre.iter().any(|h| h == written_hashin) {
            pre.len()
        } else {
            match self
                .local_cache
                .existence(addr, written_hashin, MANIFEST_CURRENT)
            {
                // A queued revision counts against the budget like a committed
                // one, so the pending write is not awaited.
                Ok(Existence::Queued(_) | Existence::Committed(true)) => pre.len() + 1,
                // Neither queued nor committed: the write never landed. The writer
                // thread is gone, or it dropped an oversized entry. Log it, since
                // the count is then missing a revision and nothing else shows it.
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
        // Missing a revision of another writer is safe (see above). The outcome is
        // `Settled`, not `Contended`: nothing asked for the lock, so a retry has
        // nothing to gain.
        if count as u32 <= keep {
            return TrimOutcome::SETTLED_NOTHING;
        }

        match self.result_lock().try_lock_target(addr) {
            Ok(Some(guard)) => {
                // The write barrier: the listing below decides *what to delete*, so
                // it must see our write. `exists` waits for it, because of three
                // properties, each with its own test. Without any one of them this
                // is not a barrier, and nothing reports it:
                // - `LocalCacheSQLite::exists` calls `wait_if_pending` on this key.
                // - `LocalCacheSpill::exists` asks its sqlite primary first.
                // - `LocalCacheMem::writer` invalidates and does not populate, so
                //   the memory tier cannot answer from a stale entry.
                if let Err(e) = self
                    .local_cache
                    .exists(addr, written_hashin, MANIFEST_CURRENT)
                {
                    tracing::debug!(error = %format!("{e:#}"), %addr, "post-write gc barrier");
                    return TrimOutcome::Failed;
                }
                // Listed again under the lock: there may be more revisions than
                // the count above saw.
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
            // Another request or process holds the lock. Skip without waiting, but
            // log it: without the log, nobody sees that `cache.history` is not
            // enforced. The level is `debug`, because a concurrent build of the
            // same target is ordinary and this fires per addr. The caller tries
            // again. What it still cannot lock is left to the trim of the next
            // write or to `heph gc`.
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

    /// Run one request's batch of deferred post-write trims.
    ///
    /// Runs on the background cleaner thread, from `DeferredTrims::drop`. Each
    /// target gets at most three attempts, and **the whole batch sleeps at most
    /// once**:
    ///
    /// 1. One pass over the batch.
    /// 2. An *immediate* second attempt on the contended targets. It succeeds
    ///    when the lock was released since the first (see [`TRIM_RETRY_DELAY`]).
    /// 3. For the targets still contended: one sleep, then a last attempt.
    ///
    /// It never loops and never waits for a lock. Either could stall the
    /// bookkeeping lane without limit, and process exit waits for that lane. A
    /// skipped trim can be made up later. The same job then deletes superseded
    /// blobs, which does loop and waits for its deletes to commit.
    /// [`Engine::reclaim_superseded`] says what bounds and stops that.
    ///
    /// `delay` is [`TRIM_RETRY_DELAY`] in production. The request carries it
    /// (`DeferredTrims::retry_delay_nanos`), so that a test can set a longer one
    /// and does not have to release a guard within 25ms on a loaded runner.
    pub(crate) fn run_trim_batch_with_delay(
        &self,
        trims: impl IntoIterator<Item = (Addr, u32, String)>,
        delay: Duration,
    ) -> TrimBatchReport {
        let mut report = TrimBatchReport::default();

        // The locks that block a trim are released on other threads, which this
        // one cannot hurry (see [`TRIM_RETRY_DELAY`]). So there are several passes.

        // Not pre-sized: usually one or two trims are contended, if any, and room
        // for the whole batch would be wasted on them.
        let mut contended: Vec<(Addr, u32, String)> = Vec::new();
        for trim in trims {
            report.batch += 1;
            self.attempt_trim(trim, &mut report, &mut contended);
        }
        if contended.is_empty() {
            // The common case: no retry, and so no sleep.
            return report;
        }
        report.retried = contended.len();

        // Try again *before* sleeping: a lock may have been released during the
        // first pass. One non-blocking `flock` per contended addr costs much less
        // than a sleep of 25ms.
        let mut delayed: Vec<(Addr, u32, String)> = Vec::new();
        for trim in contended {
            self.attempt_trim(trim, &mut report, &mut delayed);
        }
        if delayed.is_empty() {
            return report;
        }
        report.delayed = delayed.len();

        // Some locks take longer to be released: wait once, then try a last time.
        std::thread::sleep(delay);

        for (addr, keep, hashin) in delayed {
            match self.trim_contained(&addr, keep, &hashin) {
                TrimOutcome::Settled { removed, bytes } => {
                    report.removed += removed;
                    report.bytes = report.bytes.saturating_add(bytes);
                }
                TrimOutcome::Contended => {
                    report.still_contended += 1;
                    // Our own pid is not logged, because it says nothing about who
                    // holds the lock now: `holder_pid` reports the process that
                    // holds the target lock or last held it, and this process
                    // stamps its pid on each of its own acquires.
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

    /// One attempt. It adds a settled or failed outcome to `report`, and moves a
    /// contended trim to `again` for the next pass.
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

    /// One trim, with its panic caught.
    ///
    /// The cleaner's own `catch_unwind` wraps the whole job. If a panic reached
    /// it, every later trim would be lost, and nothing would say which trim
    /// panicked. A trim that panics reports [`TrimOutcome::Failed`], never
    /// `Contended`: a retry would only panic again, after the whole batch has
    /// waited for the delay.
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
    /// **Phase 1 (resolve)** makes one [`Decision`] per target, all under *one
    /// shared* request state. Resolution executes shared deps that are not
    /// cacheable (e.g. `_golist`, `go.mod`). The shared state memoizes them, so
    /// each runs a few times and not once per dependent target. Otherwise GC
    /// would create again the revisions (with tmp keys) that it wants to delete.
    /// The read guards that resolution takes live in that request state, and are
    /// released when it drops at the end of phase 1.
    ///
    /// **Phase 2 (apply)** takes the target lock of each target and deletes the
    /// revisions that must go and that nobody is reading. It resolves *nothing*
    /// and does not hold the state of phase 1, so it can never wait for a read
    /// lock that the sweep itself holds, which would be a deadlock. Targets have
    /// distinct locks, so they are processed concurrently, up to a limit.
    ///
    /// A failure on one target is logged and counted (`GcStats::errored`), and
    /// never aborts the sweep. Every task is joined before the next step.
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
                // The target is already counted as errored: only advance the
                // explored count. Emitted when the sweep reaches the target, so
                // the events keep the order of the decisions.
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

        // One pass at a time, whatever the fan-out: while a pass holds its lock,
        // every resolution on this home waits.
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

        // Prune the shared filesystem-walk cache: drop rows untouched for longer
        // than the TTL, and rows whose path does not exist. A failure here never
        // fails the artifact GC.
        let walker = self.walker.clone();
        match hcore::blocking::run(move || walker.prune(hwalk::cached_walker::DEFAULT_TTL, true))
            .await
        {
            Ok(n) => stats.fswalk_rows_removed = n,
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "fswalk prune failed"),
        }

        // Clear the staged read-only inputs. They are only a cache: a later run
        // stages again what it needs. An entry whose lock is held is kept.
        let engine = Arc::clone(&self);
        let (stage_removed, stage_bytes) = hcore::blocking::run(move || engine.gc_stage()).await;
        stats.stage_entries_removed = stage_removed;
        stats.bytes_removed = stats.bytes_removed.saturating_add(stage_bytes);

        // Invocation sandboxes a SIGKILLed heph left; a live one holds its
        // `.owner` lock and is skipped.
        let sandbox_root = self.home.join("sandbox");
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
    /// memoizing request state, with bounded concurrency. A resolution failure is
    /// logged and becomes [`Decision::Skip`]; it never aborts the sweep. The
    /// shared state, with every read lock that resolution took, is dropped before
    /// this returns, so phase 2 can take write locks.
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
                // Phase 2 leaves this target untouched.
                Err(join_err) => {
                    tracing::warn!(error = %join_err, "gc: resolve task panicked, skipping target")
                }
            },
        )
        .await;

        decisions
        // `resolve_rs` drops here, which releases every read lock resolution took.
    }

    /// The request state under which a sweep resolves targets before it takes any
    /// write lock. Phase 1 of gc, the graph selection of `clean` and the
    /// failure-slot sweep use it. It is private to the sweep (no fail-fast, no
    /// approval), and shares the caller's event sink and background-work counter.
    ///
    /// **It avoids a deadlock, but only if the caller drops it before
    /// deleting.** Resolving executes shared deps. Each execution leaves a *read*
    /// lock in the state that performed it, released only when that state drops.
    /// A delete takes the *write* lock. With one state for both, the delete would
    /// wait for a read lock that its own state holds.
    ///
    /// It also suppresses deferred trims. The executions of the resolution would
    /// otherwise record post-write trims, which would run when this state drops
    /// and compete with the sweep for the same locks. The sweep trims every
    /// target itself.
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
    /// It first counts the revisions *without the lock*. A live target with
    /// `count <= history`, or an orphan with no entries, has nothing to delete,
    /// so it returns without taking the target lock. Otherwise the open, `unlink`
    /// and close of that lock's file would be the largest cost of a sweep that
    /// frees nothing: about 31% of its CPU in a profile. The skip needs no lock,
    /// because it deletes nothing. The next sweep deletes a revision that a build
    /// adds after the count.
    ///
    /// Otherwise it takes the target lock (`acquire_with_notice` shows a
    /// contended lock as a TUI notice) and lists the entries again, because they
    /// may have changed since the count.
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

        // The deletes below run on the blocking pool. `LocalCache::delete` parks
        // its thread until the sqlite writer commits the batch, and phase 2 runs
        // `fan_out` of these tasks at once. On the runtime's workers, that would
        // stall the reactor, the timers and the TUI. The target guard moves into
        // the job, so the lock covers every delete.
        let engine = Arc::clone(&self);
        let addr_owned = addr.clone();
        match decision {
            Decision::Orphan => {
                // Every revision goes, except one that `trim_addr_history` keeps,
                // such as one still being read. The target counts as a removed
                // orphan only when nothing of it is left.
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

/// Add one finished phase-2 task to `stats`. An error or a panic of one target
/// is logged and counted, never propagated, so the sweep continues. Emits one
/// `GcTargetSwept` per target, failed ones too, so that the TUI's "targets
/// explored" count advances.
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
            tracing::warn!(error = %join_err, "gc: target task panicked, continuing");
            stats.errored += 1;
        }
    }
}

/// Spawn `spawn(item)` for each of `items`, at most `limit` (at least 1) in
/// flight, and hand each finished task's join result to `fold` as it
/// completes. Returns once every task has been joined.
///
/// Every sweep (gc's two phases, `clean`, the failure-slot sweep) uses this, and
/// relies on two properties:
///
/// - **Backpressure.** Before each spawn it waits for a slot, so a source that
///   yields faster than the tasks finish, such as the listing of a big cache,
///   never queues the whole selection. It pulls one item from `items` and holds
///   it until a slot is free, so at most one item waits outside the set. A
///   `limit` of 0 runs one at a time.
/// - **Abort on drop.** The tasks live in a [`JoinSet`], so dropping this
///   future (a cancelled command) aborts every task that is waiting at an
///   await. With detached tasks, such as `buffer_unordered` over spawned
///   handles, a dropped sweep would continue to delete.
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
    // Steps that failed after the pages moved are added to the action's own
    // detail. They never turn the pass into a failure.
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

    /// A cache that reproduces, deterministically, a difference that the
    /// post-write trim must handle.
    ///
    /// On the real sqlite backend `exists` waits for a queued write of its key
    /// (`PendingTracker::wait_if_pending`). `list_target_entries`, a plain
    /// `SELECT DISTINCT hashin`, does not. So a listing does not see a revision
    /// whose manifest write is still queued, but `exists` does.
    ///
    /// `queued` names such revisions. Every listing leaves them out until an
    /// `exists` on the manifest clears them, as a real `wait_if_pending` would.
    /// `existence` reports them as [`Existence::Queued`], the non-blocking answer
    /// that the budget decision uses. Everything else is forwarded to a real
    /// sqlite cache.
    ///
    /// Other tests check that the real caches differ in this way:
    /// `queued_write_is_invisible_to_list_target_entries_and_awaited_by_exists`
    /// for `LocalCacheSQLite`, and the delegation tests of `LocalCacheMem` and
    /// `LocalCacheSpill` for the tiers above it. Without them, this double could
    /// model a property that the backend does not have.
    struct QueuedWriteCache {
        inner: Arc<dyn LocalCache>,
        /// `(addr, hashin)` of every revision whose write is "in flight".
        queued: std::sync::Mutex<Vec<(String, String)>>,
        barrier_reads: Arc<AtomicUsize>,
    }

    impl QueuedWriteCache {
        /// Hide `hashin` from listings until an `exists` on its manifest.
        ///
        /// *Any* `exists` on that manifest clears it, also the one inside
        /// `write_revision` and the one inside `present`. So a test must do its
        /// setup writes before `queue`, and call `present` after its
        /// `barrier_reads` assertions. Otherwise it passes without testing
        /// anything.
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
        // This version wrote the in-flight revision, so its manifest is named
        // `MANIFEST_CURRENT`. That is also the key of the post-write barrier.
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
            // Like the real `existence`, this reports the queue. It never waits
            // for it and never clears it.
            if name == MANIFEST_CURRENT && self.is_queued(addr, hashin) {
                return Ok(Existence::Queued(PendingWrite::new(std::future::ready(()))));
            }
            self.inner.existence(addr, hashin, name)
        }
        /// Answers for *this* layer, as the trait requires, not for `inner`. The
        /// bytes are already in the sqlite cache underneath, because the writes
        /// are forwarded. So `inner` would answer `true` for a revision that this
        /// double reports as in flight. This waits for nothing, so it calls no
        /// `land` and does not count as a barrier read.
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
        // Counts the two kinds of cache round-trip that the post-write trim must
        // not make for a target within its history budget. One is the write
        // barrier (`exists` on the manifest key). The other is the read of each
        // revision's age (`reader` on the manifest key). Everything else is
        // forwarded to the real sqlite cache.
        //
        // Reads count every manifest name, misses included: a probe of a v1
        // manifest that is not there is still a round-trip. The barrier is on
        // `MANIFEST_CURRENT`, the manifest name that this version writes.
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

    /// The trim keeps a revision that another command is still reading, and
    /// deletes the others. It must neither delete it under the reader nor give up
    /// on the whole target.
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

    /// A target within its history budget must cost exactly one listing without
    /// the lock. The write barrier and the manifest reads only help to decide
    /// *what* to delete, and here there is nothing to delete.
    #[tokio::test]
    async fn try_trim_after_write_skips_reads_when_within_budget() {
        let (engine, barrier_reads, manifest_reads, _dir) = test_engine_counting();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // Setup wrote and barriered its own revisions; only the trim is measured.
        barrier_reads.store(0, Ordering::SeqCst);
        manifest_reads.store(0, Ordering::SeqCst);

        // 2 revisions, history 2: within budget. `Settled`, not `Contended`,
        // because nothing asked for the lock, and the batch must not wait to
        // retry this target.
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

    /// Over budget, the trim *does* read the manifest of each revision. Without
    /// this test, the one above would also pass on a trim that never works.
    ///
    /// The setup waited for its own writes, so the count already contains `h2`.
    /// The test below covers a write that is still queued.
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

    /// The count must include the revision this request wrote, even while its
    /// write is queued.
    ///
    /// `list_target_entries` does not wait for queued writes, so it can miss that
    /// revision. Without the `existence` correction, a target over its budget then
    /// looks like one within it. The trim returns without asking for the lock, so
    /// the outcome is not `Contended` and no retry follows. `cache.history` is not
    /// enforced for the run, and nothing in the log shows it.
    ///
    /// The test does not depend on timing: [`QueuedWriteCache`] hides `h2` from
    /// every listing until an `exists` on its manifest, as the real backend does
    /// while a write is queued.
    #[tokio::test]
    async fn try_trim_after_write_counts_a_revision_its_pre_count_cannot_see() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // `h2` is this run's write, and a listing does not see it yet. Queued
        // *after* the setup writes, whose own `exists` would clear it.
        cache.queue(&a, "h2");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // Without the correction the list is `["h1"]`, so `1 <= keep`, and the
        // answer is SETTLED_NOTHING with `h1` still on disk.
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

    /// A target that is within budget with its queued revision is not trimmed, and
    /// the budget decision does not park the cleaner thread.
    ///
    /// With `exists` instead of `existence`, every such target would wait for the
    /// whole backlog of the sqlite writer, on the thread that process exit waits
    /// for.
    #[tokio::test]
    async fn try_trim_after_write_counts_a_queued_revision_without_barriering() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        cache.queue(&a, "h2");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // 2 revisions, one of them missing from the listing, and history 2.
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

    /// The count is corrected only for *our* revision. A queued write of another
    /// writer stays uncounted. That is safe, because a later trim deletes what
    /// this one misses, and this call does not know about that write.
    #[tokio::test]
    async fn try_trim_after_write_corrects_only_for_its_own_write() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        write_revision(&engine, &a, "h3", 300, &["o.tar"]);
        // `h3` is ours, `h1` is another writer's.
        cache.queue(&a, "h3");
        cache.queue(&a, "h1");
        cache.barrier_reads.store(0, Ordering::SeqCst);

        // The listing has only h2. The correction adds h3 and not h1, so the
        // count is 2, over the budget of 1.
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

    /// The count must not include a written revision that never landed. `existence`
    /// answers `Committed(false)` when the writer thread dropped the write, so
    /// that revision does not exist.
    #[tokio::test]
    async fn try_trim_after_write_does_not_invent_a_revision_that_never_landed() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        // "h2" was never written: not listed, not queued, not committed.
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

    /// Take `addr`'s target lock synchronously, as the trim does. These tests
    /// model the cleaner thread, which has no tokio runtime.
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

    /// A target whose lock is held when the batch first reaches it must still be
    /// trimmed once the lock is released.
    ///
    /// The order of the batch matters. It tries `busy` first and `sentinel`
    /// second, so once `sentinel`'s stale revision is gone, the first pass has
    /// already failed to lock `busy`. Only then does the test release the guard,
    /// inside a long delay. Without a retry, `busy` keeps its stale revision.
    ///
    /// The order comes from the `Vec` that this test passes. In production,
    /// `DeferredTrims` passes an `FxHashMap`, whose iteration order is arbitrary.
    ///
    /// `thread::scope` joins the worker even when an assertion fails, so the
    /// worker cannot outlive the `TempDir` that it deletes from.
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
                // Long enough that the guard is always released in time. Another
                // test checks the range of the production constant.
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

    /// A whole batch, with a revision that the listing does not see. The other
    /// tests of a queued revision call `try_trim_after_write` directly. This one
    /// calls `run_trim_batch_with_delay`, which `DeferredTrims::drop` submits and
    /// which the e2e test `cache_history_is_enforced_by_the_end_of_the_run` runs.
    /// Without the `existence` correction the batch reports `removed: 0`, and the
    /// run ends with `cache.history` not enforced.
    #[test]
    fn trim_batch_reclaims_a_target_whose_revision_is_still_queued() {
        let (engine, cache, _dir) = test_engine_queued();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["o.tar"]);
        write_revision(&engine, &a, "h2", 200, &["o.tar"]);
        // Queued after the setup writes, whose own `exists` would clear it.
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

    /// The retry lists the revisions again under its own lock, and does not reuse
    /// what was decided before the delay. It still protects the revision the
    /// request wrote.
    ///
    /// With `keep = 1`, a revision written during the delay is the newest and
    /// takes the only place in the budget. So `written_hashin` survives *only*
    /// because it is passed as `protect`.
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

            // As above, the sentinel shows that the first pass is done. Look at
            // the cache and not at the sentinel's lock: taking that lock here
            // could make the batch lose it.
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while present(&engine, &sentinel, "h1") {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the first pass never reached the sentinel",
                );
                std::thread::sleep(Duration::from_millis(2));
            }

            // Another writer stores a newer revision while the batch waits.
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

    /// A batch with nothing contended must not sleep at all. This is the common
    /// case.
    #[test]
    fn trim_batch_pays_nothing_when_nothing_is_contended() {
        let (engine, _dir) = test_engine();
        let a = two_revisions(&engine, "a");
        let b = two_revisions(&engine, "b");

        // So long that the time check fails if the batch sleeps.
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

    /// An empty batch does nothing. `DeferredTrims::drop` also returns early for
    /// one, but this function must not depend on that.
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

    /// The batch gives up on a target whose lock is held the whole time, after
    /// exactly one wait. The elapsed time proves that. The counts cannot, because
    /// a loop of three delayed attempts reports the same counts.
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

    /// A trim that fails while *holding* the lock is not contended, so waiting
    /// cannot help. With a retry, a permanent fault would delay every run.
    #[test]
    fn trim_batch_does_not_retry_a_failure() {
        let a = addr("t");
        // A blob that cannot be deleted makes `trim_addr_history` fail with the
        // lock held, which is `Failed` and not `Contended`.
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

    /// The same for an `Err` from `try_lock_target`, which does not show that a
    /// holder exists. The batch must not sleep, and must report `failed` and not
    /// `still_contended`. Otherwise the user would look for a concurrent `heph`
    /// that does not exist.
    ///
    /// The test replaces the lock directory with a regular file, so creating the
    /// per-addr lock file fails with `ENOTDIR`. Unlike a permission bit, that also
    /// fails when the tests run as root.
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

    /// A batch with nothing contended deletes the old revision in its first pass,
    /// with no retry and no sleep. The time check proves that it did not sleep.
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

    /// When a guard is released while the batch sleeps, the last attempt deletes
    /// the revision. The delay exists for this case.
    ///
    /// The test depends on time, because the batch is one synchronous call with no
    /// hook between its attempts. So the margins are wide. The two attempts before
    /// the sleep take tens of microseconds on an idle machine, and they get 500ms.
    /// The release then has 1.5s of the sleep left. With only 50ms for the two
    /// attempts, the test can fail on a loaded machine: the guard is then free
    /// before the first attempt.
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

    /// A run that is still contended after the second attempt exits later by this
    /// delay, so the test keeps it in a range. Below ~10ms, a loaded machine may
    /// not run the task that releases the lock in time, and the wait is useless.
    /// Above ~50ms, the user sees heph stall after it has printed its output.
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
        // No provider knows this addr, so get_spec returns TargetNotFoundError.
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

    /// The sweep neither deletes an orphan revision that is still being read, nor
    /// waits for its reader. The target counts as removed only when a later sweep
    /// deletes the rest.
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
        // and continue.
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

    /// An orphan sweep also deletes an artifact that spilled to the FS blob store.
    /// The cache cannot read the large blob after GC, which proves that `delete`
    /// reached the FS backend.
    #[tokio::test]
    async fn gc_reclaims_fs_spilled_blob() {
        // Threshold 16B; the artifact below is well over it, so it spills to FS.
        let (engine, _dir) = test_engine_spill(16);
        let a = addr("ghost"); // no provider knows it, so it is an orphan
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
        // Wait until both the spilled blob and the manifest have landed.
        // `gc_all` lists the targets with `list_targets`, on a new read
        // connection that does *not* wait for queued writes. Without this wait
        // the sweep can see no target and delete nothing.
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

        // 1 revision, history 2: nothing to trim. The lock is never taken, and
        // the revision is kept.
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

        // 3 revisions, history 1: over budget, so it takes the lock and keeps
        // only the newest.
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

    /// The spilled blobs of an uncacheable run are in the durable cache, but its
    /// manifest is in that run's memory. No other process can tell them from the
    /// blobs of an orphan, so they are kept. With a persisted manifest, it is a
    /// revision like any other.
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

    /// Deleting a revision deletes every blob stored under it, in either backend,
    /// whether a manifest names it or not. GC also finds and deletes a revision
    /// that has only large blobs, because its write stopped before the manifest.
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

    /// A revision that both an older heph and a newer one wrote has two manifests,
    /// each naming its own blobs. Reads prefer v2. GC removes both manifests and
    /// both sets of blobs.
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

    /// GC handles v3 manifests:
    ///
    /// - A key with a v1, a v2 and a v3 manifest, each naming its own blob, loses
    ///   all six entries.
    /// - The post-write barrier waits for the v3 manifest, which this version
    ///   writes.
    /// - When a v3 write left only its blob, GC deletes that blob.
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

        // A v3 write that stopped after its blob: no manifest names the blob, and
        // GC deletes it anyway.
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

    /// An engine over a `cache.db` written by hand before it opens. The database
    /// has the current schema version, so no open migrates it. It has
    /// `auto_vacuum` as `mode` (older hephs created it with `NONE`), and ~1.3 MiB
    /// of rows inserted then deleted, so its pages are free. `free_space`
    /// overrides what the conversion's space check sees.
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
             PRAGMA user_version = {};",
            crate::engine::local_cache_sqlite::SCHEMA_VERSION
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

    /// When another process holds the migration lock for longer than gc waits, gc
    /// skips the conversion and reports the lock's own error.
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

    /// A gc that is cancelled during its vacuum stops at a chunk boundary. The
    /// pass reports `complete: false`, the event says so, free pages remain, and
    /// nothing is recorded. The next gc finishes the vacuum.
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

    /// The event's detail includes a step that failed after the pages moved, next
    /// to the action's own detail.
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

    /// Without room for the copies that `VACUUM` writes, the conversion is
    /// skipped and the database stays `NONE`. The event says how much it needs.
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
