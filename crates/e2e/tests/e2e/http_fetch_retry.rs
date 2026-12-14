#![expect(
    clippy::panic_in_result_fn,
    clippy::let_underscore_must_use,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `http_fetch` marks a failed download the same request may get later
//! (a 429 or 5xx, or a request that failed before any answer) retryable, and
//! the engine runs it again under the driver's default policy (engine-retry
//! D1). A 404 is final.
//!
//! The attempts are counted at the server, and read off the target's
//! `ResultEnd.retry`: its outcome and why each attempt was retryable. A
//! control with `retry = False` shows the second request is the engine's,
//! not the HTTP client retrying on its own.

use crate::common;
use crate::retry::{kinds, run_retry};

use common::Workspace;
use std::io::{Read as _, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

const BODY: &[u8] = b"fetched";

/// How the server answers one request.
#[derive(Clone, Copy)]
enum Answer {
    /// This status line; `BODY` on a 200, no body otherwise.
    Status(&'static str),
    /// Read the request, then close the connection with no answer.
    Hangup,
}

/// A loopback server that answers its `n`th connection with `answers[n]` and
/// stops after the last. Returns its base URL and the count of requests it
/// saw.
fn serve(answers: &'static [Answer]) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    std::thread::spawn(move || {
        for answer in answers {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            seen.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 1024];
            let _ = sock.read(&mut buf);
            let Answer::Status(status) = *answer else {
                continue;
            };
            let body = if status.starts_with("200") { BODY } else { b"" };
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = sock.write_all(head.as_bytes());
            let _ = sock.write_all(body);
        }
    });
    (url, hits)
}

/// Shortens the backoff to no wait at all, and only that: the driver's
/// `max_retries` stays (field-by-field merge, I4).
const NO_WAIT: &str = r#"{"backoff": {"initial": "0s", "max": "0s"}}"#;

/// A workspace with one `http_fetch` of `url`, `//dl:f`, its `retry` the
/// BUILD literal `retry`.
fn workspace(url: &str, retry: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "dl",
        &format!(
            r#"
target(
    name = "f",
    driver = "http_fetch",
    url = "{url}/f.txt",
    retry = {retry},
)
"#
        ),
    );
    ws
}

/// A 503 fails the first attempt retryably; the engine runs it again, and
/// the second request's 200 passes the target.
#[tokio::test]
async fn a_503_then_200_is_retried_and_passes() -> anyhow::Result<()> {
    const ANSWERS: &[Answer] = &[
        Answer::Status("503 Service Unavailable"),
        Answer::Status("200 OK"),
    ];
    let (url, hits) = serve(ANSWERS);
    let ws = workspace(&url, NO_WAIT);

    let (result, retry) = run_retry(&ws.engine, "//dl:f").await;
    assert_eq!(common::artifact_string(&*result?), "fetched");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "one failed attempt, one passing"
    );
    let retry = retry.expect("retry data");
    assert_eq!(retry.outcome, "passed_after_retry");
    assert_eq!(retry.attempts, 2);
    assert_eq!(
        kinds(&retry),
        [(Some("http_status"), "503 Service Unavailable"), (None, "")]
    );
    Ok(())
}

/// A request that failed before any answer (the server hung up) is retried,
/// and the second attempt passes.
#[tokio::test]
async fn a_hangup_then_200_is_retried_and_passes() -> anyhow::Result<()> {
    const ANSWERS: &[Answer] = &[Answer::Hangup, Answer::Status("200 OK")];
    let (url, hits) = serve(ANSWERS);
    let ws = workspace(&url, NO_WAIT);

    let (result, retry) = run_retry(&ws.engine, "//dl:f").await;
    assert_eq!(common::artifact_string(&*result?), "fetched");
    assert_eq!(
        hits.load(Ordering::SeqCst),
        2,
        "one failed attempt, one passing"
    );
    let retry = retry.expect("retry data");
    assert_eq!(retry.outcome, "passed_after_retry");
    assert_eq!(
        retry
            .attempts_detail
            .first()
            .and_then(|a| a.kind.as_deref()),
        Some("transport"),
        "{retry:?}"
    );
    Ok(())
}

/// A 404 is final: one request, and the target fails.
#[tokio::test]
async fn a_404_is_not_retried() -> anyhow::Result<()> {
    const ANSWERS: &[Answer] = &[Answer::Status("404 Not Found"), Answer::Status("200 OK")];
    let (url, hits) = serve(ANSWERS);
    let ws = workspace(&url, NO_WAIT);

    let (result, retry) = run_retry(&ws.engine, "//dl:f").await;
    let err = result.err().expect("a 404 fails the target");
    assert!(format!("{err:#}").contains("404"), "{err:#}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "a 404 is asked once");
    assert_eq!(retry, None, "never retryable");
    Ok(())
}

/// With retrying turned off, the same answers fail the target after one
/// request: the second request in the passing tests is the engine's attempt,
/// not the HTTP client's own retry.
#[tokio::test]
async fn with_retry_off_the_same_failures_are_final() -> anyhow::Result<()> {
    const STATUS: &[Answer] = &[
        Answer::Status("503 Service Unavailable"),
        Answer::Status("200 OK"),
    ];
    const HANGUP: &[Answer] = &[Answer::Hangup, Answer::Status("200 OK")];
    for answers in [STATUS, HANGUP] {
        let (url, hits) = serve(answers);
        let ws = workspace(&url, "False");
        let (result, retry) = run_retry(&ws.engine, "//dl:f").await;
        let err = result.err().expect("no retry: the target fails");
        assert_eq!(hits.load(Ordering::SeqCst), 1, "{err:#}");
        let retry = retry.expect("retry data");
        assert_eq!((retry.outcome.as_str(), retry.attempts), ("disabled", 1));
    }
    Ok(())
}

/// A refused connect is retried until the driver's five retries are spent.
/// Nothing listens, so the server cannot count the attempts: the waits
/// between them can. Each is at least half of `backoff.max` (jitter is in
/// the upper half), so five come to at least 2.5s, where one refused
/// attempt takes milliseconds.
#[tokio::test]
async fn a_refused_connect_is_retried_until_exhausted() -> anyhow::Result<()> {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    drop(listener);
    let ws = workspace(&url, r#"{"backoff": {"initial": "1s", "max": "1s"}}"#);

    let started = std::time::Instant::now();
    let (result, retry) = run_retry(&ws.engine, "//dl:f").await;
    let err = result.err().expect("nothing listens: the target fails");
    let took = started.elapsed();
    let retry = retry.expect("retry data");
    assert_eq!(retry.outcome, "exhausted");
    assert_eq!((retry.attempts, retry.max_attempts), (6, 6));
    assert!(
        retry
            .attempts_detail
            .iter()
            .all(|a| a.kind.as_deref() == Some("transport")),
        "{retry:?}"
    );
    assert!(format!("{err:#}").contains("connect"), "{err:#}");
    assert!(
        took >= std::time::Duration::from_millis(2_500),
        "five retries wait at least 2.5s, took {took:?}: {err:#}"
    );
    Ok(())
}
