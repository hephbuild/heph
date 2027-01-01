//! `heph.aws.s3_object` against a loopback store that checks each signature as
//! S3 does. These tests cover the requests heph sends and what moves the cache
//! key. The unit tests of `plugin-aws` cover the URL that the arguments give.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

#[path = "../../../plugin-aws/src/s3_verifier.rs"]
mod verifier;

use crate::common::{Workspace, artifact_string, run_drain_hashin};
use anyhow::Context as _;
use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};
use std::sync::mpsc::Receiver;

/// The example keys of AWS's documentation.
const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";

/// It holds `/`, `+` and `=`, as a base64 session token can.
const TOKEN: &str = "IQoJb3JpZ2luX2VjEXAMPLE/token+==";

/// Serves `body` for every GET signed with the example keys for `region`, and
/// refuses any other. Returns the store's `host:port`, and the path and query
/// of each request.
fn store(body: Vec<u8>, region: &'static str) -> (String, Receiver<String>) {
    store_of(body, region, None)
}

/// [`store`] with an optional session token. It refuses a request whose token is
/// not `token`.
fn store_of(
    body: Vec<u8>,
    region: &'static str,
    token: Option<&'static str>,
) -> (String, Receiver<String>) {
    let (tx, seen) = std::sync::mpsc::channel();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let host = listener.local_addr().expect("addr").to_string();
    std::thread::spawn(move || {
        while let Ok((mut sock, _)) = listener.accept() {
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && matches!(sock.read(&mut byte), Ok(1)) {
                head.extend(byte);
            }
            let head = String::from_utf8_lossy(&head);
            let target = head.split(' ').nth(1).unwrap_or_default().to_string();
            drop(tx.send(target));
            let sent_token = head
                .lines()
                .filter_map(|l| l.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("x-amz-security-token"))
                .map(|(_, value)| value.trim());
            let refused = match verifier::verify(&head, KEY_ID, SECRET, region) {
                Ok(()) if sent_token == token => None,
                Ok(()) => Some("InvalidAccessKeyId"),
                Err(why) if why == "not signed" => Some("AccessDenied"),
                Err(_) => Some("SignatureDoesNotMatch"),
            };
            let (status, body) = match refused {
                None => ("200 OK", body.clone()),
                Some(code) => {
                    let xml = format!("<Error><Code>{code}</Code></Error>");
                    ("403 Forbidden", xml.into_bytes())
                }
            };
            let len = body.len();
            let head =
                format!("HTTP/1.1 {status}\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n");
            drop(sock.write_all(&[head.into_bytes(), body].concat()));
        }
    });
    (host, seen)
}

/// A workspace whose `//auth:s3` signs for `endpoint` in `region`. Its keys come
/// from a command that adds a line to `runs` each time.
fn workspace(endpoint: &str, region: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_file(
        "keys.sh",
        &format!(
            "echo x >> '{}'\n\
             printf '{{\"id\":\"{KEY_ID}\",\"secret\":\"{SECRET}\",\"token\":\"{TOKEN}\"}}'\n",
            ws.dir.path().join("runs").display()
        ),
    );
    declare_credential(&ws, endpoint, region, "");
    ws
}

/// Declares `//auth:s3`. `more_fields` follows the two fields of the key pair.
fn declare_credential(ws: &Workspace, endpoint: &str, region: &str, more_fields: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "s3", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{}"],
           fields = {{"access_key_id": "id", "secret_access_key": "secret"{more_fields}}})],
       present = heph.aws.s3_auth(endpoint = "{endpoint}", region = "{region}"))"#,
            ws.dir.path().join("keys.sh").display()
        ),
    );
}

/// How many times the credential's source ran.
fn source_runs(ws: &Workspace) -> usize {
    std::fs::read_to_string(ws.dir.path().join("runs")).map_or(0, |s| s.lines().count())
}

fn declare(ws: &Workspace, args: &str) {
    ws.write_build_file(
        "dl",
        &format!(r#"heph.aws.s3_object(name = "f", uri = "s3://assets/tool", {args})"#),
    );
}

fn sha256(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// The error of `//dl:f`, which must fail.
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

/// The cache key of `//dl:f` declared with `args`. It does not run the target.
async fn key(ws: &Workspace, args: &str) -> anyhow::Result<String> {
    declare(ws, args);
    let engine = ws.reopen()?;
    let addr = heph::htaddr::parse_addr("//dl:f")?;
    let meta = engine.clone().meta(engine.new_state(), &addr).await;
    Ok(meta.with_context(|| format!("key with {args}"))?.hashin)
}

/// A signed request names the version and is served. The store refuses the same
/// request without the credential, or signed for another region.
#[tokio::test]
async fn s3_object_is_fetched_with_a_signature() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    let args = format!(r#"endpoint = "{endpoint}", version_id = "v/1", cache = False"#);

    declare(&ws, &format!(r#"{args}, credentials = ["//auth:s3"]"#));
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    assert_eq!(seen.try_recv()?, "/assets/tool?versionId=v%2F1");

    declare(&ws, &args);
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("HTTP 403 AccessDenied") && msg.contains("names no `credentials`"),
        "{msg}"
    );

    let ws = workspace(&endpoint, "eu-west-1");
    declare(&ws, &format!(r#"{args}, credentials = ["//auth:s3"]"#));
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("HTTP 403 SignatureDoesNotMatch") && msg.contains("//auth:s3"),
        "{msg}"
    );
    Ok(())
}

/// A login gives temporary keys. With those, the store refuses a signed request
/// that has no session token.
#[tokio::test]
async fn s3_object_is_fetched_with_a_session_token() -> anyhow::Result<()> {
    let (host, _seen) = store_of(b"private".to_vec(), "us-east-1", Some(TOKEN));
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", credentials = ["//auth:s3"], cache = False"#),
    );
    let msg = failure(&ws).await?;
    assert!(msg.contains("HTTP 403 InvalidAccessKeyId"), "{msg}");

    declare_credential(&ws, &endpoint, "us-east-1", r#", "session_token": "token""#);
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    Ok(())
}

/// Each request of the parallel downloads gets a valid signature of its own. The
/// credential's source runs once for all of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parallel_downloads_share_one_credential() -> anyhow::Result<()> {
    const OBJECTS: usize = 32;
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    let objects: String = (0..OBJECTS)
        .map(|i| {
            format!(
                r#"heph.aws.s3_object(name = "f{i}", uri = "s3://assets/f{i}", endpoint = "{endpoint}",
       credentials = ["//auth:s3"], cache = False)
"#
            )
        })
        .collect();
    ws.write_build_file("dl", &objects);

    let engine = ws.reopen()?;
    let rs = engine.new_state();
    let addrs = (0..OBJECTS)
        .map(|i| heph::htaddr::parse_addr(&format!("//dl:f{i}")))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let opts = heph::engine::ResultOptions::default();
    let results = futures::future::try_join_all(addrs.iter().map(|addr| {
        engine
            .clone()
            .result_addr(rs.clone(), addr, heph::engine::OutputMatcher::All, &opts)
    }))
    .await?;

    for result in &results {
        assert_eq!(artifact_string(result), "private");
    }
    // One request for each object: heph sends none a second time.
    let mut sent: Vec<String> = seen.try_iter().collect();
    sent.sort();
    let mut want: Vec<String> = (0..OBJECTS).map(|i| format!("/assets/f{i}")).collect();
    want.sort();
    assert_eq!(sent, want);
    assert_eq!(source_runs(&ws), 1);
    Ok(())
}

#[tokio::test]
async fn s3_object_with_a_wrong_sha256_fails() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    let (want, got) = (sha256(b"another"), sha256(b"private"));
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", sha256 = "{want}", credentials = ["//auth:s3"]"#),
    );
    let msg = failure(&ws).await?;
    assert!(msg.contains(&want) && msg.contains(&got), "{msg}");
    assert_eq!(seen.try_recv()?, "/assets/tool");
    Ok(())
}

#[tokio::test]
async fn s3_object_is_extracted() -> anyhow::Result<()> {
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(6);
    header.set_mode(0o644);
    tar.append_data(&mut header, "tool-1.0/README", &b"readme"[..])?;
    let tar = tar.into_inner()?;
    let sha256 = sha256(&tar);
    let (host, _seen) = store(tar, "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", sha256 = "{sha256}", credentials = ["//auth:s3"],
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

#[tokio::test]
async fn s3_object_warm_hit_sends_no_request_and_runs_no_source() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    declare(
        &ws,
        &format!(
            r#"endpoint = "{endpoint}", sha256 = "{}", credentials = ["//auth:s3"]"#,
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

/// The store is under a path and signs for a region name of its own. The key must
/// arrive with the same encoding that the signature covers.
#[tokio::test]
async fn s3_object_from_a_compatible_store() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "local-1");
    let endpoint = format!("http://{host}/storage/s3");
    let ws = workspace(&endpoint, "local-1");
    ws.write_build_file(
        "dl",
        &format!(
            r#"heph.aws.s3_object(name = "f", uri = "s3://assets/v1//a b+c%é", endpoint = "{endpoint}",
       credentials = ["//auth:s3"], cache = False)"#
        ),
    );
    assert_eq!(artifact_string(&*ws.run("//dl:f").await?), "private");
    assert_eq!(
        seen.try_recv()?,
        "/storage/s3/assets/v1//a%20b%2Bc%25%C3%A9"
    );
    Ok(())
}

/// The identity that fetches is in no cache key, so everyone shares one entry for
/// a pinned object. The credential's `region` and `endpoint` are in no key
/// either, because the object's URL selects the content.
#[tokio::test]
async fn adding_credentials_moves_no_key() -> anyhow::Result<()> {
    let (host, seen) = store(Vec::new(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    let args = format!(r#"endpoint = "{endpoint}", sha256 = "{}""#, sha256(b""));
    let anonymous = key(&ws, &args).await?;
    for (server, region) in [
        (endpoint.as_str(), "us-east-1"),
        (endpoint.as_str(), "eu-west-1"),
        ("https://objects.acme.dev", "us-east-1"),
    ] {
        declare_credential(&ws, server, region, "");
        let signed = key(&ws, &format!(r#"{args}, credentials = ["//auth:s3"]"#)).await?;
        assert_eq!(anonymous, signed, "s3_auth({server}, {region})");
    }
    assert_eq!((seen.try_iter().count(), source_runs(&ws)), (0, 0));
    Ok(())
}

/// These arguments select the content. Without them in the key, one object would
/// be served in place of another.
#[tokio::test]
async fn region_endpoint_and_version_move_the_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let declarations = [
        r#"region = "eu-west-1""#,
        r#"region = "us-west-2""#,
        r#"endpoint = "https://objects.acme.dev""#,
        r#"endpoint = "https://objects.acme.dev/s3""#,
        r#"region = "eu-west-1", version_id = "v1""#,
        r#"region = "eu-west-1", version_id = "v2""#,
    ];
    let mut keys = BTreeSet::new();
    for args in declarations {
        assert!(
            keys.insert(key(&ws, args).await?),
            "{args} has the key of another object"
        );
    }
    Ok(())
}

/// The user reads why the credential does not sign for the URL. The advice about
/// a credential for another tool would be wrong here. The query may hold a
/// secret, so no message quotes it.
#[tokio::test]
async fn a_credential_for_another_store_is_refused_before_any_request() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let ws = workspace("https://objects.acme.dev", "us-east-1");
    ws.write_build_file(
        "dl",
        &format!(
            r#"target(name = "f", driver = "http_fetch", url = "http://{host}/assets/tool?sig=s1gn3d",
       credentials = ["//auth:s3"], cache = False)"#
        ),
    );
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("credential //auth:s3")
            && msg.contains("the credential signs for https://objects.acme.dev"),
        "{msg}"
    );
    assert!(
        !msg.contains("another tool") && !msg.contains("s1gn3d") && !msg.contains(SECRET),
        "{msg}"
    );
    assert!(seen.try_recv().is_err(), "a request was sent");
    Ok(())
}

/// Signing needs a key pair, and an OIDC source yields only a token.
#[tokio::test]
async fn an_oidc_source_is_refused_before_any_request() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "s3", driver = "auth.credential",
       sources = [heph.auth.oidc("auth.generic", audience = "aud")],
       present = heph.aws.s3_auth(endpoint = "{endpoint}"))"#
        ),
    );
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", credentials = ["//auth:s3"], cache = False"#),
    );
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("//auth:s3") && msg.contains("access_key_id"),
        "{msg}"
    );
    assert!(seen.try_recv().is_err(), "a request was sent");
    Ok(())
}

/// The credential is for this store, but a header cannot hold its key ID. So the
/// message gives that reason. The advice about a credential for another tool
/// would be wrong here.
#[tokio::test]
async fn a_key_id_that_no_header_can_hold_is_refused_with_the_reason() -> anyhow::Result<()> {
    let (host, seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    ws.write_file(
        "keys.sh",
        &format!("printf '{{\"id\":\"AKIA BLANK\",\"secret\":\"{SECRET}\"}}'\n"),
    );
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", credentials = ["//auth:s3"], cache = False"#),
    );
    let msg = failure(&ws).await?;
    assert!(
        msg.contains("credential //auth:s3")
            && msg.contains("the credential's access key id cannot be sent in a header"),
        "{msg}"
    );
    assert!(
        !msg.contains("another tool") && !msg.contains("AKIA") && !msg.contains(SECRET),
        "{msg}"
    );
    assert!(seen.try_recv().is_err(), "a request was sent");
    Ok(())
}

/// `version_id` says which bytes to ask for and checks none of them, so it does
/// not pin the object.
#[tokio::test]
async fn a_version_does_not_silence_the_unpinned_warning() -> anyhow::Result<()> {
    let (host, _seen) = store(b"private".to_vec(), "us-east-1");
    let endpoint = format!("http://{host}");
    let ws = workspace(&endpoint, "us-east-1");
    declare(
        &ws,
        &format!(r#"endpoint = "{endpoint}", version_id = "v1", credentials = ["//auth:s3"]"#),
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
