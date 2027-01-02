//! The `http` and `socket` sources against loopback servers: a TCP one and
//! one on a Unix socket, each answering every request the same way.

use super::*;
use crate::plugincredential::source::SourceDecl;
use hcore::htvalue::Value;
use hplugin::credential::source::{CommandOutput, CommandRequest, EnvLookup};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// The value of `$SECRET`: no error and no log line may quote it.
const CANARY: &str = "HEADER-CANARY-SECRET-7";

struct FakeCtx {
    root: PathBuf,
    env: BTreeMap<String, String>,
}

#[async_trait::async_trait]
impl SourceContext for FakeCtx {
    fn root(&self) -> &Path {
        &self.root
    }
    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        let env = self.env.clone();
        Arc::new(move |name: &str| env.get(name).cloned())
    }
    fn kinds(&self) -> &[MaterialKindDecl] {
        static KINDS: std::sync::LazyLock<Vec<MaterialKindDecl>> =
            std::sync::LazyLock::new(crate::plugincredential::source::test_kinds);
        &KINDS
    }
    async fn resolves(&self, _: &str, _: Option<&str>) -> anyhow::Result<Option<String>> {
        Ok(None)
    }
    async fn run_command(&self, _: CommandRequest) -> anyhow::Result<CommandOutput> {
        anyhow::bail!("a request source runs no command")
    }
}

fn ctx(env: &[(&str, &str)]) -> FakeCtx {
    FakeCtx {
        root: PathBuf::from("/ws"),
        env: env
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    }
}

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn map(pairs: &[(&str, Value)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect(),
    )
}

/// `{"token": "token"}`: the response must be JSON with a `token`.
fn token_field() -> Value {
    map(&[("token", s("token"))])
}

/// The source's config as its component reads it, through the parser.
fn config_of(pairs: &[(&str, Value)]) -> serde_json::Value {
    let decl = SourceDecl::parse(&map(pairs)).unwrap_or_else(|e| panic!("parse: {e:#}"));
    decl.config().expect("config")
}

/// Set a request timeout below one second, which the parser cannot express.
fn with_timeout_ms(mut cfg: serde_json::Value, ms: u64) -> serde_json::Value {
    cfg["timeout_ms"] = ms.into();
    cfg
}

/// What a server answers every request with.
#[derive(Clone)]
enum Reply {
    Bytes(Vec<u8>),
    /// Read the request, then never answer.
    Hang,
}

fn response(status: &str, extra: &str, body: &[u8]) -> Reply {
    let mut out = format!(
        "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    Reply::Bytes(out)
}

fn ok(body: &str) -> Reply {
    response(
        "200 OK",
        "Content-Type: application/json\r\n",
        body.as_bytes(),
    )
}

/// Every request a server received, as text.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn all(&self) -> Vec<String> {
        self.0.lock().expect("seen").clone()
    }
}

/// Read one request: its head, then a `Content-Length` body.
fn read_request(stream: &mut impl std::io::Read) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return String::from_utf8_lossy(&buf).into_owned(),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(0);
    while buf.len() < head_end + len {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn handle(mut stream: impl std::io::Read + std::io::Write, reply: &Reply, seen: &Seen) {
    let request = read_request(&mut stream);
    seen.0.lock().expect("seen").push(request);
    match reply {
        // The client may stop reading (an oversized body): not an error here.
        Reply::Bytes(b) => drop(stream.write_all(b)),
        // Until the client gives up and closes.
        Reply::Hang => while matches!(stream.read(&mut [0u8; 64]), Ok(n) if n > 0) {},
    }
}

/// A loopback HTTP server: its base URL and what it was sent.
fn serve_tcp(reply: Reply) -> (String, Seen) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    let seen = Seen::default();
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (reply, seen) = (reply.clone(), s2.clone());
            std::thread::spawn(move || handle(stream, &reply, &seen));
        }
    });
    (base, seen)
}

/// A server on a Unix socket at `path`.
fn serve_unix(path: &Path, reply: Reply) -> Seen {
    let listener = std::os::unix::net::UnixListener::bind(path).expect("bind");
    let seen = Seen::default();
    let s2 = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (reply, seen) = (reply.clone(), s2.clone());
            std::thread::spawn(move || handle(stream, &reply, &seen));
        }
    });
    seen
}

async fn acquire(
    source: &dyn CredentialSource,
    ctx: &FakeCtx,
    cfg: &serde_json::Value,
) -> anyhow::Result<Material> {
    match source.acquire(ctx, cfg).await? {
        Acquired::Material(m) => Ok(m),
        Acquired::NeedsLogin { .. } => anyhow::bail!("a request source never needs a login"),
    }
}

/// Every log line written while the test binary runs, at every level. The
/// capture is for the whole process, because reqwest logs from its own client
/// thread.
fn captured_logs() -> Arc<Mutex<Vec<u8>>> {
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Sink {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0
                .lock()
                .map_err(|e| std::io::Error::other(e.to_string()))?
                .extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static LOGS: std::sync::OnceLock<Arc<Mutex<Vec<u8>>>> = std::sync::OnceLock::new();
    LOGS.get_or_init(|| {
        let buf = Arc::new(Mutex::new(Vec::new()));
        let sink = buf.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_writer(move || Sink(sink.clone()))
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("nothing else in this test binary installs a global subscriber");
        buf
    })
    .clone()
}

/// An http source whose URL query and `Authorization` header carry
/// `$SECRET`, against `base`.
fn secret_http(base: &str) -> serde_json::Value {
    config_of(&[
        ("kind", s("http")),
        ("url", s(&format!("{base}/token?key=$SECRET"))),
        ("headers", map(&[("Authorization", s("Bearer $SECRET"))])),
        ("fields", token_field()),
    ])
}

#[test]
fn an_http_source_trusts_a_ca_that_only_a_variable_names() {
    let test = concat!(
        module_path!(),
        "::an_http_source_trusts_a_ca_that_only_a_variable_names"
    );
    tls_testkit::check_ca_variable(test, |server| {
        let cfg = secret_http(&format!("https://{server}"));
        let ctx = ctx(&[("SECRET", CANARY)]);
        let runtime = tokio::runtime::Runtime::new().expect("runtime");
        let got = runtime.block_on(acquire(&Http, &ctx, &cfg));
        // The answer `{}` has no token.
        eprintln!("{:?}", got.err());
    })
    .expect("trusted");
}

/// Each way a request fails is an error that names the declared request. The
/// error, its debug form and the log lines never quote the header, the expanded
/// URL or the body.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_source_failures() {
    let logs = captured_logs();
    let ctx = ctx(&[("SECRET", CANARY)]);
    let oversized = format!(
        r#"{{"token":"{}"}}"#,
        "a".repeat(usize::try_from(MAX_BODY).expect("fits"))
    );
    let cases: Vec<(&str, Reply, &str)> = vec![
        (
            "non-2xx",
            response("500 Internal Server Error", "", CANARY.as_bytes()),
            "answered 500",
        ),
        ("non-JSON", ok(&format!("<html>{CANARY}</html>")), "JSON"),
        ("oversized body", ok(&oversized), "more than 262144 bytes"),
        (
            "redirect",
            response(
                "302 Found",
                "Location: http://127.0.0.1:9/elsewhere\r\n",
                b"",
            ),
            "redirects are not followed",
        ),
        ("timeout", Reply::Hang, "did not answer within"),
        ("missing field", ok(r#"{"other":"x"}"#), "token"),
    ];
    for (what, reply, wants) in cases {
        let (base, seen) = serve_tcp(reply);
        let cfg = with_timeout_ms(secret_http(&base), 300);
        let started = Instant::now();
        let err = acquire(&Http, &ctx, &cfg).await.expect_err(what);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{what}: unbounded ({:?})",
            started.elapsed()
        );
        let requests = seen.all();
        assert_eq!(requests.len(), 1, "{what}: one request, never a second");
        // The secret was sent. Without this check, the ones below could pass
        // only because the request never held it.
        assert!(
            requests[0].contains(&format!("Bearer {CANARY}")),
            "{what}: {:?}",
            requests[0]
        );
        for text in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!text.contains(CANARY), "{what}: {text}");
            // The declared URL without its query, never the expanded one.
            assert!(!text.contains("key="), "{what} quotes the query: {text}");
            assert!(!text.contains('?'), "{what} quotes the query: {text}");
        }
        let shown = format!("{err:#}");
        assert!(shown.contains(wants), "{what}: {shown}");
        assert!(
            shown.contains("/token"),
            "{what} names the declared request: {shown}"
        );
    }
    let logs = String::from_utf8_lossy(&logs.lock().expect("logs")).into_owned();
    // The log lines of the HTTP client were captured. Without them, the next
    // assertion would prove nothing.
    assert!(logs.contains("reqwest") || logs.contains("hyper"), "{logs}");
    assert!(!logs.contains(CANARY), "a log line quotes the secret");
}

/// `probe = "connect"` is bounded and names the declared URL, not the expanded
/// one. Without it, the probe opens no connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn http_probe_connect_is_bounded() {
    // An address reserved for documentation, so nothing answers there on any
    // network.
    let url = reqwest::Url::parse("http://192.0.2.1:9/").expect("url");
    let started = Instant::now();
    let reason = connect_probe(
        &url,
        "the GET of http://192.0.2.1:9/",
        Duration::from_millis(300),
    )
    .await
    .expect("nothing accepts a connection there");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "the bound did not hold: {:?}",
        started.elapsed()
    );
    assert!(reason.contains("192.0.2.1"), "{reason}");

    // On a port where nothing listens, the source is skipped with
    // `probe = "connect"` and applies without it.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        l.local_addr().expect("addr")
    };
    let ctx = ctx(&[("SECRET", CANARY)]);
    let declared = |probe: Option<&str>, base: &str| {
        let mut pairs = vec![
            ("kind", s("http")),
            ("url", s(&format!("{base}/token?key=$SECRET"))),
            ("fields", token_field()),
        ];
        if let Some(p) = probe {
            pairs.push(("probe", s(p)));
        }
        config_of(&pairs)
    };
    let base = format!("http://{closed}");
    match Http
        .probe(&ctx, &declared(Some("connect"), &base))
        .await
        .expect("probe")
    {
        ProbeOutcome::Skip { reason, .. } => {
            assert!(!reason.contains(CANARY), "{reason}");
            assert!(!reason.contains("key="), "{reason}");
            assert!(reason.contains("/token"), "{reason}");
        }
        ProbeOutcome::Applies => panic!("a closed port applied"),
    }
    assert_eq!(
        Http.probe(&ctx, &declared(None, &base))
            .await
            .expect("probe"),
        ProbeOutcome::Applies,
        "the default probe connects to nothing"
    );
    let (live, seen) = serve_tcp(ok(r#"{"token":"t"}"#));
    assert_eq!(
        Http.probe(&ctx, &declared(Some("connect"), &live))
            .await
            .expect("probe"),
        ProbeOutcome::Applies
    );
    // An unset variable is a skip naming it, before any connection.
    match Http
        .probe(&self::ctx(&[]), &declared(Some("connect"), &live))
        .await
        .expect("probe")
    {
        ProbeOutcome::Skip { reason, .. } => assert!(reason.contains("SECRET"), "{reason}"),
        ProbeOutcome::Applies => panic!("an unset variable applied"),
    }
    // The connect probe sends no request. For a connection without a request,
    // the server records an empty text.
    assert!(
        seen.all().iter().all(String::is_empty),
        "a connect probe sent a request: {:?}",
        seen.all()
    );
}

/// A socket path in a fresh directory, and that directory.
fn socket_dir() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("s.sock");
    assert!(path.as_os_str().len() < SUN_PATH_MAX, "{}", path.display());
    (dir, path)
}

fn socket_cfg(path: &Path, request: Value) -> serde_json::Value {
    config_of(&[
        ("kind", s("socket")),
        ("path", s(&path.to_string_lossy())),
        ("request", request),
        ("fields", token_field()),
    ])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn socket_source_failures() {
    let ctx = ctx(&[("SECRET", CANARY)]);
    let request = || {
        map(&[
            ("path", s("/token")),
            ("headers", map(&[("Authorization", s("Bearer $SECRET"))])),
        ])
    };

    // For a missing path, the probe skips and names it.
    let (_dir, missing) = socket_dir();
    match Socket
        .probe(&ctx, &socket_cfg(&missing, request()))
        .await
        .expect("probe")
    {
        ProbeOutcome::Skip { reason, .. } => {
            assert!(reason.contains("does not exist"), "{reason}");
        }
        ProbeOutcome::Applies => panic!("a missing socket applied"),
    }
    // A regular file is not a socket.
    std::fs::write(&missing, b"").expect("write");
    match Socket
        .probe(&ctx, &socket_cfg(&missing, request()))
        .await
        .expect("probe")
    {
        ProbeOutcome::Skip { reason, .. } => assert!(reason.contains("not a socket"), "{reason}"),
        ProbeOutcome::Applies => panic!("a file applied"),
    }

    // A path of 104 bytes or more is refused at parse. One of 103 parses.
    for (len, parses) in [(103, true), (104, false), (200, false)] {
        let path = format!("/{}", "p".repeat(len - 1));
        let got = SourceDecl::parse(&map(&[("kind", s("socket")), ("path", s(&path))]));
        assert_eq!(got.is_ok(), parses, "{len} bytes");
        if let Err(e) = got {
            assert!(format!("{e:#}").contains("104"), "{e:#}");
        }
    }
    // A relative path can be short as declared and too long under the workspace
    // root. It is refused at acquire, before any connection.
    let deep = FakeCtx {
        root: PathBuf::from(format!("/{}", "r".repeat(SUN_PATH_MAX))),
        env: BTreeMap::new(),
    };
    let err = acquire(
        &Socket,
        &deep,
        &socket_cfg(Path::new("s.sock"), s("/token")),
    )
    .await
    .expect_err("too long once expanded");
    assert!(format!("{err:#}").contains("once expanded"), "{err:#}");

    let cases: Vec<(&str, Reply, &str)> = vec![
        ("hung server", Reply::Hang, "did not answer within"),
        (
            "non-HTTP reply",
            Reply::Bytes(format!("SSH-2.0-OpenSSH_9.6 {CANARY}\r\n").into_bytes()),
            "failed",
        ),
        ("non-JSON body", ok(&format!("not json {CANARY}")), "JSON"),
    ];
    for (what, reply, wants) in cases {
        let (_dir, path) = socket_dir();
        let seen = serve_unix(&path, reply);
        assert_eq!(
            Socket
                .probe(&ctx, &socket_cfg(&path, request()))
                .await
                .expect("probe"),
            ProbeOutcome::Applies,
            "{what}: a listening socket applies"
        );
        let cfg = with_timeout_ms(socket_cfg(&path, request()), 300);
        let started = Instant::now();
        let err = acquire(&Socket, &ctx, &cfg).await.expect_err(what);
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{what}: unbounded ({:?})",
            started.elapsed()
        );
        assert_eq!(seen.all().len(), 1, "{what}");
        for text in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!text.contains(CANARY), "{what}: {text}");
        }
        let shown = format!("{err:#}");
        assert!(shown.contains(wants), "{what}: {shown}");
        assert!(shown.contains("GET of /token"), "{what}: {shown}");
    }
}

/// A `$NAME` anywhere in a request (URL, header, socket path, socket body) marks
/// the material as derived from the environment, so the host never persists it.
/// A request that reads no variable is not marked, even if it holds `$$`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn env_in_url_header_or_body_blocks_persisting() {
    let ctx = ctx(&[("V", "value-1")]);
    let body = r#"{"token":"t"}"#;
    let http = |url: String, headers: Value| {
        config_of(&[
            ("kind", s("http")),
            ("url", s(&url)),
            ("headers", headers),
            ("fields", token_field()),
        ])
    };
    for (what, url, headers, reads) in [
        ("url", "/t?v=$V", map(&[]), true),
        ("header", "/t", map(&[("X-V", s("$V"))]), true),
        ("no variable", "/t", map(&[("X-V", s("v"))]), false),
        (
            "a `$$` literal",
            "/t?v=$$V",
            map(&[("X-V", s("$$V"))]),
            false,
        ),
    ] {
        let (base, seen) = serve_tcp(ok(body));
        let m = acquire(&Http, &ctx, &http(format!("{base}{url}"), headers))
            .await
            .unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert_eq!(m.env_digest.is_some(), reads, "http {what}");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        let sent = seen.all().concat();
        if reads {
            assert!(sent.contains("value-1"), "{what}: expanded: {sent}");
        } else {
            assert!(!sent.contains("value-1"), "{what}: {sent}");
        }
        if what == "a `$$` literal" {
            assert!(sent.contains("GET /t?v=$V "), "{sent}");
            assert!(sent.to_ascii_lowercase().contains("x-v: $v\r\n"), "{sent}");
        }
    }

    for (what, request, reads) in [
        (
            "body",
            map(&[
                ("method", s("POST")),
                ("path", s("/t")),
                ("body", s(r#"{"who":"$V"}"#)),
            ]),
            true,
        ),
        ("path", s("/t/$V"), true),
        (
            "header",
            map(&[("path", s("/t")), ("headers", map(&[("X-V", s("$V"))]))]),
            true,
        ),
        (
            "no variable",
            map(&[("method", s("POST")), ("path", s("/t")), ("body", s("{}"))]),
            false,
        ),
    ] {
        let (_dir, path) = socket_dir();
        let seen = serve_unix(&path, ok(body));
        let m = acquire(&Socket, &ctx, &socket_cfg(&path, request))
            .await
            .unwrap_or_else(|e| panic!("{what}: {e:#}"));
        assert_eq!(m.env_digest.is_some(), reads, "socket {what}");
        let sent = seen.all().concat();
        assert_eq!(sent.contains("value-1"), reads, "{what}: {sent}");
        if what == "body" {
            assert!(sent.starts_with("POST /t "), "{sent}");
            assert!(sent.ends_with(r#"{"who":"value-1"}"#), "{sent}");
        }
    }
}

/// The digest covers the expanded request. Wherever the variable is, another
/// value gives another digest, and the same value gives the same one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_env_value_moves_the_request_digest() {
    let body = r#"{"token":"t"}"#;
    let (base, _seen) = serve_tcp(ok(body));
    let (_dir, sock) = socket_dir();
    let _sock_seen = serve_unix(&sock, ok(body));
    let cases = [
        (
            &Http as &dyn CredentialSource,
            config_of(&[
                ("kind", s("http")),
                ("url", s(&format!("{base}/t?v=$V"))),
                ("fields", token_field()),
            ]),
        ),
        (
            &Http,
            config_of(&[
                ("kind", s("http")),
                ("url", s(&format!("{base}/t"))),
                ("headers", map(&[("X-V", s("$V"))])),
                ("fields", token_field()),
            ]),
        ),
        (
            &Socket,
            socket_cfg(
                &sock,
                map(&[("method", s("POST")), ("path", s("/t")), ("body", s("$V"))]),
            ),
        ),
    ];
    let mut digests = BTreeMap::new();
    for v in ["one", "two"] {
        let ctx = ctx(&[("V", v)]);
        for (i, (source, cfg)) in cases.iter().enumerate() {
            for _ in 0..2 {
                let m = acquire(*source, &ctx, cfg).await.expect("acquire");
                let d = m.env_digest.expect("env-derived");
                assert!(!d.contains(v), "the digest is no copy of the value");
                let prev = digests.insert((i, v), d.clone());
                assert!(
                    prev.is_none_or(|p| p == d),
                    "case {i}: the same value, the same digest"
                );
            }
        }
    }
    for i in 0..cases.len() {
        assert_ne!(
            digests[&(i, "one")],
            digests[&(i, "two")],
            "case {i}: another value, another digest"
        );
    }
    // The URL case and the header case put the same value in different places,
    // so their requests and digests differ.
    assert_ne!(digests[&(0, "one")], digests[&(1, "one")]);
}

/// A JWT whose payload is `claims`. Its header and signature are never read.
fn jwt(claims: &str) -> String {
    use base64::Engine as _;
    let b = base64::engine::general_purpose::URL_SAFE_NO_PAD;
    format!("{}.{}.sig", b.encode("{}"), b.encode(claims))
}

/// The id_token shape a CI plugin's token function declares, with a source
/// `ttl`, against `base`.
fn jwt_http(base: &str) -> serde_json::Value {
    config_of(&[
        ("kind", s("http")),
        ("url", s(&format!("{base}/tok"))),
        ("fields", map(&[("id_token", s("value"))])),
        ("expires", map(&[("jwt_exp", s("value"))])),
        ("yields", s("id_token")),
        ("ttl", s("1m")),
    ])
}

/// An expiry the source reports, here a JWT's `exp`, wins over a declared `ttl`.
/// The test goes through the parser, the config and the request. A token with no
/// usable `exp` gets its expiry from the declared `ttl`, and the warning about it
/// quotes no byte of the token.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_jwt_exp_wins_over_a_declared_ttl() {
    /// In the unusable token's claims: no log line may quote it.
    const SUB: &str = "JWT-CANARY-SUBJECT-9";
    let logs = captured_logs();
    let ctx = ctx(&[]);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("epoch")
        .as_secs();
    let exp = now + 7200;
    let token = jwt(&format!(r#"{{"sub":"repo:o/r","exp":{exp}}}"#));
    let (base, _) = serve_tcp(ok(&format!(r#"{{"count":1,"value":"{token}"}}"#)));
    let m = acquire(&Http, &ctx, &jwt_http(&base))
        .await
        .expect("acquire");
    assert_eq!(m.fields.get("id_token"), Some(&token));
    assert_eq!(m.expires_at, Some(exp), "the JWT's exp, not the 1m ttl");

    // An `exp` a year and a day away is not usable.
    let far = jwt(&format!(
        r#"{{"sub":"{SUB}","exp":{}}}"#,
        now + 366 * 24 * 60 * 60
    ));
    let (base, _) = serve_tcp(ok(&format!(r#"{{"value":"{far}"}}"#)));
    let m = acquire(&Http, &ctx, &jwt_http(&base))
        .await
        .expect("acquire");
    let at = m.expires_at.expect("the ttl filled in");
    assert!((now + 60..=now + 120).contains(&at), "the 1m ttl: {at}");
    let logged = String::from_utf8_lossy(&logs.lock().expect("logs")).into_owned();
    assert!(
        logged.contains("no usable `exp`") && logged.contains("more than a year away"),
        "the reason is logged: {logged}"
    );
    assert!(
        !logged.contains(SUB),
        "a log line quoted the token's claims"
    );
    assert!(!logged.contains(&far), "a log line quoted the token");
}
