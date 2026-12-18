use super::fake_s3::{BUCKET, FakeS3};
use super::*;
use cache_objstore::object_store::{CredentialProvider, RetryConfig};
use cache_objstore::{REQUEST_TIMEOUT, auth_classifying, is_auth_chain, no_transient_source};
use hplugin::cache_backend::{BackendFailure, CacheBackend, FailureKind};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Env pairs, spelled the way a shell would.
fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    vars.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

/// An uncredentialed `s3://some-bucket/prefix` cache, read from `vars`.
fn request(vars: &[(&str, &str)]) -> OpenRequest {
    OpenRequest {
        uri: "s3://some-bucket/prefix".to_owned(),
        concurrency: 10,
        env: env(vars),
        ..OpenRequest::default()
    }
}

/// A cache's options, as `.hephconfig`'s `endpoint`/`region` hand them over.
fn opts(endpoint: Option<&str>, region: Option<&str>) -> BTreeMap<String, String> {
    [(ENDPOINT, endpoint), (REGION, region)]
        .into_iter()
        .filter_map(|(k, v)| Some((k.to_owned(), v?.to_owned())))
        .collect()
}

/// The store's `Debug`, which every layer down to the credential derives.
///
/// Never embedded in an assertion message: the store holds whatever
/// credential it was built with. `AwsCredential`'s `Debug` redacts the
/// secret but not the key id, and these tests only ever hand it fake ones;
/// keep the practice regardless — it costs nothing.
fn store_debug(req: &OpenRequest) -> String {
    let backend = build(req, None).expect("backend");
    format!("{:?}", backend.store())
}

fn is_auth(e: &anyhow::Error) -> bool {
    BackendFailure::kind_of(e) == FailureKind::Auth
}

// --- The declaration -------------------------------------------------------

#[test]
fn the_backend_declares_s3_and_aws_material() {
    let cache_backends = cache_backends();
    let [backend] = cache_backends.as_slice() else {
        panic!("one backend");
    };
    assert_eq!(backend.name(), "s3");
    let decl = backend.declaration();
    assert_eq!(decl.schemes, ["s3", "s3a"]);
    assert_eq!(decl.accepts, [crate::AWS_KIND]);
    assert_eq!(decl.env_namespace, "HEPH_S3_");
    assert_eq!(decl.kind_label, "s3");
}

/// The https hosts of S3 and R2 are claimed and written on `s3://`, R2's with
/// its account host as the `endpoint` (what the host's refusal names).
#[test]
fn its_https_hosts_rewrite_onto_s3() {
    let decl = S3Backend.declaration();
    // (host, path, rewrite, endpoint)
    let cases: &[(&str, &str, Option<&str>, Option<&str>)] = &[
        (
            "some-bucket.s3.us-east-1.amazonaws.com",
            "/prefix",
            Some("s3://some-bucket/prefix"),
            None,
        ),
        (
            "my.dotted.bucket.s3-eu-west-1.amazonaws.com",
            "/a/b",
            Some("s3://my.dotted.bucket/a/b"),
            None,
        ),
        (
            "s3.eu-west-1.amazonaws.com",
            "/bucket/prefix/",
            Some("s3://bucket/prefix"),
            None,
        ),
        ("bucket.s3.amazonaws.com", "", Some("s3://bucket"), None),
        // A bucket whose name starts with `s3` is still the virtual-hosted
        // bucket, not the path style's first segment.
        (
            "s3cache.s3.us-east-1.amazonaws.com",
            "/prefix/x",
            Some("s3://s3cache/prefix/x"),
            None,
        ),
        (
            "s3cache.s3-eu-west-1.amazonaws.com",
            "/x",
            Some("s3://s3cache/x"),
            None,
        ),
        (
            "s3-eu-west-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
            None,
        ),
        (
            "s3-external-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
            None,
        ),
        (
            "s3-fips.dualstack.us-east-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
            None,
        ),
        (
            "s3.dualstack.eu-west-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
            None,
        ),
        // A fully qualified host (trailing dot) is the same host.
        (
            "s3cache.s3.amazonaws.com.",
            "/x",
            Some("s3://s3cache/x"),
            None,
        ),
        // An S3 host with no bucket in the path: nothing to rewrite onto,
        // still claimed.
        ("s3.amazonaws.com", "/", None, None),
        (
            "acct.r2.cloudflarestorage.com",
            "/bucket/repo",
            Some("s3://bucket/repo"),
            Some("https://acct.r2.cloudflarestorage.com"),
        ),
    ];
    for (host, path, rewrite, endpoint) in cases {
        let claim = decl.claim_https(host, path).expect(host);
        assert_eq!(claim.scheme, "s3", "{host}");
        assert_eq!(claim.rewrite.as_deref(), *rewrite, "{host}{path}");
        assert_eq!(claim.options.get(ENDPOINT).map(String::as_str), *endpoint);
    }
    assert_eq!(decl.claim_https("notamazonaws.com", "/b"), None);
    assert_eq!(decl.claim_https("example.com", "/b"), None);
}

/// Every other `amazonaws.com` host is another AWS service, not S3: it is
/// not claimed, so it stays a plain HTTP cache.
#[test]
fn its_https_claim_leaves_other_aws_hosts_alone() {
    let decl = S3Backend.declaration();
    for host in [
        // API Gateway, regional and with an id starting `s3`.
        "abc123defg.execute-api.us-east-1.amazonaws.com",
        "s3x7k2abcd.execute-api.eu-west-1.amazonaws.com",
        "api.execute-api.amazonaws.com",
        // An application load balancer, one named like S3's legacy
        // dash-region host included.
        "my-alb-1234567890.us-east-1.elb.amazonaws.com",
        "internal-cache-1234567890.eu-west-1.elb.amazonaws.com",
        "s3-cache-1234567890.us-east-1.elb.amazonaws.com",
        "s3-fips-1234567890.us-east-1.elb.amazonaws.com",
        // A non-S3 regional service.
        "sqs.us-east-1.amazonaws.com",
        "amazonaws.com",
    ] {
        assert_eq!(decl.claim_https(host, "/bucket/k"), None, "{host}");
    }
}

/// An option outside `endpoint`/`region` is refused, naming it: dropped, it
/// would leave the cache configured otherwise than its config says.
#[test]
fn an_unknown_option_is_refused() {
    let mut req = request(&[]);
    req.options.insert("zone".to_owned(), "a".to_owned());
    let err = build(&req, None).err().expect("zone refused");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("`zone`") && msg.contains("`endpoint`, `region`"),
        "{msg}"
    );
}

// --- Scheme --------------------------------------------------------------

/// `s3a://` is the same store under Hadoop's spelling.
#[test]
fn s3a_builds_the_same_store() {
    let req = OpenRequest {
        uri: "s3a://some-bucket/prefix".to_owned(),
        options: opts(Some("https://example.invalid"), None),
        ..request(&[])
    };
    let backend = build(&req, None).expect("s3a backend");
    assert_eq!(backend.prefix().as_ref(), "prefix");
    assert!(format!("{:?}", backend.store()).contains("https://example.invalid/some-bucket"));
}

/// The host routes only `s3`/`s3a` here; anything else is a mistake upstream
/// and must not be built into a store pointed somewhere the config does not
/// say.
#[test]
fn a_uri_this_backend_does_not_serve_is_refused() {
    for uri in [
        "gs://some-bucket/prefix",
        "https://some-bucket.s3.us-east-1.amazonaws.com/prefix",
        "memory:///repo-a",
        "s3:///no-bucket",
    ] {
        let req = OpenRequest {
            uri: uri.to_owned(),
            ..request(&[])
        };
        let err = build(&req, None).err().expect("refused");
        assert!(format!("{err:#}").contains("s3://"), "{uri}: {err:#}");
    }
}

// --- Retry and endpoint wiring ---------------------------------------------

/// The S3 store carries heph's [`retry_config()`], not object_store's default
/// (10 retries / 180s), which defeats resuming a transfer via `Range`.
#[test]
fn s3_scheme_wires_retry_config_not_object_store_default() {
    let debug = store_debug(&request(&[]));
    let want = retry_config();
    assert!(
        debug.contains(&format!("max_retries: {}", want.max_retries)),
        "S3 store missing retry_config()'s max_retries wiring"
    );
    assert!(
        !debug.contains("max_retries: 10"),
        "S3 store still carries object_store's RetryConfig::default() (max_retries: 10)"
    );
}

/// A custom endpoint has to reach the built client, not just the builder:
/// object_store folds it into `S3Config::bucket_endpoint`, which is what every
/// request URL is built from.
#[test]
fn s3_endpoint_and_region_reach_the_built_store() {
    let debug = store_debug(&OpenRequest {
        options: opts(
            Some("https://accountid.r2.cloudflarestorage.com"),
            Some("auto"),
        ),
        ..request(&[])
    });
    assert!(
        debug.contains("https://accountid.r2.cloudflarestorage.com/some-bucket"),
        "custom endpoint never reached the S3 client's request URL"
    );
    assert!(
        !debug.contains("amazonaws.com"),
        "S3 client still points at AWS despite a configured endpoint"
    );
    assert!(
        debug.contains("auto"),
        "configured region never reached the S3 client"
    );
}

/// A plaintext endpoint (a local MinIO, a test double) is otherwise refused by
/// object_store's `allow_http` guard on the first request — writing `http://`
/// in the config is the opt-in, so nothing else has to be set.
#[test]
fn s3_http_endpoint_opts_into_plaintext() {
    let debug = store_debug(&OpenRequest {
        options: opts(Some("http://localhost:9000"), None),
        ..request(&[])
    });
    assert!(
        debug.contains("http://localhost:9000/some-bucket"),
        "plaintext endpoint never reached the S3 client's request URL"
    );
    assert!(
        debug.contains("allow_http: Parsed(true)"),
        "an http:// endpoint must lift object_store's plaintext block"
    );
}

/// An https endpoint must NOT lift the guard — the opt-in is scoped to the
/// scheme actually written, so a typo elsewhere can't silently downgrade a TLS
/// connection.
#[test]
fn s3_https_endpoint_leaves_plaintext_blocked() {
    let debug = store_debug(&OpenRequest {
        options: opts(Some("https://accountid.r2.cloudflarestorage.com"), None),
        ..request(&[])
    });
    assert!(
        !debug.contains("allow_http: Parsed(true)"),
        "an https:// endpoint must leave plaintext HTTP blocked"
    );
}

// --- The environment namespaces ------------------------------------------

/// The whole point of the namespace: one `HEPH_S3_*` variable takes the
/// environment, it does not merge into it. Merging per-key is what leaks a
/// stale `AWS_SESSION_TOKEN` into a static R2 key pair.
#[test]
fn one_scoped_var_replaces_the_whole_ambient_environment() {
    let split = SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[
            ("AWS_ACCESS_KEY_ID", "ambient"),
            ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
            ("AWS_SESSION_TOKEN", "ambient-token"),
            ("PATH", "/usr/bin"),
            ("HEPH_S3_ACCESS_KEY_ID", "scoped"),
        ]),
    )
    .expect("split");
    assert_eq!(
        split.scoped,
        env(&[("access_key_id", "scoped")]),
        "prefix must be stripped and the name lowercased"
    );
    assert!(
        split.ambient.is_empty(),
        "a scoped variable must drop the ambient environment, not merge with it"
    );
}

/// With nothing scoped, the ambient environment passes through untouched —
/// the behaviour every existing cache relies on.
#[test]
fn without_a_scoped_var_the_ambient_environment_passes_through() {
    let split = SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[("AWS_ACCESS_KEY_ID", "ambient"), ("PATH", "/usr/bin")]),
    )
    .expect("split");
    assert!(split.scoped.is_empty());
    assert_eq!(
        split.ambient,
        env(&[("AWS_ACCESS_KEY_ID", "ambient"), ("PATH", "/usr/bin")])
    );
}

/// `HEPH_S3_` is heph's own namespace, so a name the store does not know is a
/// typo, not an unrelated variable. Silently skipping it — the only option for
/// the ambient environment — would surface much later as a missing credential
/// with nothing pointing at the misspelling.
#[test]
fn an_unknown_scoped_setting_is_rejected_by_name() {
    let err = SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[("HEPH_S3_ACCES_KEY_ID", "typo")]),
    )
    .expect_err("an unknown scoped setting must not be ignored");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("HEPH_S3_ACCES_KEY_ID") && msg.contains("acces_key_id"),
        "{msg}"
    );
    // An Azure setting is not an S3 setting.
    SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[("HEPH_S3_ACCOUNT_NAME", "not-an-s3-setting")]),
    )
    .expect_err("an Azure setting in the S3 namespace");
    // And the backend refuses to open over one.
    let err = build(&request(&[("HEPH_S3_ACCES_KEY_ID", "typo")]), None)
        .err()
        .expect("a typo must fail the open");
    assert!(
        format!("{err:#}").contains("HEPH_S3_ACCES_KEY_ID"),
        "{err:#}"
    );
}

/// A bare `HEPH_S3_` with nothing after it names no setting at all.
#[test]
fn a_bare_prefix_is_rejected() {
    SchemeEnv::split::<AmazonS3ConfigKey>(&[S3_ENV_PREFIX], env(&[("HEPH_S3_", "x")]))
        .expect_err("a bare prefix");
}

/// Environment variable names are conventionally uppercase but nothing
/// enforces it; a lowercase spelling must not fall through to the ambient
/// side, where it would be silently ignored *and* leave the real credentials
/// in play.
#[test]
fn the_prefix_matches_case_insensitively() {
    let split = SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[("heph_s3_access_key_id", "scoped")]),
    )
    .expect("split");
    assert_eq!(split.scoped, env(&[("access_key_id", "scoped")]));
}

/// A short name cannot be indexed at the prefix length, and a multi-byte first
/// character cannot be sliced there at all.
#[test]
fn prefix_matching_survives_short_and_non_ascii_names() {
    let split = SchemeEnv::split::<AmazonS3ConfigKey>(
        &[S3_ENV_PREFIX],
        env(&[("H", "short"), ("ÉCOLE", "non-ascii")]),
    )
    .expect("split");
    assert!(split.scoped.is_empty());
    assert_eq!(split.ambient.len(), 2);
}

/// Order is precedence. heph's fixed transfer settings outrank the ambient
/// environment (an untargeted `TIMEOUT` must not chop a multi-GiB transfer),
/// and the scoped namespace outranks both — it is an explicit statement about
/// this cache.
#[test]
fn opts_rank_scoped_over_transfer_defaults_over_ambient() {
    let opts = SchemeEnv {
        ambient: Vec::new(),
        scoped: env(&[("timeout", "42s")]),
    }
    .opts("s3");
    let last = opts
        .iter()
        .rposition(|(k, _)| k == "timeout")
        .expect("timeout present");
    assert_eq!(
        opts.get(last).map(|(_, v)| v.as_str()),
        Some("42s"),
        "a scoped setting must have the last word"
    );

    let opts = SchemeEnv {
        ambient: env(&[("TIMEOUT", "1s")]),
        scoped: Vec::new(),
    }
    .opts("s3");
    assert_eq!(
        opts.last().map(|(_, v)| v.as_str()),
        Some(format!("{}s", REQUEST_TIMEOUT.as_secs()).as_str()),
        "heph's transfer timeout must outrank an ambient one"
    );
}

/// The reported bug, end to end: the shell holds real AWS credentials for the
/// rules being built, and the cache lives in R2. The store must sign with the
/// heph key — and must *not* carry the ambient session token, which would make
/// every request fail a signature it never issued.
#[test]
fn s3_scoped_env_replaces_ambient_aws_credentials() {
    let debug = store_debug(&request(&[
        ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
        ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
        ("AWS_SESSION_TOKEN", "ambient-session-token"),
        ("HEPH_S3_ACCESS_KEY_ID", "SCOPEDKEYID"),
        ("HEPH_S3_SECRET_ACCESS_KEY", "scoped-secret"),
    ]));
    assert!(
        debug.contains("SCOPEDKEYID"),
        "the HEPH_S3_ key id never reached the S3 client"
    );
    assert!(
        !debug.contains("AMBIENTKEYID"),
        "the ambient AWS key id must not survive a HEPH_S3_ override"
    );
    assert!(
        debug.contains("token: None"),
        "an ambient session token must not ride along with scoped static keys"
    );
}

/// Control for the above, and the release note's promise: with no `HEPH_S3_*`
/// set, the ambient `AWS_*` environment the host hands the backend is still
/// exactly what configures the store.
#[test]
fn s3_ambient_aws_credentials_still_configure_the_store() {
    let debug = store_debug(&request(&[
        ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
        ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
        ("AWS_SESSION_TOKEN", "ambient-session-token"),
    ]));
    assert!(debug.contains("AMBIENTKEYID"));
    assert!(
        debug.contains("token: Some"),
        "an ambient session token belongs to the ambient credential set"
    );
}

/// The endpoint is how an `s3://` URI reaches a non-AWS service, so it has to
/// be settable from the namespace too — a machine whose cache endpoint is not
/// the repo's business.
#[test]
fn s3_scoped_env_can_redirect_the_endpoint() {
    let debug = store_debug(&request(&[
        ("AWS_ENDPOINT_URL", "https://ambient.invalid"),
        ("HEPH_S3_ENDPOINT_URL", "https://scoped.invalid"),
        ("HEPH_S3_REGION", "auto"),
    ]));
    assert!(
        debug.contains("https://scoped.invalid/some-bucket"),
        "the scoped endpoint never reached the S3 client's request URL"
    );
    assert!(!debug.contains("ambient.invalid"));
    assert!(debug.contains("auto"));
}

/// The config file is the repo's own statement of where its cache lives, so it
/// outranks the environment — the scoped namespace included.
#[test]
fn config_endpoint_outranks_the_scoped_env() {
    let debug = store_debug(&OpenRequest {
        options: opts(Some("https://from-config.invalid"), None),
        ..request(&[("HEPH_S3_ENDPOINT_URL", "https://scoped.invalid")])
    });
    assert!(
        debug.contains("https://from-config.invalid/some-bucket"),
        "the config endpoint must outrank a scoped one"
    );
    assert!(!debug.contains("scoped.invalid"));
}

/// The per-cache namespace the host names in the request
/// (`HEPH_CACHE_<NAME>_`; core derives it from the cache's name).
fn with_cache_prefix(prefix: &str, vars: &[(&str, &str)]) -> OpenRequest {
    OpenRequest {
        cache_env_prefix: prefix.to_owned(),
        ..request(vars)
    }
}

/// The whole point of the per-cache namespace: two `s3://` caches in two
/// accounts, each signing with its own key, from one shell.
#[test]
fn each_cache_reads_its_own_namespace() {
    let shell = [
        ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
        ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
        ("HEPH_CACHE_R2_ACCESS_KEY_ID", "R2KEYID"),
        ("HEPH_CACHE_R2_SECRET_ACCESS_KEY", "r2-secret"),
        ("HEPH_CACHE_CORP_ACCESS_KEY_ID", "CORPKEYID"),
        ("HEPH_CACHE_CORP_SECRET_ACCESS_KEY", "corp-secret"),
    ];
    for (prefix, want, other) in [
        ("HEPH_CACHE_R2_", "R2KEYID", "CORPKEYID"),
        ("HEPH_CACHE_CORP_", "CORPKEYID", "R2KEYID"),
    ] {
        let debug = store_debug(&with_cache_prefix(prefix, &shell));
        assert!(
            debug.contains(want),
            "cache `{prefix}` did not read its own namespace"
        );
        assert!(
            !debug.contains(other),
            "cache `{prefix}` read another cache's key"
        );
        assert!(!debug.contains("AMBIENTKEYID"));
    }
}

/// Specificity decides, and only the winner applies: naming this cache beats
/// naming its kind, which beats the ambient environment. The loser does not
/// contribute leftovers — that is the same atomicity rule that keeps a session
/// token from riding along with a static key pair.
#[test]
fn the_most_specific_namespace_takes_the_store_alone() {
    let debug = store_debug(&with_cache_prefix(
        "HEPH_CACHE_R2_",
        &[
            ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
            ("AWS_SESSION_TOKEN", "ambient-session-token"),
            ("HEPH_S3_ACCESS_KEY_ID", "KINDKEYID"),
            ("HEPH_S3_SESSION_TOKEN", "kind-session-token"),
            ("HEPH_CACHE_R2_ACCESS_KEY_ID", "CACHEKEYID"),
            ("HEPH_CACHE_R2_SECRET_ACCESS_KEY", "cache-secret"),
        ],
    ));
    assert!(debug.contains("CACHEKEYID"));
    assert!(
        !debug.contains("KINDKEYID"),
        "the per-kind namespace must not outrank the cache's own"
    );
    assert!(!debug.contains("AMBIENTKEYID"));
    assert!(
        debug.contains("token: None"),
        "a session token from a namespace that lost must not survive"
    );
}

/// A cache that says nothing about itself still falls back through the same
/// ladder — the per-cache namespace is opt-in, not a wall.
#[test]
fn a_cache_without_its_own_namespace_falls_back_to_the_kind() {
    let debug = store_debug(&with_cache_prefix(
        "HEPH_CACHE_CORP_",
        &[
            ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
            ("HEPH_S3_ACCESS_KEY_ID", "KINDKEYID"),
            ("HEPH_S3_SECRET_ACCESS_KEY", "kind-secret"),
            ("HEPH_CACHE_R2_ACCESS_KEY_ID", "OTHERCACHEKEYID"),
        ],
    ));
    assert!(debug.contains("KINDKEYID"));
    assert!(!debug.contains("OTHERCACHEKEYID"));
    assert!(!debug.contains("AMBIENTKEYID"));
}

/// The namespace is heph's whichever prefix it arrived under, so a typo in the
/// per-cache one is caught the same way.
#[test]
fn an_unknown_setting_in_a_cache_namespace_is_rejected() {
    let req = with_cache_prefix("HEPH_CACHE_R2_", &[("HEPH_CACHE_R2_ACCES_KEY_ID", "typo")]);
    let err = build(&req, None)
        .err()
        .expect("a typo in the cache namespace must not be ignored");
    assert!(
        format!("{err:#}").contains("HEPH_CACHE_R2_ACCES_KEY_ID"),
        "{err:#}"
    );
}

/// No login command renews what object_store reads from the environment, so
/// an s3 cache never offers one.
#[tokio::test]
async fn an_s3_cache_has_no_remedy() {
    let opened = S3Backend
        .open(
            Arc::new(FixedCtx(None)),
            request(&[("AWS_REGION", "us-east-1")]),
        )
        .await
        .expect("open");
    assert_eq!(opened.remedy, None);
}

// --- Credential refusals --------------------------------------------------

/// Credential provider that always fails with `err`.
#[derive(Debug)]
struct FailingCredentials(fn() -> object_store::Error);

#[async_trait::async_trait]
impl CredentialProvider for FailingCredentials {
    type Credential = AwsCredential;
    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        Err((self.0)())
    }
}

/// An HTTP server on loopback that answers every request with `status` and
/// `body`, standing in for S3. Returns its base URL.
async fn canned_http_server(status: &'static str, body: &'static str) -> String {
    counting_http_server(status, body).await.0
}

/// [`canned_http_server`], plus how many requests it has answered.
async fn counting_http_server(
    status: &'static str,
    body: &'static str,
) -> (String, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let served = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&served);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let counter = Arc::clone(&counter);
            tokio::spawn(async move {
                // Read up to the end of the request head; no request here
                // carries a body.
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => head.extend_from_slice(buf.get(..n).unwrap_or_default()),
                    }
                }
                counter.fetch_add(1, Ordering::Relaxed);
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/xml\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _closed = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), served)
}

/// An S3 backend pointed at `endpoint` with static credentials, behind the
/// kit's auth classification and this backend's store-error classifier, as
/// [`build`] assembles it.
fn s3_backend(endpoint: &str, creds: Option<FailingCredentials>) -> ObjStoreBackend {
    s3_backend_retrying(endpoint, creds, 0)
}

/// [`s3_backend`], allowed `max_retries`.
fn s3_backend_retrying(
    endpoint: &str,
    creds: Option<FailingCredentials>,
    max_retries: usize,
) -> ObjStoreBackend {
    let mut builder = AmazonS3Builder::new()
        .with_bucket_name("bucket")
        .with_region("us-east-1")
        .with_endpoint(endpoint)
        .with_allow_http(true)
        .with_access_key_id("AKID")
        .with_secret_access_key("secret")
        .with_retry(RetryConfig {
            max_retries,
            ..Default::default()
        });
    if let Some(creds) = creds {
        let creds: Arc<dyn CredentialProvider<Credential = AwsCredential>> = Arc::new(creds);
        builder = builder.with_credentials(auth_classifying(&creds, no_transient_source));
    }
    assemble(
        Box::new(builder.build().expect("build S3 store")),
        ObjPath::from("repo"),
        16,
    )
}

/// An S3 error body with the given `<Code>`, as S3 sends it.
macro_rules! s3_error_body {
    ($code:literal) => {
        concat!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><Error><Code>",
            $code,
            "</Code><Message>The provided token has expired.</Message></Error>"
        )
    };
}

/// An expired `AWS_SESSION_TOKEN` is a **400** `ExpiredToken`, not a 401/403,
/// so it reaches us as an opaque store error. It must still be an auth
/// failure, through every op that has a response body to read.
#[tokio::test]
async fn an_expired_s3_session_token_is_an_auth_failure() {
    let endpoint = canned_http_server("400 Bad Request", s3_error_body!("ExpiredToken")).await;
    let backend = s3_backend(&endpoint, None);
    let e = backend.open_read("k").await.err().expect("400");
    assert!(is_auth(&e), "open_read: {e:#}");
    let e = backend.read_small("k").await.expect_err("400");
    assert!(is_auth(&e), "read_small: {e:#}");
    let e = backend.list_names("k").await.expect_err("400");
    assert!(is_auth(&e), "list: {e:#}");
}

/// Any other 400 from S3 is not a credential problem and stays on the
/// breaker's backoff.
#[tokio::test]
async fn another_s3_400_is_not_an_auth_failure() {
    let endpoint = canned_http_server("400 Bad Request", s3_error_body!("InvalidArgument")).await;
    let backend = s3_backend(&endpoint, None);
    let e = backend.open_read("k").await.err().expect("400");
    assert!(!is_auth(&e), "{e:#}");
}

/// S3's own 403 arrives typed and needs no body.
#[tokio::test]
async fn an_s3_403_is_an_auth_failure() {
    let endpoint = canned_http_server("403 Forbidden", s3_error_body!("InvalidAccessKeyId")).await;
    let backend = s3_backend(&endpoint, None);
    let e = backend.exists("k").await.expect_err("403");
    assert!(is_auth(&e), "{e:#}");
}

/// A refused S3 credential fetch (an STS web-identity exchange, the metadata
/// endpoint) is an auth failure.
#[tokio::test]
async fn a_refused_s3_credential_is_an_auth_failure() {
    let creds = FailingCredentials(|| object_store::Error::Generic {
        store: "S3",
        source: "Error performing AssumeRoleWithWebIdentity: 400 InvalidIdentityToken".into(),
    });
    // Never reached: the credential is fetched before the request is sent.
    let backend = s3_backend("http://127.0.0.1:9", Some(creds));
    let e = backend.exists("k").await.expect_err("credential fails");
    assert!(is_auth(&e), "{e:#}");
}

/// The `<Code>` match is exact, so near misses fall through to the backoff.
#[test]
fn s3_auth_code_matches_whole_codes_only() {
    let yes = |msg: &str| has_s3_auth_code(&std::io::Error::other(msg.to_owned()));
    assert!(yes(s3_error_body!("ExpiredToken")));
    assert!(yes(s3_error_body!("InvalidToken")));
    assert!(yes(s3_error_body!("TokenRefreshRequired")));
    assert!(!yes(s3_error_body!("ExpiredTokenX")));
    assert!(!yes(s3_error_body!("expiredtoken")));
    assert!(!yes(s3_error_body!("SlowDown")));
    assert!(!yes(
        "open remote object repo/ExpiredToken: 400 Bad Request"
    ));
    assert!(!yes("<Code>ExpiredToken"));
    assert!(!yes(""));
    // Only an S3 store's error is reinterpreted.
    let gcs = classify_store_error(object_store::Error::Generic {
        store: "GCS",
        source: s3_error_body!("ExpiredToken").into(),
    });
    assert!(!is_auth_chain(&anyhow::Error::new(gcs)));
    let s3 = classify_store_error(object_store::Error::Generic {
        store: "S3",
        source: s3_error_body!("ExpiredToken").into(),
    });
    assert!(is_auth_chain(&anyhow::Error::new(s3)));
}

/// A refused credential is asked once: retrying cannot change the answer. The
/// retry budget is left open (3) so a retry would show, and a 503 proves the
/// server counts the retries it is sent.
#[tokio::test]
async fn an_auth_refusal_is_sent_once() {
    for (status, body) in [
        ("400 Bad Request", s3_error_body!("ExpiredToken")),
        ("401 Unauthorized", s3_error_body!("InvalidToken")),
        ("403 Forbidden", s3_error_body!("InvalidAccessKeyId")),
    ] {
        let (endpoint, served) = counting_http_server(status, body).await;
        let e = s3_backend_retrying(&endpoint, None, 3)
            .open_read("k")
            .await
            .err()
            .expect("refused");
        assert!(is_auth(&e), "S3 {status}: {e:#}");
        assert_eq!(served.load(Ordering::Relaxed), 1, "S3 {status} retried");
    }

    let (endpoint, served) = counting_http_server("503 Service Unavailable", "").await;
    let _unavailable = s3_backend_retrying(&endpoint, None, 3).open_read("k").await;
    assert_eq!(served.load(Ordering::Relaxed), 4, "a 503 is retried");
}

// --- The cache credential, through the context -----------------------------

/// A context answering with fixed material, or, with none, failing as a cache
/// that names no credential does.
struct FixedCtx(Option<Material>);

#[async_trait::async_trait]
impl BackendContext for FixedCtx {
    async fn material(&self) -> anyhow::Result<Material> {
        self.0
            .clone()
            .ok_or_else(|| anyhow::anyhow!("this cache names no credential"))
    }
}

fn material(fields: &[(&str, &str)]) -> hplugin::credential::Material {
    hplugin::credential::Material {
        fields: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        ..Default::default()
    }
}

fn aws_material(key_id: &str) -> Arc<dyn BackendContext> {
    Arc::new(FixedCtx(Some(material(&[
        ("access_key_id", key_id),
        ("secret_access_key", "ctx-secret"),
        ("session_token", "ctx-token"),
    ]))))
}

/// A credentialed cache over the fake.
fn fake_request(fake: &FakeS3, scheme: &str, vars: &[(&str, &str)]) -> OpenRequest {
    OpenRequest {
        uri: format!("{scheme}://{BUCKET}/repo"),
        concurrency: 4,
        options: opts(Some(&fake.endpoint), Some("us-east-1")),
        cache_env_prefix: "HEPH_CACHE_MAIN_".to_owned(),
        env: env(vars),
        credentialed: true,
    }
}

/// The aws material spellings: snake case as a `fields` map writes it,
/// PascalCase as the AWS CLI does; the session token is optional.
#[test]
fn aws_material_maps_onto_the_signing_credential() {
    let snake = aws_credential(&material(&[
        ("access_key_id", "AK"),
        ("secret_access_key", "SK"),
    ]))
    .expect("snake");
    assert_eq!(
        (snake.key_id.as_str(), snake.token.as_deref()),
        ("AK", None)
    );
    let pascal = aws_credential(&material(&[
        ("AccessKeyId", "AK"),
        ("SecretAccessKey", "SK"),
        ("SessionToken", "ST"),
    ]))
    .expect("pascal");
    assert_eq!(
        (
            pascal.key_id.as_str(),
            pascal.secret_key.as_str(),
            pascal.token.as_deref()
        ),
        ("AK", "SK", Some("ST"))
    );
    let half = aws_credential(&material(&[("access_key_id", "AK")])).expect_err("half");
    assert!(
        format!("{half:#}").contains("secret_access_key"),
        "{half:#}"
    );
}

/// I14 on the backend's side, one row per scheme: a credential that yields
/// bearer material cannot sign for an S3 cache. The refusal names the missing
/// field and never a value, and no request reaches the store.
#[tokio::test(flavor = "multi_thread")]
async fn a_cache_kind_must_fit_its_scheme() {
    for scheme in S3_SCHEMES {
        let fake = FakeS3::start().await;
        let ctx: Arc<dyn BackendContext> =
            Arc::new(FixedCtx(Some(material(&[("token", "bearer-secret")]))));
        let opened = S3Backend
            .open(ctx, fake_request(&fake, scheme, &[]))
            .await
            .expect("open builds no request");
        let e = opened
            .backend
            .exists("k")
            .await
            .expect_err("bearer refused");
        let msg = format!("{e:#}");
        assert!(
            msg.contains("aws material") && msg.contains("access_key_id"),
            "{scheme}: {msg}"
        );
        assert!(msg.contains("[token]"), "{scheme}: {msg}");
        assert!(
            !msg.contains("bearer-secret"),
            "{scheme}: a value leaked: {msg}"
        );
        assert!(
            fake.requests().is_empty(),
            "{scheme}: {:?}",
            fake.requests()
        );
    }
}

/// A material request the host refused as a credential (its typed auth kind)
/// stays an auth failure through the store; any other failure (a skipped or
/// lapsed credential) does not become one.
#[tokio::test]
async fn a_refused_material_request_keeps_its_kind() {
    struct Refusing(FailureKind);
    #[async_trait::async_trait]
    impl BackendContext for Refusing {
        async fn material(&self) -> anyhow::Result<hplugin::credential::Material> {
            let e = anyhow::anyhow!("token expired");
            Err(match self.0 {
                FailureKind::Other => e,
                // As the SDK hands a typed failure over: its marker under a
                // link of its own.
                kind => anyhow::Error::new(BackendFailure::new(kind, e))
                    .context("the host's answer to material"),
            })
        }
    }
    for (kind, auth) in [
        (FailureKind::Auth, true),
        (FailureKind::Other, false),
        (FailureKind::Skip, false),
    ] {
        let req = OpenRequest {
            options: opts(Some("http://127.0.0.1:9"), Some("us-east-1")),
            credentialed: true,
            ..request(&[])
        };
        let opened = S3Backend
            .open(Arc::new(Refusing(kind)), req)
            .await
            .expect("open");
        let e = opened.backend.exists("k").await.expect_err("refused");
        assert_eq!(is_auth(&e), auth, "{kind:?}: {e:#}");
        // D33: the host's skip comes back a skip, through the store.
        let skip = BackendFailure::kind_of(&e) == FailureKind::Skip;
        assert_eq!(skip, kind == FailureKind::Skip, "{kind:?}: {e:#}");
        assert!(format!("{e:#}").contains("token expired"), "{e:#}");
    }
}

// --- Round trips over a loopback S3 ----------------------------------------

/// A file of `len` patterned bytes under `dir`.
fn patterned(dir: &Path, name: &str, len: usize) -> (std::path::PathBuf, Vec<u8>) {
    let bytes: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
    let path = dir.join(name);
    std::fs::write(&path, &bytes).expect("write source");
    (path, bytes)
}

/// Larger than object_store's `BufWriter` buffer (10 MiB), so the upload is a
/// multipart one.
const MULTIPART_LEN: usize = 10 * 1024 * 1024 + 12_345;

/// read, write, exists and list over `backend`, with a 0-byte and a
/// multi-part object: what the host's cache does with a backend.
async fn round_trip(backend: &dyn CacheBackend, fake: &FakeS3, dir: &Path) {
    // Small objects cross as bytes.
    backend
        .write_small("rev/manifest", b"manifest bytes")
        .await
        .expect("write_small");
    assert_eq!(
        backend
            .read_small("rev/manifest")
            .await
            .expect("read_small")
            .as_deref(),
        Some(&b"manifest bytes"[..])
    );
    assert_eq!(
        fake.object("repo/rev/manifest").as_deref(),
        Some(&b"manifest bytes"[..])
    );
    assert_eq!(
        backend.read_small("rev/absent").await.expect("read absent"),
        None
    );

    // A 0-byte blob.
    let (empty, _) = patterned(dir, "empty", 0);
    backend
        .put_from_file("rev/zero", &empty)
        .await
        .expect("put 0-byte");
    // Created first, as the host does: the backend only opens it.
    let dest = dir.join("zero.out");
    std::fs::write(&dest, b"").expect("create dest");
    assert_eq!(
        backend
            .get_to_file("rev/zero", &dest)
            .await
            .expect("get 0-byte"),
        Some(0)
    );
    assert_eq!(std::fs::read(&dest).expect("read dest"), b"");

    // A multi-part blob.
    let (big, bytes) = patterned(dir, "big", MULTIPART_LEN);
    backend
        .put_from_file("rev/big", &big)
        .await
        .expect("put multipart");
    assert!(
        fake.requests()
            .iter()
            .any(|r| r.starts_with("POST /bucket/repo/rev/big?uploads")),
        "the upload was not a multipart one: {:?}",
        fake.requests()
    );
    let dest = dir.join("big.out");
    std::fs::write(&dest, b"").expect("create dest");
    assert_eq!(
        backend
            .get_to_file("rev/big", &dest)
            .await
            .expect("get multipart"),
        Some(MULTIPART_LEN as u64)
    );
    assert!(
        std::fs::read(&dest).expect("read dest") == bytes,
        "multipart bytes differ"
    );

    // An absent blob is `None`, and nothing is written for it.
    let dest = dir.join("absent.out");
    assert_eq!(
        backend
            .get_to_file("rev/absent", &dest)
            .await
            .expect("get absent"),
        None
    );
    assert!(!dest.exists());

    assert!(backend.exists("rev/big").await.expect("exists"));
    assert!(!backend.exists("rev/absent").await.expect("not exists"));
    let mut names = backend.list_names("rev").await.expect("list");
    names.sort();
    assert_eq!(names, ["big", "manifest", "zero"]);
    assert!(
        backend
            .list_names("other")
            .await
            .expect("list empty")
            .is_empty()
    );
}

/// Every request the store sent was signed with the cache credential's key,
/// asked of the context, and not with the environment's.
fn assert_signed_with(fake: &FakeS3, key_id: &str) {
    let auths = fake.authorizations();
    assert!(!auths.is_empty());
    for auth in &auths {
        assert!(auth.contains(&format!("Credential={key_id}/")), "{auth}");
    }
}

/// The backend over a loopback S3, opened as the host opens it: the cache's
/// credential from the context, not the `HEPH_S3_*` keys also in the
/// environment.
#[tokio::test(flavor = "multi_thread")]
async fn the_backend_round_trips_against_a_loopback_s3() {
    for scheme in S3_SCHEMES {
        let fake = FakeS3::start().await;
        let dir = tempfile::tempdir().expect("tempdir");
        let req = fake_request(
            &fake,
            scheme,
            &[
                ("HEPH_S3_ACCESS_KEY_ID", "ENVKEYID"),
                ("HEPH_S3_SECRET_ACCESS_KEY", "env-secret"),
            ],
        );
        let opened = S3Backend
            .open(aws_material("CTXKEYID"), req)
            .await
            .expect("open");
        round_trip(&*opened.backend, &fake, dir.path()).await;
        assert_signed_with(&fake, "CTXKEYID");
    }
}

/// The same round trip across the stable ABI: the backend served by the SDK as
/// the cdylib serves it, on the cdylib's runtime, and driven by the host's
/// wrapper, its material asked back across the seam.
#[tokio::test(flavor = "multi_thread")]
async fn the_backend_round_trips_across_the_seam() {
    let loaded = hplugin_stabby::backend::PluginBackend::new(
        crate::PLUGIN,
        S3_BACKEND.to_owned(),
        plugin_sdk::stabby::make_dyn_backend(Arc::new(S3Backend)),
    )
    .expect("load");
    assert_eq!(loaded.declaration(), S3Backend.declaration());
    let fake = FakeS3::start().await;
    let dir = tempfile::tempdir().expect("tempdir");
    let opened = loaded
        .open(aws_material("SEAMKEYID"), fake_request(&fake, "s3", &[]))
        .await
        .expect("open");
    assert_eq!(opened.remedy, None);
    round_trip(&*opened.backend, &fake, dir.path()).await;
    assert_signed_with(&fake, "SEAMKEYID");

    // A store's refusal crosses typed.
    let endpoint = canned_http_server("403 Forbidden", s3_error_body!("InvalidAccessKeyId")).await;
    let req = OpenRequest {
        options: opts(Some(&endpoint), None),
        ..fake_request(&fake, "s3", &[])
    };
    let opened = loaded
        .open(aws_material("SEAMKEYID"), req)
        .await
        .expect("open");
    let e = opened.backend.read_small("k").await.expect_err("403");
    assert!(is_auth(&e), "{e:#}");
}
