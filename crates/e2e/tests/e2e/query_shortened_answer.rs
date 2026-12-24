//! What a query answers does not go by which target of the graph is built
//! first, nor by targets the query has no use for.
//!
//! A query resolves a candidate its listing does not decide, only to look at
//! it. It decides on the candidate's spec, then on its own definition, and
//! follows its deps only once it is known to match.
//!
//! In these graphs each target writes its name after what its deps wrote, so
//! a build's output says which candidates its query took.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;
use crate::query_wait_cycle::addr;
use anyhow::Context as _;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::request_state::RequestState;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::Addr;
use heph::pluginexec;
use heph::pluginstatictarget::Target;
use hplugin::driver::sandbox::{Env, EnvValue};
use htestkit::Workspace;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BOUND: Duration = Duration::from_secs(60);

const DEP: &str = "//tools:dep";
const A: &str = "//outer:a";
const B: &str = "//mid:b";
const C: &str = "//inner:c";
const D: &str = "//inner/x:d";

/// Fail-fast, and keep-going (what the CLI does unless told otherwise).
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

/// A [`target`] that writes its output into the tree: `tree_output(<its
/// package>)` matches it, which only its definition says.
fn generator(at: &str, deps: &[&str]) -> Target {
    Target {
        codegen: Some("copy".into()),
        ..target(at, &[], deps)
    }
}

/// The bash driver, recording each target it parses. Given its deps'
/// `transitive`, a target of `retracts` declares no output after all.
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
    /// Of every target but `//outer:a`.
    gets: Arc<GetLog>,
    parses: Arc<Mutex<Vec<Addr>>>,
}

impl Graph {
    fn state(&self, fail_fast: bool) -> Arc<RequestState> {
        self.ws.engine.new_state_with_fail_fast(fail_fast)
    }

    /// Builds `target` and returns what it wrote.
    async fn output(&self, rs: &Arc<RequestState>, target: &str) -> anyhow::Result<String> {
        let (at, options) = (addr(target), ResultOptions::default());
        let build = Arc::clone(&self.ws.engine).result_addr(
            Arc::clone(rs),
            &at,
            OutputMatcher::All,
            &options,
        );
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

/// `//outer:a` and `targets`. `builds`: the `get` of `.0` builds `.1` first.
/// `//outer:a` has a provider of its own: a query under a `get` does not list
/// the targets of that `get`'s provider.
fn graph(targets: Vec<Target>, builds: &[(&str, &str)]) -> anyhow::Result<Graph> {
    graph_with(targets, builds, None)
}

fn graph_with(
    targets: Vec<Target>,
    builds: &[(&str, &str)],
    retracts: Option<&str>,
) -> anyhow::Result<Graph> {
    // Every provider is asked for every target, but only the one that has it
    // builds first.
    let provider = |name: &'static str, targets: Vec<Target>| {
        let has = |a: &str| targets.iter().any(|t| t.addr == a);
        let faults = Faults {
            name: Some(name),
            builds: builds
                .iter()
                .filter(|(a, _)| has(a))
                .map(|(a, b)| (addr(a), addr(b)))
                .collect(),
            facts_unknown: true,
            ..Faults::default()
        };
        FaultProvider::new(targets, faults)
    };
    let outer = provider("outer", vec![target(A, &[], &[])])?;
    let rest = provider("rest", targets)?;
    let gets = rest.gets();
    let parses = Arc::<Mutex<Vec<Addr>>>::default();
    let driver = Bash {
        bash: pluginexec::Driver::new_bash().with_host_path(),
        parses: Arc::clone(&parses),
        retracts: retracts.map(addr),
    };
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(outer))
        .with_provider(move |_| Box::new(rest))
        .with_managed_driver(Box::new(driver))
        .build()?;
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
/// Every target must write what `want` says; a failure lists each order in
/// which one did not.
async fn same_in_every_order(
    make: impl Fn() -> anyhow::Result<Graph>,
    want: &[(&str, &str)],
) -> anyhow::Result<()> {
    let mut wrong = Vec::new();
    for fail_fast in MODES {
        for order in orders(want) {
            let graph = make()?;
            let rs = graph.state(fail_fast);
            for (target, want) in &order {
                let got = match graph.output(&rs, target).await {
                    Ok(got) if got == *want => continue,
                    Ok(got) => format!("wrote {got:?}, not {want:?}"),
                    Err(e) => format!("failed: {e:#}"),
                };
                let order: Vec<_> = order.iter().map(|(t, _)| *t).collect();
                wrong.push(format!(
                    "fail_fast={fail_fast}, {}: {target} {got}",
                    order.join(" then ")
                ));
            }
        }
    }
    anyhow::ensure!(wrong.is_empty(), "{}", wrong.join("\n"));
    Ok(())
}

/// `//inner:c` leads back to the query that looks at `//outer:a`, and writes
/// where the query of `//mid:b` does not ask: that it leads back is nothing
/// to that query, which has all there is.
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

/// A candidate the query does not take is no dep, so what is wrong with its
/// deps is not the query's failure. It still is the candidate's.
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
        let err = format!("{:#}", err.expect_err("a dep of its dep is missing"));
        assert!(err.contains("//far:missing"), "{err}");
    }
    Ok(())
}

/// A candidate whose own definition cannot be read could be a match: the
/// query fails, whatever the candidate would have written.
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
        let err = format!("{:#}", err.expect_err("//inner:c does not parse"));
        assert!(err.contains(C) && err.contains("no such mode"), "{err}");
    }
    Ok(())
}

/// Nothing a rejected candidate needs is resolved to reject it.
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

/// Deciding on a candidate's definition, taking it and building it is one
/// parse, and so is building one that was rejected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_is_parsed_once() -> anyhow::Result<()> {
    for fail_fast in MODES {
        let graph = rejected("//far:dep")?;
        let rs = graph.state(fail_fast);
        for target in [B, C, D] {
            graph.output(&rs, target).await?;
        }
        assert_eq!((graph.parses(C), graph.parses(D)), (1, 1));
    }
    Ok(())
}

/// A driver may change a target's outputs once it has the `transitive` of its
/// deps. A match by what it parsed is not one if that is gone then.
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
        Some(D),
    )?;
    let b = graph.output(&graph.state(true), B).await?;
    assert_eq!(b, "dep\ne\nb\n");
    Ok(())
}

/// `//mid:b`'s query looks at `//inner:c`, whose `get` builds `//inner:d`,
/// which needs `//tools:dep`, whose query looks at `//outer:a`, whose `get`
/// comes back to `//mid:b`. That last look is no dependency, so `//mid:b`
/// gets `//inner:c`.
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
/// dep. That it was found under a look changes nothing: it is found once.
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
