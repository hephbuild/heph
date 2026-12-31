//! Two builds of one revision, in the orders that matter. The engines share a
//! home, as two `heph` processes do. A [`Gate`] or an announced lock wait makes
//! each order, never a sleep.

use super::*;
use crate::engine::driver::targetdef::{CacheConfig, Output, path};
use crate::engine::driver::{
    ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Driver, DriverSchema, ParseResponse,
    RunRequest, RunResponse,
};
use crate::engine::event::BuildEventKind;
use crate::engine::local_cache_test_double::ForwardingCache;
use crate::engine::{Config, MemCacheOptions};
use hbuiltins::pluginstatictarget;
use hcore::events::BuildEvent;
use hcore::hasync::StdCancellationToken;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::task::JoinHandle;

const TARGET: &str = "//pkg:t";
/// The target's output groups; each holds one file named after it.
const GROUPS: [&str; 2] = ["a", "b"];

/// Fail instead of hanging.
async fn within<T>(what: &str, f: impl Future<Output = T>) -> T {
    tokio::time::timeout(Duration::from_secs(30), f)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// A point others stop at until the test opens it.
struct Gate {
    reached: Semaphore,
    opened: Semaphore,
    /// The cache entries whose hook stopped here.
    names: parking_lot::Mutex<Vec<String>>,
}

impl Gate {
    async fn pass(&self) {
        self.reached.add_permits(1);
        drop(self.opened.acquire().await);
    }

    /// [`pass`](Self::pass) from a cache hook, which runs on a blocking thread.
    fn pass_blocking(&self) {
        futures::executor::block_on(self.pass());
    }
}

/// The test's end of a [`Gate`]. Opens it when dropped, so a failed assertion
/// leaves nobody waiting at it.
struct GateKeeper(Arc<Gate>);

impl GateKeeper {
    fn new() -> Self {
        Self(Arc::new(Gate {
            reached: Semaphore::new(0),
            opened: Semaphore::new(0),
            names: Default::default(),
        }))
    }

    async fn reached(&self) {
        within("nobody reached the gate", self.0.reached.acquire())
            .await
            .expect("the gate is never closed")
            .forget();
    }

    fn open(self) {}
}

impl Drop for GateKeeper {
    fn drop(&mut self) {
        self.0.opened.add_permits(Semaphore::MAX_PERMITS >> 1);
    }
}

/// Outputs `<says>-<group>` in each of [`GROUPS`]. The def hash is the same
/// whatever it `says`, so two engines that say different things build one
/// revision differently.
struct Saying {
    says: &'static str,
    /// Runs of the target, over every engine sharing the counter.
    runs: Arc<AtomicUsize>,
    /// Every run stops here, holding the target's gateway.
    gate: Option<Arc<Gate>>,
    uncached: bool,
    in_place: bool,
}

impl Saying {
    /// The declared paths of `group`: its one file when it is `in_place`.
    fn paths(&self, group: &str) -> Vec<path::Path> {
        let file = path::Path {
            codegen_tree: path::CodegenMode::in_place(true),
            ..path::Path::new(path::Content::FilePath(group.into()))
        };
        self.in_place.then_some(file).into_iter().collect()
    }
}

#[async_trait::async_trait]
impl Driver for Saying {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: "saying".to_string(),
        })
    }
    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }
    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                // Named for `resources_gate`, which cannot tell this file is tests.
                resources: Default::default(),
                outputs: GROUPS
                    .iter()
                    .map(|g| Output {
                        group: (*g).to_string(),
                        paths: self.paths(g),
                    })
                    .collect(),
                cache: if self.uncached {
                    CacheConfig::off()
                } else {
                    CacheConfig::on(true)
                },
                hash: vec![1, 2, 3, 4],
                ..Default::default()
            },
        })
    }
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    async fn run<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        self.runs.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            gate.pass().await;
        }
        let artifacts = GROUPS.iter().map(|g| {
            let said = format!("{}-{g}", self.says);
            outputartifact::OutputArtifact {
                group: (*g).to_string(),
                name: (*g).to_string(),
                r#type: outputartifact::Type::Output,
                content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                    data: said.clone().into_bytes(),
                    path: (*g).to_string(),
                    x: false,
                }),
                hashout: said,
            }
        });
        Ok(RunResponse {
            artifacts: artifacts.collect(),
            ..Default::default()
        })
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("run_shell not supported by Saying")
    }
}

/// What one engine on the shared home does differently from the others.
#[derive(Default)]
struct Setup<'a> {
    gate: Option<&'a GateKeeper>,
    /// A `file://` remote it reads and writes.
    remote: Option<&'a std::path::Path>,
    wrap: Option<fn(ForwardingCache, Arc<Gate>) -> ForwardingCache>,
    /// The gate `wrap`'s hooks stop at.
    cache_gate: Option<&'a GateKeeper>,
    /// The target is not cacheable.
    uncached: bool,
    /// The target's outputs are written over the tree.
    in_place: bool,
}

/// An engine on `home` whose [`TARGET`] is built by [`Saying`]. It has no
/// memory tier, so it reads what is on disk, as the other engines do.
fn engine(
    home: &std::path::Path,
    says: &'static str,
    runs: &Arc<AtomicUsize>,
    setup: Setup<'_>,
) -> anyhow::Result<Arc<Engine>> {
    let remote_caches = setup.remote.map(|dir| crate::engine::RemoteCacheDef {
        name: "shared".to_string(),
        uri: format!("file://{}", dir.display()),
        read: true,
        write: true,
        concurrency: 10,
        endpoint: None,
        region: None,
        credential: None,
    });
    let mut engine = Engine::new(Config {
        parallelism: None,
        mem_cache: MemCacheOptions {
            capacity_bytes: 0,
            ..Default::default()
        },
        remote_caches: remote_caches.into_iter().collect(),
        ..Config::for_tests(home)
    })?;
    if let (Some(wrap), Some(gate)) = (setup.wrap, setup.cache_gate) {
        let inner = ForwardingCache::new(Arc::clone(&engine.local_cache));
        engine.local_cache = Arc::new(wrap(inner, Arc::clone(&gate.0)));
    }
    let driver = Saying {
        says,
        runs: Arc::clone(runs),
        gate: setup.gate.map(|g| Arc::clone(&g.0)),
        uncached: setup.uncached,
        in_place: setup.in_place,
    };
    engine.register_driver(move |_| Box::new(driver))?;
    let provider = pluginstatictarget::Provider::new(vec![pluginstatictarget::Target {
        addr: TARGET.to_string(),
        driver: "saying".to_string(),
        ..Default::default()
    }])?;
    engine.register_provider(move |_| Box::new(provider))?;
    Ok(Arc::new(engine))
}

fn target() -> Addr {
    hmodel::htaddr::parse_addr(TARGET).expect("addr")
}

/// One request for every output of [`TARGET`], running on a task.
struct Build {
    rs: Arc<RequestState>,
    events: UnboundedReceiver<BuildEvent>,
    seen: Vec<BuildEventKind>,
    task: JoinHandle<anyhow::Result<Arc<EResult>>>,
}

impl Build {
    fn start(engine: &Arc<Engine>, force: bool) -> Self {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        let rs = engine.new_state_with_events(true, Some(tx));
        let task = tokio::spawn(enclose!((engine, rs) async move {
            let opts = ResultOptions { force, ..Default::default() };
            engine.result_addr(rs, &target(), OutputMatcher::All, &opts).await
        }));
        Self {
            rs,
            events,
            seen: Vec::new(),
            task,
        }
    }

    /// Waits until the request says it waits for the target's gateway. By then
    /// it has probed the cache, and found no bytes to serve.
    async fn waits_for_the_gateway(&mut self) {
        self.waits_for_a_lock().await;
    }

    /// Waits until the request says it waits for a lock of the target: its
    /// gateway or, once it holds that, its execute lock.
    async fn waits_for_a_lock(&mut self) {
        within("no wait for a lock was announced", async {
            loop {
                let ev = self.events.recv().await.expect("the request ended").kind;
                let waits = matches!(&ev, BuildEventKind::ResultLockWaitStart { addr, .. } if addr == TARGET);
                self.seen.push(ev);
                if waits {
                    return;
                }
            }
        })
        .await;
    }

    /// The request's result, and everything it emitted.
    async fn end(mut self) -> (anyhow::Result<Arc<EResult>>, Vec<BuildEventKind>) {
        let res = within("the build did not end", self.task)
            .await
            .expect("build task");
        while let Ok(ev) = self.events.try_recv() {
            self.seen.push(ev.kind);
        }
        (res, self.seen)
    }
}

async fn build(engine: &Arc<Engine>, force: bool) -> anyhow::Result<Arc<EResult>> {
    Build::start(engine, force).end().await.0
}

/// Each output file's content, by path.
fn files(result: &EResult) -> anyhow::Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            let entry = entry?;
            let WalkEntryKind::File { mut data, .. } = entry.kind else {
                anyhow::bail!("not a file: {:?}", entry.path);
            };
            let mut text = String::new();
            std::io::Read::read_to_string(&mut data, &mut text)?;
            out.insert(entry.path.display().to_string(), text);
        }
    }
    Ok(out)
}

/// The [`files`] of a build by an engine that `says`.
fn said(says: &str) -> BTreeMap<String, String> {
    GROUPS
        .iter()
        .map(|g| ((*g).to_string(), format!("{says}-{g}")))
        .collect()
}

/// The one revision stored for [`TARGET`]: its hashin and manifest.
fn revision(engine: &Engine) -> anyhow::Result<(String, Manifest)> {
    let entries = engine.local_cache.list_target_entries(&target())?;
    let [hashin] = &entries[..] else {
        anyhow::bail!("expected one revision, found {entries:?}");
    };
    let manifest =
        Engine::read_manifest_from(&engine.local_cache, &target(), hashin)?.context("manifest")?;
    Ok((hashin.clone(), manifest))
}

fn count(events: &[BuildEventKind], pred: impl Fn(&BuildEventKind) -> bool) -> usize {
    events.iter().filter(|e| pred(e)).count()
}

/// A miss that waited for another build of the target shares its result. It does
/// not run the target, and does not wait for whoever reads that result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_loser_of_a_miss_shares_the_result_the_winner_still_holds() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let running = GateKeeper::new();
    let gated = Setup {
        gate: Some(&running),
        ..Default::default()
    };
    let winner = engine(home.path(), "one", &runs, gated)?;
    let loser = engine(home.path(), "two", &runs, Setup::default())?;

    let won = Build::start(&winner, false);
    running.reached().await;
    let mut lost = Build::start(&loser, false);
    lost.waits_for_the_gateway().await;
    running.open();

    // Held until the end: the loser is served while the winner still reads.
    let held = won.end().await.0?;
    let (shared, _) = lost.end().await;
    assert_eq!(files(&*shared?)?, said("one"), "the winner's bytes");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the loser ran the target");
    assert_eq!(files(&held)?, said("one"));
    Ok(())
}

/// A request cancelled while its build waits for another heph's build of the
/// target ends at once, as a cancellation. It runs nothing, and leaves nothing
/// behind that would take the gateway once it is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_cancelled_while_it_waits_for_another_build_ends() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let other = engine(home.path(), "one", &runs, Setup::default())?;
    let waiter = engine(home.path(), "two", &runs, Setup::default())?;
    let (addr, ct) = (target(), StdCancellationToken::new());
    let building = other.result_lock().lock_target(&addr, &ct).await?;

    let mut waiting = Build::start(&waiter, false);
    waiting.waits_for_the_gateway().await;
    waiting.rs.ctoken().cancel();
    // The gateway is still held, so it is the cancel that ends the wait.
    let (res, _) = waiting.end().await;
    let err = res.err().context("a cancelled request succeeded")?;
    assert!(
        hplugin::error::is_cancelled(&err),
        "not a cancellation: {err:#}"
    );

    drop(building);
    let again = other.result_lock().lock_target(&addr, &ct);
    drop(within("the cancelled request kept the gateway", again).await?);
    assert_eq!(runs.load(Ordering::SeqCst), 0, "it ran the target");
    assert_eq!(files(&*build(&waiter, false).await?)?, said("two"));
    Ok(())
}

/// A rebuild can be cancelled when a new blob is stored and its manifest is not
/// yet queued. The revision it was replacing is then still a hit, on its own
/// bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rebuild_cancelled_before_its_manifest_leaves_the_old_revision() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let first = engine(home.path(), "one", &runs, Setup::default())?;
    drop(build(&first, false).await?);
    let (hashin, before) = revision(&first)?;

    let stored = GateKeeper::new();
    let gated = Setup {
        cache_gate: Some(&stored),
        wrap: Some(|cache, gate| {
            cache.on_writer_done(move |_, _, name| {
                if name.contains("out_a") {
                    gate.names.lock().push(name.to_string());
                    gate.pass_blocking();
                }
            })
        }),
        ..Default::default()
    };
    let second = engine(home.path(), "two", &runs, gated)?;
    let cancelled = Build::start(&second, true);
    stored.reached().await;
    let new_blob = stored.0.names.lock().join(",");
    // Asked of the engine that wrote it, which waits out its own write queue.
    assert!(
        second.local_cache.exists(&target(), &hashin, &new_blob)?
            && before.artifacts.iter().all(|a| a.name != new_blob),
        "precondition: {new_blob} is stored, and is not the old revision's"
    );

    // Cancelled and abandoned. The token alone would not stop it: a store that
    // has begun runs to its end while someone awaits it, and is then complete.
    cancelled.rs.ctoken().cancel();
    cancelled.task.abort();
    drop(cancelled);
    // The gateway frees once nothing of the build is left to queue a manifest.
    // Its blob write is still at the gate, so none was queued before either.
    let (addr, ct) = (target(), StdCancellationToken::new());
    let gateway = first.result_lock().lock_target(&addr, &ct);
    drop(within("the cancelled build kept the gateway", gateway).await?);
    stored.open();

    let (_, after) = revision(&first)?;
    assert!(
        same_blobs(&before, &after),
        "the cancelled rebuild replaced {before:?} with {after:?}"
    );
    assert_eq!(files(&*build(&first, false).await?)?, said("one"));
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the old revision is a hit");
    Ok(())
}

/// Resolves a revision whose blobs are gone, on an engine that says "one", while
/// a build by an engine that `says` holds the gateway. Returns what the
/// resolution returned and emitted, and how often the target ran. Two runs are
/// the first build and the other one. A third is the resolution's own.
async fn resolve_unavailable_beside_a_build(
    says: &'static str,
) -> anyhow::Result<(
    anyhow::Result<BTreeMap<String, String>>,
    Vec<BuildEventKind>,
    usize,
)> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let ours = engine(home.path(), "one", &runs, Setup::default())?;
    drop(build(&ours, false).await?);
    let (hashin, manifest) = revision(&ours)?;
    for artifact in &manifest.artifacts {
        ours.local_cache
            .delete(&target(), &hashin, &artifact.name)?;
    }

    let running = GateKeeper::new();
    let gated = Setup {
        gate: Some(&running),
        ..Default::default()
    };
    let other = engine(home.path(), says, &runs, gated)?;
    let rebuild = Build::start(&other, true);
    running.reached().await;
    let mut waiting = Build::start(&ours, false);
    waiting.waits_for_the_gateway().await;
    running.open();
    drop(rebuild.end().await.0?);

    let (res, events) = waiting.end().await;
    let hits = count(
        &events,
        |e| matches!(e, BuildEventKind::CacheOutcome { outcome, .. } if *outcome == hcore::events::CacheOutcomeKind::LocalHit),
    );
    assert_eq!(hits, 1, "precondition: a hit, taken as one: {events:?}");
    let res = res.and_then(|r| files(&r));
    Ok((res, events, runs.load(Ordering::SeqCst)))
}

fn taken_back(events: &[BuildEventKind]) -> usize {
    count(events, |e| {
        matches!(e, BuildEventKind::CacheHitRebuilt { .. })
    })
}

/// The build that the resolution waited for restored the outputs. They are read
/// from there, and the hit it announced stays true.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_blobs_restored_by_another_build_are_a_hit() -> anyhow::Result<()> {
    let (res, events, runs) = resolve_unavailable_beside_a_build("one").await?;
    assert_eq!(res?, said("one"));
    assert_eq!(runs, 2, "the target was rebuilt again");
    assert_eq!(taken_back(&events), 0, "{events:?}");
    Ok(())
}

/// The build that the resolution waited for stored other outputs. A dependent may
/// already have the announced ones in its key, so the request gets neither the
/// other outputs nor a rebuild.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unavailable_blobs_replaced_by_other_outputs_are_a_changed_revision() -> anyhow::Result<()>
{
    let (res, events, runs) = resolve_unavailable_beside_a_build("two").await?;
    let err = res.expect_err("other outputs than the request resolved");
    assert!(revision_changed(&err).is_some(), "{err:#}");
    assert_eq!(runs, 2, "the target was rebuilt again");
    assert_eq!(taken_back(&events), 0, "{events:?}");
    Ok(())
}

/// Wait for a request's background work: its uploads and trims.
async fn drained(pending: crate::engine::sandbox_cleaner::PendingCounter) {
    within("background work did not end", async {
        while pending.load(Ordering::Acquire) > 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// One request of `engine`, to the end of its background work.
async fn build_to_the_end(engine: &Arc<Engine>, force: bool) -> anyhow::Result<()> {
    let run = Build::start(engine, force);
    let pending = run.rs.bg_pending();
    drop(run.end().await.0?);
    drained(pending).await;
    Ok(())
}

/// Writes a manifest after a rebuild replaced it, and after its blobs were
/// deleted as superseded, so it names nothing that is there. Returns what an
/// engine that `says` then reads, and how often the target ran. `remote`, when
/// given, holds the first build. Two runs are the first build, by an engine that
/// says "one", and the rebuild.
async fn resolve_after_a_late_manifest(
    says: &'static str,
    remote: Option<&std::path::Path>,
) -> anyhow::Result<(BTreeMap<String, String>, usize)> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let with_remote = || Setup {
        remote,
        ..Default::default()
    };
    let one = engine(home.path(), "one", &runs, with_remote())?;
    build_to_the_end(&one, false).await?;
    let (hashin, old) = revision(&one)?;
    let manifest = crate::engine::local_cache::MANIFEST_CURRENT;
    let mut late = Vec::new();
    std::io::Read::read_to_end(
        &mut one.local_cache.reader(&target(), &hashin, manifest)?.reader,
        &mut late,
    )?;

    let two = engine(home.path(), "two", &runs, Setup::default())?;
    build_to_the_end(&two, true).await?;
    let stored = two.local_cache.list_entry_names(&target(), &hashin)?;
    assert!(
        old.artifacts.iter().all(|a| !stored.contains(&a.name)),
        "precondition: the old blobs were reclaimed: {stored:?}"
    );
    let mut w = two.local_cache.writer(&target(), &hashin, manifest)?;
    std::io::Write::write_all(&mut w, &late)?;
    w.commit()?;
    assert!(
        same_blobs(&revision(&two)?.1, &old),
        "precondition: the late manifest is the one stored"
    );

    let reader = engine(home.path(), says, &runs, with_remote())?;
    let read = files(&*build(&reader, false).await?)?;
    Ok((read, runs.load(Ordering::SeqCst)))
}

/// The engine that finds the late manifest reproduces the outputs it names.
/// Other outputs would be a changed revision, as for any hit whose blobs are
/// gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_landing_after_its_blobs_were_reclaimed_is_rebuilt() -> anyhow::Result<()> {
    let (read, runs) = resolve_after_a_late_manifest("one", None).await?;
    assert_eq!(read, said("one"));
    assert_eq!(runs, 3, "the target was not rebuilt once");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_manifest_landing_after_its_blobs_were_reclaimed_is_pulled() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let (read, runs) = resolve_after_a_late_manifest("three", Some(remote.path())).await?;
    assert_eq!(read, said("one"), "the uploaded build's bytes");
    assert_eq!(runs, 2, "the target was rebuilt, not pulled");
    Ok(())
}

/// An approval stores a notice input that is held in memory, and takes the
/// gateway of the input's target to do so. While it waits for the gateway it
/// still reads the input. The build that holds the gateway must not wait for
/// that read, or the two would wait on each other forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn storing_a_notice_input_does_not_hold_up_a_build_of_it() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let uncached = || Setup {
        uncached: true,
        ..Default::default()
    };
    let asking = engine(home.path(), "one", &runs, uncached())?;
    let request = Build::start(&asking, false);
    let rs = Arc::clone(&request.rs);
    let notice = request.end().await.0?;
    let origin = notice.artifacts[0].origin().context("origin")?;
    let hcore::hartifactcontent::Origin::Cache { revision, .. } = &origin else {
        anyhow::bail!("not a cache revision: {origin:?}");
    };
    assert!(asking.local_cache_tmp.is_resident(&target(), revision));

    let running = GateKeeper::new();
    let gated = Setup {
        gate: Some(&running),
        ..uncached()
    };
    let other = engine(home.path(), "two", &runs, gated)?;
    let building = Build::start(&other, false);
    running.reached().await;

    let mut storing = std::pin::pin!(asking.persist_origin(&origin, rs.ctoken()));
    // Long enough for it to finish if nothing held it up.
    let early = tokio::time::timeout(Duration::from_millis(200), storing.as_mut()).await;
    assert!(early.is_err(), "stored without the gateway");
    // The waiter is not polled meanwhile, so it cannot help the build to end.
    running.open();
    let built = building.end().await.0?;
    assert_eq!(files(&built)?, said("two"));

    within("the notice input was not stored", storing).await?;
    assert!(!asking.local_cache_tmp.is_resident(&target(), revision));
    assert_eq!(files(&notice)?, said("one"));
    // The request goes on, to wait for the approval, without the gateway.
    build(&other, false).await?;
    assert_eq!(runs.load(Ordering::SeqCst), 3);
    Ok(())
}

/// An upload that has read its manifest finishes with that build's blobs while
/// another build replaces the manifest: the remote never pairs one build's
/// manifest with the other's bytes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upload_overtaken_by_a_rebuild_stores_one_build() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let remote = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    // Only the upload reads blobs here, and only once it has the manifest.
    let copying = GateKeeper::new();
    let uploads = Setup {
        remote: Some(remote.path()),
        cache_gate: Some(&copying),
        wrap: Some(|cache, gate| {
            cache.on_reader(move |_, _, name| {
                if name.contains("out_b") {
                    gate.pass_blocking();
                }
            })
        }),
        ..Default::default()
    };
    let uploader = engine(home.path(), "one", &runs, uploads)?;
    let uploading = Build::start(&uploader, false);
    let upload = uploading.rs.bg_pending();
    drop(uploading.end().await.0?);
    copying.reached().await;
    let (_, before) = revision(&uploader)?;

    // Without the remote, so the upload in flight is the only one.
    let other = engine(home.path(), "two", &runs, Setup::default())?;
    let rebuild = Build::start(&other, true);
    let trims = rebuild.rs.bg_pending();
    drop(rebuild.end().await.0?);
    drained(trims).await;
    let (_, after) = revision(&other)?;
    assert!(
        !same_blobs(&before, &after),
        "precondition: the rebuild replaced the manifest"
    );

    copying.open();
    drained(upload).await;

    let elsewhere = hcore::fsutil::tempdir()?;
    let reads = Setup {
        remote: Some(remote.path()),
        ..Default::default()
    };
    let reader = engine(elsewhere.path(), "three", &runs, reads)?;
    let pulled = build(&reader, false).await?;
    assert_eq!(files(&pulled)?, said("one"), "the uploaded build's bytes");
    let mut hashouts: Vec<_> = pulled.artifacts_meta.iter().map(|m| &m.hashout).collect();
    hashouts.sort();
    assert_eq!(hashouts, ["one-a", "one-b"]);
    assert_eq!(runs.load(Ordering::SeqCst), 2, "the revision was pulled");
    Ok(())
}

/// Two engines on one home, as two processes have it, and the workspace's
/// `pkg/in.txt`.
fn two_engines(home: &std::path::Path) -> anyhow::Result<[Arc<Engine>; 2]> {
    let runs = Arc::new(AtomicUsize::new(0));
    let one = engine(home, "one", &runs, Setup::default())?;
    let two = engine(home, "two", &runs, Setup::default())?;
    std::fs::create_dir_all(one.cfg.root.join("pkg"))?;
    std::fs::write(one.cfg.root.join("pkg/in.txt"), "in")?;
    Ok([one, two])
}

fn read_leaf(engine: &Arc<Engine>, addr: &Addr) -> JoinHandle<anyhow::Result<Arc<EResult>>> {
    let rs = engine.new_state();
    tokio::spawn(enclose!((engine, addr) async move {
        engine.result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default()).await
    }))
}

/// A source file and a glob share nothing between processes. Two processes read
/// them at once, even while another process holds their execute lock, which an
/// older heph takes. They leave no lock file. They do not touch the per-address
/// directory either: another worktree's live sandbox may be there.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn source_leaves_take_no_lock_file_and_touch_no_sandbox() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let engines = two_engines(home.path())?;
    for leaf in [
        hbuiltins::pluginfs::file_addr("pkg/in.txt"),
        hbuiltins::pluginfs::glob_addr("pkg/*.txt", &[]),
    ] {
        let mut live = engines[0].home.join("sandbox");
        for c in leaf.package.components() {
            live.push(c);
        }
        live.push(format!("__target_{}_{}", leaf.name, leaf.hash_str()));
        std::fs::create_dir_all(&live)?;

        let other = engine(home.path(), "older", &Default::default(), Setup::default())?;
        let held = other
            .result_lock()
            .lock_execute(&leaf, &StdCancellationToken::new())
            .await?;
        let reads = engines.each_ref().map(|e| read_leaf(e, &leaf));
        for read in reads {
            let res = within("a leaf waited for another process", read).await??;
            assert_eq!(res.artifacts.len(), 1);
        }
        drop(held);

        // Any removal a run queued has been taken once this one has.
        let (ran, done) = tokio::sync::oneshot::channel();
        crate::engine::sandbox_cleaner::enqueue(
            crate::engine::sandbox_cleaner::Lane::Reclaim,
            "test".to_string(),
            Box::new(move || {
                ran.send(())
                    .map_err(|()| std::io::Error::other("the test ended"))
            }),
            Default::default(),
        );
        within("the reclaim lane", done).await?;
        assert!(live.is_dir(), "a leaf removed another run's sandbox");
    }
    let locks = std::fs::read_dir(engines[0].home.join("lock"))?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert!(
        !locks.iter().any(|l| l.ends_with(".execute.lock")),
        "{locks:?}"
    );
    Ok(())
}

/// A leaf that fails fills the failure slot that every process shares, without
/// waiting for the lock file. Its holder may be a long build in another
/// worktree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_leaf_fills_its_slot_while_another_process_runs() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let [one, two] = two_engines(home.path())?;
    let leaf = hbuiltins::pluginfs::file_addr("pkg/none.txt");
    let held = two
        .result_lock()
        .lock_execute(&leaf, &StdCancellationToken::new())
        .await?;
    let read = read_leaf(&one, &leaf);
    assert!(within("the failed leaf", read).await?.is_err());
    assert!(one.failure_slots.read(&leaf).is_some());
    drop(held);
    Ok(())
}

/// A target that stores what it makes, or writes it over the tree, runs once at
/// a time over every process. The test holds only the execute lock. A whole
/// build of the target would hold its gateway too, and the gateway alone would
/// order the runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cached_or_in_place_target_waits_for_the_lock_file() -> anyhow::Result<()> {
    let in_place = Setup {
        uncached: true,
        in_place: true,
        ..Default::default()
    };
    for setup in [Setup::default(), in_place] {
        let home = hcore::fsutil::tempdir()?;
        let runs = Arc::new(AtomicUsize::new(0));
        let one = engine(home.path(), "one", &runs, setup)?;
        let two = engine(home.path(), "two", &runs, Setup::default())?;
        let held = two
            .result_lock()
            .lock_execute(&target(), &StdCancellationToken::new())
            .await?;
        let mut building = Build::start(&one, false);
        building.waits_for_a_lock().await;
        assert_eq!(runs.load(Ordering::SeqCst), 0, "ran beside another process");
        drop(held);
        assert_eq!(files(&*building.end().await.0?)?, said("one"));
    }
    Ok(())
}

/// Two builds at once of an uncached target that writes over the tree: the
/// second waits for the first, and says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_uncached_in_place_target_waits_for_another_process() -> anyhow::Result<()> {
    let home = hcore::fsutil::tempdir()?;
    let runs = Arc::new(AtomicUsize::new(0));
    let running = GateKeeper::new();
    let writes = |gate| Setup {
        gate,
        uncached: true,
        in_place: true,
        ..Default::default()
    };
    let one = engine(home.path(), "one", &runs, writes(Some(&running)))?;
    let two = engine(home.path(), "two", &runs, writes(None))?;
    let first = Build::start(&one, false);
    running.reached().await;
    let mut second = Build::start(&two, false);
    second.waits_for_a_lock().await;
    assert_eq!(runs.load(Ordering::SeqCst), 1, "ran beside another process");
    running.open();
    assert_eq!(files(&*first.end().await.0?)?, said("one"));
    assert_eq!(files(&*second.end().await.0?)?, said("two"));
    // Each group's file is in the tree as the second, the last to run, left it.
    for (path, text) in said("two") {
        assert_eq!(std::fs::read_to_string(two.cfg.root.join(path))?, text);
    }
    Ok(())
}
