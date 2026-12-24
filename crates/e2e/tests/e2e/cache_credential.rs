//! A remote cache that names a credential (`credential:` on a cache, stage 3).
//!
//! The cache is an `http://` store served by [`KvServer`], a key-value server
//! speaking just enough HTTP/1.1 and WebDAV for object_store's `HttpStore`. It
//! records every request with its `Authorization` header and can refuse any
//! request that does not carry the credential's bearer, so a test reads off it
//! both what the client sent and whether anything reached the cache before the
//! credential was acquired.
//!
//! The credential, `//auth:cache`, is an `exec` source that appends a line to
//! `cred-ran` each time it runs, so a test counts fetches by that file's lines.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use heph::engine::cache_credential::CacheCredentialState;
use heph::engine::event::BuildEventKind;
use heph::engine::{Engine, HomeDir, OutputMatcher, RemoteCacheDef, ResultOptions};
use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The bearer the credential yields.
const TOKEN: &str = "e2e-cache-token";

/// The `Authorization` header a request made with [`TOKEN`] carries.
const BEARER: &str = "Bearer e2e-cache-token";

/// The cache's name in every fixture.
pub(crate) const CACHE: &str = "shared";

/// The credential every fixture's cache names.
pub(crate) const CREDENTIAL: &str = "//auth:cache";

/// A bound on every run: a lookup that waits on its own fetch hangs.
const BOUND: Duration = Duration::from_secs(120);

/// One request the server answered.
#[derive(Debug, Clone)]
pub(crate) struct Seen {
    method: String,
    path: String,
    auth: Option<String>,
    status: u16,
}

#[derive(Default)]
struct ServerState {
    /// Object bodies by request path (as the client encoded it).
    objects: Mutex<BTreeMap<String, Vec<u8>>>,
    log: Mutex<Vec<Seen>>,
    /// `Some((header, status))`: a request whose `Authorization` is not
    /// exactly `header` is refused with `status`.
    require: Mutex<Option<(String, u16)>>,
}

/// A key-value HTTP server on a loopback port, one thread per connection,
/// one request per connection.
pub(crate) struct KvServer {
    port: u16,
    state: Arc<ServerState>,
}

impl KvServer {
    /// A server that answers every request.
    pub(crate) fn open() -> anyhow::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").context("bind the cache server")?;
        let port = listener
            .local_addr()
            .context("cache server address")?
            .port();
        let state = Arc::new(ServerState::default());
        let accept_state = Arc::clone(&state);
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let state = Arc::clone(&accept_state);
                std::thread::spawn(move || {
                    // A connection the client dropped mid-request is its
                    // business; the server only answers whole requests.
                    let _unanswered: std::io::Result<()> = handle(stream, &state);
                });
            }
        });
        Ok(Self { port, state })
    }

    /// A server that refuses with `status` any request without [`BEARER`].
    pub(crate) fn requiring_bearer(status: u16) -> anyhow::Result<Self> {
        let server = Self::open()?;
        server.require(status);
        Ok(server)
    }

    fn require(&self, status: u16) {
        *self.state.require.lock().expect("require lock") = Some((BEARER.to_owned(), status));
    }

    fn uri(&self) -> String {
        format!("http://127.0.0.1:{}/cache", self.port)
    }

    pub(crate) fn seen(&self) -> Vec<Seen> {
        self.state.log.lock().expect("log lock").clone()
    }

    pub(crate) fn objects(&self) -> usize {
        self.state.objects.lock().expect("objects lock").len()
    }

    /// The cache's definition, naming [`CREDENTIAL`] when `credentialed`.
    pub(crate) fn cache(&self, credentialed: bool) -> RemoteCacheDef {
        RemoteCacheDef {
            name: CACHE.to_owned(),
            uri: self.uri(),
            read: true,
            write: true,
            concurrency: 4,
            endpoint: None,
            region: None,
            credential: credentialed
                .then(|| heph::htaddr::parse_addr(CREDENTIAL).expect("credential addr")),
        }
    }
}

/// Read one request from `stream`, answer it, and record it.
fn handle(stream: TcpStream, state: &ServerState) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(());
    }
    let mut words = line.split_whitespace();
    let method = words.next().unwrap_or_default().to_owned();
    let target = words.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default().to_owned();

    let mut auth = None;
    let mut length = 0usize;
    let mut chunked = false;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((name, value)) = header.split_once(':') else {
            continue;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "authorization" => auth = Some(value.to_owned()),
            "content-length" => length = value.parse().unwrap_or(0),
            "transfer-encoding" => chunked = value.eq_ignore_ascii_case("chunked"),
            _ => {}
        }
    }
    let body = if chunked {
        read_chunked(&mut reader)?
    } else {
        let mut body = vec![0; length];
        reader.read_exact(&mut body)?;
        body
    };

    let (status, content_type, payload) = answer(state, &method, &path, auth.as_deref(), body);
    state
        .log
        .lock()
        .map_err(|e| std::io::Error::other(e.to_string()))?
        .push(Seen {
            method: method.clone(),
            path,
            auth,
            status,
        });

    let mut out = stream;
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        reason(status),
        payload.len()
    );
    if let Some(ct) = content_type {
        head.push_str(&format!("Content-Type: {ct}\r\n"));
    }
    head.push_str("\r\n");
    out.write_all(head.as_bytes())?;
    if method != "HEAD" {
        out.write_all(&payload)?;
    }
    out.flush()
}

/// A chunked body, for a client that streams one.
fn read_chunked(reader: &mut impl std::io::BufRead) -> std::io::Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        reader.read_line(&mut line)?;
        let size = usize::from_str_radix(line.trim().split(';').next().unwrap_or_default(), 16)
            .map_err(std::io::Error::other)?;
        if size == 0 {
            line.clear();
            reader.read_line(&mut line)?;
            return Ok(body);
        }
        let mut chunk = vec![0; size + 2];
        reader.read_exact(&mut chunk)?;
        chunk.truncate(size);
        body.extend_from_slice(&chunk);
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        207 => "Multi-Status",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Method Not Allowed",
    }
}

/// The status, content type and body for one request.
fn answer(
    state: &ServerState,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Vec<u8>,
) -> (u16, Option<&'static str>, Vec<u8>) {
    if let Some((want, status)) = &*state.require.lock().expect("require lock")
        && auth != Some(want.as_str())
    {
        return (*status, None, Vec::new());
    }
    let mut objects = state.objects.lock().expect("objects lock");
    match method {
        "GET" | "HEAD" => match objects.get(path) {
            Some(bytes) => (200, None, bytes.clone()),
            None => (404, None, Vec::new()),
        },
        // Never a 404: object_store answers one with MKCOL and a retry.
        "PUT" => {
            objects.insert(path.to_owned(), body);
            (201, None, Vec::new())
        }
        "DELETE" => {
            objects.remove(path);
            (204, None, Vec::new())
        }
        "MKCOL" => (201, None, Vec::new()),
        // A listing (Depth: infinity): every object under `path`. None reads
        // as an empty list.
        "PROPFIND" => {
            let prefix = format!("{}/", path.trim_end_matches('/'));
            let listed: Vec<String> = objects
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .map(|(key, bytes)| {
                    format!(
                        "<response><href>{key}</href><propstat><prop>\
                         <getlastmodified>Thu, 01 Jan 1970 00:00:00 GMT</getlastmodified>\
                         <getcontentlength>{}</getcontentlength><resourcetype/></prop>\
                         <status>HTTP/1.1 200 OK</status></propstat></response>",
                        bytes.len()
                    )
                })
                .collect();
            if listed.is_empty() {
                return (404, None, Vec::new());
            }
            let xml = format!(
                "<?xml version=\"1.0\" encoding=\"utf-8\"?><multistatus xmlns=\"DAV:\">{}</multistatus>",
                listed.concat()
            );
            (207, Some("application/xml"), xml.into_bytes())
        }
        _ => (405, None, Vec::new()),
    }
}

/// Lines in `path`; 0 when it does not exist.
pub(crate) fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// `//auth:cache`, whose one source runs `script` after appending a line to
/// the returned counter, and yields `fields`.
pub(crate) fn write_credential(ws: &Workspace, script: &str, fields: &str) -> PathBuf {
    write_credential_presenting(ws, script, fields, "token")
}

/// [`write_credential`] whose presentation reads `${<presented>}`, a field
/// the source yields, so the declaration passes its parse-time kind check.
fn write_credential_presenting(
    ws: &Workspace,
    script: &str,
    fields: &str,
    presented: &str,
) -> PathBuf {
    let ran = ws.dir.path().join("cred-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> {ran}; {script}"],
                                 fields = {{{fields}}})],
       present = {{"env": {{"T": "${{{presented}}}"}}}})
"#,
            ran = ran.display()
        ),
    );
    ran
}

/// The credential yielding [`TOKEN`] as a bearer.
pub(crate) fn bearer_credential(ws: &Workspace) -> PathBuf {
    write_credential(
        ws,
        &format!(r#"printf '{{\"token\":\"{TOKEN}\"}}'"#),
        r#""token": "token""#,
    )
}

/// `//pkg:<name>` for each name: cacheable bash targets whose output is a
/// random number, so a re-run is told apart from a cache hit.
fn write_targets(ws: &Workspace, names: &[&str]) {
    let build: String = names
        .iter()
        .map(|n| {
            format!(
                "target(name = \"{n}\", driver = \"bash\", out = \"o.txt\",\n       \
                 run = \"echo $RANDOM$RANDOM$RANDOM > $OUT\")\n"
            )
        })
        .collect();
    ws.write_build_file("pkg", &build);
}

/// Run `addr` on `engine` in a request of its own, under [`BOUND`], and
/// drain its uploads.
async fn run(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    tokio::time::timeout(BOUND, common::run_drain(engine, addr))
        .await
        .context("the run hung")
}

/// Run every `addrs` concurrently in one request, under [`BOUND`].
async fn run_together(engine: &Arc<Engine>, addrs: &[&str]) -> anyhow::Result<Vec<String>> {
    run_together_in(engine, engine.new_state(), addrs).await
}

/// [`run_together`] in `rs`, which it drains.
async fn run_together_in(
    engine: &Arc<Engine>,
    rs: Arc<heph::engine::request_state::RequestState>,
    addrs: &[&str],
) -> anyhow::Result<Vec<String>> {
    let runs = addrs.iter().map(|addr| {
        let rs = Arc::clone(&rs);
        async move {
            let addr = heph::htaddr::parse_addr(addr)?;
            let r = Arc::clone(engine)
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await?;
            anyhow::Ok(common::artifact_string(&r))
        }
    });
    let outs = tokio::time::timeout(BOUND, futures::future::try_join_all(runs))
        .await
        .context("the runs hung")??;
    tokio::time::timeout(BOUND, common::drain(rs))
        .await
        .context("the drain hung")?;
    Ok(outs)
}

pub(crate) fn state(engine: &Engine) -> Option<CacheCredentialState> {
    engine.remote_caches().credential_state(CACHE)
}

/// Delete the on-disk local cache, so the next engine misses locally.
fn forget_local(ws: &Workspace) -> anyhow::Result<()> {
    std::fs::remove_dir_all(HomeDir::for_tests(ws.dir.path()).join("cache"))
        .context("rm local cache")
}

/// Every request the server saw that did not carry [`BEARER`].
fn unauthorized(seen: &[Seen]) -> Vec<&Seen> {
    seen.iter()
        .filter(|s| s.auth.as_deref() != Some(BEARER))
        .collect()
}

/// A `MakeWriter` into a shared buffer, for capturing warnings.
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

impl Captured {
    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().expect("log buffer")).into_owned()
    }
}

/// Run `fut` with a thread-local `warn` subscriber capturing into the
/// returned buffer. The callers run on a current-thread runtime, so every
/// task the run spawns is polled on this thread.
pub(crate) async fn capture_warnings<F: std::future::Future>(fut: F) -> (F::Output, String) {
    let log = Captured::default();
    let writer = log.clone();
    let out = {
        // A second live dispatcher: see `resources::clamp_is_logged_once_per_addr_per_request`.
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
    (out, log.text())
}

/// The warning a disabled cache logs, once per run.
const DISABLED: &str = "builds continue without it for the rest of this run";

/// D9, D11: every request the cache client makes carries the acquired bearer,
/// and a second invocation that misses locally is served from the cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cache_naming_a_credential_reads_with_its_material() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = bearer_credential(&ws);
    write_targets(&ws, &["t"]);

    let cold = run(&ws.engine, "//pkg:t").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(
        server.objects() > 0,
        "the cold run uploads: {:?}",
        server.seen()
    );
    assert_eq!(lines(&ran), 1, "one fetch for the run");

    forget_local(&ws)?;
    let warm_engine = ws.reopen()?;
    let warm = run(&warm_engine, "//pkg:t").await?;
    assert_eq!(warm, cold, "the warm run is served by the remote cache");
    assert_eq!(lines(&ran), 2, "one fetch per invocation");

    let seen = server.seen();
    assert!(
        seen.iter()
            .any(|s| s.method == "GET" && s.status == 200 && s.path.starts_with("/cache/")),
        "the warm run read the cache: {seen:?}"
    );
    assert!(
        unauthorized(&seen).is_empty(),
        "every request carries the bearer: {seen:?}"
    );
    Ok(())
}

/// The disk tier's entries.
fn stored(ws: &Workspace) -> anyhow::Result<Vec<PathBuf>> {
    let dir = ws.engine.home.join("auth");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir).context("read the credential store")? {
        let path = entry.context("credential store entry")?.path();
        if path.extension().is_some_and(|x| x == "json") {
            out.push(path);
        }
    }
    Ok(out)
}

/// D22 on the cache path: a cache credential read from the host environment
/// authenticates the cache, but its material is never written to the disk
/// tier, though the credential has a `ttl`. The next invocation acquires it
/// again rather than reading it back. `$HOME` is the variable, so no test sets
/// one; the cache requires it as the bearer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_env_derived_cache_credential_is_never_persisted() -> anyhow::Result<()> {
    let home = std::env::var("HOME").context("HOME is set in every test process")?;
    let bearer = format!("Bearer {home}");
    let server = KvServer::open()?;
    *server.state.require.lock().expect("require lock") = Some((bearer.clone(), 401));
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    ws.write_build_file(
        "auth",
        r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.env(["HOME"], kind = "bearer")], ttl = "1h",
       present = {"env": {"T": "${token}"}})
"#,
    );
    write_targets(&ws, &["t"]);

    let cold = run(&ws.engine, "//pkg:t").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(
        server.objects() > 0,
        "the cold run uploads: {:?}",
        server.seen()
    );
    assert!(stored(&ws)?.is_empty(), "the cold run persisted it");

    forget_local(&ws)?;
    let warm_engine = ws.reopen()?;
    let warm = run(&warm_engine, "//pkg:t").await?;
    assert_eq!(warm, cold, "the warm run is served by the remote cache");
    assert_eq!(state(&warm_engine), Some(CacheCredentialState::Enabled));
    assert!(stored(&ws)?.is_empty(), "the warm run persisted it");

    let seen = server.seen();
    assert!(
        seen.iter()
            .all(|s| s.auth.as_deref() == Some(bearer.as_str())),
        "every request carries the environment's bearer: {seen:?}"
    );
    Ok(())
}

/// I12: a credential that cannot be acquired disables the cache, not the
/// build; the warning names the sign-in command.
#[tokio::test]
async fn a_cache_whose_credential_fails_is_disabled_with_the_login_remedy() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    write_credential(&ws, "echo 'signed out' >&2; exit 3", r#""token": "token""#);
    write_targets(&ws, &["t"]);

    let (out, log) = capture_warnings(run(&ws.engine, "//pkg:t")).await;
    assert!(!out?.trim().is_empty(), "the target builds locally");
    assert!(
        log.contains(&format!(
            "To sign in again, run `heph auth login {CREDENTIAL}`"
        )),
        "{log}"
    );
    match state(&ws.engine) {
        Some(CacheCredentialState::Disabled { phase, remedy, .. }) => {
            assert_eq!(phase.as_str(), "acquire");
            assert_eq!(remedy, ["heph", "auth", "login", CREDENTIAL]);
        }
        other => panic!("the cache is disabled: {other:?}"),
    }
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// D18: a credentialed cache is never latency-probed, neither by the read
/// order nor by `measure_latency`, so nothing reaches it before the credential
/// is acquired, and a refusal of an anonymous probe never disables it early.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_credentialed_cache_is_not_probed_before_it_is_enabled() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(403)?;
    // Two plain caches, so the read order is measured rather than taken as is.
    let plain = |name: &str, dir: &Path| RemoteCacheDef {
        name: name.to_owned(),
        uri: format!("file://{}", dir.display()),
        read: true,
        write: false,
        concurrency: 4,
        endpoint: None,
        region: None,
        credential: None,
    };
    let a = tempfile::tempdir()?;
    let b = tempfile::tempdir()?;
    let ws = Workspace::with_remote_caches(vec![
        plain("a", a.path()),
        plain("b", b.path()),
        server.cache(true),
    ]);
    let ran = bearer_credential(&ws);
    write_targets(&ws, &["t"]);

    let latencies = ws.engine.remote_caches().measure_latency().await;
    let shared = latencies
        .iter()
        .find(|l| l.name == CACHE)
        .context("the credentialed cache is listed")?;
    assert_eq!(shared.latency, None, "not probed: {latencies:?}");
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    assert_eq!(lines(&ran), 0, "measuring latency fetches nothing");
    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped)
    );

    run(&ws.engine, "//pkg:t").await?;
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    let seen = server.seen();
    assert!(
        unauthorized(&seen).is_empty(),
        "nothing before acquisition: {seen:?}"
    );
    assert!(
        server.objects() > 0,
        "the enabled cache took the upload: {seen:?}"
    );
    Ok(())
}

/// The published hashes of a `cache.remote = "hashout"` dep are read from a
/// credentialed cache once its credential is fetched, so on an empty machine
/// the dep does not run for its cached dependent.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn published_hashes_are_read_with_the_credential() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(403)?;
    let shared = tempfile::tempdir()?;
    let runs = shared.path().join("runs");
    let build = format!(
        "target(name = \"p\", driver = \"bash\", out = \"p.txt\", cache = {{\"remote\": \"hashout\"}},\n       \
         run = \"echo x >> {}; echo p > $OUT\")\n\
         target(name = \"c\", driver = \"bash\", deps = [\":p\"], out = \"c.txt\", run = \"echo c > $OUT\")\n",
        runs.display()
    );
    for machine in ["warm", "cold"] {
        let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
        let ran = bearer_credential(&ws);
        ws.write_build_file("pkg", &build);
        let rs = ws.engine.new_state();
        let (addr, opts) = (
            heph::htaddr::parse_addr("//pkg:c")?,
            ResultOptions::default(),
        );
        Arc::clone(&ws.engine)
            .result_addr(rs.clone(), &addr, OutputMatcher::None, &opts)
            .await?;
        common::drain(rs).await;
        assert_eq!(lines(&ran), 1, "{machine}: the credential");
        assert_eq!(lines(&runs), 1, "{machine}: runs of `p`");
    }
    let seen = server.seen();
    assert!(unauthorized(&seen).is_empty(), "{seen:?}");
    Ok(())
}

/// D10: every target a local hit; nothing is acquired and the server sees no
/// request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fully_local_run_acquires_nothing() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::new();
    let ran = bearer_credential(&ws);
    write_targets(&ws, &["t", "u"]);
    let first = run_together(&ws.engine, &["//pkg:t", "//pkg:u"]).await?;

    let engine = ws.reopen_with_remote_caches(vec![server.cache(true)])?;
    let again = run_together(&engine, &["//pkg:t", "//pkg:u"]).await?;
    assert_eq!(again, first, "local hits");
    assert_eq!(lines(&ran), 0, "nothing acquired");
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    assert_eq!(state(&engine), Some(CacheCredentialState::NotBootstrapped));
    Ok(())
}

/// D18: a target that never looks in the remote cache (`cache = False`, or
/// `remote` off) takes its write lock directly and never fetches the cache's
/// credential.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_off_target_never_fetches_a_cache_credential() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = bearer_credential(&ws);
    ws.write_build_file(
        "pkg",
        r#"target(name = "uncached", driver = "bash", out = "o.txt", cache = False,
       run = "echo u > $OUT")
target(name = "local", driver = "bash", out = "o.txt", cache = {"remote": False},
       run = "echo l > $OUT")
"#,
    );

    let outs = run_together(&ws.engine, &["//pkg:uncached", "//pkg:local"]).await?;
    assert_eq!(
        outs.iter().map(|o| o.trim()).collect::<Vec<_>>(),
        ["u", "l"]
    );
    assert_eq!(lines(&ran), 0, "no fetch");
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    assert_eq!(
        state(&ws.engine),
        Some(CacheCredentialState::NotBootstrapped)
    );
    Ok(())
}

/// A `"hashout"` target sends only its output hashes, and fetches the cache's
/// credential for them as any other upload does, being the only target here.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hashout_target_publishes_with_the_cache_credential() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = bearer_credential(&ws);
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", out = "o.txt", cache = {"remote": "hashout"},
       run = "echo t > $OUT")
"#,
    );
    run(&ws.engine, "//pkg:t").await?;
    assert_eq!(lines(&ran), 1, "one fetch");
    let seen = server.seen();
    let puts: Vec<_> = seen.iter().filter(|s| s.method == "PUT").collect();
    let [put] = puts.as_slice() else {
        anyhow::bail!("want one upload: {seen:?}")
    };
    assert!(put.path.ends_with("/hashes-v1"), "{put:?}");
    assert_eq!(put.auth.as_deref(), Some(BEARER));
    assert!(put.status < 300, "{put:?}");
    Ok(())
}

/// `--force` looks in no remote cache, but on a `"hashout"` target it is what
/// replaces the published hashes, so it fetches the credential for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forced_hashout_target_publishes_with_the_cache_credential() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = bearer_credential(&ws);
    ws.write_build_file(
        "pkg",
        r#"target(name = "t", driver = "bash", out = "o.txt", cache = {"remote": "hashout"},
       run = "echo t > $OUT")
"#,
    );
    let rs = ws.engine.new_state();
    let opts = ResultOptions {
        force: true,
        ..Default::default()
    };
    let addr = heph::htaddr::parse_addr("//pkg:t")?;
    let forced = Arc::clone(&ws.engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
    tokio::time::timeout(BOUND, forced)
        .await
        .context("the run hung")??;
    tokio::time::timeout(BOUND, common::drain(rs))
        .await
        .context("the drain hung")?;

    assert_eq!(lines(&ran), 1, "one fetch");
    let seen = server.seen();
    let puts: Vec<_> = seen.iter().filter(|s| s.method == "PUT").collect();
    let [put] = puts.as_slice() else {
        anyhow::bail!("want one upload: {seen:?}")
    };
    assert!(put.path.ends_with("/hashes-v1"), "{put:?}");
    assert_eq!(put.auth.as_deref(), Some(BEARER));
    assert!(put.status < 300, "{put:?}");
    Ok(())
}

/// I5: a tool the credential's source runs, present only in the cache that
/// credential unlocks, is built locally; the server sees no request before
/// the credential was acquired.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn step_one_never_reads_an_authenticated_cache() -> anyhow::Result<()> {
    const CLI: &str = "heph-e2e-cache-cred-cli";
    let server = KvServer::open()?;
    // Populate the cache with the tool, through the same server unlocked.
    let ws = Workspace::with_remote_caches(vec![server.cache(false)]);
    let built = ws.dir.path().join("tool-built");
    let ran = ws.dir.path().join("cred-ran");
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{ran}'\nprintf '{{\"token\":\"{TOKEN}\"}}'\n",
            ran = ran.display()
        ),
    );
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "echo x >> {built}; cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built = built.display()
        ),
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "cache", driver = "auth.credential",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"token": "token"}}, tools = ["//tools:cli"])],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
        ),
    );
    write_targets(&ws, &["t"]);
    run(&ws.engine, "//tools:cli").await?;
    assert_eq!(lines(&built), 1);
    let populated = server.objects();
    assert!(
        populated > 0,
        "the tool is in the cache: {:?}",
        server.seen()
    );

    // The next invocation: no local cache, and the cache wants the bearer.
    forget_local(&ws)?;
    server.require(401);
    let before = server.seen().len();
    let engine = ws.reopen_with_remote_caches(vec![server.cache(true)])?;
    run(&engine, "//pkg:t").await?;

    assert_eq!(lines(&ran), 1, "one fetch");
    assert_eq!(
        lines(&built),
        2,
        "the tool was built locally, not read from the cache"
    );
    assert_eq!(state(&engine), Some(CacheCredentialState::Enabled));
    let seen = server.seen();
    let after = seen.get(before..).unwrap_or_default();
    assert!(!after.is_empty(), "the enabled cache was used");
    assert!(
        unauthorized(after).is_empty(),
        "nothing before acquisition: {after:?}"
    );
    Ok(())
}

/// D10, D34, D36: many targets miss locally at once, none of them in the
/// credential's closure. A lookup that lands while the closure walk runs
/// skips the cache; every later one waits for the request's one fetch rather
/// than start its own. The credential's command runs once, every target
/// finishes, and the cache sees nothing unsigned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_first_lookups_fetch_once() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = write_credential(
        &ws,
        &format!(r#"sleep 1; printf '{{\"token\":\"{TOKEN}\"}}'"#),
        r#""token": "token""#,
    );
    let names = ["t0", "t1", "t2", "t3", "t4", "t5"];
    write_targets(&ws, &names);
    let addrs: Vec<String> = names.iter().map(|n| format!("//pkg:{n}")).collect();
    let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();

    let outs = run_together(&ws.engine, &addrs).await?;
    assert!(outs.iter().all(|o| !o.trim().is_empty()), "{outs:?}");
    assert_eq!(lines(&ran), 1, "one command run");
    assert_eq!(state(&ws.engine), Some(CacheCredentialState::Enabled));
    assert!(
        unauthorized(&server.seen()).is_empty(),
        "{:?}",
        server.seen()
    );
    Ok(())
}

/// D37, I12: a failed first fetch disables the cache once: one warning, and
/// later lookups, in the same request or the next, skip it with no command
/// run.
#[tokio::test]
async fn a_failed_first_fetch_disables_once() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    let ran = write_credential(&ws, "exit 3", r#""token": "token""#);
    write_targets(&ws, &["t0", "t1", "t2", "t3"]);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (outs, log) = capture_warnings(async {
        let first = ws.engine.new_state_with_events(false, Some(tx.clone()));
        let together =
            run_together_in(&ws.engine, first, &["//pkg:t0", "//pkg:t1", "//pkg:t2"]).await?;
        let second = ws.engine.new_state_with_events(false, Some(tx));
        let next = run_together_in(&ws.engine, second, &["//pkg:t3"]).await?;
        anyhow::Ok((together, next))
    })
    .await;
    let (together, next) = outs?;
    assert!(together.iter().chain(&next).all(|o| !o.trim().is_empty()));
    assert_eq!(lines(&ran), 1, "one command run");
    assert_eq!(log.matches(DISABLED).count(), 1, "one warning: {log}");
    let mut events = Vec::new();
    while let Ok(e) = rx.try_recv() {
        events.push(e);
    }
    assert_eq!(
        disabled_events(&events).len(),
        1,
        "one D28 event over both requests: {:?}",
        disabled_events(&events)
    );
    assert!(
        matches!(
            state(&ws.engine),
            Some(CacheCredentialState::Disabled { .. })
        ),
        "{:?}",
        state(&ws.engine)
    );
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// D10: material that does not fit the cache's scheme is reported once per
/// run, whatever the number of targets that missed; the targets build.
#[tokio::test]
async fn a_cache_kind_mismatch_is_reported_once() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    // An `id_token` passes the presenter's check at parse (it reads
    // `${id_token}`), but is neither a token nor a username and password: no
    // fit for http, found only at the first fetch.
    let ran = write_credential_presenting(
        &ws,
        r#"printf '{\"id_token\":\"kind-mismatch-material\"}'"#,
        r#""id_token": "id_token""#,
        "id_token",
    );
    write_targets(&ws, &["t0", "t1", "t2", "t3"]);

    let (outs, log) = capture_warnings(async {
        let together = run_together(&ws.engine, &["//pkg:t0", "//pkg:t1", "//pkg:t2"]).await?;
        let next = run(&ws.engine, "//pkg:t3").await?;
        anyhow::Ok((together, next))
    })
    .await;
    let (together, next) = outs?;
    assert!(together.iter().chain([&next]).all(|o| !o.trim().is_empty()));
    assert_eq!(lines(&ran), 1, "one command run");
    assert_eq!(log.matches(DISABLED).count(), 1, "one report: {log}");
    assert!(log.contains("does not fit the cache"), "{log}");
    assert!(
        !log.contains("kind-mismatch-material"),
        "no material in the report: {log}"
    );
    match state(&ws.engine) {
        Some(CacheCredentialState::Disabled { phase, .. }) => assert_eq!(phase.as_str(), "kind"),
        other => panic!("the cache is disabled: {other:?}"),
    }
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

/// Every `RemoteCacheDisabled` in `events`, as `(cache, credential, phase,
/// remedy)`.
fn disabled_events(
    events: &[heph::engine::event::BuildEvent],
) -> Vec<(String, String, &'static str, Vec<String>)> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::RemoteCacheDisabled {
                cache,
                credential,
                phase,
                remedy,
                ..
            } => Some((
                cache.clone(),
                credential.clone(),
                phase.as_str(),
                remedy.clone(),
            )),
            _ => None,
        })
        .collect()
}

/// D28: on the batch path (what `heph run` drives), a turned-off cache is
/// one typed event naming the cache, the credential, the phase and the
/// sign-in argv; the batch ends with the cache's skips by reason; and the
/// end-of-run summary, built from those events, names the cache and the
/// remedy.
#[tokio::test]
async fn a_disabled_cache_is_a_typed_event_and_in_the_summary() -> anyhow::Result<()> {
    let server = KvServer::requiring_bearer(401)?;
    let ws = Workspace::with_remote_caches(vec![server.cache(true)]);
    write_credential(&ws, "echo 'signed out' >&2; exit 3", r#""token": "token""#);
    write_targets(&ws, &["t0", "t1", "t2"]);

    let pkg = heph::htmatcher::Matcher::Package(heph::htpkg::PkgBuf::from("pkg"));
    let (res, events) = tokio::time::timeout(BOUND, common::run_drain_events(&ws.engine, &pkg))
        .await
        .context("the run hung")?;
    res.context("the batch builds locally")?;

    let login = ["heph", "auth", "login", CREDENTIAL]
        .map(str::to_owned)
        .to_vec();
    assert_eq!(
        disabled_events(&events),
        [(CACHE.to_owned(), CREDENTIAL.to_owned(), "acquire", login)],
        "one typed turn-off"
    );
    let skips: Vec<&BTreeMap<String, u64>> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::RemoteCacheSkips {
                cache,
                credential,
                skips,
            } if cache == CACHE && credential == CREDENTIAL => Some(skips),
            _ => None,
        })
        .collect();
    let last = skips
        .last()
        .context("the batch reports the cache's skips")?;
    // Every target skipped it, while the walk ran (`closure_pending`) or
    // after the turn-off (`disabled`), the one whose fetch turned it off
    // included; which reason, depends on timing.
    assert!(
        last.values().sum::<u64>() >= 1,
        "the other targets skipped it: {last:?}"
    );

    let mut summary = heph::tui::progress::BuildState::new();
    for e in &events {
        summary.apply(e);
    }
    let lines = summary.cache_credential_lines();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with(&format!(
            "remote cache \"{CACHE}\" off: credential {CREDENTIAL} could not be acquired"
        )) && lines[0].contains(&format!("sign in: heph auth login {CREDENTIAL}"))
            && lines[0].contains(" skipped ("),
        "{lines:?}"
    );
    assert!(server.seen().is_empty(), "{:?}", server.seen());
    Ok(())
}

mod refresh;

mod fetch;
