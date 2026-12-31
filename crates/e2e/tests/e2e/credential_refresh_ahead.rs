//! Refresh ahead, end to end. One task rewrites the presented credential file
//! of a run before the material in it expires. The run's teardown stops that
//! task, and every step is a typed `credential_refresh` event.
//!
//! In the harness, a source with `ttl = "20s"` prints a new token on each run
//! (`t<n>`, `n` its run count). The token is presented as a file, which the
//! consumer finds through `$TOK_FILE`. The engine's timer runs with a 1 s
//! floor and slice.
//!
//! The refresh point of a token is its expiry, less a 10 s margin and a 5 s
//! lead, less up to 1 s of jitter. So the first refresh comes about 5 s into
//! the run.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use crate::run_json::{JsonRun, run_json, run_json_cancel_on_file};
use anyhow::Context as _;
use hcore::events::{
    CredentialRefreshData, RefreshFailReason, RefreshFrom, RefreshOutcome, RefreshVia,
    SnapshotOnlyReason,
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
pub(super) const USE: &str = "//app:use";
/// The credential.
const CRED: &str = "//auth:c";
/// Long enough for any run here, short enough that a hang fails the test.
const BOUND: Duration = Duration::from_secs(90);
/// Past the first refresh point of a 20 s token, with the jitter and a
/// margin: by then an armed timer has tried.
const PAST_THE_POINT: Duration = Duration::from_secs(8);

/// A workspace whose timers run with a 1 s floor and slice.
pub(super) fn workspace() -> Workspace {
    Workspace::with_refresh_timing(timing())
}

/// A source command printing `{"token": "t<n>"}`, where `n` is how many times
/// it has run (counted in `counter`). With `fail_from`, a run with that number
/// or a later one touches `marker` and exits 3 instead.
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
pub(super) const FILE: &str =
    r#"{"files": {"tok": "${token}"}, "env": {"TOK_FILE": "${file:tok}"}}"#;

/// `//app:use` running `lines` (bash), holding `//auth:c`.
pub(super) fn write_consumer(ws: &Workspace, lines: &[&str], extra: &str) {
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
pub(super) async fn run(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<JsonRun> {
    let m = Matcher::Addr(parse_addr(addr)?);
    let run = tokio::time::timeout(BOUND, run_json(engine, &m, &["--json"], None))
        .await
        .context("the run hung")?;
    Ok(run)
}

/// Every `credential_refresh` event in `events`.
pub(super) fn refreshes(events: &[BuildEvent]) -> Vec<&CredentialRefreshData> {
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
pub(super) fn starts(events: &[BuildEvent], addr: &str) -> usize {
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
pub(super) fn assert_stopped_last(
    events: &[&CredentialRefreshData],
) -> anyhow::Result<(u32, u32, u32)> {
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

// -- zero cost ---------------------------------------------------------------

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
/// material, arm nothing: no `armed`, no `stopped`.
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

/// The file is rewritten before the material expires, and the run sees the new
/// token in place. The event says how: `via: file`, `from: source`, the old
/// and new expiry. `run --json` carries the same events on the target's entry.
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
    // The refresh comes at the refresh point (expiry − 15 s), not when the
    // held entry stops being usable (expiry − 10 s). So the store's own copy
    // of the held token is never taken as the result of the refresh.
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

/// A consumer that starts after another run's refresh gets the token that the
/// refresh published. The source does not run again.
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

/// Refreshes reach no hash. The consumer's def hash and hashin are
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

// -- the run's end stops the timer ---------------------------------------------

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

/// Asserts that the run armed its timer and stopped before its first refresh.
/// The source ran once, even past the refresh point.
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

/// A run is cancelled while the source command of its refresh runs. The run is
/// the only waiter, so the command is killed. No failure is remembered: the
/// next run's refresh runs the source again.
#[tokio::test]
async fn a_cancelled_run_kills_its_refresh_cli() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (counter, pid, marker) = (
        dir.path().join("runs"),
        dir.path().join("pid"),
        dir.path().join("refreshing"),
    );
    let ws = workspace();
    // The second run (the first refresh) records its pid and hangs.
    let source = format!(
        r#"heph.auth.exec(["sh", "-c", "echo >> '{c}'; n=0; while read -r l; do n=$((n+1)); done < '{c}'; if [ $n -eq 2 ]; then echo $$ > '{p}'; : > '{m}'; exec sleep 60; fi; printf '{{\"token\":\"t%s\"}}' $n"], fields = {{"token": "token"}})"#,
        c = counter.display(),
        p = pid.display(),
        m = marker.display(),
    );
    write_credential(&ws, &source, Some("20s"), FILE);
    let wait = WAIT_FOR_A_NEW_TOKEN
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, run = ["sleep 60"])
target(name = "again", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, run = [{wait}])
"#
        ),
    );
    let m = Matcher::Addr(parse_addr(USE)?);
    let run = tokio::time::timeout(
        BOUND,
        run_json_cancel_on_file(&ws.engine, &m, &["--json"], &marker),
    )
    .await
    .context("the run hung")?;
    assert!(run.res.is_err(), "cancelled");
    let pid: libc::pid_t = std::fs::read_to_string(&pid)?.trim().parse()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !crate::run_timeout::process_gone(pid) {
        assert!(
            std::time::Instant::now() < deadline,
            "the refresh's source command {pid} still runs after the cancel"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Nothing is remembered: the next run refreshes from the source.
    let rs = ws.engine.new_state();
    let out = output_in(&ws.engine, rs, "//app:again").await?;
    let tokens: Vec<&str> = out.split(' ').collect();
    assert!(
        matches!(tokens[..], [first, last] if first != last),
        "the next run's file was rewritten: {out:?}"
    );
    assert!(source_runs(&counter) >= 3, "the source ran again");
    Ok(())
}

/// A run cancelled while the cell's refresh runs does not cancel the refresh
/// for another run that waits on the same flight.
///
/// Run A's refresh runs the source a second time, for 20 s. Run B starts
/// during that time and holds the first token past its refresh point, so B's
/// refresh joins A's flight. A is cancelled while both wait. B's file is still
/// rewritten with the token of that one source run.
///
/// No signal says that B joined, so the margins are wide:
/// - The token lives 60 s. Its refresh point is 12 to 15 s in, with a jitter
///   under 3 s, and it is usable until 30 s.
/// - B starts 3 s after A's refresh does, so past its own refresh point.
/// - A is cancelled 3 s after B's consumer starts. The source's run then has
///   14 s left.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_sibling_does_not_cancel_the_shared_refresh() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (counter, refreshing, b_started, cancel_a, b_out) = (
        dir.path().join("runs"),
        dir.path().join("refreshing"),
        dir.path().join("b_started"),
        dir.path().join("cancel_a"),
        dir.path().join("b_out"),
    );
    let ws = workspace();
    // The second run (A's refresh) touches the marker, then takes 20 s and
    // yields an hour-long token. The refresh point of that token is still
    // ahead when it arrives. A 60 s token, stamped from the run's start, would
    // be refreshed again at once.
    let source = format!(
        r#"heph.auth.exec(["sh", "-c", "echo >> '{c}'; n=0; while read -r l; do n=$((n+1)); done < '{c}'; e=60; if [ $n -eq 2 ]; then : > '{m}'; sleep 20; e=3600; fi; printf '{{\"token\":\"t%s\",\"exp\":%s}}' $n $e"], fields = {{"token": "token"}}, expires = "exp")"#,
        c = counter.display(),
        m = refreshing.display(),
    );
    write_credential(&ws, &source, None, FILE);
    let wait = std::iter::once(format!(": > '{}'", b_started.display()))
        .chain(WAIT_FOR_A_NEW_TOKEN.iter().map(|l| (*l).to_string()))
        .chain(std::iter::once(format!("cp o.txt '{}'", b_out.display())))
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, run = ["sleep 60"])
target(name = "again", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       cache = False, run = [{wait}])
"#
        ),
    );
    let m = Matcher::Addr(parse_addr(USE)?);
    let a = tokio::time::timeout(
        BOUND,
        run_json_cancel_on_file(&ws.engine, &m, &["--json"], &cancel_a),
    );
    let b = async {
        wait_until_exists(&refreshing).await?;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let out = run(&ws.engine, "//app:again");
        let cancel = async {
            wait_until_exists(&b_started).await?;
            // B's refresh point had passed when it armed, so after this wait
            // its refresh has joined A's flight.
            tokio::time::sleep(Duration::from_secs(3)).await;
            std::fs::write(&cancel_a, "")?;
            anyhow::Ok(())
        };
        let (out, cancelled) = tokio::join!(out, cancel);
        cancelled?;
        out
    };
    let (a, b) = tokio::join!(a, b);
    let a = a.context("run A hung")?;
    assert!(a.res.is_err(), "run A was cancelled");
    let b = b?;
    if let Err(e) = &b.res {
        anyhow::bail!("run B: {e:#}");
    }
    let events = refreshes(&b.events);
    assert_eq!(
        std::fs::read_to_string(&b_out)?,
        "t1 t2",
        "run B's file was rewritten by the flight A stopped waiting on: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|d| d.outcome == RefreshOutcome::Refreshed)
            .count(),
        1,
        "{events:?}"
    );
    assert_eq!(
        source_runs(&counter),
        2,
        "the first fetch, then the one shared refresh"
    );
    Ok(())
}

/// Waits until `path` exists, for at most [`BOUND`].
async fn wait_until_exists(path: &Path) -> anyhow::Result<()> {
    tokio::time::timeout(BOUND, async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("{} never appeared", path.display()))
}

/// A timer that wakes past the held token's expiry, because the host slept,
/// still refreshes and rewrites the file. Past the token's usable end it does
/// not wait on the store entry's stamp alone. To simulate the sleep, the test
/// moves the engine's wall clock two hours ahead while the target runs.
#[tokio::test]
async fn a_refresh_after_the_old_token_lapsed_still_rewrites() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let (counter, started) = (dir.path().join("runs"), dir.path().join("started"));
    let ws = workspace();
    // An hour-long token: only the jump reaches its refresh point.
    write_credential(&ws, &counting_source(&counter, None), Some("1h"), FILE);
    let touch = format!(": > '{}'", started.display());
    let lines: Vec<&str> = std::iter::once(touch.as_str())
        .chain(WAIT_FOR_A_NEW_TOKEN.iter().copied())
        .collect();
    write_consumer(&ws, &lines, "cache = False,");
    let jump = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Expiries are whole seconds. This wait goes past the first token's
        // second, so the refresh's token expires later, whichever clock
        // stamps it.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        ws.engine.advance_wall_clock(Duration::from_secs(2 * 3600));
    };
    let (run, ()) = tokio::join!(run(&ws.engine, USE), jump);
    let run = run?;
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}: {:?}", refreshes(&run.events));
    }
    let events = refreshes(&run.events);
    assert!(
        events
            .iter()
            .any(|d| d.outcome == RefreshOutcome::Refreshed),
        "{events:?}"
    );
    let entry = run.entry(USE);
    assert!(
        source_runs(&counter) >= 2,
        "the source ran past the lapse: {entry}"
    );
    Ok(())
}

// -- failures --------------------------------------------------------------------

/// A refresh that failed does not fail the target. When the target then fails
/// for its own reason, its failure report names the credential, the file, the
/// old expiry (RFC 3339) and the exit code. It also gives the next action for
/// that reason, which is not a sign-in when the source declares none.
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
                reason: RefreshFailReason::SourceExit { code: Some(3) },
                ..
            }
        )),
        "{events:?}"
    );
    for needle in [
        "credential //auth:c: refreshing tok ahead of expiry failed (source_exit, code 3)",
        "it kept the material expiring at 20",
        "the target ended before it expired",
        "Fix the source",
    ] {
        assert!(run.boxes.contains(needle), "{needle:?} in:\n{}", run.boxes);
    }
    // The source declares no `login`: a sign-in would not repair it.
    assert!(!run.boxes.contains("auth login"), "{}", run.boxes);
    Ok(())
}

/// `heph inspect failure --json` carries what the run's timer did before the
/// target failed: `armed`, then the failed refresh. It reads them from the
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

// -- through a runner ----------------------------------------------------------

/// The refresh-ahead timing every runner check runs with.
fn timing() -> Timing {
    Timing {
        floor: Duration::from_secs(1),
        slice: Duration::from_secs(1),
    }
}

/// `//app:use`, run through `runner` (none: locally), sees its presented file
/// rewritten in place. For that, the runner must reach `.heph/auth/<addr>/` as
/// a directory at the same path, not as a copy and not as a bind mount of the
/// one file. The rewrite is reported `refreshed`, and counted as one in
/// `stopped`.
async fn assert_rename_seen(ws: &Workspace, runner: Option<&str>) -> anyhow::Result<()> {
    assert_rename_seen_after(ws, runner, &[]).await
}

/// [`assert_rename_seen`], the consumer running `guard` (bash) first.
async fn assert_rename_seen_after(
    ws: &Workspace,
    runner: Option<&str>,
    guard: &[&str],
) -> anyhow::Result<()> {
    let events = run_through(ws, runner, guard).await?;
    let events = refreshes(&events);
    assert!(
        outcomes(&events).contains(&&RefreshOutcome::Refreshed),
        "through {runner:?}, the rewrite is reported `refreshed`: {events:?}"
    );
    assert!(
        !outcomes(&events)
            .iter()
            .any(|o| matches!(o, RefreshOutcome::SnapshotOnly { .. })),
        "through {runner:?}, nothing is reported `snapshot_only`: {events:?}"
    );
    let (_, refreshed, failed) = assert_stopped_last(&events)?;
    assert!(refreshed >= 1 && failed == 0, "{runner:?}: {events:?}");
    Ok(())
}

/// Runs `//app:use` through `runner`. The consumer runs `guard` (bash), then
/// waits for its presented file to change. Asserts that it saw `t1` then
/// `t2`, and returns the run's events.
async fn run_through(
    ws: &Workspace,
    runner: Option<&str>,
    guard: &[&str],
) -> anyhow::Result<Vec<BuildEvent>> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    write_credential(ws, &counting_source(&counter, None), Some("20s"), FILE);
    let extra = runner.map_or_else(
        || "cache = False,".to_string(),
        |r| format!("cache = False, runner = {r:?},"),
    );
    let lines: Vec<&str> = guard.iter().chain(WAIT_FOR_A_NEW_TOKEN).copied().collect();
    write_consumer(ws, &lines, &extra);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let out = output_in(&ws.engine, Arc::clone(&rs), USE).await?;
    common::drain(rs).await;
    assert_eq!(
        out, "t1 t2",
        "through {runner:?}, the target sees the file rewritten"
    );
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok(events)
}

/// The rename is seen, and reported `refreshed`, in three cases:
/// - locally;
/// - through a `wrap` runner, an argv prefix and env over a local process;
/// - through the `oci` runner, a container that bind-mounts heph's home. This
///   case is skipped where no docker daemon answers, as the `oci_runner` suite
///   is.
///
/// The devenv runners are not checked here: they need an opt-in environment.
#[tokio::test]
async fn a_rename_is_seen_through_each_runner() -> anyhow::Result<()> {
    assert_rename_seen(&workspace(), None).await?;

    let ws = workspace();
    ws.write_build_file(
        "xr",
        r#"target(name = "runner", driver = "bash", out = "runner.json", run = """cat > $OUT <<'JSON'
{"version": 1, "fingerprint": "fp-1", "runner": "wrap",
 "config": {"prefix": ["/usr/bin/env", "XR_PREFIX=yes"], "env": {"XR_MARK": "wrapped"}}}
JSON""")
"#,
    );
    assert_rename_seen(&ws, Some("//xr:runner")).await?;

    if !super::oci_runner::docker_ready() {
        eprintln!("skipping the oci row: no docker daemon is answering on this host");
        return Ok(());
    }
    let Some(image) = super::oci_runner::FixtureImage::marker("refresh-ahead") else {
        eprintln!("skipping the oci row: could not build the fixture image");
        return Ok(());
    };
    let ws = Workspace::with_refresh_timing_and(
        timing(),
        common::Extras {
            oci_runner: true,
            ..Default::default()
        },
    );
    ws.write_build_file(
        "xo",
        &format!(
            r#"target(name = "runner", driver = "oci.runner", image = "{image}")
"#,
            image = image.tag(),
        ),
    );
    // The marker exists only inside the image, so a consumer that ran on the
    // host fails here.
    assert_rename_seen_after(
        &ws,
        Some("//xo:runner"),
        &["test -f /etc/heph-e2e-marker || { echo 'not in the container' >&2; exit 9; }"],
    )
    .await?;
    Ok(())
}

/// The runner here does not declare that it leaves the presented files
/// unpinned. The file is still rewritten, but the rewrite is reported
/// `snapshot_only{runner_pinned}`, never `refreshed`, and `stopped` counts no
/// refresh. The runner changes nothing, so the target does see the new token.
/// The report follows what the runner declares, not what it does.
#[tokio::test]
async fn a_rewrite_through_a_pinning_runner_is_snapshot_only() -> anyhow::Result<()> {
    let ws = Workspace::with_refresh_timing_and(
        timing(),
        common::Extras {
            pinning_runner: true,
            ..Default::default()
        },
    );
    ws.write_build_file(
        "xp",
        &format!(
            r#"target(name = "runner", driver = "bash", out = "runner.json", run = """cat > $OUT <<'JSON'
{{"version": 1, "fingerprint": "fp-1", "runner": "{}"}}
JSON""")
"#,
            common::PINNING_RUNNER
        ),
    );
    let events = run_through(&ws, Some("//xp:runner"), &[]).await?;
    let events = refreshes(&events);
    let pinned = events
        .iter()
        .find(|d| {
            d.outcome
                == RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::RunnerPinned,
                }
        })
        .with_context(|| format!("a `snapshot_only{{runner_pinned}}`: {events:?}"))?;
    assert_eq!(pinned.credential, CRED);
    assert_eq!(pinned.consumer, USE);
    assert_eq!(pinned.files, vec!["tok".to_string()]);
    assert!(
        !outcomes(&events).contains(&&RefreshOutcome::Refreshed),
        "never `refreshed`: {events:?}"
    );
    let (_, refreshed, failed) = assert_stopped_last(&events)?;
    assert_eq!((refreshed, failed), (0, 0), "{events:?}");
    Ok(())
}

/// Under FUSE, the presented file is still rewritten where the target reads
/// it. The file is in the plain sandbox's `.heph/auth`, never in the overlay:
/// `$TOK_FILE` is under neither root, and nothing is written to the upper one.
/// The FUSE here is fake: the engine maps build sandboxes through lower and
/// upper roots, and nothing is mounted.
#[tokio::test]
async fn token_env_file_is_refreshed_under_fuse() -> anyhow::Result<()> {
    let fake = tempfile::tempdir()?;
    let (lower, upper) = (fake.path().join("lower"), fake.path().join("upper"));
    std::fs::create_dir_all(&upper)?;
    let ws = Workspace::with_refresh_timing_and(
        timing(),
        common::Extras {
            fake_fuse_dirs: Some((lower.clone(), upper.clone())),
            ..Default::default()
        },
    );
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let seen = dir.path().join("tok_file");
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    let record = format!(
        r#"printf '%s' "$TOK_FILE" > {:?}"#,
        seen.display().to_string()
    );
    let lines: Vec<&str> = std::iter::once(record.as_str())
        .chain(WAIT_FOR_A_NEW_TOKEN.iter().copied())
        .collect();
    write_consumer(&ws, &lines, "cache = False,");
    let out = output_in(&ws.engine, ws.engine.new_state(), USE).await?;
    assert_eq!(out, "t1 t2", "the target sees the file rewritten");

    let tok_file = std::path::PathBuf::from(std::fs::read_to_string(&seen)?);
    assert!(
        tok_file.starts_with(ws.engine.home.join("sandbox")),
        "$TOK_FILE is in the plain sandbox: {}",
        tok_file.display()
    );
    for root in [&lower, &upper] {
        assert!(
            !tok_file.starts_with(root),
            "$TOK_FILE is not under {}: {}",
            root.display(),
            tok_file.display()
        );
    }
    let written: Vec<_> = std::fs::read_dir(&upper)?.collect::<Result<_, _>>()?;
    assert!(
        written.is_empty(),
        "nothing is written to the upper root: {:?}",
        written
            .iter()
            .map(std::fs::DirEntry::path)
            .collect::<Vec<_>>()
    );
    Ok(())
}

// -- a long deploy to GKE ------------------------------------------------------

/// A credential as a deploy to GKE uses it: `heph.gcp.access_token` over a
/// fake gcloud with `ttl = "20s"` (it reports no `token_expiry`), presented
/// with `heph.gcp.token_env(adc = False)`.
///
/// The consumer has gcloud as a tool and asks it for the token again and
/// again, as the `gke-gcloud-auth-plugin` of a long deploy does. The fake
/// honours `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, as the real one does. Mid-run,
/// before the first token expires, gcloud starts to answer with the refreshed
/// one. The variable `GOOGLE_OAUTH_ACCESS_TOKEN` keeps the first token, since
/// nothing can change the environment of a running process. The test compares
/// the file with it.
#[tokio::test]
async fn token_env_file_is_refreshed_ahead_during_a_long_run() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = workspace();
    ws.write_file(
        "tools/gcloud.sh",
        &format!(
            r#"#!/bin/sh
[ "$*" = "config config-helper --format=json --min-expiry=15m" ] || {{ echo "unexpected: $*" >&2; exit 64; }}
if [ -n "$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE" ]; then
    printf '{{"credential":{{"access_token":"%s"}}}}' "$(cat "$CLOUDSDK_AUTH_ACCESS_TOKEN_FILE")"
    exit 0
fi
echo >> '{c}'
n=0; while read -r l; do n=$((n+1)); done < '{c}'
printf '{{"credential":{{"access_token":"ya29.t%s"}}}}' "$n"
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "tools",
        r#"target(name = "gcloud", driver = "bash", out = "gcloud",
       deps = {"s": "//@heph/fs:file@f=tools/gcloud.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#,
    );
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "auth.credential",
       sources = [heph.gcp.access_token(tools = "//tools:gcloud", ttl = "20s",
                                         present = heph.gcp.token_env(adc = False))])
"#,
    );
    // The consumer writes what it saw outside the sandbox. The target is
    // uncached, so reading an output would run it again.
    let seen = dir.path().join("seen");
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], tools = ["//tools:gcloud"],
       run = ['ask() {{ gcloud config config-helper --format=json --min-expiry=15m; }}',
              'first=$(ask); i=0',
              'while [ "$(ask)" = "$first" ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done',
              'printf "%s|%s|%s" "$first" "$(ask)" "$GOOGLE_OAUTH_ACCESS_TOKEN" > {seen:?}',
              'echo done > o.txt'])
"#,
        ),
    );
    let started = std::time::Instant::now();
    let run = run(&ws.engine, USE).await?;
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}");
    }
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "refreshed before the 20 s token expired: {:?}",
        started.elapsed()
    );
    assert_eq!(
        std::fs::read_to_string(&seen)?,
        r#"{"credential":{"access_token":"ya29.t1"}}|{"credential":{"access_token":"ya29.t2"}}|ya29.t1"#,
        "gcloud read the rewritten file; the variable is a snapshot"
    );
    assert_eq!(source_runs(&counter), 2, "the fetch, then one refresh");
    let events = refreshes(&run.events);
    assert!(
        events.iter().any(|d| d.outcome == RefreshOutcome::Refreshed
            && d.credential == CRED
            && d.from == Some(RefreshFrom::Source)),
        "{events:?}"
    );
    Ok(())
}

// -- many consumers of one credential ------------------------------------------

/// How many consumers a storm test runs at once.
const STORM: usize = 50;

/// A [`workspace`] that runs all [`STORM`] consumers at once on any host.
/// `cpu: 0` is granted at once, but each run of a managed driver also takes
/// a `sandbox` slot. There are [`SANDBOXES_PER_CPU`] slots per CPU of the
/// engine's parallelism, so 16 on a 4-CPU runner.
///
/// With only 16 slots, the consumers would start in waves 8 s apart. The third
/// wave would start after the first token stops being usable, 10 s in (its
/// expiry less the skew margin). Its consumers would fetch a new token, not
/// hold the one that the test is about.
///
/// [`SANDBOXES_PER_CPU`]: heph::engine::resource_pool::SANDBOXES_PER_CPU
fn storm_workspace() -> Workspace {
    workspace_running_at_once(STORM)
}

/// A workspace whose engine runs `n` managed `cpu: 0` targets at once, on
/// any host (see [`storm_workspace`]).
fn workspace_running_at_once(n: usize) -> Workspace {
    let per_cpu = usize::try_from(heph::engine::resource_pool::SANDBOXES_PER_CPU).expect("small");
    Workspace::with_refresh_timing_and(
        timing(),
        common::Extras {
            parallelism: Some(n.div_ceil(per_cpu)),
            ..Default::default()
        },
    )
}

/// `//app:u0` … `//app:u{STORM-1}`, each holding `//auth:c` as [`FILE`] and
/// running `lines`, in a [`storm_workspace`].
fn write_storm(ws: &Workspace, lines: &[&str]) {
    let run = lines
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let targets: String = (0..STORM)
        .map(|i| {
            format!(
                r#"target(name = "u{i}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], resources = {{"cpu": 0}}, run = [{run}])
"#
            )
        })
        .collect();
    ws.write_build_file("app", &targets);
}

/// `heph run //app: --json`, bounded.
async fn run_storm(engine: &Arc<Engine>) -> anyhow::Result<JsonRun> {
    let m = Matcher::Package(heph::htpkg::PkgBuf::from("app"));
    tokio::time::timeout(BOUND, run_json(engine, &m, &["--json"], None))
        .await
        .context("the run hung")
}

/// Fifty consumers of one token reach its refresh point together. They share
/// one run of its source, and the first fetch is one run too. The jitter of
/// each consumer spreads their attempts, so they do not all come at once.
///
/// The token lives 60 s, so its refresh point is 12 to 15 s in (jitter under
/// 3 s). The point of the refreshed token is 12 s or more after that. So even
/// a consumer that arms late holds no refreshed token whose point passes while
/// it runs.
#[tokio::test]
async fn n_consumers_one_cli_at_the_refresh_point() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = storm_workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("60s"), FILE);
    // Each consumer waits until the file holds anything but the first token.
    // One that starts after the refresh is done at once.
    write_storm(
        &ws,
        &[
            r#"i=0; while [ "$(cat "$TOK_FILE")" = t1 ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done"#,
            r#"cat "$TOK_FILE" > o.txt"#,
        ],
    );
    let run = run_storm(&ws.engine).await?;
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}");
    }
    assert_eq!(
        source_runs(&counter),
        2,
        "one CLI run for the first fetch, one for the refresh point"
    );
    // Each consumer's first attempt, when it was reported.
    let mut first_attempt = std::collections::BTreeMap::new();
    for e in &run.events {
        if let BuildEventKind::CredentialRefresh(d) = &e.kind
            && !matches!(d.outcome, RefreshOutcome::Armed { .. })
        {
            first_attempt
                .entry(d.consumer.clone())
                .or_insert(e.at_unix_ms);
        }
    }
    assert_eq!(first_attempt.len(), STORM, "every consumer refreshed");
    let (lo, hi) = first_attempt
        .values()
        .fold((u64::MAX, 0), |(lo, hi), &at| (lo.min(at), hi.max(at)));
    assert!(
        hi - lo >= 200,
        "the consumers' attempts are spread by their jitter, not in lockstep: {} ms",
        hi - lo
    );
    Ok(())
}

/// A source that fails at the refresh point fails once for all consumers of
/// the cell. The failure is remembered, and no consumer runs the source again
/// until its store entry changes.
#[tokio::test]
async fn a_failing_source_runs_once_for_n_consumers() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("failed");
    let ws = storm_workspace();
    write_credential(
        &ws,
        &counting_source(&counter, Some((2, &marker))),
        Some("20s"),
        FILE,
    );
    // Past every consumer's refresh point, and several floors more.
    write_storm(&ws, &["sleep 8", "echo hi > o.txt"]);
    let run = run_storm(&ws.engine).await?;
    // Check this before the run's own result. A consumer that started after
    // the first token stopped being usable fails on a fetch of its own, which
    // says nothing about the refresh.
    let armed = run
        .events
        .iter()
        .filter(|e| {
            matches!(&e.kind, BuildEventKind::CredentialRefresh(d)
                if matches!(d.outcome, RefreshOutcome::Armed { .. }))
        })
        .count();
    assert_eq!(
        armed, STORM,
        "every consumer started holding the first token"
    );
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}");
    }
    assert!(marker.exists(), "the refresh ran and failed");
    assert_eq!(
        source_runs(&counter),
        2,
        "the first fetch, then one failing run for all {STORM} consumers"
    );
    let events = refreshes(&run.events);
    let failed: std::collections::BTreeSet<_> = events
        .iter()
        .filter(|d| matches!(d.outcome, RefreshOutcome::Failed { .. }))
        .map(|d| d.consumer.as_str())
        .collect();
    assert_eq!(failed.len(), STORM, "every consumer reports it: {failed:?}");
    Ok(())
}

/// How many consumers start after the first token stops being usable.
const LATE: usize = 5;

/// The hint a failure of a source with a `login` offers.
const SIGN_IN: &str = "run `heph auth login //auth:c`";

/// `source` (an `exec` source) with a `login`. A failure of its command is
/// taken as a lapsed sign-in, and offers [`SIGN_IN`].
fn signing_in(source: &str) -> String {
    let open = source.strip_suffix(')').expect("a source call");
    format!(r#"{open}, login = [["true"]])"#)
}

/// Writes `//app:early` and `//app:late0` … `//app:late{LATE-1}`.
///
/// `early` holds `//auth:c` from the start and runs `early` (bash). The late
/// ones depend on `//app:wait` (12 s). So they start after the first token of
/// a 20 s `ttl` stops being usable, at its expiry less the 10 s skew margin.
/// Each writes the token it gets to `<dir>/late<i>`.
fn write_late_consumers(ws: &Workspace, early: &[&str], dir: &Path) {
    let early = early
        .iter()
        .map(|l| format!("{l:?}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut build = format!(
        r#"
target(name = "early", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], resources = {{"cpu": 0}}, run = [{early}])
target(name = "wait", driver = "bash", out = "o.txt", cache = False,
       resources = {{"cpu": 0}}, run = ["sleep 12", "echo > o.txt"])
"#
    );
    for i in 0..LATE {
        let out = dir.join(format!("late{i}"));
        build.push_str(&format!(
            r#"target(name = "late{i}", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], deps = [":wait"], resources = {{"cpu": 0}},
       run = ['cat "$TOK_FILE" > {out:?}', "echo > o.txt"])
"#
        ));
    }
    ws.write_build_file("app", &build);
}

/// Some consumers start after the first token stopped being usable and its
/// refresh failed. They take the remembered failure as the answer of their own
/// fetch. So the source runs for the first fetch and for the failed refresh,
/// not once more per late consumer. Each still fails with the source's typed
/// failure, as a fetch of its own would.
#[tokio::test]
async fn late_consumers_reuse_a_failed_refresh() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("failed");
    let ws = workspace_running_at_once(LATE + 2);
    write_credential(
        &ws,
        &signing_in(&counting_source(&counter, Some((2, &marker)))),
        Some("20s"),
        FILE,
    );
    // Past the refresh point, so the refresh runs (and fails) while held.
    write_late_consumers(&ws, &["sleep 8", "echo hi > o.txt"], dir.path());
    let run = run_storm(&ws.engine).await?;
    let Err(e) = &run.res else {
        anyhow::bail!("the late consumers fail");
    };
    assert!(marker.exists(), "the refresh ran and failed");
    assert_eq!(
        source_runs(&counter),
        2,
        "the first fetch and the failed refresh, for all {LATE} late consumers: {e:#}"
    );
    for i in 0..LATE {
        let entry = run.entry(&format!("//app:late{i}"));
        assert_eq!(
            entry["error"], "credential //auth:c via exec(sh): `sh` exited with code 3",
            "{entry}"
        );
        // The entry carries the source's typed failure (`AcquireFailed`), as
        // a fetch of its own does. The sign-in hint comes from that type, not
        // from the text.
        assert!(
            entry["hints"]
                .as_array()
                .is_some_and(|hs| hs.iter().any(|h| h["text"] == SIGN_IN)),
            "{entry}"
        );
    }
    for i in 0..LATE {
        assert!(
            !dir.path().join(format!("late{i}")).exists(),
            "late{i} did not run"
        );
    }
    Ok(())
}

/// A failure is remembered until the stamp of the store entry changes. When
/// another process writes a fresh entry after the refresh failed, the failure
/// is forgotten. A consumer that starts later takes that entry and runs no
/// source.
#[tokio::test]
async fn a_store_write_lifts_the_memory_for_late_consumers() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let marker = dir.path().join("failed");
    let done = dir.path().join("early-done");
    let ws = workspace_running_at_once(LATE + 2);
    write_credential(
        &ws,
        &counting_source(&counter, Some((2, &marker))),
        Some("20s"),
        FILE,
    );
    // The early consumer ends before the entry is written, so no timer of
    // its own adopts the entry for the late ones.
    let touch = format!(": > '{}'", done.display());
    write_late_consumers(&ws, &["sleep 8", &touch, "echo hi > o.txt"], dir.path());
    let store = heph::engine::credential_store::CredentialStore::new(&ws.engine.home);
    let sign_in = async {
        wait_until_exists(&done).await?;
        anyhow::ensure!(marker.exists(), "the refresh failed first");
        // Another process signs in: the entry is written with fresh material.
        let entry = std::fs::read_dir(store.root())?
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
            .context("the first fetch's entry")?;
        let key = entry
            .file_stem()
            .and_then(|s| s.to_str())
            .context("entry key")?
            .to_owned();
        let old: serde_json::Value = serde_json::from_slice(&std::fs::read(&entry)?)?;
        let source = old["source"].as_str().context("entry source")?;
        let now = std::time::SystemTime::now();
        let expires_at = now.duration_since(std::time::UNIX_EPOCH)?.as_secs() + 600;
        let fresh = hplugin::credential::Material {
            fields: [("token".to_owned(), "signed-in".to_owned())].into(),
            expires_at: Some(expires_at),
            ..Default::default()
        };
        store.put(&key, CRED, source, &[], &fresh, now)?;
        anyhow::Ok(())
    };
    let (run, signed_in) = tokio::join!(run_storm(&ws.engine), sign_in);
    signed_in?;
    let run = run?;
    if let Err(e) = &run.res {
        anyhow::bail!("{e:#}");
    }
    assert_eq!(
        source_runs(&counter),
        2,
        "the first fetch and the failed refresh only"
    );
    for i in 0..LATE {
        assert_eq!(
            std::fs::read_to_string(dir.path().join(format!("late{i}")))?,
            "signed-in",
            "late{i} was presented the entry written after the failure"
        );
    }
    Ok(())
}

/// A refresh whose source is slow does not hold back another credential of the
/// same run. `//slow:c` lives 12 s, so its refresh is due about 3 s in, before
/// that of `//auth:c` (about 5 s in). Its second run sleeps 10 s, then marks
/// that it returned. `//auth:c` is rewritten while that run still sleeps.
async fn a_slow_refresh_does_not_hold_back(dir: &Path) -> anyhow::Result<()> {
    let counter = dir.join("runs");
    let slow = dir.join("slow");
    let returned = dir.join("slow-returned");
    let ws = workspace();
    write_credential(&ws, &counting_source(&counter, None), Some("20s"), FILE);
    ws.write_build_file(
        "slow",
        &format!(
            r#"
target(name = "c", driver = "auth.credential", ttl = "12s",
       sources = [heph.auth.exec(["sh", "-c", "echo >> '{s}'; n=0; while read -r l; do n=$((n+1)); done < '{s}'; if [ $n -ge 2 ]; then sleep 10; : > '{r}'; fi; printf '{{\"token\":\"s%s\"}}' $n"], fields = {{"token": "token"}})],
       present = {{"files": {{"slow": "${{token}}"}}, "env": {{"SLOW_FILE": "${{file:slow}}"}}}})
"#,
            s = slow.display(),
            r = returned.display(),
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c", "//slow:c"], run = [{}])
"#,
            WAIT_FOR_A_NEW_TOKEN
                .iter()
                .map(|l| format!("{l:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    );
    let rs = ws.engine.new_state();
    let out = output_in(&ws.engine, rs, USE).await?;
    assert_eq!(out, "t1 t2", "//auth:c was rewritten");
    assert!(
        !returned.exists(),
        "//auth:c was rewritten only after //slow:c's refresh command returned \
         ({} source runs)",
        source_runs(&slow)
    );
    assert_eq!(source_runs(&slow), 2, "//slow:c's refresh had started");
    Ok(())
}

/// On one thread the source command's wait is async, so it never holds
/// the timer.
#[tokio::test]
async fn a_slow_refresh_does_not_starve_another_credential() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    a_slow_refresh_does_not_hold_back(dir.path()).await
}

/// On macOS and a multi-thread runtime, the wait for a source command blocks
/// its worker in `block_in_place` until the command exits. A refresh polled
/// inside the timer's own task would stop the timer with it. So each attempt
/// runs as its own task, and the run's other credentials are still refreshed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocking_refresh_command_does_not_stop_the_runs_timer() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    a_slow_refresh_does_not_hold_back(dir.path()).await
}

// -- redaction -----------------------------------------------------------------

/// A source like [`counting_source`] whose tokens are long enough to be
/// scrubbed: `rfa-s3cr3t-gen<n>-q7z`.
fn secret_source(counter: &Path) -> String {
    format!(
        r#"heph.auth.exec(["sh", "-c", "echo >> '{c}'; n=0; while read -r l; do n=$((n+1)); done < '{c}'; printf '{{\"token\":\"rfa-s3cr3t-gen%s-q7z\"}}' $n"], fields = {{"token": "token"}})"#,
        c = counter.display(),
    )
}

/// Every token [`secret_source`] has handed out.
fn secret_tokens(counter: &Path) -> Vec<String> {
    (1..=source_runs(counter))
        .map(|n| format!("rfa-s3cr3t-gen{n}-q7z"))
        .collect()
}

/// `//app:use`, which gets `//auth:c` as a file and prints the token in it
/// before and after a refresh rewrites it. Its outputs are its whole tree.
/// `extra` is the rest of the call.
fn write_printing_consumer(ws: &Workspace, last: &str, extra: &str) {
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "bash", out = "**/*", credentials = ["//auth:c"], {extra}
       run = [
    'first=$(cat "$TOK_FILE"); echo "before $first"; i=0',
    'while [ "$(cat "$TOK_FILE")" = "$first" ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done',
    'echo "after $(cat "$TOK_FILE")"',
    'mkdir -p sub && echo done > sub/o.txt',
    '{last}',
])
"#
        ),
    );
}

/// `text` holds none of `tokens`, and says what it scrubbed.
fn assert_scrubbed(what: &str, text: &str, tokens: &[String]) {
    for t in tokens {
        assert!(!text.contains(t.as_str()), "{t} in the {what}:\n{text}");
    }
    assert!(
        text.contains("before [redacted]") && text.contains("after [redacted]"),
        "both lines, scrubbed, in the {what}:\n{text}"
    );
}

/// The target prints the token it started with and the one that the timer
/// refreshed mid-run. Both are scrubbed from the **packed** log of the cache
/// entry and from any live log left. The stored artifacts hold no presentation
/// (`.heph/auth`) and no temporary file. When the run fails, the log of its
/// failure slot and `inspect failure --json` hold neither token.
#[tokio::test]
async fn a_refreshed_token_printed_by_the_target_is_scrubbed_from_log_and_failure()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &secret_source(&counter), Some("20s"), FILE);
    write_printing_consumer(&ws, "true", "");
    let ok = run(&ws.engine, USE).await?;
    ok.res?;
    let tokens = secret_tokens(&counter);
    assert!(tokens.len() >= 2, "the run refreshed: {tokens:?}");

    let log = crate::run_log::cached_log(&ws.engine, USE)
        .await?
        .context("a packed log in the cache entry")?;
    assert_scrubbed("packed log", &log, &tokens);
    for (i, live) in std::fs::read_dir(ws.engine.home.join("runs"))
        .into_iter()
        .flatten()
        .flatten()
        .flat_map(|d| std::fs::read_dir(d.path()).into_iter().flatten().flatten())
        .enumerate()
    {
        let text = std::fs::read_to_string(live.path()).unwrap_or_default();
        for t in &tokens {
            assert!(!text.contains(t.as_str()), "{t} in live log {i}:\n{text}");
        }
    }
    let boxes = format!("{}{}", ok.boxes, ok.report);
    for t in &tokens {
        assert!(!boxes.contains(t.as_str()), "{t} in what the run printed");
    }

    let rs = ws.engine.new_state();
    let addr = parse_addr(USE)?;
    let stored = tokio::time::timeout(
        BOUND,
        Arc::clone(&ws.engine).result_addr(
            rs,
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the run hung")??;
    let paths = common::artifact_paths(&stored);
    assert!(
        paths.iter().any(|p| p.ends_with("sub/o.txt")),
        "the tree was packed: {paths:?}"
    );
    for p in &paths {
        let s = p.to_string_lossy();
        assert!(
            !s.contains(".heph") && !s.contains("auth/") && !s.ends_with(".tmp"),
            "no presentation or temporary file is stored: {p:?}"
        );
    }
    drop(stored);

    // The same run, failing: the slot's log and its JSON view.
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = workspace();
    write_credential(&ws, &secret_source(&counter), Some("20s"), FILE);
    write_printing_consumer(&ws, "exit 1", "cache = False,");
    let failed = run(&ws.engine, USE).await?;
    assert!(failed.res.is_err(), "the target fails on its own");
    let tokens = secret_tokens(&counter);
    assert!(tokens.len() >= 2, "the run refreshed: {tokens:?}");
    ws.engine.failure_slots().writes_drained().await;
    let slots = ws.engine.failure_slots();
    slots.read(&addr).context("a recorded failure")?;
    let slot_log = std::fs::read_to_string(slots.slot_dir(&addr).join("log.txt"))?;
    assert_scrubbed("failure slot log", &slot_log, &tokens);
    let view = heph::commands::inspect::failure::inspect_view(&ws.engine, &addr)?
        .context("a recorded failure")?;
    let json = serde_json::to_string(&view)?;
    for t in &tokens {
        assert!(!json.contains(t.as_str()), "{t} in inspect failure --json");
    }
    for t in &tokens {
        assert!(!failed.boxes.contains(t.as_str()), "{t} in the failure box");
    }
    Ok(())
}
