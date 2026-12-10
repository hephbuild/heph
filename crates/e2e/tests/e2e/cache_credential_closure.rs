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
use heph::engine::{Engine, OutputMatcher, RemoteCacheDef, ResultOptions};
use heph::htaddr::Addr;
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
    let poisoned = |e: std::sync::PoisonError<_>| std::io::Error::other(e.to_string());
    seen.lock().map_err(poisoned)?.push(Seen {
        authorized,
        after_fetch: ran.exists(),
    });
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
fn write_fixture(ws: &Workspace, counters: &Counters, dep_extra: &str, slow_cli: bool) {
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
fn write_credential(ws: &Workspace, name: &str, sources: &str) {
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

fn write_apps(ws: &Workspace) {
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
    let rs = engine.new_state();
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
    let (closure, log) =
        capture_warnings(run(&f.ws.engine, "//app:all", "//auth:cache", false)).await;
    assert_eq!(closure?, Some(Vec::new()), "a failed walk keeps no set");
    let path = "//auth:cache → //tools:cli → //tools:dep → //auth:cache";
    assert_eq!(log.matches(path).count(), 1, "{log}");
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
