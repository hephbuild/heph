//! Targeted cache eviction — the `heph tool clean` command.
//!
//! Where [`Engine::gc_all`](crate::engine::Engine::gc_all) decides *for* the
//! user (drop what no longer resolves, trim the rest to `cache.history`),
//! `clean` does exactly what it is told: every cached revision of every target
//! the matcher selects is deleted, whether or not the target still resolves and
//! regardless of its history budget. It is the "I don't trust this cache entry,
//! throw it away" lever.
//!
//! The selection surface is `run`'s and `query`'s — an address, a
//! `<label> <package matcher>` pair, or a `-e` expression — so a target set is
//! written the same way whichever verb consumes it. What differs is how the
//! selection is *evaluated*, and the difference is worth a paragraph:
//!
//! - **An addr-only selection resolves nothing.** `//pkg:name`, `all //pkg/...`,
//!   `-e '//a/... && !//vendor/...'` — every one of these is decidable from an
//!   address alone, so `clean` evaluates the matcher straight against the cache's
//!   own keys. No provider walk, no `Driver::parse`, no Starlark. This is the
//!   common case and it is the fast one. It is also the *only* path that can
//!   reach an entry whose `BUILD` file has since been deleted — precisely the
//!   state a rename leaves behind, and precisely when you want the entry gone.
//! - **`label()` / `tree_output()` need the graph**, because a label set and a
//!   target's output paths exist only after resolution. There, `clean` walks
//!   [`Engine::query`] — the same walk `heph run <label> <pkg>` performs, so the
//!   selection means exactly what it means there. A target the graph no longer
//!   defines cannot be selected this way; that is inherent to asking a question
//!   only its definition can answer, and the addr-only forms remain the way to
//!   reach it.
//!
//! The addr-only path never materializes its selection: the cache enumeration is
//! streamed straight into a delete loop bounded by `fan_out`, so `all //...`
//! over a cache of any size costs a fixed number of in-flight addrs rather than
//! one `Addr` per match. The graph path cannot do the same, and the reason is a
//! deadlock rather than a convenience — see [`Engine::resolve_selection`]. It
//! holds the matched addrs, which is bounded by the *selection*, never by the
//! cache.
//!
//! Either way a revision is deleted under its target's gateway and its own write
//! lock ([`ResultLock`](crate::engine::result_lock::ResultLock)), exactly as in
//! GC's phase 2, so `clean` can never pull a revision out from under a
//! concurrent reader or builder in this or another process. Unlike GC it waits
//! for those readers, and it holds no lock while it does.

use crate::engine::Engine;
use crate::engine::discovery::Discovery;
use crate::engine::gc::{GcEntry, bounded_join, emit_target_swept};
use crate::engine::request_state::RequestState;
use crate::engine::result_lock::TargetGuard;
use anyhow::{Context, Result};
use futures::TryStreamExt;
use hcore::hasync::Cancellable as _;
use hmodel::htaddr::Addr;
use hmodel::htmatcher::{MatchResult, Matcher};
use std::sync::Arc;
use std::time::Duration;

/// Outcome of an [`Engine::clean`] run.
///
/// Deliberately carries no "targets matched" count. The two selection paths
/// enumerate opposite sides — cache keys vs graph addrs — so such a count would
/// mean a different population on each, and the only question a caller actually
/// asks of it ("did my selection hit anything?") is answered by
/// `targets_cleaned == 0 && errored == 0`. Keeping it out is also what lets the
/// addr-only path stream: a matched-but-uncached target is dropped the moment its
/// entry list comes back empty, never tallied and never retained.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CleanStats {
    /// Targets that lost at least one revision.
    pub targets_cleaned: usize,
    /// Cache revisions deleted.
    pub revisions_removed: usize,
    /// Total bytes freed (summed from the manifests of the deleted revisions).
    pub bytes_removed: u64,
    /// Selected targets with a revision that could not be deleted, one this heph
    /// cannot read included. Each is logged and the run keeps going — one unwritable entry never aborts the
    /// rest, and what else the target lost is in the counts above.
    pub errored: usize,
    /// `<home>/runs/<id>/` run-log directories of hephs that ended without
    /// removing them (their `lock` was free). Swept whatever the selection:
    /// they belong to no target.
    pub run_log_dirs_removed: usize,
}

/// What cleaning one target did.
#[derive(Debug, Default)]
struct TargetOutcome {
    removed: usize,
    bytes: u64,
}

impl TargetOutcome {
    fn add(&mut self, more: &Self) {
        self.removed += more.removed;
        self.bytes = self.bytes.saturating_add(more.bytes);
    }
}

impl Engine {
    /// Delete every locally cached revision of every target `matcher` selects.
    ///
    /// Pass `//...` ([`Matcher::PackagePrefix`] of the root package) to clean the
    /// whole local cache.
    ///
    /// The selection is evaluated against the cache's own keys when the matcher
    /// is decidable from an address ([`Matcher::is_addr_only`]), and against the resolved
    /// graph otherwise — see the module docs for why, and for what each path can
    /// reach. Only [`MatchResult::MatchYes`] selects on the addr-only path: a
    /// `MatchShrug` is unreachable there today, and skipping rather than guessing
    /// keeps that safe if a new matcher variant lands, since this code deletes.
    ///
    /// The addr-only path streams: the cache enumeration is fed straight into a
    /// delete loop bounded by `fan_out`, so `all //...` costs a fixed number
    /// of in-flight addrs whatever the cache's size. The graph path must finish
    /// resolving before it deletes — [`Engine::resolve_selection`] explains why
    /// that is forced — and so holds its matched addrs.
    ///
    /// Per-target failures are logged and counted in
    /// [`CleanStats::errored`] — the run never aborts partway and leaves the user
    /// wondering which half of their cache is gone.
    ///
    /// `discovery` applies to the graph path only. Under
    /// [`Discovery::KeepGoing`] its skips land in the caller's sink, not in the
    /// private request the walk runs on, so the command can report the clean as
    /// partial after that request is gone.
    pub async fn clean(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        matcher: &Matcher,
        discovery: Discovery,
    ) -> Result<CleanStats> {
        let mut stats = if matcher.is_addr_only() {
            // Drive off the cache's own enumeration: the only targets that can
            // possibly be cleaned are the ones it names, and the matcher decides
            // each from its addr. A listing that fails mid-way still cleans
            // what was already seen rather than throwing it away — a partial
            // clean is still a clean, and the error is surfaced.
            let addrs = self
                .cached_addrs("clean", "cleaning")
                .context("clean: listing cache targets")?
                .filter(|addr| matcher.matches_addr(addr) == MatchResult::MatchYes);
            Arc::clone(&self).clean_addrs(&rs, addrs).await
        } else {
            // The cache cannot answer `label(...)`, so the graph does — and that
            // has to finish before a single delete starts. See
            // `resolve_selection`: the walk holds read locks that the deletes
            // would deadlock against.
            let addrs = Arc::clone(&self)
                .resolve_selection(&rs, matcher, discovery)
                .await?;
            Arc::clone(&self).clean_addrs(&rs, addrs.into_iter()).await
        };

        // Ended hephs' run logs; a live heph holds its directory's lock.
        stats.run_log_dirs_removed = hcore::blocking::run(self.run_logs.sweeper()).await;
        Ok(stats)
    }

    /// Clean every one of `addrs`, at most `fan_out` at a time — on the
    /// addr-only path, the run's whole memory footprint, since `addrs` is
    /// pulled only as a slot frees up.
    async fn clean_addrs(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        addrs: impl Iterator<Item = Addr>,
    ) -> CleanStats {
        let mut stats = CleanStats::default();
        bounded_join(
            addrs,
            self.fan_out,
            |addr| {
                let engine = Arc::clone(&self);
                let crs = rs.clone();
                async move {
                    let mut total = TargetOutcome::default();
                    let res = engine.clean_addr(crs, &addr, &mut total).await;
                    (addr, total, res)
                }
            },
            |joined| fold_clean_outcome(joined, rs, &mut stats),
        )
        .await;
        stats
    }

    /// Walk the graph for a selection the cache keys cannot decide, returning
    /// every addr it matched.
    ///
    /// This is [`Engine::query`] — the same walk `heph query` and `heph run
    /// <label> <pkg>` drive — so `label(...)` selects here exactly what it
    /// selects there.
    ///
    /// **It must complete before the first delete, and that is why this one path
    /// materializes.** Resolution executes shared uncacheable deps, and each such
    /// execution leaves a riding *read* lock in the request state that performed
    /// it, released only when that state drops. A delete takes the addr's *write*
    /// lock. Interleave the two on one request state and a selected target whose
    /// read the walk is still holding deadlocks against its own write — the same
    /// inversion [`Engine::gc_all`] splits into two phases to avoid, and the
    /// reason this borrows gc's shape: resolve under a dedicated state, let it
    /// drop, then delete. The addr-only path has no such constraint (it resolves
    /// nothing) and streams.
    ///
    /// The dedicated state also suppresses deferred trims, for gc's reason: the
    /// executions the walk performs would otherwise queue post-write trims that
    /// fire when it drops — concurrently with the write locks the deletes are
    /// taking.
    ///
    /// Under [`Discovery::Complete`] an error propagates instead of cleaning the
    /// prefix that resolved. A half-walked selection can only *under*-delete,
    /// which is safe but silent — and "I ran clean and it kept some entries" is a
    /// far worse thing to debug than a run that says it failed. Under
    /// [`Discovery::KeepGoing`] it is no longer silent: what the walk skipped is
    /// in the caller's sink, and the command reports the clean as partial.
    async fn resolve_selection(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        matcher: &Matcher,
        discovery: Discovery,
    ) -> Result<Vec<Addr>> {
        let resolve_rs = self.sweep_resolve_state(rs);

        let mut addrs = Vec::new();
        {
            // Scoped so the stream — which holds its own `resolve_rs` handle —
            // is dropped before the explicit release below, rather than at the
            // end of the function.
            let stream = Arc::clone(&self).query(resolve_rs.clone(), matcher, discovery);
            tokio::pin!(stream);
            while let Some(addr) = stream
                .try_next()
                .await
                .context("clean: resolving the selection")?
            {
                addrs.push(addr);
            }
        }
        // The release point every write lock the caller takes depends on. Explicit
        // rather than left to end-of-scope: it is the ordering constraint this
        // whole function exists to satisfy, and an implicit drop is exactly the
        // kind of thing a later edit reorders without noticing.
        drop(resolve_rs);
        Ok(addrs)
    }

    /// Delete every revision of one target, waiting for the readers of those in
    /// use.
    ///
    /// Cheap unlocked pre-check first, mirroring
    /// [`gc_apply`](Engine::gc_apply): a target with no entries has nothing to
    /// delete, so it never pays for the lock's file open/`unlink`/close. Skipping
    /// deletes nothing, so it needs no lock to be correct; the authoritative
    /// enumeration is re-taken under the lock below.
    ///
    /// A revision that cannot be deleted does not keep the others. What was
    /// deleted is added to `total`, on an error too.
    async fn clean_addr(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
        total: &mut TargetOutcome,
    ) -> Result<()> {
        let pre = self
            .local_cache
            .list_target_entries(addr)
            .with_context(|| format!("clean: list entries for {addr}"))?;
        if pre.is_empty() {
            return Ok(());
        }

        // The target's gateway: no build of it can start, so the pass's listing
        // stays authoritative.
        let target = self
            .acquire_with_notice(
                &rs,
                addr,
                None,
                self.result_lock().lock_target(addr, rs.ctoken()),
            )
            .await?;
        let mut pass = Arc::clone(&self).clean_pass(&rs, addr, target).await?;
        total.add(&pass.outcome);

        // An explicit clean deletes what it was asked to, so it waits for the
        // readers of a revision in use, but holding nothing: a reader may itself
        // wait for this target's gateway before it lets go. One notice covers
        // the whole wait.
        while let Some(in_use) = pass.in_use.take() {
            let retried = async {
                let mut backoff = BUSY_BACKOFF_MIN;
                loop {
                    tokio::select! {
                        () = rs.ctoken().cancelled() => {
                            return Err(anyhow::Error::new(hplugin::error::CancelledError));
                        }
                        () = tokio::time::sleep(jittered(backoff)) => {}
                    }
                    let target = self
                        .result_lock()
                        .lock_target(addr, rs.ctoken())
                        .await
                        .with_context(|| format!("locking {addr} to clean it"))?;
                    // Its failure is not one to acquire a lock, which is the
                    // context the notice adds to an `Err`.
                    let pass = Arc::clone(&self).clean_pass(&rs, addr, target).await;
                    match &pass {
                        // Still the same reader, as far as the notice says.
                        Ok(p) if p.in_use.as_ref() == Some(&in_use) && p.outcome.removed == 0 => {}
                        _ => return Ok(pass),
                    }
                    backoff = (backoff * 2).min(BUSY_BACKOFF_MAX);
                }
            };
            pass = self
                .acquire_with_notice(&rs, addr, Some(&in_use), retried)
                .await??;
            total.add(&pass.outcome);
        }
        // The last pass tried every revision still there, so an earlier one's
        // failure that did not last is not reported.
        pass.failed.map_or(Ok(()), Err)
    }

    /// List `addr`'s revisions and delete each one nothing reads. Never waits
    /// for a reader, and lets go of `target` when it returns.
    ///
    /// One blocking job: `LocalCache::delete` parks its thread until the sqlite
    /// writer commits, and `limit` of these run at once, which on runtime
    /// workers would take the reactor, the timer wheel and the TUI with them.
    /// The guards move in, so they span the deletes even if the caller is
    /// dropped meanwhile.
    async fn clean_pass(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        target: TargetGuard,
    ) -> Result<CleanPass> {
        let (addr, ctoken) = (addr.clone(), rs.ctoken().clone_arc());
        hcore::blocking::run(move || {
            let mut pass = CleanPass::default();
            let hashins = self
                .local_cache
                .list_target_entries(&addr)
                .with_context(|| format!("clean: list entries for {addr}"))?;
            for hashin in hashins {
                if ctoken.is_cancelled() {
                    pass.in_use = None;
                    pass.failed = Some(anyhow::Error::new(hplugin::error::CancelledError));
                    break;
                }
                match self.clean_revision(&target, &addr, &hashin) {
                    Ok(Revision::InUse) => {
                        pass.in_use.get_or_insert(hashin);
                    }
                    Ok(Revision::Kept) => {}
                    Ok(Revision::Deleted { bytes }) => {
                        pass.outcome.removed += 1;
                        pass.outcome.bytes = pass.outcome.bytes.saturating_add(bytes);
                    }
                    Err(e) if pass.failed.is_none() => pass.failed = Some(e),
                    Err(e) => {
                        // Not a warning: a pass is repeated while a reader is
                        // waited for.
                        tracing::debug!(%addr, hashin, error = %format!("{e:#}"), "clean: another revision failed, continuing");
                    }
                }
            }
            Ok(pass)
        })
        .await
    }

    /// Delete one revision, unless something reads it.
    fn clean_revision(&self, target: &TargetGuard, addr: &Addr, hashin: &str) -> Result<Revision> {
        let Some(_revision) = self
            .result_lock()
            .try_write_revision(target, addr, hashin)
            .with_context(|| format!("clean: lock revision {hashin} of {addr}"))?
        else {
            return Ok(Revision::InUse);
        };
        let entry = self
            .gc_entry(addr, hashin)
            .with_context(|| format!("clean: drop revision {hashin} of {addr}"))?;
        match entry {
            GcEntry::Deleted { bytes } => Ok(Revision::Deleted { bytes }),
            GcEntry::MaybeInUse => Ok(Revision::Kept),
            // It was asked for, and it is still there.
            GcEntry::Unreadable(why) => anyhow::bail!(
                "kept revision {hashin} of {addr}, which this heph cannot read ({why}): \
                 if a newer heph wrote it, clean it with that one"
            ),
        }
    }
}

/// What [`Engine::clean_revision`] did.
enum Revision {
    /// Left alone: something reads it.
    InUse,
    /// Left alone: an uncacheable run's, which may still use it
    /// ([`GcEntry::MaybeInUse`]).
    Kept,
    Deleted {
        bytes: u64,
    },
}

/// The first and the longest pause between two passes over a target with a
/// revision in use, before jitter.
const BUSY_BACKOFF_MIN: Duration = Duration::from_millis(5);
const BUSY_BACKOFF_MAX: Duration = Duration::from_millis(100);

/// What one [`Engine::clean_pass`] did.
#[derive(Debug, Default)]
struct CleanPass {
    outcome: TargetOutcome,
    /// The first revision left alone because something reads it.
    in_use: Option<String>,
    /// The first revision that could not be deleted. The others were still
    /// tried, and the next pass tries this one again.
    failed: Option<anyhow::Error>,
}

/// `d` scaled by a random factor in [0.5, 1.5), so two cleans waiting for the
/// same reader do not retry in lockstep.
fn jittered(d: Duration) -> Duration {
    let per_mille = (uuid::Uuid::new_v4().as_u128() % 1000) as u32;
    d * (500 + per_mille) / 1000
}

/// Fold one finished clean task into `stats`. Per-target errors and task
/// panics are logged and counted, never propagated. Emits one `GcTargetSwept`
/// per target — including failures — so the TUI's explored count advances in
/// step with the work.
fn fold_clean_outcome(
    joined: std::result::Result<(Addr, TargetOutcome, Result<()>), tokio::task::JoinError>,
    rs: &RequestState,
    stats: &mut CleanStats,
) {
    match joined {
        Ok((addr, o, res)) => {
            if o.removed > 0 {
                stats.targets_cleaned += 1;
            }
            stats.revisions_removed += o.removed;
            stats.bytes_removed = stats.bytes_removed.saturating_add(o.bytes);
            if let Err(e) = res {
                tracing::warn!(%addr, error = %format!("{e:#}"), "clean: target failed, continuing");
                stats.errored += 1;
            }
            emit_target_swept(rs, o.removed, o.bytes);
        }
        Err(join_err) => {
            tracing::warn!(error = %join_err, "clean: target task panicked, continuing");
            stats.errored += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::cache_test_support::{addr, addr_in, present, test_engine, write_revision};
    use crate::engine::local_cache_test_double::ForwardingCache;
    use hmodel::htpkg::PkgBuf;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// `//...` — the no-argument selection.
    fn everything() -> Matcher {
        Matcher::PackagePrefix(PkgBuf::from(""))
    }

    #[tokio::test]
    async fn cleans_every_revision_of_the_selected_target() {
        // Not just the ones GC would trim: `clean` ignores `cache.history`
        // entirely, so even the newest revision goes.
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out_x.tar"]);
        write_revision(&engine, &a, "h2", 200, &["out_x.tar"]);
        write_revision(&engine, &a, "h3", 300, &["out_x.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &Matcher::Addr(a.clone()), Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(stats.targets_cleaned, 1);
        assert_eq!(stats.revisions_removed, 3);
        assert_eq!(stats.errored, 0);
        // Three revisions × one 4-byte artifact each.
        assert_eq!(stats.bytes_removed, 12);
        for h in ["h1", "h2", "h3"] {
            assert!(!present(&engine, &a, h), "{h} must be gone");
        }
        // The artifacts go with the manifest, not just the manifest key.
        assert!(
            !engine
                .local_cache
                .exists(&a, "h3", "out_x.tar")
                .expect("exists")
        );
    }

    #[tokio::test]
    async fn a_revision_that_cannot_be_deleted_keeps_no_other() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut engine = Engine::new(Config::for_tests(dir.path())).expect("engine");
        engine.local_cache = Arc::new(
            ForwardingCache::new(Arc::clone(&engine.local_cache))
                .fails_delete(|_, hashin, _| hashin == "h2"),
        );
        let engine = Arc::new(engine);
        let a = addr("t");
        for (at, hashin) in (100..).zip(["h1", "h2", "h3"]) {
            write_revision(&engine, &a, hashin, at, &["out.tar"]);
        }

        let stats = Arc::clone(&engine)
            .clean(engine.new_state(), &everything(), Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(
            ["h1", "h2", "h3"].map(|h| present(&engine, &a, h)),
            [false, true, false]
        );
        assert_eq!((stats.targets_cleaned, stats.revisions_removed), (1, 2));
        assert!(stats.bytes_removed > 0);
        assert_eq!(stats.errored, 1, "the failure is still reported");
    }

    /// What this heph cannot read it keeps, and says so: it was asked to delete
    /// it. An uncacheable run's leftovers are no cache entry, and no failure.
    #[tokio::test]
    async fn an_unreadable_revision_is_kept_and_reported() {
        for (hashin, name, errored) in [
            ("h1", "manifest-v9.borsh", 1),
            ("h1", crate::engine::local_cache::MANIFEST_CURRENT, 1),
            ("h1_123", "v3.g0123456789abcdef.o.raw", 0),
        ] {
            let (engine, _dir) = test_engine();
            let a = addr("t");
            let mut w = engine.local_cache.writer(&a, hashin, name).expect("writer");
            std::io::Write::write_all(&mut w, b"not one this heph reads").expect("write");
            w.commit().expect("commit");
            write_revision(&engine, &a, "h2", 100, &["out.tar"]);

            let stats = Arc::clone(&engine)
                .clean(engine.new_state(), &everything(), Discovery::Complete)
                .await
                .expect("clean");

            assert!(
                engine.local_cache.exists(&a, hashin, name).expect("exists"),
                "{hashin} {name} was deleted"
            );
            assert!(!present(&engine, &a, "h2"), "{name}: the other goes");
            assert_eq!(
                (stats.revisions_removed, stats.errored),
                (1, errored),
                "{hashin} {name}"
            );
        }
    }

    #[tokio::test]
    async fn an_unmatched_target_is_left_alone() {
        let (engine, _dir) = test_engine();
        let victim = addr("victim");
        let bystander = addr("bystander");
        write_revision(&engine, &victim, "h1", 100, &["out.tar"]);
        write_revision(&engine, &bystander, "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &Matcher::Addr(victim.clone()), Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(stats.targets_cleaned, 1, "exactly one addr selected");
        assert_eq!(stats.revisions_removed, 1);
        assert!(!present(&engine, &victim, "h1"));
        assert!(present(&engine, &bystander, "h1"), "bystander survives");
    }

    #[tokio::test]
    async fn a_package_prefix_selects_the_whole_subtree() {
        let (engine, _dir) = test_engine();
        let inside = addr_in("cmd/server", "bin");
        let deeper = addr_in("cmd/server/sub", "lib");
        let outside = addr_in("cmdx", "bin");
        for a in [&inside, &deeper, &outside] {
            write_revision(&engine, a, "h1", 100, &["out.tar"]);
        }

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(
                rs,
                &Matcher::PackagePrefix(PkgBuf::from("cmd")),
                Discovery::Complete,
            )
            .await
            .expect("clean");

        assert_eq!(stats.targets_cleaned, 2);
        assert_eq!(stats.revisions_removed, 2);
        assert!(!present(&engine, &inside, "h1"));
        assert!(!present(&engine, &deeper, "h1"));
        // `cmdx` shares a *string* prefix with `cmd` but not a path prefix.
        assert!(
            present(&engine, &outside, "h1"),
            "//cmdx is not under //cmd"
        );
    }

    #[tokio::test]
    async fn variants_of_one_target_are_distinct_addrs() {
        // Cache keys carry the variant args, and so does the matcher: cleaning
        // `//pkg:t` must not take `//pkg:t@variant=race` with it. A package
        // matcher is the way to clean every variant at once.
        let (engine, _dir) = test_engine();
        let plain = addr("t");
        let variant = Addr::new(
            PkgBuf::from("pkg"),
            "t".to_string(),
            [("variant".to_string(), "race".to_string())]
                .into_iter()
                .collect(),
        );
        write_revision(&engine, &plain, "h1", 100, &["out.tar"]);
        write_revision(&engine, &variant, "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &Matcher::Addr(plain.clone()), Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(stats.revisions_removed, 1);
        assert!(!present(&engine, &plain, "h1"));
        assert!(
            present(&engine, &variant, "h1"),
            "the variant is its own addr"
        );

        // …and the package matcher does take both.
        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                Discovery::Complete,
            )
            .await
            .expect("clean");
        assert_eq!(stats.revisions_removed, 1, "only the variant was left");
        assert!(!present(&engine, &variant, "h1"));
    }

    #[tokio::test]
    async fn no_argument_clears_the_whole_cache() {
        let (engine, _dir) = test_engine();
        let a = addr_in("a", "t");
        let b = addr_in("b/c", "t");
        write_revision(&engine, &a, "h1", 100, &["out.tar"]);
        write_revision(&engine, &a, "h2", 200, &["out.tar"]);
        write_revision(&engine, &b, "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &everything(), Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(stats.targets_cleaned, 2);
        assert_eq!(stats.revisions_removed, 3);
        assert!(!present(&engine, &a, "h1"));
        assert!(!present(&engine, &a, "h2"));
        assert!(!present(&engine, &b, "h1"));
    }

    #[tokio::test]
    async fn is_idempotent() {
        // Cleaning an already-clean selection is a success that removed nothing
        // — the postcondition holds either way. It must not error, or every
        // scripted `heph tool clean` would have to special-case its second run.
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        Arc::clone(&engine)
            .clean(rs, &everything(), Discovery::Complete)
            .await
            .expect("first clean");
        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &everything(), Discovery::Complete)
            .await
            .expect("second clean");

        assert_eq!(stats.revisions_removed, 0);
        assert_eq!(stats.targets_cleaned, 0);
        assert_eq!(stats.errored, 0);
    }

    #[tokio::test]
    async fn a_matcher_selecting_nothing_is_not_an_error() {
        // An all-zero `CleanStats` is what the CLI turns into "no cached entries
        // match …" rather than a zero-shaped success.
        let (engine, _dir) = test_engine();
        write_revision(&engine, &addr("t"), "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(
                rs,
                &Matcher::Package(PkgBuf::from("nowhere")),
                Discovery::Complete,
            )
            .await
            .expect("clean");

        assert_eq!(stats, CleanStats::default());
        assert!(present(&engine, &addr("t"), "h1"), "nothing was touched");
    }

    #[tokio::test]
    async fn a_selection_needing_the_graph_is_answered_by_the_graph() {
        // This engine has no providers, so the graph is empty while the cache is
        // not. A `label(...)` selection must therefore match nothing — and the
        // package matcher over the very same cache must still clean, which is
        // what proves the addr-only path never consults the graph at all.
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out.tar"]);

        let rs = engine.new_state();
        let by_label = Arc::clone(&engine)
            .clean(rs, &Matcher::Label("test".to_string()), Discovery::Complete)
            .await
            .expect("clean by label");
        assert_eq!(by_label, CleanStats::default(), "{by_label:?}");
        assert!(present(&engine, &a, "h1"), "nothing was deleted");

        let rs = engine.new_state();
        let by_pkg = Arc::clone(&engine)
            .clean(
                rs,
                &Matcher::Package(PkgBuf::from("pkg")),
                Discovery::Complete,
            )
            .await
            .expect("clean by package");
        assert_eq!(by_pkg.revisions_removed, 1, "{by_pkg:?}");
        assert!(!present(&engine, &a, "h1"));
    }

    /// `clean` resolves a graph selection on a private request that is gone by
    /// the time it returns. What that walk could not resolve lands in the
    /// caller's sink instead, and what did resolve is still cleaned.
    #[tokio::test]
    async fn clean_forwards_skips_to_the_callers_request() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let good = addr("good");
        let provider = hbuiltins::pluginstatictarget::Provider::new(vec![
            hbuiltins::pluginstatictarget::Target {
                addr: good.format(),
                driver: "exec".to_string(),
                labels: vec!["x".to_string()],
                ..Default::default()
            },
        ])
        .expect("provider");
        engine
            .register_provider(move |_| Box::new(provider))
            .expect("register");
        engine
            .register_provider(|_| {
                Box::new(
                    crate::engine::fault_provider::FaultProvider::unresolvable(vec![addr("bad")])
                        .expect("fault provider"),
                )
            })
            .expect("register");
        let engine = Arc::new(engine);
        write_revision(&engine, &good, "h1", 100, &["out.tar"]);

        let gaps = crate::engine::Gaps::new("label(x)");
        let stats = Arc::clone(&engine)
            .clean(
                engine.new_state(),
                &Matcher::Label("x".to_string()),
                Discovery::KeepGoing(gaps.clone()),
            )
            .await
            .expect("a partial selection still cleans what matched");
        assert_eq!(stats.revisions_removed, 1, "{stats:?}");
        assert!(!present(&engine, &good, "h1"));
        let report = gaps.report();
        assert_eq!(report.skipped, 1, "{report:?}");
        assert_eq!(
            report.groups[0].examples[0].scope,
            crate::engine::discovery::GapScope::Target(
                hmodel::htaddr::parse_addr("//pkg:bad").expect("addr")
            )
        );
    }

    #[tokio::test]
    async fn a_nested_addr_only_matcher_still_skips_the_graph() {
        // Same reasoning as above: this engine's graph is empty, so a selection
        // that cleaned anything here provably never asked it.
        let (engine, _dir) = test_engine();
        let keep = addr_in("vendor/x", "t");
        let drop = addr_in("app", "t");
        write_revision(&engine, &keep, "h1", 100, &["out.tar"]);
        write_revision(&engine, &drop, "h1", 100, &["out.tar"]);

        let m = Matcher::And(vec![
            everything(),
            Matcher::Not(Box::new(Matcher::PackagePrefix(PkgBuf::from("vendor")))),
        ]);
        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &m, Discovery::Complete)
            .await
            .expect("clean");

        assert_eq!(stats.revisions_removed, 1);
        assert!(present(&engine, &keep, "h1"));
        assert!(!present(&engine, &drop, "h1"));
    }

    /// An engine with `fan_out == 2` whose cache records, at each step of the
    /// `list_targets` enumeration, how many clean tasks have started by then.
    ///
    /// A clean task announces itself by its `list_target_entries` call, which is
    /// the first thing `clean_addr` does — so the log is a direct read of
    /// "enumeration progress vs work started".
    fn test_engine_watching_enumeration() -> (Arc<Engine>, Arc<Mutex<Vec<usize>>>, tempfile::TempDir)
    {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            // `fan_out` is `2 * parallelism`, so this pins the in-flight cap
            // at 2 and keeps the corpus the test needs small.
            parallelism: Some(1),
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        let started = Arc::new(AtomicUsize::new(0));
        let observed = Arc::new(Mutex::new(Vec::new()));
        engine.local_cache = Arc::new(
            ForwardingCache::new(Arc::clone(&engine.local_cache))
                .on_list_target_entries({
                    let started = Arc::clone(&started);
                    move |_| {
                        started.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .on_list_targets_item({
                    let (started, observed) = (Arc::clone(&started), Arc::clone(&observed));
                    move |_| {
                        observed
                            .lock()
                            .expect("observed")
                            .push(started.load(Ordering::SeqCst));
                    }
                }),
        );
        (Arc::new(engine), observed, dir)
    }

    #[tokio::test]
    async fn the_cache_selection_is_never_materialized() {
        // The property, for the addr-only path — the one `all //...` takes, where
        // the selection is as large as the cache: it streams into a delete loop
        // bounded by `fan_out` instead of building the matched set first.
        // (The graph path deliberately does not; see `resolve_selection`.)
        //
        // Observable because a bounded loop must *complete* work to free a slot
        // before it can pull the next target — so the enumeration sees started
        // deletes partway through its own run. A `collect()`-then-delete
        // implementation passes every other test in this module and fails this
        // one: it would drain all 12 steps with the counter still at 0. That is
        // the regression this exists to catch, since the two are otherwise
        // indistinguishable from the outside.
        let (engine, observed, _dir) = test_engine_watching_enumeration();
        // Comfortably more than the in-flight cap of 2.
        for i in 0..12 {
            write_revision(&engine, &addr(&format!("t{i}")), "h1", 100, &["out.tar"]);
        }

        let rs = engine.new_state();
        let stats = Arc::clone(&engine)
            .clean(rs, &everything(), Discovery::Complete)
            .await
            .expect("clean");
        assert_eq!(stats.targets_cleaned, 12, "{stats:?}");

        let observed = observed.lock().expect("observed").clone();
        assert_eq!(
            observed.len(),
            12,
            "every target was enumerated: {observed:?}"
        );
        assert!(
            observed.iter().any(|&n| n > 0),
            "the whole enumeration ran before any delete started, so the \
             selection was materialized: {observed:?}"
        );
    }

    #[tokio::test]
    async fn deleting_waits_for_a_concurrent_holder_of_the_write_lock() {
        // `clean` deletes under the addr's write lock, so a revision another
        // request is reading or rebuilding cannot vanish mid-flight. Held here
        // by taking the lock first and releasing it only once `clean` is
        // demonstrably parked on it.
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out.tar"]);

        let guard = crate::engine::cache_test_support::wlock(&engine, &a).await;
        let rs = engine.new_state();
        let cleaner = tokio::spawn({
            let engine = Arc::clone(&engine);
            let m = Matcher::Addr(a.clone());
            async move { engine.clean(rs, &m, Discovery::Complete).await }
        });

        // While the lock is held the revision must survive. A sleep is the only
        // observation available (the block is the absence of an event); it
        // cannot produce a false failure — a `clean` that wrongly deleted
        // without the lock would have done so by now.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(
            present(&engine, &a, "h1"),
            "deleted while the lock was held"
        );

        drop(guard);
        let stats = cleaner.await.expect("join").expect("clean");
        assert_eq!(stats.revisions_removed, 1);
        assert!(!present(&engine, &a, "h1"));
    }

    /// A clean that is dropped mid-run — a cancelled command — aborts its delete
    /// tasks rather than detaching them: one parked on the write lock (the
    /// gate) never deletes, even once the lock is free.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dropped_clean_never_deletes_what_it_was_waiting_on() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "h1", 100, &["out.tar"]);

        let gate = crate::engine::cache_test_support::wlock(&engine, &a).await;
        let rs = engine.new_state();
        // Every delete task holds a clone of the request state, so the count
        // says when one has been spawned, and when every one is gone.
        let probe = Arc::clone(&rs);
        let cleaner = tokio::spawn({
            let engine = Arc::clone(&engine);
            let m = Matcher::Addr(a.clone());
            async move { engine.clean(rs, &m, Discovery::Complete).await }
        });

        // The probe, `clean`'s own handle and the delete task's.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&probe) < 3 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the delete task never started"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        cleaner.abort();
        assert!(cleaner.await.expect_err("aborted").is_cancelled());

        // Every delete task ends with the gate still shut. A detached one would
        // stay parked on it. An abort only lands where its task next yields, so
        // a gate opened before this wait could let a task that was mid-poll
        // take the lock and delete.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while Arc::strong_count(&probe) > 1 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "a delete task outlived its clean"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        drop(gate);
        assert!(present(&engine, &a, "h1"), "a dropped clean deleted");
    }

    /// An engine with one revision, "read", that the returned guard reads, and
    /// a clean of it that has met that reader.
    async fn clean_waiting_on_a_reader(
        backend: crate::engine::result_lock::LockBackend,
    ) -> (
        Arc<Engine>,
        tempfile::TempDir,
        crate::engine::result_lock::ResultReadGuard,
        Arc<RequestState>,
        tokio::task::JoinHandle<Result<CleanStats>>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = Arc::new(
            Engine::new(Config {
                lock_backend: backend,
                ..Config::for_tests(dir.path())
            })
            .expect("engine"),
        );
        let a = addr("t");
        write_revision(&engine, &a, "read", 100, &["out.tar"]);
        write_revision(&engine, &a, "idle", 200, &["out.tar"]);
        let riding = engine
            .result_lock()
            .read(&a, "read", &hcore::hasync::StdCancellationToken::new())
            .await
            .expect("read");
        let rs = engine.new_state();
        let cleaner = tokio::spawn({
            let (engine, rs) = (Arc::clone(&engine), Arc::clone(&rs));
            async move {
                engine
                    .clean(rs, &Matcher::Addr(addr("t")), Discovery::Complete)
                    .await
            }
        });
        // The first pass deletes the idle revision.
        until("the first pass", || !present(&engine, &a, "idle")).await;
        (engine, dir, riding, rs, cleaner)
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// While clean waits for a reader, a build of the target can start: the
    /// reader may be waiting for one. What that build stores is listed by the
    /// next pass, and goes too.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clean_holds_no_gateway_while_it_waits_and_lists_again() {
        use crate::engine::result_lock::LockBackend;
        for backend in [LockBackend::Fs, LockBackend::Mem] {
            let (engine, _dir, riding, _rs, cleaner) = clean_waiting_on_a_reader(backend).await;
            let a = addr("t");

            let gateway = tokio::time::timeout(
                Duration::from_secs(10),
                crate::engine::cache_test_support::wlock(&engine, &a),
            )
            .await
            .expect("clean kept the gateway while it waited for a reader");
            write_revision(&engine, &a, "built meanwhile", 300, &["out.tar"]);
            drop(gateway);

            until("the re-listing", || {
                !present(&engine, &a, "built meanwhile")
            })
            .await;
            assert!(present(&engine, &a, "read"), "{backend:?}: deleted in use");
            assert!(!cleaner.is_finished(), "{backend:?}: gave up on the reader");

            drop(riding);
            let stats = tokio::time::timeout(Duration::from_secs(10), cleaner)
                .await
                .expect("clean never saw the reader let go")
                .expect("join")
                .expect("clean");
            assert_eq!(stats.revisions_removed, 3, "{backend:?}");
            assert_eq!(stats.errored, 0, "{backend:?}");
            assert!(!present(&engine, &a, "read"), "{backend:?}");
        }
    }

    /// A clean cancelled while it waits for a reader ends at once, and leaves
    /// that revision whole and no lock behind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clean_cancelled_while_waiting_for_a_reader_ends() {
        use crate::engine::result_lock::LockBackend;
        let (engine, _dir, riding, rs, cleaner) = clean_waiting_on_a_reader(LockBackend::Fs).await;
        rs.ctoken().cancel();
        let ended = tokio::time::timeout(Duration::from_secs(10), cleaner)
            .await
            .expect("a cancelled clean kept waiting")
            .expect("join");
        // One target's failure is counted, or the whole clean's reported.
        assert!(ended.map_or(true, |stats| stats.errored == 1));

        drop(riding);
        let a = addr("t");
        assert!(present(&engine, &a, "read"), "deleted after the cancel");
        let locks = engine.result_lock();
        let target = locks.try_lock_target(&a).expect("try").expect("free");
        assert!(
            locks
                .try_write_revision(&target, &a, "read")
                .expect("try")
                .is_some(),
            "a cancelled clean kept the revision locked"
        );
    }

    /// A revision another command is reading — a long `heph run` riding it —
    /// makes clean wait for that revision, and only that one: the idle revision
    /// goes at once rather than staying write-locked behind the reader, and
    /// both are gone once the reader lets go.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clean_waits_for_a_read_revision_and_deletes_the_rest_meanwhile() {
        let (engine, _dir) = test_engine();
        let a = addr("t");
        write_revision(&engine, &a, "read", 100, &["out.tar"]);
        write_revision(&engine, &a, "idle", 200, &["out.tar"]);

        let riding = engine
            .result_lock()
            .read(&a, "read", &hcore::hasync::StdCancellationToken::new())
            .await
            .expect("read");
        let rs = engine.new_state();
        let cleaner = tokio::spawn({
            let engine = Arc::clone(&engine);
            let m = Matcher::Addr(a.clone());
            async move { engine.clean(rs, &m, Discovery::Complete).await }
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while present(&engine, &a, "idle") {
            assert!(
                std::time::Instant::now() < deadline,
                "idle revision never cleaned"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(present(&engine, &a, "read"), "deleted under its reader");
        assert!(
            !cleaner.is_finished(),
            "clean must still be waiting on the reader"
        );

        drop(riding);
        let stats = cleaner.await.expect("join").expect("clean");
        assert_eq!(stats.revisions_removed, 2);
        assert!(!present(&engine, &a, "read"));
    }
}
