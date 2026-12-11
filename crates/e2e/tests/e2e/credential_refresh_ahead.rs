//! Refresh ahead, end to end (RA-U7): a run's presented credential file is
//! rewritten before the material in it expires, by one task the run's
//! teardown stops, and every step is a typed `credential_refresh` event.
//!
//! The harness: a source printing a new token on each run (`t<n>`, `n` its
//! run count), `ttl = "20s"`, presented as a file the consumer finds through
//! `$TOK_FILE`. The engine's timer runs with a 1 s floor and slice, so the
//! first refresh comes about 5 s into the run (R-I3: 20 s − (10 s + 5 s),
//! less up to 1 s of jitter).
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use crate::run_json::{JsonRun, run_json, run_json_cancel_on_file};
use anyhow::Context as _;
use hcore::events::{
    CannotRefreshReason, CredentialRefreshData, RefreshFailReason, RefreshFrom, RefreshOutcome,
    RefreshVia,
};
use heph::engine::credential_refresh::Timing;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

/// The consumer.
const USE: &str = "//app:use";
/// The credential.
const CRED: &str = "//auth:c";
/// Long enough for any run here, short enough that a hang fails the test.
const BOUND: Duration = Duration::from_secs(90);
/// Past the first refresh point of a 20 s token, with the jitter and a
/// margin: by then an armed timer has tried.
const PAST_THE_POINT: Duration = Duration::from_secs(8);

/// A workspace whose timers run with a 1 s floor and slice.
fn workspace() -> Workspace {
    Workspace::with_refresh_timing(Timing {
        floor: Duration::from_secs(1),
        slice: Duration::from_secs(1),
    })
}

/// A source command printing `{"token": "t<n>"}`, `n` how many times it has
/// run (counted in `counter`); with `fail_from`, the run numbered that or
/// later touches `marker` and exits 3 instead.
fn counting_source(counter: &Path, fail_from: Option<(u32, &Path)>) -> String {
    let fail = fail_from.map_or_else(String::new, |(n, marker)| {
        format!(
            "if [ $n -ge {n} ]; then : > '{}'; exit 3; fi; ",
            marker.display()
        )
    });
    format!(
        r#"heph.auth.exec(["sh", "-c", "echo >> '{c}'; n=0; while read -r l; do n=$((n+1)); done < '{c}'; {fail}printf '{{\"token\":\"t%s\"}}' $n"], fields = {{"token": "token"}})"#,
        c = counter.display(),
    )
}

/// `//auth:c` over `source`, with `ttl` and the presentation `present`.
fn write_credential(ws: &Workspace, source: &str, ttl: Option<&str>, present: &str) {
    let ttl = ttl.map_or_else(String::new, |t| format!("ttl = \"{t}\", "));
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential", sources = [{source}], {ttl}
       present = {present})
"#
        ),
    );
}

/// The file presentation every test but the zero-cost ones uses.
const FILE: &str = r#"{"files": {"tok": "${token}"}, "env": {"TOK_FILE": "${file:tok}"}}"#;

/// `//app:use` running `lines` (bash), holding `//auth:c`.
fn write_consumer(ws: &Workspace, lines: &[&str], extra: &str) {
    let run = lines
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       {extra} run = [{run}])
"#
        ),
    );
}

/// Bash: wait (bounded) until the presented file changes, then write the
/// first and the last token to `o.txt`.
const WAIT_FOR_A_NEW_TOKEN: &[&str] = &[
    r#"first=$(cat "$TOK_FILE"); i=0"#,
    r#"while [ "$(cat "$TOK_FILE")" = "$first" ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done"#,
    r#"printf '%s %s' "$first" "$(cat "$TOK_FILE")" > o.txt"#,
];

/// `heph run <addr> --json`, bounded.
async fn run(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<JsonRun> {
    let m = Matcher::Addr(parse_addr(addr)?);
    let run = tokio::time::timeout(BOUND, run_json(engine, &m, &["--json"], None))
        .await
        .context("the run hung")?;
    Ok(run)
}

/// Every `credential_refresh` event in `events`.
fn refreshes(events: &[BuildEvent]) -> Vec<&CredentialRefreshData> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CredentialRefresh(d) => Some(&**d),
            _ => None,
        })
        .collect()
}

fn outcomes<'a>(events: &[&'a CredentialRefreshData]) -> Vec<&'a RefreshOutcome> {
    events.iter().map(|d| &d.outcome).collect()
}

/// How many times the counting source ran.
fn source_runs(counter: &Path) -> usize {
    std::fs::read_to_string(counter).map_or(0, |s| s.lines().count())
}

/// `ExecuteStart`s of `addr` in `events`.
fn starts(events: &[BuildEvent], addr: &str) -> usize {
    events
        .iter()
        .filter(|e| matches!(&e.kind, BuildEventKind::ExecuteStart { addr: a, .. } if a == addr))
        .count()
}

/// `addr`'s single output, as text, in `rs`.
async fn output_in(
    engine: &Arc<Engine>,
    rs: Arc<heph::engine::request_state::RequestState>,
    addr: &str,
) -> anyhow::Result<String> {
    let addr = parse_addr(addr)?;
    let r = tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default()),
    )
    .await
    .context("the run hung")??;
    Ok(common::artifact_string(&r))
}

/// The one `stopped` among `events`, which must be the last.
fn assert_stopped_last(events: &[&CredentialRefreshData]) -> anyhow::Result<(u32, u32, u32)> {
    let stopped: Vec<_> = events
        .iter()
        .filter(|d| matches!(d.outcome, RefreshOutcome::Stopped { .. }))
        .collect();
    assert_eq!(stopped.len(), 1, "one `stopped`: {events:?}");
    match events.last().map(|d| &d.outcome) {
        Some(&RefreshOutcome::Stopped {
            attempts,
            refreshed,
            failed,
        }) => Ok((attempts, refreshed, failed)),
        _ => anyhow::bail!("`stopped` is the last event: {events:?}"),
    }
}

// -- zero cost (R-I14) -------------------------------------------------------

/// A target holding no credential arms nothing: no event.
#[tokio::test]
async fn a_target_without_credentials_arms_nothing() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "app",
        r#"target(name = "use", driver = "bash", out = "o.txt", run = "echo hi > o.txt")"#,
    );
    let run = run(&ws.engine, USE).await?;
    run.res?;
    assert!(refreshes(&run.events).is_empty(), "{:?}", run.events);
    Ok(())
}

/// Material with no expiry, and an env-only presentation of expiring
/// material, arm nothing: no `armed`, no `stopped` (R-I2).
#[tokio::test]
async fn a_noexpiry_or_env_only_presentation_spawns_no_task() -> anyhow::Result<()> {
    let counter_dir = tempfile::tempdir()?;
    let counter = counter_dir.path().join("runs");
    for (ttl, present) in [(None, FILE), (Some("20s"), r#"{"env": {"T": "${token}"}}"#)] {
        let ws = workspace();
        write_credential(&ws, &counting_source(&counter, None), ttl, present);
        write_consumer(&ws, &["echo hi > o.txt"], "cache = False,");
        let run = run(&ws.engine, USE).await?;
        run.res?;
        let events = refreshes(&run.events);
        assert!(
            !events.iter().any(|d| matches!(
                d.outcome,
                RefreshOutcome::Armed { .. } | RefreshOutcome::Stopped { .. }
            )),
            "ttl {ttl:?}, {present}: {events:?}"
        );
    }
    Ok(())
}

/// A cache hit runs no source and arms nothing.
#[tokio::test]
async fn a_cache_hit_runs_no_cli_and_arms_nothing() -> anyhow::Result<()> {
    let counter_dir = tempfile::tempdir()?;
    let counter = counter_dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    write_consumer(&ws, &["echo hi > o.txt"], "");
    let first = run(&ws.engine, USE).await?;
    first.res?;
    assert!(
        outcomes(&refreshes(&first.events))
            .iter()
            .any(|o| matches!(o, RefreshOutcome::Armed { .. })),
        "the first run arms: {:?}",
        first.events
    );
    let ran = source_runs(&counter);

    let next = run(&ws.reopen()?, USE).await?;
    next.res?;
    assert_eq!(starts(&next.events, USE), 0, "a cache hit");
    assert!(refreshes(&next.events).is_empty(), "{:?}", next.events);
    assert_eq!(source_runs(&counter), ran, "no source run on a hit");
    Ok(())
}

// -- the refresh ---------------------------------------------------------------

/// R-I3, R-D12, O-R7: the file is rewritten before the material expires, the
/// run sees the new token in place, and the event says how: `via: file`,
/// `from: source`, the old and new expiry. `run --json` carries the same
/// events on the target's entry.
#[tokio::test]
async fn a_presented_file_is_rewritten_before_expiry() -> anyhow::Result<()> {
    let counter_dir = tempfile::tempdir()?;
    let counter = counter_dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    write_consumer(&ws, WAIT_FOR_A_NEW_TOKEN, "cache = False,");
    let started = std::time::Instant::now();
    let run = run(&ws.engine, USE).await?;
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}");
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "rewritten before the 20 s token expired: {:?}, {:?}",
        started.elapsed(),
        refreshes(&run.events)
    );
    let events = refreshes(&run.events);
    assert!(
        matches!(
            outcomes(&events).first(),
            Some(RefreshOutcome::Armed { .. })
        ),
        "{events:?}"
    );
    let refreshed = events
        .iter()
        .find(|d| d.outcome == RefreshOutcome::Refreshed)
        .with_context(|| format!("a `refreshed`: {events:?}"))?;
    assert_eq!(refreshed.credential, CRED);
    assert_eq!(refreshed.consumer, USE);
    assert_eq!(refreshed.files, vec!["tok".to_string()]);
    assert_eq!(refreshed.via, RefreshVia::File);
    assert_eq!(refreshed.from, Some(RefreshFrom::Source));
    assert!(
        refreshed.new_expires_at > refreshed.old_expires_at,
        "{refreshed:?}"
    );
    // At R-I3's point (expiry − 15 s), not once the held entry stopped
    // being usable (expiry − 10 s): the store's own copy of the held token
    // never stands in for the refresh.
    let at_ms = run
        .events
        .iter()
        .find_map(|e| match &e.kind {
            BuildEventKind::CredentialRefresh(d) if d.outcome == RefreshOutcome::Refreshed => {
                Some(e.at_unix_ms)
            }
            _ => None,
        })
        .context("the refreshed event")?;
    let old = refreshed.old_expires_at.context("an old expiry")?;
    assert!(
        at_ms < old.saturating_sub(10).saturating_mul(1000),
        "refreshed at {at_ms} ms, the old token expiring at {old} s"
    );
    let (_, n_refreshed, failed) = assert_stopped_last(&events)?;
    assert!(n_refreshed >= 1 && failed == 0, "{events:?}");

    // The target saw the token change in place.
    let entry = run.entry(USE);
    let json = &entry["credential_refresh"];
    let kinds: Vec<&str> = json
        .as_array()
        .with_context(|| format!("credential_refresh on the entry: {entry}"))?
        .iter()
        .filter_map(|e| e["outcome"]["kind"].as_str())
        .collect();
    assert_eq!(kinds.first(), Some(&"armed"), "{json}");
    assert_eq!(kinds.last(), Some(&"stopped"), "{json}");
    let json_refreshed = json
        .as_array()
        .and_then(|a| a.iter().find(|e| e["outcome"]["kind"] == "refreshed"))
        .with_context(|| format!("a refreshed entry: {json}"))?;
    assert_eq!(json_refreshed["via"], "file", "{json_refreshed}");
    assert_eq!(json_refreshed["from"], "source", "{json_refreshed}");
    assert_eq!(json_refreshed["credential"], CRED, "{json_refreshed}");
    Ok(())
}

/// A consumer that starts after another run's refresh is presented the
/// token that refresh published, without running the source again.
#[tokio::test]
async fn a_consumer_starting_after_a_refresh_presents_the_published_token() -> anyhow::Result<()> {
    let counter_dir = tempfile::tempdir()?;
    let counter = counter_dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    let run_lines = WAIT_FOR_A_NEW_TOKEN
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, run = [{run_lines}])
target(name = "late", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, deps = [":use"], run = 'cat "$TOK_FILE" > o.txt')
"#
        ),
    );
    let rs = ws.engine.new_state();
    let late = output_in(&ws.engine, Arc::clone(&rs), "//app:late").await?;
    let used = output_in(&ws.engine, rs, USE).await?;
    let (first, last) = used
        .split_once(' ')
        .with_context(|| format!("two tokens: {used:?}"))?;
    assert_ne!(first, last, "{used}");
    assert_eq!(late, last, "the late consumer holds the published token");
    assert_eq!(
        source_runs(&counter),
        2,
        "one first acquire, one refresh: the late consumer ran no source"
    );
    Ok(())
}

/// R-I10: refreshes reach no hash. The consumer's def hash and hashin are
/// the same before and after a run that refreshed, and the next invocation
/// is a cache hit.
#[tokio::test]
async fn refresh_ahead_reaches_no_hash() -> anyhow::Result<()> {
    let counter_dir = tempfile::tempdir()?;
    let counter = counter_dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    // Cached, and its output does not depend on the token.
    write_consumer(
        &ws,
        &[
            r#"first=$(cat "$TOK_FILE"); i=0"#,
            r#"while [ "$(cat "$TOK_FILE")" = "$first" ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done"#,
            "echo done > o.txt",
        ],
        "",
    );
    let before = hashes(&ws.engine).await?;
    let first = run(&ws.engine, USE).await?;
    first.res?;
    assert!(
        refreshes(&first.events)
            .iter()
            .any(|d| d.outcome == RefreshOutcome::Refreshed),
        "the run refreshed: {:?}",
        first.events
    );
    let engine = ws.reopen()?;
    assert_eq!(hashes(&engine).await?, before, "def hash and hashin");
    let ran = source_runs(&counter);
    let next = run(&engine, USE).await?;
    next.res?;
    assert_eq!(starts(&next.events, USE), 0, "the next run is a hit");
    assert_eq!(source_runs(&counter), ran);
    Ok(())
}

/// The consumer's def hash and hashin.
async fn hashes(engine: &Arc<Engine>) -> anyhow::Result<(Vec<u8>, String)> {
    let addr = parse_addr(USE)?;
    let def = Arc::clone(engine)
        .get_def(engine.new_state(), &addr)
        .await?;
    let hashin = Arc::clone(engine)
        .meta(engine.new_state(), &addr)
        .await?
        .hashin;
    Ok((def.target_def.hash.clone(), hashin))
}

// -- the run's end stops the timer (R-I1) --------------------------------------

/// A cancelled, a timed-out and a failed run each stop their timer: one
/// `stopped`, last, and no source run after it, even past the refresh point.
#[tokio::test]
async fn a_cancelled_run_stops_refreshing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("started");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    let touch = format!(": > '{}'", marker.display());
    write_consumer(&ws, &[&touch, "sleep 60"], "cache = False,");
    let m = Matcher::Addr(parse_addr(USE)?);
    let run = tokio::time::timeout(
        BOUND,
        run_json_cancel_on_file(&ws.engine, &m, &["--json"], &marker),
    )
    .await
    .context("the run hung")?;
    assert!(run.res.is_err(), "cancelled");
    assert_stops(&run, &counter).await
}

/// See [`a_cancelled_run_stops_refreshing`].
#[tokio::test]
async fn a_timed_out_run_stops_refreshing_before_its_files_are_removed() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    write_consumer(&ws, &["sleep 60"], r#"cache = False, timeout = "2s","#);
    let run = run(&ws.engine, USE).await?;
    assert!(run.res.is_err(), "timed out");
    assert_stops(&run, &counter).await
}

/// See [`a_cancelled_run_stops_refreshing`].
#[tokio::test]
async fn a_failed_target_stops_refreshing() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    write_consumer(&ws, &["sleep 1", "exit 1"], "cache = False,");
    let run = run(&ws.engine, USE).await?;
    assert!(run.res.is_err(), "failed");
    assert_stops(&run, &counter).await
}

/// The run armed, stopped before its first refresh, and its timer never
/// ran the source after: one source run, even past the refresh point.
async fn assert_stops(run: &JsonRun, counter: &Path) -> anyhow::Result<()> {
    let events = refreshes(&run.events);
    assert!(
        matches!(
            outcomes(&events).first(),
            Some(RefreshOutcome::Armed { .. })
        ),
        "{events:?}"
    );
    let (attempts, _, _) = assert_stopped_last(&events)?;
    assert_eq!(attempts, 0, "stopped before the refresh point: {events:?}");
    tokio::time::sleep(PAST_THE_POINT).await;
    assert_eq!(source_runs(counter), 1, "no refresh after the run ended");
    Ok(())
}

// -- failures --------------------------------------------------------------------

/// R-I8: a refresh that failed does not fail the target; when the target
/// then fails for its own reason, its failure report names the credential,
/// the file, the old expiry and `heph auth login`.
#[tokio::test]
async fn a_failed_refresh_ahead_is_named_in_the_targets_failure_report() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("failed");
    let ws = workspace();
    write_credential(
        &ws,
        &counting_source(&counter, Some((2, &marker))),
        Some("20s"),
        FILE,
    );
    let wait = format!(
        "i=0; while [ ! -e '{}' ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done",
        marker.display()
    );
    write_consumer(&ws, &[&wait, "sleep 1", "exit 1"], "cache = False,");
    let run = run(&ws.engine, USE).await?;
    assert!(run.res.is_err(), "the target fails on its own");
    let events = refreshes(&run.events);
    assert!(
        events.iter().any(|d| matches!(
            d.outcome,
            RefreshOutcome::Failed {
                reason: RefreshFailReason::SourceExit { code: Some(3) }
            }
        )),
        "{events:?}"
    );
    for needle in [
        "credential //auth:c: refreshing its presented file ahead of expiry failed (source_exit)",
        "so tok kept the material expiring at",
        "the target ended before it expired",
        "heph auth login //auth:c",
    ] {
        assert!(run.boxes.contains(needle), "{needle:?} in:\n{}", run.boxes);
    }
    Ok(())
}

/// R-D12: `heph inspect failure --json` carries what the run's timer did
/// before the target failed: `armed`, then the failed refresh, read from the
/// failure slot alone.
#[tokio::test]
async fn inspect_failure_json_carries_the_refresh_events() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("failed");
    let ws = workspace();
    write_credential(
        &ws,
        &counting_source(&counter, Some((2, &marker))),
        Some("20s"),
        FILE,
    );
    let wait = format!(
        "i=0; while [ ! -e '{}' ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done",
        marker.display()
    );
    write_consumer(&ws, &[&wait, "sleep 1", "exit 1"], "cache = False,");
    let run = run(&ws.engine, USE).await?;
    assert!(run.res.is_err(), "the target fails on its own");
    ws.engine.failure_slots().writes_drained().await;

    let addr = parse_addr(USE)?;
    let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &addr)?
        .context("a recorded failure")?;
    let json = serde_json::to_value(&view)?;
    let events = json["credential_refresh"]
        .as_array()
        .with_context(|| format!("credential_refresh: {json}"))?;
    let kinds: Vec<&str> = events
        .iter()
        .filter_map(|e| e["outcome"]["kind"].as_str())
        .collect();
    assert_eq!(kinds.first(), Some(&"armed"), "{json}");
    let failed = events
        .iter()
        .find(|e| e["outcome"]["kind"] == "failed")
        .with_context(|| format!("a failed refresh: {json}"))?;
    assert_eq!(failed["credential"], CRED, "{failed}");
    assert_eq!(failed["files"], serde_json::json!(["tok"]), "{failed}");
    assert_eq!(
        failed["outcome"]["reason"],
        serde_json::json!({"kind": "source_exit", "code": 3}),
        "{failed}"
    );
    assert!(
        !kinds.contains(&"stopped"),
        "teardown reports `stopped` after the failure is made: {json}"
    );
    Ok(())
}

/// R-I5, O-R8: a target source cannot be re-run mid-run. The timer reports
/// `cannot_refresh{target_source}` once and stops trying: one event, and
/// the producer ran once.
#[tokio::test]
async fn the_timer_reports_a_target_sources_cannot_refresh_once() -> anyhow::Result<()> {
    let ws = workspace();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       run = "printf '{{\"token\":\"t\"}}' > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "20s",
       present = {FILE})
"#
        ),
    );
    // Long enough for several floors past the refresh point.
    write_consumer(&ws, &["sleep 9", "echo hi > o.txt"], "cache = False,");
    let run = run(&ws.engine, USE).await?;
    run.res?;
    let events = refreshes(&run.events);
    let cannot: Vec<_> = events
        .iter()
        .filter(|d| matches!(d.outcome, RefreshOutcome::CannotRefresh { .. }))
        .collect();
    assert_eq!(cannot.len(), 1, "reported once: {events:?}");
    assert_eq!(
        cannot.first().map(|d| &d.outcome),
        Some(&RefreshOutcome::CannotRefresh {
            reason: CannotRefreshReason::TargetSource
        })
    );
    let (attempts, refreshed, _) = assert_stopped_last(&events)?;
    assert_eq!((attempts, refreshed), (1, 0), "{events:?}");
    assert_eq!(
        starts(&run.events, "//auth:fetch"),
        1,
        "the producer ran once"
    );
    Ok(())
}
