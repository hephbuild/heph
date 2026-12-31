//! `heph.azure.blob` against a loopback server that wants a bearer token. These
//! tests cover the requests and the cache keys. The unit tests of
//! `plugin-azure` cover the URLs.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{Workspace, artifact_string, run_drain_hashin};
use anyhow::Context as _;
use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::sync::mpsc::Receiver;

const TOKEN: &str = "eyJ0.azure-e2e-token";

/// One request: its path and query, its `Accept-Encoding`, and its
/// `x-ms-version`.
type Seen = (String, String, String);

/// Serve `body` for every GET that carries [`TOKEN`] and an `x-ms-version`, and
/// refuse any other as Azure does. Returns the server's address, and what each
/// request asked for.
fn store(body: Vec<u8>) -> (String, Receiver<Seen>) {
    let (tx, seen) = std::sync::mpsc::channel();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let endpoint = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && matches!(sock.read(&mut byte), Ok(1)) {
                head.extend(byte);
            }
            let head = String::from_utf8_lossy(&head);
            let header = |name: &str| {
                head.lines()
                    .filter_map(|l| l.split_once(':'))
                    .find(|(k, _)| k.eq_ignore_ascii_case(name))
                    .map_or_else(String::new, |(_, v)| v.trim().to_string())
            };
            let target = head.split(' ').nth(1).unwrap_or_default().to_string();
            let version = header("x-ms-version");
            drop(tx.send((target, header("accept-encoding"), version.clone())));
            let authorized = header("authorization") == format!("Bearer {TOKEN}");
            let (status, body) = if authorized && !version.is_empty() {
                ("200 OK", body.clone())
            } else {
                let xml = b"<Error><Code>NoAuthenticationInformation</Code></Error>".to_vec();
                ("401 Unauthorized", xml)
            };
            let len = body.len();
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
            drop(sock.write_all(&[head.into_bytes(), body].concat()));
        }
    });
    (endpoint, seen)
}

/// A workspace whose `//auth:blob` covers `endpoint`, with a token from a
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
    declare_credential(&ws, &format!(r#""acmetools", endpoint = "{endpoint}""#));
    ws
}

/// Declare `//auth:blob`, presented by `blob_auth` with these arguments.
fn declare_credential(ws: &Workspace, args: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "blob", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{}"], fields = {{"token": "token"}})],
       present = heph.azure.blob_auth({args}))"#,
            ws.dir.path().join("token.sh").display()
        ),
    );
}

/// How many times the credential's source ran.
fn source_runs(ws: &Workspace) -> usize {
    std::fs::read_to_string(ws.dir.path().join("runs")).map_or(0, |s| s.lines().count())
}

/// Declare `//dl:f`, the blob `a b+c` of the container `assets`, with these
/// arguments.
fn declare(ws: &Workspace, args: &str) {
    ws.write_build_file(
        "dl",
        &format!(
            r#"heph.azure.blob(name = "f",
       uri = "az://assets@acmetools.blob.core.windows.net/a b+c", {args})"#
        ),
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

/// `blob_auth` names the presenter of a plugin that it cannot link. Without
/// this test, a change to `heph.http_fetch.bearer` could break it unseen.
#[test]
fn blob_auth_is_the_bearer_presentation() -> anyhow::Result<()> {
    use hcore::htvalue::Value;
    use hplugin::credential::declare::testing::{call_with, canonical};
    let def = |defs: Vec<hplugin::function::PluginFnDef>, name: &str| {
        defs.into_iter()
            .find(|d| d.name == name)
            .with_context(|| format!("no function {name}"))
    };
    let bearer = def(
        heph::pluginhttp::bearer::functions(heph::pluginhttp::DRIVER_NAME),
        "bearer",
    )?;
    let blob_auth = def(hplugin_azure::functions::functions("azure"), "blob_auth")?;
    assert_eq!(
        blob_auth.signature.returns.render(),
        bearer.signature.returns.render()
    );
    let s = |v: &str| Value::String(v.to_string());
    for (endpoint, host) in [
        (None, "acmetools.blob.core.windows.net"),
        (Some("https://blobs.acme.dev:8443/x"), "blobs.acme.dev:8443"),
        (Some("http://[::1]:10000"), "[::1]:10000"),
    ] {
        let args: Vec<_> = endpoint.map(|e| ("endpoint", s(e))).into_iter().collect();
        assert_eq!(
            canonical(&call_with(&blob_auth, vec![s("acmetools")], &args)?),
            canonical(&call_with(&bearer, vec![Value::List(vec![s(host)])], &[])?),
        );
    }
    Ok(())
}

/// The request carries the token, the version and `x-ms-version`. The server
/// refuses a request without the credential, which has an `x-ms-version` too. A
/// credential for another server is never sent.
#[tokio::test]
async fn azure_blob_is_fetched_with_the_bearer_token() -> anyhow::Result<()> {
    let (endpoint, seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    let args = format!(
        r#"endpoint = "{endpoint}", version_id = "2024-05-01T10:20:30.1234567Z", cache = False"#
    );
    let asked = || {
        (
            "/assets/a%20b%2Bc?versionid=2024-05-01T10%3A20%3A30.1234567Z".to_string(),
            "identity".to_string(),
            "2023-11-03".to_string(),
        )
    };

    declare(&ws, &format!(r#"{args}, credentials = ["//auth:blob"]"#));
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    assert_eq!(seen.try_iter().collect::<Vec<_>>(), [asked()]);

    declare(&ws, &args);
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("HTTP 401 NoAuthenticationInformation")
            && msg.contains("names no `credentials`"),
        "{msg}"
    );
    assert_eq!(seen.try_iter().collect::<Vec<_>>(), [asked()]);

    declare_credential(&ws, r#""acmetools""#);
    declare(&ws, &format!(r#"{args}, credentials = ["//auth:blob"]"#));
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("the credential covers acmetools.blob.core.windows.net, not 127.0.0.1:"),
        "{msg}"
    );
    assert_eq!(seen.try_iter().count(), 0);
    Ok(())
}

#[tokio::test]
async fn azure_blob_with_a_wrong_sha256_fails() -> anyhow::Result<()> {
    let (endpoint, _seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    let (want, got) = (sha256(b"another"), sha256(b"private"));
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", sha256 = "{want}", credentials = ["//auth:blob"]"#),
    );
    let msg = failure(&ws).await?;
    assert!(msg.contains(&want) && msg.contains(&got), "{msg}");
    Ok(())
}

#[tokio::test]
async fn azure_blob_is_extracted() -> anyhow::Result<()> {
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
            r#"endpoint = "{endpoint}", sha256 = "{sha256}", credentials = ["//auth:blob"],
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

/// Without this, a cached blob would still need a login.
#[tokio::test]
async fn azure_blob_warm_hit_sends_no_request_and_runs_no_source() -> anyhow::Result<()> {
    let (endpoint, seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", sha256 = "{}", credentials = ["//auth:blob"]"#,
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
/// So everyone shares one cache entry for a pinned blob.
#[tokio::test]
async fn adding_credentials_moves_no_key() -> anyhow::Result<()> {
    let (endpoint, seen) = store(Vec::new());
    let ws = workspace(&endpoint);
    let args = format!(r#"endpoint = "{endpoint}", sha256 = "{}""#, sha256(b""));
    let anonymous = key(&ws, &args).await?;
    for covered in [
        format!(r#""acmetools", endpoint = "{endpoint}""#),
        r#""otheraccount""#.to_string(),
    ] {
        declare_credential(&ws, &covered);
        let with = key(&ws, &format!(r#"{args}, credentials = ["//auth:blob"]"#)).await?;
        assert_eq!(anonymous, with, "blob_auth({covered})");
    }
    assert_eq!((seen.try_iter().count(), source_runs(&ws)), (0, 0));
    Ok(())
}

/// The key holds everything that selects the content.
#[tokio::test]
async fn endpoint_and_version_move_the_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let mut keys = BTreeSet::new();
    for args in [
        "",
        r#"version_id = "2024-05-01T10:20:30.1234567Z""#,
        r#"version_id = "2024-05-01T10:20:30.1234568Z""#,
        r#"endpoint = "https://acmetools.blob.core.chinacloudapi.cn""#,
        r#"endpoint = "https://blobs.acme.dev/acmetools""#,
    ] {
        assert!(keys.insert(key(&ws, args).await?), "{args:?} moved no key");
    }
    Ok(())
}

/// A version selects the bytes but does not check them. So an unpinned private
/// blob still gives both warnings.
#[tokio::test]
async fn a_version_does_not_silence_the_unpinned_warning_of_a_blob() -> anyhow::Result<()> {
    let (endpoint, _seen) = store(b"private".to_vec());
    let ws = workspace(&endpoint);
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", version_id = "2024-05-01T10:20:30.1234567Z",
       credentials = ["//auth:blob"]"#
        ),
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
