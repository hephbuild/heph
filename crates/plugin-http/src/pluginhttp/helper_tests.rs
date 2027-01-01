use super::super::tests::{REF, parse_deferred, parse_with_credentials, run_with};
use super::*;
use hcore::hasync::StdCancellationToken;
use hcore::htvalue::Value;
use hplugin::credential::AnswerHelper;
use hplugin::credential::kit::http_helper_refusal;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECRET: &str = "s3cret-value";

/// A fake of the host. It gives every caller the same answer, and records the
/// URLs.
#[derive(Clone)]
struct Host(Arc<Fake>);

struct Fake {
    answer: Box<dyn Fn() -> anyhow::Result<Vec<u8>> + Send + Sync>,
    asked: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl AnswerHelper for Fake {
    async fn ask(&self, operation: Option<&str>, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        assert_eq!(operation, None);
        let body = std::str::from_utf8(input).expect("utf-8");
        let url = HttpHelperRequest::parse(body).expect("request").uri;
        self.asked.lock().expect("lock").push(url);
        (self.answer)()
    }
}

impl Host {
    fn new(answer: impl Fn() -> anyhow::Result<Vec<u8>> + Send + Sync + 'static) -> Self {
        Self(Arc::new(Fake {
            answer: Box::new(answer),
            asked: Mutex::default(),
        }))
    }

    fn answering(answer: impl Into<Vec<u8>>) -> Self {
        let answer = answer.into();
        Self::new(move || Ok(answer.clone()))
    }

    fn bearer() -> Self {
        Self::answering(answer(&[("Authorization", &[SECRET])]))
    }

    fn asked(&self) -> Vec<String> {
        self.0.asked.lock().expect("lock").clone()
    }

    fn mount(&self, addr: &str) -> CredentialMount {
        with_helper(addr, Arc::<Fake>::clone(&self.0))
    }
}

fn with_helper(addr: &str, helper: Arc<dyn AnswerHelper>) -> CredentialMount {
    CredentialMount {
        addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
        helper: Some(CredentialHelper::new(helper)),
        ..CredentialMount::default()
    }
}

fn answer(headers: &[(&str, &[&str])]) -> String {
    let headers: BTreeMap<_, _> = headers.iter().copied().collect();
    serde_json::json!({ "headers": headers }).to_string()
}

fn mount(addr: &str, name: &str, value: &str) -> CredentialMount {
    CredentialMount {
        addr: hmodel::htaddr::parse_addr(addr).expect("addr"),
        env: BTreeMap::from([(name.to_string(), value.to_string())]),
        ..CredentialMount::default()
    }
}

/// Fetch `url` as a run does, with the target's `headers` and `mounts`.
async fn run_cancellable(
    url: &str,
    headers: &[(&str, &str)],
    mounts: Vec<CredentialMount>,
    ctoken: &StdCancellationToken,
) -> anyhow::Result<()> {
    let headers = headers
        .iter()
        .map(|(n, v)| (n.to_string(), Value::String(v.to_string())))
        .collect();
    let def = parse_deferred(
        REF,
        &[
            ("out", Value::String("tool".to_string())),
            ("headers", Value::Map(headers)),
        ],
    )
    .await
    .expect("parse");
    run_with(&def, url, mounts, ctoken).await
}

async fn run(
    url: &str,
    headers: &[(&str, &str)],
    mounts: Vec<CredentialMount>,
) -> anyhow::Result<()> {
    run_cancellable(url, headers, mounts, &StdCancellationToken::new()).await
}

/// Serve `response` to every request. Returns the base URL, and a receiver that
/// gets the head of each request in lowercase.
fn serve(response: String) -> (String, std::sync::mpsc::Receiver<String>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut buf = [0u8; 4096];
            let n = std::io::Read::read(&mut sock, &mut buf).expect("read");
            let head = String::from_utf8_lossy(buf.get(..n).expect("read")).to_lowercase();
            if tx.send(head).is_err() {
                return;
            }
            drop(std::io::Write::write_all(&mut sock, response.as_bytes()));
        }
    });
    (url, rx)
}

fn response(line: &str, extra: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {line}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

/// `msg` can reach a person or a log, so it must not hold a secret.
fn assert_quotes_nothing(msg: &str) {
    for secret in [SECRET, "s1gn3d"] {
        assert!(!msg.contains(secret), "{msg}");
    }
}

/// An `http` url to another machine is refused before the helper is asked. A
/// literal url fails at parse, and a computed one at run.
#[tokio::test]
async fn helper_credentials_refuse_cleartext() {
    let err = parse_with_credentials("http://files.example/tool", &["//auth:t"])
        .await
        .map(|_def| ())
        .expect_err("cleartext");
    assert!(format!("{err:#}").contains("clear text"), "{err:#}");

    let host = Host::bearer();
    let err = run(
        "http://files.example/tool",
        &[],
        vec![host.mount("//auth:t")],
    )
    .await
    .expect_err("cleartext");
    assert!(format!("{err:#}").contains("clear text"), "{err:#}");
    assert!(host.asked().is_empty(), "asked: {:?}", host.asked());
}

/// Each invalid answer gives its own error, and the request is then not sent.
#[tokio::test]
async fn helper_answers_are_validated() {
    let (base, seen) = serve(response("200 OK", "", "x"));
    let url = format!("{base}/tool?part=1");
    let one = |name: &str| answer(&[(name, &[SECRET])]);

    let mut refused: Vec<(String, &str)> = vec![
        ("not json".to_string(), "is not a JSON object"),
        (r#"{"headers":{"a":1}}"#.to_string(), "is not a JSON object"),
        (answer(&[]), "it holds no header"),
        (answer(&[("X-A", &[])]), "`x-a` has no value"),
        (answer(&[("X-A", &[""])]), "value of header `x-a` is empty"),
        (
            answer(&[("X-A", &["s3cret-value\r\nx-b: 1"])]),
            "value of header `x-a` is empty, or holds a line end",
        ),
        (answer(&[("X-A", &["é"])]), "value of header `x-a`"),
        (
            answer(&[("Authorization", &[SECRET, "other"])]),
            "`authorization` has more than one value",
        ),
        // Two spellings of a name are one header with two values.
        (
            answer(&[("Authorization", &[SECRET]), ("authorization", &["b"])]),
            "`authorization` has more than one value",
        ),
        (one("x s3cret-value"), "not a valid HTTP header name"),
        // The target sets this header too, in another case.
        (one("X-OWN"), "`x-own` is set by the credential and by"),
        (
            answer(&[("X-A", &["a".repeat(70_000).as_str()])]),
            "answered more than 65536 bytes",
        ),
    ];
    for name in [
        "Host",
        "Content-Length",
        "Transfer-Encoding",
        "Connection",
        "Upgrade",
    ] {
        refused.push((one(name), "heph sets it itself"));
    }
    for name in [
        "Accept",
        "Accept-Encoding",
        "Accept-Language",
        "Range",
        "If-None-Match",
        "If-Range",
        "User-Agent",
    ] {
        refused.push((one(name), "can change which content"));
    }
    for (answered, want) in refused {
        let host = Host::answering(answered);
        let err = run(&url, &[("X-Own", "1")], vec![host.mount("//auth:t")])
            .await
            .expect_err(want);
        let msg = format!("{err:#}");
        assert!(msg.contains(want), "want {want}: {msg}");
        assert!(msg.contains("credential //auth:t"), "{msg}");
        assert!(!msg.contains("part=1"), "{msg}");
        assert_quotes_nothing(&msg);
    }
    assert!(seen.try_recv().is_err(), "a request was sent");

    // A valid answer is sent together with the target's own headers. A name with
    // two values is sent with both.
    let host = Host::answering(answer(&[
        ("Authorization", &[SECRET]),
        ("X-Extra", &["1", "2"]),
    ]));
    run(&url, &[("X-Own", "1")], vec![host.mount("//auth:t")])
        .await
        .expect("fetch");
    let head = seen.recv().expect("request");
    for line in [
        "authorization: s3cret-value",
        "x-extra: 1",
        "x-extra: 2",
        "x-own: 1",
    ] {
        assert!(head.lines().any(|l| l == line), "{line}: {head}");
    }
    assert_eq!(host.asked(), [url]);
}

/// A credential with a helper must be the only one of the target. The error
/// names both credentials.
#[tokio::test]
async fn a_helper_credential_is_named_alone() {
    let host = Host::bearer();
    for other in [
        host.mount("//auth:other"),
        mount("//auth:other", "NETRC", "/nonexistent"),
        mount("//auth:other", "SOME_TOOL_TOKEN", SECRET),
    ] {
        for flip in [false, true] {
            let mut mounts = vec![host.mount("//auth:t"), other.clone()];
            if flip {
                mounts.reverse();
            }
            let err = run("https://files.example/tool", &[], mounts)
                .await
                .expect_err("two identities");
            let msg = format!("{err:#}");
            assert!(
                msg.contains("must be the only one in `credentials`")
                    && msg.contains("//auth:t")
                    && msg.contains("//auth:other"),
                "{msg}"
            );
            assert_quotes_nothing(&msg);
        }
    }
    assert!(host.asked().is_empty());
}

/// A credential made for another tool fails the fetch before a request is sent.
/// The error says what to declare instead, and quotes nothing of the answer.
#[tokio::test]
async fn a_credential_for_another_tool_fails_before_the_request() {
    let (base, seen) = serve(response("200 OK", "", "x"));
    let url = format!("{base}/tool?sig=s1gn3d");
    let advice = "A credential made for another tool cannot authenticate a fetch: declare a \
                  second one with the same `sources`";
    let git = format!("protocol=https\nusername=u\npassword={SECRET}\n\n");
    let aws = format!(r#"{{"Version":1,"SecretAccessKey":"{SECRET}"}}"#);
    for answered in [git, aws, String::new()] {
        let host = Host::answering(answered.clone());
        let err = run(&url, &[], vec![host.mount("//auth:t")])
            .await
            .expect_err(&answered);
        let msg = format!("{err:#}");
        assert!(
            msg.contains("credential //auth:t") && msg.contains(advice),
            "{msg}"
        );
        assert_quotes_nothing(&format!("{msg} {err:?}"));
    }

    // Another tool's presenter that cannot parse the request fails.
    let host =
        Host::new(|| Err(PresenterFailed(anyhow::anyhow!("the request names no registry")).into()));
    let err = run(&url, &[], vec![host.mount("//auth:t")])
        .await
        .expect_err("unknown request");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("names no registry. ") && msg.contains(advice),
        "{msg}"
    );
    assert_quotes_nothing(&format!("{msg} {err:?}"));
    assert!(seen.try_recv().is_err(), "a request was sent");
}

/// A credential with a netrc is used through it, and its helper is not asked.
#[tokio::test]
async fn a_netrc_is_used_before_a_helper() {
    let (base, seen) = serve(response("200 OK", "", "x"));
    let dir = tempfile::tempdir().expect("tempdir");
    let netrc = dir.path().join("netrc");
    std::fs::write(&netrc, "machine 127.0.0.1 login u password p\n").expect("write");
    let host = Host::bearer();
    let own = CredentialMount {
        netrc: Some(netrc.clone()),
        ..host.mount("//auth:t")
    };
    let by_hand = CredentialMount {
        env: BTreeMap::from([("NETRC".to_string(), netrc.to_string_lossy().into_owned())]),
        ..host.mount("//auth:t")
    };
    for m in [own, by_hand] {
        run(&base, &[], vec![m]).await.expect("fetch");
        let head = seen.recv().expect("request");
        assert!(head.contains("authorization: basic "), "{head}");
    }
    assert!(host.asked().is_empty(), "asked: {:?}", host.asked());
}

/// A credential made for another tool, such as git's, has a helper too. Beside a
/// netrc it must not stop the fetch. One that has only a helper was meant for the
/// fetch, so two identities remain and the fetch fails.
#[tokio::test]
async fn a_netrc_works_beside_a_credential_for_another_tool() {
    let (base, seen) = serve(response("200 OK", "", "x"));
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("netrc");
    std::fs::write(&path, "machine 127.0.0.1 login u password p\n").expect("write");
    let host = Host::bearer();
    let netrc = CredentialMount {
        netrc: Some(path),
        ..mount("//auth:netrc", "SOME_NAME", "x")
    };
    let git = CredentialMount {
        env: BTreeMap::from([("GIT_CONFIG_COUNT".to_string(), "1".to_string())]),
        ..host.mount("//auth:git")
    };
    let only_helper = host.mount("//auth:bearer");
    for flip in [false, true] {
        let order = |other: &CredentialMount| {
            let mut mounts = vec![netrc.clone(), other.clone()];
            if flip {
                mounts.reverse();
            }
            mounts
        };
        run(&base, &[], order(&git)).await.expect("fetch");
        let head = seen.recv().expect("request");
        assert!(head.contains("authorization: basic "), "{head}");

        let err = run(&base, &[], order(&only_helper))
            .await
            .expect_err("two identities");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("//auth:bearer must be the only one") && msg.contains("//auth:netrc"),
            "{msg}"
        );
    }
    assert!(host.asked().is_empty(), "asked: {:?}", host.asked());
    assert!(seen.try_recv().is_err(), "a request was sent");
}

/// No error and no `Debug` may hold the helper's answer or the query of the
/// url.
#[tokio::test]
async fn helper_failures_quote_no_material() {
    // The presenter writes a refusal for a person, so the error shows it.
    let refusal = http_helper_refusal("the credential covers a.example only");
    let host = Host::answering(refusal.expect("encode"));
    let err = run(
        "https://files.example/tool?sig=s1gn3d",
        &[],
        vec![host.mount("//auth:t")],
    )
    .await
    .expect_err("refused");
    let msg = format!("{err:#}");
    // A presenter for HTTP requests refused it, so no advice about another tool
    // follows.
    assert!(
        msg.ends_with(
            "credential //auth:t: get the headers for GET https://files.example/tool: \
             the credential covers a.example only"
        ),
        "{msg}"
    );
    assert_quotes_nothing(&format!("{msg} {err:?}"));

    // A refusal can quote the url, or another one, with a query.
    let refusal = http_helper_refusal(
        "https://files.example/tool?sig=s1gn3d is not at https://b.example/?sig=s1gn3d",
    );
    let host = Host::answering(refusal.expect("encode"));
    let url = "https://files.example/tool?sig=s1gn3d";
    let err = run(url, &[], vec![host.mount("//auth:t")])
        .await
        .expect_err("refused");
    let msg = format!("{err:#}");
    assert!(
        msg.ends_with(": https://files.example/tool is not at https://b.example/"),
        "{msg}"
    );
    assert_quotes_nothing(&format!("{msg} {err:?}"));

    // No server listens at the url.
    let closed = "http://127.0.0.1:1/tool?sig=s1gn3d";
    let host = Host::bearer();
    let err = run(closed, &[], vec![host.mount("//auth:t")])
        .await
        .expect_err("unreachable");
    assert_quotes_nothing(&format!("{err:#} {err:?}"));
    assert_eq!(host.asked(), [closed]);

    let mounts = [host.mount("//auth:t")];
    let helper = Helper::among(&mounts, &[]).expect("one").expect("helper");
    let headers = helper.ask("https://files.example/").await.expect("headers");
    let opts = hfetch::RequestOptions {
        auth: Some(hfetch::Auth::PerUrl(&helper)),
        ..Default::default()
    };
    let shown = format!("{helper:?} {headers:?} {opts:?}");
    assert!(
        shown.contains("//auth:t") && shown.contains("authorization"),
        "{shown}"
    );
    assert_quotes_nothing(&shown);
}

/// A target that is cancelled while its credential refreshes must stop waiting
/// for the helper, and no request is sent.
#[tokio::test]
async fn cancel_while_the_helper_answers() {
    /// Cancels the target when it is asked, and never answers.
    struct Slow(StdCancellationToken);

    #[async_trait::async_trait]
    impl AnswerHelper for Slow {
        async fn ask(&self, _: Option<&str>, _: &[u8]) -> anyhow::Result<Vec<u8>> {
            self.0.cancel();
            std::future::pending().await
        }
    }

    let (base, seen) = serve(response("200 OK", "", "x"));
    let ctoken = StdCancellationToken::new();
    let mounts = vec![with_helper("//auth:t", Arc::new(Slow(ctoken.clone())))];
    let fetch = run_cancellable(&base, &[], mounts, &ctoken);
    let fetched = tokio::time::timeout(Duration::from_secs(10), fetch)
        .await
        .expect("a cancelled fetch returns at once");
    let msg = format!("{:#}", fetched.expect_err("cancelled"));
    assert!(msg.contains("cancelled"), "{msg}");
    assert!(seen.try_recv().is_err(), "a request was sent");
}

#[tokio::test]
async fn refusal_messages() {
    let host = Host::bearer();
    let xml = "<Error><Code>AccessDenied</Code><Message>s1gn3d</Message></Error>";
    let request = ": the server rejected the request: check the url; the credential may also be \
                   malformed or expired (if it comes from a login, `heph auth login //auth:t`)";
    let rejected = ": the server rejected the credential: check that it is current and meant \
                    for this server; if it comes from a login, run `heph auth login //auth:t`";
    let part = ": a part of the file, though the request set no `Range`";
    let expired = "<Error><Code>ExpiredToken</Code><Message>s1gn3d</Message></Error>";
    let refused = ": the server refused the request: the key or signature was rejected, the \
                   credential has no access, or nothing is there (the code, when shown, says \
                   which). `heph auth explain //auth:t` shows which source won";
    let missing = ": nothing exists at this url, or nothing the credential may see; check the \
                   url, then the credential's access";
    let moved = ": this is not the file; check the url's host, and the region if the url or the \
                 credential names one";
    for (line, body, status, after) in [
        ("400 Bad Request", "", "400", request),
        ("400 Bad Request", expired, "400 ExpiredToken", request),
        ("401 Unauthorized", "no <Code>", "401", rejected),
        ("403 Forbidden", xml, "403 AccessDenied", refused),
        ("404 Not Found", "", "404", missing),
        ("301 Moved Permanently", "", "301", moved),
        ("503 Service Unavailable", "", "503", ""),
        ("202 Accepted", "", "202", ": not the file"),
        ("204 No Content", "", "204", ": not the file"),
        ("206 Partial Content", "x", "206", part),
    ] {
        let (base, _seen) = serve(response(line, "", body));
        let url = format!("{base}/tool?sig=s1gn3d");
        let err = run(&url, &[], vec![host.mount("//auth:t")])
            .await
            .expect_err(line);
        let want = format!(
            "the server answered HTTP {status} for GET {base}/tool with credential //auth:t{after}"
        );
        let msg = format!("{err:#}");
        // For a computed url, a 404 also starts with how to refresh the url.
        assert!(msg.ends_with(&want), "{line}:\n{msg}\n{want}");
        assert_quotes_nothing(&msg);
    }

    // Another server answered, which never got the credential. So the error must
    // not tell the user to sign in again.
    let (other, seen) = serve(response("401 Unauthorized", "", ""));
    let location = format!("Location: {other}/signed?sig=s1gn3d\r\n");
    let (base, _seen) = serve(response("302 Found", &location, ""));
    let err = run(&base, &[], vec![host.mount("//auth:t")])
        .await
        .expect_err("the other server refuses");
    assert_eq!(
        format!("{err:#}"),
        format!(
            "GET {base} was redirected to {other}/signed, which answered HTTP 401. heph does not \
             send credential //auth:t to another server. If the link should work by itself, it \
             may have expired: retry. If {other}/signed needs the credential, use its url in \
             `url` and add its host to the credential."
        )
    );
    assert!(!seen.recv().expect("request").contains(SECRET));

    // For a credential presented for another tool, the error says what to declare
    // instead.
    let env = mount("//auth:env", "SOME_TOOL_TOKEN", SECRET);
    let err = run("https://files.example/tool", &[], vec![env])
        .await
        .expect_err("another presentation");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("not consulted: //auth:env")
            && msg.contains("declare a second one with the same `sources`")
            && msg.contains("`heph.http_fetch.bearer([\"<host>\"])`"),
        "{msg}"
    );
    assert_quotes_nothing(&msg);
}
