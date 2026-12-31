//! Counts what a call through the plugin interface allocates, on each side.
//!
//! [`Counting`] is the allocator of the fixture's shared library and of
//! `tests/seam_cost.rs`. Each links this crate, so each has its own
//! [`COUNTERS`]. heph's half of a call is counted in the test's, and the
//! plugin's half in the library's. [`COUNTERS_FN`] tells the test where the
//! library's are.
//!
//! The test calls the components in this module. They write no journal and read
//! no script, so only the cost of the interface is counted. A script with
//! `"cost": true` gets these components and no others.

pub mod cloud;

use crate::Fixture;
use anyhow::{Context as _, ensure};
use futures::future::BoxFuture;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, Param, ParamType};
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hmodel::htaddr::{Addr, parse_addr};
use hplugin::driver::outputartifact::{self, ContentFile, OutputArtifact};
use hplugin::driver::targetdef::{Input, InputMode, InputOrigin, TargetDef};
use hplugin::driver::{
    self, ApplyTransitiveRequest, ApplyTransitiveResponse, DriverSchema, ParseRequest,
    ParseResponse, TargetAddr,
};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::provider::{
    self, GetError, GetRequest, GetResponse, ListPackageResponse, ListPackagesRequest, ListRequest,
    ListResponse, ProbeRequest, ProbeResponse, Provider, State, TargetSpec,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;
use tokio::runtime::Handle;

/// What was allocated between a [`Counters::start`] and a [`Counters::read`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Cost {
    pub allocations: u64,
    pub bytes: u64,
    /// The largest single allocation, in bytes.
    pub largest: u64,
}

/// Counts for the whole process and not for one thread, because a call runs on
/// more than one thread.
///
/// `Relaxed` is enough: a caller reads after it awaited the call, and that
/// await orders the call's own allocations before the read.
#[derive(Debug, Default)]
pub struct Counters {
    allocations: AtomicU64,
    bytes: AtomicU64,
    largest: AtomicU64,
}

/// What [`Counting`] of this library or binary has counted.
pub static COUNTERS: Counters = Counters {
    allocations: AtomicU64::new(0),
    bytes: AtomicU64::new(0),
    largest: AtomicU64::new(0),
};

impl Counters {
    fn add(&self, size: usize) {
        let size = size as u64;
        self.allocations.fetch_add(1, Ordering::Relaxed);
        self.bytes.fetch_add(size, Ordering::Relaxed);
        self.largest.fetch_max(size, Ordering::Relaxed);
    }

    /// Sets every count to zero.
    pub fn start(&self) {
        self.allocations.store(0, Ordering::Relaxed);
        self.bytes.store(0, Ordering::Relaxed);
        self.largest.store(0, Ordering::Relaxed);
    }

    pub fn read(&self) -> Cost {
        Cost {
            allocations: self.allocations.load(Ordering::Relaxed),
            bytes: self.bytes.load(Ordering::Relaxed),
            largest: self.largest.load(Ordering::Relaxed),
        }
    }
}

/// The system's allocator, counted in [`COUNTERS`]. Growing or shrinking an
/// allocation counts as one of its new size.
#[derive(Debug)]
pub struct Counting;

// SAFETY: every method forwards to `System`, which upholds the `GlobalAlloc`
// contract; the wrapper adds no assumption of its own. The counters are
// atomics, so counting neither allocates nor unwinds.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        COUNTERS.add(layout.size());
        // SAFETY: `layout` is forwarded unchanged from the caller.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        COUNTERS.add(layout.size());
        // SAFETY: `layout` is forwarded unchanged from the caller.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        COUNTERS.add(new_size);
        // SAFETY: `ptr`, `layout` and `new_size` are forwarded unchanged.
        unsafe { System.realloc(ptr, layout, new_size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` are forwarded unchanged from the caller.
        unsafe { System.dealloc(ptr, layout) }
    }
}
/// The function that says where the plugin's [`COUNTERS`] are, and how many
/// workers its runtime has. The test then reads the counters from memory. A
/// call through the interface for each read would itself be counted.
pub const COUNTERS_FN: &str = "counters";

struct Where;

#[async_trait::async_trait]
impl PluginFn for Where {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        let at = std::ptr::from_ref(&COUNTERS).expose_provenance();
        let numbers = [at, workers()?];
        let numbers = numbers.into_iter().map(|n| Ok(Value::Int(n.try_into()?)));
        Ok(Value::List(numbers.collect::<anyhow::Result<_>>()?).into())
    }
}

/// The function that answers with its first argument.
pub const SAME_FN: &str = "same";

struct Same;

#[async_trait::async_trait]
impl PluginFn for Same {
    async fn call(&self, _: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        let first = args.positional.into_iter().next();
        Ok(first.context("no argument")?.into())
    }
}

fn workers() -> anyhow::Result<usize> {
    let rt = Handle::try_current().context("the plugin's runtime")?;
    Ok(rt.metrics().num_workers())
}

/// An argument of a target's address. A call about such a target first waits
/// until there are as many of these calls as the runtime has workers. Each
/// worker then has one, so what a thread allocates only once is allocated
/// before the test starts to count.
pub const GATHER: &str = "gather";

fn gather(addr: &Addr) -> anyhow::Result<()> {
    static HERE: Mutex<usize> = Mutex::new(0);
    static CAME: Condvar = Condvar::new();
    if !addr.args.contains_key(GATHER) {
        return Ok(());
    }
    let mut here = HERE.lock().unwrap_or_else(PoisonError::into_inner);
    *here += 1;
    let all = here.next_multiple_of(workers()?);
    CAME.notify_all();
    let patience = Duration::from_secs(30);
    let (_here, waited) = CAME
        .wait_timeout_while(here, patience, |here| *here < all)
        .unwrap_or_else(PoisonError::into_inner);
    ensure!(!waited.timed_out(), "the calls did not get a worker each");
    Ok(())
}

/// What the provider does before it answers a `get`, by the target's name.
/// Another name is answered at once.
pub const NOTE_DEP: &str = "note_dep";
/// Asks for the results of [`RESULTS`] addresses, one after the other.
pub const RESULT: &str = "result";
/// Logs one line at `info`.
pub const LOG_INFO: &str = "log_info";
/// Logs one line at `debug`.
pub const LOG_DEBUG: &str = "log_debug";

pub const RESULTS: usize = 20;

/// Answers every `get` with [`spec`].
pub struct Provides {
    deps: Vec<Addr>,
}

impl Provides {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            deps: (0..RESULTS).map(dep).collect::<anyhow::Result<_>>()?,
        })
    }

    async fn got(&self, req: GetRequest) -> anyhow::Result<GetResponse> {
        gather(&req.addr)?;
        match req.addr.name.as_str() {
            NOTE_DEP => {
                let dep = self.deps.first().context("no dependency")?;
                req.executor.note_dep(dep).await?;
            }
            RESULT => {
                for dep in &self.deps {
                    let built = req.executor.result(dep).await?;
                    ensure!(built.artifacts.len() == 1, "not the artifact");
                }
            }
            LOG_INFO => tracing::info!(number = 1, "a line of the plugin's log"),
            LOG_DEBUG => tracing::debug!(number = 1, "a line of the plugin's log"),
            _ => {}
        }
        Ok(GetResponse::new(spec(req.addr)))
    }
}

/// The `i`th dependency of a target here. All of them have the same length.
pub fn dep(i: usize) -> anyhow::Result<Addr> {
    parse_addr(&format!("//some/package:dependency_{i:04}"))
}

/// A small target, with what an `exec` target with a dependency declares.
fn spec(addr: Addr) -> TargetSpec {
    let list = |s: &str| Value::List(vec![Value::String(s.to_owned())]);
    TargetSpec {
        addr,
        driver: "exec".to_owned(),
        config: HashMap::from([
            ("run".to_owned(), list("echo hello > $OUT")),
            ("deps".to_owned(), list("//some/package:dependency")),
            ("out".to_owned(), Value::String("hello.txt".to_owned())),
            ("cache".to_owned(), Value::Bool(true)),
        ]),
        labels: vec!["label".to_owned()],
        ..TargetSpec::default()
    }
}

type Listing<T> = anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<T>> + Send>>;

impl Provider for Provides {
    fn config(&self, _: provider::ConfigRequest) -> anyhow::Result<provider::ConfigResponse> {
        Ok(provider::ConfigResponse {
            name: String::new(),
        })
    }

    /// Lists as many targets as the last part of the package name says.
    fn list<'a>(
        &'a self,
        req: ListRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listing<ListResponse>> {
        Box::pin(async move {
            let many = req.package.as_str().rsplit('/').next();
            let many: usize = many.and_then(|n| n.parse().ok()).unwrap_or(0);
            let listed = (0..many).map(|i| Ok(ListResponse::addr_only(dep(i)?)));
            Ok(Box::new(listed) as _)
        })
    }

    fn list_packages<'a>(
        &'a self,
        _: ListPackagesRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Listing<ListPackageResponse>> {
        Box::pin(async { Ok(Box::new(std::iter::empty()) as _) })
    }

    fn get<'a>(
        &'a self,
        req: GetRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
        Box::pin(async move { self.got(req).await.map_err(GetError::Other) })
    }

    fn probe<'a>(
        &'a self,
        req: ProbeRequest,
        _: &'a (dyn Cancellable + Send + Sync),
    ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
        let module = Value::String("example.com/some".to_owned());
        let state = State {
            package: req.package,
            provider: "cost".to_owned(),
            state: HashMap::from([("module".to_owned(), module)]),
        };
        Box::pin(async {
            Ok(ProbeResponse {
                states: vec![state],
            })
        })
    }
}

/// The key of a spec's config that says how many inputs its def has.
pub const INPUTS: &str = "inputs";

/// A driver whose defs have as many inputs as [`INPUTS`] says. Its run reads
/// where each input is, and leaves a log.
pub struct Drives;

#[async_trait::async_trait]
impl ManagedDriver for Drives {
    fn config(&self, _: driver::ConfigRequest) -> anyhow::Result<driver::ConfigResponse> {
        Ok(driver::ConfigResponse {
            name: "cost".to_owned(),
        })
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = req.target_spec;
        let inputs = match spec.config.get(INPUTS) {
            Some(Value::Int(n)) => usize::try_from(*n)?,
            Some(Value::Uint(n)) => usize::try_from(*n)?,
            other => anyhow::bail!("{INPUTS} is {other:?}"),
        };
        let input = |i| {
            Ok(Input {
                r#ref: TargetAddr {
                    r#ref: dep(i)?,
                    ..TargetAddr::default()
                },
                mode: InputMode::Standard,
                origin_id: origin_id(i),
                annotations: BTreeMap::new(),
                hashed: true,
                runtime: true,
                origin: InputOrigin::Deps,
                dep_name: String::new(),
            })
        };
        Ok(ParseResponse {
            target_def: TargetDef {
                addr: spec.addr.clone(),
                raw_def: Arc::new(BTreeMap::from([("run", "echo hello > $OUT")])),
                inputs: (0..inputs).map(input).collect::<anyhow::Result<_>>()?,
                hash: vec![7; 16],
                ..TargetDef::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        gather(req.request.target.addr)?;
        for (i, input) in req.inputs.iter().enumerate() {
            let list = input.require_list_path()?.file();
            let there = list.is_none_or(std::path::Path::is_absolute);
            ensure!(there && input.unpack_root.is_absolute(), "no input {i}");
        }
        let log = OutputArtifact {
            group: String::new(),
            name: "log.txt".to_owned(),
            r#type: outputartifact::Type::Log,
            content: outputartifact::Content::File(ContentFile {
                source_path: "/heph/sandbox/log.txt".to_owned(),
                out_path: "log.txt".to_owned(),
                x: false,
                passthrough: false,
            }),
            hashout: String::new(),
        };
        Ok(ManagedRunResponse {
            artifacts: vec![log],
            ..ManagedRunResponse::default()
        })
    }
}

/// Where the run reads its `i`th input.
pub fn origin_id(i: usize) -> String {
    format!("dep|{i:04}")
}

/// The components of a plugin whose script says `"cost": true`.
pub fn components() -> anyhow::Result<Fixture> {
    Ok(Fixture {
        provider: Some(Arc::new(Provides::new()?)),
        drivers: vec![Box::new(Drives)],
        presenters: vec![Arc::new(cloud::Presents)],
        backends: vec![Arc::new(cloud::Cache)],
        functions: vec![
            PluginFnDef {
                name: COUNTERS_FN.to_owned(),
                signature: FnSignature {
                    positional: Vec::new(),
                    named: Vec::new(),
                    variadic: None,
                    returns: ParamType::List(Box::new(ParamType::Int)),
                },
                doc: String::new(),
                func: Arc::new(Where),
            },
            PluginFnDef {
                name: SAME_FN.to_owned(),
                signature: FnSignature {
                    positional: vec![Param::required("text", ParamType::String)],
                    named: Vec::new(),
                    variadic: None,
                    returns: ParamType::String,
                },
                doc: String::new(),
                func: Arc::new(Same),
            },
        ],
        ..Fixture::default()
    })
}
