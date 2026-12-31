//! The answer of a query does not depend on which target of the graph is built
//! first, or on targets that the query does not take.
//!
//! When the listing does not decide whether a candidate matches, the query
//! resolves the candidate only to look at it. This is a look. The query decides
//! on the candidate's spec, then on its own definition. It follows the
//! candidate's deps only once the candidate is known to match.
//!
//! In these graphs each target writes its name after what its deps wrote, so
//! a build's output says which candidates its query took.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::cache_credential_closure::capture_log;
use crate::common;
use crate::query_wait_cycle::{addr, until};
use anyhow::Context as _;
use hcore::htvalue::Value;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog, OnFailedBuild};
use heph::engine::request_state::RequestState;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::Addr;
use heph::pluginexec;
use heph::pluginstatictarget::Target;
use hplugin::driver::sandbox::{Env, EnvValue};
use hplugin::error::TargetFailure;
use htestkit::Workspace;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::Semaphore;
use tracing_subscriber::filter::LevelFilter;

const BOUND: Duration = Duration::from_secs(60);

const DEP: &str = "//tools:dep";
const A: &str = "//outer:a";
const B: &str = "//mid:b";
const C: &str = "//inner:c";
const D: &str = "//inner/x:d";

/// Fail-fast, and keep-going (the CLI's default).
const MODES: [bool; 2] = [true, false];

/// A query for what matches `expr`, whichever provider has it.
fn query(expr: &str) -> String {
    format!(r#"//@heph/query:q@exclude_provider=__none__,expr="{expr}""#)
}

fn target(at: &str, labels: &[&str], deps: &[&str]) -> Target {
    let name = at.rsplit(':').next().expect("a name");
    let read = if deps.is_empty() {
        ""
    } else {
        "cat $SRC /dev/null;"
    };
    Target {
        addr: at.into(),
        driver: "bash".into(),
        run: Some(format!("({read} echo {name}) > $OUT")),
        out: HashMap::from([(String::new(), vec![format!("{name}.txt")])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_owned()).collect(),
        )]),
        labels: labels.iter().map(|l| (*l).to_owned()).collect(),
        ..Default::default()
    }
}

/// A [`target`] that writes its output into the tree. `tree_output(<its
/// package>)` matches it, and only its definition says so.
fn generator(at: &str, deps: &[&str]) -> Target {
    Target {
        codegen: Some("copy".into()),
        ..target(at, &[], deps)
    }
}

/// The bash driver, recording each target it parses. Once a target of
/// `retracts` has the `transitive` of its deps, it declares no output.
struct Bash {
    bash: pluginexec::Driver,
    parses: Arc<Mutex<Vec<Addr>>>,
    retracts: Option<Addr>,
}

#[async_trait::async_trait]
impl ManagedDriver for Bash {
    fn config(
        &self,
        req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        ManagedDriver::config(&self.bash, req)
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        self.parses
            .lock()
            .expect("lock")
            .push(req.target_spec.addr.clone());
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        let mut res = ManagedDriver::apply_transitive(&self.bash, req, ctoken).await?;
        if self.retracts.as_ref() == Some(&res.target_def.addr) {
            res.target_def.outputs.clear();
        }
        Ok(res)
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

/// A workspace, and what was asked of its provider and its driver.
struct Graph {
    ws: Workspace,
    /// The `get` calls of every target but `//outer:a`.
    gets: Arc<GetLog>,
    parses: Arc<Mutex<Vec<Addr>>>,
}

impl Graph {
    fn state(&self, fail_fast: bool) -> Arc<RequestState> {
        self.ws.engine.new_state_with_fail_fast(fail_fast)
    }

    /// [`state`](Self::state), and the events it will emit.
    fn recorded(&self, fail_fast: bool) -> (Arc<RequestState>, Events) {
        let (tx, events) = tokio::sync::mpsc::unbounded_channel();
        let engine = &self.ws.engine;
        (engine.new_state_with_events(fail_fast, Some(tx)), events)
    }

    /// Builds `target` and returns what it wrote.
    async fn output(&self, rs: &Arc<RequestState>, target: &str) -> anyhow::Result<String> {
        self.outputs(rs, target, OutputMatcher::All).await
    }

    /// Like [`output`](Self::output), but only for what `outputs` selects.
    async fn outputs(
        &self,
        rs: &Arc<RequestState>,
        target: &str,
        outputs: OutputMatcher,
    ) -> anyhow::Result<String> {
        let (at, options) = (addr(target), ResultOptions::default());
        let build = Arc::clone(&self.ws.engine).result_addr(Arc::clone(rs), &at, outputs, &options);
        let res = tokio::time::timeout(BOUND, build)
            .await
            .with_context(|| format!("{target} hung"))?
            .with_context(|| format!("building {target}"))?;
        Ok(common::artifact_string(&res))
    }

    fn gets(&self, target: &str) -> usize {
        let at = addr(target);
        self.gets.addrs().iter().filter(|a| **a == at).count()
    }

    fn parses(&self, target: &str) -> usize {
        let at = addr(target);
        let parses = self.parses.lock().expect("lock");
        parses.iter().filter(|a| **a == at).count()
    }
}

type Events = tokio::sync::mpsc::UnboundedReceiver<heph::engine::event::BuildEvent>;

/// The failures that a successful run reports by mistake. The CLI prints the
/// request's failures, and they decide its exit code. The TUI, the line
/// backend, `--json` and the GitHub hook count the ends that carry an error,
/// and show what never ended. So what started twice has to end twice.
fn reported_failures(rs: &RequestState, events: &mut Events) -> Vec<String> {
    use heph::engine::event::BuildEventKind as Kind;
    let mut said: Vec<_> = rs
        .failures()
        .iter()
        .map(|f| format!("recorded: {f}"))
        .collect();
    let mut running = std::collections::BTreeMap::<_, i32>::new();
    let mut runs = std::collections::BTreeMap::<_, i32>::new();
    while let Ok(event) = events.try_recv() {
        match event.kind {
            Kind::ExecuteStart { addr, .. } => *runs.entry(addr).or_default() += 1,
            Kind::ResultStart { addr } => *running.entry(addr).or_default() += 1,
            Kind::ResultEnd { addr, error, .. } => {
                *running.entry(addr.format()).or_default() -= 1;
                said.extend(error.map(|e| format!("{addr} ended with: {e}")));
            }
            Kind::ExecuteEnd { addr, error } => {
                said.extend(error.map(|e| format!("{addr} ran into: {e}")));
            }
            Kind::FileFailed { file, .. } => said.push(format!("{file} failed")),
            _ => {}
        }
    }
    running.retain(|_, open| *open != 0);
    if !running.is_empty() {
        said.push(format!("started and not ended: {running:?}"));
    }
    // Two runs of a target share its sandbox directory.
    runs.retain(|_, n| *n > 1);
    if !runs.is_empty() {
        said.push(format!("ran more than once: {runs:?}"));
    }
    said
}

/// `err` with what the failed target's record says. The causes of a failure
/// that a loaded plugin met are only in the record.
fn whole_text(err: &anyhow::Error) -> String {
    let failed = err.downcast_ref::<TargetFailure>();
    let record = failed.map(common::failure_text).unwrap_or_default();
    format!("{err:#}\n{record}")
}

/// A workspace of `targets`, and a plain `//outer:a` if it is not one of them.
/// For each pair of `builds`, the `get` of `.0` builds `.1` first. `//outer:a`
/// and each target whose `get` builds have a provider of their own, because a
/// query under a `get` does not list the targets of that `get`'s provider.
fn graph(targets: Vec<Target>, builds: &[(&str, &str)]) -> anyhow::Result<Graph> {
    graph_with(targets, builds, Extra::default())
}

/// The options that only a few graphs need.
#[derive(Default)]
struct Extra {
    /// See [`Bash::retracts`].
    retracts: Option<&'static str>,
    /// What a `get` whose build fails does.
    on_failed_build: OnFailedBuild,
    /// See [`Faults::without_build`]; `.1` is in the provider of `.0`.
    without_build: Vec<(&'static str, Target)>,
    /// The targets of a provider that is asked after every other.
    last: Vec<Target>,
    /// That provider's `list` of package `.0` builds `.1` first, and does `.2`
    /// if that fails.
    last_list_builds: Option<(&'static str, &'static str, OnFailedBuild)>,
    /// The `get` of `.0` waits for a permit of `.1`.
    held: Vec<(Addr, Arc<Semaphore>)>,
    /// See [`Faults::shared_build`]. It applies to the provider of the targets
    /// whose `get` builds nothing.
    shared_build: Option<(Vec<Addr>, Addr)>,
    /// The text of `auth/BUILD`.
    auth: Option<String>,
    /// Where the workspace is made, if not in the system's temp directory.
    under: Option<std::path::PathBuf>,
}

fn graph_with(
    targets: Vec<Target>,
    builds: &[(&str, &str)],
    mut extra: Extra,
) -> anyhow::Result<Graph> {
    let mut made_do = std::mem::take(&mut extra.without_build);
    let without: Vec<_> = made_do
        .iter()
        .map(|(a, b)| (addr(a), addr(&b.addr)))
        .collect();
    // Every provider is asked for every target, but only the one that has it
    // builds first.
    let provider = |name: &'static str, targets: Vec<Target>| {
        let has = |a: &str| targets.iter().any(|t| t.addr == a);
        let list_builds = extra.last_list_builds.filter(|_| name == "last");
        let faults = Faults {
            list_builds: list_builds
                .iter()
                .map(|(package, built, _)| ((*package).to_owned(), addr(built)))
                .collect(),
            name: Some(name),
            builds: builds
                .iter()
                .filter(|(a, _)| has(a) && name != "last")
                .map(|(a, b)| (addr(a), addr(b)))
                .collect(),
            on_failed_build: list_builds.map_or(extra.on_failed_build, |(.., how)| how),
            held_get: extra
                .held
                .iter()
                .filter(|(a, _)| has(&a.format()))
                .cloned()
                .collect(),
            without_build: without.clone(),
            shared_build: extra.shared_build.clone().filter(|_| name == "rest"),
            facts_unknown: true,
            ..Faults::default()
        };
        FaultProvider::new(targets, faults)
    };
    let (mut outer, targets): (Vec<_>, Vec<_>) = targets.into_iter().partition(|t| t.addr == A);
    if outer.is_empty() {
        outer.push(target(A, &[], &[]));
    }
    let (own, rest): (Vec<_>, Vec<_>) = targets
        .into_iter()
        .partition(|t| builds.iter().any(|(a, _)| t.addr == *a));
    let outer = provider("outer", outer)?;
    // This provider is asked for every target, so its log has them all.
    let rest = provider("rest", rest)?;
    let names = ["own1", "own2", "own3", "own4", "own5", "own6"];
    anyhow::ensure!(own.len() <= names.len(), "a name for each provider");
    let own = std::iter::zip(names, own)
        .map(|(name, t)| {
            let others = made_do.extract_if(.., |(a, _)| *a == t.addr);
            let others: Vec<_> = others.map(|(_, b)| b).collect();
            provider(name, std::iter::once(t).chain(others).collect())
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let last = (!extra.last.is_empty())
        .then(|| provider("last", extra.last))
        .transpose()?;
    let gets = rest.gets();
    let parses = Arc::<Mutex<Vec<Addr>>>::default();
    let driver = Bash {
        bash: pluginexec::Driver::new_bash().with_host_path(),
        parses: Arc::clone(&parses),
        retracts: extra.retracts.map(addr),
    };
    let ws = match &extra.under {
        Some(under) => htestkit::WorkspaceBuilder::from_dir(tempfile::tempdir_in(under)?),
        None => htestkit::WorkspaceBuilder::new()?,
    };
    let mut ws = ws
        .with_provider(move |_| Box::new(outer))
        .with_provider(move |_| Box::new(rest));
    for own in own {
        ws = ws.with_provider(move |_| Box::new(own));
    }
    if let Some(last) = last {
        ws = ws.with_provider(move |_| Box::new(last));
    }
    if extra.auth.is_some() {
        ws = ws.with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init));
    }
    let ws = ws.with_managed_driver(Box::new(driver)).build()?;
    if let Some(auth) = &extra.auth {
        ws.write_build_file("auth", auth);
    }
    Ok(Graph { ws, gets, parses })
}

/// Every order of `items`.
fn orders<T: Copy>(items: &[T]) -> Vec<Vec<T>> {
    if items.is_empty() {
        return vec![vec![]];
    }
    let mut all = Vec::new();
    for (i, first) in items.iter().enumerate() {
        let mut rest = items.to_vec();
        rest.remove(i);
        for mut order in orders(&rest) {
            order.insert(0, *first);
            all.push(order);
        }
    }
    all
}

/// Builds the targets of `want` one after the other in one request, in every
/// order and in both [`MODES`], each time in a new workspace of `make`'s.
/// Every target must write what `want` says. None may be reported as failed,
/// not even one that failed for a look and was built again. The error lists
/// each order in which a target broke this.
async fn same_in_every_order(
    make: impl Fn() -> anyhow::Result<Graph>,
    want: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut wrong = Vec::new();
    for fail_fast in MODES {
        for order in orders(want) {
            let graph = make()?;
            let (rs, mut events) = graph.recorded(fail_fast);
            let targets: Vec<_> = order.iter().map(|(t, _)| *t).collect();
            let at = format!("fail_fast={fail_fast}, {}", targets.join(" then "));
            for (target, want) in &order {
                let got = match graph.output(&rs, target).await {
                    Ok(got) if got == *want => continue,
                    Ok(got) => format!("wrote {got:?}, not {want:?}"),
                    Err(e) => format!("failed: {e:#}"),
                };
                wrong.push(format!("{at}: {target} {got}"));
            }
            let reported = reported_failures(&rs, &mut events);
            wrong.extend(reported.iter().map(|r| format!("{at}: {r}")));
        }
    }
    anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// `//inner:c` leads back to the query that looks at `//outer:a`. It writes
/// where the query of `//mid:b` does not ask, so that query is complete without
/// it, and the cycle does not affect that query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_candidate_that_leads_back_changes_no_answer() -> anyhow::Result<()> {
    let make = || {
        graph(
            vec![
                target(DEP, &[], &[&query("//outer/... && label(wanted)")]),
                target(B, &[], &[&query("tree_output(inner/x)")]),
                generator(C, &[DEP]),
                generator(D, &[]),
            ],
            &[(A, B)],
        )
    };
    let want = [(DEP, "dep\n"), (A, "a\n"), (B, "d\nb\n"), (C, "dep\nc\n")];
    same_in_every_order(make, &want).await
}

/// `//mid:b` with its query for what writes under `inner/x`, and `//inner:c`,
/// which writes elsewhere and needs `c_dep`.
fn rejected(c_dep: &str) -> anyhow::Result<Graph> {
    graph(
        vec![
            target(B, &[], &[&query("tree_output(inner/x)")]),
            generator(C, &[c_dep]),
            generator(D, &[]),
            target("//far:dep", &[], &[]),
        ],
        &[],
    )
}

/// A candidate that the query does not take is not a dep, so a broken dep of
/// that candidate does not fail the query. It still fails the candidate.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rejected_candidate_with_a_broken_dep_does_not_fail_the_query() -> anyhow::Result<()> {
    for fail_fast in MODES {
        for c_first in [false, true] {
            let graph = rejected("//far:missing")?;
            let rs = graph.state(fail_fast);
            if c_first {
                graph.output(&rs, C).await.expect_err("its dep is missing");
            }
            let b = graph.output(&rs, B).await;
            let b = b.with_context(|| format!("fail_fast={fail_fast}, c_first={c_first}"))?;
            assert_eq!(b, "d\nb\n");
            graph.output(&rs, C).await.expect_err("its dep is missing");
        }
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_match_with_a_broken_dep_fails_the_query() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let graph = graph(
            vec![
                target(B, &[], &[&query("tree_output(inner/x)")]),
                generator(D, &["//far:missing"]),
            ],
            &[],
        )?;
        let err = graph.output(&graph.state(fail_fast), B).await;
        let err = whole_text(&err.expect_err("a dep of its dep is missing"));
        assert!(err.contains("//far:missing"), "{err}");
    }
    Ok(())
}

/// A candidate whose own definition cannot be read could be a match. So the
/// query fails, whatever the candidate would write.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_that_does_not_parse_fails_the_query() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let c = Target {
            codegen: Some("no such mode".into()),
            ..generator(C, &[])
        };
        let graph = graph(
            vec![target(B, &[], &[&query("tree_output(inner/x)")]), c],
            &[],
        )?;
        let err = graph.output(&graph.state(fail_fast), B).await;
        let err = whole_text(&err.expect_err("//inner:c does not parse"));
        assert!(err.contains(C) && err.contains("no such mode"), "{err}");
    }
    Ok(())
}

/// A query rejects a candidate without resolving anything the candidate needs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_deps_of_a_rejected_candidate_are_not_resolved() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let graph = rejected("//far:dep")?;
        let rs = graph.state(fail_fast);
        assert_eq!(graph.output(&rs, B).await?, "d\nb\n");
        assert!(graph.gets(C) > 0, "the query looked at it");
        assert_eq!(graph.gets("//far:dep"), 0);
        assert_eq!(graph.output(&rs, C).await?, "dep\nc\n");
    }
    Ok(())
}

/// Deciding on a candidate by its definition, taking it and building it needs
/// one parse in total. So does rejecting a candidate and building it later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_is_parsed_once() -> anyhow::Result<()> {
    for fail_fast in MODES {
        for order in orders(&[B, C, D]) {
            let graph = rejected("//far:dep")?;
            let rs = graph.state(fail_fast);
            for target in &order {
                graph.output(&rs, target).await?;
            }
            let parses = (graph.parses(C), graph.parses(D));
            assert_eq!(parses, (1, 1), "fail_fast={fail_fast}, {order:?}");
        }
    }
    Ok(())
}

/// A driver may change a target's outputs once it has the `transitive` of the
/// target's deps. A target that matched by an output the driver then removes is
/// not a match.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_match_its_driver_retracts_is_not_taken() -> anyhow::Result<()> {
    let mut dep = target("//far:dep", &[], &[]);
    dep.transitive.env.insert(
        "FAR".to_owned(),
        Env {
            value: EnvValue::Literal("1".to_owned()),
            hash: true,
            append: false,
            append_prefix: String::new(),
        },
    );
    let graph = graph_with(
        vec![
            target(B, &[], &[&query("tree_output(inner/x)")]),
            generator(D, &["//far:dep"]),
            generator("//inner/x:e", &["//far:dep"]),
            dep,
        ],
        &[],
        Extra {
            retracts: Some(D),
            ..Extra::default()
        },
    )?;
    let b = graph.output(&graph.state(true), B).await?;
    assert_eq!(b, "dep\ne\nb\n");
    Ok(())
}

/// The query of `//mid:b` looks at `//inner:c`, whose `get` builds
/// `//inner:d`, which needs `//tools:dep`. The query of `//tools:dep` looks at
/// `//outer:a`, whose `get` comes back to `//mid:b`. That last look is not a
/// dependency, so `//mid:b` gets `//inner:c`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_no_look_led_to_gets_the_full_answer() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let graph = graph(
            vec![
                target(DEP, &[], &[&query("//outer/... && label(wanted)")]),
                target(B, &[], &[&query("//inner/... && label(part)")]),
                target(C, &["part"], &[]),
                target("//inner:d", &[], &[DEP]),
            ],
            &[(A, B), (C, "//inner:d")],
        )?;
        let rs = graph.state(fail_fast);
        assert_eq!(graph.output(&rs, B).await?, "c\nb\n");
        assert_eq!(graph.output(&rs, DEP).await?, "dep\n");
    }
    Ok(())
}

/// The cycle leads back to `//mid:b` itself, so `//inner:c` can never be its
/// dep. This holds even when the cycle is found under a look, so the cycle is
/// kept and found only once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_that_is_not_the_looks_is_kept() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let graph = graph(
            vec![
                target(DEP, &[], &[&query("//outer/... && label(wanted)")]),
                target(B, &[], &[&query("//inner/... && label(part)")]),
                target(C, &["part"], &[]),
                target("//inner:d", &[], &[B]),
            ],
            &[(A, B), (C, "//inner:d")],
        )?;
        let rs = graph.state(fail_fast);
        assert_eq!(graph.output(&rs, DEP).await?, "dep\n");
        let looked = graph.gets.addrs();
        assert_eq!(graph.gets(C), 1);
        assert_eq!(graph.output(&rs, B).await?, "b\n");
        assert_eq!(graph.gets.addrs(), looked, "nothing was resolved again");
    }
    Ok(())
}

/// The query of `//tools:dep`, which makes it look at `//outer:a`. `//outer:a`
/// has no label, but that is known only once its `get` is done.
fn wanted() -> String {
    query("//outer/... && label(wanted)")
}

/// The query of `//tools:dep` looks at `//outer:a`, whose `get` builds
/// `//mid:b`. The query of `//mid:b` takes `c`, which needs `//tools:dep`.
fn ring(b_query: &str, c: Target) -> anyhow::Result<Graph> {
    ring_with(b_query, c, &[], Extra::default())
}

/// [`ring`], with these labels on `//outer:a`.
fn ring_with(b_query: &str, c: Target, a_labels: &[&str], extra: Extra) -> anyhow::Result<Graph> {
    graph_with(
        vec![
            target(DEP, &[], &[&wanted()]),
            target(A, a_labels, &[]),
            target(B, &[], &[&query(b_query)]),
            c,
        ],
        &[(A, B)],
        extra,
    )
}

const RING: [(&str, &str); 4] = [
    (DEP, "dep\n"),
    (A, "a\n"),
    (B, "dep\nc\nb\n"),
    (C, "dep\nc\n"),
];

/// `//mid:b` is built for the look of `//tools:dep` at `//outer:a` when it
/// meets the cycle. `//mid:b` does not go on without `//inner:c`. Instead, the
/// look ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_match_that_leads_back_by_its_def_is_in_the_answer() -> anyhow::Result<()> {
    same_in_every_order(|| ring("tree_output(inner)", generator(C, &[DEP])), &RING).await
}

/// As above, but `//inner:c` matches by its spec alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_labelled_match_that_leads_back_is_in_the_answer() -> anyhow::Result<()> {
    same_in_every_order(
        || ring("//inner/... && label(part)", target(C, &["part"], &[DEP])),
        &RING,
    )
    .await
}

/// Two queries of `//mid:b` each meet a cycle, and `//inner:c` leads back in
/// two ways. With keep-going, both are reported at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_cycles_in_one_target_are_as_good_as_one() -> anyhow::Result<()> {
    const TOP: &str = "//tools:top";
    let make = || {
        graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                target(TOP, &[], &[DEP]),
                target(
                    B,
                    &[],
                    &[&query("tree_output(inner)"), &query("tree_output(side)")],
                ),
                generator(C, &[DEP, TOP]),
                generator("//side:e", &[DEP]),
            ],
            &[(A, B)],
        )
    };
    let want = [
        (TOP, "dep\ntop\n"),
        (DEP, "dep\n"),
        (B, "dep\ndep\ntop\nc\ndep\ne\nb\n"),
        (C, "dep\ndep\ntop\nc\n"),
    ];
    same_in_every_order(make, &want).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failure_beside_a_cycle_stays_a_failure() -> anyhow::Result<()> {
    for first in [DEP, B, C] {
        let graph = ring("tree_output(inner)", generator(C, &[DEP, "//far:missing"]))?;
        let rs = graph.state(false);
        for target in [first, B, C] {
            let err = graph.output(&rs, target).await;
            let err = whole_text(&err.expect_err("a dep is missing"));
            // `//tools:dep` may report the cycle instead of the missing dep.
            assert!(
                target == DEP || err.contains("//far:missing"),
                "{first} first, {target}: {err}"
            );
        }
    }
    Ok(())
}

/// The definition of `//inner:c` says that it needs `//mid:b`. So it can never
/// be a dep of `//mid:b`, whether or not it also leads to `//tools:dep`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_match_that_needs_who_asks_is_left_out() -> anyhow::Result<()> {
    let make =
        |deps: &'static [&'static str]| move || ring("tree_output(inner)", generator(C, deps));
    let want = [(DEP, "dep\n"), (A, "a\n"), (B, "b\n"), (C, "b\nc\n")];
    same_in_every_order(make(&[B]), &want).await?;
    // `$SRC` is by path: `mid/` before `tools/`.
    let want = [(DEP, "dep\n"), (A, "a\n"), (B, "b\n"), (C, "b\ndep\nc\n")];
    same_in_every_order(make(&[DEP, B]), &want).await?;

    let graph = make(&[B])()?;
    let rs = graph.state(true);
    for target in [DEP, B] {
        graph.output(&rs, target).await?;
    }
    assert_eq!((graph.gets(B), graph.gets(C)), (1, 1), "resolved once");
    Ok(())
}

/// `//mid:b` needs a group that leads back, and its query takes `//inner:c`,
/// which needs that group. One of the two meets the cycle, and the other finds
/// that cycle in the group's memo cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_found_in_a_shared_def_is_the_same_cycle() -> anyhow::Result<()> {
    const G: &str = "//tools:group";
    let group = || Target {
        driver: "group".into(),
        run: None,
        out: HashMap::new(),
        ..target(G, &[], &[DEP])
    };
    let make = || {
        graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                group(),
                target(B, &[], &[G, &query("tree_output(inner)")]),
                generator(C, &[G]),
            ],
            &[(A, B)],
        )
    };
    let want = [
        (DEP, "dep\n"),
        (A, "a\n"),
        // `$SRC` is by path: `inner/` before `tools/`.
        (B, "dep\nc\ndep\nb\n"),
        (C, "dep\nc\n"),
    ];
    same_in_every_order(make, &want).await
}

/// `//mid:b` needs `//mid:s`, whose query meets the cycle. It also needs
/// `//mid:t`, whose query looks at `//side:e`, whose `get` builds `//mid:s`
/// too. The failure of `//mid:s` under the look says nothing about `//side:e`,
/// so `//mid:t` must not keep an answer without `//side:e`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_query_beside_the_one_that_met_the_cycle_keeps_no_short_answer() -> anyhow::Result<()> {
    const S: &str = "//mid:s";
    const T: &str = "//mid:t";
    const E: &str = "//side:e";
    let make = || {
        graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                target(S, &[], &[&query("tree_output(inner)")]),
                target(T, &[], &[&query("//side/... && label(part)")]),
                target(B, &[], &[S, T]),
                target(E, &["part"], &[]),
                generator(C, &[DEP]),
            ],
            &[(A, B), (E, S)],
        )
    };
    let want = [
        (DEP, "dep\n"),
        (S, "dep\nc\ns\n"),
        (T, "e\nt\n"),
        (B, "dep\nc\ns\ne\nt\nb\n"),
    ];
    same_in_every_order(make, &want).await
}

/// `//mid:b` holds a credential whose source needs `//cred:t`: a tool the
/// source runs, or the target that mints the credential. Either the query of
/// `//cred:t` takes `//inner:c`, or `//cred:t` needs `//tools:dep` itself.
///
/// So the cycle passes through what the request keeps of a credential. An error
/// found under a look must not stay there for other work. `//mid:b` has started
/// by then, and its failure for the look must not be the end it reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_through_a_credential_is_kept_for_no_one_else() -> anyhow::Result<()> {
    const T: &str = "//cred:t";
    const TOOL: &str = "heph-e2e-ring-cli";
    // The material is what `$SRC` holds, and a `t`: `depct` with `//inner:c`.
    let material = r#"json="{\"t\":\"$(cat $SRC | tr -d '\n')t\"}""#;
    let sources = [
        (
            format!(r#"heph.auth.exec(["{TOOL}"], fields = {{"t": "t"}}, tools = ["{T}"])"#),
            ("", TOOL),
            r#"printf '#!/bin/sh\nprintf %%s %s\n' "'$json'" > $OUT; chmod +x $OUT"#,
        ),
        (
            format!(r#""{T}""#),
            ("credential", "cred.json"),
            r#"echo "$json" > $OUT_CREDENTIAL"#,
        ),
    ];
    let needs = [
        (query("tree_output(inner)"), "5\nb\n"),
        (DEP.to_owned(), "4\nb\n"),
    ];
    let cases = sources
        .iter()
        .flat_map(|source| needs.iter().map(move |needs| (source, needs)));
    for ((source, (group, file), run), (needs, b)) in cases {
        let make = || {
            let t = Target {
                run: Some(format!("{material}; {run}")),
                out: HashMap::from([((*group).to_owned(), vec![(*file).to_owned()])]),
                cache: Some(Value::Bool(false)),
                ..target(T, &[], &[needs])
            };
            let b = Target {
                run: Some("(echo ${#T}; echo b) > $OUT".into()),
                raw_config: HashMap::from([(
                    "credentials".to_owned(),
                    Value::List(vec![Value::String("//auth:k".into())]),
                )]),
                ..target(B, &[], &[])
            };
            let auth = format!(
                r#"target(name = "k", driver = "auth.credential", sources = [{source}],
       present = {{"env": {{"T": "${{t}}"}}}})
"#
            );
            graph_with(
                vec![target(DEP, &[], &[&wanted()]), b, t, generator(C, &[DEP])],
                &[(A, B)],
                Extra {
                    auth: Some(auth),
                    ..Extra::default()
                },
            )
        };
        let want = [(DEP, "dep\n"), (A, "a\n"), (B, *b), (C, "dep\nc\n")];
        let same = same_in_every_order(make, &want).await;
        same.with_context(|| format!("{source}, {needs}"))?;

        // Every consumer of the events takes the first end for the outcome.
        // There is one end, for the one start. When nothing asks for `//mid:b`
        // after the look, it neither succeeded nor failed.
        for (asked, end) in [(&[DEP][..], End::Neither), (&[DEP, B], End::Ok)] {
            let graph = make()?;
            let (rs, events) = graph.recorded(true);
            for target in asked {
                graph.output(&rs, target).await?;
            }
            drop(rs);
            let seen = scopes_of(B, events).await?;
            assert_eq!(seen, (1, vec![end]), "{asked:?}, {source}, {needs}");
        }
    }
    Ok(())
}

/// How a consumer reads a `ResultEnd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    Ok,
    Failed,
    /// Closes the row, and counts as neither a success nor a failure.
    Neither,
}

/// How often `target` started in a request that is over, and its ends.
async fn scopes_of(target: &str, mut events: Events) -> anyhow::Result<(usize, Vec<End>)> {
    use heph::engine::event::BuildEventKind as Kind;
    let (mut starts, mut ends) = (0, Vec::new());
    let all = async {
        while let Some(event) = events.recv().await {
            match event.kind {
                Kind::ResultStart { addr } if addr == target => starts += 1,
                Kind::ResultEnd {
                    addr,
                    error,
                    cancelled,
                    duplicate,
                    ..
                } if addr.format() == target => ends.push(match (error, cancelled, duplicate) {
                    (None, ..) => End::Ok,
                    (Some(_), true, true) => End::Neither,
                    (Some(_), ..) => End::Failed,
                }),
                _ => {}
            }
        }
    };
    let all = tokio::time::timeout(BOUND, all).await;
    all.context("the request does not end")?;
    Ok((starts, ends))
}

/// `//inner:given_up` is asked for on its own, and waits for `//tools:dep`. The
/// look of `//tools:dep` at `//outer:a` waits for `//inner:given_up`. So that
/// look is given up, and with it the build of `//mid:b` that the `get` of
/// `//outer:a` started.
///
/// That build produced nothing, so it must not end as a success. It ends as
/// [`End::Neither`], or as a later request for `//mid:b` ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_that_is_given_up_does_not_end_as_built() -> anyhow::Result<()> {
    const GIVEN_UP: &str = "//inner:given_up";
    const BETWEEN: &str = "//far:between";
    for fail_fast in MODES {
        for (then, end) in [(None, End::Neither), (Some(B), End::Ok)] {
            let at = format!("fail_fast={fail_fast}, then {then:?}");
            let held = Arc::new(Semaphore::new(0));
            let graph = Arc::new(graph_with(
                vec![
                    target(DEP, &[], &[&wanted()]),
                    target(B, &[], &[&query("tree_output(inner)")]),
                    generator(GIVEN_UP, &[BETWEEN]),
                    target(BETWEEN, &[], &[DEP]),
                ],
                &[(A, B)],
                Extra {
                    held: vec![(addr(BETWEEN), Arc::clone(&held))],
                    ..Extra::default()
                },
            )?);
            let (rs, events) = graph.recorded(fail_fast);
            let start = |target: &'static str| {
                let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
                tokio::spawn(async move { graph.output(&rs, target).await })
            };
            let given_up = start(GIVEN_UP);
            until("//far:between is resolved", || graph.gets(BETWEEN) > 0).await?;
            let dep = start(DEP);
            // The inventory covers the whole process, but no other test has this
            // target.
            let both_wait = || {
                let mut cells = hcore::hmemoizer::inventory().into_iter();
                cells.any(|c| {
                    c.tag == "def"
                        && c.key.contains("\"given_up\"")
                        && c.waiters.is_some_and(|w| w > 1)
                })
            };
            until("//mid:b's query waits on its match", both_wait).await?;
            held.add_permits(1);
            assert_eq!(dep.await??, "dep\n", "{at}");
            assert_eq!(given_up.await??, "dep\nbetween\ngiven_up\n", "{at}");
            if let Some(then) = then {
                let got = graph.output(&rs, then).await?;
                assert_eq!(got, "dep\nbetween\ngiven_up\nb\n", "{at}");
            }
            drop(rs);
            let seen = scopes_of(B, events).await?;
            assert_eq!(seen, (1, vec![end]), "{at}");
        }
    }
    Ok(())
}

/// The walk of a selection, as `heph run` makes it, looks at `//outer:a`,
/// whose `get` builds `//mid:b`, which needs itself. That failure leaves
/// `//outer:a` out of the selection. No target's query is there to report what
/// it leaves out, so the failure itself must be reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_that_fails_for_a_selections_look_is_reported() -> anyhow::Result<()> {
    use futures::TryStreamExt as _;
    for fail_fast in MODES {
        let graph = graph(
            vec![
                target(A, &["wanted"], &[]),
                target(B, &[], &[X]),
                target(X, &[], &[B]),
            ],
            &[(A, B)],
        )?;
        let (rs, events) = graph.recorded(fail_fast);
        let wanted = heph::htmatcher::Matcher::Label("wanted".to_owned());
        let engine = Arc::clone(&graph.ws.engine);
        let selected = engine
            .query(rs, &wanted, heph::engine::Discovery::Complete)
            .try_collect::<Vec<Addr>>();
        let selected = tokio::time::timeout(BOUND, selected).await;
        assert_eq!(selected.context("the walk hung")??, []);
        let seen = scopes_of(B, events).await?;
        assert_eq!(seen, (1, vec![End::Failed]), "fail_fast={fail_fast}");
    }
    Ok(())
}

/// A `get` that receives the cycle that ended the look may hide it. It can
/// answer "not found", so that another provider answers for `//outer:a`. It can
/// go on without the build, or return an error that is only text. None of these
/// is the real answer for `//outer:a`, so the look is made again and nothing of
/// the first look is kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_get_that_goes_on_past_the_cycle_is_asked_again() -> anyhow::Result<()> {
    for (how, fallback) in [
        (OnFailedBuild::NotFound, true),
        (OnFailedBuild::NotFound, false),
        (OnFailedBuild::GoOn, false),
        (OnFailedBuild::Text, false),
    ] {
        let make = || {
            let fallback = fallback.then(|| Target {
                run: Some("echo fallback > $OUT".into()),
                ..target(A, &[], &[])
            });
            let extra = Extra {
                on_failed_build: how,
                last: fallback.into_iter().collect(),
                ..Extra::default()
            };
            ring_with("tree_output(inner)", generator(C, &[DEP]), &[], extra)
        };
        // The second look finds the label that the query asks for.
        for fail_fast in MODES {
            let extra = Extra {
                on_failed_build: how,
                ..Extra::default()
            };
            let c = generator(C, &[DEP]);
            let graph = ring_with("tree_output(inner)", c, &["wanted"], extra)?;
            let dep = graph.output(&graph.state(fail_fast), DEP).await?;
            assert_eq!(dep, "a\ndep\n", "{how:?}, fail_fast={fail_fast}");
        }
        for fail_fast in MODES {
            for order in orders(&RING) {
                // With `//mid:b` first, the cycle leads back to `//mid:b` itself
                // and ends no look. What the `get` makes of it is then kept.
                if order.first().is_some_and(|(first, _)| *first == B) {
                    continue;
                }
                let graph = make()?;
                let rs = graph.state(fail_fast);
                for (target, want) in &order {
                    let at = || format!("{how:?}, fail_fast={fail_fast}, {order:?}: {target}");
                    let got = graph.output(&rs, target).await.with_context(at)?;
                    // The second look skips `//inner:c`, so the output of
                    // `//mid:b` can lack it.
                    assert!(
                        got == *want || (*target == B && got == "b\n"),
                        "{}: {got}",
                        at()
                    );
                }
            }
        }
    }
    Ok(())
}

/// The look at `//outer:a` meets `//inner:c`, which needs a group with two
/// broken deps beside the cycle. The look resolves the whole group to find every
/// cycle. A fail-fast request must still report one broken dep of the group, as
/// it does without the look.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_adds_no_failure_to_a_fail_fast_request() -> anyhow::Result<()> {
    const G: &str = "//far:group";
    let missing = ["//far:missing1", "//far:missing2"];
    for look in [false, true] {
        let group = Target {
            driver: "group".into(),
            run: None,
            out: HashMap::new(),
            ..target(G, &[], &missing)
        };
        let graph = graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                group,
                target(B, &[], &[&query("tree_output(inner)")]),
                generator(C, &[DEP, G]),
            ],
            &[(A, B)],
        )?;
        let rs = graph.state(true);
        if look {
            drop(graph.output(&rs, DEP).await);
        }
        let err = format!("{:#}", graph.output(&rs, G).await.expect_err("broken"));
        let named = missing.iter().filter(|m| err.contains(**m)).count();
        assert_eq!(named, 1, "after a look: {look}: {err}");
    }
    Ok(())
}

const X: &str = "//side:x";
const Y: &str = "//side:y";

/// `//inner:c` leads back through `//tools:dep`, and needs `//side:y` as well,
/// whose `get` builds `x`.
fn ring_and_build(x: Target, more: Vec<Target>, extra: Extra) -> anyhow::Result<Graph> {
    let built = x.addr.clone();
    let mut targets = vec![
        target(DEP, &[], &[&wanted()]),
        target(B, &[], &[&query("tree_output(inner)")]),
        generator(C, &[DEP, Y]),
        target(Y, &[], &[]),
        x,
    ];
    targets.extend(more);
    graph_with(targets, &[(A, B), (Y, &built)], extra)
}

/// How often each target of a request ran.
fn runs(events: &mut Events) -> Vec<String> {
    use heph::engine::event::BuildEventKind as Kind;
    std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|event| match event.kind {
            Kind::ExecuteStart { addr, .. } => Some(addr),
            _ => None,
        })
        .collect()
}

/// A fail-fast request stops at the cycle and never gets to `//side:y`. The
/// look goes on, to find every cycle of `//inner:c`, but it builds nothing for
/// that. So `//side:x`, which fails, is not built for anyone. `//mid:b` is
/// without `//inner:c`, as it is where a cycle ends no look.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_starts_no_build_past_the_cycle() -> anyhow::Result<()> {
    let fails = || Target {
        run: Some("exit 1".into()),
        ..target(X, &[], &[])
    };
    let graph = ring_and_build(fails(), vec![], Extra::default())?;
    let (rs, mut events) = graph.recorded(true);
    assert_eq!(graph.output(&rs, DEP).await?, "dep\n");
    assert_eq!(graph.output(&rs, B).await?, "b\n");
    assert_eq!(rs.failures().len(), 0, "{:?}", rs.failures());
    assert_eq!(runs(&mut events), [B, DEP]);

    let (rs, mut events) = graph.recorded(true);
    graph.output(&rs, DEP).await?;
    assert_eq!(reported_failures(&rs, &mut events), [""; 0]);
    Ok(())
}

/// Under a look, the `get` of `//side:y` is refused its build. Whatever it
/// answers then, it is asked again once `//side:y` is wanted.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_refused_to_a_look_is_kept_for_no_one() -> anyhow::Result<()> {
    for on_failed_build in [
        OnFailedBuild::Fail,
        OnFailedBuild::NotFound,
        OnFailedBuild::GoOn,
        OnFailedBuild::Text,
    ] {
        let extra = Extra {
            on_failed_build,
            ..Extra::default()
        };
        let graph = ring_and_build(target(X, &[], &[]), vec![], extra)?;
        let (rs, mut events) = graph.recorded(true);
        assert_eq!(graph.output(&rs, DEP).await?, "dep\n");
        let ran = runs(&mut events);
        assert!(!ran.contains(&X.to_owned()), "{on_failed_build:?}: {ran:?}");
        assert_eq!(graph.output(&rs, Y).await?, "y\n", "{on_failed_build:?}");
        let ran = runs(&mut events);
        assert!(ran.contains(&X.to_owned()), "{on_failed_build:?}: {ran:?}");
        assert_eq!(rs.failures().len(), 0, "{on_failed_build:?}");
    }
    Ok(())
}

/// A look past the cycle can use a target that is already built, by itself or
/// in a group, because no build has to start. With keep-going the cycle stops
/// nothing, so the target need not be built before.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_uses_what_is_built() -> anyhow::Result<()> {
    const PART: &str = "//far:part";
    let group = || Target {
        driver: "group".into(),
        run: None,
        out: HashMap::new(),
        ..target(X, &[], &[PART])
    };
    for (first, fail_fast) in [(Some(X), true), (None, false)] {
        for (x, more) in [
            (target(X, &[], &[]), vec![]),
            (group(), vec![target(PART, &[], &[])]),
        ] {
            let graph = ring_and_build(x, more, Extra::default())?;
            let (rs, mut events) = graph.recorded(fail_fast);
            for target in first.into_iter().chain([DEP]) {
                graph.output(&rs, target).await?;
            }
            let b = graph.output(&rs, B).await?;
            assert_eq!(b, "y\ndep\nc\nb\n", "{first:?}, fail_fast={fail_fast}");
            assert_eq!(reported_failures(&rs, &mut events), [""; 0]);
        }
    }
    Ok(())
}

/// `//side:x` is being built for other work, and is itself running or still
/// waits for a dep. The look waits for that build, and has the full answer. If
/// the build fails, the look does not report the failure as its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_waits_for_a_build_someone_else_started() -> anyhow::Result<()> {
    waits_for_a_build_of(&OutputMatcher::All).await
}

/// The same, for a build that was asked for other outputs than the look asks
/// for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_waits_for_a_build_someone_else_started_for_other_outputs() -> anyhow::Result<()> {
    waits_for_a_build_of(&OutputMatcher::Exact(vec![String::new()])).await?;
    waits_for_a_build_of(&OutputMatcher::None).await
}

async fn waits_for_a_build_of(outputs: &OutputMatcher) -> anyhow::Result<()> {
    const SLOW: &str = "//far:slow";
    let gates = tempfile::tempdir()?;
    let cases = [(X, true), (SLOW, true), (X, false), (SLOW, false)];
    for (i, (slow, ends_well)) in cases.into_iter().enumerate() {
        let gate = gates.path().join(i.to_string());
        let end = if ends_well {
            "echo slow > $OUT"
        } else {
            "exit 1"
        };
        let waits = |t: Target| Target {
            run: Some(format!(
                "while [ ! -e '{}' ]; do sleep 0.02; done; {end}",
                gate.display()
            )),
            ..t
        };
        let (x, more) = match slow {
            X => (waits(target(X, &[], &[])), vec![]),
            _ => (target(X, &[], &[SLOW]), vec![waits(target(SLOW, &[], &[]))]),
        };
        let graph = Arc::new(ring_and_build(x, more, Extra::default())?);
        let (rs, mut events) = graph.recorded(true);
        let start = |target: &'static str, outputs: &OutputMatcher| {
            let (graph, rs, outputs) = (Arc::clone(&graph), Arc::clone(&rs), outputs.clone());
            tokio::spawn(async move { graph.outputs(&rs, target, outputs).await })
        };
        let x = start(X, outputs);
        let mut ran = Vec::new();
        tokio::time::timeout(BOUND, async {
            while !ran.iter().any(|r| r == slow) {
                ran.extend(runs(&mut events));
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .context("it never ran")?;
        let dep = start(DEP, &OutputMatcher::All);
        // The inventory covers the whole process. A `//side` target of another
        // test can only open the gate early.
        let waited = || {
            let mut cells = hcore::hmemoizer::inventory().into_iter();
            cells.any(|c| {
                c.tag.contains("result")
                    && (c.key.contains("side") || c.key.contains("slow"))
                    && c.waiters.is_some_and(|w| w > 1)
            })
        };
        until("the look waits, or is over", || {
            waited() || dep.is_finished()
        })
        .await?;
        std::fs::write(&gate, "")?;
        let at = format!("{outputs:?}: {slow} is slow, ends_well={ends_well}");
        assert_eq!(dep.await?.with_context(|| at.clone())?, "dep\n", "{at}");
        assert_eq!(x.await?.is_ok(), ends_well, "{at}");
        if ends_well {
            assert_eq!(graph.output(&rs, B).await?, "y\ndep\nc\nb\n", "{at}");
        }
        assert_eq!(rs.failures().len(), usize::from(!ends_well), "{at}");
        ran.extend(runs(&mut events));
        assert_eq!(
            ran.iter().filter(|r| *r == X).count(),
            usize::from(slow == X || ends_well)
        );
    }
    Ok(())
}

/// `//side:waits_back` is being built for other work, and itself waits for
/// `//tools:dep`. The look of `//tools:dep` must not wait for that build,
/// because then neither could end.
#[tokio::test]
async fn a_look_gives_up_on_a_build_that_waits_for_it() -> anyhow::Result<()> {
    // The inventory covers the whole process, but no other test has this target.
    const WAITS_BACK: &str = "//side:waits_back";
    for fail_fast in MODES {
        let held = Arc::new(Semaphore::new(0));
        let extra = Extra {
            held: vec![(addr(B), Arc::clone(&held))],
            ..Extra::default()
        };
        let x = target(WAITS_BACK, &[], &[DEP]);
        let graph = Arc::new(ring_and_build(x, vec![], extra)?);
        let rs = graph.state(fail_fast);
        let start = |target: &'static str| {
            let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
            tokio::spawn(async move { graph.output(&rs, target).await })
        };
        let (built, log) = capture_log(LevelFilter::DEBUG, async {
            let dep = start(DEP);
            until("the look is on its way", || graph.gets(B) > 0).await?;
            let x = start(WAITS_BACK);
            let in_flight = || {
                let mut cells = hcore::hmemoizer::inventory().into_iter();
                cells.any(|c| c.tag == "result" && c.key.contains("waits_back"))
            };
            until("//side:waits_back is being built", in_flight).await?;
            held.add_permits(1);
            anyhow::Ok((dep.await??, x.await??))
        })
        .await;
        let (dep, x) = built?;
        // The log proves that the look gave up because the build waits for it,
        // and not because no build was under way.
        let gave_up = log.contains("a build it takes waits for this query");
        assert!(gave_up, "fail_fast={fail_fast}: {log}");
        assert_eq!(dep, "dep\n", "fail_fast={fail_fast}");
        assert_eq!(x, "dep\nwaits_back\n", "fail_fast={fail_fast}");
    }
    Ok(())
}

/// The query of `//mid:b` lists `//listed`, and that `list` builds `//side:x`,
/// whose query meets the cycle of the look at `//outer:a`. Whatever the `list`
/// does with the failure, nothing of it is left once the look is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_list_that_hides_the_cycle_fails_nothing() -> anyhow::Result<()> {
    for how in [
        OnFailedBuild::Fail,
        OnFailedBuild::GoOn,
        OnFailedBuild::Text,
    ] {
        let make = || {
            graph_with(
                vec![
                    target(DEP, &[], &[&wanted()]),
                    target(B, &[], &[&query("//listed/... && label(part)")]),
                    target(X, &[], &[&query("tree_output(inner)")]),
                    generator(C, &[DEP]),
                ],
                &[(A, B)],
                Extra {
                    last: vec![target("//listed:p", &["part"], &[])],
                    last_list_builds: Some(("listed", X, how)),
                    ..Extra::default()
                },
            )
        };
        let want = [(DEP, "dep\n"), (A, "a\n"), (B, "p\nb\n"), (C, "dep\nc\n")];
        let same = same_in_every_order(make, &want).await;
        same.with_context(|| format!("{how:?}"))?;
    }
    Ok(())
}

/// A known limitation: in these graphs, the answers still depend on which target
/// comes first. Everything builds, whichever target that is. The known short
/// answers are:
/// - in the first graph, `//mid:b` is without `//inner:c`, unless `//mid:b` or
///   `//outer:a` comes first;
/// - in the second graph, `//mid:b` is without `//inner:c` if `//inner:c` or
///   `//mid:m` comes first;
/// - in the second graph, `//mid:m` is without `//last:e` if `//tools:dep` comes
///   first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cycles_that_are_still_skipped_fail_nothing() -> anyhow::Result<()> {
    // `//inner:c` leads back through a build of its own.
    let both_build = || {
        graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                target(B, &[], &[&query("//inner/... && label(part)")]),
                target(C, &["part"], &[]),
                target("//inner:d", &[], &[DEP]),
            ],
            &[(A, B), (C, "//inner:d")],
        )
    };
    builds_whoever_is_first(both_build, &[DEP, A, B, C, "//inner:d"]).await?;
    // The cycle goes through three looks.
    let nested = || {
        graph(
            vec![
                target(DEP, &[], &[&wanted()]),
                target(B, &[], &[&query("//inner/... && label(part)")]),
                target(C, &["part"], &[]),
                target("//mid:m", &[], &[&query("tree_output(last)")]),
                generator("//last:e", &[DEP]),
            ],
            &[(A, B), (C, "//mid:m")],
        )
    };
    builds_whoever_is_first(nested, &[DEP, A, B, C, "//mid:m"]).await?;
    // The outer query takes `//outer:a` by its address and looks only to see
    // whether it is a family.
    for fail_fast in MODES {
        let graph = graph(
            vec![
                target(DEP, &[], &[&query("//outer/...")]),
                target(B, &[], &[&query("tree_output(inner)")]),
                generator(C, &[DEP]),
            ],
            &[(A, B)],
        )?;
        let dep = graph.output(&graph.state(fail_fast), DEP).await?;
        assert_eq!(dep, "a\ndep\n");
    }
    Ok(())
}

async fn builds_whoever_is_first(
    make: impl Fn() -> anyhow::Result<Graph>,
    targets: &[&str],
) -> anyhow::Result<()> {
    for fail_fast in MODES {
        for first in 0..targets.len() {
            let mut order = targets.to_vec();
            order.rotate_left(first);
            let graph = make()?;
            let (rs, mut events) = graph.recorded(fail_fast);
            for target in &order {
                let built = graph.output(&rs, target).await;
                built.with_context(|| format!("fail_fast={fail_fast}, {order:?}"))?;
            }
            let reported = reported_failures(&rs, &mut events);
            anyhow::ensure!(
                reported.is_empty(),
                "fail_fast={fail_fast}, {order:?}: {reported:?}"
            );
        }
    }
    Ok(())
}

/// `//mid:b` is built on its own while `//inner:late`, which its query takes,
/// still waits for `//tools:dep`. Each chain then waits on the other. The look
/// of `//tools:dep` at `//outer:a` must be the one that is given up, so that
/// `//mid:b` gets the full answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_build_started_while_its_match_is_being_resolved_gets_the_full_answer()
-> anyhow::Result<()> {
    const LATE: &str = "//inner:late";
    for fail_fast in MODES {
        let held = Arc::new(Semaphore::new(0));
        let graph = graph_with(
            vec![
                target(DEP, &[], &[&wanted()]),
                target(B, &[], &[&query("tree_output(inner)")]),
                generator(LATE, &[DEP]),
            ],
            &[(A, B)],
            Extra {
                held: vec![(addr(DEP), Arc::clone(&held))],
                ..Extra::default()
            },
        )?;
        let graph = Arc::new(graph);
        let rs = graph.state(fail_fast);
        let start = |target: &'static str| {
            let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
            tokio::spawn(async move { graph.output(&rs, target).await })
        };
        let late = start(LATE);
        until("//tools:dep is resolved", || graph.gets(DEP) > 0).await?;
        let b = start(B);
        // The inventory covers the whole process, but no other test has this
        // target.
        let both_wait = || {
            let mut cells = hcore::hmemoizer::inventory().into_iter();
            cells.any(|c| {
                c.tag == "def" && c.key.contains("\"late\"") && c.waiters.is_some_and(|w| w > 1)
            })
        };
        until("//mid:b's query waits on its match", both_wait).await?;
        held.add_permits(1);
        assert_eq!(b.await??, "dep\nlate\nb\n", "fail_fast={fail_fast}");
        assert_eq!(late.await??, "dep\nlate\n", "fail_fast={fail_fast}");
        assert_eq!(graph.output(&rs, DEP).await?, "dep\n");
        assert_eq!(graph.output(&rs, A).await?, "a\n");
    }
    Ok(())
}

/// Every target of the cycle is asked for at once, in rounds. Each ends with
/// what it has when it is asked for alone. Nothing runs twice, however often it
/// is resolved.
///
/// The test covers only the interleavings that happen to occur. Of two looks in
/// one wait cycle, the one at the smallest address is given up, even if its
/// candidate is wanted. So another graph can still get a short answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_met_from_everywhere_at_once() -> anyhow::Result<()> {
    for round in 0..25 {
        for fail_fast in MODES {
            let graph = ring("tree_output(inner)", generator(C, &[DEP]))?;
            let (rs, mut events) = graph.recorded(fail_fast);
            let built = futures::future::join_all(RING.map(|(target, want)| {
                let (graph, rs) = (&graph, &rs);
                async move { (target, want, graph.output(rs, target).await) }
            }));
            for (target, want, got) in built.await {
                let got = got.with_context(|| format!("round {round}, fail_fast={fail_fast}"))?;
                assert_eq!(got, want, "{target}, round {round}, fail_fast={fail_fast}");
            }
            let reported = reported_failures(&rs, &mut events);
            assert!(
                reported.is_empty(),
                "round {round}, fail_fast={fail_fast}: {reported:?}"
            );
        }
    }
    Ok(())
}

const PX: &str = "//px:x";
const PY: &str = "//py:y";
const P: &str = "//one:p";
const Q: &str = "//two:q";

/// The `get`s of `//px:x` and `//py:y` build each other, and each waits for
/// its semaphore first. The query of `//one:p` looks at `//px:x`, and that of
/// `//two:q` looks at `//py:y`. `last` holds the targets of a provider that is
/// asked after every other.
fn two_gets(last: Vec<Target>) -> anyhow::Result<(Arc<Graph>, [Arc<Semaphore>; 2])> {
    two_gets_with(Extra {
        last,
        ..Extra::default()
    })
}

fn two_gets_with(extra: Extra) -> anyhow::Result<(Arc<Graph>, [Arc<Semaphore>; 2])> {
    let held = [PX, PY].map(|_| Arc::new(Semaphore::new(0)));
    let extra = Extra {
        held: std::iter::zip([PX, PY].map(addr), held.clone()).collect(),
        ..extra
    };
    let targets = vec![
        target(PX, &["part"], &[]),
        target(PY, &["part"], &[]),
        target(P, &[], &[&query("//px/... && label(part)")]),
        target(Q, &[], &[&query("//py/... && label(part)")]),
    ];
    let graph = graph_with(targets, &[(PX, PY), (PY, PX)], extra)?;
    Ok((Arc::new(graph), held))
}

/// Builds `first`, which reaches the `get` of `//px:x`, and `second`, which
/// reaches the `get` of `//py:y`. Each `get` has begun before either goes on, so
/// neither can end without the other.
async fn meet(
    graph: &Arc<Graph>,
    rs: &Arc<RequestState>,
    held: &[Arc<Semaphore>; 2],
    [first, second]: [&'static str; 2],
    x_first: bool,
) -> anyhow::Result<[anyhow::Result<String>; 2]> {
    let start = |target: &'static str| {
        let (graph, rs) = (Arc::clone(graph), Arc::clone(rs));
        tokio::spawn(async move { graph.output(&rs, target).await })
    };
    let first = start(first);
    until("the get of //px:x began", || graph.gets(PX) > 0).await?;
    let second = start(second);
    until("the get of //py:y began", || graph.gets(PY) > 0).await?;
    release(held, x_first).await?;
    Ok([first.await?, second.await?])
}

/// Lets both `get`s, which have begun, go on. The second one goes on once the
/// first waits for what the second resolves, so the second closes the cycle.
async fn release([x, y]: &[Arc<Semaphore>; 2], x_first: bool) -> anyhow::Result<()> {
    let (one, other, waited_for) = if x_first {
        (x, y, "\"y\"")
    } else {
        (y, x, "\"x\"")
    };
    // Until then, each is computed for one waiter. The inventory covers the
    // whole process, so another test can only end the wait early.
    let joined = || {
        let mut cells = hcore::hmemoizer::inventory().into_iter();
        cells.any(|c| {
            ["spec", "def"].contains(&c.tag)
                && c.key.contains(waited_for)
                && c.waiters.is_some_and(|w| w > 1)
        })
    };
    one.add_permits(1);
    until("the first get waits on the other", joined).await?;
    other.add_permits(1);
    Ok(())
}

fn is_cycle(got: anyhow::Result<String>) -> anyhow::Result<()> {
    match got {
        Ok(wrote) => anyhow::bail!("wrote {wrote:?}"),
        Err(e) if format!("{e:#}").contains("cyclic dependency") => Ok(()),
        Err(e) => Err(e),
    }
}

/// Two queries enter one cycle at once, at two places. The looks are not in the
/// cycle, only the targets they look at. A target found under a look leaves no
/// edge that would show the cycle to the other query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_looks_that_come_into_one_cycle_end() -> anyhow::Result<()> {
    for fail_fast in MODES {
        for x_first in [true, false] {
            let at = format!("fail_fast={fail_fast}, x_first={x_first}");
            let (graph, held) = two_gets(vec![])?;
            let rs = graph.state(fail_fast);
            let [p, q] = meet(&graph, &rs, &held, [P, Q], x_first).await?;
            assert_eq!(p.with_context(|| at.clone())?, "p\n", "{at}");
            assert_eq!(q.with_context(|| at.clone())?, "q\n", "{at}");
            for target in [PX, PY] {
                is_cycle(graph.output(&rs, target).await).with_context(|| at.clone())?;
            }
        }
    }
    Ok(())
}

/// As above, but one of the two targets is built on its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_look_and_a_build_that_come_into_one_cycle_end() -> anyhow::Result<()> {
    for fail_fast in MODES {
        for x_first in [true, false] {
            let at = format!("fail_fast={fail_fast}, x_first={x_first}");
            let (graph, held) = two_gets(vec![])?;
            let rs = graph.state(fail_fast);
            let [x, q] = meet(&graph, &rs, &held, [PX, Q], x_first).await?;
            is_cycle(x).with_context(|| at.clone())?;
            assert_eq!(q.with_context(|| at.clone())?, "q\n", "{at}");
        }
    }
    Ok(())
}

/// As above, but the walk of a selection makes the look. That walk is not a
/// memoized computation.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_selection_and_a_build_that_come_into_one_cycle_end() -> anyhow::Result<()> {
    use futures::TryStreamExt as _;
    for fail_fast in MODES {
        for x_first in [true, false] {
            let at = format!("fail_fast={fail_fast}, x_first={x_first}");
            let (graph, held) = two_gets(vec![])?;
            let rs = graph.state(fail_fast);
            let (g, r) = (Arc::clone(&graph), Arc::clone(&rs));
            let x = tokio::spawn(async move { g.output(&r, PX).await });
            until("the get of //px:x began", || graph.gets(PX) > 0).await?;
            let engine = Arc::clone(&graph.ws.engine);
            let selected = tokio::spawn(async move {
                let part = heph::htmatcher::Matcher::And(vec![
                    heph::htmatcher::Matcher::PackagePrefix("py".into()),
                    heph::htmatcher::Matcher::Label("part".to_owned()),
                ]);
                let selected = engine
                    .query(rs, &part, heph::engine::Discovery::Complete)
                    .try_collect::<Vec<Addr>>();
                tokio::time::timeout(BOUND, selected).await
            });
            until("the get of //py:y began", || graph.gets(PY) > 0).await?;
            release(&held, x_first).await?;
            is_cycle(x.await?).with_context(|| at.clone())?;
            let selected = selected.await?.context("the walk hung")?;
            assert_eq!(selected.with_context(|| at.clone())?, [], "{at}");
        }
    }
    Ok(())
}

/// Another provider has `//px:x` as well, and needs nothing for it. Both targets
/// build, whichever comes first, as each does when it is asked for alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn who_comes_first_into_a_cycle_does_not_decide_who_gets_round_it() -> anyhow::Result<()> {
    let x_last = || vec![target(PX, &["part"], &[])];
    for fail_fast in MODES {
        // `//px:x` is not built on its own here. The `get` of `//py:y` would
        // then meet `//px:x` as its own ancestor. The request keeps a cycle met
        // by a build as the target's answer, unlike a cycle met by a look. The
        // next work that asks for `//py:y` would get that cycle, or its query
        // would leave `//py:y` out. That happens even when one build starts
        // after the other has ended.
        for ask in [[P, Q], [P, PY]] {
            let mut alone = Vec::new();
            for target in ask {
                let (graph, held) = two_gets(x_last())?;
                held.iter().for_each(|h| h.add_permits(1));
                let got = graph.output(&graph.state(fail_fast), target).await;
                alone.push(got.map_err(|e| format!("{e:#}")).ok());
            }
            for x_first in [true, false] {
                let (graph, held) = two_gets(x_last())?;
                let rs = graph.state(fail_fast);
                let got = meet(&graph, &rs, &held, ask, x_first).await?;
                let got = got.map(|g| g.map_err(|e| println!("{e:#}")).ok());
                let at = format!("fail_fast={fail_fast}, x_first={x_first}, {ask:?}");
                assert_eq!(got.as_slice(), alone, "{at}");
            }
        }
    }
    Ok(())
}

/// The target `at` as it is answered without the cycle: it writes `wrote`.
fn instead(at: &str, wrote: &str) -> Target {
    Target {
        run: Some(format!("echo {wrote} > $OUT")),
        out: HashMap::from([(String::new(), vec![format!("{wrote}.txt")])]),
        ..target(at, &["part"], &[])
    }
}

/// Fails unless the spec, the definition and the output of `target` all give the
/// same one of `answers` in the request of `rs`, or all fail.
async fn has_one_answer(
    graph: &Graph,
    rs: &Arc<RequestState>,
    target: &str,
    answers: [&str; 2],
) -> anyhow::Result<()> {
    let (engine, at) = (&graph.ws.engine, addr(target));
    let spec = Arc::clone(engine).get_spec(Arc::clone(rs), &at).await;
    let def = Arc::clone(engine).get_def(Arc::clone(rs), &at).await;
    let output = graph.output(rs, target).await;
    let (Ok(spec), Ok(def), Ok(output)) = (&spec, &def, &output) else {
        let fails = [spec.is_err(), def.is_err(), output.is_err()];
        anyhow::ensure!(fails == [true; 3], "{target}: only some fail: {fails:?}");
        return Ok(());
    };
    let paths = def.target_def.outputs.iter().flat_map(|o| &o.paths);
    let paths: Vec<_> = paths.map(|p| &p.content).collect();
    let says = [
        ("spec", format!("{:?}", spec.spec.config)),
        ("def", format!("{paths:?}")),
        ("output", output.replace('\n', ".txt")),
    ];
    let which = says.map(|(what, said)| {
        let one = answers.iter().find(|a| said.contains(&format!("{a}.txt")));
        (what, one)
    });
    let [(_, first), ..] = which;
    let same = first.is_some() && which.iter().all(|(_, a)| *a == first);
    anyhow::ensure!(same, "{target}: {which:?}");
    Ok(())
}

/// `//px:x` and `//py:y` can each be answered without the other, but the answer
/// then differs. Whichever answer an address gets, the whole request has that
/// one. The result is also what the two builds give when one is over before the
/// other starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_address_has_one_answer_in_a_request() -> anyhow::Result<()> {
    let both = || [(PX, instead("//px:x", "x2")), (PY, instead("//py:y", "y2"))];
    let make = |variant: &str| {
        two_gets_with(match variant {
            // Another provider has them too.
            "both" => Extra {
                last: both().into_iter().map(|(_, t)| t).collect(),
                ..Extra::default()
            },
            "x" => Extra {
                last: vec![instead(PX, "x2")],
                ..Extra::default()
            },
            // Their own provider answers without the failed build.
            _ => Extra {
                on_failed_build: OnFailedBuild::GoOn,
                without_build: both()
                    .map(|(at, t)| {
                        let addr = format!("{at}-without");
                        (at, Target { addr, ..t })
                    })
                    .into(),
                ..Extra::default()
            },
        })
    };
    let mut wrong = Vec::new();
    for fail_fast in MODES {
        for variant in ["both", "x", "goes on"] {
            for ask in [[P, Q], [P, PY], [PX, Q]] {
                let at = format!("fail_fast={fail_fast}, {variant}, {ask:?}");
                let mut in_turn = Vec::new();
                for order in [[0, 1], [1, 0]] {
                    let (graph, held) = make(variant)?;
                    held.iter().for_each(|h| h.add_permits(1));
                    let rs = graph.state(fail_fast);
                    let mut got = [const { None }; 2];
                    for i in order {
                        let (Some(target), Some(got)) = (ask.get(i), got.get_mut(i)) else {
                            anyhow::bail!("two targets");
                        };
                        *got = graph.output(&rs, target).await.ok();
                    }
                    in_turn.push(got);
                }
                for x_first in [true, false] {
                    let (graph, held) = make(variant)?;
                    let rs = graph.state(fail_fast);
                    let got = meet(&graph, &rs, &held, ask, x_first).await?;
                    let got = got.map(Result::ok);
                    let at = format!("{at}, x_first={x_first}");
                    if !in_turn.contains(&got) {
                        wrong.push(format!("{at}: {got:?}, in turn {in_turn:?}"));
                    }
                    for (target, answers) in [(PX, ["x", "x2"]), (PY, ["y", "y2"])] {
                        if let Err(e) = has_one_answer(&graph, &rs, target, answers).await {
                            wrong.push(format!("{at}: {e:#}"));
                        }
                    }
                }
            }
        }
    }
    anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// The `get` of `//pt:t` builds `//pk:k`, whose first provider builds `//px:x`,
/// which needs `//pt:t`. Another provider has `//pk:k` as well. A query looks at
/// `//px:x` while `//pt:t` is being built. That build meets a cycle at `//px:x`
/// and avoids it through the other provider. The look, the build and `//px:x`
/// then have the answers of one of the two sequential orders, never a mix.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_a_build_gets_round_is_the_same_for_a_look_under_way() -> anyhow::Result<()> {
    const T: &str = "//pt:t";
    const K: &str = "//pk:k";
    let make = |held: &Arc<Semaphore>| {
        let targets = vec![
            target(T, &[], &[]),
            target(K, &[], &[]),
            target(PX, &["part"], &[T]),
            target(P, &[], &[&query("//px/... && label(part)")]),
        ];
        let extra = Extra {
            held: vec![(addr(K), Arc::clone(held))],
            last: vec![target(K, &[], &[])],
            ..Extra::default()
        };
        graph_with(targets, &[(T, K), (K, PX)], extra).map(Arc::new)
    };
    for fail_fast in MODES {
        let mut in_turn = Vec::new();
        for order in [[T, P, PX], [P, T, PX]] {
            let graph = make(&Arc::new(Semaphore::new(100)))?;
            let rs = graph.state(fail_fast);
            let mut got = std::collections::BTreeMap::new();
            for target in order {
                got.insert(target, graph.output(&rs, target).await.ok());
            }
            in_turn.push(got);
        }
        let held = Arc::new(Semaphore::new(0));
        let graph = make(&held)?;
        let rs = graph.state(fail_fast);
        let start = |target: &'static str| {
            let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
            tokio::spawn(async move { graph.output(&rs, target).await })
        };
        let t = start(T);
        until("the get of //pk:k began", || graph.gets(K) > 0).await?;
        let p = start(P);
        until("the look waits for //pt:t", || {
            let mut cells = hcore::hmemoizer::inventory().into_iter();
            cells.any(|c| {
                ["spec", "def"].contains(&c.tag)
                    && c.key.contains("\"t\"")
                    && c.waiters.is_some_and(|w| w > 1)
            })
        })
        .await?;
        held.add_permits(100);
        let mut got = std::collections::BTreeMap::from([(T, t.await?.ok()), (P, p.await?.ok())]);
        got.insert(PX, graph.output(&rs, PX).await.ok());
        println!("fail_fast={fail_fast}: {got:?}, in turn {in_turn:?}");
        assert!(
            in_turn.contains(&got),
            "fail_fast={fail_fast}: {got:?}, in turn {in_turn:?}"
        );
    }
    Ok(())
}

/// This graph has no query. The `get`s of `//px:x` and `//py:y` share a memo
/// cell of their provider, which builds `//ps:s`, whose `get` builds `//px:x`.
/// Work that joins such a cell records no dependency, so the dependency graph
/// does not show the cycle.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_through_a_providers_own_cell_ends_with_no_query() -> anyhow::Result<()> {
    const S: &str = "//ps:s";
    for fail_fast in MODES {
        for ask in [PX, PY, S] {
            let extra = Extra {
                shared_build: Some((vec![addr(PX), addr(PY)], addr(S))),
                ..Extra::default()
            };
            let targets = [PX, PY, S].map(|t| target(t, &[], &[])).into();
            let graph = graph_with(targets, &[(S, PX)], extra)?;
            let got = graph.output(&graph.state(fail_fast), ask).await;
            is_cycle(got).with_context(|| format!("{ask}, fail_fast={fail_fast}"))?;
        }
    }
    Ok(())
}

/// As above, but another provider has `//px:x` as well. The first provider
/// leaves the target to that one, also for a cycle it meets in its own memo
/// cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_through_a_providers_own_cell_is_left_to_the_next_provider() -> anyhow::Result<()> {
    const S: &str = "//ps:s";
    for fail_fast in MODES {
        for (ask, want) in [(PX, "x2\n"), (PY, "y\n"), (S, "s\n")] {
            let extra = Extra {
                shared_build: Some((vec![addr(PX), addr(PY)], addr(S))),
                last: vec![instead(PX, "x2")],
                ..Extra::default()
            };
            let targets = [PX, PY, S].map(|t| target(t, &[], &[])).into();
            let graph = graph_with(targets, &[(S, PX)], extra)?;
            let at = format!("{ask}, fail_fast={fail_fast}");
            let got = graph.output(&graph.state(fail_fast), ask).await;
            assert_eq!(got.with_context(|| at.clone())?, want, "{at}");
        }
    }
    Ok(())
}

/// The target that mints a credential runs on a task of its own, once for all
/// targets that use the credential at that time. Nothing records the waits of
/// that task. So a cycle back to the credential must be met before the task
/// starts: when a dep of that target (`//cred:d`) is staged, or when something
/// is built to resolve that dep.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_that_needs_itself_ends_for_all_who_use_it() -> anyhow::Result<()> {
    const D: &str = "//cred:d";
    const V: &str = "//cred:v";
    const U: &str = "//one:u";
    const W: &str = "//two:w";
    const L: &str = "//look:l";
    const G: &str = "//gen:g";
    let uses = |at: &str| Target {
        raw_config: HashMap::from([(
            "credentials".to_owned(),
            Value::List(vec![Value::String("//auth:k".into())]),
        )]),
        ..target(at, &[], &[])
    };
    let uses_only = |credential: &str| {
        let of = Value::List(vec![Value::String(credential.to_owned())]);
        ("credentials".to_owned(), of)
    };
    // `ring` says what uses the credential `//auth:k`, and so closes the cycle:
    // - `none`: nothing does;
    // - `run`: `//cred:d` itself;
    // - `get`: the target that the `get` of `//cred:d` builds;
    // - `own`: the target that mints the credential;
    // - `two`: the target that mints another credential, which `//cred:d` uses.
    let make = |ring: &str, held: &Arc<Semaphore>| {
        let mint = |at: &str, config: Vec<(String, Value)>| Target {
            run: Some(r#"echo '{"t":"x"}' > $OUT_CREDENTIAL"#.into()),
            out: HashMap::from([("credential".to_owned(), vec!["cred.json".to_owned()])]),
            cache: Some(Value::Bool(false)),
            raw_config: HashMap::from_iter(config),
            ..target(at, &[], &[])
        };
        let mut config = vec![("runtime_deps".to_owned(), Value::String(D.to_owned()))];
        if ring == "own" {
            config.push(uses_only("//auth:k"));
        }
        let mint_k = mint("//cred:p", config);
        let mint_j = mint("//cred:q", vec![uses_only("//auth:k")]);
        let d = match ring {
            "run" => uses(D),
            "two" => Target {
                raw_config: HashMap::from([uses_only("//auth:j")]),
                ..target(D, &[], &[])
            },
            _ => target(D, &[], &[]),
        };
        let v = if ring == "get" {
            uses(V)
        } else {
            target(V, &[], &[])
        };
        let targets = vec![
            mint_k,
            mint_j,
            d,
            v,
            uses(U),
            uses(W),
            target(G, &["part"], &[]),
            target(L, &[], &[&query("//gen/... && label(part)")]),
        ];
        let extra = Extra {
            auth: Some(
                r#"target(name = "k", driver = "auth.credential", sources = ["//cred:p"],
       present = {"env": {"T": "${t}"}})
target(name = "j", driver = "auth.credential", sources = ["//cred:q"],
       present = {"env": {"J": "${t}"}})
"#
                .to_owned(),
            ),
            held: vec![(addr(D), Arc::clone(held))],
            ..Extra::default()
        };
        // The query of `//look:l` looks at `//gen:g`, whose `get` builds
        // `//two:w`.
        graph_with(targets, &[(G, W), (D, V)], extra).map(Arc::new)
    };
    for fail_fast in MODES {
        for ring in ["none", "run", "get", "own", "two"] {
            for ask in [[U, W], [U, L], [L, W]] {
                let at = format!("fail_fast={fail_fast}, {ring}, {ask:?}");
                let mut alone = Vec::new();
                for target in ask {
                    let graph = make(ring, &Arc::new(Semaphore::new(1)))?;
                    let got = graph.output(&graph.state(fail_fast), target).await;
                    alone.push(got.map_err(|e| format!("{e:#}")));
                }
                let held = Arc::new(Semaphore::new(0));
                let graph = make(ring, &held)?;
                let rs = graph.state(fail_fast);
                let started = ask.map(|target| {
                    let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
                    tokio::spawn(async move { graph.output(&rs, target).await })
                });
                // Both have begun, and neither has got past the credential.
                until("//cred:d is resolved", || graph.gets(D) > 0).await?;
                for user in ask.map(|t| if t == L { W } else { t }) {
                    until("both use it", || graph.gets(user) > 0).await?;
                }
                held.add_permits(1);
                for ((target, one), alone) in ask.into_iter().zip(started).zip(alone) {
                    let got = one.await?.map_err(|e| format!("{e:#}"));
                    if let Err(e) = &got {
                        assert!(!e.contains("hung"), "{at}, {target}: {e}");
                    }
                    assert_eq!(got.ok(), alone.ok(), "{at}, {target}");
                }
            }
        }
    }
    Ok(())
}

/// Four `get`s each build the three others. Each target is looked at by a query
/// and built as well, all at once. Everything ends. No target is resolved more
/// than twice for each look or build that reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn gets_that_all_build_each_other_end_and_resolve_little() -> anyhow::Result<()> {
    const GETS: [&str; 4] = ["//px:x", "//py:y", "//pz:z", "//pw:w"];
    const ASKS: [&str; 4] = ["//q:x", "//q:y", "//q:z", "//q:w"];
    let builds: Vec<_> = GETS
        .iter()
        .flat_map(|a| GETS.iter().filter(move |b| *b != a).map(move |b| (*a, *b)))
        .collect();
    let mut most = 0;
    for round in 0..25 {
        for fail_fast in MODES {
            let mut targets: Vec<_> = GETS.iter().map(|t| target(t, &["part"], &[])).collect();
            for (ask, of) in std::iter::zip(ASKS, GETS) {
                let package = of.split(':').next().expect("a package");
                let looks = query(&format!("{package}/... && label(part)"));
                targets.push(target(ask, &[], &[&looks]));
            }
            // A `get` goes on to the next build when one fails.
            let held = Arc::new(Semaphore::new(0));
            let extra = Extra {
                on_failed_build: OnFailedBuild::GoOn,
                held: GETS.map(|t| (addr(t), Arc::clone(&held))).to_vec(),
                ..Extra::default()
            };
            let graph = Arc::new(graph_with(targets, &builds, extra)?);
            let rs = graph.state(fail_fast);
            let start = |t: &&'static str| {
                let (graph, rs, t) = (Arc::clone(&graph), Arc::clone(&rs), *t);
                (t, tokio::spawn(async move { graph.output(&rs, t).await }))
            };
            // The queries start first, because builds alone refuse each cycle
            // at once.
            let mut started: Vec<_> = ASKS.iter().map(start).collect();
            until("each get began", || GETS.iter().all(|t| graph.gets(t) > 0)).await?;
            started.extend(GETS.iter().map(start));
            held.add_permits(GETS.len());
            for (target, got) in started {
                let hung = got.await?.is_err_and(|e| format!("{e:#}").contains("hung"));
                assert!(!hung, "{target}, round {round}, fail_fast={fail_fast}");
            }
            most = most.max(GETS.iter().map(|t| graph.gets(t)).max().unwrap_or(0));
        }
    }
    println!("resolved at most {most} times");
    // Four looks, plus one for the work that no look leads to.
    assert!(most <= 2 * (ASKS.len() + 1), "resolved {most} times");
    Ok(())
}

/// `n` `get`s form a circle, and each builds a target whose query looks at the
/// next. A query met by a second computation of a `get` makes a look of its own.
/// Under that look, the next `get` can be computed once more. Everything ends,
/// and no `get` is asked more than twice for each look that reaches it.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn queries_met_by_gets_in_a_circle_end_and_resolve_little() -> anyhow::Result<()> {
    for n in 3..=6 {
        let gets: Vec<_> = (0..n).map(|i| format!("//p{i}:t{i}")).collect();
        let asks: Vec<_> = (0..n).map(|i| format!("//q:q{i}")).collect();
        // `//q:q<i>` looks at `//p<i>:t<i>`, whose `get` builds the next `get`'s
        // target and then the target that looks at it.
        let next = |of: &[String], i: usize| of.get((i + 1) % n).cloned().unwrap_or_default();
        let builds: Vec<_> = (0..n)
            .flat_map(|i| [next(&gets, i), next(&asks, i)].map(|b| (gets.get(i), b)))
            .collect();
        let builds: Vec<_> = builds
            .iter()
            .filter_map(|(get, b)| Some((get.as_ref()?.as_str(), b.as_str())))
            .collect();
        let mut most = 0;
        for round in 0..15 {
            for fail_fast in MODES {
                let mut targets: Vec<_> = gets.iter().map(|t| target(t, &["part"], &[])).collect();
                for (i, ask) in asks.iter().enumerate() {
                    let looks = query(&format!("//p{i}/... && label(part)"));
                    targets.push(target(ask, &[], &[&looks]));
                }
                let held = Arc::new(Semaphore::new(0));
                // A `get` goes on to the next build when one fails.
                let extra = Extra {
                    on_failed_build: OnFailedBuild::GoOn,
                    held: gets.iter().map(|t| (addr(t), Arc::clone(&held))).collect(),
                    ..Extra::default()
                };
                let graph = Arc::new(graph_with(targets, &builds, extra)?);
                let rs = graph.state(fail_fast);
                let start = |t: &String| {
                    let (graph, rs, t) = (Arc::clone(&graph), Arc::clone(&rs), t.clone());
                    tokio::spawn(async move { (graph.output(&rs, &t).await, t) })
                };
                // The queries start first, because builds alone refuse each
                // cycle at once.
                let mut started: Vec<_> = asks.iter().map(start).collect();
                until("each get began", || gets.iter().all(|t| graph.gets(t) > 0)).await?;
                started.extend(gets.iter().map(start));
                held.add_permits(gets.len());
                for got in started {
                    let (got, target) = got.await?;
                    let hung = got.is_err_and(|e| format!("{e:#}").contains("hung"));
                    assert!(
                        !hung,
                        "{target}, n={n}, round {round}, fail_fast={fail_fast}"
                    );
                }
                most = most.max(gets.iter().map(|t| graph.gets(t)).max().unwrap_or(0));
            }
        }
        println!("{n} gets: resolved at most {most} times");
        // A maximum of one would mean that no second computation met a query.
        assert!(
            (2..=2 * (n + 1)).contains(&most),
            "{n} gets: resolved {most} times"
        );
    }
    Ok(())
}

/// `//px:x` hashes `//py:y`, which has `//px:x` as a runtime input only. The
/// `get` of a candidate builds `//px:x`. A wait for an input that no definition
/// waits for is refused as well when it closes a cycle. Asking for all targets
/// at once gives the same answers as asking for them in turn, in some order.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_cycle_through_a_hashed_and_a_runtime_input_is_as_when_asked_in_turn()
-> anyhow::Result<()> {
    const PC: &str = "//pc:c";
    const ASKS: [&str; 4] = [P, Q, PX, PY];
    let make = |held: &Arc<Semaphore>| {
        let with = |at, how: &str, dep: &str| Target {
            raw_config: HashMap::from([(how.to_owned(), Value::String(dep.to_owned()))]),
            ..target(at, &["part"], &[])
        };
        let targets = vec![
            with(PX, "hash_deps", PY),
            with(PY, "runtime_deps", PX),
            target(PC, &["part"], &[]),
            target(P, &[], &[&query("//pc/... && label(part)")]),
            target(Q, &[], &[&query("//py/... && label(part)")]),
        ];
        let extra = Extra {
            held: [PX, PY, PC].map(|t| (addr(t), Arc::clone(held))).to_vec(),
            ..Extra::default()
        };
        graph_with(targets, &[(PC, PX)], extra).map(Arc::new)
    };
    for fail_fast in MODES {
        let mut in_turn = std::collections::BTreeSet::new();
        for order in orders(&ASKS) {
            let graph = make(&Arc::new(Semaphore::new(100)))?;
            let rs = graph.state(fail_fast);
            let mut got = std::collections::BTreeMap::new();
            for target in order {
                got.insert(target, graph.output(&rs, target).await.ok());
            }
            in_turn.insert(got);
        }
        println!("fail_fast={fail_fast}, in turn: {in_turn:?}");
        for round in 0..40 {
            let held = Arc::new(Semaphore::new(0));
            let graph = make(&held)?;
            let rs = graph.state(fail_fast);
            let started = ASKS.map(|t| {
                let (graph, rs) = (Arc::clone(&graph), Arc::clone(&rs));
                (t, tokio::spawn(async move { graph.output(&rs, t).await }))
            });
            until("each get began", || {
                [PX, PY, PC].iter().all(|t| graph.gets(t) > 0)
            })
            .await?;
            held.add_permits(100);
            let mut got = std::collections::BTreeMap::new();
            for (target, task) in started {
                got.insert(target, task.await?.ok());
            }
            assert!(
                in_turn.contains(&got),
                "fail_fast={fail_fast}, round {round}: {got:?}, in turn {in_turn:?}"
            );
        }
    }
    Ok(())
}

/// The warnings about queries that skip a target, from building `targets` one
/// after the other in one request. Each target has to build.
async fn said(graph: &Graph, fail_fast: bool, targets: &[&str]) -> anyhow::Result<Vec<String>> {
    use tracing_subscriber::layer::SubscriberExt as _;
    let warnings = crate::group_selection::Warnings::default();
    {
        // Two live dispatchers, as in `group_selection_narrowing_warns`.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let _guard = hcore::blocking::set_default(
            &tracing_subscriber::registry().with(warnings.clone()).into(),
        );
        let rs = graph.state(fail_fast);
        for target in targets {
            let built = graph.output(&rs, target).await;
            built.with_context(|| format!("fail_fast={fail_fast}, {targets:?}"))?;
        }
    }
    let warnings = warnings.0.lock().expect("lock");
    let messages = warnings.iter().filter_map(|w| w.get("message"));
    Ok(messages
        .filter(|m| m.contains(": query `"))
        .cloned()
        .collect())
}

const ADVICE: &str = ". If unintended, break the cycle; to silence this, exclude the target in \
                      the query";

/// The same warning is given once, whichever target comes first. It names the
/// target that asks, the target it does not get, and the cycle. The exception is
/// `//outer:a` first: a query under its `get` does not list the targets of its
/// provider, so the query never looks at `//outer:a`.
#[tokio::test]
async fn a_skipped_candidate_is_reported_in_every_order() -> anyhow::Result<()> {
    let line = format!(
        "//tools:dep: query `//outer/... && label(wanted)` skips //outer:a, which would create a \
         dependency cycle: {DEP} → {A} → {B} → {C} → {DEP}{ADVICE}"
    );
    for fail_fast in MODES {
        for order in orders(&[DEP, A, B, C]) {
            if order.first() == Some(&A) {
                continue;
            }
            let graph = ring("tree_output(inner)", generator(C, &[DEP]))?;
            let said = said(&graph, fail_fast, &order).await?;
            assert_eq!(said, [line.as_str()], "{order:?}, fail_fast={fail_fast}");
        }
    }
    Ok(())
}

/// The advice in the warning works: a query that excludes the target gives no
/// warning, and has the same answer.
#[tokio::test]
async fn excluding_a_skipped_candidate_silences_the_line() -> anyhow::Result<()> {
    let line = format!(
        "//tools:dep: query `tree_output(inner)` skips //inner:c, which would create a dependency \
         cycle: {DEP} → {C} → {DEP}{ADVICE}"
    );
    for fail_fast in MODES {
        for order in [[DEP, C], [C, DEP]] {
            for (expr, line) in [
                ("tree_output(inner)", Some(line.as_str())),
                ("tree_output(inner) && !//inner:c", None),
            ] {
                let targets = vec![
                    target(DEP, &[], &[&query(expr)]),
                    generator(C, &[DEP]),
                    generator("//inner:other", &[]),
                ];
                let graph = graph(targets, &[])?;
                let rs = graph.state(fail_fast);
                assert_eq!(graph.output(&rs, DEP).await?, "other\ndep\n", "{expr}");
                let said = said(&graph, fail_fast, &order).await?;
                let at = format!("{expr}, {order:?}, fail_fast={fail_fast}");
                assert_eq!(said, Vec::from_iter(line), "{at}");
            }
        }
    }
    // Here the `get` of the candidate leads back, so the query skips it when it
    // looks at the candidate's spec.
    for order in [[DEP, B], [B, DEP]] {
        let excluding = query("//outer/... && label(wanted) && !//outer:a");
        let graph = graph(
            vec![
                target(DEP, &[], &[&excluding]),
                target(B, &[], &[&query("tree_output(inner)")]),
                generator(C, &[DEP]),
            ],
            &[(A, B)],
        )?;
        assert_eq!(said(&graph, true, &order).await?, [""; 0], "{order:?}");
        let rs = graph.state(true);
        assert_eq!(graph.output(&rs, B).await?, "dep\nc\nb\n");
    }
    Ok(())
}

/// Two candidates of one query make one line. They are sorted by name, not in
/// the order their providers list them.
#[tokio::test]
async fn skipped_candidates_of_one_query_share_a_line() -> anyhow::Result<()> {
    for own in [["//own:x", "//own:y"], ["//own:y", "//own:x"]] {
        let graph = graph(
            vec![
                target(DEP, &[], &[&query("//own/... && label(wanted)")]),
                target(B, &[], &[DEP]),
                target(own[0], &["wanted"], &[]),
                target(own[1], &["wanted"], &[]),
            ],
            &[("//own:x", B), ("//own:y", B)],
        )?;
        assert_eq!(
            said(&graph, true, &[DEP]).await?,
            [
                "//tools:dep: query `//own/... && label(wanted)` skips 2 targets that would \
                 create dependency cycles: //own:x, //own:y. First cycle: //tools:dep → //own:x → \
                 //mid:b → //tools:dep. If unintended, break the cycles; to silence this, exclude \
                 the targets in the query"
            ]
        );
    }
    Ok(())
}

/// Two queries of one target ask the same of different providers, and skip
/// different targets. Each query has exactly one line, whichever target comes
/// first.
#[tokio::test]
async fn queries_of_different_providers_have_a_line_each() -> anyhow::Result<()> {
    const EXPR: &str = "//own/... && label(wanted)";
    let without = format!(r#"//@heph/query:q@exclude_provider=own1,expr="{EXPR}""#);
    for fail_fast in MODES {
        for order in [[DEP, B], [B, DEP]] {
            let graph = graph(
                vec![
                    target(DEP, &[], &[&query(EXPR), &without]),
                    target(B, &[], &[DEP]),
                    target("//own:x", &["wanted"], &[]),
                    target("//own:y", &["wanted"], &[]),
                ],
                &[("//own:x", B), ("//own:y", B)],
            )?;
            let mut said = said(&graph, fail_fast, &order).await?;
            said.sort();
            let at = format!("fail_fast={fail_fast}, {order:?}: {said:?}");
            assert_eq!(said.len(), 2, "{at}");
            assert!(said[0].contains("skips //own:y, which"), "{at}");
            assert!(said[1].contains("skips 2 targets"), "{at}");
        }
    }
    Ok(())
}

/// There is no warning about a candidate known not to match, about a target that
/// its own query selects, or where there is no cycle.
#[tokio::test]
async fn nothing_else_is_reported() -> anyhow::Result<()> {
    for fail_fast in MODES {
        // `//inner:c` leads back, and writes where no query asks.
        let rejected = || {
            graph(
                vec![
                    target(B, &[], &[&query("tree_output(inner/x)")]),
                    generator(C, &[B]),
                    generator(D, &[]),
                ],
                &[],
            )
        };
        let itself = graph(vec![target(B, &["part"], &[&query("label(part)")])], &[])?;
        for (graph, targets) in [
            (rejected()?, [B, C]),
            (rejected()?, [C, B]),
            (itself, [B, A]),
        ] {
            let said = said(&graph, fail_fast, &targets).await?;
            assert!(
                said.is_empty(),
                "fail_fast={fail_fast}, {targets:?}: {said:?}"
            );
        }
    }
    Ok(())
}

/// splitmix64: the same graphs for the same seed, everywhere.
struct Rand(u64);

impl Rand {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % n as u64) as usize
    }
    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

/// A small graph. The deps that a target declares never lead back to it, but the
/// queries and the `get`s that build may lead anywhere.
struct Random {
    targets: Vec<Target>,
    builds: Vec<(String, String)>,
    /// All but the groups.
    asked: Vec<String>,
}

fn random(seed: u64) -> Random {
    let mut r = Rand(seed);
    let n = 4 + r.below(3);
    let at = |i: usize| match i {
        0 => A.to_owned(),
        i => format!("//p{i}:t{i}"),
    };
    let mut targets = Vec::new();
    let mut builds = Vec::new();
    let mut asked = Vec::new();
    for i in 0..n {
        let mut deps = Vec::new();
        for j in 1..i {
            if r.chance(35) {
                deps.push(at(j));
            }
        }
        for _ in 0..r.below(3) {
            let of = r.below(n);
            let package = if of == 0 {
                "outer".to_owned()
            } else {
                format!("p{of}")
            };
            deps.push(query(&match r.below(5) {
                0 | 1 => format!("tree_output({package})"),
                2 | 3 => format!("//{package}/... && label(part)"),
                _ => format!("//{package}/..."),
            }));
        }
        let deps: Vec<&str> = deps.iter().map(String::as_str).collect();
        let labels: &[&str] = if r.chance(50) { &["part"] } else { &[] };
        let build = r.chance(if i == 0 { 90 } else { 25 });
        let mut target = match r.chance(50) {
            true => generator(&at(i), &deps),
            false => target(&at(i), &[], &deps),
        };
        target.labels = labels.iter().map(|l| (*l).to_owned()).collect();
        if i > 0 && !deps.is_empty() && r.chance(12) {
            target.driver = "group".into();
            target.run = None;
            target.out = HashMap::new();
            target.codegen = None;
        } else {
            asked.push(at(i));
        }
        if build && builds.len() < 4 {
            let of = r.below(n);
            if of != i {
                builds.push((at(i), at(of)));
            }
        }
        targets.push(target);
    }
    Random {
        targets,
        builds,
        asked,
    }
}

/// What `rs` gets for `target`, in short: what it wrote, or how it failed.
async fn answer(graph: &Graph, rs: &Arc<RequestState>, target: &str) -> String {
    // A graph has six targets that run `echo`.
    let mut built = Box::pin(graph.output(rs, target));
    let built = match tokio::time::timeout(BOUND / 6, built.as_mut()).await {
        Err(_) if std::env::var_os("HEPH_SEED").is_some() => {
            for cell in hcore::hmemoizer::inventory() {
                println!("stuck: {cell:?}");
            }
            Err(())
        }
        built => built.map_err(drop),
    };
    match built.unwrap_or_else(|_| Err(anyhow::anyhow!("hung"))) {
        Ok(wrote) => wrote.trim_end().replace('\n', ","),
        Err(e) => {
            let e = format!("{e:#}");
            if std::env::var_os("HEPH_SEED").is_some() {
                println!("{target}: {e}");
            }
            let kind = ["hung", "cyclic dependency"]
                .into_iter()
                .find(|k| e.contains(k));
            format!("!{}", kind.unwrap_or(e.as_str()).replace(['\n', '\t'], " "))
        }
    }
}

/// Names a target that ran more than once in the request of `rs`.
fn twice(seed: u64, rs: &RequestState, events: &mut Events) {
    for said in reported_failures(rs, events) {
        if said.starts_with("ran more than once") {
            println!("seed {seed}: {said}");
        }
    }
}

/// An instrument, not a test. It writes the answers over random graphs, for a
/// fixed list of seeds, to `HEPH_ANSWERS`, to compare them with those of another
/// build. It makes `HEPH_SEEDS` graphs (2000 by default). Each is asked for its
/// targets in 6 orders, and all at once, in both [`MODES`].
///
/// It asserts nothing. A graph with a build that hung is only named, because a
/// graph full of cycles can hang. "Load harnesses" in `.claude/testing.md` says
/// how to use it.
#[tokio::test(flavor = "multi_thread", worker_threads = 12)]
#[ignore = "an instrument, see its docs"]
async fn answers_over_random_graphs() -> anyhow::Result<()> {
    use futures::StreamExt as _;
    let seeds = std::env::var("HEPH_SEEDS").ok();
    let seeds: u64 = seeds.map_or(Ok(2000), |s| s.parse())?;
    let mut seeds = 0..seeds;
    if let Ok(one) = std::env::var("HEPH_SEED") {
        let one = one.parse()?;
        seeds = one..one + 1;
        let graph = random(one);
        for t in &graph.targets {
            let deps = t.deps.values().flatten();
            let deps: Vec<_> = deps
                .map(|d| d.split_once("expr=").map_or(&**d, |(_, e)| e))
                .collect();
            println!(
                "{} {} {:?} tree={} <- {deps:?}",
                t.addr,
                t.driver,
                t.labels,
                t.codegen.is_some()
            );
        }
        println!("builds: {:?}", graph.builds);
    }
    // A hung build can still write to its workspace after the workspace is
    // removed. So one parent directory holds all workspaces, and its removal at
    // the end removes what was written late.
    let dir = hcore::fsutil::tempdir()?;
    let under = dir.path();
    let runs = seeds.map(|seed| async move {
        let mut lines = Vec::new();
        let made = random(seed);
        let builds: Vec<_> = made.builds.iter().map(|(a, b)| (&**a, &**b)).collect();
        let graph = || {
            let extra = Extra {
                under: Some(under.to_owned()),
                ..Extra::default()
            };
            graph_with(random(seed).targets, &builds, extra)
        };
        for fail_fast in MODES {
            for round in 0..6 {
                let mut order = made.asked.clone();
                let mut r = Rand(seed ^ (round as u64) << 32);
                for i in (1..order.len()).rev() {
                    order.swap(i, r.below(i + 1));
                }
                order.rotate_left(round % made.asked.len());
                let graph = graph()?;
                let (rs, mut events) = graph.recorded(fail_fast);
                for target in &order {
                    let got = answer(&graph, &rs, target).await;
                    let hung = got == "!hung";
                    let order = order.join(" ");
                    lines.push(format!("{seed}\t{fail_fast}\t{order}\t{target}\t{got}\n"));
                    if hung {
                        graph.ws.engine.cancel_all_requests();
                        break;
                    }
                }
                twice(seed, &rs, &mut events);
            }
            let graph = graph()?;
            let (rs, mut events) = graph.recorded(fail_fast);
            let all = made.asked.iter().map(|t| answer(&graph, &rs, t));
            let all = futures::future::join_all(all).await;
            twice(seed, &rs, &mut events);
            graph.ws.engine.cancel_all_requests();
            for (target, got) in made.asked.iter().zip(all) {
                lines.push(format!("{seed}\t{fail_fast}\tat once\t{target}\t{got}\n"));
            }
        }
        anyhow::Ok(lines.concat())
    });
    let mut runs = futures::stream::iter(runs).buffered(12);
    let mut out = String::new();
    while let Some(lines) = runs.next().await {
        let lines = lines?;
        for line in lines.lines().filter(|l| l.ends_with("\t!hung")) {
            println!("hung: {}", line.replace('\t', " | "));
        }
        out.push_str(&lines);
    }
    if let Ok(path) = std::env::var("HEPH_ANSWERS") {
        std::fs::write(path, &out)?;
    }
    Ok(())
}
