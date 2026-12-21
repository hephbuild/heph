#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! engine-retry I1: nothing about retry reaches a hash or a driver.
//!
//! - `spec_retry_is_unhashed`: a target's `retry` (and exec's
//!   `retry_on_log`) leaves its `hashin` unchanged, for a target of every
//!   in-process driver the engine registers, over the fixtures of
//!   `decl_site_hashin` (a registered driver with no fixture fails both).
//! - `retry_not_visible_to_in_process_drivers`: the spec an in-process
//!   driver's `parse` gets carries no `retry`; the engine keeps it beside the
//!   spec (`EngineTargetSpec::retry`) and still retries by it.
//! - `retry_edit_keeps_cache_hit`: editing only `retry`, or only
//!   `retry_on_log`, in a BUILD file still hits the cache.
//!
//! A cdylib driver is not run here: the engine is built with every plugin
//! in-process. Over the ABI the host leaves `retry` out of the
//! `ParseRequest` it sends, which `plugin-abi`'s
//! `convert::parse_request_has_no_retry` covers.

use crate::common::{build_engine_with_remote, run_drain_events};
use crate::decl_site_hashin::{BASE, CONFIG, engine as full_engine, fixture, pkg, write};
use hcore::events::CacheOutcomeKind;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::fault_driver::{DriverFaults, Fault, FaultDriver};
use heph::engine::{Config, Engine, OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use heph::{pluginbuildfile, pluginexec};
use hplugin::error::RetryableKind;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// A policy with every field set, so no part of it can reach a hash unseen.
const RETRY: &str = r#"{"max_retries": 2, "backoff": {"initial": 1, "max": 5}}"#;

/// The drivers whose fixture also takes exec's `retry_on_log`.
const EXEC_DRIVERS: [&str; 2] = ["bash", "exec"];

/// Every driver's fixture target under `root`, with `retry` (and, on exec's
/// drivers, `retry_on_log`) when `with_retry`.
fn lay_out(root: &Path, drivers: &[(String, &str)], with_retry: bool) {
    write(root, ".hephconfig", CONFIG);
    write(root, "base/BUILD", BASE);
    for (driver, opts) in drivers {
        let mut args = vec!["name = \"t\"".to_string(), format!("driver = {driver:?}")];
        if !opts.is_empty() {
            args.push((*opts).to_string());
        }
        if with_retry {
            args.push(format!("retry = {RETRY}"));
            if EXEC_DRIVERS.contains(&driver.as_str()) {
                args.push(r#"retry_on_log = ["flaky"]"#.to_string());
            }
        }
        write(
            root,
            &format!("{}/BUILD", pkg(driver)),
            &format!("target({})\n", args.join(", ")),
        );
    }
}

/// Each fixture target's `hashin` and whether its spec carries `retry`, on a
/// fresh engine over `root`.
async fn observe(root: &Path, targets: &[Addr]) -> BTreeMap<String, (String, bool)> {
    let engine = full_engine(root);
    let mut seen = BTreeMap::new();
    let mut failed = Vec::new();
    for addr in targets {
        let retry = match Arc::clone(&engine).get_spec(engine.new_state(), addr).await {
            Ok(spec) => spec.retry.is_some(),
            Err(e) => {
                failed.push(format!("{}: spec: {e:#}", addr.format()));
                continue;
            }
        };
        match Arc::clone(&engine).meta(engine.new_state(), addr).await {
            Ok(meta) => {
                seen.insert(addr.format(), (meta.hashin.clone(), retry));
            }
            Err(e) => failed.push(format!("{}: {e:#}", addr.format())),
        }
    }
    assert!(
        failed.is_empty(),
        "a fixture with no spec or no hashin:\n{}",
        failed.join("\n")
    );
    seen
}

#[tokio::test]
async fn spec_retry_is_unhashed() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path();
    write(root, ".hephconfig", CONFIG);
    let registered = full_engine(root).driver_names();
    let missing: Vec<&String> = registered.iter().filter(|d| fixture(d).is_none()).collect();
    assert!(
        missing.is_empty(),
        "registered drivers with no fixture in `decl_site_hashin::fixture`: {missing:?}"
    );
    let drivers: Vec<(String, &str)> = registered
        .iter()
        .filter_map(|d| Some((d.clone(), fixture(d)?)))
        .collect();
    let targets: Vec<Addr> = drivers
        .iter()
        .map(|(d, _)| parse_addr(&format!("//{}:t", pkg(d))).expect("addr"))
        .collect();

    lay_out(root, &drivers, false);
    let without = observe(root, &targets).await;
    lay_out(root, &drivers, true);
    let with = observe(root, &targets).await;

    for (addr, (hashin, retry)) in &without {
        assert!(!retry, "{addr}: declared no retry, its spec carries one");
        let Some((with_hashin, with_retry)) = with.get(addr) else {
            panic!("{addr}: not observed with retry");
        };
        // The test's precondition: with no `retry` on the spec, a driver that
        // hashed it would hash `None` both times and pass.
        assert!(with_retry, "{addr}: declared retry, its spec carries none");
        assert_eq!(with_hashin, hashin, "{addr}: retry moved its hashin");
    }
}

/// An engine over `config`'s root with the buildfile provider, `bash` and a
/// [`FaultDriver`] named `fault`, `setup` adjusting it before it is shared.
pub(crate) fn fault_engine(
    config: Config,
    faults: &Arc<DriverFaults>,
    setup: impl FnOnce(&mut Engine),
) -> anyhow::Result<Arc<Engine>> {
    let r = config.root.clone();
    let mut e = Engine::new(config)?;
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    let faults = Arc::clone(faults);
    e.register_managed_driver(move |_| Box::new(FaultDriver::new(Arc::clone(&faults))))?;
    setup(&mut e);
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

#[tokio::test]
async fn retry_not_visible_to_in_process_drivers() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    write(
        dir.path(),
        "p/BUILD",
        r#"
target(
    name = "t",
    driver = "fault",
    run = "echo ok > $OUT",
    out = "out.txt",
    retry = {"max_retries": 3, "backoff": {"initial": 0, "max": 0}},
)
"#,
    );
    let faults = Arc::new(DriverFaults::new().plan([Fault::Retryable(RetryableKind::Transport)]));
    let engine = fault_engine(Config::for_tests(dir.path()), &faults, |_| {})?;
    let addr = parse_addr("//p:t")?;

    let spec = Arc::clone(&engine)
        .get_spec(engine.new_state(), &addr)
        .await?;
    assert!(spec.retry.is_some(), "the engine keeps the target's retry");
    assert!(
        spec.spec().retry.is_none(),
        "the spec a driver gets has none"
    );

    let res = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        Arc::clone(&engine).result_addr(
            engine.new_state(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .expect("the run ends")?;
    assert_eq!(crate::common::artifact_string(&res).trim(), "ok");
    assert!(faults.parses() > 0, "the driver parsed the target");
    assert_eq!(
        faults.parses_seeing_retry(),
        0,
        "a driver's parse saw the target's retry"
    );
    // Kept from the driver, still applied: the retryable first attempt was
    // run again.
    assert_eq!(faults.runs(), 2);
    Ok(())
}

/// The `CacheOutcome` of `//p:t` on a fresh engine over `root`.
async fn outcome(root: &Path) -> Vec<CacheOutcomeKind> {
    let engine = build_engine_with_remote(root, None);
    let (res, events) = run_drain_events(&engine, &Matcher::Package(PkgBuf::from("p"))).await;
    let batch = res.expect("run p");
    assert!(
        batch.errors.is_empty(),
        "//p:t must build: {:?}",
        batch.errors
    );
    outcomes(&events)
}

fn outcomes(events: &[BuildEvent]) -> Vec<CacheOutcomeKind> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome { addr, outcome, .. } if addr == "//p:t" => Some(*outcome),
            _ => None,
        })
        .collect()
}

fn bash_target(run: &str, more: &str) -> String {
    format!("target(name = \"t\", driver = \"bash\", run = {run:?}, out = \"o.txt\"{more})\n")
}

#[tokio::test]
async fn retry_edit_keeps_cache_hit() {
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let root = dir.path();
    let run = "echo ok > $OUT";

    write(root, "p/BUILD", &bash_target(run, ""));
    assert_eq!(outcome(root).await, [CacheOutcomeKind::Miss], "cold");

    write(root, "p/BUILD", &bash_target(run, ", retry = 3"));
    let engine = build_engine_with_remote(root, None);
    let spec = Arc::clone(&engine)
        .get_spec(engine.new_state(), &parse_addr("//p:t").expect("addr"))
        .await
        .expect("spec");
    assert!(spec.retry.is_some(), "the edit reached the spec");
    drop(engine);
    assert_eq!(
        outcome(root).await,
        [CacheOutcomeKind::LocalHit],
        "editing only `retry` keeps the hit"
    );

    write(
        root,
        "p/BUILD",
        &bash_target(run, r#", retry = 3, retry_on_log = ["flaky"]"#),
    );
    assert_eq!(
        outcome(root).await,
        [CacheOutcomeKind::LocalHit],
        "editing only `retry_on_log` keeps the hit"
    );

    // The control: a fresh engine does read the edited file, so an edit that
    // does change the target misses.
    write(root, "p/BUILD", &bash_target("echo changed > $OUT", ""));
    assert_eq!(outcome(root).await, [CacheOutcomeKind::Miss], "a real edit");
}
