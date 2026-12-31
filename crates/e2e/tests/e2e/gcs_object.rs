//! `heph.gcp.gcs_object` against a loopback server that wants a bearer token.
//! These tests cover the requests and the cache keys. The unit tests of
//! `plugin-gcp` cover the URLs.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, artifact_string, run_drain_hashin};
use anyhow::Context as _;
use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::sync::mpsc::Receiver;

const TOKEN: &str = "ya29.gcs-e2e-token";

/// One request: its path and query, and its `Accept-Encoding`.
type Seen = (String, String);

/// Read one request up to the end of its headers. A reply to a request that is
/// only partly read can reach the client as a reset connection.
fn read_head(sock: &mut std::net::TcpStream) -> String {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && matches!(sock.read(&mut byte), Ok(1)) {
        head.extend(byte);
    }
    String::from_utf8_lossy(&head).into_owned()
}

/// Serve `body` for every GET that carries [`TOKEN`], and refuse any other as
/// GCS does. Returns the server's address, and what each request asked for.
fn store(body: Vec<u8>) -> (String, Receiver<Seen>) {
    let (tx, seen) = std::sync::mpsc::channel();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let head = read_head(&mut sock);
            let header = |name: &str| {
                head.lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map_or_else(String::new, |(_, v)| v.trim().to_string())
            };
            let target = head.split(' ').nth(1).unwrap_or_default().to_string();
            drop(tx.send((target, header("accept-encoding"))));
            let (status, body) = if header("authorization") == format!("Bearer {TOKEN}") {
                ("200 OK", body.clone())
            } else {
                let xml = b"<Error><Code>AccessDenied</Code></Error>".to_vec();
                ("403 Forbidden", xml)
            };
            let len = body.len();
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
            drop(sock.write_all(&[head.into_bytes(), body].concat()));
        }
    });
    (endpoint, seen)
}

/// A workspace whose `//auth:gcs` covers `endpoint`, with a token from a
/// command that adds a line to `runs` each time it runs.
fn workspace(endpoint: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_file(
        "token.sh",
        &format!(
            "echo x >> '{}'\nprintf '{{\"token\":\"{TOKEN}\"}}'\n",
            ws.dir.path().join("runs").display()
        ),
    );
    declare_credential(&ws, endpoint);
    ws
}

/// Declare `//auth:gcs`, which covers `endpoint`.
fn declare_credential(ws: &Workspace, endpoint: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "gcs", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{}"], fields = {{"token": "token"}})],
       present = heph.gcp.gcs_auth(endpoint = "{endpoint}"))"#,
            ws.dir.path().join("token.sh").display()
        ),
    );
}

/// How many times the credential's source ran.
fn source_runs(ws: &Workspace) -> usize {
    std::fs::read_to_string(ws.dir.path().join("runs")).map_or(0, |s| s.lines().count())
}

/// Declare `//dl:f`, the object `gs://assets/a b+c`, with these arguments.
fn declare(ws: &Workspace, args: &str) {
    ws.write_build_file(
        "dl",
        &format!(r#"heph.gcp.gcs_object(name = "f", uri = "gs://assets/a b+c", {args})"#),
    );
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// Run `//dl:f`, which must fail, and return its error.
async fn failure(ws: &Workspace) -> anyhow::Result<String> {
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//dl:f")?;
    let res = engine
        .clone()
        .result_addr(
            engine.new_state(),
            &addr,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    let err = res.err().context("//dl:f must fail")?;
    Ok(format!("{err:#}"))
}

/// The key of `//dl:f` declared with `args`, without running it.
async fn key(ws: &Workspace, args: &str) -> anyhow::Result<String> {
    declare(ws, args);
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//dl:f")?;
    let meta = engine.clone().meta(engine.new_state(), &addr).await;
    Ok(meta.with_context(|| format!("key with {args}"))?.hashin)
}

/// `gcs_auth` names the presenter of a plugin that it cannot link. Without this
/// test, a change to `heph.http_fetch.bearer` could break it unseen.
#[test]
fn gcs_auth_is_the_bearer_presentation() -> anyhow::Result<()> {
    use hcore::htvalue::Value;
    use hplugin::credential::declare::testing::{call, call_with, canonical};
    let def = |defs: Vec<hplugin::function::PluginFnDef>, name: &str| {
        defs.into_iter()
            .find(|d| d.name == name)
            .with_context(|| format!("no function {name}"))
    };
    let bearer = def(
        heph::pluginhttp::bearer::functions(heph::pluginhttp::DRIVER_NAME),
        "bearer",
    )?;
    let gcs_auth = def(hplugin_gcp::functions::functions("gcp"), "gcs_auth")?;
    assert_eq!(
        gcs_auth.signature.returns.render(),
        bearer.signature.returns.render()
    );
    for (endpoint, host) in [
        (None, "storage.googleapis.com"),
        (Some("https://gcs.acme.dev:8443/x"), "gcs.acme.dev:8443"),
        (Some("http://[::1]:4443"), "[::1]:4443"),
    ] {
        let endpoint: Vec<_> = endpoint
            .map(|e| ("endpoint", Value::String(e.to_string())))
            .into_iter()
            .collect();
        let hosts = Value::List(vec![Value::String(host.to_string())]);
        assert_eq!(
            canonical(&call(&gcs_auth, &endpoint)?),
            canonical(&call_with(&bearer, vec![hosts], &[])?),
        );
    }
    Ok(())
}

/// The request carries the token, the generation and `Accept-Encoding: gzip`.
/// The server refuses a request without the credential. A credential for
/// another server is never sent.
#[tokio::test]
async fn gcs_object_is_fetched_with_the_bearer_token() -> anyhow::Result<()> {
    let (endpoint, seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    let args = format!(r#"endpoint = "{endpoint}", generation = 17, cache = False"#);

    declare(&ws, &format!(r#"{args}, credentials = ["//auth:gcs"]"#));
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    let asked = "/assets/a%20b%2Bc?generation=17".to_string();
    assert_eq!(seen.try_recv()?, (asked, "gzip".to_string()));

    declare(&ws, &args);
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("HTTP 403 AccessDenied") && msg.contains("names no `credentials`"),
        "{msg}"
    );
    assert_eq!(seen.try_iter().count(), 1);

    declare_credential(&ws, "https://storage.googleapis.com");
    declare(&ws, &format!(r#"{args}, credentials = ["//auth:gcs"]"#));
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("the credential covers storage.googleapis.com, not 127.0.0.1:"),
        "{msg}"
    );
    assert_eq!(seen.try_iter().count(), 0);
    Ok(())
}

/// The setup that `docs/plugins/gcp.md` shows. While the gcloud login is
/// expired, the error quotes gcloud. After a new login, the token that gcloud
/// prints is sent with the download.
#[tokio::test]
async fn gcs_object_is_fetched_with_the_token_of_gcloud() -> anyhow::Result<()> {
    let (endpoint, seen) = store(b"private".to_vec());
    let ws = Workspace::new();
    let signed_in = ws.dir.path().join("signed-in");
    ws.write_file(
        "tools/gcloud.sh",
        &format!(
            r#"#!/bin/sh
if [ "$*" != 'config config-helper --format=json --min-expiry=15m' ]; then
    echo "unexpected argv: $*" >&2; exit 3
fi
if [ ! -e '{}' ]; then echo 'Reauthentication failed.' >&2; exit 1; fi
printf '{{"credential":{{"access_token":"{TOKEN}","token_expiry":"2099-01-01T00:00:00Z"}}}}'
"#,
            signed_in.display()
        ),
    );
    ws.write_build_file(
        "tools",
        r#"target(name = "gcloud", driver = "bash", out = "gcloud",
       deps = {"s": "//@heph/fs:file@f=tools/gcloud.sh"},
       run = "cp $SRC_S $OUT && chmod +x $OUT")"#,
    );
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "gcs", driver = "auth.credential",
       sources = [heph.gcp.access_token(tools = "//tools:gcloud")],
       present = heph.gcp.gcs_auth(endpoint = "{endpoint}"))"#
        ),
    );
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", cache = False, credentials = ["//auth:gcs"]"#),
    );
    let msg = failure(&ws).await?;
    assert!(
        msg.contains(
            "credential //auth:gcs via exec(gcloud from //tools:gcloud): `gcloud` exited with \
             code 1: Reauthentication failed."
        ),
        "{msg}"
    );
    assert_eq!(seen.try_iter().count(), 0);

    std::fs::write(&signed_in, "")?;
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    assert_eq!(seen.try_iter().count(), 1);
    Ok(())
}

/// heph keeps an object stored with `Content-Encoding: gzip` as it is stored.
/// If heph unpacked it, the bytes would not match the object's checksum.
#[tokio::test]
async fn gcs_object_stored_gzipped_is_not_unpacked() -> anyhow::Result<()> {
    // This is not valid gzip data, so a client that unpacks it fails.
    let body = b"\x1f\x8bstored".to_vec();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let sent = body.clone();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            read_head(&mut sock);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nConnection: \
                 close\r\n\r\n",
                sent.len()
            );
            drop(sock.write_all(&[head.into_bytes(), sent.clone()].concat()));
        }
    });
    let ws = Workspace::new();
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", sha256 = "{}""#, sha256(&body)),
    );
    ws.run("//dl:f").await?;
    Ok(())
}

#[tokio::test]
async fn gcs_object_with_a_wrong_sha256_fails() -> anyhow::Result<()> {
    let (endpoint, _seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    let (want, got) = (sha256(b"another"), sha256(b"private"));
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", sha256 = "{want}", credentials = ["//auth:gcs"]"#),
    );
    let msg = failure(&ws).await?;
    assert!(msg.contains(&want) && msg.contains(&got), "{msg}");
    Ok(())
}

#[tokio::test]
async fn gcs_object_is_extracted() -> anyhow::Result<()> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(6);
    header.set_mode(0o644);
    tar.append_data(&mut header, "tool-1.0/README", &b"readme"[..])?;
    let tar = tar.into_inner()?;
    let sha256 = sha256(&tar);
    let (endpoint, _seen) = store(tar);
    let ws = workspace(&endpoint);
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", sha256 = "{sha256}", credentials = ["//auth:gcs"],
       extract = True, format = "tar", strip_components = 1"#
        ),
    );
    let result = ws.run("//dl:f").await?;
    assert_eq!(
        crate::common::artifact_paths(&result),
        [std::path::Path::new("dl/f/README")]
    );
    assert_eq!(artifact_string(&result), "readme");
    Ok(())
}

/// Without this, a cached object would still need a login.
#[tokio::test]
async fn gcs_object_warm_hit_sends_no_request_and_runs_no_source() -> anyhow::Result<()> {
    let (endpoint, seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", sha256 = "{}", credentials = ["//auth:gcs"]"#,
            sha256(b"private")
        ),
    );
    let cold = run_drain_hashin(&ws.reopen()?, "//dl:f").await;
    assert_eq!(cold.0, "private");
    assert_eq!((seen.try_iter().count(), source_runs(&ws)), (1, 1));

    let warm = run_drain_hashin(&ws.reopen()?, "//dl:f").await;
    assert_eq!(warm, cold);
    assert_eq!((seen.try_iter().count(), source_runs(&ws)), (0, 1));
    Ok(())
}

/// The key holds neither the identity nor the hosts that the credential covers.
/// So everyone shares one cache entry for a pinned object.
#[tokio::test]
async fn adding_credentials_moves_no_key() -> anyhow::Result<()> {
    let (endpoint, seen) = store(Vec::new());
    let ws = workspace(&endpoint);
    let args = format!(r#"endpoint = "{endpoint}", sha256 = "{}""#, sha256(b""));
    let anonymous = key(&ws, &args).await?;
    for covered in [endpoint.as_str(), "https://gcs.acme.dev"] {
        declare_credential(&ws, covered);
        let with = key(&ws, &format!(r#"{args}, credentials = ["//auth:gcs"]"#)).await?;
        assert_eq!(anonymous, with, "gcs_auth({covered})");
    }
    assert_eq!((seen.try_iter().count(), source_runs(&ws)), (0, 0));
    Ok(())
}

/// The key holds everything that selects the content.
#[tokio::test]
async fn endpoint_and_generation_move_the_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let mut keys = BTreeSet::new();
    for args in [
        "",
        "generation = 17",
        "generation = 18",
        r#"endpoint = "https://gcs.acme.dev""#,
        r#"endpoint = "https://gcs.acme.dev/mirror""#,
    ] {
        assert!(keys.insert(key(&ws, args).await?), "{args:?} moved no key");
    }
    // A number and its digits are the same generation.
    assert!(!keys.insert(key(&ws, r#"generation = "17""#).await?));
    Ok(())
}

/// A generation selects the bytes but does not check them. So an unpinned
/// private object still gives both warnings.
#[tokio::test]
async fn a_generation_does_not_silence_the_unpinned_warning() -> anyhow::Result<()> {
    let (endpoint, _seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", generation = 17, credentials = ["//auth:gcs"]"#),
    );
    let (res, text) = crate::cache_credential::capture_warnings(ws.run("//dl:f")).await;
    assert_eq!(artifact_string(&*res?), "private");
    for warning in [
        "fetched with credentials and no `sha256`",
        "without checksum verification",
    ] {
        assert!(text.contains(warning), "no {warning:?} in: {text}");
    }
    Ok(())
}
