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
//! No deadlock: nothing here waits for a lock. It does wait for the cache's
//! write queue while it holds them, which waits for no lock of ours.

use crate::engine::Engine;
use crate::engine::home_lock::Reclaiming;
use crate::engine::local_cache::{
    UndecodableManifest, is_manifest_name, is_tmp_revision_key, is_unknown_manifest_name,
};
use anyhow::{Context as _, Result};
use hmodel::htaddr::Addr;
use std::collections::{HashSet, VecDeque};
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
                    self.reclaim_revision(home.as_ref(), &addr, &hashin, &mut budget, report)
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
            if held && !queue.is_empty() {
                std::thread::sleep(HOLD_PAUSE);
            }
        }
        busy
    }

    /// Delete up to `budget` superseded blobs of one revision. `home` is the
    /// home lock, `None` when it is busy: then the age rule decides.
    fn reclaim_revision(
        &self,
        home: Option<&Reclaiming>,
        addr: &Addr,
        hashin: &str,
        budget: &mut usize,
        report: &mut ReclaimReport,
    ) -> Result<Tried> {
        let Some(target) = self
            .result_lock()
            .try_lock_target(addr)
            .with_context(|| format!("locking {addr}"))?
        else {
            return Ok(Tried::Busy);
        };
        let Some(_revision) = self
            .result_lock()
            .try_write_revision(&target, addr, hashin)
            .with_context(|| format!("locking revision {hashin} of {addr}"))?
        else {
            return Ok(Tried::Busy);
        };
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
        let bytes = self.delete_blobs(addr, hashin, &names)?;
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
        engine.advance_wall_clock(SUPERSEDED_MAX_AGE - Duration::from_secs(60));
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
        let bg = hcore::pending::Pending::new_counter();
        let lines = Engine::DEFAULT_LOG_TAIL_LINES;
        let rs: Arc<RequestState> = engine.new_state_full(true, None, Arc::clone(&bg), lines, None);
        let opts = ResultOptions {
            force: true,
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
