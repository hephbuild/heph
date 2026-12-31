//! Label selection from listed labels: a provider that reports a target's
//! labels from `list` lets a label selector decide membership without
//! resolving the candidates. The selection trusts the listing. `heph validate`
//! checks the listing against the specs.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use futures::TryStreamExt;
use heph::engine::discovery::Stage;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::{Discovery, Gaps, OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::pluginexec;
use heph::pluginstatictarget::Target;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

fn bash(addr: &str, labels: &[&str]) -> Target {
    Target {
        addr: addr.to_string(),
        driver: "bash".to_string(),
        run: Some("echo ok > $OUT".to_string()),
        out: HashMap::from([(String::new(), vec!["out.txt".to_string()])]),
        labels: labels.iter().map(|l| (*l).to_string()).collect(),
        ..Default::default()
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|l| (*l).to_string()).collect()
}

fn workspace(
    targets: Vec<Target>,
    faults: Faults,
) -> anyhow::Result<(htestkit::Workspace, Arc<GetLog>)> {
    let provider = FaultProvider::new(targets, faults)?;
    let gets = provider.gets();
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .build()?;
    Ok((ws, gets))
}

fn label(l: &str) -> Matcher {
    Matcher::Label(l.to_string())
}

/// `heph r <matcher>`, returning the batch and every event it emitted.
async fn run(
    ws: &htestkit::Workspace,
    m: &Matcher,
    opts: &ResultOptions,
) -> (anyhow::Result<heph::engine::BatchResult>, Vec<BuildEvent>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let res = Arc::clone(&ws.engine)
        .result(rs.clone(), m, OutputMatcher::All, opts)
        .await;
    drop(rs);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (res, events)
}

fn matched(events: &[BuildEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::Matched { addrs, .. } => Some(addrs.clone()),
            _ => None,
        })
        .flatten()
        .collect()
}

/// Every target that resolved successfully, from its `ResultEnd`.
fn built(events: &[BuildEvent]) -> Vec<String> {
    let mut addrs: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ResultEnd {
                addr, error: None, ..
            } => Some(addr.format()),
            _ => None,
        })
        .collect();
    addrs.sort();
    addrs
}

fn got(gets: &GetLog) -> Vec<String> {
    gets.addrs().iter().map(Addr::format).collect()
}

/// The listing decides: `query` resolves no candidate at all, and `result`
/// resolves only the match it is about to build.
#[tokio::test]
async fn listed_labels_decide_without_resolving() -> anyhow::Result<()> {
    let (ws, gets) = workspace(
        vec![
            bash("//a:yes", &["x"]),
            bash("//a:no", &["y"]),
            bash("//b:none", &[]),
            // A near miss: a label that contains the selected one.
            bash("//b:near", &["xx"]),
        ],
        Faults::default(),
    )?;

    let addrs: Vec<Addr> = Arc::clone(&ws.engine)
        .query(ws.engine.new_state(), &label("x"), Discovery::Complete)
        .try_collect()
        .await?;
    assert_eq!(addrs, vec![parse_addr("//a:yes")?]);
    assert!(got(&gets).is_empty(), "query resolved {:?}", got(&gets));

    let (res, events) = run(&ws, &label("x"), &ResultOptions::default()).await;
    res?;
    assert_eq!(built(&events), vec!["//a:yes"]);
    assert!(
        got(&gets).iter().all(|a| a == "//a:yes"),
        "a non-match reached `get`: {:?}",
        got(&gets)
    );
    Ok(())
}

async fn mismatches(ws: &htestkit::Workspace) -> anyhow::Result<Vec<String>> {
    Ok(Arc::clone(&ws.engine)
        .listed_fact_mismatches(
            ws.engine.new_state(),
            &Matcher::PackagePrefix(heph::htpkg::PkgBuf::from("")),
            Discovery::Complete,
        )
        .await?
        .iter()
        .map(ToString::to_string)
        .collect())
}

/// The run trusts a provider's listing, wrong or not. `heph validate` reports a
/// listing that differs from its spec, and names the provider, the target and
/// the labels that differ.
#[tokio::test]
async fn label_lie_is_trusted_by_the_run_and_reported_by_validate() -> anyhow::Result<()> {
    let (ws, _) = workspace(
        vec![bash("//a:t", &["y"]), bash("//a:honest", &["x"])],
        Faults {
            name: Some("liar"),
            listed_labels: vec![(parse_addr("//a:t")?, strings(&["x"]))],
            ..Default::default()
        },
    )?;

    let (res, events) = run(&ws, &label("x"), &ResultOptions::default()).await;
    res?;
    assert_eq!(built(&events), vec!["//a:honest", "//a:t"]);

    let found = mismatches(&ws).await?;
    assert_eq!(found.len(), 1, "{found:?}");
    for want in [
        "provider `liar` lists //a:t with labels [x], but it resolves to labels [y]",
        "Provider `liar` must list exactly what its `get` returns",
    ] {
        assert!(found[0].contains(want), "{want} missing from: {}", found[0]);
    }
    Ok(())
}

/// Correct listings report nothing, even with a phantom: a target that is
/// listed but does not resolve. It has no labels to compare.
#[tokio::test]
async fn honest_listings_report_no_mismatch() -> anyhow::Result<()> {
    let (ws, _) = workspace(
        vec![bash("//a:x", &["x"]), bash("//a:none", &[])],
        Faults {
            vanished: vec![(parse_addr("//a:ghost")?, strings(&["x"]))],
            ..Default::default()
        },
    )?;
    assert_eq!(mismatches(&ws).await?, Vec::<String>::new());
    Ok(())
}

/// A provider may list a target it cannot resolve. `query` trusts the listing
/// and yields it, like any candidate. `result` drops it before announcing it:
/// it is not built, is not an error, and is not in the count of matched targets.
#[tokio::test]
async fn listed_match_not_found_is_dropped() -> anyhow::Result<()> {
    let (ws, _) = workspace(
        vec![bash("//a:real", &["x"])],
        Faults {
            vanished: vec![(parse_addr("//a:ghost")?, strings(&["x"]))],
            ..Default::default()
        },
    )?;

    let (res, events) = run(&ws, &label("x"), &ResultOptions::default()).await;
    let batch = res?;
    assert_eq!(built(&events), vec!["//a:real"]);
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(matched(&events), vec!["//a:real"]);

    let addrs: Vec<Addr> = Arc::clone(&ws.engine)
        .query(ws.engine.new_state(), &label("x"), Discovery::Complete)
        .try_collect()
        .await?;
    assert_eq!(
        addrs,
        vec![parse_addr("//a:ghost")?, parse_addr("//a:real")?]
    );
    Ok(())
}

/// Only a match the address alone does not decide is dropped when it does not
/// resolve. Asked for by name, the same phantom is an error.
#[tokio::test]
async fn explicit_addr_not_found_still_errors() -> anyhow::Result<()> {
    let ghost = parse_addr("//a:ghost")?;
    let (ws, _) = workspace(
        vec![bash("//a:real", &["x"])],
        Faults {
            vanished: vec![(ghost.clone(), strings(&["x"]))],
            ..Default::default()
        },
    )?;

    let (res, _) = run(
        &ws,
        &Matcher::Addr(ghost.clone()),
        &ResultOptions::default(),
    )
    .await;
    let batch = res?;
    assert!(batch.ok.is_empty());
    assert_eq!(batch.errors.len(), 1, "{:?}", batch.errors);
    assert_eq!(batch.errors[0].0, ghost);
    assert!(
        format!("{:#}", batch.errors[0].1).contains("target not found"),
        "{:#}",
        batch.errors[0].1
    );
    Ok(())
}

/// A package selection drops a listed phantom like a label selection does: it
/// is not built, not an error and not announced. This holds with fail-fast on
/// and off, and for both `//a/...` and `//a:*`. The Go provider needs it: it
/// lists `build` for every variant of a library package and declines the ones
/// it will not build. <https://github.com/hephbuild/heph/issues/731>
#[tokio::test]
async fn package_selection_drops_phantoms() -> anyhow::Result<()> {
    use heph::htpkg::PkgBuf;
    for fail_fast in [true, false] {
        for m in [
            Matcher::PackagePrefix(PkgBuf::from("a")),
            Matcher::Package(PkgBuf::from("a")),
        ] {
            let (ws, _) = workspace(
                vec![bash("//a:real", &[])],
                Faults {
                    vanished: vec![(parse_addr("//a:ghost")?, strings(&[]))],
                    ..Default::default()
                },
            )?;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let rs = ws.engine.new_state_with_events(fail_fast, Some(tx));
            let batch = Arc::clone(&ws.engine)
                .result(
                    rs.clone(),
                    &m,
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await?;
            drop(rs);
            let mut events = Vec::new();
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
            assert!(
                batch.errors.is_empty(),
                "{m:?} fail_fast={fail_fast}: {:?}",
                batch.errors
            );
            assert_eq!(built(&events), vec!["//a:real"], "{m:?}");
            assert_eq!(matched(&events), vec!["//a:real"], "{m:?}");
        }
    }
    Ok(())
}

/// A phantom selected by its address inside a larger selection is still an
/// error, even when the package part of the selection matches it too.
#[tokio::test]
async fn named_phantom_in_a_selection_still_errors() -> anyhow::Result<()> {
    use heph::htpkg::PkgBuf;
    let ghost = parse_addr("//a:ghost")?;
    let (ws, _) = workspace(
        vec![bash("//a:real", &[])],
        Faults {
            vanished: vec![(ghost.clone(), strings(&[]))],
            ..Default::default()
        },
    )?;
    let m = Matcher::Or(vec![
        Matcher::PackagePrefix(PkgBuf::from("a")),
        Matcher::Addr(ghost.clone()),
    ]);
    let (res, events) = run(&ws, &m, &ResultOptions::default()).await;
    let batch = res?;
    assert_eq!(built(&events), vec!["//a:real"]);
    assert_eq!(batch.errors.len(), 1, "{:?}", batch.errors);
    assert_eq!(batch.errors[0].0, ghost);
    assert!(
        format!("{:#}", batch.errors[0].1).contains("target not found"),
        "{:#}",
        batch.errors[0].1
    );
    Ok(())
}

/// When the spec of a package-selected match fails for another reason, the
/// failure belongs to that target, not to the walk. Under `--no-fail-fast` the
/// healthy match builds and the batch carries the error.
#[tokio::test]
async fn package_selected_spec_failure_stays_the_targets() -> anyhow::Result<()> {
    use heph::htpkg::PkgBuf;
    let bad = parse_addr("//a:bad")?;
    let (ws, _) = workspace(
        vec![bash("//a:ok", &[]), bash("//a:bad", &[])],
        Faults {
            fail_get: vec![bad.clone()],
            ..Default::default()
        },
    )?;
    let m = Matcher::PackagePrefix(PkgBuf::from("a"));
    let (res, events) = run(&ws, &m, &ResultOptions::default()).await;
    let batch = res?;
    assert_eq!(built(&events), vec!["//a:ok"]);
    assert_eq!(batch.errors.len(), 1, "{:?}", batch.errors);
    assert_eq!(batch.errors[0].0, bad);
    Ok(())
}

/// `result` confirms label matches concurrently before admitting them, not one
/// at a time.
#[tokio::test]
async fn label_query_is_parallel() -> anyhow::Result<()> {
    let targets: Vec<Target> = (0..8).map(|i| bash(&format!("//p{i}:t"), &["x"])).collect();
    let (ws, gets) = workspace(
        targets,
        Faults {
            slow_get: Some(Duration::from_millis(100)),
            ..Default::default()
        },
    )?;

    let (res, _) = run(&ws, &label("x"), &ResultOptions::default()).await;
    assert_eq!(res?.ok.len(), 8);
    assert!(
        gets.max_in_flight() > 1,
        "every `get` ran alone: the listed matches were resolved serially"
    );
    Ok(())
}

fn keep_going(selector: &str) -> (Arc<Gaps>, ResultOptions) {
    let gaps = Gaps::new(selector);
    let opts = ResultOptions {
        discovery: Discovery::KeepGoing(gaps.clone()),
        ..Default::default()
    };
    (gaps, opts)
}

/// A listed match whose `get` fails is confirmed on the parallel path, which
/// keeps the walk's rules. Under keep-going it is a recorded skip, and the
/// healthy match is still built. Without keep-going the run fails. A phantom is
/// never a skip.
#[tokio::test]
async fn listed_match_failures_follow_the_walk_rules() -> anyhow::Result<()> {
    let faults = || -> anyhow::Result<Faults> {
        Ok(Faults {
            fail_get: vec![parse_addr("//a:bad")?],
            vanished: vec![(parse_addr("//a:ghost")?, strings(&["x"]))],
            ..Default::default()
        })
    };
    let targets = || vec![bash("//a:ok", &["x"]), bash("//a:bad", &["x"])];

    let (ws, _) = workspace(targets(), faults()?)?;
    let (gaps, opts) = keep_going("label(x)");
    let (res, events) = run(&ws, &label("x"), &opts).await;
    let batch = res?;
    assert!(batch.errors.is_empty(), "{:?}", batch.errors);
    assert_eq!(built(&events), vec!["//a:ok"]);
    let report = gaps.report();
    assert_eq!(report.skipped, 1, "the ghost is not a skip: {report:?}");
    assert_eq!(report.groups[0].stage, Stage::Spec);
    assert_eq!(
        report.groups[0].examples[0].scope,
        heph::engine::discovery::GapScope::Target(parse_addr("//a:bad")?)
    );

    let (ws, _) = workspace(targets(), faults()?)?;
    let (res, _) = run(&ws, &label("x"), &ResultOptions::default()).await;
    let err = res
        .err()
        .expect("without keep-going a failing match fails the run");
    assert!(format!("{err:#}").contains("go list"), "{err:#}");
    Ok(())
}

/// `Not(label)` selects on the listing too, so a phantom it matches is
/// dropped and never announced, like one `label` matches.
#[tokio::test]
async fn negated_label_drops_phantoms() -> anyhow::Result<()> {
    let (ws, _) = workspace(
        vec![bash("//a:real", &[]), bash("//a:excluded", &["y"])],
        Faults {
            vanished: vec![(parse_addr("//a:ghost")?, strings(&[]))],
            ..Default::default()
        },
    )?;
    let not_y = Matcher::Not(Box::new(label("y")));
    let (res, events) = run(&ws, &not_y, &ResultOptions::default()).await;
    res?;
    let mut selected = matched(&events);
    selected.retain(|a| a.starts_with("//a:"));
    assert_eq!(selected, vec!["//a:real"]);
    Ok(())
}

/// Two providers list one addr, and only the second resolves it. Their sets
/// differ, so the walk does not trust either and the spec decides: the target
/// is selected by its real labels. Validate reports the first provider, whose
/// listing claims facts about a target it does not resolve.
#[tokio::test]
async fn providers_listing_one_addr_differently_let_the_spec_decide() -> anyhow::Result<()> {
    let x = parse_addr("//p:x")?;
    let first = FaultProvider::new(
        vec![],
        Faults {
            name: Some("first"),
            vanished: vec![(x.clone(), strings(&["a"]))],
            ..Default::default()
        },
    )?;
    let second = FaultProvider::new(
        vec![bash("//p:x", &["b"])],
        Faults {
            name: Some("second"),
            ..Default::default()
        },
    )?;
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(move |_| Box::new(first))
        .with_provider(move |_| Box::new(second))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .build()?;

    let (res, events) = run(&ws, &label("b"), &ResultOptions::default()).await;
    res?;
    assert_eq!(built(&events), vec!["//p:x"]);
    let (res, events) = run(&ws, &label("a"), &ResultOptions::default()).await;
    res?;
    assert!(built(&events).is_empty(), "{events:?}");
    let found = mismatches(&ws).await?;
    assert_eq!(found.len(), 1, "{found:?}");
    assert!(
        found[0].contains(
            "provider `first` lists //p:x with listed facts, but provider `second` resolves it"
        ),
        "{}",
        found[0]
    );
    Ok(())
}
