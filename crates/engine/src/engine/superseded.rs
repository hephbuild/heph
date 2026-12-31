//! Deleting superseded blobs: the blobs that a rebuild left behind in a revision
//! that still exists.
//!
//! A rebuild writes blobs with fresh names and then replaces the manifest. The
//! blobs of the previous build are still stored, but no manifest names them. A
//! resolution may still want them: one that read the old manifest, released the
//! revision, and has not staged its bytes yet. So a delete needs three locks. It
//! only tries each lock, in this order:
//!
//! 1. the home lock, exclusively ([`home_lock`](crate::engine::home_lock)): no
//!    resolution is in progress in any process;
//! 2. the target's gateway: nothing is writing the revision;
//! 3. the revision's write lock: nothing reads it.
//!
//! **The age rule**, for `heph gc` only. A `heph run` of a server is a resolution
//! until the server exits, and would keep every superseded blob of the home for
//! that long. So when `heph gc` finds the home lock busy, it goes on without it,
//! but only in a revision whose newest manifest was written more than
//! [`SUPERSEDED_MAX_AGE`] ago. It still needs the other two locks, so no blob is
//! deleted under a read.
//!
//! The newest manifest is the last one to have replaced another, so every
//! resolution that was given a superseded blob got it before that time. A
//! resolution less than a day old therefore loses nothing, however old the blob
//! is. An older one that is still in progress and has released the revision can
//! lose the blob. It then fails with a `RevisionChangedError`, and never gets
//! other bytes. The blobs of several rebuilds wait for the last rebuild, so a
//! target rebuilt daily beside a server keeps all of its superseded blobs until
//! a `heph gc` finds the home free.
//!
//! The job a rebuild leaves behind does not apply the age rule. If the home stays
//! busy, the job gives up before it looks at any revision. Looking would add work
//! to the end of every run beside a server, and delay the exit.
//!
//! **A delete that did not happen**, for example on a full disk, is found by
//! listing the revision after the wait for the deletes. The revision counts as
//! failed and is not tried again in the same pass. Only the blobs that are gone
//! count as freed.
//!
//! **What is held while the deletes commit.** The cache's write queue can stall
//! for minutes behind another process's `VACUUM`. Every resolution on the home
//! needs the home lock, so nothing waits for the queue under that lock. The queue
//! is drained before the lock is taken, the deletes are only queued under it, and
//! it is released before the wait for them. The gateways and the write locks of
//! the revisions are kept until the deletes have landed, for two reasons:
//! - A request that still holds the old manifest takes a read on the revision
//!   and checks whether its blobs remain (`GuardSlot::hold`). In another process,
//!   it would find a blob whose delete is still queued, and lose it under its
//!   read.
//! - A blob mirrored from a remote is named by its digest, so a later mirror of
//!   the revision uses the name again. The late delete would remove the new blob.
//!
//! This cannot deadlock. Nothing here waits for a lock. It does wait for the
//! write queue while it holds the gateways and the write locks, but the write
//! queue waits for none of heph's locks.

use crate::engine::Engine;
use crate::engine::home_lock::Reclaiming;
use crate::engine::local_cache::{
    UndecodableManifest, is_manifest_name, is_tmp_revision_key, is_unknown_manifest_name,
};
use crate::engine::result_lock::{RevisionWriteGuard, TargetGuard};
use anyhow::{Context as _, Result};
use hmodel::htaddr::Addr;
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

/// How long after the last rebuild of a revision `heph gc` may delete its
/// superseded blobs while the home is busy. See the module doc.
pub(crate) const SUPERSEDED_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// `2025-01-01` in unix milliseconds. No manifest is older, so an earlier time
/// comes from a wrong clock.
const EARLIEST_PLAUSIBLE_MS: i64 = 1_735_689_600_000;

/// What a reclaim does while something resolves on the home.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BusyHome {
    /// Do nothing, and leave every revision for later.
    Leave,
    /// Delete the blobs superseded more than [`SUPERSEDED_MAX_AGE`] ago.
    DeleteOld,
}

/// The most blobs deleted, and about the longest time spent, in one hold of the
/// home lock. Every resolution that starts during a hold waits for it. The time
/// limit ends a hold of many small revisions. Each hold costs a [`HOLD_PAUSE`],
/// which the exit of the run waits for.
const HOLD_BLOBS: usize = 512;
const HOLD_TIME: Duration = Duration::from_millis(20);

/// The pause between two holds. Longer than a waiting resolution sleeps between
/// two tries (`home_lock::SHARED_POLL_MAX`), so each gap lets every waiter in.
const HOLD_PAUSE: Duration = Duration::from_millis(10);

/// What an [`Engine::reclaim_superseded`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReclaimReport {
    /// Blobs that are gone, and the bytes they took.
    pub blobs: usize,
    pub bytes: u64,
    /// Revisions left with superseded blobs for later: something may still use
    /// them, or the run was cancelled first.
    pub busy: usize,
    /// Revisions that failed; each is logged.
    pub failed: usize,
}

/// The blobs of a revision that no manifest of it names.
#[derive(Debug)]
struct Superseded {
    names: Vec<String>,
    /// When the newest manifest was written, in unix milliseconds. No
    /// resolution was given any of `names` after that time.
    replaced_ms: i64,
}

/// The deletes one hold queued in one revision, and the lock on it.
struct Deletes {
    hashin: String,
    /// Each blob, with its stored bytes.
    blobs: Vec<(String, u64)>,
    /// Why queueing them failed. Some may be queued all the same.
    error: Option<anyhow::Error>,
    _revision: RevisionWriteGuard,
}

/// What one hold queued, by target, with the locks on it. The locks are kept
/// until the deletes have settled. The locks of the revisions are released
/// before the lock of their target.
type Deleting = HashMap<Addr, (Vec<Deletes>, TargetGuard)>;

/// The result of one try at one revision.
enum Tried {
    /// Nothing superseded is left.
    Done,
    /// The hold's budget ran out first.
    Unfinished,
    /// Something else holds a lock that the try needs.
    Busy,
}

impl Engine {
    /// Whether `(addr, hashin)` stores blobs that none of its manifests names.
    /// Takes no lock, so the answer is a hint. Reads the durable cache.
    pub(crate) fn has_superseded(&self, addr: &Addr, hashin: &str) -> Result<bool> {
        Ok(self.superseded(addr, hashin)?.is_some())
    }

    /// `has_superseded`, for tests outside this crate.
    #[cfg(any(test, feature = "test-support"))]
    pub fn stores_superseded(&self, addr: &Addr, hashin: &str) -> Result<bool> {
        self.has_superseded(addr, hashin)
    }

    /// `None` when there is nothing to delete, or when this cannot tell:
    /// - an uncacheable revision, whose manifest may be in another process's
    ///   memory;
    /// - a revision with no manifest, which `gc_entry` handles;
    /// - a revision with a manifest this version cannot read.
    fn superseded(&self, addr: &Addr, hashin: &str) -> Result<Option<Superseded>> {
        if is_tmp_revision_key(hashin) {
            return Ok(None);
        }
        // List the names before reading the manifests. A blob stored after the
        // listing is then not in `names`, and a blob whose manifest lands after
        // the listing is named by a manifest read below.
        let mut names = self
            .local_cache
            .list_entry_names(addr, hashin)
            .with_context(|| format!("list the cache entry {addr} {hashin}"))?;
        if names.iter().any(|n| is_unknown_manifest_name(n)) {
            return Ok(None);
        }
        let manifests = match Self::read_all_manifests(&self.local_cache, addr, hashin) {
            Ok(manifests) => manifests,
            Err(e) if e.is::<UndecodableManifest>() => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(manifest_nanos) = manifests.iter().map(|m| m.created_at_nanos).max() else {
            return Ok(None);
        };
        let named: HashSet<&str> = manifests
            .iter()
            .flat_map(|m| m.artifacts.iter().map(|a| a.name.as_str()))
            .collect();
        names.retain(|n| !is_manifest_name(n) && !named.contains(n.as_str()));
        Ok((!names.is_empty()).then_some(Superseded {
            names,
            replaced_ms: manifest_nanos / 1_000_000,
        }))
    }

    /// Delete the superseded blobs of `revisions` that nothing may still want.
    /// Each hold of the home lock is bounded, with a pause between two holds.
    ///
    /// A busy revision is tried once more after `retry`, and then left for its
    /// next rebuild or the next `heph gc`. Under [`BusyHome::Leave`], a busy home
    /// makes every revision busy. Stops early, between two holds, once `go_on`
    /// returns false.
    ///
    /// Parks the thread: call it from a blocking job.
    pub(crate) fn reclaim_superseded(
        &self,
        revisions: Vec<(Addr, String)>,
        busy_home: BusyHome,
        retry: Duration,
        go_on: &dyn Fn() -> bool,
    ) -> ReclaimReport {
        let mut report = ReclaimReport::default();
        let mut busy = self.reclaim_pass(revisions, busy_home, &mut report, go_on);
        if !busy.is_empty() && go_on() {
            std::thread::sleep(retry);
            busy = self.reclaim_pass(busy, busy_home, &mut report, go_on);
        }
        report.busy = busy.len();
        report
    }

    /// One try at each of `revisions`. Returns those left for later.
    fn reclaim_pass(
        &self,
        revisions: Vec<(Addr, String)>,
        busy_home: BusyHome,
        report: &mut ReclaimReport,
        go_on: &dyn Fn() -> bool,
    ) -> Vec<(Addr, String)> {
        let mut queue = VecDeque::from(revisions);
        let mut busy = Vec::new();
        while !queue.is_empty() && go_on() {
            // Drain before taking the home lock, so that a read under the lock
            // does not wait for a write this process queued.
            self.sqlite_writes.drain_queued_writes_blocking();
            // The drain can take minutes.
            if !go_on() {
                break;
            }
            let mut deleting = Deleting::new();
            let home = match self.home_lock.try_reclaim() {
                Ok(home) => home,
                Err(e) => {
                    tracing::warn!(
                        error = %format!("{e:#}"),
                        "superseded cache blobs were not cleaned up"
                    );
                    report.failed += queue.len();
                    return busy;
                }
            };
            if home.is_none() && busy_home == BusyHome::Leave {
                break;
            }
            let until = Instant::now() + HOLD_TIME;
            let mut budget = HOLD_BLOBS;
            while budget > 0
                && Instant::now() < until
                && let Some((addr, hashin)) = queue.pop_front()
            {
                // Catch a panic, so that one revision does not stop the rest.
                let tried = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.reclaim_revision(home.as_ref(), &addr, &hashin, &mut budget, &mut deleting)
                }))
                .unwrap_or_else(|_| Err(anyhow::anyhow!("panicked")));
                match tried {
                    Ok(Tried::Done) => {}
                    Ok(Tried::Unfinished) => queue.push_front((addr, hashin)),
                    Ok(Tried::Busy) => busy.push((addr, hashin)),
                    Err(e) => {
                        tracing::warn!(
                            %addr, hashin, error = %format!("{e:#}"),
                            "superseded cache blobs were not cleaned up"
                        );
                        report.failed += 1;
                    }
                }
            }
            let held = home.is_some();
            drop(home);
            if !deleting.is_empty() {
                self.sqlite_writes.drain_queued_writes_blocking();
                let failed = self.settle_deletes(deleting, report);
                // Drop the failed revisions. A retry would fail again, and the
                // loop would never end.
                let keep = |(addr, hashin): &(Addr, String)| {
                    !failed.iter().any(|(a, h)| a == addr && h == hashin)
                };
                queue.retain(keep);
                busy.retain(keep);
            }
            if held && !queue.is_empty() {
                std::thread::sleep(HOLD_PAUSE);
            }
        }
        busy.extend(queue);
        busy
    }

    /// Count which deletes of one hold happened, and release their locks. The
    /// caller has already waited for the deletes. Returns the revisions where a
    /// delete did not happen.
    fn settle_deletes(
        &self,
        deleting: Deleting,
        report: &mut ReclaimReport,
    ) -> Vec<(Addr, String)> {
        let mut failed = Vec::new();
        for (addr, (revisions, _target)) in deleting {
            for Deletes {
                hashin,
                mut blobs,
                error,
                _revision,
            } in revisions
            {
                let wanted = blobs.len();
                let left = self
                    .local_cache
                    .list_entry_names(&addr, &hashin)
                    .with_context(|| format!("list the cache entry {addr} {hashin}"));
                let error = match left {
                    Ok(left) => {
                        blobs.retain(|(name, _)| !left.contains(name));
                        error.or_else(|| {
                            let left = wanted - blobs.len();
                            (left > 0).then(|| {
                                anyhow::anyhow!("{left} of {wanted} deletes did not commit")
                            })
                        })
                    }
                    Err(e) => {
                        blobs.clear();
                        Some(e)
                    }
                };
                let bytes = blobs.iter().map(|(_, bytes)| bytes).sum::<u64>();
                report.blobs += blobs.len();
                report.bytes = report.bytes.saturating_add(bytes);
                tracing::debug!(%addr, hashin, blobs = blobs.len(), bytes, "superseded blobs deleted");
                if let Some(e) = error {
                    tracing::warn!(
                        %addr, hashin, error = %format!("{e:#}"),
                        "superseded cache blobs were not cleaned up"
                    );
                    report.failed += 1;
                    failed.push((addr.clone(), hashin));
                }
            }
        }
        failed
    }

    /// Queue the delete of up to `budget` superseded blobs of one revision. The
    /// deletes go into `deleting` with their locks, and the caller keeps it until
    /// the deletes have settled. `home` is the home lock. It is `None` when the
    /// lock is busy, and then the age rule decides.
    fn reclaim_revision(
        &self,
        home: Option<&Reclaiming>,
        addr: &Addr,
        hashin: &str,
        budget: &mut usize,
        deleting: &mut Deleting,
    ) -> Result<Tried> {
        // The gateway is already held when this hold deletes in another revision
        // of the target.
        let locked = match deleting.get(addr) {
            Some(_) => None,
            None => {
                let Some(target) = self
                    .result_lock()
                    .try_lock_target(addr)
                    .with_context(|| format!("locking {addr}"))?
                else {
                    return Ok(Tried::Busy);
                };
                Some(target)
            }
        };
        let Some(target) = locked
            .as_ref()
            .or_else(|| deleting.get(addr).map(|(_, target)| target))
        else {
            return Ok(Tried::Busy);
        };
        let Some(revision) = self
            .result_lock()
            .try_write_revision(target, addr, hashin)
            .with_context(|| format!("locking revision {hashin} of {addr}"))?
        else {
            return Ok(Tried::Busy);
        };
        // A cancelled build releases its locks while its writes are still queued,
        // and a read of the revision would wait for those writes.
        if self.sqlite_writes.has_queued(addr, hashin) {
            return Ok(Tried::Busy);
        }
        let Some(Superseded {
            mut names,
            replaced_ms,
        }) = self.superseded(addr, hashin)?
        else {
            return Ok(Tried::Done);
        };
        if home.is_none() && !past_max_age(replaced_ms, self.wall_clock.now_ms()) {
            return Ok(Tried::Busy);
        }
        let unfinished = names.len() > *budget;
        names.truncate(*budget);
        let mut blobs = Vec::with_capacity(names.len());
        for name in names {
            let bytes = self.stored_bytes(addr, hashin, &[&name])?;
            blobs.push((name, bytes));
        }
        *budget -= blobs.len();
        let names: Vec<&str> = blobs.iter().map(|(name, _)| name.as_str()).collect();
        let error = self
            .local_cache
            .queue_delete_all(addr, hashin, &names)
            .with_context(|| format!("delete superseded blobs of {addr} {hashin}"))
            .err();
        // Record the deletes even when queueing failed: some may be queued.
        let deletes = Deletes {
            hashin: hashin.to_string(),
            blobs,
            error,
            _revision: revision,
        };
        match locked {
            Some(target) => {
                deleting.insert(addr.clone(), (vec![deletes], target));
            }
            None => {
                if let Some((revisions, _)) = deleting.get_mut(addr) {
                    revisions.push(deletes);
                }
            }
        }
        Ok(if unfinished {
            Tried::Unfinished
        } else {
            Tried::Done
        })
    }
}

/// Whether a manifest written at `written_ms` is older than
/// [`SUPERSEDED_MAX_AGE`]. False when the time cannot be right: in the future, or
/// before [`EARLIEST_PLAUSIBLE_MS`].
fn past_max_age(written_ms: i64, now_ms: i64) -> bool {
    let max_age_ms = i64::try_from(SUPERSEDED_MAX_AGE.as_millis()).unwrap_or(i64::MAX);
    written_ms >= EARLIEST_PLAUSIBLE_MS && now_ms.saturating_sub(written_ms) > max_age_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::cache_codec::Generation;
    use crate::engine::cache_test_support::{addr, present, wlock, write_revision};
    use crate::engine::driver::{self, outputartifact};
    use crate::engine::request_state::RequestState;
    use crate::engine::result::{OutputMatcher, ResultOptions};
    use crate::engine::{Config, LockBackend, MemCacheOptions};
    use hcore::hasync::{Cancellable, StdCancellationToken};
    use std::io::Write as _;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};

    /// Above every in-memory and spill threshold of [`engine_at`].
    const BIG: usize = 64 * 1024;

    /// Every run writes different bytes, so each rebuild supersedes a blob.
    struct ChangingDriver(AtomicU8);

    #[async_trait::async_trait]
    impl driver::Driver for ChangingDriver {
        fn config(&self, _r: driver::ConfigRequest) -> Result<driver::ConfigResponse> {
            Ok(driver::ConfigResponse {
                name: "changing".to_string(),
            })
        }
        fn schema(&self) -> driver::DriverSchema {
            driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            r: driver::ParseRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<driver::ParseResponse> {
            Ok(driver::ParseResponse {
                target_def: driver::targetdef::TargetDef {
                    addr: r.target_spec.addr.clone(),
                    outputs: vec![driver::targetdef::Output {
                        group: "main".to_string(),
                        paths: vec![],
                    }],
                    cache: driver::targetdef::CacheConfig::on(false),
                    hash: b"changing-def".to_vec(),
                    ..Default::default()
                },
            })
        }
        async fn apply_transitive(
            &self,
            r: driver::ApplyTransitiveRequest,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<driver::ApplyTransitiveResponse> {
            Ok(driver::ApplyTransitiveResponse {
                target_def: r.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            _r: driver::RunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<driver::RunResponse> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(driver::RunResponse {
                artifacts: vec![outputartifact::OutputArtifact {
                    group: "main".to_string(),
                    name: "out".to_string(),
                    r#type: outputartifact::Type::Output,
                    content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                        data: vec![n; BIG],
                        path: "out".to_string(),
                        x: false,
                    }),
                    hashout: format!("out-{n}"),
                }],
                ..Default::default()
            })
        }
        async fn run_shell<'a, 'io>(
            &self,
            _r: driver::RunRequest<'a, 'io>,
            _c: &(dyn Cancellable + Send + Sync),
        ) -> Result<driver::RunResponse> {
            anyhow::bail!("no shell")
        }
    }

    /// An engine over the home under `root`, as another process would have.
    fn engine_at(root: &Path) -> Arc<Engine> {
        let _rt = crate::engine::test_rt_enter();
        let mut engine = Engine::new(Config {
            parallelism: None,
            lock_backend: LockBackend::Fs,
            spill_threshold_bytes: 1024,
            mem_cache: MemCacheOptions {
                capacity_bytes: 0,
                ..Default::default()
            },
            ..Config::for_tests(root)
        })
        .expect("engine");
        engine
            .register_driver(|_| Box::new(ChangingDriver(AtomicU8::new(0))))
            .expect("driver");
        let provider = crate::engine::fault_provider::FaultProvider::new(
            vec![hbuiltins::pluginstatictarget::Target {
                addr: "//pkg:t".to_string(),
                driver: "changing".to_string(),
                ..Default::default()
            }],
            Default::default(),
        )
        .expect("provider");
        engine
            .register_provider(move |_| Box::new(provider))
            .expect("register provider");
        Arc::new(engine)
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

    fn reclaim(engine: &Engine, a: &Addr, hashin: &str) -> ReclaimReport {
        engine.reclaim_superseded(
            vec![(a.clone(), hashin.to_string())],
            BusyHome::DeleteOld,
            Duration::ZERO,
            &|| true,
        )
    }

    /// A revision written `now` with one superseded blob, small or spilled.
    fn plant(engine: &Engine, a: &Addr) {
        let now = engine.wall_clock.now_ms() * 1_000_000;
        put(engine, a, "h1", "v3.gold.o.raw", &[1; BIG]);
        write_revision(engine, a, "h1", now, &["o.tar"]);
    }

    #[tokio::test]
    async fn a_busy_home_keeps_superseded_blobs_for_a_day_and_a_reader_for_ever() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        plant(&engine, &a);
        let ctoken = StdCancellationToken::new();
        let before = names(&engine, &a, "h1");
        let busy = ReclaimReport {
            busy: 1,
            ..Default::default()
        };

        let resolving = other.home_lock.resolving(&ctoken).await.expect("resolving");
        engine.advance_wall_clock(Duration::from_secs(23 * 60 * 60 + 59 * 60));
        assert_eq!(reclaim(&engine, &a, "h1"), busy, "under a day");

        engine.advance_wall_clock(Duration::from_secs(120));
        let read = other.result_lock().read(&a, "h1", &ctoken).await;
        let read = read.expect("read");
        assert_eq!(reclaim(&engine, &a, "h1"), busy, "over a day, read");
        drop(read);
        let gateway = wlock(&other, &a).await;
        assert_eq!(reclaim(&engine, &a, "h1"), busy, "over a day, being built");
        drop(gateway);
        assert_eq!(names(&engine, &a, "h1"), before);

        let report = reclaim(&engine, &a, "h1");
        assert_eq!((report.blobs, report.bytes), (1, BIG as u64), "{report:?}");
        assert!(present(&engine, &a, "h1"));
        assert_eq!(names(&engine, &a, "h1").len(), 2, "manifest and its blob");
        drop(resolving);
    }

    #[tokio::test]
    async fn a_free_home_still_keeps_what_is_read_or_being_built() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        plant(&engine, &a);
        let ctoken = StdCancellationToken::new();

        let read = other.result_lock().read(&a, "h1", &ctoken).await;
        let read = read.expect("read");
        assert_eq!(reclaim(&engine, &a, "h1").busy, 1);
        drop(read);
        // Another engine halfway through a rebuild: its new blob is stored, its
        // manifest is not.
        let gateway = wlock(&other, &a).await;
        put(&other, &a, "h1", "v3.gnew.o.raw", &[2; BIG]);
        assert_eq!(reclaim(&engine, &a, "h1").busy, 1);
        assert_eq!(names(&engine, &a, "h1").len(), 4, "nothing was deleted");
        drop(gateway);
        assert_eq!(reclaim(&engine, &a, "h1").blobs, 2);
    }

    /// [`reclaim`] on its own thread, for a test that holds the cache's writes
    /// at the same time.
    fn reclaiming(engine: &Arc<Engine>, a: &Addr) -> std::thread::JoinHandle<ReclaimReport> {
        let (engine, a) = (Arc::clone(engine), a.clone());
        std::thread::spawn(move || reclaim(&engine, &a, "h1"))
    }

    fn wait_until(what: &str, done: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while !done() {
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// While the deletes wait for their commit, for example behind another
    /// process's `VACUUM`, the home is free but the revision is not. Otherwise a
    /// request that resolved the revision before would find the blob, and lose it
    /// under its read.
    #[tokio::test]
    async fn deletes_that_wait_to_commit_hold_up_their_revision_and_not_the_home() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let (a, b) = (addr("t"), addr("u"));
        put(&engine, &a, "h1", "v3.gold.o.raw", b"old");
        write_revision(&engine, &a, "h1", 1, &["o.tar"]);
        let ctoken = StdCancellationToken::new();

        let hold = engine.hold_local_cache_writes();
        let job = reclaiming(&engine, &a);
        wait_until("the delete was never queued", || {
            engine.sqlite_writes.has_queued(&a, "h1")
        });

        let resolving =
            tokio::time::timeout(Duration::from_secs(30), other.home_lock.resolving(&ctoken))
                .await
                .expect("a resolution waits for the commit")
                .expect("resolving");
        assert!(
            other
                .result_lock()
                .try_write(&b, "h1")
                .expect("try")
                .is_some()
        );
        assert_eq!(names(&other, &a, "h1").len(), 3, "not landed yet");
        let read = other.result_lock();
        let read = read.read(&a, "h1", &ctoken);
        let read = tokio::time::timeout(Duration::from_millis(100), read).await;
        assert!(read.is_err(), "a read that would lose the blob");
        let gateway = other.result_lock().try_lock_target(&a).expect("try");
        assert!(gateway.is_none(), "a mirror could store the name again");

        drop(hold);
        assert_eq!(job.join().expect("reclaim").blobs, 1);
        assert_eq!(names(&other, &a, "h1").len(), 2);
        assert!(
            other
                .result_lock()
                .try_write(&a, "h1")
                .expect("try")
                .is_some()
        );
        drop(resolving);
    }

    #[tokio::test]
    async fn writes_still_queued_are_waited_for_before_the_home_is_locked() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        write_revision(&engine, &a, "h1", 1, &["o.tar"]);

        let hold = engine.hold_local_cache_writes();
        put(&engine, &a, "h1", "v3.gold.o.raw", b"old");
        // A write queued after the drain is not waited for either.
        let home = engine.home_lock.try_reclaim().expect("try").expect("free");
        let (mut budget, mut deleting) = (HOLD_BLOBS, Deleting::new());
        let tried = engine.reclaim_revision(Some(&home), &a, "h1", &mut budget, &mut deleting);
        assert!(matches!(tried, Ok(Tried::Busy)));
        drop(home);

        let job = reclaiming(&engine, &a);
        for _ in 0..50 {
            let free = other.home_lock.try_reclaim().expect("try");
            assert!(free.is_some(), "locked while it waits for a write");
            drop(free);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        assert!(!job.is_finished());
        drop(hold);
        assert_eq!(job.join().expect("reclaim").blobs, 1, "it sees the write");
    }

    /// Several revisions of one target in one hold share its gateway.
    #[tokio::test]
    async fn every_revision_of_a_target_is_cleaned_in_one_pass() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let a = addr("t");
        let hashins = ["h1", "h2", "h3"];
        for hashin in hashins {
            put(&engine, &a, hashin, "v3.gold.o.raw", b"old");
            write_revision(&engine, &a, hashin, 1, &["o.tar"]);
        }
        let revisions = hashins.map(|h| (a.clone(), h.to_string())).to_vec();
        let report =
            engine.reclaim_superseded(revisions, BusyHome::Leave, Duration::ZERO, &|| true);
        assert_eq!((report.blobs, report.busy), (3, 0));
    }

    /// The cleanup deletes nothing from a revision it cannot judge.
    #[tokio::test]
    async fn a_revision_it_cannot_judge_is_left_alone() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let a = addr("t");
        for (hashin, manifest) in [
            ("h1", Some("manifest-v9.borsh")),
            ("h2", Some(crate::engine::local_cache::MANIFEST_V2)),
            ("h3", None),
            ("h4_123", None),
        ] {
            put(&engine, &a, hashin, "v3.gold.o.raw", &[1; BIG]);
            if hashin != "h3" {
                write_revision(&engine, &a, hashin, 1, &["o.tar"]);
            }
            if let Some(manifest) = manifest {
                put(&engine, &a, hashin, manifest, b"not one this heph reads");
            }
            let before = names(&engine, &a, hashin);
            assert_eq!(reclaim(&engine, &a, hashin), ReclaimReport::default());
            assert_eq!(names(&engine, &a, hashin), before, "{hashin}");
        }
    }

    #[tokio::test]
    async fn more_blobs_than_one_hold_takes_all_go() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let a = addr("t");
        for i in 0..=HOLD_BLOBS {
            put(&engine, &a, "h1", &format!("v3.g{i}.o.raw"), b"old");
        }
        write_revision(&engine, &a, "h1", 1, &["o.tar"]);
        let report = reclaim(&engine, &a, "h1");
        assert_eq!((report.blobs, report.busy), (HOLD_BLOBS + 1, 0));
        assert_eq!(names(&engine, &a, "h1").len(), 2);
    }

    /// `blobs` superseded blobs of 3 bytes in `h1` of `a`.
    fn plant_many(engine: &Engine, a: &Addr, blobs: usize) {
        for i in 0..blobs {
            put(engine, a, "h1", &format!("v3.g{i}.o.raw"), b"old");
        }
        write_revision(engine, a, "h1", 1, &["o.tar"]);
    }

    /// The deletes never commit, as on a full disk, in a revision with more blobs
    /// than one hold deletes. Retrying them would keep the run from exiting.
    #[tokio::test]
    async fn a_failed_delete_is_counted_once_and_does_not_stop_the_rest() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let (a, b) = (addr("stuck"), addr("u"));
        plant_many(&engine, &a, HOLD_BLOBS + 1);
        plant_many(&engine, &b, 1);
        let db = engine.home.join("cache").join("cache.db");
        rusqlite::Connection::open(db)
            .expect("open cache.db")
            .execute_batch(
                "CREATE TRIGGER stuck BEFORE DELETE ON artifacts \
                 WHEN OLD.addr LIKE '%stuck%' \
                 BEGIN SELECT RAISE(ABORT, 'injected'); END;",
            )
            .expect("trigger");

        let revisions = [&a, &b].map(|a| (a.clone(), "h1".to_string())).to_vec();
        let job = std::thread::spawn({
            let engine = Arc::clone(&engine);
            move || engine.reclaim_superseded(revisions, BusyHome::Leave, Duration::ZERO, &|| true)
        });
        wait_until("it retries for ever", || job.is_finished());
        let expected = ReclaimReport {
            blobs: 1,
            bytes: 3,
            busy: 0,
            failed: 1,
        };
        assert_eq!(job.join().expect("reclaim"), expected);
        assert_eq!(names(&engine, &a, "h1").len(), HOLD_BLOBS + 3);
        assert_eq!(names(&engine, &b, "h1").len(), 2);
    }

    #[tokio::test]
    async fn a_cancelled_run_stops_between_two_holds() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let a = addr("t");
        plant_many(&engine, &a, 2 * HOLD_BLOBS + 1);
        let before = names(&engine, &a, "h1").len();
        // Cancelled while the first hold deletes.
        let report = engine.reclaim_superseded(
            vec![(a.clone(), "h1".to_string())],
            BusyHome::Leave,
            Duration::ZERO,
            &|| names(&engine, &a, "h1").len() == before,
        );
        assert!((1..=HOLD_BLOBS).contains(&report.blobs), "{report:?}");
        assert_eq!((report.busy, report.failed), (1, 0));
        assert_eq!(names(&engine, &a, "h1").len(), before - report.blobs);
    }

    /// The cleanup starts after its request has ended. The token that a Ctrl-C
    /// cancels ends with the request, so a stop must reach the cleanup another
    /// way.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stop_reaches_the_cleanup_before_and_after_its_request_ends() {
        #[derive(Debug, PartialEq)]
        enum Stop {
            CtrlCBefore,
            CtrlCAfter,
            FailFast,
        }
        for stop in [Stop::CtrlCBefore, Stop::CtrlCAfter, Stop::FailFast] {
            let dir = hcore::fsutil::tempdir().expect("tempdir");
            let engine = engine_at(dir.path());
            let a = addr("t");
            rebuild(&engine, &a).await;

            let bg = hcore::pending::Pending::new_counter();
            let lines = Engine::DEFAULT_LOG_TAIL_LINES;
            let rs = engine.new_state_full(true, None, Arc::clone(&bg), lines, None);
            let opts = ResultOptions {
                force: true,
                ..Default::default()
            };
            let result = Arc::clone(&engine)
                .result_addr(Arc::clone(&rs), &a, OutputMatcher::All, &opts)
                .await
                .expect("build");
            // A queued write keeps the cleanup from its first hold.
            let hold = engine.hold_local_cache_writes();
            put(&engine, &addr("u"), "h1", "o.tar", b"queued");
            match stop {
                Stop::CtrlCBefore => engine.cancel_all_requests(),
                Stop::FailFast => rs.stop_for_fail_fast(),
                Stop::CtrlCAfter => {}
            }
            drop((result, rs));
            if stop == Stop::CtrlCAfter {
                engine.cancel_all_requests();
            }
            drop(hold);
            tokio::time::timeout(Duration::from_secs(30), bg.wait_drained())
                .await
                .expect("the cleanup never drained");
            assert_eq!(stored(&engine, &a), 3, "{stop:?}");
            let tokens = engine.request_ctokens.lock().expect("tokens").len();
            assert_eq!(tokens, 0, "the cleanup's token goes with it");
        }
    }

    /// The day is counted from when a blob was replaced, not from when it was
    /// written: a run may have resolved an old blob a minute before it was
    /// replaced. Only `heph gc` applies this rule. The job of a run looks at no
    /// revision while the home is busy.
    #[tokio::test]
    async fn beside_a_busy_home_only_gc_deletes_and_only_what_was_replaced_a_day_ago() {
        use crate::engine::local_cache_test_double::ForwardingCache;
        use std::sync::atomic::AtomicUsize;

        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (mut engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let listed = Arc::new(AtomicUsize::new(0));
        let inner = Arc::clone(&engine.local_cache);
        let count = Arc::clone(&listed);
        Arc::get_mut(&mut engine).expect("unshared").local_cache = Arc::new(
            ForwardingCache::new(inner).on_list_entry_names(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let a = addr("t");
        let now = engine.wall_clock.now_ms() / 1000;
        let day = 24 * 60 * 60;
        // Each revision, with the time its manifest replaced the previous one.
        let old = ("old", now - day - 60);
        let kept = [
            ("just now", now),
            ("under a day", now - day + 600),
            // Clocks that were wrong.
            ("future", now + 2 * day),
            ("epoch", 0),
        ];
        // The name of the first blob says it is a week old. The name of a blob
        // mirrored from a remote holds no time.
        let week = u32::try_from(now - 7 * day).expect("seconds");
        let blobs = [
            Generation::at(week).name("o.raw"),
            format!("v3.c{}.o.raw", "0a".repeat(32)),
        ];
        for (hashin, replaced) in kept.into_iter().chain([old]) {
            for name in &blobs {
                put(&engine, &a, hashin, name, b"old");
            }
            write_revision(&engine, &a, hashin, replaced * 1_000_000_000, &["o.tar"]);
        }
        let ctoken = StdCancellationToken::new();
        let resolving = other.home_lock.resolving(&ctoken).await.expect("resolving");

        let busy = ReclaimReport {
            busy: 1,
            ..Default::default()
        };
        let revision = vec![(a.clone(), old.0.to_string())];
        let run = engine.reclaim_superseded(revision, BusyHome::Leave, Duration::ZERO, &|| true);
        assert_eq!(run, busy);
        assert_eq!(listed.load(Ordering::SeqCst), 0, "it looked at a revision");

        for (hashin, _) in kept {
            assert_eq!(reclaim(&engine, &a, hashin), busy, "{hashin}");
            assert_eq!(names(&engine, &a, hashin).len(), 4, "{hashin}");
        }
        let gc = reclaim(&engine, &a, old.0);
        assert_eq!((gc.blobs, gc.bytes, gc.busy), (2, 6, 0), "{gc:?}");
        assert_eq!(names(&engine, &a, old.0).len(), 2, "manifest and its blob");
        drop(resolving);
        for (hashin, _) in kept {
            assert_eq!(reclaim(&engine, &a, hashin).blobs, 2, "{hashin}");
        }
    }

    /// One forced build in its own request, with the trims of that request.
    async fn rebuild(engine: &Arc<Engine>, a: &Addr) {
        request(engine, a, true).await;
    }

    async fn request(engine: &Arc<Engine>, a: &Addr, force: bool) {
        let bg = hcore::pending::Pending::new_counter();
        let lines = Engine::DEFAULT_LOG_TAIL_LINES;
        let rs: Arc<RequestState> = engine.new_state_full(true, None, Arc::clone(&bg), lines, None);
        let opts = ResultOptions {
            force,
            ..Default::default()
        };
        let result = Arc::clone(engine)
            .result_addr(Arc::clone(&rs), a, OutputMatcher::All, &opts)
            .await
            .expect("build");
        drop((result, rs));
        tokio::time::timeout(Duration::from_secs(30), bg.wait_drained())
            .await
            .expect("the trims never drained");
    }

    /// How many entries the one revision of `a` stores.
    fn stored(engine: &Engine, a: &Addr) -> usize {
        let hashins = engine.local_cache.list_target_entries(a).expect("list");
        assert_eq!(hashins.len(), 1, "one revision, rebuilt in place");
        names(engine, a, &hashins[0]).len()
    }

    /// Only a write looks for superseded blobs. A cache hit does not pay for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_hit_lists_nothing() {
        use crate::engine::local_cache_test_double::ForwardingCache;
        use std::sync::atomic::AtomicUsize;

        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let mut engine = engine_at(dir.path());
        let listed = Arc::new(AtomicUsize::new(0));
        let inner = Arc::clone(&engine.local_cache);
        let count = Arc::clone(&listed);
        Arc::get_mut(&mut engine).expect("unshared").local_cache = Arc::new(
            ForwardingCache::new(inner).on_list_entry_names(move |_, _| {
                count.fetch_add(1, Ordering::SeqCst);
            }),
        );
        let a = addr("t");
        request(&engine, &a, false).await;
        let after_build = listed.load(Ordering::SeqCst);
        assert!(after_build > 0, "the build lists what it wrote beside");

        request(&engine, &a, false).await;
        assert_eq!(listed.load(Ordering::SeqCst), after_build);
        assert_eq!(stored(&engine, &a), 2, "it was a hit");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_rebuild_deletes_what_it_superseded_once_no_engine_resolves() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        rebuild(&engine, &a).await;
        assert_eq!(stored(&engine, &a), 2, "a manifest and a blob");

        let ctoken = StdCancellationToken::new();
        let resolving = other.home_lock.resolving(&ctoken).await.expect("resolving");
        rebuild(&engine, &a).await;
        assert_eq!(stored(&engine, &a), 3, "the old blob outlives the run");
        drop(resolving);

        rebuild(&engine, &a).await;
        assert_eq!(stored(&engine, &a), 2, "the run after deletes both");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn heph_gc_deletes_superseded_blobs_and_counts_them() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        rebuild(&engine, &a).await;
        let ctoken = StdCancellationToken::new();
        let resolving = other.home_lock.resolving(&ctoken).await.expect("resolving");
        rebuild(&engine, &a).await;

        // What the cleanup reports: blobs deleted, their bytes, revisions left.
        let told = async |engine: &Arc<Engine>| {
            let (tx, mut events) = tokio::sync::mpsc::unbounded_channel();
            let rs = engine.new_state_with_events(false, Some(tx));
            let stats = Arc::clone(engine).gc_all(rs).await.expect("gc");
            let mut told = Vec::new();
            while let Some(event) = events.recv().await {
                if let crate::engine::event::BuildEventKind::GcReplacedBlobsSwept {
                    removed,
                    bytes_removed,
                    revisions_left,
                } = event.kind
                {
                    assert_eq!(bytes_removed, stats.bytes_removed);
                    told.push((removed, bytes_removed > 0, revisions_left));
                }
            }
            told
        };
        let gc = |engine: &Arc<Engine>| Arc::clone(engine).gc_all(engine.new_state());
        assert_eq!(told(&engine).await, [(0, false, 1)]);
        assert_eq!(stored(&engine, &a), 3, "kept while another engine resolves");
        engine.advance_wall_clock(SUPERSEDED_MAX_AGE + Duration::from_secs(60));
        assert_eq!(told(&engine).await, [(1, true, 0)]);
        assert_eq!(stored(&engine, &a), 2, "for a day");
        rebuild(&engine, &a).await;
        assert_eq!(stored(&engine, &a), 3, "a run leaves its own to gc");
        drop(resolving);

        let stats = gc(&engine).await.expect("gc");
        assert!(stats.bytes_removed > 0, "{stats:?}");
        assert_eq!((stats.revisions_removed, stats.revisions_kept), (0, 1));
        assert_eq!(stored(&engine, &a), 2);
    }
}
