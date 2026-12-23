//! A `label()` query resolves each candidate only to look at it. When that
//! candidate is already being resolved by other work of the same request,
//! which in turn needs the query, neither can finish on its own: the query
//! drops the candidate, as it does when it meets the cycle by itself.

use crate::common;
use anyhow::Context as _;
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::request_state::RequestState;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::pluginstatictarget::Target;
use htestkit::Workspace;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

const BOUND: Duration = Duration::from_secs(60);

fn addr(a: &str) -> Addr {
    parse_addr(a).expect("addr")
}

/// `//gen:a`'s `get` builds `//gen:b`, which needs `//gen:d`, which needs
/// `//tools:dep`, whose label query lists `//gen:a` without its labels and so
/// resolves it. `get` of `//gen:d` waits for `d_held`.
fn workspace(d_held: &Arc<Semaphore>) -> anyhow::Result<(Workspace, Arc<GetLog>)> {
    let target = |name: &str, dep: Option<&str>| Target {
        addr: format!("//gen:{name}"),
        driver: "bash".into(),
        run: Some("echo ok > $OUT".into()),
        out: HashMap::from([(String::new(), vec![format!("{name}.txt")])]),
        deps: HashMap::from([(String::new(), dep.into_iter().map(str::to_owned).collect())]),
        ..Default::default()
    };
    let provider = FaultProvider::new(
        vec![
            target("a", None),
            target("b", Some("//gen:d")),
            target("d", Some("//tools:dep")),
        ],
        Faults {
            builds: vec![(addr("//gen:a"), addr("//gen:b"))],
            held_get: vec![(addr("//gen:d"), Arc::clone(d_held))],
            facts_unknown: true,
            ..Faults::default()
        },
    )?;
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
        r#"target(name = "dep", driver = "bash", run = "echo dep > $OUT", out = "dep.txt",
    deps = ["//@heph/query:q@expr=label(nothing-has-it),exclude_provider=__none__"])
"#,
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

async fn until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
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
    let rs = ws.engine.new_state();
    let a = start(&ws, &rs, "//gen:a");
    until("//gen:a's build is held", || {
        gets.addrs().contains(&addr("//gen:d"))
    })
    .await?;
    let dep = start(&ws, &rs, "//tools:dep");
    until("the query looks at //gen:a", || rs.speculative_live() > 0).await?;
    d_held.add_permits(1);
    a.await??;
    dep.await??;
    Ok(())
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
