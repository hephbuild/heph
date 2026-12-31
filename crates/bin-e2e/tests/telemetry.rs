//! The telemetry hand-off between processes: a command spools its event and
//! exits. The detached `heph __telemetry-flush` that it started outlives it and
//! sends the spool.
//!
//! An in-process test cannot cover this. The flusher is the shipped binary, which
//! executes itself again in a new session and outlives its parent. The opt-outs are
//! decided in `main`, which no linked test runs.
//!
//! Nothing here can reach PostHog. A run can send when telemetry is on, or when it
//! is opted out and a spool is left over, which is sent once. Every such run sets
//! `HEPH_TELEMETRY_ENDPOINT` to a loopback address: a sink that the test serves, or
//! a port that nothing listens on.

mod common;

use common::{BASE_CONFIG, Dist, Workspace, describe};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The env vars that tell heph it runs on CI (`telemetry::CI_ENV_VARS`). On CI,
/// telemetry flushes synchronously and starts no flusher. The CI that runs these
/// tests sets some of them, so every run here clears them all.
const CI_ENV_VARS: &[&str] = &[
    "CI",
    "CONTINUOUS_INTEGRATION",
    "BUILD_NUMBER",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "CIRCLECI",
    "TRAVIS",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "BUILDKITE",
    "DRONE",
    "APPVEYOR",
    "BITBUCKET_BUILD_NUMBER",
    "TF_BUILD",
    "CODEBUILD_BUILD_ID",
];

/// A loopback port nothing listens on (discard): a flush to it fails at once.
const DEAD_ENDPOINT: &str = "http://127.0.0.1:9";

/// How many spooled events make a flush due (`telemetry::FLUSH_AT_EVENTS`).
const FLUSH_AT_EVENTS: usize = 50;

/// `ws.cmd` with telemetry on, off CI, pointed at `endpoint`.
fn telemetry_cmd(ws: &Workspace, dist: &Dist, args: &[&str], endpoint: &str) -> Command {
    let mut cmd = ws.cmd(dist, args);
    cmd.env_remove("HEPH_DISABLE_TELEMETRY")
        .env_remove("XDG_CONFIG_HOME")
        .env("HEPH_TELEMETRY_ENDPOINT", endpoint)
        .stdin(Stdio::null());
    for var in CI_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd
}

fn spool(ws: &Workspace) -> PathBuf {
    ws.home().join(".config/heph/telemetry-spool.db")
}

/// `heph tool telemetry status --json`, parsed.
fn status(ws: &Workspace, dist: &Dist, endpoint: &str) -> serde_json::Value {
    let out = telemetry_cmd(
        ws,
        dist,
        &["tool", "telemetry", "status", "--json"],
        endpoint,
    )
    .output()
    .expect("spawn heph tool telemetry status");
    assert!(out.status.success(), "{}", describe(&out));
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("{e}: {}", describe(&out)))
        .expect("status --json prints one JSON object")
}

/// Read one HTTP request from `stream` and return its body, by `Content-Length`.
fn read_request(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .expect("read timeout");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let n = stream.read(&mut chunk).expect("read request");
        assert!(n > 0, "connection closed mid-headers");
        buf.extend_from_slice(chunk.get(..n).expect("chunk"));
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(buf.get(..header_end).expect("head")).to_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .ok_or_else(|| format!("no content-length in:\n{head}"))
        .expect("a content-length header")
        .trim()
        .parse()
        .expect("content-length");
    while buf.len() < header_end + len {
        let n = stream.read(&mut chunk).expect("read body");
        assert!(n > 0, "connection closed mid-body");
        buf.extend_from_slice(chunk.get(..n).expect("chunk"));
    }
    buf.get(header_end..header_end + len)
        .expect("body")
        .to_vec()
}

/// PostHog capture v1's answer to `body`: an `ok` verdict for every event in the
/// batch. Only the verdict confirms an event; a bare `200` confirms nothing.
fn persisted_reply(body: &[u8]) -> Vec<u8> {
    let batch: serde_json::Value = serde_json::from_slice(body).expect("batch json");
    let results: serde_json::Map<String, serde_json::Value> = batch
        .get("batch")
        .and_then(serde_json::Value::as_array)
        .expect("a batch request")
        .iter()
        .map(|e| {
            let uuid = e
                .get("uuid")
                .and_then(serde_json::Value::as_str)
                .expect("an event uuid")
                .to_string();
            (uuid, serde_json::json!({ "result": "ok" }))
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({ "results": results })).expect("reply json")
}

/// A fake PostHog on loopback. It gives each request body to the test and answers
/// `200` with every event persisted. It holds the first request unanswered until
/// the test releases it.
struct Sink {
    url: String,
    bodies: mpsc::Receiver<Vec<u8>>,
    release_first: mpsc::Sender<()>,
}

impl Sink {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind sink");
        let url = format!("http://{}", listener.local_addr().expect("sink addr"));
        let (body_tx, bodies) = mpsc::channel();
        let (release_first, release_rx) = mpsc::channel::<()>();
        // Detached: it blocks in `accept` until the test process exits.
        std::thread::spawn(move || {
            let mut first = true;
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let body = read_request(&mut stream);
                let reply = persisted_reply(&body);
                if body_tx.send(body).is_err() {
                    return;
                }
                if std::mem::take(&mut first) && release_rx.recv().is_err() {
                    return;
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.len()
                );
                drop(stream.write_all(head.as_bytes()));
                drop(stream.write_all(&reply));
            }
        });
        Self {
            url,
            bodies,
            release_first,
        }
    }
}

/// `(pid, ppid, command)` for every process on the host.
fn processes() -> Vec<(u32, u32, String)> {
    let out = Command::new("ps")
        // `-ww`: never truncate the command line to a terminal width.
        .args(["-A", "-ww", "-o", "pid=,ppid=,command="])
        .output()
        .expect("spawn ps");
    assert!(out.status.success(), "{}", describe(&out));
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let pid = it.next()?.parse().ok()?;
            let ppid = it.next()?.parse().ok()?;
            Some((pid, ppid, it.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

/// The whole hand-off. The command that makes the flush due exits without waiting.
/// The flusher it started still runs after it, sends the spooled events and starts
/// no supervisor. Once the test answers its request, it records a successful flush.
#[test]
fn the_flusher_outlives_the_command_and_sends_the_spool() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let sink = Sink::start();

    // Each command spools one event; the one that brings the spool to a full
    // batch finds the flush due and starts the flusher.
    for i in 1..=FLUSH_AT_EVENTS {
        let started = Instant::now();
        let out = telemetry_cmd(&ws, &dist, &["version"], &sink.url)
            .output()
            .expect("spawn heph version");
        assert!(out.status.success(), "run {i}: {}", describe(&out));
        // The sink holds the flusher's request until after this loop. So a
        // command that waited for its flusher would take the flusher's full 30 s
        // deadline here.
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "run {i} waited for the flusher: {:?}",
            started.elapsed()
        );
    }

    let body = sink
        .bodies
        .recv_timeout(Duration::from_secs(30))
        .expect("the flusher never posted to the sink");
    let batch: serde_json::Value = serde_json::from_slice(&body).expect("batch json");
    let events = batch["batch"].as_array().expect("a capture batch request");
    assert_eq!(events.len(), FLUSH_AT_EVENTS, "one full batch: {batch}");
    for e in events {
        assert_eq!(e["event"], "cli_command", "{e}");
        assert_eq!(e["properties"]["command"], "version", "{e}");
    }

    // Every command has exited. The flusher still runs and waits for the answer to
    // its request. It must have started no child, and so no `__supervisor` sidecar.
    let ws_name = ws
        .root()
        .file_name()
        .expect("workspace dir name")
        .to_string_lossy()
        .into_owned();
    let procs = processes();
    let flusher = procs
        .iter()
        .find(|(_, _, cmd)| cmd.contains("__telemetry-flush") && cmd.contains(&ws_name))
        .unwrap_or_else(|| panic!("no flusher for {ws_name} among:\n{procs:#?}"));
    let children: Vec<_> = procs
        .iter()
        .filter(|(_, ppid, _)| *ppid == flusher.0)
        .collect();
    assert!(
        children.is_empty(),
        "the flusher started children: {children:?}"
    );

    sink.release_first.send(()).expect("release the flusher");

    // Once answered, the flusher deletes what it sent and records the outcome.
    // Each `status` poll spools one more event, which the same flusher sends if it
    // is still draining. So `pending_events` ends at the poll count or lower, never
    // at the full batch.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut polls = 0;
    let last = loop {
        let s = status(&ws, &dist, &sink.url);
        polls += 1;
        if s["last_flush_ok"] == true {
            break s;
        }
        assert!(
            Instant::now() < deadline,
            "the flusher never recorded a successful flush: {s:#}"
        );
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(last["last_flush_ms"].is_i64(), "{last:#}");
    assert!(
        last["pending_events"].as_u64().expect("pending") <= polls,
        "the sent batch is still spooled: {last:#}"
    );
    assert_eq!(last["endpoint_overridden"], true, "{last:#}");
    assert_eq!(last["flush_mode"], "detached", "{last:#}");
}

/// With `HEPH_DISABLE_TELEMETRY` set and nothing spooled, `heph __telemetry-flush`
/// exits 0, prints nothing, and leaves no config dir, spool or lock under `HOME`.
/// `main` dispatches it before logging, clap and the supervisor, and an opted-out
/// flush with no spool on disk creates nothing.
#[test]
fn a_disabled_flusher_does_nothing() {
    let dist = Dist::locate();
    let home = tempfile::tempdir().expect("home tempdir");
    let cwd = tempfile::tempdir().expect("cwd tempdir");

    let out = Command::new(dist.heph())
        .arg("__telemetry-flush")
        .current_dir(cwd.path())
        .env("HOME", home.path())
        .env_remove("XDG_CONFIG_HOME")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .env("HEPH_TELEMETRY_ENDPOINT", DEAD_ENDPOINT)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .stdin(Stdio::null())
        .output()
        .expect("spawn heph __telemetry-flush");

    assert!(out.status.success(), "{}", describe(&out));
    assert!(out.stdout.is_empty(), "{}", describe(&out));
    assert!(out.stderr.is_empty(), "{}", describe(&out));
    for dir in [home.path(), cwd.path()] {
        let left: Vec<_> = std::fs::read_dir(dir)
            .expect("ls")
            .map(|e| e.expect("entry").path())
            .collect();
        assert!(left.is_empty(), "the flusher wrote {left:?}");
    }
}

/// Spool one event with telemetry on. One event never makes a flush due, and the
/// endpoint is a dead loopback port.
fn seed_spool(ws: &Workspace, dist: &Dist) {
    let out = telemetry_cmd(ws, dist, &["version"], DEAD_ENDPOINT)
        .output()
        .expect("spawn heph version");
    assert!(out.status.success(), "{}", describe(&out));
    assert!(spool(ws).exists(), "no spool after a telemetry-on run");
}

/// The spool's files still on disk: the spool and its `-wal`/`-shm` files.
fn spool_files_left(path: &Path) -> Vec<String> {
    let dir = path.parent().expect("config dir");
    std::fs::read_dir(dir)
        .expect("ls config dir")
        .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("telemetry-spool.db"))
        .collect()
}

/// Wait for the detached opt-out flusher to delete the spool. It does so within its
/// 35 s watchdog, whether or not its send succeeded.
fn await_spool_gone(path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(40);
    loop {
        let left = spool_files_left(path);
        if left.is_empty() {
            return;
        }
        assert!(Instant::now() < deadline, "spool left behind: {left:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// After an opt-out with `HEPH_DISABLE_TELEMETRY`, the detached flusher sends once
/// what was spooled while telemetry was on, then deletes the spool. The opted-out
/// command does not wait for the send.
#[test]
fn the_env_opt_out_sends_the_spool_once_then_deletes_it() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    seed_spool(&ws, &dist);
    let sink = Sink::start();
    // Answer the flusher's request as soon as it arrives.
    sink.release_first.send(()).expect("release");

    // `ws.cmd` sets `HEPH_DISABLE_TELEMETRY`; the endpoint keeps the hand-off
    // on loopback.
    let mut cmd = ws.cmd(&dist, &["version"]);
    cmd.env_remove("XDG_CONFIG_HOME")
        .env("HEPH_TELEMETRY_ENDPOINT", &sink.url)
        .stdin(Stdio::null());
    for var in CI_ENV_VARS {
        cmd.env_remove(var);
    }
    let out = cmd.output().expect("spawn heph version");
    assert!(out.status.success(), "{}", describe(&out));

    let body = sink
        .bodies
        .recv_timeout(Duration::from_secs(30))
        .expect("the opt-out flusher never posted to the sink");
    let batch: serde_json::Value = serde_json::from_slice(&body).expect("batch json");
    let events = batch["batch"].as_array().expect("a capture batch request");
    assert_eq!(events.len(), 1, "the one seeded event: {batch}");
    let event = events.first().expect("one event");
    assert_eq!(event["properties"]["command"], "version", "{batch}");
    await_spool_gone(&spool(&ws));
}

/// After an opt-out in the workspace config with the endpoint unreachable, the one
/// send fails and the spool is still deleted.
#[test]
fn the_config_opt_out_deletes_the_spool_when_the_send_fails() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    seed_spool(&ws, &dist);

    ws.config(&format!("{BASE_CONFIG}telemetry:\n  enabled: false\n"))
        .expect("config");
    let out = telemetry_cmd(&ws, &dist, &["version"], DEAD_ENDPOINT)
        .output()
        .expect("spawn heph version");
    assert!(out.status.success(), "{}", describe(&out));
    await_spool_gone(&spool(&ws));
}
