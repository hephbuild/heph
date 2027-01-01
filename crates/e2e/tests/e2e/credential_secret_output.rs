//! The stdout of a credential fetch is the material, and it reaches none of
//! the places a run writes to.
//!
//! The fetch runs a tool from its kept sandbox. The tool prints [`CANARY`] on
//! stdout, and on stderr, which a failure keeps. It does so once when it fails
//! and once when it succeeds. Every consumer prints what it gets. The tests
//! then search for the canary in:
//! - the run logs, the failure slot and `heph inspect failure`;
//! - the events, and the boxes, report and spotlight of the TUI;
//! - the local and remote caches, with their blobs decoded;
//! - the live run registry while the fetch is in flight;
//! - a kept failed sandbox.
//!
//! The tool assembles the canary at run time from two halves, so its literal
//! is in no BUILD file, script, def or cached tool. Wherever it is found, the
//! fetch's output put it there. The consumers also print a control string in
//! the clear, which shows that each search reads what it claims to.
//!
//! Two more tests hold that a hung fetch is stopped at its `timeout`, and that
//! a cancelled one kills its child.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::failure_secrets::inspect_json;
use crate::run_json::{JsonRun, run_json, run_json_cancel_on_file};
use heph::engine::{Engine, LogOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The material: what the tool prints, assembled from [`HALVES`].
const CANARY: &str = "E8MATERIAL-canary-4c1d9e7b";
/// [`CANARY`] in two pieces, as the tool's script holds it.
const HALVES: [&str; 2] = ["E8MATERIAL", "-canary-4c1d9e7b"];
/// What a consumer prints in the clear beside the material: the control.
const CONTROL: &str = "E8-CONTROL-LINE";
/// The tool's name, which is on no host's `PATH`.
const CLI: &str = "heph-e2e-secret-cli";
/// A bound on every run here.
const BOUND: Duration = Duration::from_secs(120);

/// The files the tool reads and writes, outside the workspace.
struct Ctl {
    _dir: tempfile::TempDir,
    /// Present: the fetch prints the material, says it on stderr, writes it
    /// into its own sandbox, and exits 1.
    fail: PathBuf,
    /// Present: the fetch prints the material, then marks `started` and
    /// waits for `go`.
    hold: PathBuf,
    started: PathBuf,
    go: PathBuf,
    /// Present: the fetch sleeps far past its timeout.
    hang: PathBuf,
    /// The fetch's own pid, written before it waits on `hang`.
    pid: PathBuf,
}

impl Ctl {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("ctl tempdir");
        let p = |n: &str| dir.path().join(n);
        Self {
            fail: p("fail"),
            hold: p("hold"),
            started: p("started"),
            go: p("go"),
            hang: p("hang"),
            pid: p("pid"),
            _dir: dir,
        }
    }
}

fn touch(p: &Path) {
    std::fs::write(p, b"").expect("touch");
}

/// The workspace has these targets:
/// - `//tools:cli` builds the fetch script;
/// - `//auth:t` runs it from its tools (with `timeout`);
/// - `//app:ok` prints its credential and the control, and succeeds (cached);
/// - `//app:bad` prints them and fails.
fn workspace_with(ws: Workspace, ctl: &Ctl, timeout: &str) -> Workspace {
    let [a, b] = HALVES;
    ws.write_file(
        "tools/cli.sh",
        &format!(
            r#"#!/bin/sh
a={a}; b={b}
if [ -e '{fail}' ]; then
  printf '{{"t":"%s%s"}}' "$a" "$b"
  echo "the fetch failed holding $a$b" >&2
  printf '%s%s' "$a" "$b" > "$(dirname "$(command -v {CLI})")/../written"
  exit 1
fi
if [ -e '{hang}' ]; then
  echo $$ > '{pid}.tmp' && mv '{pid}.tmp' '{pid}'
  exec sleep 600
fi
printf '{{"t":"%s%s"}}' "$a" "$b"
echo "fetched $a$b" >&2
if [ -e '{hold}' ]; then
  : > '{started}'
  i=0
  while [ ! -e '{go}' ] && [ $i -lt 1200 ]; do sleep 0.05; i=$((i+1)); done
fi
"#,
            fail = ctl.fail.display(),
            hang = ctl.hang.display(),
            pid = ctl.pid.display(),
            hold = ctl.hold.display(),
            started = ctl.started.display(),
            go = ctl.go.display(),
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"t": "t"}}, tools = ["//tools:cli"],
                                 timeout = "{timeout}")],
       present = {{"env": {{"T": "${{t}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "ok", driver = "bash", out = "o.txt", credentials = ["//auth:t"],
       run = ['echo "{CONTROL} token=$T"', 'printf "{CONTROL} %s" "${{#T}}" > o.txt'])
target(name = "bad", driver = "bash", out = "o.txt", credentials = ["//auth:t"],
       run = ['echo "{CONTROL} token=$T"', "exit 3"])
"#
        ),
    );
    ws
}

fn workspace(ctl: &Ctl) -> Workspace {
    workspace_with(Workspace::new(), ctl, "5m")
}

fn m(addr: &str) -> Matcher {
    Matcher::Addr(parse_addr(addr).expect("addr"))
}

/// `heph run <addr> --json` on `engine`, bounded, its slots written.
async fn run(engine: &Arc<Engine>, addr: &str) -> JsonRun {
    // Boxed, because the future of a whole run is too large for the stack.
    let matcher = m(addr);
    let run = Box::pin(run_json(engine, &matcher, &["--json"], None));
    let run = tokio::time::timeout(BOUND, run)
        .await
        .expect("the run ends");
    engine.failure_slots().writes_drained().await;
    run
}

/// The runs, on `engine`, after which the tests search. First the fetch fails,
/// so `//app:ok` fails on its credential. Then the fetch succeeds, so
/// `//app:ok` runs and is cached. Then `//app:bad` runs with the material and
/// fails.
async fn scenario(engine: &Arc<Engine>, ctl: &Ctl) -> Vec<JsonRun> {
    touch(&ctl.fail);
    let failed = run(engine, "//app:ok").await;
    assert!(failed.res.is_err(), "the fetch fails");
    let err = failed.entry("//app:ok")["error"].to_string();
    assert!(err.contains("exited with code 1"), "{err}");
    // The failure keeps stderr. The line is there, but its material is not.
    assert!(err.contains("the fetch failed holding"), "{err}");
    std::fs::remove_file(&ctl.fail).expect("rm fail");

    let ok = run(engine, "//app:ok").await;
    assert!(ok.res.is_ok(), "the fetch succeeds: {:?}", ok.entries);
    let bad = run(engine, "//app:bad").await;
    assert_eq!(
        bad.entry("//app:bad")["outcome"],
        "failed",
        "{:?}",
        bad.entries
    );
    vec![failed, ok, bad]
}

/// Panic naming `what` if `text` holds the canary.
fn assert_clean(what: &str, text: &str) {
    assert!(!text.contains(CANARY), "{what} holds the material:\n{text}");
}

/// Every regular file under `root`, with its bytes and what each zstd frame in
/// them decodes to. A frame is a cache blob, or a blob inlined into the
/// cache's database. A compressed copy of the canary is still a leak.
fn contents(root: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    const MAGIC: [u8; 4] = [0x28, 0xb5, 0x2f, 0xfd];
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let path = e.path();
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let mut text = bytes.clone();
            for at in 0..bytes.len().saturating_sub(MAGIC.len()) {
                if bytes.get(at..at + MAGIC.len()) == Some(&MAGIC[..]) {
                    let Some(frame) = bytes.get(at..) else {
                        continue;
                    };
                    let Ok(mut d) = zstd::stream::read::Decoder::new(frame) else {
                        continue;
                    };
                    let mut buf = [0u8; 8192];
                    // Read up to the first error, since the bytes after a frame
                    // are not another frame.
                    while let Ok(n) = d.read(&mut buf) {
                        let Some(got) = buf.get(..n).filter(|g| !g.is_empty()) else {
                            break;
                        };
                        text.extend_from_slice(got);
                    }
                }
            }
            out.push((path, text));
        }
    }
    out
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    bytes.windows(needle.len()).any(|w| w == needle.as_bytes())
}

/// The files under `root` holding the canary.
fn holding_canary(root: &Path) -> Vec<PathBuf> {
    contents(root)
        .into_iter()
        .filter(|(_, b)| holds(b, CANARY))
        .map(|(p, _)| p)
        .collect()
}

/// `addr`'s newest log, read whole; `None` when heph holds none.
async fn log_text(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Option<String>> {
    let Some(log) = engine
        .open_log(&parse_addr(addr)?, &LogOptions::default())
        .await?
    else {
        return Ok(None);
    };
    let mut s = String::new();
    log.reader()?.read_to_string(&mut s)?;
    Ok(Some(s))
}

/// The fetch sandboxes the engines of this process keep under `home`.
fn kept_fetch_sandboxes(home: &Path) -> Vec<PathBuf> {
    let root = home
        .join("auth")
        .join("fetch")
        .join(std::process::id().to_string());
    // The pid directory also holds the engines' `.lock`, which is no sandbox.
    std::fs::read_dir(root).map_or_else(
        |_| Vec::new(),
        |rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| e.path())
                .collect()
        },
    )
}

/// The fetch writes no run log, and the logs of the consumers it served hold
/// the material scrubbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_the_log() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    scenario(&ws.engine, &ctl).await;
    assert!(
        !ws.engine.log_readable(&parse_addr("//auth:t")?).await,
        "the fetch has no log"
    );
    for addr in ["//app:ok", "//app:bad"] {
        let log = log_text(&ws.engine, addr).await?.expect("a consumer's log");
        assert!(
            log.contains(&format!("{CONTROL} token=[redacted]")),
            "{addr}: {log}"
        );
        assert_clean(&format!("{addr}'s log"), &log);
    }
    let runs = ws.engine.home.join("runs");
    assert_eq!(holding_canary(&runs), Vec::<PathBuf>::new(), "runs/");
    Ok(())
}

/// The fetch has no failure slot. One consumer fails because the fetch failed,
/// and one fails while it holds the material. The slots of both hold none of
/// the material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_the_failure_slot() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    let runs = scenario(&ws.engine, &ctl).await;
    let slots = ws.engine.failure_slots();
    assert!(!slots.slot_dir(&parse_addr("//auth:t")?).exists());
    // The success of `//app:ok` removed its slot. The record of its failed run
    // is in that run.
    let bad = slots.slot_dir(&parse_addr("//app:bad")?);
    let files = contents(&bad);
    assert!(
        files.iter().any(|(_, b)| holds(b, CONTROL)),
        "the slot holds the run's log: {files:?}"
    );
    assert_eq!(
        holding_canary(&bad),
        Vec::<PathBuf>::new(),
        "//app:bad's slot"
    );
    assert_eq!(
        holding_canary(&ws.engine.home.join("failures")),
        Vec::<PathBuf>::new(),
        "failures/"
    );
    for run in &runs {
        assert_clean("a run's records", &serde_json::to_string(&run.entries)?);
    }
    Ok(())
}

/// No event of any of the runs holds the material. `events.ndjson`, the
/// session store and hook plugins read these events.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_session_events() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    let runs = scenario(&ws.engine, &ctl).await;
    let mut saw_failure = false;
    for run in &runs {
        for ev in &run.events {
            let json = serde_json::to_string(ev)?;
            saw_failure |= json.contains("the fetch failed holding");
            assert_clean("an event", &json);
        }
    }
    assert!(saw_failure, "an event carries the fetch's failure");
    Ok(())
}

/// The TUI's failure boxes, its end-of-run report and the spotlight line
/// computed from the events hold no material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_the_tui() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    let runs = scenario(&ws.engine, &ctl).await;
    let boxes: String = runs.iter().map(|r| r.boxes.as_str()).collect();
    assert!(boxes.contains("//app:ok"), "{boxes}");
    assert!(boxes.contains("//app:bad"), "{boxes}");
    assert_clean("the boxes", &boxes);
    for run in &runs {
        assert_clean("the report", &run.report);
        let mut fold = heph::tui::progress::BuildState::new();
        for ev in &run.events {
            fold.apply(ev);
        }
        let at = run.events.last().map_or(0, |ev| ev.at_unix_ms);
        let spot = fold.spotlight(at).map(|s| s.text()).unwrap_or_default();
        assert_clean("the spotlight", &spot);
    }
    Ok(())
}

/// Nothing in the local cache (its database and blobs, decoded) or the remote
/// one holds the material. The consumer's cached log and output are there, so
/// the search read them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_any_cache() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    let remote = tempfile::tempdir()?;
    let engine = crate::common::build_engine(
        ws.dir.path(),
        &format!("file://{}", remote.path().display()),
    );
    scenario(&engine, &ctl).await;
    let cache = engine.home.join("cache");
    drop(engine);
    for (what, root) in [
        ("the local cache", cache.as_path()),
        ("the remote", remote.path()),
    ] {
        assert!(
            contents(root).iter().any(|(_, b)| holds(b, CONTROL)),
            "{what} holds the consumer's entry"
        );
        assert_eq!(holding_canary(root), Vec::<PathBuf>::new(), "{what}");
    }
    Ok(())
}

/// While the fetch is in flight and has printed the material, it has no live
/// run, and nothing under the home holds the material. Once the fetch is done,
/// the consumer's run log (the tee) holds the material scrubbed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_the_live_run_registry() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    touch(&ctl.hold);
    let watch = async {
        while !ctl.started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let cred = parse_addr("//auth:t")?;
        assert!(
            !ws.engine.log_readable(&cred).await,
            "no live run is the fetch's"
        );
        assert_eq!(
            holding_canary(&ws.engine.home),
            Vec::<PathBuf>::new(),
            "the home, mid-fetch"
        );
        touch(&ctl.go);
        anyhow::Ok(())
    };
    let (ran, watched) = tokio::join!(run(&ws.engine, "//app:ok"), watch);
    watched?;
    assert!(ran.res.is_ok(), "{:?}", ran.entries);
    for ev in &ran.events {
        assert_clean("an event", &serde_json::to_string(ev)?);
    }
    let log = log_text(&ws.engine, "//app:ok").await?.expect("the log");
    assert!(
        log.contains(&format!("{CONTROL} token=[redacted]")),
        "{log}"
    );
    assert_clean("the tee", &log);
    Ok(())
}

/// `heph inspect failure --json` holds no material, neither for a consumer that
/// fails because the fetch failed, nor for one that fails while it holds the
/// material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_inspect_failure() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    touch(&ctl.fail);
    // A consumer that is never run again keeps the fetch's failure.
    run(&ws.engine, "//app:bad").await;
    let json = inspect_json(&ws.engine, "//app:bad")?;
    assert!(json.contains("the fetch failed holding"), "{json}");
    assert_clean("inspect failure of the fetch's failure", &json);
    std::fs::remove_file(&ctl.fail)?;
    run(&ws.engine, "//app:bad").await;
    let json = inspect_json(&ws.engine, "//app:bad")?;
    assert!(json.contains("exit"), "{json}");
    assert_clean("inspect failure of the consumer's failure", &json);
    assert_eq!(inspect_json(&ws.engine, "//auth:t")?.trim(), "null");
    Ok(())
}

/// The log artifact in the consumer's cache entry holds the material scrubbed.
/// That holds when the next engine reads it through the log API, and for the
/// uploaded copy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_a_cache_entry_log_artifact() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    let remote = tempfile::tempdir()?;
    let uri = format!("file://{}", remote.path().display());
    let engine = crate::common::build_engine(ws.dir.path(), &uri);
    let ok = run(&engine, "//app:ok").await;
    assert!(ok.res.is_ok(), "{:?}", ok.entries);
    drop(engine);
    let next = crate::common::build_engine(ws.dir.path(), &uri);
    let log = log_text(&next, "//app:ok").await?.expect("the cached log");
    assert!(
        log.contains(&format!("{CONTROL} token=[redacted]")),
        "{log}"
    );
    assert_clean("the cached log", &log);
    let uploaded: Vec<_> = contents(remote.path())
        .into_iter()
        .filter(|(_, b)| holds(b, &format!("{CONTROL} token=")))
        .collect();
    assert!(!uploaded.is_empty(), "the log was uploaded");
    for (path, bytes) in uploaded {
        assert!(holds(&bytes, "token=[redacted]"), "{}", path.display());
        assert!(!holds(&bytes, CANARY), "{}", path.display());
    }
    Ok(())
}

/// Under `--keep-failed-sandboxes`, the failed fetch's sandbox is removed with
/// the engine, since the fetch wrote the material into it. The kept sandbox of
/// a consumer that failed while it held the material has none of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn material_never_reaches_a_kept_failed_sandbox() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace_with(Workspace::keeping_failed_sandboxes(), &ctl, "5m");
    let engine = ws.reopen()?;
    touch(&ctl.fail);
    let failed = run(&engine, "//app:ok").await;
    assert!(failed.res.is_err());
    let fetch = kept_fetch_sandboxes(&engine.home);
    assert_eq!(fetch.len(), 1, "{fetch:?}");
    // The fetch did write the material where it ran. Without this check, the
    // test could pass with nothing to remove.
    assert!(
        fetch.iter().all(|d| d.join("written").exists()),
        "{fetch:?}"
    );
    std::fs::remove_file(&ctl.fail)?;
    let bad = run(&engine, "//app:bad").await;
    assert_eq!(bad.entry("//app:bad")["outcome"], "failed");
    let sandbox = crate::failure_slot::sandbox_dir(&engine, "app", "bad");
    assert!(sandbox.is_dir(), "kept: {}", sandbox.display());
    assert_eq!(
        holding_canary(&sandbox),
        Vec::<PathBuf>::new(),
        "the kept sandbox"
    );
    let home = engine.home.to_path_buf();
    drop(engine);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while fetch.iter().any(|d| d.exists()) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for d in &fetch {
        assert!(!d.exists(), "the fetch sandbox is removed: {}", d.display());
    }
    assert_eq!(
        holding_canary(&home.join("sandbox")),
        Vec::<PathBuf>::new(),
        "every kept sandbox"
    );
    Ok(())
}

/// A fetch that hangs is stopped at its source's `timeout`, long before
/// [`BOUND`]. The failure names the timeout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hung_acquire_is_bounded() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace_with(Workspace::new(), &ctl, "1s");
    touch(&ctl.hang);
    let started = std::time::Instant::now();
    let run = run(&ws.engine, "//app:ok").await;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "{:?}",
        started.elapsed()
    );
    let err = run.entry("//app:ok")["error"].to_string();
    assert!(
        err.contains(&format!("`{CLI}` timed out after 1s")),
        "{err}"
    );
    let pid = std::fs::read_to_string(&ctl.pid)?;
    assert_gone(pid.trim()).await;
    Ok(())
}

/// Ctrl-C while the fetch runs cancels the request and kills the fetch's
/// child.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_acquire_kills_its_child() -> anyhow::Result<()> {
    let ctl = Ctl::new();
    let ws = workspace(&ctl);
    touch(&ctl.hang);
    let run = tokio::time::timeout(
        BOUND,
        run_json_cancel_on_file(&ws.engine, &m("//app:ok"), &["--json"], &ctl.pid),
    )
    .await
    .expect("the cancelled run ends");
    let err = run.res.as_ref().expect_err("cancelled");
    assert!(heph::commands::errors::is_cancelled(err), "{err:#}");
    let pid = std::fs::read_to_string(&ctl.pid)?;
    assert_gone(pid.trim()).await;
    Ok(())
}

/// Wait, bounded, until no process is `pid`.
async fn assert_gone(pid: &str) {
    let alive = || {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while alive() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!alive(), "the fetch's child {pid} still runs");
}
