//! `cache = {"max_age_local": …}` over the real engine and BUILD files (D17,
//! D27, D28): a local entry older than the max age is a miss and the target
//! re-runs; the remote cache is off for the target, read and write; `"remote":
//! True` beside it is refused; and nothing about it reaches a hash.
//!
//! The entry is aged with the engine's wall clock
//! (`Engine::advance_wall_clock`), which stamps `written_at` and the root
//! request's start, so no test waits.

use crate::common::{build_engine, build_engine_with_remote, run_drain_events};
use hcore::events::CacheOutcomeKind;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{Engine, HomeDir};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

const HOUR: Duration = Duration::from_secs(60 * 60);
const AGED: &str = "//pkg:aged";
const PLAIN: &str = "//pkg:plain";

/// `aged` with `cache` set to `cache` (a Starlark dict), beside `plain`, an
/// ordinary cacheable target.
fn build_file(cache: &str) -> String {
    format!(
        r#"
target(name = "aged", driver = "bash", run = "echo aged > $OUT", out = "a.txt", cache = {cache})
target(name = "plain", driver = "bash", run = "echo plain > $OUT", out = "p.txt")
"#
    )
}

const DAY: &str = r#"{"max_age_local": "24h"}"#;

fn write_pkg(root: &Path, build: &str) {
    std::fs::create_dir_all(root.join("pkg")).expect("mkdir pkg");
    std::fs::write(root.join("pkg").join("BUILD"), build).expect("write BUILD");
}

/// Run `addr` on one request; it must build.
async fn run(engine: &Arc<Engine>, addr: &str) -> Vec<BuildEvent> {
    let m = Matcher::Addr(parse_addr(addr).expect("addr"));
    let (res, events) = run_drain_events(engine, &m).await;
    let batch = res.expect("run");
    assert!(
        batch.errors.is_empty(),
        "{addr} must build: {:?}",
        batch.errors
    );
    events
}

/// `addr`'s one `CacheOutcome` on this request, and its reason.
fn outcome(events: &[BuildEvent], addr: &str) -> (CacheOutcomeKind, Option<String>) {
    let mut found: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome {
                addr: a,
                outcome,
                reason,
                ..
            } if a == addr => Some((*outcome, reason.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(found.len(), 1, "one CacheOutcome for {addr}: {events:?}");
    found.remove(0)
}

/// An entry older than the max age is a miss: the target re-runs, and the
/// miss says why and that the remote cache is off.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_past_max_age_local_re_runs() {
    let root = tempfile::tempdir().expect("root tempdir");
    write_pkg(root.path(), &build_file(DAY));
    let engine = build_engine_with_remote(root.path(), None);

    let (first, _) = outcome(&run(&engine, AGED).await, AGED);
    assert_eq!(first, CacheOutcomeKind::Miss);

    engine.advance_wall_clock(25 * HOUR);
    let (kind, reason) = outcome(&run(&engine, AGED).await, AGED);
    assert_eq!(kind, CacheOutcomeKind::Miss, "a 25h-old entry under 24h");
    let reason = reason.expect("the miss carries its cause");
    assert!(reason.contains("max_age_local"), "{reason}");
    assert!(
        reason.contains("remote"),
        "says the remote is off: {reason}"
    );

    // The re-run replaced the entry with a fresh one: a hit again.
    let (kind, _) = outcome(&run(&engine, AGED).await, AGED);
    assert_eq!(
        kind,
        CacheOutcomeKind::LocalHit,
        "the re-run stamped a new entry"
    );
}

/// An entry younger than the max age is an ordinary local hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_entry_within_max_age_local_is_a_hit() {
    let root = tempfile::tempdir().expect("root tempdir");
    write_pkg(root.path(), &build_file(DAY));
    let engine = build_engine_with_remote(root.path(), None);

    run(&engine, AGED).await;
    engine.advance_wall_clock(23 * HOUR);
    let (kind, reason) = outcome(&run(&engine, AGED).await, AGED);
    assert_eq!(
        kind,
        CacheOutcomeKind::LocalHit,
        "a 23h-old entry under 24h"
    );
    assert_eq!(reason, None);
}

/// Every file under `dir`, relative to it.
fn files_under(dir: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).expect("read_dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else {
                let rel = path.strip_prefix(dir).expect("under dir");
                out.push(rel.display().to_string());
            }
        }
    }
    out.sort();
    out
}

fn rm_local_cache(root: &Path) {
    std::fs::remove_dir_all(HomeDir::for_tests(root).join("cache")).expect("rm local cache");
}

/// D17: a `max_age_local` target neither writes nor reads the remote cache.
///
/// Write: its first build and its re-run after expiry leave the remote empty,
/// where an ordinary target on the same engine uploads.
///
/// Read: the remote holds the target's entry under the same `hashin` (put
/// there by the same target without `max_age_local`, which reaches no hash),
/// the local cache is empty, and the target still builds rather than take the
/// remote hit.
///
/// A `file://` remote, not a request-recording HTTP server: the HTTP backend
/// refuses a plaintext URL unless `HEPH_HTTP_ALLOW_HTTP` is in the process
/// environment, which this binary's tests may not set, so every request would
/// fail before reaching the server and "no request" would hold vacuously.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_age_local_skips_the_remote_cache() {
    let root = tempfile::tempdir().expect("root tempdir");
    let remote = tempfile::tempdir().expect("remote tempdir");
    let remote_uri = format!("file://{}", remote.path().display());

    // Write.
    write_pkg(root.path(), &build_file(DAY));
    let engine = build_engine(root.path(), &remote_uri);
    run(&engine, AGED).await;
    engine.advance_wall_clock(25 * HOUR);
    let (kind, _) = outcome(&run(&engine, AGED).await, AGED);
    assert_eq!(kind, CacheOutcomeKind::Miss);
    assert_eq!(
        files_under(remote.path()),
        Vec::<String>::new(),
        "a max_age_local target wrote to the remote"
    );
    run(&engine, PLAIN).await;
    drop(engine);
    assert!(
        !files_under(remote.path()).is_empty(),
        "the control target uploads, so the remote is live"
    );

    // Read: seed the remote with `aged`'s entry, and prove the seed is a
    // remote hit for a target without max_age_local. The local entry goes
    // first: a local hit uploads nothing.
    rm_local_cache(root.path());
    write_pkg(root.path(), &build_file("{}"));
    let seeder = build_engine(root.path(), &remote_uri);
    run(&seeder, AGED).await;
    drop(seeder);
    rm_local_cache(root.path());
    let control = build_engine(root.path(), &remote_uri);
    let (kind, _) = outcome(&run(&control, AGED).await, AGED);
    assert_eq!(
        kind,
        CacheOutcomeKind::RemoteHit,
        "the seed is on the remote"
    );
    drop(control);
    rm_local_cache(root.path());

    write_pkg(root.path(), &build_file(DAY));
    let engine = build_engine(root.path(), &remote_uri);
    let events = run(&engine, AGED).await;
    let (kind, _) = outcome(&events, AGED);
    assert_eq!(kind, CacheOutcomeKind::Miss, "{events:?}");
    assert!(
        !events.iter().any(|e| matches!(
            &e.kind,
            BuildEventKind::RemoteCacheReadStart { addr } if addr == AGED
        )),
        "a max_age_local target read the remote: {events:?}"
    );
}

/// `"remote": True` beside `max_age_local` fails the target's parse with a
/// message naming both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_age_local_with_remote_is_refused() {
    let root = tempfile::tempdir().expect("root tempdir");
    write_pkg(
        root.path(),
        &build_file(r#"{"max_age_local": "24h", "remote": True}"#),
    );
    let engine = build_engine_with_remote(root.path(), None);

    let m = Matcher::Addr(parse_addr(AGED).expect("addr"));
    let (res, _) = run_drain_events(&engine, &m).await;
    let msg = match res {
        Err(e) => format!("{e:#}"),
        Ok(batch) => {
            assert!(!batch.errors.is_empty(), "the target must be refused");
            format!("{:?}", batch.errors)
        }
    };
    assert!(msg.contains("max_age_local"), "{msg}");
    assert!(msg.contains("remote"), "{msg}");
}

/// The target's def hash and `hashin` on a fresh engine over `root`.
async fn hashes(root: &Path) -> (Vec<u8>, String) {
    let engine = build_engine_with_remote(root, None);
    let addr = parse_addr(AGED).expect("addr");
    let def = Arc::clone(&engine)
        .get_def(engine.new_state(), &addr)
        .await
        .expect("def");
    let meta = Arc::clone(&engine)
        .meta(engine.new_state(), &addr)
        .await
        .expect("meta");
    (def.target_def.hash.clone(), meta.hashin.to_string())
}

/// `max_age_local` is never hashed: setting, changing or removing it leaves
/// the def hash and `hashin` alone, so it neither re-uses nor invalidates
/// anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn max_age_local_reaches_no_hash() {
    let root = tempfile::tempdir().expect("root tempdir");
    let mut seen = Vec::new();
    for cache in [DAY, r#"{"max_age_local": "1h"}"#, "{}"] {
        write_pkg(root.path(), &build_file(cache));
        seen.push((cache, hashes(root.path()).await));
    }
    let (_, first) = &seen[0];
    for (cache, h) in &seen {
        assert_eq!(h, first, "cache = {cache} moved a hash: {seen:?}");
    }
}
