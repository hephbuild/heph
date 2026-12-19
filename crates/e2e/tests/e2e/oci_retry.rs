#![expect(
    clippy::panic_in_result_fn,
    clippy::let_underscore_must_use,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! A registry that turns a request away for now (429, or any 5xx: #788
//! retried only 429 and 502-504, so a 500 is new) fails an `oci.exists` run
//! retryably, and the engine runs it again under the registry drivers'
//! default policy (engine-retry D1). Through the real engine, against a stub
//! registry that answers only what `oci.exists` asks.

use hplugin_oci::pluginoci;
use htestkit::WorkspaceBuilder;
use std::io::{BufRead as _, BufReader, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

/// A registry that answers `/v2/` anonymously and every manifest `HEAD`/`GET`
/// with `status` until it has seen `fail_heads` manifest `HEAD`s, then with
/// the manifest's digest. A failed `HEAD` carries no digest, so the client
/// follows it with a `GET`, which fails the same way: one `HEAD` per attempt.
/// Returns the registry's `host:port` and its count of manifest `HEAD`s.
fn registry(status: &'static str, fail_heads: usize) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let host = listener.local_addr().expect("addr").to_string();
    let heads = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&heads);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { return };
            answer(sock, status, fail_heads, &seen);
        }
    });
    (host, heads)
}

/// One request on `sock`, answered and closed.
fn answer(mut sock: std::net::TcpStream, status: &str, fail_heads: usize, heads: &AtomicUsize) {
    let mut rd = BufReader::new(&sock);
    let mut line = String::new();
    if rd.read_line(&mut line).is_err() {
        return;
    }
    // The headers; `HEAD` and `GET` carry no body.
    loop {
        let mut h = String::new();
        match rd.read_line(&mut h) {
            Ok(0) | Err(_) => break,
            Ok(_) if h.trim().is_empty() => break,
            Ok(_) => {}
        }
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let path = parts.next().unwrap_or_default();
    let (status, headers, body): (&str, String, &[u8]) = if path == "/v2/" {
        ("200 OK", String::new(), b"{}")
    } else if path.contains("/manifests/") {
        let n = if method == "HEAD" {
            heads.fetch_add(1, Ordering::SeqCst) + 1
        } else {
            heads.load(Ordering::SeqCst)
        };
        if n <= fail_heads {
            (status, String::new(), b"")
        } else {
            (
                "200 OK",
                format!(
                    "Content-Type: application/vnd.oci.image.manifest.v1+json\r\n\
                     Docker-Content-Digest: {DIGEST}\r\n"
                ),
                b"{}",
            )
        }
    } else {
        ("404 Not Found", String::new(), b"")
    };
    let head = format!(
        "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = sock.write_all(head.as_bytes());
    if method != "HEAD" {
        let _ = sock.write_all(body);
    }
}

/// Shortens the backoff to no wait at all, and only that: the driver's
/// `max_retries` stays (field-by-field merge, I4).
const NO_WAIT: &str = r#"{"backoff": {"initial": "0s", "max": "0s"}}"#;

/// A workspace with one `oci.exists` of `host`'s `acme/app:1`,
/// `//img:exists`, its `retry` the BUILD literal `retry`.
fn workspace(host: &str, retry: &str) -> htestkit::Workspace {
    let ws = WorkspaceBuilder::new()
        .expect("workspace tempdir")
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("oci", |_| {
            Ok(heph::engine::PluginParts::default()
                .with_managed_driver(Box::new(pluginoci::exists::Driver::new())))
        })
        .build()
        .expect("build workspace");
    ws.write_build_file(
        "img",
        &format!(
            r#"
target(
    name = "exists",
    driver = "oci.exists",
    ref = "{host}/acme/app:1",
    insecure = True,
    retry = {retry},
)
"#
        ),
    );
    ws
}

/// The registry turns the first attempt away with `status`; the engine runs
/// the target again and the second attempt resolves the digest.
async fn turned_away_once_then_found(status: &'static str) -> anyhow::Result<()> {
    let (host, heads) = registry(status, 1);
    let ws = workspace(&host, NO_WAIT);

    let (result, retry) = crate::retry::run_retry(&ws.engine, "//img:exists").await;
    assert_eq!(
        htestkit::artifact_string(&*result?),
        format!("{host}/acme/app@{DIGEST}"),
        "{status}"
    );
    assert_eq!(heads.load(Ordering::SeqCst), 2, "{status}: two attempts");
    let retry = retry.expect("retry data");
    assert_eq!(retry.outcome, "passed_after_retry", "{status}");
    assert_eq!(retry.attempts, 2, "{status}");
    assert_eq!(
        retry
            .attempts_detail
            .first()
            .and_then(|a| a.kind.as_deref()),
        Some("http_status"),
        "{status}: {retry:?}"
    );
    Ok(())
}

/// A rate limit is retried by the engine.
#[tokio::test]
async fn a_429_then_200_is_retried_and_passes() -> anyhow::Result<()> {
    turned_away_once_then_found("429 Too Many Requests").await
}

/// Every 5xx is retryable now, a 500 included (D1).
#[tokio::test]
async fn a_500_then_200_is_retried_and_passes() -> anyhow::Result<()> {
    turned_away_once_then_found("500 Internal Server Error").await
}

/// With retrying turned off, the same answer fails the target after one
/// lookup: the second lookup above is the engine's attempt, not the
/// registry client retrying on its own.
#[tokio::test]
async fn with_retry_off_a_500_is_final() -> anyhow::Result<()> {
    let (host, heads) = registry("500 Internal Server Error", 1);
    let ws = workspace(&host, "False");

    let (result, retry) = crate::retry::run_retry(&ws.engine, "//img:exists").await;
    let err = result.err().expect("no retry: the target fails");
    assert_eq!(heads.load(Ordering::SeqCst), 1, "{err:#}");
    let retry = retry.expect("retry data");
    assert_eq!((retry.outcome.as_str(), retry.attempts), ("disabled", 1));
    Ok(())
}
