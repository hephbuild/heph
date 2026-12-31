//! The closure set of a remote cache that needs a credential.
//!
//! The first local miss that needs the cache walks the closure of its
//! credential: every target that the fetch of the credential can reach, over
//! every source. Those targets skip the cache until it is enabled, so nothing
//! that the fetch waits on waits on the fetch. A closure that consumes the
//! credential turns the cache off for the request, and heph reports that once,
//! with the path. The cache here is a small HTTP key-value server that refuses
//! any request without the credential's bearer.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use crate::host_paths::{HostPaths, Knobs};
use anyhow::Context as _;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::{Engine, OutputMatcher, RemoteCacheDef, ResultOptions};
use heph::htaddr::Addr;
use heph::pluginstatictarget::Target;
use htestkit::Workspace as TkWorkspace;
use std::collections::HashMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The CLI's name: on no host's PATH.
const CLI: &str = "heph-e2e-cache-cred-cli";
/// The bearer the cache accepts, which the CLI prints.
const TOKEN: &str = "tok-closure";
/// A bound on every run: a fetch that waits on itself hangs.
const BOUND: Duration = Duration::from_secs(120);

// ---------------------------------------------------------------- the cache

/// One request the cache saw.
#[derive(Debug, Clone)]
struct Seen {
    authorized: bool,
    /// Whether the credential's command had run when the request arrived.
    after_fetch: bool,
    /// The HTTP method.
    method: String,
    /// Answered 200: a `GET`/`HEAD` that found its key.
    found: bool,
}

impl Seen {
    /// An authorized write.
    fn put(&self) -> bool {
        self.authorized && self.method == "PUT"
    }
}

/// An HTTP key-value store, enough of WebDAV for object_store's `HttpStore`.
struct Cache {
    uri: String,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Cache {
    /// `ran` is the file the credential's CLI appends to.
    fn start(ran: PathBuf) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let uri = format!("http://{}/cache", listener.local_addr().expect("addr"));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let store: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::default();
        std::thread::spawn({
            let seen = Arc::clone(&seen);
            move || {
                for stream in listener.incoming().flatten() {
                    let (seen, store, ran) = (Arc::clone(&seen), Arc::clone(&store), ran.clone());
                    std::thread::spawn(move || {
                        // The client may drop its connection.
                        if serve(stream, &seen, &store, &ran).is_err() {}
                    });
                }
            }
        });
        Self { uri, seen }
    }

    fn def(&self, name: &str, credential: &str) -> RemoteCacheDef {
        RemoteCacheDef {
            name: name.into(),
            uri: self.uri.clone(),
            read: true,
            write: true,
            concurrency: 4,
            endpoint: None,
            region: None,
            credential: Some(heph::htaddr::parse_addr(credential).expect("credential addr")),
        }
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("seen").clone()
    }
}

fn serve(
    stream: TcpStream,
    seen: &Mutex<Vec<Seen>>,
    store: &Mutex<HashMap<String, Vec<u8>>>,
    ran: &Path,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        reader.read_line(&mut h)?;
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0usize);
    let mut body = vec![0; len];
    reader.read_exact(&mut body)?;
    let authorized = headers.get("authorization").map(String::as_str)
        == Some(format!("Bearer {TOKEN}").as_str());
    let after_fetch = ran.exists();
    let (status, out): (&str, Vec<u8>) = if !authorized {
        ("401 Unauthorized", Vec::new())
    } else {
        let mut store = store
            .lock()
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        match method.as_str() {
            "GET" | "HEAD" => match store.get(&path) {
                Some(b) => ("200 OK", b.clone()),
                None => ("404 Not Found", Vec::new()),
            },
            "PUT" => {
                store.insert(path.clone(), body);
                ("201 Created", Vec::new())
            }
            "DELETE" => {
                store.remove(&path);
                ("204 No Content", Vec::new())
            }
            "MKCOL" => ("201 Created", Vec::new()),
            "PROPFIND" => {
                let prefix = path.trim_end_matches('/');
                let entries: String = store
                    .iter()
                    .filter(|(k, _)| k.starts_with(prefix))
                    .map(|(k, v)| {
                        format!(
                            "<response><href>{k}</href><propstat><prop>\
                             <getlastmodified>Thu, 01 Jan 1970 00:00:00 GMT</getlastmodified>\
                             <getcontentlength>{}</getcontentlength><resourcetype/></prop>\
                             <status>HTTP/1.1 200 OK</status></propstat></response>",
                            v.len()
                        )
                    })
                    .collect();
                if entries.is_empty() {
                    ("404 Not Found", Vec::new())
                } else {
                    (
                        "207 Multi-Status",
                        format!("<multistatus xmlns=\"DAV:\">{entries}</multistatus>").into_bytes(),
                    )
                }
            }
            _ => ("405 Method Not Allowed", Vec::new()),
        }
    };
    seen.lock()
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .push(Seen {
            authorized,
            after_fetch,
            method: method.clone(),
            found: status.starts_with("200"),
        });
    let mut stream = stream;
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nLast-Modified: Thu, 01 Jan 1970 00:00:00 GMT\r\n\
         ETag: \"{}\"\r\nConnection: close\r\n\r\n",
        out.len(),
        out.len()
    )?;
    if method != "HEAD" {
        stream.write_all(&out)?;
    }
    stream.flush()
}

// ---------------------------------------------------------------- fixtures

/// Lines in `path`; 0 when it does not exist.
fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// The counters the fixture's targets append to.
struct Counters {
    /// One line per run of the credential's CLI.
    ran: PathBuf,
    /// One line per build of `//tools:dep`.
    dep_built: PathBuf,
}

/// `//tools:cli`, whose output is [`CLI`] printing `{"token": TOKEN}`, built
/// from `//tools:dep` (plus `dep_extra` on the dep's target); `//auth:cache`,
/// whose one source runs it; and `//app:a1`..`a4` under `//app:all`.
fn write_fixture(ws: &TkWorkspace, counters: &Counters, dep_extra: &str, slow_cli: bool) {
    let sleep = if slow_cli { "sleep 2\n" } else { "" };
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\n{sleep}echo x >> '{ran}'\nprintf '{{\"token\":\"{TOKEN}\"}}'\n",
            ran = counters.ran.display()
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh", "d": ":dep"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
target(name = "dep", driver = "bash", out = "dep.txt", {dep_extra}
       run = "echo x >> {dep_built}; echo dep > $OUT")
"#,
            dep_built = counters.dep_built.display()
        ),
    );
    write_credential(ws, "cache", TOOL_SOURCE);
    write_apps(ws);
}

/// The exec source running [`CLI`] from `//tools:cli`.
const TOOL_SOURCE: &str =
    r#"heph.auth.exec(["CLI"], fields = {"token": "token"}, tools = ["//tools:cli"])"#;

/// `//auth:<name>` with `sources` (where `CLI` stands for [`CLI`]).
fn write_credential(ws: &TkWorkspace, name: &str, sources: &str) {
    let sources = sources.replace("\"CLI\"", &format!("\"{CLI}\""));
    let existing = std::fs::read_to_string(ws.dir.path().join("auth/BUILD")).unwrap_or_default();
    let others: String = existing
        .split("\n\n")
        .filter(|t| !t.contains(&format!("name = \"{name}\"")) && !t.trim().is_empty())
        .map(|t| format!("{t}\n\n"))
        .collect();
    ws.write_build_file(
        "auth",
        &format!(
            r#"{others}target(name = "{name}", driver = "auth.credential", sources = [{sources}],
       present = {{"env": {{"T": "${{token}}"}}}})

"#
        ),
    );
}

fn write_apps(ws: &TkWorkspace) {
    ws.write_build_file(
        "app",
        r#"[target(name = "a%d" % i, driver = "bash", out = "o%d.txt" % i, run = "echo $RANDOM$RANDOM > $OUT") for i in range(1, 5)]
target(name = "all", driver = "bash", out = "all.txt",
       deps = [":a1", ":a2", ":a3", ":a4"], run = "cat $SRC > $OUT")
"#,
    );
}

fn addr(s: &str) -> Addr {
    heph::htaddr::parse_addr(s).expect("addr")
}

/// Run `target` on `engine` in a request of its own, under [`BOUND`], and
/// return the request's `credential` closure set.
async fn run(
    engine: &Arc<Engine>,
    target: &str,
    credential: &str,
    force: bool,
) -> anyhow::Result<Option<Vec<Addr>>> {
    run_in(engine, engine.new_state(), target, credential, force).await
}

/// [`run`] in `rs`, which it drains.
async fn run_in(
    engine: &Arc<Engine>,
    rs: Arc<heph::engine::request_state::RequestState>,
    target: &str,
    credential: &str,
    force: bool,
) -> anyhow::Result<Option<Vec<Addr>>> {
    tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result_addr(
            rs.clone(),
            &addr(target),
            OutputMatcher::All,
            &ResultOptions {
                force,
                ..ResultOptions::default()
            },
        ),
    )
    .await
    .context("the run hung")??;
    drain(rs.clone()).await?;
    Ok(rs.cache_closure(&addr(credential)))
}

/// Wait, within [`BOUND`], for the request's background uploads.
async fn drain(rs: Arc<heph::engine::request_state::RequestState>) -> anyhow::Result<()> {
    let pending = rs.bg_pending();
    drop(rs);
    until("the background uploads drained", || {
        pending.load(std::sync::atomic::Ordering::Acquire) == 0
    })
    .await
}

fn state(engine: &Engine, cache: &str) -> heph::engine::cache_credential::CacheCredentialState {
    engine
        .remote_caches()
        .credential_state(cache)
        .expect("a credentialed cache")
}

fn enabled(engine: &Engine, cache: &str) -> bool {
    state(engine, cache) == heph::engine::cache_credential::CacheCredentialState::Enabled
}

/// Warnings logged while `fut` runs on this (current-thread) runtime.
async fn capture_warnings<F: std::future::Future>(fut: F) -> (F::Output, String) {
    capture_log(tracing_subscriber::filter::LevelFilter::WARN, fut).await
}

/// What is logged at `level` and above while `fut` runs on this
/// (current-thread) runtime.
pub(crate) async fn capture_log<F: std::future::Future>(
    level: tracing_subscriber::filter::LevelFilter,
    fut: F,
) -> (F::Output, String) {
    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Captured {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let log = Captured::default();
    let writer = log.clone();
    let out = {
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let _guard = hcore::blocking::set_default(
            &tracing_subscriber::fmt()
                .with_writer(move || writer.clone())
                .with_ansi(false)
                .with_max_level(level)
                .finish()
                .into(),
        );
        fut.await
    };
    let text = String::from_utf8_lossy(&log.0.lock().expect("log")).into_owned();
    (out, text)
}

/// A fixture: the workspace, its counters and its cache.
struct Fixture {
    ws: Workspace,
    counters: Counters,
    cache: Cache,
    /// Holds the counters, which the cache reads before the workspace exists.
    _dir: tempfile::TempDir,
}

/// The fixture with one cache, `shared` on `//auth:cache`, and the caches
/// `extra` names on the same server.
fn setup_with(dep_extra: &str, slow_cli: bool, extra: &[(&str, &str)]) -> Fixture {
    let dir = tempfile::tempdir().expect("counters dir");
    let counters = Counters {
        ran: dir.path().join("cli-ran"),
        dep_built: dir.path().join("dep-built"),
    };
    let cache = Cache::start(counters.ran.clone());
    let mut defs = vec![cache.def("shared", "//auth:cache")];
    defs.extend(extra.iter().map(|(name, cred)| cache.def(name, cred)));
    let ws = Workspace::with_remote_caches(defs);
    write_fixture(&ws, &counters, dep_extra, slow_cli);
    Fixture {
        ws,
        counters,
        cache,
        _dir: dir,
    }
}

fn setup(dep_extra: &str) -> Fixture {
    setup_with(dep_extra, false, &[])
}

// ---------------------------------------------------------------- tests

/// The tool and its dependency miss locally. They are in the closure set, so
/// they skip the cache, which is not enabled yet. The four apps cause one
/// fetch. The cache sees no request before the credential ran, and none
/// without the bearer.
#[tokio::test]
async fn a_tool_under_a_fetch_skips_the_cache_it_unlocks() -> anyhow::Result<()> {
    let f = setup("");
    let closure = run(&f.ws.engine, "//app:all", "//auth:cache", false)
        .await?
        .context("the walk ran")?;
    assert!(closure.contains(&addr("//tools:cli")), "{closure:?}");
    assert!(closure.contains(&addr("//tools:dep")), "{closure:?}");
    assert!(!closure.contains(&addr("//app:all")), "{closure:?}");
    assert_eq!(lines(&f.counters.ran), 1, "one fetch for every app");
    assert_eq!(lines(&f.counters.dep_built), 1);
    assert!(enabled(&f.ws.engine, "shared"));
    let skips =
        f.ws.engine
            .remote_caches()
            .credential_skips("shared")
            .context("skips")?;
    assert!(skips.closure >= 2, "{skips:?}");
    let seen = f.cache.seen();
    assert!(!seen.is_empty(), "the apps looked in the enabled cache");
    assert!(
        seen.iter().all(|s| s.after_fetch && s.authorized),
        "{seen:?}"
    );
    Ok(())
}

/// A dependency of the tool names the cache credential, and the walk finds it.
/// The cache is off for the run, reported once with the path. The build goes on
/// and the credential never runs.
#[tokio::test]
async fn a_cache_closure_cycle_is_reported_once() -> anyhow::Result<()> {
    let f = setup(r#"credentials = ["//auth:cache"],"#);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = f.ws.engine.new_state_with_events(false, Some(tx));
    let (closure, log) =
        capture_warnings(run_in(&f.ws.engine, rs, "//app:all", "//auth:cache", false)).await;
    assert_eq!(closure?, Some(Vec::new()), "a failed walk keeps no set");
    let path = "//auth:cache → //tools:cli → //tools:dep → //auth:cache";
    assert_eq!(log.matches(path).count(), 1, "{log}");
    let mut disabled = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let heph::engine::event::BuildEventKind::RemoteCacheDisabled {
            cache,
            credential,
            phase,
            reason,
            remedy,
        } = e.kind
        {
            disabled.push((cache, credential, phase.as_str(), reason, remedy));
        }
    }
    assert_eq!(disabled.len(), 1, "one disabled event: {disabled:?}");
    let (cache, credential, phase, reason, remedy) = &disabled[0];
    assert_eq!(
        (cache.as_str(), credential.as_str(), *phase),
        ("shared", "//auth:cache", "closure")
    );
    assert!(reason.contains(path), "the event names the path: {reason}");
    assert!(
        remedy.is_empty(),
        "signing in cannot fix a cycle: {remedy:?}"
    );
    assert_eq!(lines(&f.counters.ran), 0);
    assert!(f.cache.seen().is_empty(), "{:?}", f.cache.seen());
    let skips =
        f.ws.engine
            .remote_caches()
            .credential_skips("shared")
            .context("skips")?;
    assert!(skips.closure_failed >= 1, "{skips:?}");
    Ok(())
}

// -------------------------------------------------------------- fetch_cycles

/// What the warning for a closure that consumes its credential says.
const CYCLE: &str = "is needed to fetch itself";
/// What the warning for a closure that cannot be resolved says.
const UNRESOLVED: &str = "could not be resolved";

/// `<root>/<name>.json` holding the bearer, and a file source reading it.
fn file_source(ws: &TkWorkspace, name: &str) -> String {
    let path = ws.dir.path().join(format!("{name}.json"));
    std::fs::write(&path, format!(r#"{{"token":"{TOKEN}"}}"#)).expect("write material");
    format!(
        r#"heph.auth.file("{}", fields = {{"token": "token"}})"#,
        path.display()
    )
}

/// Run `//app:all` in a request of its own. The cache is off for it, and one
/// warning names the cycle with `path`. The credential never ran, the cache saw
/// nothing, and the build went on.
async fn assert_cycle(f: &Fixture, path: &str) -> anyhow::Result<()> {
    let (closure, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache", false)).await;
    assert_eq!(closure?, Some(Vec::new()), "a failed walk keeps no set");
    assert_eq!(log.matches(CYCLE).count(), 1, "{log}");
    assert_eq!(log.matches(path).count(), 1, "want {path} in: {log}");
    assert_eq!(lines(&f.counters.ran), 0);
    assert!(f.cache.seen().is_empty(), "{:?}", f.cache.seen());
    assert!(!enabled(&f.ws.engine, "shared"));
    Ok(())
}

/// Run `//app:all` in a request of its own. No cycle is reported, the credential
/// ran once and the cache is on. Returns the closure set.
async fn assert_fetched(f: &Fixture) -> anyhow::Result<Vec<Addr>> {
    let (closure, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache", false)).await;
    let closure = closure?.context("the walk ran")?;
    assert!(!log.contains(CYCLE) && !log.contains(UNRESOLVED), "{log}");
    assert_eq!(lines(&f.counters.ran), 1, "fetched once");
    assert!(enabled(&f.ws.engine, "shared"));
    Ok(closure)
}

/// A cache credential that is its own source is a cycle.
#[tokio::test]
async fn fetch_cycles_a_credential_that_is_its_own_source() -> anyhow::Result<()> {
    let f = setup("");
    write_credential(&f.ws, "cache", r#""//auth:cache""#);
    assert_cycle(&f, "(//auth:cache → //auth:cache)").await
}

/// The cycle goes through a source's own credentials. The warning names every
/// hop.
#[tokio::test]
async fn fetch_cycles_through_a_sources_nested_credentials() -> anyhow::Result<()> {
    let f = setup("");
    write_credential(
        &f.ws,
        "cache",
        r#"heph.auth.exec(["CLI"], fields = {"token": "token"}, credentials = ["//auth:inner"])"#,
    );
    write_credential(
        &f.ws,
        "inner",
        r#"heph.auth.exec(["true"], fields = {"token": "token"}, credentials = ["//auth:cache"])"#,
    );
    assert_cycle(&f, "(//auth:cache → //auth:inner → //auth:cache)").await
}

/// The cycle goes through the deps of a target source. The warning names every
/// hop.
#[tokio::test]
async fn fetch_cycles_through_a_target_sources_deps() -> anyhow::Result<()> {
    let f = setup(r#"credentials = ["//auth:cache"],"#);
    write_credential(&f.ws, "cache", r#""//tools:cli""#);
    assert_cycle(
        &f,
        "(//auth:cache → //tools:cli → //tools:dep → //auth:cache)",
    )
    .await
}

/// Two caches that share one credential are not a cycle. The credential is
/// fetched once, and both caches are on.
#[tokio::test]
async fn fetch_cycles_two_caches_sharing_one_credential() -> anyhow::Result<()> {
    let f = setup_with("", false, &[("two", "//auth:cache")]);
    assert_fetched(&f).await?;
    assert!(enabled(&f.ws.engine, "two"));
    Ok(())
}

/// A tool that names a different credential, which no cache names, is not a
/// cycle. That credential is in the closure, and is fetched on its own edge when
/// the tool builds.
#[tokio::test]
async fn fetch_cycles_a_tool_naming_a_different_non_cache_credential() -> anyhow::Result<()> {
    let f = setup(r#"credentials = ["//auth:other"],"#);
    let other = file_source(&f.ws, "other");
    write_credential(&f.ws, "other", &other);
    let closure = assert_fetched(&f).await?;
    assert!(closure.contains(&addr("//auth:other")), "{closure:?}");
    assert_eq!(lines(&f.counters.dep_built), 1, "the tool built with it");
    Ok(())
}

/// The credentials are `//auth:cache` and `//auth:cache2`, and only the second
/// has a cycle. The warning names `//auth:cache2`, not `//auth:cache`, whose
/// cache stays on.
#[tokio::test]
async fn fetch_cycles_the_near_miss_credential_is_not_blamed() -> anyhow::Result<()> {
    let f = setup_with("", false, &[("two", "//auth:cache2")]);
    write_credential(
        &f.ws,
        "cache2",
        r#"heph.auth.exec(["CLI"], fields = {"token": "token"}, tools = ["//loop:t"])"#,
    );
    f.ws.write_build_file(
        "loop",
        r#"target(name = "t", driver = "bash", out = "t.txt", credentials = ["//auth:cache2"], run = "echo t > $OUT")
"#,
    );
    let (closure, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache2", false)).await;
    assert_eq!(closure?, Some(Vec::new()), "cache2's walk failed");
    assert_eq!(log.matches(CYCLE).count(), 1, "{log}");
    assert!(
        log.contains(
            "credential //auth:cache2 is needed to fetch itself \
             (//auth:cache2 → //loop:t → //auth:cache2)"
        ),
        "{log}"
    );
    assert!(!log.contains("credential //auth:cache is needed"), "{log}");
    assert!(enabled(&f.ws.engine, "shared"), "the near-miss is fine");
    assert!(!enabled(&f.ws.engine, "two"));
    assert_eq!(lines(&f.counters.ran), 1, "//auth:cache fetched");
    Ok(())
}

/// The cycle goes only through a source that does not win here. The walk still
/// finds it, because it covers every source. So CI and a laptop, where
/// different sources win, agree.
#[tokio::test]
async fn fetch_cycles_a_cycle_only_through_a_non_winning_source() -> anyhow::Result<()> {
    let f = setup(r#"credentials = ["//auth:cache"],"#);
    let sources = format!("{}, {TOOL_SOURCE}", file_source(&f.ws, "material"));
    write_credential(&f.ws, "cache", &sources);
    assert_cycle(
        &f,
        "(//auth:cache → //tools:cli → //tools:dep → //auth:cache)",
    )
    .await
}

/// Two tools in the closure that share a dependency are not a cycle. The shared
/// target is built once.
#[tokio::test]
async fn fetch_cycles_a_diamond() -> anyhow::Result<()> {
    let f = setup("");
    f.ws.write_build_file(
        "tools2",
        r#"target(name = "cli2", driver = "bash", out = "heph-e2e-cache-cred-cli2",
       deps = {"d": "//tools:dep"}, run = "echo true > $OUT && chmod +x $OUT")
"#,
    );
    write_credential(
        &f.ws,
        "cache",
        r#"heph.auth.exec(["CLI"], fields = {"token": "token"}, tools = ["//tools:cli", "//tools2:cli2"])"#,
    );
    let closure = assert_fetched(&f).await?;
    for t in ["//tools:cli", "//tools2:cli2", "//tools:dep"] {
        assert!(closure.contains(&addr(t)), "{t}: {closure:?}");
    }
    assert_eq!(lines(&f.counters.dep_built), 1, "the shared dep built once");
    Ok(())
}

/// `//chain:h0` → … → `//chain:h49`; the last names `//auth:cache` when
/// `cycle`. Returns the hops, in order.
fn write_chain(f: &Fixture, cycle: bool) -> Vec<String> {
    const HOPS: usize = 50;
    let mut build = String::new();
    for i in 0..HOPS {
        let edge = if i + 1 < HOPS {
            format!(r#"deps = [":h{}"], "#, i + 1)
        } else if cycle {
            r#"credentials = ["//auth:cache"], "#.to_owned()
        } else {
            String::new()
        };
        build.push_str(&format!(
            r#"target(name = "h{i}", driver = "bash", out = "h{i}.txt", {edge}run = "echo {i} > $OUT")"#
        ));
        build.push('\n');
    }
    f.ws.write_build_file("chain", &build);
    (0..HOPS).map(|i| format!("//chain:h{i}")).collect()
}

/// A chain of 50 hops without a cycle at its end is accepted.
#[tokio::test]
async fn fetch_cycles_a_50_hop_chain() -> anyhow::Result<()> {
    let f = setup(r#"deps = ["//chain:h0"],"#);
    let hops = write_chain(&f, false);
    let closure = assert_fetched(&f).await?;
    for hop in &hops {
        assert!(closure.contains(&addr(hop)), "{hop}: {closure:?}");
    }
    Ok(())
}

/// For a chain of 50 hops with a cycle at its end, the warning names all 50
/// hops.
#[tokio::test]
async fn fetch_cycles_a_50_hop_chain_with_a_cycle() -> anyhow::Result<()> {
    let f = setup(r#"deps = ["//chain:h0"],"#);
    let hops = write_chain(&f, true);
    let path = format!(
        "(//auth:cache → //tools:cli → //tools:dep → {} → //auth:cache)",
        hops.join(" → ")
    );
    assert_cycle(&f, &path).await
}

/// The walk finds a cycle through a `${read://}` edge, and the warning names that
/// hop as a read.
#[tokio::test]
async fn fetch_cycles_a_cycle_through_a_read() -> anyhow::Result<()> {
    let f = setup(r#"deps = ["//gen:reader"],"#);
    f.ws.write_build_file(
        "gen",
        r#"target(name = "reader", driver = "bash", out = "r.txt", run = "echo ${read://gen:src} > $OUT")
target(name = "src", driver = "bash", out = "s.txt", credentials = ["//auth:cache"], run = "echo s > $OUT")
"#,
    );
    assert_cycle(
        &f,
        "(//auth:cache → //tools:cli → //tools:dep → //gen:reader → \
         //gen:src (a ${read://}) → //auth:cache)",
    )
    .await
}

/// A package in the closure is missing. The cache is off for the request. The
/// warning names the package and the credential that reaches it, and does not
/// report a cycle.
#[tokio::test]
async fn fetch_cycles_a_missing_package() -> anyhow::Result<()> {
    let f = setup(r#"deps = ["//nope:x"],"#);
    let (closure, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache", false)).await;
    assert_eq!(closure?, Some(Vec::new()), "a failed walk keeps no set");
    assert!(!log.contains(CYCLE), "{log}");
    assert_eq!(log.matches(UNRESOLVED).count(), 1, "{log}");
    assert!(log.contains("//nope"), "{log}");
    assert!(log.contains("credential //auth:cache"), "{log}");
    assert_eq!(lines(&f.counters.ran), 0);
    assert!(f.cache.seen().is_empty(), "{:?}", f.cache.seen());
    Ok(())
}

// ---------------------------------------------------------- the closure set

/// The walk covers every source, whether it wins or not. Here the file source
/// wins, so the tool never builds and the CLI never runs. The tool and its
/// dependency are still in the set.
#[tokio::test]
async fn the_cache_closure_covers_non_winning_sources() -> anyhow::Result<()> {
    let f = setup("");
    let sources = format!("{}, {TOOL_SOURCE}", file_source(&f.ws, "material"));
    write_credential(&f.ws, "cache", &sources);
    let closure = run(&f.ws.engine, "//app:all", "//auth:cache", false)
        .await?
        .context("the walk ran")?;
    assert!(closure.contains(&addr("//tools:cli")), "{closure:?}");
    assert!(closure.contains(&addr("//tools:dep")), "{closure:?}");
    assert_eq!(lines(&f.counters.ran), 0, "the file source won");
    assert_eq!(lines(&f.counters.dep_built), 0, "the tool never built");
    assert!(enabled(&f.ws.engine, "shared"));
    Ok(())
}

/// The set belongs to a request and is never kept on the engine. In one
/// long-lived engine, a request after an edit of a BUILD file walks again and
/// follows the edit. The first request cannot resolve the closure. The second
/// one can, and the cache is enabled.
///
/// The edit fixes a broken package rather than removing a cycle: the
/// buildfile provider keeps a package that evaluated for its own lifetime
/// (a failed one only for the request that saw it), so no request of this
/// engine would see a cycle removed from an evaluated package.
#[tokio::test]
async fn the_closure_set_follows_a_build_file_change_in_a_long_lived_engine() -> anyhow::Result<()>
{
    let f = setup(r#"deps = ["//tools2:x"],"#);
    let tools2 = r#"target(name = "x", driver = "bash", out = "x.txt", run = "echo x > $OUT")
"#;
    f.ws.write_build_file("tools2", tools2.trim_end().trim_end_matches(')'));
    let (first, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache", false)).await;
    assert_eq!(first?, Some(Vec::new()), "the walk failed");
    assert_eq!(log.matches(UNRESOLVED).count(), 1, "{log}");
    assert!(!enabled(&f.ws.engine, "shared"));

    f.ws.write_build_file("tools2", tools2);
    // The apps are local hits now: a new target misses.
    f.ws.write_build_file(
        "app2",
        r#"target(name = "x", driver = "bash", out = "x.txt", run = "echo $RANDOM > $OUT")"#,
    );
    let (second, log) =
        capture_warnings(run(&f.ws.engine, "//app2:x", "//auth:cache", false)).await;
    let second = second?.context("the second request walked")?;
    assert!(!log.contains(UNRESOLVED), "{log}");
    assert!(second.contains(&addr("//tools2:x")), "{second:?}");
    assert_eq!(lines(&f.counters.ran), 1);
    assert!(enabled(&f.ws.engine, "shared"));
    Ok(())
}

/// `--force` on the tool, whose dependency looks in the cache, is not a cycle.
/// The dependency is in the closure set and skips the cache until it is
/// enabled, so the run does not hang.
#[tokio::test]
async fn a_forced_tool_rebuild_with_a_credentialed_cache_does_not_hang() -> anyhow::Result<()> {
    let f = setup("");
    let closure = run(&f.ws.engine, "//tools:cli", "//auth:cache", true)
        .await?
        .context("the dependency's lookup walked")?;
    assert!(closure.contains(&addr("//tools:dep")), "{closure:?}");
    assert_eq!(lines(&f.counters.dep_built), 1);
    let skips =
        f.ws.engine
            .remote_caches()
            .credential_skips("shared")
            .context("skips")?;
    assert!(skips.closure >= 1, "{skips:?}");
    Ok(())
}

/// Two requests on one engine miss at once. Neither waits on the other's fetch,
/// which it cannot see. Both finish and the cache is on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_request_does_not_block_on_a_fetch_it_cannot_see() -> anyhow::Result<()> {
    let f = setup_with("", true, &[]);
    let (a, b) = tokio::join!(
        run(&f.ws.engine, "//app:all", "//auth:cache", false),
        run(&f.ws.engine, "//app:all", "//auth:cache", false),
    );
    let (a, b) = (a?, b?);
    assert!(
        a.is_some() && b.is_some(),
        "each request walked its own set"
    );
    assert!(enabled(&f.ws.engine, "shared"));
    // Each request fetches on its own edges; the later acquire finds the
    // earlier one's material in the store.
    assert_eq!(lines(&f.counters.ran), 1);
    assert!(
        f.cache.seen().iter().all(|s| s.after_fetch && s.authorized),
        "{:?}",
        f.cache.seen()
    );
    Ok(())
}

/// A run in which every target is a local hit fetches nothing and evaluates no
/// credential package. Here that package would fail to evaluate.
#[tokio::test]
async fn a_fully_local_run_evaluates_no_credential_package() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counters = Counters {
        ran: dir.path().join("cli-ran"),
        dep_built: dir.path().join("dep-built"),
    };
    let cache = Cache::start(counters.ran.clone());
    let ws = Workspace::new();
    write_fixture(&ws, &counters, "", false);
    run(&ws.engine, "//app:all", "//auth:cache", false).await?;

    ws.write_build_file("auth", "fail(\"the credential package was evaluated\")\n");
    let engine = ws.reopen_with_remote_caches(vec![cache.def("shared", "//auth:cache")])?;
    let (closure, log) = capture_warnings(run(&engine, "//app:all", "//auth:cache", false)).await;
    assert_eq!(closure?, None, "no walk");
    assert!(log.is_empty(), "{log}");
    assert_eq!(lines(&counters.ran), 0);
    assert!(cache.seen().is_empty(), "{:?}", cache.seen());
    Ok(())
}

// ------------------------------------------------- a provider's executor

/// What the [`FaultProvider`] serving `//gen:a` and `//gen:b` does.
#[derive(Default)]
struct Gen {
    /// `get` of `//gen:b` waits for a permit here. With `build`, this holds the
    /// walk on a target that a provider builds under it. The graph learns that
    /// target's dependencies only once the test releases it.
    b_held: Option<Arc<tokio::sync::Semaphore>>,
    /// `//tools:dep` depends on a label query instead of on `//gen:a`. The
    /// generated targets are listed without their labels, so the query resolves
    /// each of them, `//gen:a` included, only to look at it.
    through_query: bool,
    /// The engine's parallelism; the machine's by default.
    parallelism: Option<usize>,
    /// `//gen:b`'s dependencies.
    b_deps: &'static [&'static str],
    /// `get` of `//gen:a` builds `//gen:b` through the executor first, during
    /// the walk.
    build: bool,
    /// `get` of `//gen:a` notes a dependency on each of these and builds none.
    /// The graph knows that it needs them, but the closure walk's set does not
    /// hold them.
    a_notes: &'static [&'static str],
    /// `get` of `//gen:a` waits for a permit here. This holds a walk that builds
    /// nothing until the test releases it.
    held: Option<Arc<tokio::sync::Semaphore>>,
    /// `//gen:d`'s dependencies.
    d_deps: &'static [&'static str],
    /// `get` of `//gen:d` waits for a permit here. `get` of `//gen:c` builds
    /// `//gen:d` through the executor, and nothing else uses either: a
    /// provider build unrelated to the walk and to the apps.
    unrelated: Option<Arc<tokio::sync::Semaphore>>,
    /// Registers the `hostpaths` driver, whose runs declare host paths.
    host_paths: Option<Arc<Knobs>>,
}

/// The fixture, but `//tools:dep` depends on `//gen:a`, which a
/// [`FaultProvider`] serves as `gen` says.
fn setup_gen(spec: &Gen) -> anyhow::Result<(TkWorkspace, Counters, Cache, tempfile::TempDir)> {
    let dir = tempfile::tempdir()?;
    let counters = Counters {
        ran: dir.path().join("cli-ran"),
        dep_built: dir.path().join("dep-built"),
    };
    let cache = Cache::start(counters.ran.clone());
    let ws = setup_gen_in(spec, &counters, &cache)?;
    Ok((ws, counters, cache, dir))
}

/// [`setup_gen`] in a workspace of its own, on `counters` and `cache`.
fn setup_gen_in(spec: &Gen, counters: &Counters, cache: &Cache) -> anyhow::Result<TkWorkspace> {
    Ok(setup_gen_logged(spec, counters, cache)?.0)
}

/// [`setup_gen_in`], and what reaches the generated targets' `get`.
fn setup_gen_logged(
    spec: &Gen,
    counters: &Counters,
    cache: &Cache,
) -> anyhow::Result<(TkWorkspace, Arc<GetLog>)> {
    let (builder, gets) = gen_builder(spec, cache)?;
    let ws = builder.build()?;
    let dep_extra = if spec.through_query {
        r#"deps = ["//@heph/query:q@expr=label(nothing-has-it),exclude_provider=__none__"],"#
    } else {
        r#"deps = ["//gen:a"],"#
    };
    write_fixture(&ws, counters, dep_extra, false);
    Ok((ws, gets))
}

/// The engine `spec` describes, not built yet, and what reaches the generated
/// targets' `get`.
fn gen_builder(
    spec: &Gen,
    cache: &Cache,
) -> anyhow::Result<(htestkit::WorkspaceBuilder, Arc<GetLog>)> {
    let out = |f: &str| HashMap::from([(String::new(), vec![f.to_owned()])]);
    let builds = [
        (spec.build, "//gen:a", "//gen:b"),
        (true, "//gen:c", "//gen:d"),
    ];
    let holds = [
        ("//gen:a", &spec.held),
        ("//gen:b", &spec.b_held),
        ("//gen:d", &spec.unrelated),
    ];
    let provider = FaultProvider::new(
        vec![
            Target {
                addr: "//gen:a".into(),
                driver: "bash".into(),
                run: Some("echo a > a.txt".into()),
                out: out("a.txt"),
                ..Default::default()
            },
            Target {
                addr: "//gen:b".into(),
                driver: "bash".into(),
                run: Some("echo $RANDOM > b.txt".into()),
                out: out("b.txt"),
                deps: HashMap::from([(
                    String::new(),
                    spec.b_deps.iter().map(|d| (*d).to_owned()).collect(),
                )]),
                ..Default::default()
            },
            Target {
                addr: "//gen:c".into(),
                driver: "bash".into(),
                run: Some("echo c > c.txt".into()),
                out: out("c.txt"),
                ..Default::default()
            },
            Target {
                addr: "//gen:d".into(),
                driver: "bash".into(),
                run: Some("echo d > d.txt".into()),
                out: out("d.txt"),
                deps: HashMap::from([(
                    String::new(),
                    spec.d_deps.iter().map(|d| (*d).to_owned()).collect(),
                )]),
                ..Default::default()
            },
        ],
        Faults {
            builds: builds
                .into_iter()
                .filter(|(on, ..)| *on)
                .map(|(_, target, built)| (addr(target), addr(built)))
                .collect(),
            notes: spec
                .a_notes
                .iter()
                .map(|on| (addr("//gen:a"), addr(on)))
                .collect(),
            held_get: holds
                .into_iter()
                .filter_map(|(target, hold)| Some((addr(target), hold.clone()?)))
                .collect(),
            facts_unknown: spec.through_query,
            ..Faults::default()
        },
    )?;
    let gets = provider.gets();
    let mut builder = htestkit::WorkspaceBuilder::new()?;
    if let Some(p) = spec.parallelism {
        builder = builder.with_parallelism(p);
    }
    if let Some(knobs) = &spec.host_paths {
        builder = builder.with_managed_driver(Box::new(HostPaths::new(Arc::clone(knobs))));
    }
    let builder = builder
        .with_remote_caches(vec![cache.def("shared", "//auth:cache")])
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ));
    Ok((builder, gets))
}

/// Wait, within [`BOUND`], until `ready`.
async fn until(what: &str, ready: impl Fn() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(BOUND, async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .with_context(|| format!("never happened: {what}"))
}

/// The lookups that skipped the cache while the walk ran, so far.
fn pending_skips(engine: &Engine) -> u64 {
    engine
        .remote_caches()
        .credential_skips("shared")
        .map_or(0, |s| s.closure_pending)
}

/// The apps' outputs, each run in a request of its own.
async fn app_outputs(engine: &Arc<Engine>) -> anyhow::Result<Vec<String>> {
    let mut outs = Vec::new();
    for i in 1..5 {
        let rs = engine.new_state();
        let result = Arc::clone(engine)
            .result_addr(
                rs.clone(),
                &addr(&format!("//app:a{i}")),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        outs.push(common::artifact_string(&result));
        drop(result);
        drain(rs).await?;
    }
    Ok(outs)
}

/// The authorized writes among `seen`.
fn puts(seen: &[Seen]) -> usize {
    seen.iter().filter(|s| s.put()).count()
}

/// A provider builds a target through its executor during the closure walk.
/// That target skips the cache (`closure_pending`) and joins the set.
/// It needs none of the apps, so their lookups wait for the walk, fetch the
/// credential once and use the cache.
#[tokio::test]
async fn a_target_built_by_a_providers_executor_during_the_walk_joins_the_set() -> anyhow::Result<()>
{
    let (ws, counters, cache, _dir) = setup_gen(&Gen {
        build: true,
        ..Gen::default()
    })?;
    let closure = run(&ws.engine, "//app:all", "//auth:cache", false)
        .await?
        .context("the walk ran")?;
    assert!(closure.contains(&addr("//gen:b")), "{closure:?}");
    assert!(closure.contains(&addr("//gen:a")), "{closure:?}");
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    assert_eq!(lines(&counters.ran), 1, "fetched once");
    assert!(enabled(&ws.engine, "shared"));
    assert_eq!(pending_skips(&ws.engine), 1, "//gen:b alone");
    let seen = cache.seen();
    assert!(puts(&seen) >= 4, "every app uploaded: {seen:?}");
    assert!(
        seen.iter().all(|s| s.after_fetch && s.authorized),
        "{seen:?}"
    );
    Ok(())
}

/// When a provider builds a target through its executor under the walk, that
/// releases only the lookups that the target needs. The walk is held on that
/// target until all four apps wait on the walk. None of them skips.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookups_wait_while_a_provider_builds_under_the_walk() -> anyhow::Result<()> {
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, counters, cache, _dir) = setup_gen(&Gen {
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        ..Gen::default()
    })?;
    let rs = ws.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        async move { run_in(&engine, rs, "//app:all", "//auth:cache", false).await }
    });
    let credential = addr("//auth:cache");
    until("the four apps wait on the walk", || {
        rs.cache_closure_waiters(&credential) == 4
    })
    .await?;
    b_held.add_permits(1);
    drop(rs);
    let closure = running.await??.context("the walk ran")?;
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    assert_eq!(lines(&counters.ran), 1);
    assert_eq!(pending_skips(&ws.engine), 1, "//gen:b alone");
    let seen = cache.seen();
    assert!(puts(&seen) >= 4, "every app uploaded: {seen:?}");
    assert!(
        seen.iter().all(|s| s.after_fetch && s.authorized),
        "{seen:?}"
    );
    Ok(())
}

/// A target outside the closure does not skip. It waits for as long as the walk
/// takes, with no time limit, and gets its remote hit. The walk is held on
/// `//gen:a`'s `get` until every app's lookup waits on it, and builds nothing.
/// One workspace warms the cache. A second one, with a cold local cache like
/// that of another machine, pulls every app instead of running it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_outside_the_closure_waits_for_the_walk_and_gets_its_remote_hit()
-> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counters = Counters {
        ran: dir.path().join("cli-ran"),
        dep_built: dir.path().join("dep-built"),
    };
    let cache = Cache::start(counters.ran.clone());
    let warm = setup_gen_in(&Gen::default(), &counters, &cache)?;
    run(&warm.engine, "//app:all", "//auth:cache", false).await?;
    let warmed = app_outputs(&warm.engine).await?;
    assert!(puts(&cache.seen()) >= 4, "{:?}", cache.seen());

    let held = Arc::new(tokio::sync::Semaphore::new(0));
    let cold = setup_gen_in(
        &Gen {
            held: Some(Arc::clone(&held)),
            ..Gen::default()
        },
        &counters,
        &cache,
    )?;
    let before = cache.seen().len();
    let rs = cold.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&cold.engine), rs.clone());
        async move { run_in(&engine, rs, "//app:all", "//auth:cache", false).await }
    });
    let credential = addr("//auth:cache");
    tokio::time::timeout(BOUND, async {
        while rs.cache_closure_waiters(&credential) < 4 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the four apps never all waited on the walk")?;
    held.add_permits(1);
    let closure = running.await??.context("the walk ran")?;
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    assert_eq!(
        app_outputs(&cold.engine).await?,
        warmed,
        "the apps were pulled, not run again"
    );
    let skips = cold
        .engine
        .remote_caches()
        .credential_skips("shared")
        .context("skips")?;
    assert_eq!(skips.closure_pending, 0, "every lookup waited: {skips:?}");
    let seen = cache.seen().split_off(before);
    assert!(
        seen.iter()
            .any(|s| s.authorized && s.method == "GET" && s.found),
        "the cache served the apps: {seen:?}"
    );
    Ok(())
}

/// A provider build that needs none of the waiting targets releases none of
/// them. `//gen:c`'s `get` builds `//gen:d`, held on a gate for the whole of the
/// apps' run, while the walk is held on another gate. The apps wait for the
/// walk, and are pulled. If the build released them, they would skip the cache
/// and run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unrelated_provider_build_does_not_make_lookups_skip() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counters = Counters {
        ran: dir.path().join("cli-ran"),
        dep_built: dir.path().join("dep-built"),
    };
    let cache = Cache::start(counters.ran.clone());
    let warm = setup_gen_in(&Gen::default(), &counters, &cache)?;
    run(&warm.engine, "//app:all", "//auth:cache", false).await?;
    let warmed = app_outputs(&warm.engine).await?;

    let held = Arc::new(tokio::sync::Semaphore::new(0));
    let unrelated = Arc::new(tokio::sync::Semaphore::new(0));
    let (cold, gets) = setup_gen_logged(
        &Gen {
            held: Some(Arc::clone(&held)),
            unrelated: Some(Arc::clone(&unrelated)),
            ..Gen::default()
        },
        &counters,
        &cache,
    )?;
    let rs = cold.engine.new_state();
    let request = |target: &'static str| {
        let (engine, rs) = (Arc::clone(&cold.engine), rs.clone());
        tokio::spawn(async move {
            engine
                .result_addr(
                    rs,
                    &addr(target),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(drop)
        })
    };
    let building = request("//gen:c");
    tokio::time::timeout(BOUND, async {
        while !gets.addrs().contains(&addr("//gen:d")) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("//gen:c's get never built //gen:d")?;

    let running = request("//app:all");
    let credential = addr("//auth:cache");
    let pending = || {
        cold.engine
            .remote_caches()
            .credential_skips("shared")
            .map_or(0, |s| s.closure_pending)
    };
    tokio::time::timeout(BOUND, async {
        while rs.cache_closure_waiters(&credential) < 4 && pending() == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("the four apps neither waited on the walk nor skipped")?;
    assert_eq!(pending(), 0, "an app skipped instead of waiting");

    held.add_permits(1);
    tokio::time::timeout(BOUND, running)
        .await
        .context("the apps hung")???;
    assert!(!building.is_finished(), "//gen:d was held throughout");
    assert_eq!(pending(), 0);
    unrelated.add_permits(1);
    tokio::time::timeout(BOUND, building)
        .await
        .context("the provider's build hung")???;
    drain(rs).await?;
    assert_eq!(
        app_outputs(&cold.engine).await?,
        warmed,
        "the apps were pulled, not run again"
    );
    Ok(())
}

/// The graph learns that a provider needs `//app:a1` only after `//app:a1`
/// began waiting: `//gen:b`'s dependencies resolve once all four apps wait.
/// That releases `//app:a1` and none of the others.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dependency_found_during_the_wait_releases_only_its_target() -> anyhow::Result<()> {
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        ..Gen::default()
    })?;
    let rs = ws.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        async move { run_in(&engine, rs, "//app:all", "//auth:cache", false).await }
    });
    let credential = addr("//auth:cache");
    until("the four apps wait on the walk", || {
        rs.cache_closure_waiters(&credential) == 4
    })
    .await?;
    assert_eq!(pending_skips(&ws.engine), 0, "nothing skipped so far");
    b_held.add_permits(1);
    drop(rs);
    running.await??.context("the walk ran")?;
    assert_eq!(pending_skips(&ws.engine), 2, "//gen:b and //app:a1");
    Ok(())
}

/// What one target's events say of its caches' credentials, in order.
fn credential_events(events: &[BuildEvent], target: &str) -> Vec<String> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::RemoteCacheCredentialWaitStart { addr, credential }
                if addr == target =>
            {
                Some(format!("start {credential}"))
            }
            BuildEventKind::RemoteCacheCredentialWaitEnd {
                addr,
                credential,
                outcome,
            } if addr == target => Some(format!("end {credential} {outcome:?}")),
            BuildEventKind::RemoteCacheSkipped {
                addr,
                cache,
                credential,
                reason,
                cause,
                needed_by,
            } if addr == target => Some(format!(
                "skip {cache} {credential} {reason} {cause:?} {needed_by:?}"
            )),
            _ => None,
        })
        .collect()
}

/// `//app:all` on `engine`, and its events up to the four apps' wait starts.
async fn run_until_the_apps_wait(
    engine: &Arc<Engine>,
) -> anyhow::Result<(
    Arc<heph::engine::request_state::RequestState>,
    tokio::task::JoinHandle<anyhow::Result<Option<Vec<Addr>>>>,
    tokio::sync::mpsc::UnboundedReceiver<BuildEvent>,
    Vec<BuildEvent>,
)> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(engine), rs.clone());
        async move { run_in(&engine, rs, "//app:all", "//auth:cache", false).await }
    });
    let mut events = Vec::new();
    let mut waiting = 0;
    while waiting < 4 {
        let ev = tokio::time::timeout(BOUND, rx.recv())
            .await
            .context("the four apps never all announced their wait")?
            .context("the run ended first")?;
        waiting += usize::from(matches!(
            ev.kind,
            BuildEventKind::RemoteCacheCredentialWaitStart { .. }
        ));
        events.push(ev);
    }
    Ok((rs, running, rx, events))
}

/// The events of a whole run of `//app:all` whose walk is held, on
/// `//gen:b` built under it, until all four apps have announced their wait.
async fn events_of_a_held_walk(b_deps: &'static [&'static str]) -> anyhow::Result<Vec<BuildEvent>> {
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps,
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        ..Gen::default()
    })?;
    let (rs, running, mut rx, mut events) = run_until_the_apps_wait(&ws.engine).await?;
    b_held.add_permits(1);
    drop(rs);
    running.await??.context("the walk ran")?;
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok(events)
}

/// Every event `rx` holds so far.
fn received(rx: &mut tokio::sync::mpsc::UnboundedReceiver<BuildEvent>) -> Vec<BuildEvent> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

/// `target` on `engine` in a request of its own, and its events.
async fn events_of(engine: &Arc<Engine>, target: &str) -> anyhow::Result<Vec<BuildEvent>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(false, Some(tx));
    run_in(engine, rs, target, "//auth:cache", false).await?;
    Ok(received(&mut rx))
}

/// A lookup is outside the closure set, but its fetch needs its target. The
/// fetch is refused as a cycle. The wait ends `answered`, and the lookup is one
/// `closure` skip.
#[tokio::test]
async fn a_lookup_whose_fetch_reaches_it_skips_as_a_member() -> anyhow::Result<()> {
    let (ws, counters, _cache, _dir) = setup_gen(&Gen {
        a_notes: &["//app:a1"],
        ..Gen::default()
    })?;
    let (events, log) = capture_log(
        tracing_subscriber::filter::LevelFilter::DEBUG,
        events_of(&ws.engine, "//app:a1"),
    )
    .await;
    assert_eq!(
        credential_events(&events?, "//app:a1"),
        [
            "start //auth:cache",
            "end //auth:cache Answered",
            "skip shared //auth:cache closure None None",
        ]
    );
    assert!(
        log.contains("cache credential fetch reached its requester"),
        "the fetch itself found the cycle"
    );
    assert_eq!(lines(&counters.ran), 0);
    assert_eq!(
        state(&ws.engine, "shared"),
        heph::engine::cache_credential::CacheCredentialState::NotBootstrapped,
        "not the credential's failure"
    );
    Ok(())
}

/// A lookup starts while the fetch for another lookup runs, and that fetch
/// already needs its target. Its own edge to the credential is refused, so it
/// skips at once, with no wait. The credential's command is parked throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lookup_a_running_fetch_needs_skips_without_waiting() -> anyhow::Result<()> {
    let (ws, counters, _cache, dir) = setup_gen(&Gen {
        a_notes: &["//app:a1"],
        ..Gen::default()
    })?;
    let gate = OpenOnDrop(dir.path().join("cli-gate"));
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{ran}'\nwhile [ ! -e '{gate}' ]; do sleep 0.02; done\n\
             printf '{{\"token\":\"{TOKEN}\"}}'\n",
            ran = counters.ran.display(),
            gate = gate.0.display(),
        ),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let request = |target: &'static str| {
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        tokio::spawn(async move {
            engine
                .result_addr(
                    rs,
                    &addr(target),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(drop)
        })
    };
    let a2 = request("//app:a2");
    until("the credential's command runs", || {
        lines(&counters.ran) == 1
    })
    .await?;
    tokio::time::timeout(BOUND, request("//app:a1"))
        .await
        .context("//app:a1 waited on a fetch that needs it")???;
    assert!(!a2.is_finished(), "the fetch is parked throughout");
    drop(gate);
    tokio::time::timeout(BOUND, a2)
        .await
        .context("//app:a2 hung")???;
    common::drain(rs).await;
    let events = received(&mut rx);
    assert_eq!(
        credential_events(&events, "//app:a1"),
        ["skip shared //auth:cache closure None None"]
    );
    assert_eq!(
        credential_events(&events, "//app:a2"),
        ["start //auth:cache", "end //auth:cache Answered"]
    );
    Ok(())
}

/// Two caches on one credential: a lookup that skips sends one event for
/// each, and waits once for both.
#[tokio::test]
async fn a_skip_is_one_event_per_cache() -> anyhow::Result<()> {
    let f = setup_with("", false, &[("second", "//auth:cache")]);
    let events = events_of(&f.ws.engine, "//app:a1").await?;
    let mut skips = credential_events(&events, "//tools:cli");
    skips.sort();
    assert_eq!(
        skips,
        [
            "skip second //auth:cache closure None None",
            "skip shared //auth:cache closure None None",
        ]
    );
    assert_eq!(
        credential_events(&events, "//app:a1"),
        ["start //auth:cache", "end //auth:cache Answered"]
    );
    Ok(())
}

/// A cache that is off for the whole run is in the totals, under
/// `closure_failed` or `disabled`, and never one event per target.
#[tokio::test]
async fn a_run_wide_skip_sends_no_event_per_target() -> anyhow::Result<()> {
    let skipped = |events: &[BuildEvent]| -> Vec<(String, String)> {
        events
            .iter()
            .filter_map(|e| match &e.kind {
                BuildEventKind::RemoteCacheSkipped { addr, reason, .. } => {
                    Some((addr.clone(), reason.clone()))
                }
                _ => None,
            })
            .collect()
    };
    let totals = |f: &Fixture| {
        f.ws.engine
            .remote_caches()
            .credential_skips("shared")
            .context("skips")
    };

    let cyclic = setup(r#"credentials = ["//auth:cache"],"#);
    let events = events_of(&cyclic.ws.engine, "//app:all").await?;
    assert_eq!(skipped(&events), []);
    assert!(totals(&cyclic)?.closure_failed >= 4, "the four apps");

    let failing = setup("");
    failing
        .ws
        .write_file("tools/cli.sh", "#!/bin/sh\necho no >&2\nexit 1\n");
    let events = events_of(&failing.ws.engine, "//app:all").await?;
    let skips = skipped(&events);
    assert!(
        skips.iter().all(|(addr, _)| !addr.starts_with("//app:")),
        "{skips:?}"
    );
    assert!(
        skips.iter().all(|(_, reason)| reason == "closure"),
        "the credential's own tools: {skips:?}"
    );
    assert!(totals(&failing)?.disabled >= 4, "the four apps");
    Ok(())
}

/// Each waiting lookup is one start and one end, `answered`, and no skip. A
/// lookup that skips without waiting is one skip, with its reason and what
/// needed it, and no wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wait_and_a_skip_are_one_event_each() -> anyhow::Result<()> {
    let events = events_of_a_held_walk(&[]).await?;
    for app in ["//app:a1", "//app:a2", "//app:a3", "//app:a4"] {
        assert_eq!(
            credential_events(&events, app),
            ["start //auth:cache", "end //auth:cache Answered"],
            "{app}"
        );
    }
    assert_eq!(
        credential_events(&events, "//gen:b"),
        ["skip shared //auth:cache closure_pending Some(UnderWalk) Some(\"//gen:b\")"],
        "built under the walk: it never waits"
    );
    assert_eq!(
        credential_events(&events, "//tools:cli"),
        ["skip shared //auth:cache closure None None"],
        "in the closure set"
    );
    Ok(())
}

/// When a provider needs a waiting target, the wait ends `released`. Its lookup
/// is then one skip, which names the target that needed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_released_wait_ends_then_skips() -> anyhow::Result<()> {
    let events = events_of_a_held_walk(&["//app:a1"]).await?;
    assert_eq!(
        credential_events(&events, "//app:a1"),
        [
            "start //auth:cache",
            "end //auth:cache Released",
            "skip shared //auth:cache closure_pending Some(NeededByProvider) Some(\"//gen:b\")",
        ]
    );
    Ok(())
}

/// Cancelling the request ends each wait, `cancelled`, and is no skip.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancelled_wait_still_ends() -> anyhow::Result<()> {
    let held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        held: Some(Arc::clone(&held)),
        ..Gen::default()
    })?;
    let (rs, running, mut rx, mut events) = run_until_the_apps_wait(&ws.engine).await?;
    rs.ctoken().cancel();
    held.add_permits(1);
    assert!(running.await?.is_err(), "the run was cancelled");
    drop(rs);
    // Every end is sent before the last holder of the request is gone.
    while let Some(ev) = tokio::time::timeout(BOUND, rx.recv())
        .await
        .context("the request never ended")?
    {
        events.push(ev);
    }
    for app in ["//app:a1", "//app:a2", "//app:a3", "//app:a4"] {
        assert_eq!(
            credential_events(&events, app),
            ["start //auth:cache", "end //auth:cache Cancelled"],
            "{app}"
        );
    }
    Ok(())
}

/// The walk and `//app:a1` need each other through a query. The walk resolves a
/// label query, which resolves `//gen:a` only to look at it (speculatively).
/// That builds `//gen:b`, which needs `//app:a1`. A speculative build records no
/// edge to what it waits on, so `//app:a1` is recorded as needed separately.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_needed_only_through_a_query_is_released() -> anyhow::Result<()> {
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        through_query: true,
        ..Gen::default()
    })?;
    let rs = ws.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        async move { run_in(&engine, rs, "//app:a1", "//auth:cache", false).await }
    });
    let credential = addr("//auth:cache");
    until("//app:a1 waits on the walk", || {
        rs.cache_closure_waiters(&credential) == 1
    })
    .await?;
    b_held.add_permits(1);
    drop(rs);
    running.await??.context("the walk ran")?;
    assert_eq!(
        pending_skips(&ws.engine),
        3,
        "//gen:b and //gen:d, built under the walk, and //app:a1"
    );
    Ok(())
}

/// `//gen:a`'s `get` builds `//gen:b`, which needs `//app:a1` and, through
/// `//mid:via` and `//gen:d`, `//tools:dep`. `//app:a1` starts the walk under
/// that same `get`. The walk resolves `//tools:dep` before the build does,
/// because `get` of `//gen:d` is held. The label query of `//tools:dep` is
/// shared with the request. The walk skips the provider, as the build does.
/// Otherwise the query would resolve `//gen:a` and wait for the `get`, while
/// the `get` waits for the query.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_never_queries_the_provider_whose_build_started_it() -> anyhow::Result<()> {
    let d_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1", "//mid:via"],
        d_deps: &["//tools:dep"],
        build: true,
        unrelated: Some(Arc::clone(&d_held)),
        through_query: true,
        ..Gen::default()
    })?;
    // Two hops to `//gen:d`: `//gen:b` resolves its dependencies' defs, and so
    // the specs of theirs, before it builds any. With fewer, it would wait for
    // the held `get` there, and `//app:a1` would never be looked up.
    ws.write_build_file(
        "mid",
        r#"target(name = "via", driver = "bash", deps = [":next"], out = "via.txt", run = "cat $SRC > $OUT")
target(name = "next", driver = "bash", deps = ["//gen:d"], out = "next.txt", run = "cat $SRC > $OUT")
"#,
    );
    let rs = ws.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        async move { run_in(&engine, rs, "//gen:a", "//auth:cache", false).await }
    });
    let credential = addr("//auth:cache");
    until("the walk resolved the query, or is resolving it", || {
        rs.speculative_live() > 0 || rs.cache_closure(&credential).is_some()
    })
    .await?;
    d_held.add_permits(1);
    drop(rs);
    running.await??.context("the walk ran")?;
    Ok(())
}

/// The targets of a selection are admitted through a fixed number of slots, 16 at
/// a parallelism of 1. Lookups that wait on the walk hold every slot, and more
/// lookups queue behind them. The provider's build that the walk waits on takes
/// no slot, so everything finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn waiting_lookups_past_the_spawn_limit_do_not_block_a_provider_build() -> anyhow::Result<()>
{
    const LIMIT: usize = 16;
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        parallelism: Some(1),
        ..Gen::default()
    })?;
    ws.write_build_file(
        "many",
        r#"[target(name = "t%d" % i, driver = "bash", out = "t%d.txt" % i, run = "echo %d > $OUT" % i) for i in range(24)]
"#,
    );
    let rs = ws.engine.new_state();
    let running = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        async move {
            engine
                .result(
                    rs,
                    &heph::htmatcher::Matcher::Package("many".into()),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
        }
    });
    let credential = addr("//auth:cache");
    until("the waiting lookups fill the limit", || {
        rs.cache_closure_waiters(&credential) == LIMIT
    })
    .await?;
    b_held.add_permits(1);
    let batch = tokio::time::timeout(BOUND, running)
        .await
        .context("the waiting lookups blocked the provider's build")???;
    assert_eq!(batch.ok.len(), 24);
    drop(batch);
    drain(rs).await?;
    assert_eq!(pending_skips(&ws.engine), 2, "//gen:b and //app:a1");
    Ok(())
}

/// Two requests, on one engine or one each, each need what the other holds.
///
/// Request A runs `//app:ta`, whose execute holds a read on `//app:d1`. Its
/// runtime dependency `//app:xa` is in no key, so it is resolved only at that
/// point, and it waits on A's closure walk. Request B does the same with `tb`,
/// `d2` and `xb`. Both walks build `//gen:b`, which needs `d1` and `d2`. Both
/// entries are stale by then, because the host path each declares is gone. So
/// A's walk rebuilds `d2`, which B reads, and B's walk rebuilds `d1`, which A
/// reads. The graph of neither request shows that cycle. A rebuild waits for no
/// reader, so neither request hangs.
async fn a_lock_cycle_between_two_requests(two_engines: bool) -> anyhow::Result<()> {
    let host = tempfile::tempdir()?;
    let (p1, p2) = (host.path().join("d1"), host.path().join("d2"));
    let knobs = Knobs::one_each(HashMap::from([
        ("d1".to_owned(), p1.clone()),
        ("d2".to_owned(), p2.clone()),
    ]));
    let b_held = Arc::new(tokio::sync::Semaphore::new(0));
    let spec = Gen {
        b_deps: &["//app:d1", "//app:d2"],
        build: true,
        b_held: Some(Arc::clone(&b_held)),
        host_paths: Some(Arc::clone(&knobs)),
        ..Gen::default()
    };
    let (ws, _counters, cache, _dir) = setup_gen(&spec)?;
    let on_a = Arc::clone(&ws.engine);
    let on_b = if two_engines {
        gen_builder(&spec, &cache)?.0.build_beside(&ws)?
    } else {
        Arc::clone(&ws.engine)
    };
    let skipped = || {
        let b = if two_engines { pending_skips(&on_b) } else { 0 };
        pending_skips(&on_a) + b
    };
    ws.write_build_file(
        "app",
        r#"[target(name = "d%d" % i, driver = "hostpaths", out = "d%d.txt" % i, run = "echo %d > $OUT" % i,
        cache = {"remote": False}) for i in range(1, 3)]
[target(name = "x" + n, driver = "bash", out = "x%s.txt" % n, run = "echo %s > $OUT" % n) for n in ["a", "b"]]
[target(name = "t" + n, driver = "bash", deps = {"d": [d]}, runtime_deps = {"x": [":x" + n]},
        out = "t%s.txt" % n, run = "cat $SRC_D > $OUT", cache = {"remote": False})
 for n, d in [("a", ":d1"), ("b", ":d2")]]
"#,
    );
    let (d1, d2) = (addr("//app:d1"), addr("//app:d2"));
    let looking = ws.engine.new_state();
    let h1 = Arc::clone(&ws.engine).meta(looking.clone(), &d1).await?;
    let h2 = Arc::clone(&ws.engine).meta(looking.clone(), &d2).await?;
    drain(looking).await?;
    let read = |d: &Addr, hashin: &str| ws.engine.result_lock().revision_in_use(d, hashin);

    let (a, b) = (on_a.new_state(), on_b.new_state());
    let start = |engine: &Arc<Engine>,
                 rs: &Arc<heph::engine::request_state::RequestState>,
                 target: &'static str| {
        let (engine, rs) = (Arc::clone(engine), rs.clone());
        tokio::spawn(async move { run_in(&engine, rs, target, "//auth:cache", false).await })
    };
    let (ta, tb) = (start(&on_a, &a, "//app:ta"), start(&on_b, &b, "//app:tb"));
    let credential = addr("//auth:cache");
    until(
        "each request waits on its walk, reading its dependency",
        || {
            a.cache_closure_waiters(&credential) == 1
                && b.cache_closure_waiters(&credential) == 1
                && read(&d1, &h1.hashin)
                && read(&d2, &h2.hashin)
        },
    )
    .await?;
    assert_eq!(skipped(), 0, "nothing skipped so far");
    assert_eq!((knobs.runs("d1"), knobs.runs("d2")), (1, 1));
    std::fs::remove_file(&p1)?;
    std::fs::remove_file(&p2)?;
    b_held.add_permits(1);
    drop((a, b));
    ta.await??.context("A's walk ran")?;
    tb.await??.context("B's walk ran")?;
    assert_eq!(
        (knobs.runs("d1"), knobs.runs("d2")),
        (2, 2),
        "each stale dependency was rebuilt once, by whichever walk got to it first"
    );
    // Whichever walk builds `//gen:b` skips the cache for it. The other one
    // may find it built, and the lookups wait for their walks unless a rebuild
    // happens to be waiting for the other request's.
    assert!(skipped() > 0, "//gen:b, built under a walk");
    assert_eq!(on_a.blocked_targets_for_test(), 0);
    assert_eq!(on_b.blocked_targets_for_test(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_requests_whose_walks_need_what_the_other_reads_both_finish() -> anyhow::Result<()> {
    a_lock_cycle_between_two_requests(false).await
}

/// The same cycle between two engines on one home, as two `heph` processes
/// are: only the lock files are common to them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_engines_whose_walks_need_what_the_other_reads_both_finish() -> anyhow::Result<()> {
    a_lock_cycle_between_two_requests(true).await
}

/// A provider builds a target whose cache is off, and waits for that target's
/// lock, which another build of it holds. That wait is announced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_needed_cache_off_target_waiting_for_its_lock_is_announced() -> anyhow::Result<()> {
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//off:o"],
        build: true,
        ..Gen::default()
    })?;
    ws.write_build_file(
        "off",
        r#"target(name = "o", driver = "bash", cache = False, out = "o.txt", run = "echo o > $OUT")
"#,
    );
    let off = addr("//off:o");
    let holder = ws.engine.new_state();
    let locks = ws.engine.result_lock();
    let held = locks.lock_target(&off, holder.ctoken()).await?;
    let running = tokio::spawn({
        let engine = Arc::clone(&ws.engine);
        async move { run(&engine, "//gen:a", "//auth:cache", false).await }
    });
    until("the wait for the target's lock is announced", || {
        ws.engine.blocked_targets_for_test() == 1
    })
    .await?;
    drop(held);
    running.await??;
    assert_eq!(ws.engine.blocked_targets_for_test(), 0);
    Ok(())
}

/// A provider's build needs a credential whose producer another engine on the
/// same home is running. The build's own fetch waits for the credential's lock,
/// and that wait is announced.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_needed_credential_another_process_is_producing_is_announced() -> anyhow::Result<()> {
    let spec = Gen {
        b_deps: &["//cons:u2"],
        build: true,
        ..Gen::default()
    };
    let (ws, _counters, cache, dir) = setup_gen(&spec)?;
    let other = gen_builder(&spec, &cache)?.0.build_beside(&ws)?;
    let (ran, gate) = (
        dir.path().join("p-ran"),
        OpenOnDrop(dir.path().join("p-gate")),
    );
    write_producer(&ws, &ran, &gate.0);
    let start = |engine: &Arc<Engine>, target: &'static str| {
        let engine = Arc::clone(engine);
        tokio::spawn(async move { run(&engine, target, "//auth:cache", false).await })
    };
    let u1 = start(&other, "//cons:u1");
    until("the producer runs", || lines(&ran) == 1).await?;
    let a = start(&ws.engine, "//gen:a");
    until("the wait for the credential's lock is announced", || {
        ws.engine.blocked_targets_for_test() == 1
    })
    .await?;
    assert_eq!(other.blocked_targets_for_test(), 0, "it waits for nobody");
    drop(gate);
    u1.await??;
    a.await??;
    assert_eq!(lines(&ran), 1, "one producer run served both engines");
    assert_eq!(ws.engine.blocked_targets_for_test(), 0);
    Ok(())
}

/// `//cons:u1` and `//cons:u2` present `//cons:c`, whose material `//cons:p`
/// writes. A run of `//cons:p` is counted in `ran`, then waits for `gate` to
/// exist. None of them uses the remote cache.
fn write_producer(ws: &TkWorkspace, ran: &Path, gate: &Path) {
    ws.write_build_file(
        "cons",
        &format!(
            r#"target(name = "p", driver = "bash", cache = False, out = {{"credential": "cred.json"}},
       run = ["echo x >> '{ran}'; while [ ! -e '{gate}' ]; do sleep 0.02; done; printf '{{\"token\":\"p\",\"expires_in\":600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = [":p"], present = {{"env": {{"T": "${{token}}"}}}})
[target(name = "u%d" % i, driver = "bash", cache = False, out = "u%d.txt" % i,
        credentials = [":c"], run = "echo $T > $OUT") for i in range(1, 3)]
"#,
            ran = ran.display(),
            gate = gate.display(),
        ),
    );
}

/// Creates its file when dropped, so a test that fails first does not leave a
/// gated script looping.
struct OpenOnDrop(PathBuf);

impl Drop for OpenOnDrop {
    fn drop(&mut self) {
        drop(std::fs::write(&self.0, ""));
    }
}

/// This request's graph does not show a credential fetch that another request
/// owns. While a provider's build waits on such a fetch, this request's lookups
/// stop waiting. `//app:a1` finishes with the other request's producer still
/// parked.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_walk_waiting_on_another_requests_fetch_releases_lookups() -> anyhow::Result<()> {
    let (ws, _counters, _cache, dir) = setup_gen(&Gen {
        b_deps: &["//cons:u2"],
        build: true,
        ..Gen::default()
    })?;
    let (ran, gate) = (
        dir.path().join("p-ran"),
        OpenOnDrop(dir.path().join("p-gate")),
    );
    write_producer(&ws, &ran, &gate.0);
    let request = |rs: &Arc<heph::engine::request_state::RequestState>, target: &'static str| {
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        tokio::spawn(async move {
            engine
                .result_addr(
                    rs,
                    &addr(target),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(drop)
        })
    };
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let owner = ws.engine.new_state();
    let joiner = ws.engine.new_state_with_events(false, Some(tx));
    let u1 = request(&owner, "//cons:u1");
    until("the producer runs", || lines(&ran) == 1).await?;
    let a1 = request(&joiner, "//app:a1");
    tokio::time::timeout(BOUND, a1)
        .await
        .context("//app:a1 waited on a walk that waits on another request")???;
    assert!(!u1.is_finished(), "the producer is parked throughout");
    assert_eq!(ws.engine.blocked_targets_for_test(), 1, "//gen:b's wait");

    drop(gate);
    tokio::time::timeout(BOUND, u1)
        .await
        .context("the owner hung")???;
    drain(owner).await?;
    drain(joiner).await?;
    assert_eq!(lines(&ran), 1, "one producer run served both requests");
    assert_eq!(ws.engine.blocked_targets_for_test(), 0);
    assert_eq!(pending_skips(&ws.engine), 2, "//gen:b and //app:a1");
    let said = credential_events(&received(&mut rx), "//app:a1");
    let skip = "skip shared //auth:cache closure_pending Some(NeededTargetBlocked) None";
    let waited = ["start //auth:cache", "end //auth:cache Released", skip];
    // No wait to announce when `//gen:b` was blocked before the lookup began.
    assert!(said == waited || said == [skip], "{said:?}");
    Ok(())
}

/// The provider's build waits on a credential fetch that its own request owns.
/// The graph has every edge, so nothing is announced. `//app:a1`, which the
/// fetch does not need, waits for the walk.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_walk_waiting_on_its_own_requests_fetch_releases_nothing() -> anyhow::Result<()> {
    let (ws, _counters, cache, dir) = setup_gen(&Gen {
        b_deps: &["//cons:u2"],
        build: true,
        ..Gen::default()
    })?;
    let (ran, gate) = (
        dir.path().join("p-ran"),
        OpenOnDrop(dir.path().join("p-gate")),
    );
    write_producer(&ws, &ran, &gate.0);
    let rs = ws.engine.new_state();
    let request = |target: &'static str| {
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        tokio::spawn(async move {
            engine
                .result_addr(
                    rs,
                    &addr(target),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(drop)
        })
    };
    let u1 = request("//cons:u1");
    until("the producer runs", || lines(&ran) == 1).await?;
    let a1 = request("//app:a1");
    let (credential, c) = (addr("//auth:cache"), addr("//cons:c"));
    until(
        "the walk's build joined the fetch, and //app:a1 waits",
        || {
            ws.engine.credential_waiters_for_test(&c) == 2
                && rs.cache_closure_waiters(&credential) == 1
        },
    )
    .await?;
    assert_eq!(ws.engine.blocked_targets_for_test(), 0);

    drop(gate);
    for run in [u1, a1] {
        tokio::time::timeout(BOUND, run)
            .await
            .context("the run hung")???;
    }
    drain(rs).await?;
    assert_eq!(lines(&ran), 1);
    assert_eq!(pending_skips(&ws.engine), 1, "//gen:b alone");
    assert!(puts(&cache.seen()) >= 1, "//app:a1 used the cache");
    Ok(())
}

/// A deferred value is one cell for the whole engine, but each request resolves
/// its producer on its own graph before it joins the cell.
///
/// `reader` reads `//cons:v` first, whose lookup waits on `reader`'s closure
/// walk, which the test holds. In `presenter`, a provider needs `//cons:u`, so
/// `//cons:v` does not wait there. `//cons:u` then holds the only cpu while its
/// credential presents the value. If the producer were built inside the cell,
/// `//cons:u` would wait there for `reader`'s walk, which can need that cpu.
/// The test checks that `//cons:u` runs with that walk still held.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_deferred_value_never_waits_on_another_requests_walk() -> anyhow::Result<()> {
    let held = Arc::new(tokio::sync::Semaphore::new(0));
    let (ws, _counters, _cache, dir) = setup_gen(&Gen {
        held: Some(Arc::clone(&held)),
        d_deps: &["//cons:u"],
        parallelism: Some(1),
        ..Gen::default()
    })?;
    let u_ran = dir.path().join("u-ran");
    ws.write_build_file(
        "cons",
        &r#"target(name = "v", driver = "bash", out = "v.txt", run = "echo value > $OUT")
target(name = "p", driver = "bash", cache = False, out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"p\",\"expires_in\":600}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = [":p"],
       present = {"env": {"T": "${token}", "V": "${read://cons:v}"}})
target(name = "u", driver = "bash", cache = False, out = "u.txt", credentials = [":c"],
       run = "echo $V > $OUT; echo $V >> 'U_RAN'")
target(name = "r", driver = "bash", cache = False, out = "r.txt", run = "echo '${runtime_read://cons:v}' > $OUT")
"#
        .replace("U_RAN", &u_ran.display().to_string()),
    );
    let request = |rs: &Arc<heph::engine::request_state::RequestState>, target: &'static str| {
        let (engine, rs) = (Arc::clone(&ws.engine), rs.clone());
        tokio::spawn(async move {
            engine
                .result_addr(
                    rs,
                    &addr(target),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(|r| common::artifact_string(&r))
        })
    };
    let (reader, presenter) = (ws.engine.new_state(), ws.engine.new_state());
    let r = request(&reader, "//cons:r");
    let credential = addr("//auth:cache");
    until("//cons:v waits on the reader's walk", || {
        reader.cache_closure_waiters(&credential) == 1
    })
    .await?;
    // `//gen:c`, which no provider needs, itself waits on `presenter`'s walk.
    let presented = request(&presenter, "//gen:c");
    until(
        "//cons:u ran (it waits on the reader's walk through the shared value)",
        || lines(&u_ran) == 1,
    )
    .await?;
    assert_eq!(
        reader.cache_closure_waiters(&credential),
        1,
        "the reader's walk is held throughout"
    );

    held.add_permits(1);
    let read = tokio::time::timeout(BOUND, r)
        .await
        .context("the reader hung")???;
    assert!(read.contains("value"), "{read}");
    tokio::time::timeout(BOUND, presented)
        .await
        .context("the presenter hung")???;
    assert_eq!(std::fs::read_to_string(&u_ran)?, "value\n");
    drain(reader).await?;
    drain(presenter).await?;
    Ok(())
}

/// A skipped lookup is logged with its target, the credential, the reason
/// and what needed the target, at `debug`: it is a line per target.
#[tokio::test]
async fn a_skipped_lookup_is_logged_with_its_target_and_reason() -> anyhow::Result<()> {
    let (ws, _counters, _cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        ..Gen::default()
    })?;
    let (ran, log) = capture_log(
        tracing_subscriber::filter::LevelFilter::DEBUG,
        run(&ws.engine, "//app:a1", "//auth:cache", false),
    )
    .await;
    ran?;
    let skips: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("remote cache skipped"))
        .collect();
    assert!(skips.iter().all(|l| l.contains("DEBUG")), "{skips:#?}");
    let line = |target: &str| {
        let field = format!("target_addr={target} ");
        skips
            .iter()
            .find(|l| l.contains(&field))
            .with_context(|| format!("no skip logged for {target}: {skips:#?}"))
    };
    let needed = line("//app:a1")?;
    for part in [
        "credential=//auth:cache",
        "reason=\"closure_pending\"",
        "cause=\"a provider is waiting for it\"",
        "needed_by=//gen:b",
    ] {
        assert!(needed.contains(part), "{part}: {needed}");
    }
    let built = line("//gen:b")?;
    assert!(
        built.contains("cause=\"built while the credential's closure was worked out\""),
        "{built}"
    );
    Ok(())
}

/// The walk needs `//app:a1`, so `//app:a1` is not looked up and runs. Its upload
/// then fetches the credential, and the tool of the first source fails to build.
/// The target has already run, so the run does not fail. The result stays in the
/// local cache. The log has one error, which names the failed target, the cache
/// and how to see why.
#[tokio::test]
async fn an_upload_never_fails_for_a_broken_fetch_tool() -> anyhow::Result<()> {
    let (ws, counters, cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        ..Gen::default()
    })?;
    ws.write_build_file(
        "broken",
        r#"target(name = "cli", driver = "bash", out = "broken-cli",
       run = "echo 'no compiler' >&2; exit 1")"#,
    );
    // The walk reaches `//app:a1` through the second source, which the fetch
    // never tries.
    write_credential(
        &ws,
        "cache",
        &format!(
            r#"heph.auth.exec(["broken-cli"], fields = {{"token": "token"}}, tools = ["//broken:cli"]), {TOOL_SOURCE}"#
        ),
    );
    let rs = ws.engine.new_state();
    let (ran, log) = capture_warnings(run_in(
        &ws.engine,
        rs.clone(),
        "//app:a1",
        "//auth:cache",
        false,
    ))
    .await;
    ran?.context("the walk ran")?;

    let errors: Vec<&str> = log.lines().filter(|l| l.contains("ERROR")).collect();
    let [error] = errors.as_slice() else {
        anyhow::bail!("one error, not {}: {log}", errors.len());
    };
    for part in [
        "cache=shared",
        "credential=//auth:cache",
        "failed=//broken:cli",
        "heph inspect failure //broken:cli",
    ] {
        assert!(error.contains(part), "{part}: {error}");
    }
    assert!(!log.contains("auth login"), "no sign-in to make: {log}");
    assert!(rs.failures().is_empty(), "no failure of the run");
    assert!(
        ws.engine
            .failure_slots()
            .read(&addr("//broken:cli"))
            .is_some(),
        "`heph inspect failure` finds it"
    );
    assert_eq!(lines(&counters.ran), 0);
    assert!(cache.seen().is_empty(), "{:?}", cache.seen());

    let again = run(&ws.engine, "//app:a1", "//auth:cache", false).await?;
    assert_eq!(again, None, "a local hit: no walk, no fetch");
    Ok(())
}

/// `//app:a1` starts the walk and would wait on it. The walk resolves `//gen:a`,
/// whose provider builds `//gen:b` through its executor, and `//gen:b` depends on
/// `//app:a1`. The cycle is walk → provider `get` → `//gen:b` → `//app:a1` →
/// walk. The provider needs `//app:a1`, so `//app:a1` does not wait, or stops
/// waiting as soon as the graph shows that need. It skips the cache
/// (`closure_pending`), and the run finishes. The wait has no time limit, so
/// without the release the run would hang until [`BOUND`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_never_waits_on_a_target_waiting_on_it() -> anyhow::Result<()> {
    let (ws, counters, cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        ..Gen::default()
    })?;
    let closure = run(&ws.engine, "//app:a1", "//auth:cache", false)
        .await
        .context("the walk and //app:a1 waited on each other")?
        .context("the walk ran")?;
    assert!(closure.contains(&addr("//gen:b")), "{closure:?}");
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    let skips = ws
        .engine
        .remote_caches()
        .credential_skips("shared")
        .context("skips")?;
    // `//app:a1`, which `//gen:b` needs, and `//gen:b`, built under the walk.
    assert_eq!(skips.closure_pending, 2, "{skips:?}");
    // `//app:a1`'s upload: its fetch reaches `//app:a1` through `//gen:b`,
    // which the walk's set misses. The cycle is refused, and the upload
    // skips as a member would; the cache is not turned off.
    assert!(skips.closure >= 1, "{skips:?}");
    assert_eq!(
        state(&ws.engine, "shared"),
        heph::engine::cache_credential::CacheCredentialState::NotBootstrapped
    );
    assert_eq!(lines(&counters.ran), 0);
    assert!(cache.seen().is_empty(), "{:?}", cache.seen());
    Ok(())
}
