//! A credential none of whose sources applies here (finding 1a): the
//! failure carries the chain's walk typed — `credential_walk` and
//! `boundary: "credentials"` in `run --json` and `inspect failure --json`,
//! each skipped source's fix a `credential_source` hint — and every
//! renderer draws one row per source, the credential named once. No secret
//! the workspace holds reaches any of it.
//!
//! The secrets: the material of a credential the consumer holds first
//! (`//auth:held`), which the scrub knows, and the contents of a file one of
//! the sources names, which a probe must never read.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::run_json::{JsonRun, run_json};
use heph::commands::inspect::failure::{FailureView, inspect_view, print_to};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use serde_json::Value;

/// The held credential's material.
const HELD_SECRET: &str = "CRED-WALK-HELD-SECRET-7";
/// The contents of the file the gated source names.
const FILE_SECRET: &str = "CRED-WALK-FILE-SECRET-3";

/// The consumer.
const USE: &str = "//app:use";

/// `//auth:held`, whose material is [`HELD_SECRET`]; `//auth:tok`, whose
/// sources are an unset variable, a file holding [`FILE_SECRET`] behind an
/// unset `when`, a file that does not exist and a program that is not
/// installed; and [`USE`], which holds both.
fn workspace() -> Workspace {
    let ws = Workspace::new();
    ws.write_file("secrets/token.txt", FILE_SECRET);
    let root = ws.dir.path().display().to_string();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "held", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{HELD_SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"HELD": "${{token}}"}}}})
target(name = "tok", driver = "auth.credential",
       sources = [
           heph.auth.env(["HEPH_E2E_WALK_TOKEN", "VALUE"]),
           heph.auth.file("{root}/secrets/token.txt", when = "env:HEPH_E2E_WALK_GATE"),
           heph.auth.file("{root}/secrets/absent.txt"),
           heph.auth.exec(["heph-e2e-walk-no-such-tool"]),
       ],
       present = {{"env": {{"TOK": "${{value}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:held", "//auth:tok"],
       run = "true > o.txt")
"#,
    );
    ws
}

/// `heph run //app:use --json`, which must fail; its slot written.
async fn failed(ws: &Workspace) -> JsonRun {
    let m = Matcher::Addr(parse_addr(USE).expect("addr"));
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await
    .expect("the run ends");
    assert!(run.res.is_err(), "{USE} must fail");
    ws.engine.failure_slots().writes_drained().await;
    assert_eq!(run.entry(USE)["outcome"], "failed", "{:?}", run.entries);
    run
}

/// `inspect failure //app:use --json`, as printed.
fn inspect_json(ws: &Workspace) -> anyhow::Result<String> {
    let addr = parse_addr(USE)?;
    let view = inspect_view(&ws.engine, &addr)?;
    let json = output::JsonArgs::<FailureView>::try_parse_from(["--json"])?;
    let mut buf = Vec::new();
    print_to(
        &json,
        &addr,
        view.as_ref(),
        &mut buf,
        output::Style::Compact,
    )?;
    Ok(String::from_utf8(buf)?)
}

/// `entry`'s walk as `(index, source, chosen, skipped is set)` per source,
/// after checking every field's type and that each skipped source's hint is
/// one of `entry`'s `credential_source` hints, in order.
fn typed_walk(entry: &Value) -> Vec<(u64, String, bool, bool)> {
    let walk = &entry["credential_walk"];
    assert_eq!(walk["addr"], "//auth:tok", "{entry}");
    assert_eq!(walk["more"], 0, "{entry}");
    let sources = walk["sources"].as_array().expect("sources");
    let source_hints: Vec<&Value> = sources
        .iter()
        .filter(|s| s["skipped"].is_string())
        .map(|s| &s["hint"])
        .collect();
    let hints: Vec<&Value> = entry["hints"]
        .as_array()
        .expect("hints")
        .iter()
        .filter(|h| h["kind"] == "credential_source")
        .map(|h| &h["text"])
        .collect();
    assert_eq!(hints, source_hints, "{entry}");
    sources
        .iter()
        .map(|s| {
            assert!(s["hint"].as_str().is_some_and(|h| !h.is_empty()), "{s}");
            (
                s["index"].as_u64().expect("index"),
                s["source"].as_str().expect("source").to_owned(),
                s["chosen"].as_bool().expect("chosen"),
                s["skipped"].is_string(),
            )
        })
        .collect()
}

/// The walk the fixture's chain makes here: four sources, none chosen, a
/// path in the workspace said relative to it as every `--json` path is.
fn expected_walk() -> Vec<(u64, String, bool, bool)> {
    [
        "env(HEPH_E2E_WALK_TOKEN,VALUE)",
        "file(secrets/token.txt)",
        "file(secrets/absent.txt)",
        "exec(heph-e2e-walk-no-such-tool)",
    ]
    .into_iter()
    .zip(0..)
    .map(|(source, i)| (i, source.to_owned(), false, true))
    .collect()
}

/// `run --json` and `inspect failure --json` carry the walk typed, the
/// boundary, and one `credential_source` hint per skipped source; the
/// message names the credential once and holds no walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_is_typed_in_run_and_inspect_json() -> anyhow::Result<()> {
    let ws = workspace();
    let run = failed(&ws).await;
    let entry = run.entry(USE);
    assert_eq!(entry["boundary"], "credentials", "{entry}");
    let error = entry["error"].as_str().expect("error");
    assert_eq!(error, "credential //auth:tok — no source applies here");
    assert_eq!(entry["causes"].as_array().map(Vec::len), Some(0), "{entry}");
    assert_eq!(typed_walk(entry), expected_walk());

    let inspect: Value = serde_json::from_str(&inspect_json(&ws)?)?;
    assert_eq!(inspect["boundary"], "credentials", "{inspect}");
    assert_eq!(typed_walk(&inspect), expected_walk());
    assert_eq!(
        inspect["credential_walk"], entry["credential_walk"],
        "inspect and run agree"
    );
    Ok(())
}

/// The CI box and the interactive report draw one row per source, each
/// with its fix, and no fix again as a hint row; the credential is named
/// once in each.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_renderer_draws_one_row_per_source() -> anyhow::Result<()> {
    let ws = workspace();
    let run = failed(&ws).await;
    let entry = run.entry(USE);
    let sources = entry["credential_walk"]["sources"]
        .as_array()
        .expect("sources");
    for (what, text) in [("the CI boxes", &run.boxes), ("the report", &run.report)] {
        assert_eq!(text.matches("//auth:tok").count(), 1, "{what}:\n{text}");
        for (n, s) in sources.iter().enumerate() {
            // A renderer may relativize or redact a path in the hint; its
            // words past the last path separator are drawn as they are.
            let hint = s["hint"].as_str().expect("hint");
            let tail = hint.rsplit('/').next().unwrap_or(hint);
            let rows: Vec<&str> = text
                .lines()
                .map(str::trim_start)
                .filter(|l| l.contains(tail))
                .collect();
            assert_eq!(rows.len(), 1, "{what}: {tail:?} once:\n{text}");
            // Its kind, `file(`: the path in it is the workspace's, which
            // `--json` says relative and the CI line need not.
            let source = s["source"].as_str().expect("source");
            let head = source.split_inclusive('(').next().unwrap_or(source);
            assert!(
                rows.iter()
                    .all(|r| r.starts_with(&format!("{}. {head}", n + 1)) && r.contains(" → ")),
                "{what}: row {} is its source's:\n{text}",
                n + 1
            );
        }
    }
    Ok(())
}

/// No output of the failure holds either secret: `run --json`, the CI
/// boxes, the report, the events a session records, `inspect failure
/// --json` and the slot's `diagnostic.json`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn no_secret_reaches_any_output() -> anyhow::Result<()> {
    let ws = workspace();
    let run = failed(&ws).await;
    let diag = ws
        .engine
        .failure_slots()
        .slot_dir(&parse_addr(USE)?)
        .join("diagnostic.json");
    let outputs = [
        ("run --json", serde_json::to_string(&run.entries)?),
        ("the CI boxes", run.boxes.clone()),
        ("the report", run.report.clone()),
        ("the events", format!("{:?}", run.events)),
        ("inspect failure --json", inspect_json(&ws)?),
        ("diagnostic.json", std::fs::read_to_string(&diag)?),
    ];
    for (what, text) in outputs {
        assert!(!text.is_empty(), "{what} is empty");
        for secret in [HELD_SECRET, FILE_SECRET] {
            assert!(!text.contains(secret), "{what} holds {secret}:\n{text}");
        }
    }
    Ok(())
}
