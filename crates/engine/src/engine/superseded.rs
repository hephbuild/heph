//! Deleting superseded blobs: the ones a rebuild left behind in a revision that
//! lives on.
//!
//! A rebuild writes blobs of fresh names and then replaces the manifest, so the
//! blobs of the build before it are still stored, named by no manifest. Who may
//! still want them is a resolution that read the old manifest, let go of the
//! revision, and has yet to stage its bytes. So they are deleted holding, all
//! taken by try and in this order:
//!
//! 1. the home lock, exclusively ([`home_lock`](crate::engine::home_lock)): no
//!    resolution is in progress in any process;
//! 2. the target's gateway: nothing is writing the revision;
//! 3. the revision's write lock: nothing reads it.
//!
//! **The age rule.** A `heph run` of a server is a resolution until the server
//! exits, and would keep every superseded blob of the home for as long. So when
//! the home lock is busy, and only then, blobs whose revision was last written
//! more than [`SUPERSEDED_MAX_AGE`] ago are deleted without it. The other two
//! locks are still required, so no blob in use is deleted. What it can cost is
//! a resolution that folded a hashout into a key over a day ago, let go of the
//! revision, and stages it only now: it fails with a `RevisionChangedError`,
//! never with other bytes.
//!
//! **What is held while the deletes commit.** The cache's write queue can stall
//! for minutes, behind another process's `VACUUM`. So nothing waits for it under
//! the home lock, which every resolution on the home needs: the queue is drained
//! before, the deletes are only queued under it, and the home lock is let go of
//! before they are waited for. The gateways and the write locks of the revisions
//! they are in are kept until they have landed:
//! - a request that still holds the old manifest takes a read on the revision
//!   and looks whether its blobs remain (`GuardSlot::hold`). In another process
//!   it would find one whose delete is still queued, and lose it under its read;
//! - a blob mirrored from a remote is named by its digest, so a later mirror of
//!   the revision uses the name again, and the late delete would take its blob.
//!
//! No deadlock: nothing here waits for a lock, and the write queue, which it
//! waits for while it holds the last two, waits for no lock of ours.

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

/// How long after a revision was last written its superseded blobs may be
/// deleted while the home is busy. See the module doc.
pub(crate) const SUPERSEDED_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// The most blobs deleted, and about the longest spent, in one hold of the home
/// lock: every resolution that starts meanwhile waits for it.
const HOLD_BLOBS: usize = 64;
const HOLD_TIME: Duration = Duration::from_millis(20);

/// The pause between two holds. Longer than a waiting resolution sleeps between
/// two tries (`home_lock::SHARED_POLL_MAX`), so each gap lets every waiter in.
const HOLD_PAUSE: Duration = Duration::from_millis(10);

/// What an [`Engine::reclaim_superseded`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ReclaimReport {
    /// Blobs deleted, and their stored bytes.
    pub blobs: usize,
    pub bytes: u64,
    /// Revisions left as they are because something may still use their blobs.
    pub busy: usize,
    /// Revisions that failed; each is logged.
    pub failed: usize,
}

/// The blobs of a revision that no manifest of it names.
#[derive(Debug)]
struct Superseded {
    names: Vec<String>,
    /// When the newest manifest was written, in unix nanoseconds.
    written_at_nanos: i64,
}

/// The locks on what one hold queued deletes in, by target, kept until those
/// have landed. The revisions' go before their target's.
type Deleting = HashMap<Addr, (Vec<RevisionWriteGuard>, TargetGuard)>;

/// What one try at one revision came to.
enum Tried {
    /// Nothing superseded is left.
    Done,
    /// The hold's budget ran out first.
    Unfinished,
    /// Something holds a lock it needs.
    Busy,
}

impl Engine {
    /// Whether `(addr, hashin)` stores blobs no manifest of it names. Takes no
    /// lock, so the answer is a hint. Reads the durable cache.
    pub(crate) fn has_superseded(&self, addr: &Addr, hashin: &str) -> Result<bool> {
        Ok(self.superseded(addr, hashin)?.is_some())
    }

    /// `None` when there is nothing to delete, or it cannot be told: an
    /// uncacheable revision, whose manifest may be in another process's memory;
    /// one with no manifest, which is `gc_entry`'s to judge; or one with a
    /// manifest this version cannot read.
    fn superseded(&self, addr: &Addr, hashin: &str) -> Result<Option<Superseded>> {
        if is_tmp_revision_key(hashin) {
            return Ok(None);
        }
        // Listed before the manifests are read, so that a blob stored since is
        // not deleted unseen, and one whose manifest landed since is named.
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
        let Some(written_at_nanos) = manifests.iter().map(|m| m.created_at_nanos).max() else {
            return Ok(None);
        };
        let named: HashSet<&str> = manifests
            .iter()
            .flat_map(|m| m.artifacts.iter().map(|a| a.name.as_str()))
            .collect();
        names.retain(|n| !is_manifest_name(n) && !named.contains(n.as_str()));
        Ok((!names.is_empty()).then_some(Superseded {
            names,
            written_at_nanos,
        }))
    }

    /// Delete the superseded blobs of each of `revisions` nothing may still
    /// want, in holds of the home lock that are bounded and apart. One that is
    /// busy is tried once more, `retry` later, and then left for the next
    /// rebuild of it or the next `heph gc`. Stops early, between two holds, once
    /// `go_on` says so.
    ///
    /// Parks the thread: call it from a blocking job.
    pub(crate) fn reclaim_superseded(
        &self,
        revisions: Vec<(Addr, String)>,
        retry: Duration,
        go_on: &dyn Fn() -> bool,
    ) -> ReclaimReport {
        let mut report = ReclaimReport::default();
        let mut busy = self.reclaim_pass(revisions, &mut report, go_on);
        if !busy.is_empty() && go_on() {
            std::thread::sleep(retry);
            busy = self.reclaim_pass(busy, &mut report, go_on);
        }
        report.busy = busy.len();
        report
    }

    /// One try at each of `revisions`. Returns the busy ones.
    fn reclaim_pass(
        &self,
        revisions: Vec<(Addr, String)>,
        report: &mut ReclaimReport,
        go_on: &dyn Fn() -> bool,
    ) -> Vec<(Addr, String)> {
        let mut queue = VecDeque::from(revisions);
        let mut busy = Vec::new();
        while !queue.is_empty() && go_on() {
            // Before the home lock, so that what is read under it does not wait
            // for a write this process queued.
            self.sqlite_writes.drain_queued_writes_blocking();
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
            let until = Instant::now() + HOLD_TIME;
            let mut budget = HOLD_BLOBS;
            while budget > 0
                && Instant::now() < until
                && let Some((addr, hashin)) = queue.pop_front()
            {
                // Contained, so that one revision does not lose the rest.
                let tried = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.reclaim_revision(
                        home.as_ref(),
                        &addr,
                        &hashin,
                        &mut budget,
                        report,
                        &mut deleting,
                    )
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
                drop(deleting);
            }
            if held && !queue.is_empty() {
                std::thread::sleep(HOLD_PAUSE);
            }
        }
        busy
    }

    /// Queue the delete of up to `budget` superseded blobs of one revision, and
    /// put its locks in `deleting`, for the caller to keep until the deletes
    /// have landed. `home` is the home lock, `None` when it is busy: then the
    /// age rule decides.
    fn reclaim_revision(
        &self,
        home: Option<&Reclaiming>,
        addr: &Addr,
        hashin: &str,
        budget: &mut usize,
        report: &mut ReclaimReport,
        deleting: &mut Deleting,
    ) -> Result<Tried> {
        // Held already when this hold deletes in another revision of the target.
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
        // A cancelled build lets go of its locks with its writes still queued,
        // and reading the revision would wait for them.
        if self.sqlite_writes.has_queued(addr, hashin) {
            return Ok(Tried::Busy);
        }
        let Some(Superseded {
            mut names,
            written_at_nanos,
        }) = self.superseded(addr, hashin)?
        else {
            return Ok(Tried::Done);
        };
        if home.is_none() && !self.past_superseded_max_age(written_at_nanos) {
            return Ok(Tried::Busy);
        }
        let unfinished = names.len() > *budget;
        names.truncate(*budget);
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let bytes = self.stored_bytes(addr, hashin, &names)?;
        // Kept whatever comes of the queueing: part of it may have been done.
        match locked {
            Some(target) => {
                deleting.insert(addr.clone(), (vec![revision], target));
            }
            None => {
                if let Some((revisions, _)) = deleting.get_mut(addr) {
                    revisions.push(revision);
                }
            }
        }
        self.local_cache
            .queue_delete_all(addr, hashin, &names)
            .with_context(|| format!("delete superseded blobs of {addr} {hashin}"))?;
        *budget -= names.len();
        report.blobs += names.len();
        report.bytes = report.bytes.saturating_add(bytes);
        tracing::debug!(%addr, hashin, blobs = names.len(), bytes, "superseded blobs deleted");
        Ok(if unfinished {
            Tried::Unfinished
        } else {
            Tried::Done
        })
    }

    /// Whether `written_at_nanos` is over [`SUPERSEDED_MAX_AGE`] ago. A time in
    /// the future is not.
    fn past_superseded_max_age(&self, written_at_nanos: i64) -> bool {
        let max_age_ms = i64::try_from(SUPERSEDED_MAX_AGE.as_millis()).unwrap_or(i64::MAX);
        self.wall_clock
            .now_ms()
            .saturating_sub(written_at_nanos / 1_000_000)
            > max_age_ms
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// Every run writes other bytes, so each rebuild supersedes a blob.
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

    /// An engine over the home under `root`, as one more process has it.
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
        let dir = tempfile::tempdir().expect("tempdir");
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
        let dir = tempfile::tempdir().expect("tempdir");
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

    /// [`reclaim`] on a thread of its own, for a test that holds the cache's
    /// writes meanwhile.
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

    /// While the deletes wait for their commit, as behind another process's
    /// `VACUUM`, the home is free. The revision is not: a request that resolved
    /// it before would find the blob, and lose it under its read.
    #[tokio::test]
    async fn deletes_that_wait_to_commit_hold_up_their_revision_and_not_the_home() {
        let dir = tempfile::tempdir().expect("tempdir");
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
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        write_revision(&engine, &a, "h1", 1, &["o.tar"]);

        let hold = engine.hold_local_cache_writes();
        put(&engine, &a, "h1", "v3.gold.o.raw", b"old");
        // One queued since the drain is not waited for either.
        let home = engine.home_lock.try_reclaim().expect("try").expect("free");
        let (mut budget, mut report) = (HOLD_BLOBS, ReclaimReport::default());
        let mut deleting = Deleting::new();
        let tried = engine.reclaim_revision(
            Some(&home),
            &a,
            "h1",
            &mut budget,
            &mut report,
            &mut deleting,
        );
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
        let dir = tempfile::tempdir().expect("tempdir");
        let engine = engine_at(dir.path());
        let a = addr("t");
        let hashins = ["h1", "h2", "h3"];
        for hashin in hashins {
            put(&engine, &a, hashin, "v3.gold.o.raw", b"old");
            write_revision(&engine, &a, hashin, 1, &["o.tar"]);
        }
        let revisions = hashins.map(|h| (a.clone(), h.to_string())).to_vec();
        let report = engine.reclaim_superseded(revisions, Duration::ZERO, &|| true);
        assert_eq!((report.blobs, report.busy), (3, 0));
    }

    /// What it cannot judge it leaves whole.
    #[tokio::test]
    async fn a_revision_it_cannot_judge_is_left_alone() {
        let dir = tempfile::tempdir().expect("tempdir");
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
        let dir = tempfile::tempdir().expect("tempdir");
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

    /// One forced build in its own request, and that request's trims.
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

    /// The one revision of `a`, with its entries.
    fn stored(engine: &Engine, a: &Addr) -> usize {
        let hashins = engine.local_cache.list_target_entries(a).expect("list");
        assert_eq!(hashins.len(), 1, "one revision, rebuilt in place");
        names(engine, a, &hashins[0]).len()
    }

    /// Looking for superseded blobs is the price of a write, not of a hit.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_warm_hit_lists_nothing() {
        use crate::engine::local_cache_test_double::ForwardingCache;
        use std::sync::atomic::AtomicUsize;

        let dir = tempfile::tempdir().expect("tempdir");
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
        let dir = tempfile::tempdir().expect("tempdir");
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
        let dir = tempfile::tempdir().expect("tempdir");
        let (engine, other) = (engine_at(dir.path()), engine_at(dir.path()));
        let a = addr("t");
        rebuild(&engine, &a).await;
        let ctoken = StdCancellationToken::new();
        let resolving = other.home_lock.resolving(&ctoken).await.expect("resolving");
        rebuild(&engine, &a).await;

        let gc = |engine: &Arc<Engine>| Arc::clone(engine).gc_all(engine.new_state());
        assert_eq!(gc(&engine).await.expect("gc").bytes_removed, 0);
        assert_eq!(stored(&engine, &a), 3, "kept while another engine resolves");
        drop(resolving);

        let stats = gc(&engine).await.expect("gc");
        assert!(stats.bytes_removed > 0, "{stats:?}");
        assert_eq!((stats.revisions_removed, stats.revisions_kept), (0, 1));
        assert_eq!(stored(&engine, &a), 2);
    }
}
