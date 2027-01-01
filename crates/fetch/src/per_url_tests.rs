use super::*;
use crate::{Auth, BasicAuth, Body, Fetcher, RequestOptions, status_error};
use std::io::{Read as _, Write as _};
use std::sync::Mutex;
use std::sync::mpsc::Receiver;

/// Gives every URL an `Authorization` header and one with an ordinary name.
/// Records the URLs.
#[derive(Default)]
struct Recording(Mutex<Vec<String>>);

impl Recording {
    fn asked(&self) -> Vec<String> {
        self.0.lock().expect("lock").clone()
    }
}

impl HeaderSource for Recording {
    fn headers<'a>(&'a self, url: &'a str) -> HeadersFuture<'a> {
        self.0.lock().expect("lock").push(url.to_string());
        let answer = [("Authorization", "s3cret"), ("X-Signature", "s1gned")]
            .map(|(n, v)| (n.to_string(), vec![v.to_string()]));
        Box::pin(async move { CredentialHeaders::checked(answer, &[]) })
    }
}

fn bind() -> (std::net::TcpListener, String) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("addr"));
    (listener, base)
}

/// Answer each request with what `respond` returns for its path. The receiver
/// gets the head of each request, in lowercase.
fn serve(
    listener: std::net::TcpListener,
    respond: impl Fn(&str) -> String + Send + 'static,
) -> Receiver<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).expect("read");
            let head = String::from_utf8_lossy(buf.get(..n).expect("read")).to_lowercase();
            let resp = respond(head.split(' ').nth(1).unwrap_or_default());
            if tx.send(head).is_err() || sock.write_all(resp.as_bytes()).is_err() {
                return;
            }
        }
    });
    rx
}

fn status(line: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

fn redirect(to: &str) -> String {
    redirect_as("302 Found", to)
}

fn redirect_as(line: &str, to: &str) -> String {
    format!("HTTP/1.1 {line}\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

fn block_on<T>(fut: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(fut)
}

/// GET `url` with `auth` and one of the target's own headers. Every client is
/// configured to use `proxy`, as the environment can configure it.
fn get_through<'u>(
    proxy: Option<&str>,
    url: &'u str,
    auth: Option<Auth<'_>>,
) -> anyhow::Result<Body<'u>> {
    let own = [("x-own".to_string(), "1".to_string())];
    let opts = RequestOptions {
        auth,
        headers: &own,
        ..Default::default()
    };
    let base = || {
        let builder = reqwest::Client::builder();
        match proxy {
            Some(p) => builder.proxy(reqwest::Proxy::all(p).expect("proxy")),
            None => builder,
        }
    };
    block_on(Fetcher::default().open_from(&base, url, opts))
}

/// GET `url` with the headers of `source` and one of the target's own.
fn get<'u>(url: &'u str, source: &dyn HeaderSource) -> anyhow::Result<Body<'u>> {
    get_through(None, url, Some(Auth::PerUrl(source)))
}

/// Whether the request with this `head` carried the credential. It fails when
/// only a part of the credential is there.
fn authenticated(head: &str) -> bool {
    assert!(
        head.contains("x-own: 1\r\n"),
        "the target's own header was not sent: {head}"
    );
    let both = ["authorization: s3cret\r\n", "x-signature: s1gned\r\n"].map(|h| head.contains(h));
    assert_eq!(
        both[0], both[1],
        "only one header of the credential was sent: {head}"
    );
    assert!(
        !head.contains("basic "),
        "the userinfo of the url was sent: {head}"
    );
    both[0]
}

/// Only the origin of the declared URL gets the credential, and each hop there
/// asks for it again. After a hop to another origin, no later hop gets it.
#[test]
fn helper_headers_stop_at_another_origin() {
    // A redirect to another port, then back to the first.
    let (a, a_url) = bind();
    let (b, b_url) = bind();
    let (to_b, to_a) = (format!("{b_url}/hop"), format!("{a_url}/back"));
    let at_a = serve(a, move |path| match path {
        "/start" => redirect(&to_b),
        _ => status("200 OK", "x"),
    });
    let at_b = serve(b, move |_| redirect(&to_a));
    let source = Recording::default();
    let start = format!("{a_url}/start#fragment");
    get(&start, &source).expect("fetch");
    assert!(authenticated(&at_a.recv().expect("start")));
    assert!(!authenticated(&at_b.recv().expect("another port")));
    assert!(
        !authenticated(&at_a.recv().expect("back")),
        "the credential was sent again after a hop to another origin"
    );
    // The source gets the URL without its fragment, as it is sent.
    assert_eq!(source.asked(), [format!("{a_url}/start")]);

    // A redirect to another host name on the same port.
    let (l, url) = bind();
    let elsewhere = format!("{}/hop", url.replace("127.0.0.1", "localhost"));
    let seen = serve(l, move |path| match path {
        "/start" => redirect(&elsewhere),
        _ => status("200 OK", "x"),
    });
    let source = Recording::default();
    let start = format!("{url}/start");
    get(&start, &source).expect("fetch");
    assert!(authenticated(&seen.recv().expect("start")));
    assert!(!authenticated(&seen.recv().expect("another host")));
    assert_eq!(source.asked(), [start]);

    // Two redirects to the same origin: a relative one, then an absolute one
    // with a username and password, which are not sent. The source is asked for
    // each URL, with its query.
    let (l, url) = bind();
    let absolute = format!("{}/c", url.replace("http://", "http://u:p@"));
    let seen = serve(l, move |path| match path {
        "/a" => redirect("b?part=1"),
        "/b?part=1" => redirect(&absolute),
        _ => status("200 OK", "x"),
    });
    let source = Recording::default();
    get(&format!("{url}/a"), &source).expect("fetch");
    for _ in 0..3 {
        assert!(authenticated(&seen.recv().expect("hop")));
    }
    assert_eq!(
        source.asked(),
        ["/a", "/b?part=1", "/c"].map(|p| format!("{url}{p}"))
    );

    let (l, url) = bind();
    let _seen = serve(l, |path| match path.trim_start_matches('/') {
        "0" => status("200 OK", "x"),
        n => redirect(&format!("/{}", n.parse::<u32>().expect("number") - 1)),
    });
    get(&format!("{url}/10"), &Recording::default()).expect("10 redirects");
    let source = Recording::default();
    let start = format!("{url}/11");
    let err = get(&start, &source).expect_err("11 redirects");
    assert!(
        format!("{err:#}").contains("more than 10 redirects"),
        "{err:#}"
    );
    assert_eq!(source.asked().len(), 11);
}

#[test]
fn each_redirect_status_is_followed() {
    for line in [
        "301 Moved Permanently",
        "302 Found",
        "303 See Other",
        "307 Temporary Redirect",
        "308 Permanent Redirect",
    ] {
        let (l, url) = bind();
        let seen = serve(l, move |path| match path {
            "/start" => redirect_as(line, "/next"),
            _ => status("200 OK", "x"),
        });
        get(&format!("{url}/start"), &Recording::default()).expect(line);
        for path in ["get /start ", "get /next "] {
            let head = seen.recv().expect(line);
            assert!(head.starts_with(path), "{line}: {head}");
            assert!(authenticated(&head), "{line}: {head}");
        }
    }
}

/// A credential for a loopback host may be in clear text, so no proxy may get
/// it. A request without a credential still uses the proxy, and so does a
/// redirect to another origin.
#[test]
fn a_loopback_credential_passes_no_proxy() {
    let (l, proxy) = bind();
    let at_proxy = serve(l, |_| status("200 OK", "x"));
    let (l, url) = bind();
    let seen = serve(l, |path| match path {
        "/away" => redirect("http://files.example/signed"),
        _ => status("200 OK", "x"),
    });
    let proxy = Some(proxy.as_str());
    let source = Recording::default();
    let basic = BasicAuth {
        username: "u".to_string(),
        password: "p".to_string(),
    };

    for auth in [Auth::PerUrl(&source), Auth::Basic(&basic)] {
        get_through(proxy, &url, Some(auth)).expect("fetch");
        assert!(at_proxy.try_recv().is_err(), "the proxy got {auth:?}");
        let head = seen.recv().expect("the server is asked");
        assert!(head.contains("\r\nauthorization: "), "{head}");
    }

    get_through(proxy, &format!("{url}/away"), Some(Auth::PerUrl(&source))).expect("fetch");
    assert!(authenticated(&seen.recv().expect("first hop")));
    let head = at_proxy.recv().expect("the second hop takes the proxy");
    assert!(
        head.starts_with("get http://files.example/signed "),
        "{head}"
    );
    assert!(!authenticated(&head));

    get_through(proxy, &url, None).expect("fetch");
    at_proxy.recv().expect("no credential, so by the proxy");
}

#[test]
fn a_loopback_host_is_localhost_or_a_loopback_address() {
    for (url, want) in [
        ("http://localhost:1/", true),
        ("http://LOCALHOST/", true),
        ("http://127.0.0.1/", true),
        ("http://127.8.8.8/", true),
        ("http://[::1]:8080/", true),
        ("http://localhost.evil.com/", false),
        ("http://127.0.0.1.evil.com/", false),
        ("http://128.0.0.1/", false),
        ("http://0.0.0.0/", false),
        ("http://[::2]/", false),
    ] {
        assert_eq!(is_loopback(&Url::parse(url).expect(url)), want, "{url}");
    }
}

/// Some headers are refused by name and some by a pattern. Similar names that a
/// credential needs are accepted.
#[test]
fn a_credential_sets_no_header_that_frames_or_selects() {
    let checked =
        |name: &str| CredentialHeaders::checked([(name.to_string(), vec!["v".to_string()])], &[]);
    for name in ["Host", "Expect", "TE", "Keep-Alive"] {
        let msg = format!("{:#}", checked(name).expect_err(name));
        assert!(msg.contains("heph sets it itself"), "{msg}");
    }
    for name in [
        "Range",
        "Content-Range",
        "X-Any-Range",
        "X-Any-Version",
        "Prefer",
        "Forwarded",
        "X-Forwarded-Host",
        "X-Original-URL",
        "X-Rewrite-URL",
        "X-HTTP-Method",
        "X-HTTP-Method-Override",
        "Cache-Control",
        "Pragma",
    ] {
        let msg = format!("{:#}", checked(name).expect_err(name));
        assert!(msg.contains("which content"), "{msg}");
    }
    for name in [
        "Authorization",
        "Cookie",
        "X-Amz-Date",
        "X-Amz-Content-Sha256",
        "X-Amz-Security-Token",
        "X-Version-Token",
        "X-Range-Token",
    ] {
        checked(name).expect(name);
    }
}

/// Covers the redirects that a test server on a loopback host cannot make.
#[test]
fn an_origin_is_scheme_host_and_effective_port() {
    for (from, to, same) in [
        ("https://h.example/a", "https://h.example:443/b", true),
        ("https://h.example:443/a", "https://H.example/b", true),
        ("http://h.example/a", "http://h.example:80/b", true),
        ("https://h.example/a", "http://h.example/a", false),
        ("https://h.example/a", "http://h.example:443/a", false),
        ("http://h.example/a", "https://h.example/a", false),
        ("https://h.example/a", "https://h.example:8443/a", false),
        ("https://h.example/a", "https://cdn.h.example/a", false),
        ("https://h.example/a", "https://h.example.evil.com/a", false),
        ("https://h.example/a", "https://h.example@evil.com/a", false),
    ] {
        let (a, b) = (Url::parse(from).expect(from), Url::parse(to).expect(to));
        assert_eq!(same_origin(&a, &b), same, "{from} -> {to}");
    }
}

/// The error code found in the body of a 403, which is read for at most
/// `within`. `write` sends the body. The head announces a body that is too long
/// to ever end.
fn code_of(
    within: Duration,
    write: impl Fn(std::net::TcpStream) + Send + 'static,
) -> Option<String> {
    let (l, url) = bind();
    std::thread::spawn(move || {
        let (mut sock, _) = l.accept().expect("accept");
        let read = sock.read(&mut [0u8; 4096]).expect("read");
        assert!(read > 0, "the client sent no request");
        let head = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 1000000000000\r\n\r\n";
        sock.write_all(head).expect("head");
        write(sock);
    });
    let source = Recording::default();
    let connect = |_direct| Ok(reqwest::Client::builder().no_proxy().build()?);
    block_on(async {
        let mut got = follow(connect, &url, &[], &source).await.expect("answer");
        // Without this timeout, a broken limit makes the test hang.
        tokio::time::timeout(Duration::from_secs(60), error_code(&mut got, within))
            .await
            .expect("the read is bounded")
    })
}

/// The body of a refusal has a limit in bytes and one in time. The code is found
/// whichever limit ends the read.
#[test]
fn a_refusals_body_is_read_within_bounds() {
    const CODE: &str = "<Code>AccessDenied</Code>";
    let endless = |mut sock: std::net::TcpStream| while sock.write_all(&[b' '; 4096]).is_ok() {};
    let long = Duration::from_secs(600);
    let got = code_of(long, move |mut sock| {
        sock.write_all(CODE.as_bytes()).expect("body");
        endless(sock);
    });
    assert_eq!(
        got.as_deref(),
        Some("AccessDenied"),
        "the code before an endless body was not found"
    );
    let got = code_of(long, move |mut sock| {
        let late = format!("{}{CODE}", " ".repeat(CODE_BODY_MAX));
        // The write can fail, because the client disconnects at its limit.
        drop(sock.write_all(late.as_bytes()));
        endless(sock);
    });
    assert_eq!(got, None, "the body was read past the limit in bytes");

    let got = code_of(Duration::from_secs(1), |mut sock| {
        sock.write_all(CODE.as_bytes()).expect("body");
        // Keeps the connection open without sending, until the client
        // disconnects.
        drop(sock.read(&mut [0u8; 1]));
    });
    assert_eq!(
        got.as_deref(),
        Some("AccessDenied"),
        "the code before a body that stops was not found"
    );
}

/// A word that is part of the credential is never reported as the error code,
/// because a server may repeat the request in its answer.
#[test]
fn an_error_code_is_a_plain_word() {
    let long = format!("<Code>{}</Code>", "a".repeat(65));
    for (body, want) in [
        (
            "<Error><Code>AccessDenied</Code><M>x</M></Error>",
            Some("AccessDenied"),
        ),
        ("<Code>Access denied</Code>", None),
        ("<Code>tok-123</Code>", None),
        ("<Code></Code>", None),
        ("<Code>Cut", None),
        ("<Code>é</Code>", None),
        // A part of the `s1gned` that the request sent.
        ("<Code>gned</Code>", None),
        (&long, None),
        ("", None),
    ] {
        let (l, url) = bind();
        let resp = status("403 Forbidden", body);
        let _seen = serve(l, move |_| resp.clone());
        let err = get(&url, &Recording::default()).expect_err(body);
        let answer = status_error(&err).expect("a status");
        assert_eq!((answer.status(), answer.code()), (403, want), "{body}");
        assert_eq!(answer.answered_by(), None);
    }
}

#[test]
fn the_code_of_an_anonymous_refusal_is_read_only_when_asked_for() {
    for (refusal_code, want) in [(false, None), (true, Some("AccessDenied"))] {
        let (l, url) = bind();
        let _seen = serve(l, |_| status("403 Forbidden", "<Code>AccessDenied</Code>"));
        let opts = RequestOptions {
            refusal_code,
            ..Default::default()
        };
        let err = block_on(Fetcher::default().open_with(&url, opts)).expect_err("refused");
        let answer = status_error(&err).expect("a status");
        assert_eq!((answer.status(), answer.code()), (403, want));
    }
}
