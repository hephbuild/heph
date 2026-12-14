//! A driver inside a real cdylib marks its run's failure retryable, and the
//! mark reaches the host's engine across `dlopen` (engine-retry I3: it
//! crosses the ABI as `RunFailure.retryable`). In-process tests construct the
//! oci plugin directly, so the mark never crosses the seam there: a mark the
//! ABI dropped would fail the target once here, with every in-process test
//! still green.

mod common;

use std::io::{BufRead as _, BufReader, Write as _};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use common::{BASE_CONFIG, Dist, Workspace, describe, sha256_file, write_manifest};

const DIGEST: &str = "sha256:0000000000000000000000000000000000000000000000000000000000000001";

/// A registry that answers `/v2/` anonymously and every manifest `HEAD`/`GET`
/// with a 503 until it has seen `fail_heads` manifest `HEAD`s, then with the
/// manifest's digest. A failed `HEAD` carries no digest, so the client
/// follows it with a `GET`, which fails the same way: one `HEAD` per attempt.
/// Returns its `host:port` and its count of manifest `HEAD`s.
fn registry(fail_heads: usize) -> (String, Arc<AtomicUsize>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let host = listener.local_addr().expect("addr").to_string();
    let heads = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&heads);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(sock) = sock else { return };
            answer(sock, fail_heads, &seen);
        }
    });
    (host, heads)
}

/// One request on `sock`, answered and closed.
fn answer(mut sock: std::net::TcpStream, fail_heads: usize, heads: &AtomicUsize) {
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
            ("503 Service Unavailable", String::new(), b"")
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
    // The client may have gone; the count is what the test reads.
    drop(sock.write_all(head.as_bytes()).and_then(|()| {
        if method == "HEAD" {
            Ok(())
        } else {
            sock.write_all(body)
        }
    }));
}

/// `oci.exists`, from the shipped oci cdylib, against a registry that answers
/// 503 once: the run fails marked retryable, the engine runs it again, and
/// the second attempt passes. Two manifest lookups prove the retry; one would
/// mean the mark was lost at the seam and the target failed for good.
#[test]
fn a_cdylib_drivers_retryable_mark_reaches_the_engine() {
    let dist = Dist::locate();
    let ws = Workspace::new().expect("workspace");
    let dylib = dist.plugin("oci");
    assert!(dylib.is_file(), "missing {}", dylib.display());

    let manifest = ws.root().join("heph-oci-plugin.json");
    let sum = sha256_file(&dylib).expect("hash oci cdylib");
    write_manifest(&manifest, "oci", &dylib, Some(&sum)).expect("write manifest");
    ws.config(&format!("{BASE_CONFIG}  - path: {}\n", manifest.display()))
        .expect("write config");

    let (host, heads) = registry(1);
    // Only the backoff is shortened, to no wait: the driver's default
    // `max_retries` stays.
    ws.write(
        "img/BUILD",
        &format!(
            "target(\n    name = \"exists\",\n    driver = \"oci.exists\",\n    \
             ref = \"{host}/acme/app:1\",\n    insecure = True,\n    \
             retry = {{\"backoff\": {{\"initial\": \"0s\", \"max\": \"0s\"}}}},\n)\n"
        ),
    )
    .expect("write BUILD");

    let out = ws.run(&dist, &["run", "//img:exists"]).expect("run");
    assert!(out.status.success(), "{}", describe(&out));
    assert_eq!(
        heads.load(Ordering::SeqCst),
        2,
        "one attempt turned away, one passing: {}",
        describe(&out)
    );
}
