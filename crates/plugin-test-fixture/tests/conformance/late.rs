//! A plugin that answers late: heph does other work until the answer comes.
//!
//! The plugin holds each answer back and calls `held`. heph's own thread polls the plugin, so `held` runs
//! on that thread. `held` spawns a task on heph's runtime, and the task releases the answer.
//!
//! If the runtime has one thread, the task runs only after heph gives that thread back. If heph blocks the
//! thread, the answer never comes, and the test fails with the name of the op.

use crate::all_over;
use crate::harness::{PATIENCE, Scenario};
use crate::link::{Link, Load, Loaded, Protocol, library_of, newest};
use crate::provider::of;
use anyhow::{Context as _, bail, ensure};
use hcore::hasync::StdCancellationToken;
use hplugin::provider::{ListPackagesRequest, ListRequest, NoopExecutor};
use plugin_abi::feature::Side;
use plugin_abi::op::Sent;
use plugin_abi::protocol::ops::EVERY;
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};
use tokio::runtime::{Builder, Handle, RuntimeFlavor};

/// The ops for which heph blocks its thread on purpose, each with the reason. On a runtime with several
/// threads, the other threads continue: `create_may_pend` tests that.
const BLOCKS: [(&str, &str); 4] = [
    (
        "host.check_requires",
        "heph asks it as it loads its plugins",
    ),
    ("host.open", "the same"),
    (
        "runner.shutdown",
        "the engine gives each a thread of its own, and heph waits for 10 s at most",
    ),
    (
        "plugin.create",
        "heph loads its plugins before it does anything else",
    ),
];

/// The answers that the plugin holds back, by number: the op of each, and since when.
static WAITS: Mutex<BTreeMap<u64, (&'static str, Instant)>> = Mutex::new(BTreeMap::new());
/// Each op that had an answer released by a task, and whether the runtime of the task had one thread.
type LateOps = BTreeSet<(&'static str, bool)>;
static LATE: Mutex<LateOps> = Mutex::new(BTreeSet::new());
/// The ops that a thread without a runtime polled. `held` has no runtime for its task there, so it
/// releases the answer at once and the op is not tested. [`ends`] fails if there is such an op.
static OUTSIDE: Mutex<BTreeSet<&'static str>> = Mutex::new(BTreeSet::new());

type HoldsAnswers = extern "C" fn(held: extern "C" fn(op: u32, answer: u64));
type LetsGo = extern "C" fn(answer: u64);
/// `fixture_lets_go` of the library that [`Late`] opens.
static LETS_GO: OnceLock<LetsGo> = OnceLock::new();

fn lock<T>(of: &Mutex<T>) -> MutexGuard<'_, T> {
    of.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lets_go(answer: u64) {
    if let Some(lets_go) = LETS_GO.get() {
        lets_go(answer);
    }
}

/// The entry in [`WAITS`] of the answer with this number. The drop removes the entry, also when the
/// runtime ends before the task runs.
struct Waits(u64);

impl Drop for Waits {
    fn drop(&mut self) {
        lock(&WAITS).remove(&self.0);
    }
}

extern "C" fn held(op: u32, answer: u64) {
    let name = EVERY.iter().find(|listed| listed.id == op);
    let name = name.map_or("an op that is not listed", |listed| listed.name);
    let Ok(on) = Handle::try_current() else {
        lock(&OUTSIDE).insert(name);
        return lets_go(answer);
    };
    let one = on.runtime_flavor() == RuntimeFlavor::CurrentThread;
    if one && BLOCKS.iter().any(|(op, _)| *op == name) {
        return lets_go(answer);
    }
    lock(&WAITS).insert(answer, (name, Instant::now()));
    let waits = Waits(answer);
    on.spawn(async move {
        drop(waits);
        lock(&LATE).insert((name, one));
        lets_go(answer);
    });
}

/// [`Protocol`] with a plugin that holds every answer back until [`held`] or its task releases it.
struct Late {
    number: u32,
}

impl Late {
    fn protocol(&self) -> Protocol {
        let number = self.number;
        Protocol { number }
    }
}

/// The library of [`Late`]. No other link uses it.
fn library() -> anyhow::Result<PathBuf> {
    static FIRST: Mutex<()> = Mutex::new(());
    let library = library_of("late")?;
    let _one = lock(&FIRST);
    if LETS_GO.get().is_none() {
        // SAFETY: this is the fixture's own library, which heph loads later. It runs no code when it is
        // opened.
        let opened =
            unsafe { libloading::Library::new(&library) }.context("opening the library")?;
        // The library must stay open: `LETS_GO` is a pointer into it, and it keeps a pointer to `held`.
        let opened = Box::leak(Box::new(opened));
        // SAFETY: `late.rs` of the library defines `fixture_lets_go` with this signature.
        let lets_go = unsafe { opened.get::<LetsGo>(b"fixture_lets_go") }?;
        // SAFETY: `late.rs` of the library defines `fixture_holds_answers` with this signature.
        let holds = unsafe { opened.get::<HoldsAnswers>(b"fixture_holds_answers") }?;
        LETS_GO.get_or_init(|| *lets_go);
        holds(held);
    }
    Ok(library)
}

impl Link for Late {
    fn tests(&self) -> &'static str {
        self.protocol().tests()
    }

    fn number(&self) -> u32 {
        self.number
    }

    fn load(&self, load: Load) -> anyhow::Result<Loaded> {
        self.protocol()
            .load_from(&library()?, load, self.works_on()?)
    }

    fn works_on(&self) -> anyhow::Result<Handle> {
        let here = Handle::current();
        match here.runtime_flavor() {
            RuntimeFlavor::CurrentThread => beside(),
            _ => Ok(here),
        }
    }
}

/// A second runtime, for a test whose own runtime has one thread. While a plugin starts, the load blocks
/// that thread, so another runtime must do what the plugin asks heph for. This one has one thread too,
/// so the tests also notice when heph blocks it.
fn beside() -> anyhow::Result<Handle> {
    static BESIDE: Mutex<Option<Handle>> = Mutex::new(None);
    let mut beside = lock(&BESIDE);
    if let Some(beside) = &*beside {
        return Ok(beside.clone());
    }
    let runtime = Builder::new_current_thread().enable_all().build();
    let runtime = runtime.context("a second runtime")?;
    let handle = beside.insert(runtime.handle().clone()).clone();
    std::thread::spawn(move || runtime.block_on(std::future::pending::<()>()));
    Ok(handle)
}

/// Runs `work` on its own thread, and only one `work` at a time, because they share the statics above.
/// If an answer is held back for too long, this fails with the name of its op, and the thread of `work`
/// is never joined. Returns the content of [`LATE`], and leaves [`LATE`] empty.
fn ends(work: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<LateOps> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = lock(&ONE);
    lock(&WAITS).clear();
    lock(&LATE).clear();
    lock(&OUTSIDE).clear();
    let (done, ended) = std::sync::mpsc::channel();
    let _lost_if_it_hangs = std::thread::spawn(move || done.send(work()));
    let from = Instant::now();
    loop {
        match ended.recv_timeout(Duration::from_millis(100)) {
            Ok(ended) => break ended?,
            Err(RecvTimeoutError::Disconnected) => bail!("it panicked"),
            Err(RecvTimeoutError::Timeout) => {}
        }
        // Half of `PATIENCE`, so that this fails before the scenario does. Only this names the op.
        let stuck: BTreeSet<_> = lock(&WAITS)
            .values()
            .filter(|(_, since)| since.elapsed() > PATIENCE / 2)
            .map(|(op, _)| *op)
            .collect();
        ensure!(
            stuck.is_empty(),
            "heph blocks its thread until the plugin has answered {stuck:?}"
        );
        ensure!(
            from.elapsed() < PATIENCE * 5,
            "it hangs, and no answer is held back"
        );
    }
    let outside = lock(&OUTSIDE);
    ensure!(
        outside.is_empty(),
        "a thread without a runtime waited for {outside:?}"
    );
    Ok(std::mem::take(&mut *lock(&LATE)))
}

/// While heph waits for a plugin's answer, its thread can do other work. This holds for every op that
/// heph starts on a plugin, except [`BLOCKS`].
#[test]
fn every_plugin_op_may_pend() -> anyhow::Result<()> {
    let late = ends(|| {
        let one_thread = || Builder::new_current_thread().enable_all().build();
        all_over(|number| Late { number }, one_thread)
    })?;
    let started = EVERY.iter();
    let started = started.filter(|op| op.to == Side::Plugin && op.sent == Sent::Start);
    let not = started.map(|op| op.name);
    let not: BTreeSet<_> = not.filter(|op| !late.contains(&(op, true))).collect();
    let blocks = BTreeSet::from(BLOCKS.map(|(op, _)| op));
    ensure!(
        not == blocks,
        "no scenario had to wait for {not:?}, and heph may block for {blocks:?} only"
    );
    Ok(())
}

/// Like [`ends`], on a runtime with one worker beside the thread of `work`. Fails unless an answer to
/// `op` was late there.
fn beside_a_worker(
    op: &'static str,
    work: impl Future<Output = anyhow::Result<()>> + Send + 'static,
) -> anyhow::Result<LateOps> {
    let late = ends(move || {
        let mut runtime = Builder::new_multi_thread();
        let runtime = runtime.worker_threads(1).enable_all().build();
        runtime.context("a runtime")?.block_on(work)
    })?;
    ensure!(late.contains(&(op, false)), "{op} was not answered late");
    Ok(late)
}

/// The plugin of the tests below: two pages of targets, and two of packages.
fn two_pages() -> anyhow::Result<Loaded> {
    let many = |prefix: &str| json!([{"reply": [{"many": {"prefix": prefix, "count": 1025}}]}]);
    let script = json!({"provider": {
        "list": {"p": many("//p:t")},
        "list_packages": {"": many("p/")},
    }});
    let number = newest()?;
    Scenario::new("late")?.load(&Late { number }, &script, json!({}))
}

/// heph waits for a plugin's start on the thread that loads it. Its runtime continues meanwhile, even if
/// that thread is the runtime's only worker.
#[test]
fn create_may_pend() -> anyhow::Result<()> {
    beside_a_worker("plugin.create", async {
        of(&two_pages()?)?;
        let on_the_worker = tokio::spawn(async { two_pages() });
        of(&on_the_worker.await.context("the load")??)?;
        Ok(())
    })?;
    Ok(())
}

/// heph waits for the next page of a list on the runtime's only worker. That worker can do other work
/// meanwhile.
#[test]
fn a_late_page_leaves_the_thread_to_others() -> anyhow::Result<()> {
    let listed = |loaded: Loaded| async move {
        let (p, never) = (of(&loaded)?, StdCancellationToken::new());
        let req = ListRequest {
            request_id: "r".to_owned(),
            package: "p".into(),
            states: Vec::new(),
            executor: Arc::new(NoopExecutor),
        };
        let targets = p.list(req, &never).await?;
        let targets: Vec<_> = targets.collect::<anyhow::Result<_>>()?;
        let req = ListPackagesRequest { prefix: "".into() };
        let packages = p.list_packages(req, &never).await?;
        let packages: Vec<_> = packages.collect::<anyhow::Result<_>>()?;
        let listed = (targets.len(), packages.len());
        ensure!(listed == (1025, 1025), "it lists {listed:?}");
        Ok(())
    };
    let late = beside_a_worker("target_pages.next", async move {
        let loaded = two_pages()?;
        let listing = tokio::spawn(listed(loaded));
        listing.await.context("the listing")?
    })?;
    ensure!(
        late.contains(&("package_pages.next", false)),
        "the page of packages was not answered late"
    );
    Ok(())
}
