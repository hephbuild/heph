//! A source can derive its material from host environment values that its
//! declaration names. heph never writes that material to the disk tier,
//! whatever its expiry. Otherwise the next job on a reused machine could get
//! the identity of this job. An `http` source with a `$NAME` in its request is
//! such a source. The same source without a variable is persisted and read
//! back.
//!
//! The variable is `HOME`, which every test process has, so these tests set
//! nothing in the process environment.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use heph::engine::credential::{Acquired, Chain};
use heph::htaddr::parse_addr;
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const CRED: &str = "//auth:c";

/// A loopback token endpoint: every request gets `{"token": "t",
/// "expires_in": 600}`, and is recorded.
struct Endpoint {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Endpoint {
    fn start() -> anyhow::Result<Self> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let base = format!("http://{}", listener.local_addr()?);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 1024];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => buf.extend_from_slice(chunk.get(..n).unwrap_or_default()),
                    }
                }
                if let Ok(mut l) = log.lock() {
                    l.push(String::from_utf8_lossy(&buf).into_owned());
                }
                let body = r#"{"token":"t","expires_in":600}"#;
                drop(write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                ));
            }
        });
        Ok(Self { base, seen })
    }

    fn hits(&self) -> usize {
        self.seen.lock().map_or(0, |l| l.len())
    }

    fn requests(&self) -> Vec<String> {
        self.seen.lock().map(|l| l.clone()).unwrap_or_default()
    }
}

/// `//auth:c` over `source`, with the credential-level `extra` (a `ttl`),
/// presenting its `field` as `$T`.
fn workspace(source: &str, extra: &str, field: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [{source}],
       {extra}
       present = {{"env": {{"T": "${{{field}}}"}}}})
"#
        ),
    );
    ws
}

/// One acquire, bounded.
async fn acquire(engine: &Arc<heph::engine::Engine>) -> anyhow::Result<Acquired> {
    tokio::time::timeout(
        Duration::from_secs(60),
        engine.acquire_credential(&engine.new_state(), &parse_addr(CRED)?, &Chain::root()),
    )
    .await?
}

/// The disk tier's entries.
fn stored(ws: &Workspace) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let dir = ws.engine.home.join("auth");
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|x| x == "json") {
            out.push(path);
        }
    }
    Ok(out)
}

/// The value the request reads, which the endpoint must have been sent.
fn home() -> String {
    std::env::var("HOME").expect("HOME is set in every test process")
}

/// An http source whose `X-Who` header is `$HOME`, with a credential ttl. The
/// ttl alone would make the store keep the material. The variable prevents it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_env_reading_http_source_is_never_persisted() -> anyhow::Result<()> {
    let ep = Endpoint::start()?;
    let ws = workspace(
        &format!(
            r#"heph.auth.http("{}/token", headers = {{"X-Who": "$HOME"}}, fields = {{"token": "token"}})"#,
            ep.base
        ),
        r#"ttl = "10m","#,
        "token",
    );
    let first = acquire(&ws.engine).await?;
    assert!(!first.from_disk);
    assert_eq!(
        first.material.fields.get("token").map(String::as_str),
        Some("t")
    );
    assert!(first.material.expires_at.is_some(), "the ttl applied");
    assert_eq!(ep.hits(), 1);
    assert!(
        ep.requests()[0].contains(&format!("{}\r\n", home())),
        "the header carried $HOME expanded: {:?}",
        ep.requests()
    );
    assert_eq!(stored(&ws)?, Vec::<std::path::PathBuf>::new(), "persisted");

    // A new process on the same home: nothing to read back, so it asks
    // the endpoint again.
    let again = acquire(&ws.reopen()?).await?;
    assert!(!again.from_disk, "served from disk");
    assert_eq!(ep.hits(), 2);
    assert!(stored(&ws)?.is_empty());
    Ok(())
}

/// The same source without a variable is persisted, and a new process reads it
/// back without a request.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_http_source_reading_no_env_is_persisted() -> anyhow::Result<()> {
    let ep = Endpoint::start()?;
    let ws = workspace(
        &format!(
            r#"heph.auth.http("{}/token", headers = {{"X-Who": "me"}}, fields = {{"token": "token"}})"#,
            ep.base
        ),
        r#"ttl = "10m","#,
        "token",
    );
    let first = acquire(&ws.engine).await?;
    assert!(!first.from_disk);
    assert_eq!(ep.hits(), 1);
    assert_eq!(stored(&ws)?.len(), 1, "one entry on disk");

    let again = acquire(&ws.reopen()?).await?;
    assert!(again.from_disk, "read back from disk");
    assert_eq!(again.key, first.key);
    assert_eq!(
        again.material.fields.get("token").map(String::as_str),
        Some("t")
    );
    assert_eq!(ep.hits(), 1, "no second request");
    Ok(())
}

/// The rule holds for any kind of source, whatever gives the material its
/// expiry: a credential ttl on an `env` source, a source ttl on an http source,
/// or an expiry that the http response reports. None is written to disk, and
/// each new process acquires again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_env_reading_source_with_a_ttl_is_never_persisted() -> anyhow::Result<()> {
    let ep = Endpoint::start()?;
    let url = format!("{}/token?who=$HOME", ep.base);
    // (what, source, credential-level extra, presented field, requests
    // per acquire)
    for (what, source, extra, field, requests) in [
        (
            "env with a credential ttl",
            r#"heph.auth.env(["HOME"])"#.to_string(),
            r#"ttl = "10m","#,
            // The env source's one field is its variable, lowercased.
            "home",
            0,
        ),
        (
            "http with a source ttl",
            format!(r#"heph.auth.http("{url}", fields = {{"token": "token"}}, ttl = "10m")"#),
            "",
            "token",
            1,
        ),
        (
            "http whose response sets the expiry",
            format!(
                r#"heph.auth.http("{url}", fields = {{"token": "token"}}, expires = "expires_in")"#
            ),
            "",
            "token",
            1,
        ),
    ] {
        let ws = workspace(&source, extra, field);
        let hits = ep.hits();
        let first = acquire(&ws.engine).await?;
        assert!(first.material.expires_at.is_some(), "{what}: has an expiry");
        assert!(stored(&ws)?.is_empty(), "{what}: persisted");
        let again = acquire(&ws.reopen()?).await?;
        assert!(!again.from_disk, "{what}: served from disk");
        assert!(stored(&ws)?.is_empty(), "{what}: persisted");
        assert_eq!(
            ep.hits(),
            hits + 2 * requests,
            "{what}: one request per process"
        );
    }
    Ok(())
}

/// A key derived from the environment includes a digest that is keyed with the
/// secret of the home (`<home>/auth.key`). For the same values, the digest is
/// the same across processes of one home, and different in another home. Only a
/// new secret changes it.
///
/// So it is not a plain digest of the values. With a plain digest, a reader of
/// the key could check a guess of the values against it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_env_derived_key_is_keyed_per_home() -> anyhow::Result<()> {
    let (source, extra, field) = (r#"heph.auth.env(["HOME"])"#, r#"ttl = "10m","#, "home");
    let ws = workspace(source, extra, field);
    let key = acquire(&ws.engine).await?.key;

    let key_file = ws.engine.home.join("auth.key");
    let secret = std::fs::read(&key_file)?;
    assert_eq!(secret.len(), 32, "a 32-byte key");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&key_file)?.permissions().mode() & 0o777,
            0o600,
            "owner-only"
        );
    }

    // Same home, new process: the same key.
    assert_eq!(acquire(&ws.reopen()?).await?.key, key, "same home");

    // Another home, same declaration and values: another key.
    let other = workspace(source, extra, field);
    assert_ne!(acquire(&other.engine).await?.key, key, "another home");

    // Same home and values, another secret: the key moves with it alone.
    std::fs::write(&key_file, [7u8; 32])?;
    let rekeyed = acquire(&ws.reopen()?).await?.key;
    assert_ne!(rekeyed, key, "the secret is folded in");
    assert_eq!(acquire(&ws.reopen()?).await?.key, rekeyed, "and kept");
    Ok(())
}
