//! Holds each call over the plugin interface to a budget: what it allocates on
//! heph's side and on the plugin's side. [`DIRECT`] has the same calls made
//! without the interface. The difference between the tables is what the
//! interface adds.
//!
//! To test another interface, give it a table of its own and add a call of
//! [`over`] to [`allocations`]. A callback is measured inside a `get`. Subtract
//! the row `at_once` to get the allocations and bytes of the callback. The
//! largest allocation cannot be subtracted.
//!
//! The same call does not always allocate the same. A side that waits for the
//! other's answer allocates to be woken. If the answer is there first, it does
//! not. The scheduler decides which of the two happens. A row holds the numbers
//! of a call that waits, as on a quiet machine. [`spared`] holds exactly what a
//! call allocates less when it does not wait. A tolerance in the row instead
//! would hide a real cost.
//!
//! The numbers are from a debug build on aarch64 macOS. A release build and
//! Linux are not measured. The compiler and the threads of the standard library
//! may allocate more or less there, so a row may be exceeded by a tenth.
//!
//! To see the table: `cargo test -p plugin-test-fixture --test seam_cost -- --nocapture`.
//!
//! This file is a test binary of its own because it sets a global allocator. It
//! has one test that asserts, because the whole process shares the counters.

#[path = "conformance/link.rs"]
#[expect(dead_code, reason = "the scenarios use the rest of it")]
mod link;

use anyhow::{Context as _, ensure};
use futures::future::{BoxFuture, try_join_all};
use hcore::hartifactcontent::{Content, WalkEntry, WalkEntryKind};
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunInput, ManagedRunRequest};
use hdriver_support::stage::READ_ONLY_ANNOTATION;
use hmodel::htaddr::{Addr, parse_addr};
use hmodel::htmatcher::Matcher;
use hplugin::cache_backend::{BackendContext, CacheBackend, CacheBackendFactory, OpenRequest};
use hplugin::credential::{CredentialPresenter, Material, PresentRequest};
use hplugin::driver::inputartifact::{InputArtifact, Type};
use hplugin::driver::targetdef::TargetDef;
use hplugin::driver::{ParseRequest, RunInput, RunRequest};
use hplugin::eresult::{ArtifactMeta, EResult};
use hplugin::function::{FnArgs, FnCallContext, FunctionSlot, PluginFn};
use hplugin::provider::{
    GetError, GetRequest, ListRequest, ProbeRequest, Provider, ProviderExecutor, TargetSpec,
};
use link::{Link, Load, Loaded, Protocol, newest};
use plugin_test_fixture::cost::{
    self, COUNTERS, Cost, Counters, Counting, Drives, Provides, cloud,
};
use plugin_test_fixture::plain::Plain as _;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use tracing::{Event, Metadata, Subscriber, level_filters::LevelFilter, span};

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// How many rounds of calls run before the counted ones, and how many times each
/// call is counted.
const WARM: usize = 5;
const TIMES: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Call {
    /// The `get` of the target with this name. The name selects what
    /// `cost::Provides` does before it answers.
    Get(&'static str),
    Probe,
    /// The list of a package with this many targets, read to its end.
    List(usize),
    /// The parse of a target with this many inputs.
    Parse(usize),
    /// The run of a target with this many inputs, each a file.
    Run(usize),
    /// The run of a target with one input of this many files, which heph links as
    /// one directory. A toolchain is such an input.
    RunFiles(usize),
    Function,
    /// Reads a small file from a remote cache.
    ReadSmall,
    WriteSmall,
    /// Presents a credential to a command.
    Present,
}

/// The length of the path of the directory that the runs are staged in. The
/// counted bytes include paths, so the length must be the same on each machine.
const DIR: usize = 160;

/// The staged inputs of the runs, linked as `hdriver_support::stage` links them.
struct Staged {
    _dir: hcore::fsutil::TempDir,
    root: PathBuf,
}

impl Staged {
    fn new() -> anyhow::Result<Self> {
        let dir = hcore::fsutil::tempdir().context("tempdir")?;
        let long = dir.path().as_os_str().len() + 1;
        let pad = DIR.checked_sub(long).context("a longer DIR")?;
        let root = dir.path().join("d".repeat(pad));
        std::fs::create_dir_all(&root).context("the stage")?;
        Ok(Self { _dir: dir, root })
    }

    fn sandbox(&self, call: Call) -> PathBuf {
        let name = match call {
            Call::RunFiles(files) => format!("tree{files:05}"),
            Call::Run(inputs) => format!("deps{inputs:05}"),
            _ => "none00000".to_owned(),
        };
        self.root.join(name)
    }

    /// Links `below`, a top-level path of the artifact `hashout`, into the sandbox.
    /// Returns where the target of the link has to be written.
    fn link(&self, sandbox: &Path, hashout: &str, below: &str) -> anyhow::Result<PathBuf> {
        let staged = self.root.join("stage").join(hashout).join(below);
        let ws = sandbox.join("ws");
        std::fs::create_dir_all(staged.parent().context("a stage")?)?;
        std::fs::create_dir_all(&ws)?;
        std::os::unix::fs::symlink(&staged, ws.join(below))?;
        Ok(staged)
    }

    /// The inputs of `call`. The first use of `call` stages them.
    fn inputs(&self, call: Call) -> anyhow::Result<Vec<ManagedRunInput>> {
        let sandbox = self.sandbox(call);
        let there = sandbox.exists();
        std::fs::create_dir_all(sandbox.join("ws"))?;
        match call {
            Call::Run(inputs) => (0..inputs)
                .map(|i| {
                    let (hashout, name) = (format!("{i:016}"), format!("file{i:04}"));
                    if !there {
                        std::fs::write(self.link(&sandbox, &hashout, &name)?, "")?;
                    }
                    input(i, &sandbox, hashout, vec![name.into()])
                })
                .collect(),
            Call::RunFiles(files) => {
                let hashout = format!("tree{files:012}");
                let names = (0..files).map(|i| format!("{:03}/file{i:05}", i / 100));
                let names: Vec<String> = names.collect();
                if !there {
                    let tree = self.link(&sandbox, &hashout, "go")?;
                    for name in &names {
                        let file = tree.join(name);
                        std::fs::create_dir_all(file.parent().context("a stage")?)?;
                        std::fs::write(file, "")?;
                    }
                }
                let names = names.iter().map(|n| Path::new("go").join(n));
                Ok(vec![input(0, &sandbox, hashout, names.collect())?])
            }
            _ => anyhow::bail!("{call:?} is no run"),
        }
    }

    /// The bytes that heph wrote to disk for the plugin, in addition to the request.
    fn told(&self, call: Call) -> anyhow::Result<u64> {
        let Ok(files) = std::fs::read_dir(self.sandbox(call).join("entries")) else {
            return Ok(0);
        };
        files
            .map(|f| anyhow::Ok(f?.metadata()?.len()))
            .sum::<anyhow::Result<u64>>()
    }
}

/// An artifact in heph's cache. The test reads only its paths.
struct Cached {
    hashout: String,
    paths: Arc<[PathBuf]>,
}

impl Content for Cached {
    fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
        anyhow::bail!("nothing reads it")
    }

    fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
        Ok(Box::new(self.paths.iter().map(|path| {
            Ok(WalkEntry {
                path: path.clone(),
                kind: WalkEntryKind::File {
                    data: Box::new(std::io::empty()),
                    x: false,
                    size: 0,
                },
            })
        })))
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(self.hashout.clone())
    }

    fn byte_size(&self) -> Option<u64> {
        Some(1024)
    }

    fn file_path(&self) -> Option<PathBuf> {
        Some("/heph/cache/artifact.tar".into())
    }
}

/// heph's side of a provider's callbacks. It allocates only what the trait
/// requires.
struct Answers {
    built: Arc<EResult>,
}

impl Answers {
    fn new() -> Self {
        Self {
            built: Arc::new(EResult {
                artifacts: vec![Arc::new(Cached {
                    hashout: "0123456789abcdef".to_owned(),
                    paths: Arc::new([]),
                })],
                support_artifacts: Vec::new(),
                artifacts_meta: Arc::new([ArtifactMeta::output("0123456789abcdef", "")]),
            }),
        }
    }
}

impl ProviderExecutor for Answers {
    fn result<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<Arc<EResult>>> {
        Box::pin(async { Ok(Arc::clone(&self.built)) })
    }

    fn query<'a>(
        &'a self,
        _: &'a Matcher,
        _: &'a [String],
    ) -> BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
        Box::pin(async { anyhow::bail!("nothing asks for it") })
    }

    fn note_dep<'a>(&'a self, _: &'a Addr) -> BoxFuture<'a, anyhow::Result<()>> {
        Box::pin(async { Ok(()) })
    }
}

/// heph's log. It counts the plugin's lines at `info` or above and prints none.
struct Shown;

static SHOWN: AtomicUsize = AtomicUsize::new(0);

impl Subscriber for Shown {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        *meta.level() <= LevelFilter::INFO && meta.target().starts_with("plugin_test_fixture")
    }

    fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
        span::Id::from_u64(1)
    }

    fn event(&self, _: &Event<'_>) {
        SHOWN.fetch_add(1, Ordering::Relaxed);
    }

    fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// A key in the format of heph's remote cache.
const KEY: &str = "some/package/target/0123456789abcdef/manifest";

/// A cache without a credential.
struct Open;

#[async_trait::async_trait]
impl BackendContext for Open {
    async fn material(&self) -> anyhow::Result<Material> {
        anyhow::bail!("nothing asks for it")
    }
}

/// The components that the test calls, over an interface or directly.
struct Called<'a> {
    provider: &'a dyn Provider,
    driver: &'a dyn ManagedDriver,
    function: &'a dyn PluginFn,
    presenter: &'a dyn CredentialPresenter,
    cache: Arc<dyn CacheBackend>,
    staged: &'a Staged,
    /// The plugin's own counters. For direct calls they stay at zero.
    theirs: &'a Counters,
    /// How many concurrent calls it takes to reach every thread that the plugin
    /// answers on.
    workers: usize,
}

/// What one call allocated: first on heph's side, then on the plugin's side.
type Halves = [Cost; 2];

impl Called<'_> {
    /// Counts what `f` allocates. `f` must not have started, because a provider can
    /// send its request before anyone waits for the answer.
    async fn count<T>(&self, f: impl Future<Output = T>) -> (T, Halves) {
        COUNTERS.start();
        self.theirs.start();
        let start = std::time::Instant::now();
        let out = f.await;
        let took = u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX);
        TOOK.store(took, Ordering::Relaxed);
        (out, [COUNTERS.read(), self.theirs.read()])
    }

    async fn call(&self, call: Call, gather: bool) -> anyhow::Result<Halves> {
        match call {
            Call::Get(name) => self.get(name, gather).await,
            Call::Probe => self.probe().await,
            Call::List(many) => self.list(many).await,
            Call::Parse(inputs) => Ok(self.parsed(inputs, gather).await?.1),
            Call::Run(_) | Call::RunFiles(_) => self.run(call, gather).await,
            Call::Function => self.function().await,
            Call::Present => self.present().await,
            Call::ReadSmall => {
                let (got, cost) = self.count(self.cache.read_small(KEY)).await;
                ensure!(got?.is_some_and(|b| b.len() == cloud::SMALL), "not it");
                Ok(cost)
            }
            Call::WriteSmall => {
                let bytes = [7; cloud::SMALL];
                let (put, cost) = self.count(self.cache.write_small(KEY, &bytes)).await;
                put.map(|()| cost)
            }
        }
    }

    async fn get(&self, name: &str, gather: bool) -> anyhow::Result<Halves> {
        let req = GetRequest {
            request_id: "request".to_owned(),
            addr: addr(name, gather)?,
            states: Vec::new(),
            executor: Arc::new(Answers::new()),
        };
        let token = StdCancellationToken::new();
        let got = async { self.provider.get(req, &token).await };
        let (got, cost) = self.count(got).await;
        match got {
            Ok(_) => Ok(cost),
            Err(GetError::NotFound) => anyhow::bail!("{name} is not found"),
            Err(GetError::Other(e)) => Err(e),
        }
    }

    async fn probe(&self) -> anyhow::Result<Halves> {
        let req = ProbeRequest {
            request_id: "request".to_owned(),
            package: "some/package".into(),
        };
        let token = StdCancellationToken::new();
        let got = async { self.provider.probe(req, &token).await };
        let (got, cost) = self.count(got).await;
        ensure!(got?.states.len() == 1, "not the state");
        Ok(cost)
    }

    async fn list(&self, many: usize) -> anyhow::Result<Halves> {
        let req = ListRequest {
            request_id: "request".to_owned(),
            package: format!("some/{many}").as_str().into(),
            states: Vec::new(),
            executor: Arc::new(Answers::new()),
        };
        let token = StdCancellationToken::new();
        let listed = async {
            let list = self.provider.list(req, &token).await?;
            list.map(|one| one.map(drop))
                .collect::<anyhow::Result<Vec<()>>>()
        };
        let (listed, cost) = self.count(listed).await;
        ensure!(listed?.len() == many, "not the list");
        Ok(cost)
    }

    async fn function(&self) -> anyhow::Result<Halves> {
        let ctx = FnCallContext {
            pkg: "some/package",
            root: Path::new("/heph/root"),
        };
        let args = FnArgs {
            positional: vec![Value::String("a text".to_owned())],
            ..FnArgs::default()
        };
        let (got, cost) = self.count(self.function.call(&ctx, args)).await;
        ensure!(got?.value() == &Value::String("a text".to_owned()));
        Ok(cost)
    }

    async fn present(&self) -> anyhow::Result<Halves> {
        let req = PresentRequest::from_plain(&serde_json::json!({
            "credential": "//some:credential", "package": "some",
            "material": {"fields": {"token": "made up"}, "env_digest": "abc"},
            "config": {"role": "reader"}, "dir": "/heph/sandbox/credential",
        }))?;
        let (got, cost) = self.count(self.presenter.present(&req)).await;
        ensure!(got?.env.len() == 1, "not the variable");
        Ok(cost)
    }

    async fn parsed(
        &self,
        inputs: usize,
        gather: bool,
    ) -> anyhow::Result<(Arc<TargetDef>, Halves)> {
        let token = StdCancellationToken::new();
        let spec = TargetSpec {
            addr: addr("run", gather)?,
            driver: "cost".to_owned(),
            config: HashMap::from([(cost::INPUTS.to_owned(), Value::Int(inputs.try_into()?))]),
            ..TargetSpec::default()
        };
        let parse = ParseRequest {
            request_id: "request".to_owned(),
            target_spec: Arc::new(spec),
        };
        let (parsed, cost) = self.count(self.driver.parse(parse, &token)).await;
        let target = parsed?.target_def;
        ensure!(target.inputs.len() == inputs, "not the def");
        Ok((Arc::new(target), cost))
    }

    async fn run(&self, call: Call, gather: bool) -> anyhow::Result<Halves> {
        let token = StdCancellationToken::new();
        let inputs = self.staged.inputs(call)?;
        let (target, _) = self.parsed(inputs.len(), gather).await?;
        let sandbox = &self.staged.sandbox(call);
        let id = "request".to_owned();
        let mut request = RunRequest::new(&id, &target, sandbox.to_owned());
        request.tree_root_path = "/heph/root".into();
        request.hashin = Some("0123456789abcdef");
        let req = ManagedRunRequest {
            request,
            sandbox_dir: sandbox.to_owned(),
            sandbox_ws_dir: sandbox.join("ws"),
            sandbox_pkg_dir: sandbox.join("ws/some/package"),
            inputs,
        };
        let (ran, cost) = self.count(self.driver.run(req, &token)).await;
        ensure!(ran?.artifacts.len() == 1, "not the log");
        Ok(cost)
    }

    /// Makes the call often enough that everything allocated only once in a process
    /// or in a thread is allocated before the counted calls.
    async fn warm(&self, call: Call) -> anyhow::Result<()> {
        for _ in 0..WARM {
            try_join_all((0..self.workers).map(|_| self.call(call, true))).await?;
            self.call(call, false).await?;
        }
        Ok(())
    }
}

fn addr(name: &str, gather: bool) -> anyhow::Result<Addr> {
    let args = if gather {
        format!("@{}=1", cost::GATHER)
    } else {
        String::new()
    };
    parse_addr(&format!("//some/package:{name}{args}"))
}

/// The `i`th input as heph staged it.
fn input(
    i: usize,
    sandbox: &Path,
    hashout: String,
    paths: Vec<PathBuf>,
) -> anyhow::Result<ManagedRunInput> {
    let read_only = (READ_ONLY_ANNOTATION.to_owned(), "true".to_owned());
    let paths = paths.into();
    // Where `Staged::link` puts it.
    let stage = sandbox.with_file_name("stage").join(&hashout);
    Ok(ManagedRunInput {
        input: RunInput {
            artifact: InputArtifact {
                r#type: Type::Dep,
                origin_id: cost::origin_id(i),
                content: Arc::new(Cached { hashout, paths }),
            },
            hash: Default::default(),
            origin_id: cost::origin_id(i),
            source_addr: cost::dep(i)?,
            filters: Vec::new(),
            annotations: BTreeMap::from([read_only]),
        },
        list_path: Some(sandbox.join(format!("lists/{i:04}")).into()),
        unpack_root: sandbox.join("ws"),
        stage: Some(stage),
    })
}

/// The plugin's counters, and how many workers its runtime has. This reads the
/// counters by their address. An interface that runs the plugin in a process of
/// its own needs another way.
async fn plugins(loaded: &Loaded) -> anyhow::Result<(&'static Counters, usize)> {
    let mut functions = loaded.functions.iter();
    let f = functions
        .find(|f| f.name == cost::COUNTERS_FN)
        .context("the plugin does not count")?;
    let ctx = FnCallContext {
        pkg: "p",
        root: Path::new("/"),
    };
    let out = f.func.call(&ctx, FnArgs::default()).await?;
    let Value::List(numbers) = out.value() else {
        anyhow::bail!("not numbers: {:?}", out.value());
    };
    let [Value::Int(at), Value::Int(workers)] = numbers.as_slice() else {
        anyhow::bail!("not an address and a number: {numbers:?}");
    };
    // SAFETY: the plugin exposed the address of a `static` of its own, of this
    // very type and from the same build, and a loaded library is never unmapped.
    let theirs = unsafe { &*std::ptr::with_exposed_provenance::<Counters>(usize::try_from(*at)?) };
    ensure!(
        !std::ptr::eq(theirs, &COUNTERS),
        "the plugin counts in heph's counters"
    );
    Ok((theirs, usize::try_from(*workers)?))
}

fn load(link: &dyn Link, dir: &Path) -> anyhow::Result<Loaded> {
    let script = dir.join("script.json");
    std::fs::write(&script, r#"{"cost": true}"#).context("the script")?;
    let option = |name: &str| serde_json::json!(dir.join(name));
    link.shows("info", LevelFilter::INFO);
    link.load(Load {
        name: "fixture".to_owned(),
        root: dir.to_owned(),
        home: dir.to_owned(),
        options: BTreeMap::from([
            ("script".to_owned(), option("script.json")),
            ("journal".to_owned(), option("journal")),
        ]),
        functions: FunctionSlot::new(),
        assets: None,
    })
}

const fn same(allocations: u64, bytes: u64, largest: u64) -> Cost {
    Cost {
        allocations,
        bytes,
        largest,
    }
}

const NONE: Cost = same(0, 0, 0);

/// A call and what it allocates.
type Row = (Call, Halves);

const DIRECT: &[Row] = &[
    (Call::Get("at_once"), [same(14, 1147, 656), NONE]),
    (Call::Get(cost::NOTE_DEP), [same(15, 1148, 656), NONE]),
    (Call::Get(cost::RESULT), [same(34, 1467, 656), NONE]),
    (Call::Get(cost::LOG_INFO), [same(14, 1147, 656), NONE]),
    (Call::Get(cost::LOG_DEBUG), [same(14, 1147, 656), NONE]),
    (Call::Probe, [same(6, 558, 332), NONE]),
    (Call::List(1000), [same(3002, 79048, 52), NONE]),
    (Call::Parse(10), [same(46, 5102, 2176), NONE]),
    (Call::Function, [NONE, NONE]),
    (Call::ReadSmall, [same(1, 200, 200), NONE]),
    (Call::WriteSmall, [NONE, NONE]),
    (Call::Present, [same(3, 561, 544), NONE]),
    (Call::Run(0), [same(4, 179, 144), NONE]),
    (Call::Run(10), [same(4, 179, 144), NONE]),
    (Call::Run(1000), [same(4, 179, 144), NONE]),
    (Call::RunFiles(15_000), [same(4, 179, 144), NONE]),
];

/// The budget over the plugin interface, for a call that waits once for its
/// answer. [`spared`] has what other calls allocate less.
const PROTOCOL: &[Row] = &[
    (
        Call::Get("at_once"),
        [same(35, 4430, 808), same(47, 6083, 1776)],
    ),
    (
        Call::Get(cost::NOTE_DEP),
        [same(39, 4523, 808), same(50, 6237, 1776)],
    ),
    (
        Call::Get(cost::RESULT),
        [same(495, 35369, 808), same(347, 28801, 1776)],
    ),
    (
        Call::Get(cost::LOG_INFO),
        [same(38, 4701, 808), same(52, 6397, 1776)],
    ),
    (
        Call::Get(cost::LOG_DEBUG),
        [same(35, 4433, 808), same(47, 6088, 1776)],
    ),
    (Call::Probe, [same(14, 2638, 808), same(25, 4008, 1040)]),
    (
        Call::List(1000),
        [same(2022, 584_692, 278_528), same(5039, 716_435, 278_528)],
    ),
    (
        Call::Parse(10),
        [same(91, 14813, 6272), same(113, 17166, 4000)],
    ),
    (Call::Function, [same(7, 132, 48), same(15, 2181, 896)]),
    (Call::ReadSmall, [same(5, 341, 200), same(12, 1723, 608)]),
    (Call::WriteSmall, [same(5, 317, 200), same(12, 1719, 704)]),
    (Call::Present, [same(28, 3403, 808), same(31, 8790, 3280)]),
    (Call::Run(0), [same(47, 9594, 2592), same(39, 14140, 6032)]),
    (
        Call::Run(10),
        [same(402, 67401, 3920), same(323, 59110, 6272)],
    ),
    (
        Call::Run(1000),
        [
            same(35078, 7_915_515, 1_048_576),
            same(27072, 4_091_304, 401_408),
        ],
    ),
    (Call::RunFiles(1), PROTOCOL_FILES),
    (Call::RunFiles(100), PROTOCOL_FILES),
    (Call::RunFiles(15_000), PROTOCOL_FILES),
];

/// The budget is the same for any number of files. If heph looked at each file, or
/// told the plugin about each, it would do so 15,000 times for a toolchain, and
/// again for every target that uses the toolchain.
const PROTOCOL_FILES: Halves = [same(101, 18527, 2592), same(74, 19611, 6032)];

/// The amounts that a call may allocate less than its row says. They depend on
/// when each answer arrives. An item holds allocations and bytes, first for heph's
/// side, then for the plugin's side.
///
/// A poll that finds no answer boxes the waker twice. Each box takes 24 bytes on
/// the side that asks and 32 on the other side. A call that can be cancelled then
/// also allocates a mutex (64 bytes) and a map (108 bytes) on the side that asks.
///
/// - If the answer is there at the first poll, the call allocates none of this.
/// - If the answer comes during the first poll, it allocates only the first box.
///
/// The same holds for each result that the plugin asks heph for. Those boxes are
/// counted one by one.
fn spared(call: Call) -> impl Iterator<Item = [(u64, u64); 2]> {
    let (heph, plugin) = match call {
        Call::Function | Call::ReadSmall | Call::WriteSmall | Call::Present => ((2, 48), (2, 64)),
        _ => ((4, 220), (2, 64)),
    };
    let asked = match call {
        Call::Get(cost::RESULT) => 2 * cost::RESULTS as u64,
        _ => 0,
    };
    let late = [(heph.0 - 1, heph.1 - 24), (plugin.0 - 1, plugin.1 - 32)];
    let waits = [[(0, 0), (0, 0)], late, [heph, plugin]];
    waits.into_iter().flat_map(move |[heph, plugin]| {
        (0..=asked).map(move |n| {
            [
                (heph.0 + n, heph.1 + 32 * n),
                (plugin.0 + n, plugin.1 + 24 * n),
            ]
        })
    })
}

/// How many bytes heph may write to disk for the plugin, in addition to the request
/// of a run. The limit is zero, because a file for each input would be four fifths
/// of the cost of a run with many inputs.
const TOLD: &[(Call, u64)] = &[
    (Call::Run(0), 0),
    (Call::Run(10), 0),
    (Call::Run(1000), 0),
    (Call::RunFiles(1), 0),
    (Call::RunFiles(100), 0),
    (Call::RunFiles(15_000), 0),
];

/// How long the last call took, in nanoseconds. [`times`] reads it.
static TOOK: AtomicU64 = AtomicU64::new(0);

/// The advice in the error for a call that is not in its budget.
const GREW: &str = "Every target of a build pays for a row that grew. Find what the call allocates \
     or writes now that it did not, and take it out. If the call needs it, or the row shrank, put the \
     new numbers into the table (`--nocapture` prints them) and say why in the commit.";

/// Whether this is the kind of build that the tables were measured on.
const MEASURED: bool = cfg!(all(
    debug_assertions,
    target_os = "macos",
    target_arch = "aarch64"
));

/// Whether a call that allocated `seen` matches its row. On the measured kind of
/// build, less than the row is wrong too. The table is then out of date, and the
/// next increase would fit into the difference unnoticed.
fn holds((call, budget): &Row, seen: &Halves) -> bool {
    let mut halves = budget.iter().zip(seen);
    if !MEASURED {
        let within = |most: u64, seen: u64| seen <= most + most / 10;
        return halves.all(|(most, seen)| {
            within(most.allocations, seen.allocations)
                && within(most.bytes, seen.bytes)
                && within(most.largest, seen.largest)
        });
    }
    // Both sides are checked against the same item of `spared`, because they saw the
    // same answers. A waker that is missing on one side only is an error.
    halves.all(|(most, seen)| most.largest == seen.largest)
        && spared(*call).any(|less| {
            let mut halves = budget.iter().zip(seen).zip(less);
            halves.all(|((most, seen), (allocations, bytes))| {
                seen.allocations + allocations == most.allocations
                    && seen.bytes + bytes == most.bytes
            })
        })
}

/// One line of the printed table.
fn line(who: &str, call: Call, halves: &Halves) -> String {
    let [heph, plugin] =
        halves.map(|c| format!("{:>5} {:>7} {:>6}", c.allocations, c.bytes, c.largest));
    format!("{who:<8} {call:<16?} heph {heph}  plugin {plugin}")
}

/// Makes each call of `rows` [`TIMES`] times. More than half of them must match the
/// row. It does not ask for all, because a call allocates more on a busy machine if
/// it is polled once more than necessary or finds a lock taken.
async fn hold(who: &str, called: &Called<'_>, rows: &[Row]) -> anyhow::Result<()> {
    let mut wrong = Vec::new();
    for row in rows {
        let (call, budget) = row;
        called.warm(*call).await?;
        let mut held = 0;
        let mut seen: BTreeMap<String, usize> = BTreeMap::new();
        for _ in 0..TIMES {
            let halves = called.call(*call, false).await?;
            held += usize::from(holds(row, &halves));
            *seen.entry(line(who, *call, &halves)).or_default() += 1;
        }
        let seen = seen.iter().map(|(line, times)| format!("{line}  x{times}"));
        let seen: Vec<String> = seen.collect();
        println!("{}", seen.join("\n"));
        if held * 2 <= TIMES {
            wrong.push(format!("{}  is the budget", line(who, *call, budget)));
            wrong.extend(seen);
        }
    }
    ensure!(
        wrong.is_empty(),
        "not in the budget (allocations, bytes, largest):\n{}\n{GREW}",
        wrong.join("\n")
    );
    Ok(())
}

/// The components of `loaded` that the test calls.
async fn called<'a>(loaded: &'a Loaded, staged: &'a Staged) -> anyhow::Result<Called<'a>> {
    let (theirs, workers) = plugins(loaded).await?;
    let mut functions = loaded.functions.iter();
    let same = functions.find(|f| f.name == cost::SAME_FN);
    let backend = loaded.cache_backends.first().context("no cache")?;
    let cache = backend.open(Arc::new(Open), request()).await?.backend;
    Ok(Called {
        provider: loaded.provider.as_deref().context("no provider")?,
        driver: &*loaded.drivers.first().context("no driver")?.1,
        function: &*same.context("no function")?.func,
        presenter: &**loaded.presenters.first().context("no presenter")?,
        cache,
        staged,
        theirs,
        workers,
    })
}

fn request() -> OpenRequest {
    OpenRequest {
        uri: "cost://cache".to_owned(),
        concurrency: 1,
        options: BTreeMap::new(),
        cache_env_prefix: "HEPH_CACHE_COST".to_owned(),
        env: Default::default(),
        credentialed: false,
    }
}

/// Loads the plugin over `link`. Checks its calls against `rows`, and the bytes that
/// heph writes to disk for a run against `told`.
async fn over(
    link: &dyn Link,
    who: &str,
    rows: &[Row],
    told: &[(Call, u64)],
) -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let staged = Staged::new()?;
    let loaded = load(link, dir.path())?;
    let called = called(&loaded, &staged).await?;
    let workers = called.workers;
    let shown = SHOWN.load(Ordering::Relaxed);
    let held = hold(who, &called, rows).await;
    for (call, most) in told {
        let written = staged.told(*call)?;
        println!("{who:<8} {call:<16?} writes {written} bytes for the plugin");
        ensure!(
            written <= *most,
            "{who}: for {call:?} heph writes {written} bytes for the plugin, and at most {most} are \
             allowed. {GREW}"
        );
    }
    held?;
    // heph's log gets one line for each `get` that logs at `info`, and none for a `get`
    // that logs at `debug`.
    let shown = SHOWN.load(Ordering::Relaxed) - shown;
    ensure!(
        shown == WARM * (workers + 1) + TIMES,
        "heph's log has {shown} lines"
    );
    Ok(())
}

/// Waits until each worker of heph's runtime has started. A thread allocates when
/// it starts, and without this wait the first rows would count that.
async fn started() -> anyhow::Result<()> {
    let workers = tokio::runtime::Handle::current().metrics().num_workers();
    let all = Arc::new(std::sync::Barrier::new(workers));
    // Each task blocks its worker until all tasks run, so no worker takes two.
    let each = (0..workers).map(|_| {
        let all = Arc::clone(&all);
        tokio::spawn(async move { all.wait().is_leader() })
    });
    try_join_all(each).await.context("heph's workers")?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn allocations() -> anyhow::Result<()> {
    tracing::subscriber::set_global_default(Shown).context("heph's log")?;
    started().await?;
    let own = cost::components()?;
    let same = own.functions.iter().find(|f| f.name == cost::SAME_FN);
    let direct = Called {
        provider: &Provides::new()?,
        driver: &Drives,
        function: &*same.context("no function")?.func,
        presenter: &cloud::Presents,
        cache: cloud::Cache.open(Arc::new(Open), request()).await?.backend,
        staged: &Staged::new()?,
        theirs: &Counters::default(),
        // A direct call is answered on the thread that asks.
        workers: 0,
    };
    // A failure here is returned last, so that the protocol's table is printed too.
    let direct = hold("direct", &direct, DIRECT).await;
    let number = newest()?;
    over(&Protocol { number }, "protocol", PROTOCOL, TOLD).await?;
    direct
}

/// Prints how long each call takes, for a person to read. It asserts no time.
///
/// A time is the shortest of all calls in many short rounds, because a busy machine
/// can only make a call slower. The counters are on, as in [`allocations`]. To run it:
/// `cargo test --release -p plugin-test-fixture --test seam_cost -- --ignored --nocapture`
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "an instrument: it prints times, and asserts none"]
async fn times() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    const ROUNDS: usize = 40;
    const EACH: Duration = Duration::from_millis(10);
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let number = newest()?;
    let mut least = Duration::MAX;
    let mut loaded = Vec::new();
    // The first load in a process also maps the library, so it takes longer.
    for _ in 0..10 {
        let start = Instant::now();
        let one = load(&Protocol { number }, dir.path())?;
        plugins(&one).await?;
        least = start.elapsed().min(least);
        loaded.push(one);
    }
    let staged = Staged::new()?;
    let called = called(loaded.last().context("it loads")?, &staged).await?;
    println!("{:<18} {least:>10.1?}", "load");
    let calls = DIRECT.iter().map(|(call, _)| *call);
    for call in calls.chain([Call::List(10_000)]) {
        called.warm(call).await?;
        let mut least = Duration::MAX;
        for _ in 0..ROUNDS {
            let round = Instant::now();
            while round.elapsed() < EACH {
                called.call(call, false).await?;
                least = Duration::from_nanos(TOOK.load(Ordering::Relaxed)).min(least);
            }
        }
        println!("{:<18} {least:>10.1?}", format!("{call:?}"));
    }
    Ok(())
}
