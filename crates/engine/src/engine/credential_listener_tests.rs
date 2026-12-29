//! The listener against a fixture presenter: it binds loopback, forwards a
//! request with the declared headers and the live material, writes back the
//! presenter's response, refuses a request naming another host, holds its
//! limits, and is gone when its run is.

use super::*;
use crate::engine::credential::{Acquired, CredentialCell, CredentialTeardown, Rerun};
use crate::engine::credential_refresh::Clock;
use crate::engine::credential_store::CredentialStore;
use crate::engine::live_credential::{FakeRun, LiveRun, Refresher};
use futures::FutureExt as _;
use hbuiltins::plugincredential::{CredentialDef, SourceDecl, SourceKind};
use hplugin::credential::Material;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::time::SystemTime;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Echoes what it was handed; a path of `/big` answers over the bound,
/// `/fail` fails, and `/bad-status` and `/bad-header` answer what is no
/// HTTP response.
struct Fixture;

#[async_trait::async_trait]
impl ListenerHost for Fixture {
    async fn admit(&self, _: &str, _: &ServeRequest) -> anyhow::Result<Admission> {
        Ok(Admission::Admit)
    }

    async fn serve(&self, component: &str, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        match req.path.as_str() {
            "/fail" => anyhow::bail!("the fixture refuses"),
            "/big" => Ok(ServeResponse {
                status: 200,
                headers: Vec::new(),
                body: vec![b'x'; RENDERED_MAX_BYTES + 1],
            }),
            "/bad-status" => Ok(ServeResponse {
                status: 1000,
                ..ServeResponse::default()
            }),
            "/bad-header" => Ok(ServeResponse {
                status: 200,
                headers: vec![("a b".to_string(), "v\nw".to_string())],
                body: Vec::new(),
            }),
            _ => Ok(ServeResponse {
                status: 299,
                headers: vec![("x-fixture".to_string(), component.to_string())],
                body: serde_json::to_vec(&serde_json::json!({
                    "method": req.method,
                    "path": req.path,
                    "query": req.query,
                    "headers": req.headers,
                    "token": req.material.as_ref().and_then(|m| m.fields.get("token")),
                    "material_error": req.material_error,
                    "config": req.config,
                }))?,
            }),
        }
    }
}

fn def() -> CredentialDef {
    CredentialDef {
        sources: vec![SourceDecl {
            kind: SourceKind::Env {
                fields: Default::default(),
                names: vec!["X".to_string()],
                yields: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        }],
        present: None,
        ttl: None,
        persist: true,
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
}

fn acquired(material: Material) -> Acquired {
    Acquired {
        memory_only: false,
        material,
        source: "exec(test)".to_string(),
        source_index: 0,
        acquired_at: SystemTime::now() - Duration::from_secs(7200),
        key: "k".to_string(),
        flight_key: "k".to_string(),
        from_disk: false,
        env_derived: false,
        kept: None,
        derived_from: Vec::new().into(),
    }
}

/// A source that fails whenever it is re-run.
fn failing() -> FakeRun {
    Arc::new(|| async { Err(anyhow::anyhow!("the CLI exited 1: session expired")) }.boxed())
}

/// A source that, after `delay`, yields `fresh`, valid for an hour, counting
/// its runs in `calls` and its completed runs in `done`.
fn minting(delay: Duration, calls: &Arc<AtomicUsize>, done: &Arc<AtomicUsize>) -> FakeRun {
    let (calls, done) = (Arc::clone(calls), Arc::clone(done));
    Arc::new(move || {
        let (calls, done) = (Arc::clone(&calls), Arc::clone(&done));
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(delay).await;
            done.fetch_add(1, Ordering::SeqCst);
            Ok(Rerun::Acquired(Acquired {
                acquired_at: SystemTime::now(),
                ..acquired(token("fresh", Some(now_secs() + 3600)))
            }))
        }
        .boxed()
    })
}

/// A source whose re-run never ends, counting its starts.
fn parked(calls: &Arc<AtomicUsize>) -> FakeRun {
    let calls = Arc::clone(calls);
    Arc::new(move || {
        calls.fetch_add(1, Ordering::SeqCst);
        std::future::pending().boxed()
    })
}

/// A live hold on `material`, re-run through `run`.
fn live_with(material: Material, run: FakeRun) -> Arc<LiveCredential> {
    let addr = hmodel::htaddr::parse_addr("//auth:cred").expect("addr");
    LiveCredential::with_parts(
        &addr,
        acquired(material),
        Arc::new(CredentialCell::default()),
        Arc::new(Refresher::fake(def(), 0, run)),
        CredentialStore::new(Path::new("/nonexistent/heph-listener-tests")),
        Clock::fake(SystemTime::now()).0,
        LiveRun::detached(),
    )
}

fn token(token: &str, expires_at: Option<u64>) -> Material {
    Material {
        fields: [("token".to_string(), token.to_string())].into(),
        expires_at,
        ..Material::default()
    }
}

/// Lapsed an hour ago.
fn lapsed() -> Material {
    token("stale", Some(now_secs() - 3600))
}

fn new_listener(live: Arc<LiveCredential>) -> NewListener {
    NewListener {
        addr: hmodel::htaddr::parse_addr("//auth:cred").expect("addr"),
        component: "fixture.http".to_string(),
        config: serde_json::json!({"k": "v"}),
        headers: vec!["X-Wanted".to_string()],
        body: false,
        unreachable_hint: String::new(),
        live,
    }
}

fn bind_live(live: Arc<LiveCredential>) -> CredentialListener {
    CredentialListener::bind(new_listener(live), Arc::new(Fixture)).expect("bind")
}

fn bind(material: Material) -> CredentialListener {
    bind_live(live_with(material, failing()))
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .build()
        .expect("client")
}

/// A GET of `path` naming `host`, as raw bytes.
fn get(path: &str, host: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n")
}

/// Send `request` on a new connection and read until the server closes it.
async fn raw(address: &str, request: &str) -> String {
    let mut s = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    s.write_all(request.as_bytes()).await.expect("write");
    let mut out = Vec::new();
    s.read_to_end(&mut out).await.expect("read");
    String::from_utf8_lossy(&out).into_owned()
}

fn status(response: &str) -> u16 {
    response
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or_else(|| panic!("no status line: {response:?}"))
}

/// It listens on loopback, hands the presenter the method, path, query, the
/// declared headers only and the held material, and writes back exactly the
/// status, headers and body the presenter answered.
#[tokio::test]
async fn listener_forwards_a_request_and_writes_back_the_answer() {
    let listener = bind(token("tok-1", None));
    let address = listener.address();
    assert!(address.starts_with("127.0.0.1:"), "{address}");
    assert_ne!(address, "127.0.0.1:0");

    let res = client()
        .get(format!("http://{address}/a/b?x=1&y"))
        .header("x-wanted", "one")
        .header("X-Wanted", "two")
        .header("x-unwanted", "dropped")
        .send()
        .await
        .expect("send");
    assert_eq!(res.status().as_u16(), 299);
    assert_eq!(
        res.headers().get("x-fixture").map(|v| v.as_bytes()),
        Some(&b"fixture.http"[..])
    );
    let body: serde_json::Value = res.json().await.expect("json");
    assert_eq!(
        body,
        serde_json::json!({
            "method": "GET",
            "path": "/a/b",
            "query": "x=1&y",
            "headers": {"x-wanted": "one, two"},
            "token": "tok-1",
            "material_error": null,
            "config": {"k": "v"},
        })
    );
}

/// Lapsed material whose refresh fails reaches the presenter as the reason,
/// not as material; a presenter error, an answer over the bound, and an
/// answer that is no HTTP response (a status out of range, a header name
/// with a space) are each a 500 naming the credential and the presenter.
#[tokio::test]
async fn listener_reports_a_failed_refresh_and_a_failed_answer() {
    let listener = bind(lapsed());
    let base = format!("http://{}", listener.address());
    let c = client();

    let body: serde_json::Value = c
        .get(format!("{base}/x"))
        .send()
        .await
        .expect("send")
        .json()
        .await
        .expect("json");
    assert_eq!(body["token"], serde_json::Value::Null, "{body}");
    let why = body["material_error"].as_str().expect("a reason");
    assert!(why.contains("session expired"), "{why}");

    for (path, want) in [
        ("/fail", "the fixture refuses"),
        ("/big", "-byte bound"),
        ("/bad-status", "invalid HTTP response"),
        ("/bad-header", "invalid HTTP response"),
    ] {
        let res = c.get(format!("{base}{path}")).send().await.expect("send");
        assert_eq!(res.status().as_u16(), 500, "{path}");
        let text = res.text().await.expect("text");
        assert!(text.contains(want), "{path}: {text}");
        assert!(text.contains("//auth:cred"), "{path}: {text}");
        assert!(text.contains("`fixture.http`"), "{path}: {text}");
    }
    // Still answering after them.
    let res = c.get(format!("{base}/x")).send().await.expect("send");
    assert_eq!(res.status().as_u16(), 299);
}

/// A request naming any host but the listener's own address (a page that
/// rebound its name to 127.0.0.1), or none, is refused before any material
/// is fetched: the lapsed material's source is never run for it.
#[tokio::test]
async fn listener_refuses_a_request_naming_another_host() {
    let (calls, done) = (Arc::default(), Arc::default());
    let listener = bind_live(live_with(lapsed(), minting(Duration::ZERO, &calls, &done)));
    let address = listener.address();
    let port = address.rsplit(':').next().expect("port");

    for request in [
        get("/x", &format!("evil.example:{port}")),
        get("/x", "localhost"),
        format!("GET http://evil.example:{port}/x HTTP/1.1\r\nHost: {address}\r\n\r\n"),
        "GET /x HTTP/1.0\r\n\r\n".to_string(),
    ] {
        let answer = raw(&address, &request).await;
        assert_eq!(status(&answer), 403, "{request:?}: {answer}");
        assert!(answer.contains(&format!("Host {address}")), "{answer}");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a refused request refreshed"
    );

    // Its own address is answered.
    let answer = raw(&address, &get("/x", &address)).await;
    assert_eq!(status(&answer), 299, "{answer}");
}

/// Lapsed material is refreshed once for every request waiting on it, and
/// each of them is served the refreshed token.
#[tokio::test]
async fn listener_serves_refreshed_material_refreshed_once() {
    let (calls, done) = (Arc::default(), Arc::default());
    let listener = bind_live(live_with(
        lapsed(),
        minting(Duration::from_millis(200), &calls, &done),
    ));
    let base = format!("http://{}", listener.address());
    let c = client();
    let answers = futures::future::join_all((0..8).map(|_| {
        let (c, base) = (c.clone(), base.clone());
        async move {
            let body: serde_json::Value = c
                .get(format!("{base}/token"))
                .send()
                .await
                .expect("send")
                .json()
                .await
                .expect("json");
            body
        }
    }))
    .await;
    for body in &answers {
        assert_eq!(body["token"], "fresh", "{body}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one refresh for all");
}

/// Admits a request whose `x-wanted` is the listener's secret and refuses
/// any other with a 401, as a presenter checking its secret does; a path of
/// `/admit-fails` fails to judge. Answers an admitted one as [`Fixture`]
/// does. Counts its calls of each method.
#[derive(Default)]
struct GateFixture {
    admits: AtomicUsize,
    serves: AtomicUsize,
}

#[async_trait::async_trait]
impl ListenerHost for GateFixture {
    async fn admit(&self, _: &str, req: &ServeRequest) -> anyhow::Result<Admission> {
        self.admits.fetch_add(1, Ordering::SeqCst);
        if req.material.is_some() || req.material_error.is_some() {
            anyhow::bail!("admit was handed material");
        }
        if req.path == "/admit-fails" {
            anyhow::bail!("the fixture cannot judge");
        }
        if req.headers.get("x-wanted") == Some(&req.secret) {
            return Ok(Admission::Admit);
        }
        Ok(Admission::Refuse(ServeResponse {
            status: 401,
            headers: vec![("x-refused".to_string(), "1".to_string())],
            body: b"not yours".to_vec(),
        }))
    }

    async fn serve(&self, component: &str, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        self.serves.fetch_add(1, Ordering::SeqCst);
        Fixture.serve(component, req).await
    }
}

fn bind_gate(live: Arc<LiveCredential>) -> (CredentialListener, Arc<GateFixture>) {
    let fixture = Arc::new(GateFixture::default());
    let listener = CredentialListener::bind(
        new_listener(live),
        Arc::clone(&fixture) as Arc<dyn ListenerHost>,
    )
    .expect("bind");
    (listener, fixture)
}

/// A GET of `path` to `address` carrying `x-wanted: wanted`.
fn get_with(path: &str, address: &str, wanted: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: {address}\r\nX-Wanted: {wanted}\r\n\r\n")
}

/// A request the presenter does not admit is answered with its refusal at
/// once, and the run's lapsed material is not refreshed for it: the source
/// (one that would never finish) is never started, and `serve` never
/// called. An `admit` that fails is a 500 naming the presenter, also
/// fetching nothing.
#[tokio::test]
async fn an_unadmitted_request_starts_no_refresh() {
    let calls = Arc::default();
    let (listener, gate) = bind_gate(live_with(lapsed(), parked(&calls)));
    let address = listener.address();
    for request in [
        get("/token", &address),
        get_with("/token", &address, "a-guess"),
    ] {
        let answer = tokio::time::timeout(Duration::from_secs(10), raw(&address, &request))
            .await
            .expect("a refused request waited on the refresh");
        assert_eq!(status(&answer), 401, "{answer}");
        assert!(answer.contains("x-refused: 1"), "{answer}");
        assert!(answer.ends_with("not yours"), "{answer}");
    }
    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        raw(&address, &get("/admit-fails", &address)),
    )
    .await
    .expect("a failed judgement waited on the refresh");
    assert_eq!(status(&answer), 500, "{answer}");
    assert!(
        answer.contains("presenter `fixture.http`") && answer.contains("the fixture cannot judge"),
        "{answer}"
    );
    assert_eq!(gate.admits.load(Ordering::SeqCst), 3);
    assert_eq!(gate.serves.load(Ordering::SeqCst), 0, "serve was called");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the source was started");
}

/// A request carrying the secret is admitted, and served the material
/// refreshed for it, as before the judgement existed.
#[tokio::test]
async fn an_admitted_request_is_served_refreshed_material() {
    let (calls, done) = (Arc::default(), Arc::default());
    let (listener, gate) = bind_gate(live_with(
        lapsed(),
        minting(Duration::from_millis(50), &calls, &done),
    ));
    let address = listener.address();
    let secret = listener.handle().secret;
    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        raw(&address, &get_with("/token", &address, &secret)),
    )
    .await
    .expect("answered");
    assert_eq!(status(&answer), 299, "{answer}");
    assert!(answer.contains("\"token\":\"fresh\""), "{answer}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate.admits.load(Ordering::SeqCst), 1);
    assert_eq!(gate.serves.load(Ordering::SeqCst), 1);
}

/// A source whose re-run, counted in `calls`, waits for a permit of `gate`
/// and then yields `fresh`, valid for an hour.
fn gated(calls: &Arc<AtomicUsize>, gate: &Arc<tokio::sync::Semaphore>) -> FakeRun {
    let (calls, gate) = (Arc::clone(calls), Arc::clone(gate));
    Arc::new(move || {
        let (calls, gate) = (Arc::clone(&calls), Arc::clone(&gate));
        async move {
            calls.fetch_add(1, Ordering::SeqCst);
            gate.acquire().await.expect("gate open").forget();
            Ok(Rerun::Acquired(Acquired {
                acquired_at: SystemTime::now(),
                ..acquired(token("fresh", Some(now_secs() + 3600)))
            }))
        }
        .boxed()
    })
}

/// While an admitted request's refresh is running, a flood of requests the
/// presenter refuses, twice [`MAX_CONNECTIONS`], is answered without
/// waiting on it, so it holds no slot: a second admitted request sent amid
/// the flood still gets one, and both admitted requests are served the one
/// refresh once it ends.
#[tokio::test]
async fn a_flood_of_unadmitted_requests_does_not_starve_an_admitted_one() {
    let calls = Arc::default();
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let (listener, gate_fixture) = bind_gate(live_with(lapsed(), gated(&calls, &gate)));
    let address = listener.address();
    let secret = listener.handle().secret;
    let admitted = get_with("/token", &address, &secret);

    let first = tokio::spawn(raw_owned(address.clone(), admitted.clone()));
    tokio::time::timeout(Duration::from_secs(10), async {
        while calls.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the admitted request started no refresh");

    // Twice the slots, on either side of the second admitted request: kept
    // under a default macOS descriptor limit of 256.
    let flood = MAX_CONNECTIONS;
    let refused = get("/token", &address);
    let mut tasks: Vec<_> = (0..flood)
        .map(|_| tokio::spawn(raw_owned(address.clone(), refused.clone())))
        .collect();
    let second = tokio::spawn(raw_owned(address.clone(), admitted.clone()));
    tasks.extend((0..flood).map(|_| tokio::spawn(raw_owned(address.clone(), refused.clone()))));
    let answers = tokio::time::timeout(Duration::from_secs(20), futures::future::join_all(tasks))
        .await
        .expect("a refused request waited on the refresh, or for a slot one held");
    for answer in answers {
        let answer = answer.expect("task");
        assert_eq!(status(&answer), 401, "{answer}");
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "the flood started a refresh"
    );

    gate.add_permits(1);
    for admitted in [first, second] {
        let answer = tokio::time::timeout(Duration::from_secs(10), admitted)
            .await
            .expect("an admitted request was starved")
            .expect("task");
        assert_eq!(status(&answer), 299, "{answer}");
        assert!(answer.contains("\"token\":\"fresh\""), "{answer}");
    }
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(gate_fixture.serves.load(Ordering::SeqCst), 2);
}

/// [`raw`], owning its arguments, to spawn.
async fn raw_owned(address: String, request: String) -> String {
    raw(&address, &request).await
}

/// A client that sends its request and closes while the refresh it started
/// is still running does not cancel it: the refresh completes and the run
/// holds what it got, so the client's retry is answered at once.
#[tokio::test]
async fn a_client_closing_mid_refresh_does_not_cancel_it() {
    let (calls, done) = (Arc::default(), Arc::default());
    let live = live_with(lapsed(), minting(Duration::from_millis(300), &calls, &done));
    let listener = bind_live(Arc::clone(&live));
    let address = listener.address();

    let mut s = tokio::net::TcpStream::connect(&address)
        .await
        .expect("connect");
    s.write_all(get("/token", &address).as_bytes())
        .await
        .expect("write");
    while calls.load(Ordering::SeqCst) == 0 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(s);

    tokio::time::timeout(Duration::from_secs(10), async {
        while done.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the refresh was cancelled with its client");
    // Adopted, not only run.
    tokio::time::timeout(Duration::from_secs(10), async {
        while live.held().material.fields.get("token").map(String::as_str) != Some("fresh") {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the refreshed material was not adopted");
    let answer = raw(&address, &get("/token", &address)).await;
    assert!(answer.contains("\"token\":\"fresh\""), "{answer}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

/// A POST whose announced body never comes is answered (the presenter reads
/// no body), and its connection is closed after the answer, so it holds no
/// slot.
#[tokio::test]
async fn a_post_with_an_unsent_body_is_answered_and_closed() {
    let listener = bind(token("tok", None));
    let address = listener.address();
    let request = format!("POST /x HTTP/1.1\r\nHost: {address}\r\nContent-Length: 1000000\r\n\r\n");
    let answer = tokio::time::timeout(Duration::from_secs(10), raw(&address, &request))
        .await
        .expect("the connection was held open");
    assert_eq!(status(&answer), 299, "{answer}");
    assert!(answer.contains("\"method\":\"POST\""), "{answer}");
}

/// Answers with the length of the body it was handed and whether it is all
/// `a`, counting its calls.
#[derive(Default)]
struct BodyFixture {
    calls: AtomicUsize,
}

#[async_trait::async_trait]
impl ListenerHost for BodyFixture {
    async fn admit(&self, _: &str, _: &ServeRequest) -> anyhow::Result<Admission> {
        Ok(Admission::Admit)
    }

    async fn serve(&self, _: &str, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ServeResponse {
            status: 200,
            headers: Vec::new(),
            body: serde_json::to_vec(&serde_json::json!({
                "len": req.body.len(),
                "all_a": req.body.iter().all(|b| *b == b'a'),
            }))?,
        })
    }
}

/// A listener handed bodies (when `body`), held to `limits`, answered by a
/// [`BodyFixture`].
fn bind_body(body: bool, limits: Limits) -> (CredentialListener, Arc<BodyFixture>) {
    let fixture = Arc::new(BodyFixture::default());
    let listener = CredentialListener::bind_limited(
        NewListener {
            body,
            ..new_listener(live_with(token("tok", None), failing()))
        },
        Arc::clone(&fixture) as Arc<dyn ListenerHost>,
        limits,
    )
    .expect("bind");
    (listener, fixture)
}

/// The default limits with a body timeout short enough to wait out.
fn body_limits() -> Limits {
    Limits {
        body_timeout: Duration::from_millis(500),
        ..Limits::DEFAULT
    }
}

/// Write `head` then `body` on a new connection (closing the write side
/// after when `close`), and read what comes back until the listener closes,
/// within a bound. A write the listener cut short (it answered first) is
/// not a failure: its answer is still read.
async fn exchange(address: &str, head: &str, body: &[u8], close: bool) -> String {
    let mut s = tokio::net::TcpStream::connect(address)
        .await
        .expect("connect");
    s.write_all(head.as_bytes()).await.expect("write the head");
    let wrote = s.write_all(body).await.is_ok();
    if close {
        s.shutdown().await.expect("close the write side");
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(n @ 1..) = s.read(&mut buf).await {
            out.extend(buf.iter().take(n));
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no answer, and not closed (body written: {wrote})"));
    String::from_utf8_lossy(&out).into_owned()
}

fn post(address: &str, length: usize) -> String {
    format!("POST /token HTTP/1.1\r\nHost: {address}\r\nContent-Length: {length}\r\n\r\n")
}

/// `body` as one chunk of a chunked body, so nothing announces its length.
fn chunked(address: &str, body: &[u8]) -> (String, Vec<u8>) {
    let head =
        format!("POST /token HTTP/1.1\r\nHost: {address}\r\nTransfer-Encoding: chunked\r\n\r\n");
    let mut out = format!("{:x}\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    out.extend_from_slice(b"\r\n0\r\n\r\n");
    (head, out)
}

/// The JSON body of a [`BodyFixture`] answer.
fn echoed(answer: &str) -> serde_json::Value {
    let (_, body) = answer.split_once("\r\n\r\n").expect("a body");
    serde_json::from_str(body.trim()).unwrap_or_else(|e| panic!("{e}: {answer}"))
}

/// A body of exactly [`LISTENER_BODY_MAX_BYTES`] reaches the presenter
/// whole, announced or chunked; one byte more is refused (413) naming the
/// cap, and the presenter is never called for it.
#[tokio::test]
async fn a_body_at_the_cap_is_delivered_and_one_byte_more_is_refused() {
    let (listener, fixture) = bind_body(true, Limits::DEFAULT);
    let address = listener.address();
    let secret = listener.handle().secret;
    let at_cap = vec![b'a'; LISTENER_BODY_MAX_BYTES];

    let answer = exchange(&address, &post(&address, at_cap.len()), &at_cap, false).await;
    assert_eq!(status(&answer), 200, "{answer}");
    assert_eq!(
        echoed(&answer),
        serde_json::json!({"len": LISTENER_BODY_MAX_BYTES, "all_a": true})
    );
    let (head, body) = chunked(&address, &at_cap);
    let answer = exchange(&address, &head, &body, false).await;
    assert_eq!(
        echoed(&answer),
        serde_json::json!({"len": LISTENER_BODY_MAX_BYTES, "all_a": true})
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 2);

    let over = vec![b'a'; LISTENER_BODY_MAX_BYTES + 1];
    let (head, chunked_over) = chunked(&address, &over);
    for (what, head, body) in [
        ("announced", post(&address, over.len()), over.as_slice()),
        ("chunked", head, chunked_over.as_slice()),
    ] {
        let answer = exchange(&address, &head, body, false).await;
        assert_eq!(status(&answer), 413, "{what}: {answer}");
        assert!(
            answer.contains(&format!("at most {LISTENER_BODY_MAX_BYTES} bytes")),
            "{what}: {answer}"
        );
        assert!(!answer.contains(&secret), "{what}: {answer}");
    }
    assert_eq!(
        fixture.calls.load(Ordering::SeqCst),
        2,
        "the presenter was called for a body over the cap"
    );
}

/// A `Content-Length` over the cap is refused at once, before any of the
/// body is read: the client sends none of it and is still answered, well
/// within the body timeout.
#[tokio::test]
async fn an_announced_length_over_the_cap_is_refused_before_reading() {
    let (listener, fixture) = bind_body(true, Limits::DEFAULT);
    let address = listener.address();
    let answer = tokio::time::timeout(
        BODY_TIMEOUT / 2,
        exchange(&address, &post(&address, 1 << 30), b"", false),
    )
    .await
    .expect("waited for a body it was going to refuse");
    assert_eq!(status(&answer), 413, "{answer}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
}

/// Headers that announce a body that never comes are answered 408 at the
/// body timeout, and the slot is given back: with one connection allowed,
/// the next request is answered.
#[tokio::test]
async fn a_body_that_never_comes_times_out_and_releases_its_slot() {
    let limits = Limits {
        connections: 1,
        ..body_limits()
    };
    let (listener, fixture) = bind_body(true, limits);
    let address = listener.address();
    let secret = listener.handle().secret;
    let started = std::time::Instant::now();
    let answer = exchange(&address, &post(&address, 10), b"", false).await;
    assert_eq!(status(&answer), 408, "{answer}");
    assert!(answer.contains("500ms"), "{answer}");
    assert!(!answer.contains(&secret), "{answer}");
    assert!(
        started.elapsed() < limits.body_timeout * 6,
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);

    let answer = exchange(&address, &post(&address, 2), b"aa", false).await;
    assert_eq!(echoed(&answer)["len"], 2, "{answer}");
}

/// A body cut short (the client closes its side after part of it) is
/// refused (400) or the connection closed, without waiting out the body
/// timeout, the presenter is never called, and the slot is given back.
#[tokio::test]
async fn a_body_cut_mid_stream_is_refused_and_releases_its_slot() {
    let limits = Limits {
        connections: 1,
        body_timeout: Duration::from_secs(30),
        ..Limits::DEFAULT
    };
    let (listener, fixture) = bind_body(true, limits);
    let address = listener.address();
    let secret = listener.handle().secret;
    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        exchange(&address, &post(&address, 100), b"aaaaaaaaaa", true),
    )
    .await
    .expect("hung on a body cut short");
    assert!(
        answer.is_empty() || status(&answer) == 400,
        "neither refused nor closed: {answer}"
    );
    assert!(!answer.contains(&secret), "{answer}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);

    let answer = tokio::time::timeout(
        Duration::from_secs(10),
        exchange(&address, &post(&address, 2), b"aa", false),
    )
    .await
    .expect("the cut connection still holds the only slot");
    assert_eq!(echoed(&answer)["len"], 2, "{answer}");
}

/// A listener whose presenter reads no body hands it an empty one, whatever
/// the request carried.
#[tokio::test]
async fn a_stray_body_reaches_a_bodyless_presenter_empty() {
    let (listener, fixture) = bind_body(false, Limits::DEFAULT);
    let address = listener.address();
    let answer = exchange(&address, &post(&address, 5), b"aaaaa", false).await;
    assert_eq!(status(&answer), 200, "{answer}");
    assert_eq!(echoed(&answer)["len"], 0, "{answer}");
    assert_eq!(fixture.calls.load(Ordering::SeqCst), 1);
}

/// The default limits, with a header timeout short enough to wait out: a
/// paused clock cannot stand in for it, since it jumps ahead whenever the
/// runtime waits on the sockets.
fn bind_limited(header_timeout: Duration) -> CredentialListener {
    CredentialListener::bind_limited(
        new_listener(live_with(token("tok", None), failing())),
        Arc::new(Fixture),
        Limits {
            header_timeout,
            ..Limits::DEFAULT
        },
    )
    .expect("bind")
}

/// Past [`MAX_CONNECTIONS`] silent connections, a request waits until one of
/// them gives up its slot at the header timeout, and is then answered.
#[tokio::test]
async fn a_connection_past_the_limit_waits_for_a_silent_one_to_time_out() {
    let timeout = Duration::from_millis(1500);
    let listener = bind_limited(timeout);
    let address = listener.address();
    let mut silent = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        silent.push(
            tokio::net::TcpStream::connect(&address)
                .await
                .expect("connect"),
        );
    }
    let get_x = get("/x", &address);
    let request = raw(&address, &get_x);
    tokio::pin!(request);
    assert!(
        tokio::time::timeout(timeout / 2, &mut request)
            .await
            .is_err(),
        "answered while every slot was held"
    );
    let answer = tokio::time::timeout(Duration::from_secs(10), request)
        .await
        .expect("never answered once the silent connections timed out");
    assert_eq!(status(&answer), 299, "{answer}");
    drop(silent);
}

/// A connection answered once is closed by the listener, so a client that
/// keeps its end open holds no slot: past [`MAX_CONNECTIONS`] such clients a
/// request is still answered without waiting out the header timeout.
#[tokio::test]
async fn an_answered_connection_releases_its_slot() {
    let timeout = Duration::from_secs(5);
    let listener = bind_limited(timeout);
    let address = listener.address();
    let mut kept = Vec::new();
    for _ in 0..MAX_CONNECTIONS {
        let mut s = tokio::net::TcpStream::connect(&address)
            .await
            .expect("connect");
        s.write_all(get("/x", &address).as_bytes())
            .await
            .expect("write");
        let mut out = Vec::new();
        s.read_to_end(&mut out)
            .await
            .expect("closed by the listener");
        assert_eq!(status(&String::from_utf8_lossy(&out)), 299);
        // Its end stays open.
        kept.push(s);
    }
    let answer = tokio::time::timeout(timeout / 2, raw(&address, &get("/x", &address)))
        .await
        .expect("waited for a slot an answered connection still held");
    assert_eq!(status(&answer), 299, "{answer}");
    drop(kept);
}

/// Dropped with its run's frame, it releases the port: nothing answers there
/// any more.
#[tokio::test]
async fn listener_closes_when_dropped() {
    let listener = bind(token("tok", None));
    let address = listener.address();
    let c = client();
    c.get(format!("http://{address}/"))
        .send()
        .await
        .expect("answers while held");
    drop(listener);
    assert_refuses(&address).await;
}

/// Nothing accepts at `address` any more, within a bound: the abort lands at
/// the task's next poll.
async fn assert_refuses(address: &str) {
    let mut closed = false;
    for _ in 0..500 {
        if tokio::net::TcpStream::connect(address).await.is_err() {
            closed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(closed, "{address} still accepts after its run ended");
}

/// `s` is cut: its next read sees the end of the stream or a reset, not an
/// answer, and not a hang.
async fn assert_cut(s: &mut tokio::net::TcpStream, what: &str) {
    let mut buf = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(10), s.read_to_end(&mut buf))
        .await
        .unwrap_or_else(|_| panic!("{what}: still open after its run ended"));
    assert!(
        read.is_err() || buf.is_empty(),
        "{what}: answered after its run ended: {:?}",
        String::from_utf8_lossy(&buf)
    );
}

/// The listeners of a run's frame, bound through `teardown` like the
/// engine's, with one connection parked on a refresh that never ends and
/// another idle: what the frame's end does to each.
struct Held {
    address: String,
    parked: tokio::net::TcpStream,
    idle: tokio::net::TcpStream,
}

impl Held {
    async fn open(address: String, calls: &AtomicUsize) -> Self {
        let mut parked = tokio::net::TcpStream::connect(&address)
            .await
            .expect("connect");
        parked
            .write_all(get("/token", &address).as_bytes())
            .await
            .expect("write");
        tokio::time::timeout(Duration::from_secs(10), async {
            while calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the parked request never started its refresh");
        let idle = tokio::net::TcpStream::connect(&address)
            .await
            .expect("connect");
        Self {
            address,
            parked,
            idle,
        }
    }

    async fn assert_gone(mut self, how: &str) {
        assert_cut(&mut self.parked, &format!("{how}: the parked request")).await;
        assert_cut(&mut self.idle, &format!("{how}: the idle connection")).await;
        assert_refuses(&self.address).await;
    }
}

fn frame_listen(teardown: &mut CredentialTeardown, calls: &Arc<AtomicUsize>) -> String {
    teardown
        .listen_with(
            new_listener(live_with(lapsed(), parked(calls))),
            Arc::new(Fixture),
        )
        .expect("listen")
        .address
}

/// The run's frame owns the listener: when the run exits, when it is
/// cancelled (its task aborted) and when it is abandoned on a timeout, a
/// request parked in a refresh and an idle connection are both cut, and the
/// port no longer accepts.
#[tokio::test]
async fn listener_is_closed_on_exit_cancel_and_timeout() {
    // Exit: the frame returns.
    let calls = Arc::default();
    let mut teardown = CredentialTeardown::none();
    let address = frame_listen(&mut teardown, &calls);
    let held = Held::open(address, &calls).await;
    drop(teardown);
    held.assert_gone("exit").await;

    // Cancel: the frame's task is aborted while it holds the listener.
    let calls = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let run = tokio::spawn({
        let calls = Arc::clone(&calls);
        async move {
            let mut teardown = CredentialTeardown::none();
            drop(tx.send(frame_listen(&mut teardown, &calls)));
            std::future::pending::<()>().await;
            drop(teardown);
        }
    });
    let held = Held::open(rx.await.expect("bound"), &calls).await;
    run.abort();
    assert!(run.await.expect_err("aborted").is_cancelled());
    held.assert_gone("cancel").await;

    // Timeout: the engine stops polling the frame and drops it, here as
    // soon as the connections are open rather than on a clock.
    let calls = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = tokio::sync::oneshot::channel();
    let (opened_tx, opened_rx) = tokio::sync::oneshot::channel();
    let opener = tokio::spawn({
        let calls = Arc::clone(&calls);
        async move {
            let held = Held::open(rx.await.expect("bound"), &calls).await;
            opened_tx.send(()).expect("the frame waits for it");
            held
        }
    });
    let mut frame = Box::pin({
        let calls = Arc::clone(&calls);
        async move {
            let mut teardown = CredentialTeardown::none();
            drop(tx.send(frame_listen(&mut teardown, &calls)));
            std::future::pending::<()>().await;
            drop(teardown);
        }
    });
    tokio::select! {
        () = &mut frame => panic!("the frame returned"),
        opened = opened_rx => opened.expect("opened"),
    }
    drop(frame);
    let held = tokio::time::timeout(Duration::from_secs(10), opener)
        .await
        .expect("the opener hung")
        .expect("opened");
    held.assert_gone("timeout").await;
}

/// A presentation serves at most one listener: a second presenter declaring
/// one is refused, naming both, rather than silently replacing the first.
#[test]
fn a_second_listener_on_one_presentation_is_refused() {
    let addr = hmodel::htaddr::parse_addr("//auth:cred").expect("addr");
    assert_eq!(
        listener_owner(&addr, std::iter::empty()).expect("none"),
        None
    );
    assert_eq!(
        listener_owner(&addr, ["a.one"].into_iter()).expect("one"),
        Some("a.one")
    );
    let e = listener_owner(&addr, ["a.one", "b.two"].into_iter()).expect_err("two");
    let TwoListeners {
        addr: a,
        first,
        second,
    } = &e;
    assert_eq!(
        (a, first.as_str(), second.as_str()),
        (&addr, "a.one", "b.two")
    );
}

/// Waits at its gate in `admit` or in `serve`, and serves the token.
struct WaitingFixture {
    in_admit: bool,
    entered: tokio::sync::Semaphore,
    open: tokio::sync::Semaphore,
    ended: AtomicUsize,
}

impl WaitingFixture {
    async fn pass(&self) {
        struct End<'a>(&'a AtomicUsize);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
        let _end = End(&self.ended);
        self.entered.add_permits(1);
        self.open.acquire().await.expect("the gate lives").forget();
    }
}

#[async_trait::async_trait]
impl ListenerHost for WaitingFixture {
    async fn admit(&self, _: &str, _: &ServeRequest) -> anyhow::Result<Admission> {
        if self.in_admit {
            self.pass().await;
        }
        Ok(Admission::Admit)
    }

    async fn serve(&self, _: &str, req: &ServeRequest) -> anyhow::Result<ServeResponse> {
        if !self.in_admit {
            self.pass().await;
        }
        Ok(ServeResponse {
            status: 200,
            headers: Vec::new(),
            body: format!("{:?}", req.material.as_ref().map(|m| m.fields.values())).into_bytes(),
        })
    }
}

/// The run ends while the presenter judges or answers: no refresh starts
/// after, no material is sent, and a connection still waiting is dropped
/// with its call.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_run_that_ends_while_the_presenter_waits_sends_no_material() {
    for in_admit in [true, false] {
        let fixture = Arc::new(WaitingFixture {
            in_admit,
            entered: tokio::sync::Semaphore::new(0),
            open: tokio::sync::Semaphore::new(0),
            ended: AtomicUsize::new(0),
        });
        let (calls, done) = (Arc::default(), Arc::default());
        // Lapsed when the presenter still judges, so a fetch would show.
        let held = if in_admit {
            lapsed()
        } else {
            token("s3cret", None)
        };
        let listener = CredentialListener::bind(
            new_listener(live_with(held, minting(Duration::ZERO, &calls, &done))),
            Arc::clone(&fixture) as Arc<dyn ListenerHost>,
        )
        .expect("bind");
        let address = listener.address();
        let asking = || tokio::spawn(raw_owned(address.clone(), get("/token", &address)));

        let first = asking();
        fixture.entered.acquire().await.expect("entered").forget();
        let second = asking();
        fixture.entered.acquire().await.expect("entered").forget();

        // Teardown has begun; the abort has not landed yet.
        listener.entry.closed.store(true, Ordering::Release);
        fixture.open.add_permits(1);
        let mut waiting = vec![first, second];
        let (answered, _, rest) = tokio::time::timeout(
            Duration::from_secs(5),
            futures::future::select_all(waiting.drain(..)),
        )
        .await
        .expect("the one let through is answered");
        let answered = answered.expect("join");
        assert_eq!(status(&answered), 503, "{answered}");
        assert!(!answered.contains("s3cret"), "{answered}");
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no refresh starts");

        drop(listener);
        for r in rest {
            let left = tokio::time::timeout(Duration::from_secs(5), r)
                .await
                .expect("the connection closes with the run")
                .expect("join");
            assert!(!left.contains("s3cret"), "{left}");
        }
        assert_eq!(fixture.ended.load(Ordering::SeqCst), 2, "both calls ended");
    }
}
