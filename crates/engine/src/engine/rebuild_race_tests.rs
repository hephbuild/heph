//! Two builds of one revision, in the orders that matter: engines sharing a
//! home, as two `heph` processes do. Each order is made with a [`Gate`] or an
//! announced lock wait, never a sleep.

use super::*;
use crate::engine::driver::targetdef::{CacheConfig, Output};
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
/// strands nobody at it.
struct GateKeeper(Arc<Gate>);

impl GateKeeper {
    fn new() -> Self {
        Self(Arc::new(Gate {
            reached: Semaphore::new(0),
            opened: Semaphore::new(0),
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

/// Outputs `<says>-<group>` in each of [`GROUPS`], under one def hash whatever
/// it `says`: two engines that say different things build one revision
/// differently.
struct Saying {
    says: &'static str,
    /// Runs of the target, over every engine sharing the counter.
    runs: Arc<AtomicUsize>,
    /// Every run stops here, holding the target's gateway.
    gate: Option<Arc<Gate>>,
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
                outputs: GROUPS
                    .iter()
                    .map(|g| Output {
                        group: (*g).to_string(),
                        paths: vec![],
                    })
                    .collect(),
                cache: CacheConfig::on(true),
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
}

/// An engine on `home` whose [`TARGET`] is built by [`Saying`]. No memory
/// tier, so it reads what is durable, as the other engines do.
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

    /// Until the request says it waits for the target's gateway. It has probed
    /// the cache by then, and found no bytes to serve.
    async fn waits_for_the_gateway(&mut self) {
        within("no wait for the gateway was announced", async {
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

/// N10: a miss that waited for another build of the target shares its result,
/// without running the target and without waiting for whoever reads it.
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

    // Held until the end: the loser is served beside the winner's read.
    let held = won.end().await.0?;
    let (shared, _) = lost.end().await;
    assert_eq!(files(&*shared?)?, said("one"), "the winner's bytes");
    assert_eq!(runs.load(Ordering::SeqCst), 1, "the loser ran the target");
    assert_eq!(files(&held)?, said("one"));
    Ok(())
}
