//! A `label()` query resolves each candidate only to look at it. When that
//! candidate is already being resolved by other work of the same request,
//! which in turn needs the query, neither can finish on its own: the query
//! drops the candidate, as it does when it meets the cycle by itself.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;
use anyhow::Context as _;
use heph::engine::approval::{ApprovalHandler, ApprovalRequest};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::request_state::RequestState;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htvalue::Value;
use heph::pluginstatictarget::Target;
use htestkit::Workspace;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::sync::Semaphore;

const BOUND: Duration = Duration::from_secs(60);

pub(crate) fn addr(a: &str) -> Addr {
    parse_addr(a).expect("addr")
}

/// `//gen:a`'s `get` builds `//gen:b`, which needs `//gen:d`, which needs
/// `//tools:dep`, whose label query lists `//gen:a` without its labels and so
/// resolves it. `get` of `//gen:d` waits for `d_held`.
fn workspace(d_held: &Arc<Semaphore>) -> anyhow::Result<(Workspace, Arc<GetLog>)> {
    workspace_with(target("b", &["//gen:d"]), vec![], faults(d_held))
}

fn faults(d_held: &Arc<Semaphore>) -> Faults {
    Faults {
        builds: vec![(addr("//gen:a"), addr("//gen:b"))],
        held_get: vec![(addr("//gen:d"), Arc::clone(d_held))],
        facts_unknown: true,
        ..Faults::default()
    }
}

fn target(name: &str, deps: &[&str]) -> Target {
    Target {
        addr: format!("//gen:{name}"),
        driver: "bash".into(),
        run: Some(format!("echo {name} > $OUT")),
        out: HashMap::from([(String::new(), vec![format!("{name}.txt")])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_owned()).collect(),
        )]),
        ..Default::default()
    }
}

const QUERY: &str = "//@heph/query:q@expr=label(wanted),exclude_provider=__none__";

/// The graph of [`workspace`] with this `//gen:b`, `more` targets and these
/// faults. `//gen:a` has the label the query asks for.
fn workspace_with(
    b: Target,
    more: Vec<Target>,
    faults: Faults,
) -> anyhow::Result<(Workspace, Arc<GetLog>)> {
    let a = Target {
        labels: vec!["wanted".into()],
        ..target("a", &[])
    };
    let mut targets = vec![a, b, target("d", &["//tools:dep"])];
    targets.extend(more);
    let provider = FaultProvider::new(targets, faults)?;
    let gets = provider.gets();
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .build()?;
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "dep", driver = "bash", out = "dep.txt",
    run = "(echo matched:; cat $SRC /dev/null) > $OUT", deps = ["{QUERY}"])
"#
        ),
    );
    Ok((ws, gets))
}

fn start(
    ws: &Workspace,
    rs: &Arc<RequestState>,
    target: &'static str,
) -> tokio::task::JoinHandle<anyhow::Result<()>> {
    let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
    tokio::spawn(async move {
        tokio::time::timeout(
            BOUND,
            engine.result_addr(
                rs,
                &addr(target),
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .with_context(|| format!("{target} hung"))?
        .with_context(|| format!("building {target}"))
        .map(drop)
    })
}

pub(crate) async fn until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(BOUND, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .with_context(|| format!("never happened: {what}"))
}

/// `//gen:a` is being resolved when the query of `//tools:dep` looks at it,
/// and that resolution then needs `//tools:dep`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_candidate_whose_resolution_needs_the_query_is_dropped() -> anyhow::Result<()> {
    let d_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace(&d_held)?;
    both_build(&ws, &gets, &d_held).await
}

/// The other way round: the query resolves `//gen:a`, which meets the cycle,
/// and `//gen:a` is then built in its own right. The cycle was the query's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_first_resolved_by_a_query_it_leads_to_still_builds() -> anyhow::Result<()> {
    let (ws, _gets) = workspace(&Arc::new(Semaphore::new(1)))?;
    let rs = ws.engine.new_state();
    start(&ws, &rs, "//tools:dep").await??;
    start(&ws, &rs, "//gen:a").await??;
    Ok(())
}

/// As above, with `//gen:a` asked for while the query is still resolving it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_a_query_is_resolving_still_builds() -> anyhow::Result<()> {
    let d_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace(&d_held)?;
    let rs = ws.engine.new_state();
    let dep = start(&ws, &rs, "//tools:dep");
    until("the query's look at //gen:a is held", || {
        gets.addrs().contains(&addr("//gen:d"))
    })
    .await?;
    let a = start(&ws, &rs, "//gen:a");
    d_held.add_permits(1);
    dep.await??;
    a.await??;
    Ok(())
}

/// Build `//gen:a` up to the held `//gen:d`, then `//tools:dep` up to its
/// query's look, then let go: both must finish.
async fn both_build(ws: &Workspace, gets: &GetLog, d_held: &Semaphore) -> anyhow::Result<()> {
    let rs = ws.engine.new_state();
    let a = start(ws, &rs, "//gen:a");
    until("//gen:a's build is held", || {
        gets.addrs().contains(&addr("//gen:d"))
    })
    .await?;
    let dep = start(ws, &rs, "//tools:dep");
    until("the query looks at //gen:a", || rs.speculative_live() > 0).await?;
    d_held.add_permits(1);
    a.await??;
    dep.await??;
    Ok(())
}

/// `//gen:a`'s `get` calls the executor from a task that inherits nothing:
/// its wait is still `//gen:a`'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_provider_that_calls_back_from_its_own_task_is_seen_waiting() -> anyhow::Result<()> {
    let d_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace_with(
        target("b", &["//gen:d"]),
        vec![],
        Faults {
            builds_on_own_task: true,
            ..faults(&d_held)
        },
    )?;
    both_build(&ws, &gets, &d_held).await
}

/// `//gen:a` and `//gen:a2` share a memo cell of the provider's, which waits
/// for `//gen:b` through the executor of the first. That wait is the cell's:
/// it holds up `//gen:a2` as well.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_in_a_providers_own_cell_is_seen_by_all_who_share_it() -> anyhow::Result<()> {
    let d_held = Arc::new(Semaphore::new(0));
    let (ws, gets) = workspace_with(
        target("b", &["//gen:d"]),
        vec![target("a2", &[])],
        Faults {
            builds: vec![],
            shared_build: Some((vec![addr("//gen:a"), addr("//gen:a2")], addr("//gen:b"))),
            ..faults(&d_held)
        },
    )?;
    let rs = ws.engine.new_state();
    let a = start(&ws, &rs, "//gen:a");
    until("the shared cell's build is held", || {
        gets.addrs().contains(&addr("//gen:d"))
    })
    .await?;
    let a2 = start(&ws, &rs, "//gen:a2");
    until("//gen:a2 joins the cell", || {
        gets.addrs().contains(&addr("//gen:a2"))
    })
    .await?;
    let dep = start(&ws, &rs, "//tools:dep");
    until("the query looks at //gen:a", || rs.speculative_live() > 0).await?;
    d_held.add_permits(1);
    a.await??;
    a2.await??;
    dep.await??;
    Ok(())
}

/// The cycle is only met when `//gen:b` runs: `//gen:c`, which needs
/// `//gen:d`, is staged for it and not part of its key. The query's failed
/// attempt at building `//gen:b` is not the answer for `//gen:a`, and the two
/// attempts ran it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cycle_a_query_meets_when_running_a_target_is_not_kept() -> anyhow::Result<()> {
    let ran = tempfile::NamedTempFile::new()?;
    let b = Target {
        run: Some(format!(
            "echo ran >> '{}'; echo ok > $OUT",
            ran.path().display()
        )),
        raw_config: HashMap::from([(
            "runtime_deps".to_owned(),
            Value::String("//gen:c".to_owned()),
        )]),
        ..target("b", &[])
    };
    let c = target("c", &["//gen:d"]);
    let (ws, _gets) = workspace_with(b, vec![c], faults(&Arc::new(Semaphore::new(1))))?;
    let rs = ws.engine.new_state();
    start(&ws, &rs, "//tools:dep").await??;
    start(&ws, &rs, "//gen:a").await??;
    assert_eq!(std::fs::read_to_string(ran.path())?, "ran\n");
    Ok(())
}

#[derive(Default)]
struct CountsPrompts(AtomicUsize);

#[async_trait::async_trait]
impl ApprovalHandler for CountsPrompts {
    async fn request_approval(
        &self,
        _req: ApprovalRequest,
        _ctoken: &hcore::hasync::StdCancellationToken,
    ) -> anyhow::Result<bool> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(true)
    }
}

/// As above with a target that needs an approval: the query's look meets the
/// cycle before it asks, since it could never run the target, and the attempt
/// that runs it asks once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_run_again_after_a_querys_cycle_asks_for_approval_once() -> anyhow::Result<()> {
    let (ws, _gets) = workspace_with(
        target("b", &[]),
        vec![target("c", &["//gen:d"])],
        Faults {
            builds: vec![(addr("//gen:a"), addr("//gated:b"))],
            ..faults(&Arc::new(Semaphore::new(1)))
        },
    )?;
    ws.write_build_file(
        "gated",
        r#"target(name = "b", driver = "bash", run = "echo b > $OUT", out = "b.txt",
    runtime_deps = "//gen:c", approval = {"required": True})
"#,
    );
    let prompts = Arc::new(CountsPrompts::default());
    let rs = ws.engine.new_state_full(
        true,
        None,
        hcore::pending::Pending::new_counter(),
        heph::engine::Engine::DEFAULT_LOG_TAIL_LINES,
        Some(prompts.clone()),
    );
    start(&ws, &rs, "//tools:dep").await??;
    assert_eq!(
        prompts.0.load(Ordering::SeqCst),
        0,
        "the query's look asked about a target it cannot run"
    );
    start(&ws, &rs, "//gen:a").await??;
    assert_eq!(prompts.0.load(Ordering::SeqCst), 1);
    Ok(())
}

/// What the query matches, whichever comes first: `//early:m`, which is being
/// built when the query looks at it, or first resolved by it. `//gen:a` has
/// the label too, and is the one candidate that leads back to the query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_candidate_in_the_cycle_is_missing_from_the_matches() -> anyhow::Result<()> {
    for query_first in [false, true] {
        let (d_held, m_held) = (Arc::new(Semaphore::new(0)), Arc::new(Semaphore::new(0)));
        let mut faults = faults(&d_held);
        faults
            .held_get
            .push((addr("//early:m"), Arc::clone(&m_held)));
        let m = Target {
            addr: "//early:m".into(),
            labels: vec!["wanted".into()],
            ..target("m", &[])
        };
        let (ws, gets) = workspace_with(target("b", &["//gen:d"]), vec![m], faults)?;
        let rs = ws.engine.new_state();
        let reached = |a: &'static str| {
            let gets = Arc::clone(&gets);
            until(a, move || gets.addrs().contains(&addr(a)))
        };
        let tasks = if query_first {
            let dep = start(&ws, &rs, "//tools:dep");
            reached("//early:m").await?;
            let m = start(&ws, &rs, "//early:m");
            m_held.add_permits(1);
            // The query's look at `//gen:a` got this far.
            reached("//gen:d").await?;
            [dep, m, start(&ws, &rs, "//gen:a")]
        } else {
            let a = start(&ws, &rs, "//gen:a");
            reached("//gen:d").await?;
            let m = start(&ws, &rs, "//early:m");
            reached("//early:m").await?;
            let dep = start(&ws, &rs, "//tools:dep");
            until("the query looks", || rs.speculative_live() > 0).await?;
            m_held.add_permits(1);
            [a, m, dep]
        };
        d_held.add_permits(1);
        for task in tasks {
            task.await??;
        }
        // Every target writes its name, and `//tools:dep` what it was given.
        let dep = Arc::clone(&ws.engine)
            .result_addr(
                rs,
                &addr("//tools:dep"),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        assert_eq!(
            common::artifact_string(&dep),
            "matched:\nm\n",
            "query first: {query_first}"
        );
    }
    Ok(())
}
