//! A credentialed remote cache's closure set (stage 3, D36, I13, D34, I5).
//!
//! The first local miss that needs the cache walks its credential's closure:
//! every target its fetch can reach, over every source. Those targets skip the
//! cache until it is enabled, so nothing the fetch waits on waits on the
//! fetch; a closure that consumes the credential turns the cache off for the
//! request, reported once with its path. The cache here is a small HTTP
//! key-value server that refuses any request without the credential's bearer.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use heph::engine::fault_provider::{FaultProvider, Faults};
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
                        // A dropped connection is the client's business.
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
    common::drain(rs.clone()).await;
    Ok(rs.cache_closure(&addr(credential)))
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
                .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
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

/// D36, I5, D10/D34: the tool and its dependency miss locally, are in the
/// closure set and skip the unenabled cache; the many apps fetch once; the
/// cache sees no request before the credential ran, and none unsigned.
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

/// I13, D36 (T-Y row 1): a tool's dependency names the cache credential.
/// The walk finds it; the cache is off for the run, reported once with the
/// path; the build goes on and the credential never runs.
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
    assert_eq!(disabled.len(), 1, "one D28 event: {disabled:?}");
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

// ------------------------------------------------- fetch_cycles (T-Y, cache)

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

/// `//app:all` in a request of its own: the cache is off for it, the cycle
/// warned once with `path`; the credential never ran, the cache saw nothing,
/// and the build went on.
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

/// `//app:all` in a request of its own: no cycle is reported, the credential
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

/// T-Y: a cache credential that is its own source.
#[tokio::test]
async fn fetch_cycles_a_credential_that_is_its_own_source() -> anyhow::Result<()> {
    let f = setup("");
    write_credential(&f.ws, "cache", r#""//auth:cache""#);
    assert_cycle(&f, "(//auth:cache → //auth:cache)").await
}

/// T-Y: the cycle through a source's own credentials; every hop named.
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

/// T-Y: the cycle through a target source's deps; every hop named.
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

/// T-Y: two caches sharing one credential: not a cycle; fetched once, and
/// both caches are on.
#[tokio::test]
async fn fetch_cycles_two_caches_sharing_one_credential() -> anyhow::Result<()> {
    let f = setup_with("", false, &[("two", "//auth:cache")]);
    assert_fetched(&f).await?;
    assert!(enabled(&f.ws.engine, "two"));
    Ok(())
}

/// T-Y: a tool naming a different credential no cache names: not a cycle;
/// that credential is in the closure, and is fetched on its own edge when the
/// tool builds.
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

/// T-Y: `//auth:cache` and `//auth:cache2`, the cycle only through the
/// second: the warning names `//auth:cache2`, not the near-miss, whose cache
/// stays on.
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

/// T-Y: a cycle only through a source that does not win here: found, since
/// the walk covers every source (D36), so CI and a laptop agree.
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

/// T-Y: a diamond, two tools in the closure sharing a dependency: not a
/// cycle; the shared target is built once.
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

/// T-Y: a chain of 50 hops without a cycle at its end: accepted.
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

/// T-Y: a chain of 50 hops with a cycle at its end: all 50 hops named.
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

/// T-Y: a cycle through a `${read://}` edge: found; that hop is named as a
/// read.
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

/// T-Y: a package in the closure is missing: the cache is off for the
/// request, the warning names the package and the credential that reaches
/// it, and it is not reported as a cycle.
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

// ------------------------------------------------------------ other D36 tests

/// D36: the walk covers every source, winning or not. Here the file source
/// wins, so the tool never builds and the CLI never runs, but the tool and
/// its dependency are in the set all the same.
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

/// D36: the set is per request, never kept on the engine. In one long-lived
/// engine, a request after a BUILD file edit walks again and follows the
/// edit: the closure the first request could not resolve resolves now, and
/// the cache is enabled.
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

/// T-Y: `--force` on the tool, whose dependency looks in the cache: not a
/// cycle; the dependency is in the closure set and skips the cache until it
/// is enabled; no hang.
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

/// D34: two requests on one engine miss at once. Neither waits on the
/// other's fetch, which it cannot see; both finish and the cache is on.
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

/// Round 1 (G1): a run in which every target is a local hit fetches nothing
/// and evaluates no credential package: the package would fail to evaluate.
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

// ------------------------------------------- a provider's executor (T-Y)

/// What the [`FaultProvider`] serving `//gen:a` and `//gen:b` does.
#[derive(Default)]
struct Gen {
    /// `//gen:b`'s run sleeps this long.
    b_secs: u32,
    /// `//gen:b`'s dependencies.
    b_deps: &'static [&'static str],
    /// `get` of `//gen:a` builds `//gen:b` through the executor first, during
    /// the walk.
    build: bool,
    /// `get` of `//gen:a` waits for a permit here: a walk held until the
    /// test releases it, which builds nothing.
    held: Option<Arc<tokio::sync::Semaphore>>,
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
    let out = |f: &str| HashMap::from([(String::new(), vec![f.to_owned()])]);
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
                run: Some(format!("sleep {}; echo $RANDOM > b.txt", spec.b_secs)),
                out: out("b.txt"),
                deps: HashMap::from([(
                    String::new(),
                    spec.b_deps.iter().map(|d| (*d).to_owned()).collect(),
                )]),
                ..Default::default()
            },
        ],
        Faults {
            builds: if spec.build {
                vec![(addr("//gen:a"), addr("//gen:b"))]
            } else {
                Vec::new()
            },
            held_get: spec.held.clone().map(|h| (addr("//gen:a"), h)),
            ..Faults::default()
        },
    )?;
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_remote_caches(vec![cache.def("shared", "//auth:cache")])
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .build()?;
    write_fixture(&ws, counters, r#"deps = ["//gen:a"],"#, false);
    Ok(ws)
}

/// [`setup_gen`] with `//gen:a`'s `get` building `//gen:b`, which sleeps
/// `b_secs`.
fn setup_with_executor(
    b_secs: u32,
) -> anyhow::Result<(TkWorkspace, Counters, Cache, tempfile::TempDir)> {
    setup_gen(&Gen {
        b_secs,
        build: true,
        ..Gen::default()
    })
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
        common::drain(rs).await;
    }
    Ok(outs)
}

/// The authorized writes among `seen`.
fn puts(seen: &[Seen]) -> usize {
    seen.iter().filter(|s| s.put()).count()
}

/// T-Y: a provider builds a target through its executor during the closure
/// walk: that target skips the cache (`closure_pending`) and joins the set.
/// The build releases the apps waiting on the walk, so their lookups skip
/// too; their uploads, once the walk is done, fetch the credential once and
/// write to the cache.
#[tokio::test]
async fn a_target_built_by_a_providers_executor_during_the_walk_joins_the_set() -> anyhow::Result<()>
{
    let (ws, counters, cache, _dir) = setup_with_executor(0)?;
    let closure = run(&ws.engine, "//app:all", "//auth:cache", false)
        .await?
        .context("the walk ran")?;
    assert!(closure.contains(&addr("//gen:b")), "{closure:?}");
    assert!(closure.contains(&addr("//gen:a")), "{closure:?}");
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    assert_eq!(lines(&counters.ran), 1, "the uploads fetched once");
    assert!(enabled(&ws.engine, "shared"));
    let skips = ws
        .engine
        .remote_caches()
        .credential_skips("shared")
        .context("skips")?;
    assert!(skips.closure_pending >= 1, "{skips:?}");
    let seen = cache.seen();
    assert!(puts(&seen) >= 4, "every app uploaded: {seen:?}");
    assert!(
        seen.iter().all(|s| s.after_fetch && s.authorized),
        "{seen:?}"
    );
    Ok(())
}

/// D36: while a provider builds through its executor, a lookup during the
/// walk skips the cache (`closure_pending`) rather than wait on it. The walk
/// is held by a slow target a provider builds under it, so the other apps'
/// lookups land during it. Their uploads come after the walk, and use the
/// cache: the skip was the lookup's, not the run's.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lookups_skip_while_the_closure_walk_runs() -> anyhow::Result<()> {
    let (ws, counters, cache, _dir) = setup_with_executor(3)?;
    let closure = run(&ws.engine, "//app:all", "//auth:cache", false)
        .await?
        .context("the walk ran")?;
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    assert_eq!(lines(&counters.ran), 1);
    let skips = ws
        .engine
        .remote_caches()
        .credential_skips("shared")
        .context("skips")?;
    // `//gen:b`, and the four apps, released by its build.
    assert!(skips.closure_pending >= 4, "{skips:?}");
    let seen = cache.seen();
    assert!(puts(&seen) >= 4, "every app uploaded: {seen:?}");
    assert!(
        seen.iter().all(|s| s.after_fetch && s.authorized),
        "{seen:?}"
    );
    Ok(())
}

/// D2: a target outside the closure waits for the walk instead of skipping,
/// for as long as the walk takes (no clock), and gets its remote hit. The
/// walk is held on `//gen:a`'s `get` until every app's lookup is waiting on
/// it, then for a while longer, and builds nothing. One workspace warms the
/// cache; a second, with a cold local cache (the next machine), pulls every
/// app instead of running it.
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
    // Held a while longer: the lookups keep waiting, none gives up.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rs.cache_closure_waiters(&credential), 4);
    assert!(!running.is_finished());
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

/// How long the cycle below may take. The walk's wait has no clock, so only
/// the provider build releasing `//app:a1` ends it: a run that does not
/// finish within this hangs.
const CYCLE_BOUND: Duration = Duration::from_secs(10);

/// D2, the cycle the spec feared: `//app:a1` starts the walk and would wait
/// on it; the walk resolves `//gen:a`, whose provider builds `//gen:b`
/// through its executor; `//gen:b` depends on `//app:a1`. Walk → provider
/// `get` → `//gen:b` → `//app:a1` → walk. The provider's build releases
/// `//app:a1` from its wait (it skips, `closure_pending`), so the run
/// finishes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_walk_never_waits_on_a_target_waiting_on_it() -> anyhow::Result<()> {
    let (ws, counters, cache, _dir) = setup_gen(&Gen {
        b_deps: &["//app:a1"],
        build: true,
        ..Gen::default()
    })?;
    let closure = tokio::time::timeout(
        CYCLE_BOUND,
        run(&ws.engine, "//app:a1", "//auth:cache", false),
    )
    .await
    .context("the walk and //app:a1 waited on each other")??
    .context("the walk ran")?;
    assert!(closure.contains(&addr("//gen:b")), "{closure:?}");
    assert!(!closure.contains(&addr("//app:a1")), "{closure:?}");
    let skips = ws
        .engine
        .remote_caches()
        .credential_skips("shared")
        .context("skips")?;
    // `//app:a1`, released by the build, and `//gen:b`, built under the walk.
    assert!(skips.closure_pending >= 2, "{skips:?}");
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
