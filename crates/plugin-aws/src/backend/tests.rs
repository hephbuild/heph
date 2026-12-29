use super::fake_s3::{BUCKET, FakeS3};
use super::*;
use cache_objstore::object_store::RetryConfig;
use cache_objstore::{REQUEST_TIMEOUT, SigningSetting, is_auth_chain};
use hplugin::cache_backend::{BackendFailure, CacheBackend, FailureKind};
use plugin_testkit::same;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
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

/// AWS's S3 https hosts are claimed and written on `s3://`, with no option:
/// the bucket and path are all the rewrite needs.
#[test]
fn its_https_hosts_rewrite_onto_s3() {
    let decl = S3Backend.declaration();
    // (host, path, rewrite)
    let cases: &[(&str, &str, Option<&str>)] = &[
        (
            "some-bucket.s3.us-east-1.amazonaws.com",
            "/prefix",
            Some("s3://some-bucket/prefix"),
        ),
        (
            "my.dotted.bucket.s3-eu-west-1.amazonaws.com",
            "/a/b",
            Some("s3://my.dotted.bucket/a/b"),
        ),
        (
            "s3.eu-west-1.amazonaws.com",
            "/bucket/prefix/",
            Some("s3://bucket/prefix"),
        ),
        ("bucket.s3.amazonaws.com", "", Some("s3://bucket")),
        // A bucket whose name starts with `s3` is still the virtual-hosted
        // bucket, not the path style's first segment.
        (
            "s3cache.s3.us-east-1.amazonaws.com",
            "/prefix/x",
            Some("s3://s3cache/prefix/x"),
        ),
        (
            "s3cache.s3-eu-west-1.amazonaws.com",
            "/x",
            Some("s3://s3cache/x"),
        ),
        (
            "s3-eu-west-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
        ),
        (
            "s3-external-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
        ),
        (
            "s3-fips.dualstack.us-east-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
        ),
        (
            "s3.dualstack.eu-west-1.amazonaws.com",
            "/bucket/x",
            Some("s3://bucket/x"),
        ),
        // A fully qualified host (trailing dot) is the same host.
        ("s3cache.s3.amazonaws.com.", "/x", Some("s3://s3cache/x")),
        // An S3 host with no bucket in the path: nothing to rewrite onto,
        // still claimed.
        ("s3.amazonaws.com", "/", None),
    ];
    for (host, path, rewrite) in cases {
        let claim = decl.claim_https(host, path).expect(host);
        assert_eq!(claim.scheme, "s3", "{host}");
        assert_eq!(claim.rewrite.as_deref(), *rewrite, "{host}{path}");
        assert!(claim.options.is_empty(), "{host}");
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
        options: opts(Some("https://objects.example.invalid"), Some("auto")),
        ..request(&[])
    });
    assert!(
        debug.contains("https://objects.example.invalid/some-bucket"),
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

/// A plaintext endpoint (a store on the local network, a test double) is
/// otherwise refused by object_store's `allow_http` guard on the first
/// request — writing `http://` in the config is the opt-in, so nothing else
/// has to be set.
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
        options: opts(Some("https://objects.example.invalid"), None),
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
/// stale `AWS_SESSION_TOKEN` into a static key pair meant for another store.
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

/// A key pair in heph's namespace on a cache naming no credential is refused
/// when the store is built, typed and as a refused credential, naming the
/// first such variable: it was set for heph on purpose, and only
/// `credential:` signs. The ambient keys beside it do not step in.
#[test]
fn s3_scoped_keys_without_a_credential_are_refused() {
    let e = build(
        &request(&[
            ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
            ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
            ("AWS_SESSION_TOKEN", "ambient-session-token"),
            ("HEPH_S3_ACCESS_KEY_ID", "SCOPEDKEYID"),
            ("HEPH_S3_SECRET_ACCESS_KEY", "scoped-secret"),
        ]),
        None,
    )
    .err()
    .expect("a heph signing setting without a credential");
    assert!(is_auth(&e), "{e:#}");
    let refused = e
        .chain()
        .find_map(|l| l.downcast_ref::<SigningSetting>())
        .unwrap_or_else(|| panic!("typed: {e:#}"));
    assert_eq!(refused.variable, "HEPH_S3_ACCESS_KEY_ID");
    let msg = format!("{e:#}");
    assert!(msg.contains("credential:"), "{msg}");
    assert!(
        !msg.contains("SCOPEDKEYID") && !msg.contains("scoped-secret"),
        "a value leaked: {msg}"
    );
}

/// The ambient `AWS_*` keys and session token the host hands the backend no
/// longer reach the store: a cache naming no credential goes out unsigned.
#[test]
fn s3_ambient_aws_credentials_never_reach_the_store() {
    let debug = store_debug(&request(&[
        ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
        ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
        ("AWS_SESSION_TOKEN", "ambient-session-token"),
        ("AWS_ENDPOINT_URL", "https://ambient-location.invalid"),
    ]));
    assert!(
        !debug.contains("AMBIENTKEYID"),
        "the ambient key id reached the store"
    );
    assert!(!debug.contains("ambient-session-token"));
    assert!(
        debug.contains("https://ambient-location.invalid/some-bucket"),
        "an ambient location setting still applies"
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

/// The whole point of the per-cache namespace: two `s3://` caches on two
/// services, each located by its own settings, from one shell.
#[test]
fn each_cache_reads_its_own_namespace() {
    let shell = [
        ("AWS_ENDPOINT_URL", "https://ambient.invalid"),
        ("HEPH_CACHE_SHARED_ENDPOINT_URL", "https://shared.invalid"),
        ("HEPH_CACHE_SHARED_REGION", "auto"),
        ("HEPH_CACHE_CORP_ENDPOINT_URL", "https://corp.invalid"),
        ("HEPH_CACHE_CORP_REGION", "eu-corp-1"),
    ];
    for (prefix, want, other) in [
        (
            "HEPH_CACHE_SHARED_",
            "https://shared.invalid",
            "corp.invalid",
        ),
        ("HEPH_CACHE_CORP_", "https://corp.invalid", "shared.invalid"),
    ] {
        let debug = store_debug(&with_cache_prefix(prefix, &shell));
        assert!(
            debug.contains(&format!("{want}/some-bucket")),
            "cache `{prefix}` did not read its own namespace"
        );
        assert!(
            !debug.contains(other),
            "cache `{prefix}` read another cache's endpoint"
        );
        assert!(!debug.contains("ambient.invalid"));
    }
}

/// Specificity decides, and only the winner applies: naming this cache beats
/// naming its kind, which beats the ambient environment. The loser does not
/// contribute leftovers: the kind's region does not ride along with the
/// cache's endpoint.
#[test]
fn the_most_specific_namespace_takes_the_store_alone() {
    let debug = store_debug(&with_cache_prefix(
        "HEPH_CACHE_SHARED_",
        &[
            ("AWS_ENDPOINT_URL", "https://ambient.invalid"),
            ("AWS_REGION", "eu-ambient-1"),
            ("HEPH_S3_ENDPOINT_URL", "https://kind.invalid"),
            ("HEPH_S3_REGION", "eu-kind-1"),
            ("HEPH_CACHE_SHARED_ENDPOINT_URL", "https://cache.invalid"),
        ],
    ));
    assert!(debug.contains("https://cache.invalid/some-bucket"));
    assert!(
        !debug.contains("kind.invalid"),
        "the per-kind namespace must not outrank the cache's own"
    );
    assert!(!debug.contains("ambient.invalid"));
    assert!(
        !debug.contains("eu-kind-1") && !debug.contains("eu-ambient-1"),
        "a region from a namespace that lost must not survive"
    );
}

/// A cache that says nothing about itself still falls back through the same
/// ladder — the per-cache namespace is opt-in, not a wall.
#[test]
fn a_cache_without_its_own_namespace_falls_back_to_the_kind() {
    let debug = store_debug(&with_cache_prefix(
        "HEPH_CACHE_CORP_",
        &[
            ("AWS_ENDPOINT_URL", "https://ambient.invalid"),
            ("HEPH_S3_ENDPOINT_URL", "https://kind.invalid"),
            ("HEPH_S3_REGION", "eu-kind-1"),
            (
                "HEPH_CACHE_SHARED_ENDPOINT_URL",
                "https://othercache.invalid",
            ),
        ],
    ));
    assert!(debug.contains("https://kind.invalid/some-bucket"));
    assert!(debug.contains("eu-kind-1"));
    assert!(!debug.contains("othercache.invalid"));
    assert!(!debug.contains("ambient.invalid"));
}

/// The namespace is heph's whichever prefix it arrived under, so a typo in the
/// per-cache one is caught the same way.
#[test]
fn an_unknown_setting_in_a_cache_namespace_is_rejected() {
    let req = with_cache_prefix(
        "HEPH_CACHE_SHARED_",
        &[("HEPH_CACHE_SHARED_ACCES_KEY_ID", "typo")],
    );
    let err = build(&req, None)
        .err()
        .expect("a typo in the cache namespace must not be ignored");
    assert!(
        format!("{err:#}").contains("HEPH_CACHE_SHARED_ACCES_KEY_ID"),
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
    let (at, served, _) = recording_http_server(status, body).await;
    (at, served)
}

/// [`counting_http_server`], plus the head of each request.
async fn recording_http_server(
    status: &'static str,
    body: &'static str,
) -> (String, Arc<AtomicUsize>, Arc<Mutex<Vec<String>>>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("local addr");
    let served = Arc::new(AtomicUsize::new(0));
    let heads = Arc::new(Mutex::new(Vec::new()));
    let (counter, seen) = (Arc::clone(&served), Arc::clone(&heads));
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let (counter, seen) = (Arc::clone(&counter), Arc::clone(&seen));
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
                seen.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/xml\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _closed = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), served, heads)
}

/// An S3 backend pointed at `endpoint` with static credentials, behind this
/// backend's store-error classifier, as [`build`] assembles it.
fn s3_backend(endpoint: &str) -> ObjStoreBackend {
    s3_backend_retrying(endpoint, 0)
}

/// [`s3_backend`], allowed `max_retries`.
fn s3_backend_retrying(endpoint: &str, max_retries: usize) -> ObjStoreBackend {
    let builder = AmazonS3Builder::new()
        .with_bucket_name("bucket")
        .with_region("us-east-1")
        .with_endpoint(endpoint)
        .with_allow_http(true)
        .with_access_key_id("AKID")
        .with_secret_access_key("secret")
        .with_http_connector(<StatusConnector>::default())
        .with_retry(RetryConfig {
            max_retries,
            ..Default::default()
        });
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
    let backend = s3_backend(&endpoint);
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
    let backend = s3_backend(&endpoint);
    let e = backend.open_read("k").await.err().expect("400");
    assert!(!is_auth(&e), "{e:#}");
}

/// S3's own 403 arrives typed and needs no body.
#[tokio::test]
async fn an_s3_403_is_an_auth_failure() {
    let endpoint = canned_http_server("403 Forbidden", s3_error_body!("InvalidAccessKeyId")).await;
    let backend = s3_backend(&endpoint);
    let e = backend.exists("k").await.expect_err("403");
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
        let e = s3_backend_retrying(&endpoint, 3)
            .open_read("k")
            .await
            .err()
            .expect("refused");
        assert!(is_auth(&e), "S3 {status}: {e:#}");
        assert_eq!(served.load(Ordering::Relaxed), 1, "S3 {status} retried");

        let (endpoint, served) = counting_http_server(status, body).await;
        let e = s3_backend_retrying(&endpoint, 3)
            .list_names("k")
            .await
            .expect_err("refused");
        assert!(is_auth(&e), "S3 {status} on a listing: {e:#}");
        assert_eq!(
            served.load(Ordering::Relaxed),
            1,
            "S3 {status} on a listing retried"
        );
    }

    let (endpoint, served) = counting_http_server("503 Service Unavailable", "").await;
    let _unavailable = s3_backend_retrying(&endpoint, 3).open_read("k").await;
    assert_eq!(served.load(Ordering::Relaxed), 4, "a 503 is retried");

    let (endpoint, served) = counting_http_server("503 Service Unavailable", "").await;
    let e = s3_backend_retrying(&endpoint, 3)
        .list_names("k")
        .await
        .expect_err("unavailable");
    assert!(!is_auth(&e), "{e:#}");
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
    let factories: [Arc<dyn CacheBackendFactory>; 2] = [Arc::new(S3Backend), linked()];
    for (factory, scheme) in factories
        .iter()
        .flat_map(|factory| S3_SCHEMES.iter().map(move |scheme| (factory, scheme)))
    {
        let fake = FakeS3::start().await;
        let ctx: Arc<dyn BackendContext> =
            Arc::new(FixedCtx(Some(material(&[("token", "bearer-secret")]))));
        let opened = factory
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
    let factories: [Arc<dyn CacheBackendFactory>; 2] = [Arc::new(S3Backend), linked()];
    for (factory, (kind, auth)) in factories.iter().flat_map(|factory| {
        let kinds = [
            (FailureKind::Auth, true),
            (FailureKind::Other, false),
            (FailureKind::Skip, false),
        ];
        kinds.map(|kind| (factory, kind))
    }) {
        let req = OpenRequest {
            options: opts(Some("http://127.0.0.1:9"), Some("us-east-1")),
            credentialed: true,
            ..request(&[])
        };
        let opened = factory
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

/// The backend as heph has it over the plugin interface.
fn linked() -> Arc<dyn CacheBackendFactory> {
    let mut backends = crate::linked_tests::linked().cache_backends;
    backends.pop().expect("the plugin's one backend")
}

/// The same round trip over the plugin interface: the backend served by the SDK
/// as the cdylib serves it, and driven as heph drives a loaded one, its material
/// asked back.
#[tokio::test(flavor = "multi_thread")]
async fn the_backend_round_trips_across_the_seam() {
    let loaded = linked();
    // It stays with the plugin: heph reads nothing of it.
    let expected = BackendDecl {
        env_namespace: String::new(),
        ..S3Backend.declaration()
    };
    assert_eq!(loaded.declaration(), expected);
    round_trips_loaded(&*loaded).await;
}

async fn round_trips_loaded(loaded: &dyn CacheBackendFactory) {
    assert_eq!(loaded.name(), S3_BACKEND);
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
    let e = opened.backend.list_names("k").await.expect_err("403");
    assert!(is_auth(&e), "listing: {e:#}");
}

// --- Caches naming no credential go out unsigned ---------------------------

/// Every setting that would have signed an `s3://` cache before it took only
/// its credential: the ambient `AWS_*` keys, session token and profile, and a
/// shared credentials file where the AWS CLI writes it under the handed
/// `HOME`. Its files live under `dir`.
fn ambient_signing(dir: &Path) -> Vec<(String, String)> {
    let home = dir.join("home");
    let aws = home.join(".aws");
    std::fs::create_dir_all(&aws).expect("mkdir");
    let credentials = aws.join("credentials");
    std::fs::write(
        &credentials,
        "[default]\naws_access_key_id = PROFILEKEYID\naws_secret_access_key = profile-secret\n",
    )
    .expect("write credentials");
    std::fs::write(aws.join("config"), "[default]\nregion = us-east-1\n").expect("write config");
    env(&[
        ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
        ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
        ("AWS_SESSION_TOKEN", "ambient-session-token"),
        ("AWS_PROFILE", "default"),
        (
            "AWS_SHARED_CREDENTIALS_FILE",
            &credentials.to_string_lossy(),
        ),
        ("HOME", &home.to_string_lossy()),
    ])
}

/// A cache over the fake naming no credential, its environment `vars`.
fn uncredentialed_request(fake: &FakeS3, vars: Vec<(String, String)>) -> OpenRequest {
    OpenRequest {
        credentialed: false,
        env: vars,
        ..fake_request(fake, "s3", &[])
    }
}

/// Nothing the fake was sent carried a signature: no `Authorization` header,
/// no session token, no presigned query.
fn assert_unsigned(fake: &FakeS3) {
    let auths = fake.authorizations();
    assert!(!auths.is_empty(), "the fake saw the requests");
    assert!(
        auths.iter().all(String::is_empty),
        "a request carries an Authorization header: {auths:?}"
    );
    assert!(fake.security_tokens().iter().all(String::is_empty));
    for req in fake.requests() {
        assert!(
            !req.contains("X-Amz-Signature") && !req.contains("X-Amz-Credential"),
            "a presigned request: {req}"
        );
    }
}

/// A cache naming no credential sends every request unsigned, whatever the
/// environment holds: no ambient key, session token, profile or shared
/// credentials file under `HOME` signs it. A public bucket still reads.
#[tokio::test(flavor = "multi_thread")]
async fn an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials() {
    let fake = FakeS3::start().await;
    fake.put_object("repo/k", b"public");
    let dir = tempfile::tempdir().expect("tempdir");
    let opened = S3Backend
        .open(
            Arc::new(FixedCtx(None)),
            uncredentialed_request(&fake, ambient_signing(dir.path())),
        )
        .await
        .expect("open");
    assert_eq!(opened.remedy, None, "nothing to renew");
    assert_eq!(
        opened.backend.read_small("k").await.expect("public read"),
        Some(b"public".to_vec())
    );
    assert_unsigned(&fake);
}

/// A private bucket refuses an unsigned cache; the refusal reaches the host as
/// a refused credential, so the cache is turned off, not retried.
#[tokio::test(flavor = "multi_thread")]
async fn a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure() {
    let fake = FakeS3::start().await;
    fake.set_private();
    let backend = S3Backend
        .open(
            Arc::new(FixedCtx(None)),
            uncredentialed_request(&fake, Vec::new()),
        )
        .await
        .expect("open")
        .backend;
    let e = backend.read_small("k").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let e = backend.write_small("k", b"v").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert_unsigned(&fake);
}

/// A setting in heph's own namespaces that would choose who signs is refused
/// on a cache naming no credential, typed and as a refused credential, naming
/// the variable and never its value.
#[tokio::test]
async fn a_heph_signing_setting_without_a_credential_is_refused() {
    for name in [
        "HEPH_S3_ACCESS_KEY_ID",
        "HEPH_S3_SECRET_ACCESS_KEY",
        "HEPH_S3_SESSION_TOKEN",
        "HEPH_CACHE_MAIN_ACCESS_KEY_ID",
    ] {
        let e = S3Backend
            .open(
                Arc::new(FixedCtx(None)),
                with_cache_prefix("HEPH_CACHE_MAIN_", &[(name, "secret-value")]),
            )
            .await
            .err()
            .unwrap_or_else(|| panic!("{name} was not refused"));
        assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{name}");
        let refused = e
            .chain()
            .find_map(|l| l.downcast_ref::<SigningSetting>())
            .unwrap_or_else(|| panic!("{name}: typed: {e:#}"));
        assert_eq!(refused.variable, name);
        let msg = format!("{e:#}");
        assert!(msg.contains("credential:"), "{msg}");
        assert!(!msg.contains("secret-value"), "a value leaked: {msg}");
    }
}

/// With a credential, every request is signed with exactly its material, key
/// id and session token, against a private bucket; no ambient key, profile or
/// `HEPH_S3_*` key (dropped, not refused, beside a credential) signs one.
#[tokio::test(flavor = "multi_thread")]
async fn a_credentialed_cache_signs_with_exactly_its_credential() {
    let fake = FakeS3::start().await;
    fake.set_private();
    let dir = tempfile::tempdir().expect("tempdir");
    let mut vars = ambient_signing(dir.path());
    vars.extend(env(&[
        ("HEPH_S3_ACCESS_KEY_ID", "ENVKEYID"),
        ("HEPH_S3_SECRET_ACCESS_KEY", "env-secret"),
    ]));
    let req = OpenRequest {
        env: vars,
        ..fake_request(&fake, "s3", &[])
    };
    let opened = S3Backend
        .open(aws_material("CTXKEYID"), req)
        .await
        .expect("open");
    opened.backend.write_small("k", b"v").await.expect("write");
    assert_eq!(
        opened.backend.read_small("k").await.expect("read"),
        Some(b"v".to_vec())
    );
    assert_signed_with(&fake, "CTXKEYID");
    let tokens = fake.security_tokens();
    assert!(
        tokens.iter().all(|t| t == "ctx-token"),
        "a request carried another session token: {tokens:?}"
    );
    for auth in fake.authorizations() {
        for other in ["AMBIENTKEYID", "ENVKEYID", "PROFILEKEYID"] {
            assert!(!auth.contains(other), "{other} signed: {auth}");
        }
    }
}

// --- What an error says of the cache's URI ---------------------------------

/// Nothing marked `SECRET` is in `e`, however it is written.
#[track_caller]
fn tells_no_secret(e: &anyhow::Error, says: &str) {
    for text in [format!("{e:#}"), format!("{e:?}")] {
        assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
        assert!(text.contains(says), "no `{says}`: {text}");
    }
}

/// A cache's URI may hold a password: an error names its scheme and bucket.
#[test]
fn no_error_of_an_open_holds_the_uris_user_password_or_query() {
    const URI: &str = "s3://SECRETu:SECRETp@some-bucket/prefix?key=SECRETq";
    for (uri, vars, says) in [
        // Not a URI: none of it is known to be the bucket.
        (
            "s3://SECRETu:SECRETp@b:port/p?key=SECRETq",
            None,
            "invalid port",
        ),
        ("s3://SECRETu:SECRETp@", None, "empty host"),
        ("//SECRETu:SECRETp@b/p", None, "relative URL"),
        // No bucket, or not one of this backend's.
        ("SECRETu:SECRETp@b/p", None, "no bucket"),
        ("s3:SECRETu:SECRETp@b/p", None, "no bucket"),
        ("s3:///p?key=SECRETq", None, "no bucket"),
        ("gs://SECRETu:SECRETp@b/p?key=SECRETq", None, "gs://b"),
        // A password that starts with a slash is read as the path.
        ("s3://id:/SECRET//p@b/p", None, "the path of s3://id "),
        (URI, Some(("HEPH_S3_NOPE", "v")), "HEPH_S3_NOPE"),
        (
            URI,
            Some(("HEPH_S3_ACCESS_KEY_ID", "v")),
            "HEPH_S3_ACCESS_KEY_ID",
        ),
        // The client library's own.
        (
            URI,
            Some(("HEPH_S3_CONDITIONAL_PUT", "v")),
            "s3://some-bucket",
        ),
    ] {
        let req = OpenRequest {
            uri: uri.to_owned(),
            ..request(vars.as_slice())
        };
        let e = build(&req, None).err().expect("refused");
        tells_no_secret(&e, says);
    }
}

/// The same once the cache is open: the store holds none of it to tell.
#[tokio::test]
async fn no_error_of_a_request_holds_the_uris_user_password_or_query() {
    let endpoint = canned_http_server("403 Forbidden", s3_error_body!("AccessDenied")).await;
    let req = OpenRequest {
        uri: "s3://SECRETu:SECRETp@some-bucket/prefix?key=SECRETq".to_owned(),
        options: opts(Some(&endpoint), None),
        ..request(&[])
    };
    let backend = build(&req, None).expect("open");
    assert_eq!(backend.prefix().as_ref(), "prefix");
    let store = format!("{:?}", backend.store());
    assert!(store.contains("some-bucket") && !store.contains("SECRET"));
    let read = backend.read_small("k").await.expect_err("403");
    let write = backend.write_small("k", b"v").await.expect_err("403");
    let list = backend.list_names("k").await.expect_err("403");
    for e in [read, write, list] {
        tells_no_secret(&e, "some-bucket");
    }
}

/// An endpoint may hold a login too, from the config or the environment:
/// object_store quotes each request's URL in its errors.
#[tokio::test]
async fn no_error_holds_the_login_of_an_endpoint() {
    let at = canned_http_server("403 Forbidden", s3_error_body!("AccessDenied")).await;
    let login = at.replace("http://", "http://SECRETu:SECRETp@");
    let vars = |name| [(name, login.as_str()), ("HEPH_S3_ALLOW_HTTP", "true")];
    for req in [
        OpenRequest {
            options: opts(Some(&login), None),
            ..request(&[])
        },
        request(&vars("HEPH_S3_ENDPOINT")),
        request(&vars("HEPH_S3_AWS_ENDPOINT_URL_S3")),
    ] {
        let backend = build(&req, None).expect("open");
        let store = format!("{:?}", backend.store());
        let read = backend.read_small("k").await.expect_err("403");
        let write = backend.write_small("k", b"v").await.expect_err("403");
        let list = backend.list_names("k").await.expect_err("403");
        for e in [read, write, list] {
            tells_no_secret(&e, &at);
        }
        assert!(!store.contains("SECRET"), "the store's debug output");
    }

    // One no request can be sent to is refused, and not quoted either.
    for (endpoint, says) in [
        ("http://SECRETu:SECRETp@h:port", "port"),
        ("SECRETu:SECRETp@h", "host"),
    ] {
        let req = OpenRequest {
            options: opts(Some(endpoint), None),
            ..request(&[])
        };
        tells_no_secret(&build(&req, None).err().expect("refused"), says);
    }
}

/// The first line and the `Authorization` of each request `backend` sends to
/// read, write, probe and list.
async fn requests_of(backend: &ObjStoreBackend, heads: &Mutex<Vec<String>>) -> Vec<String> {
    let _refused = backend.read_small("k").await.expect_err("refused");
    let _refused = backend.write_small("k", b"v").await.expect_err("refused");
    let _refused = backend.exists("k").await.expect_err("refused");
    let _refused = backend.list_names("k").await.expect_err("refused");
    let told = |head: &String| {
        head.lines()
            .filter(|l| l.contains(" HTTP/1.1") || l.to_ascii_lowercase().starts_with("auth"))
            .collect::<Vec<_>>()
            .join(" ")
    };
    heads.lock().unwrap().iter().map(told).collect()
}

/// Nor does one that heph is told over the plugin interface: of an open
/// that fails, and of each request to a store that refuses it.
#[tokio::test(flavor = "multi_thread")]
async fn no_error_over_the_new_interface_holds_a_secret() {
    let backend = linked();
    let ctx = || aws_material("SECRETkey");
    let nowhere = OpenRequest {
        uri: "s3://SECRETu:SECRETp@b:port/p?sig=SECRETq".to_owned(),
        ..request(&[])
    };
    let e = backend.open(ctx(), nowhere).await.expect_err("refused");
    tells_no_secret(&e, "invalid port");

    let quoted = "<Error><Code>AccessDenied</Code><Message>SECRETsig</Message></Error>";
    for (status, answer) in [
        ("403 Forbidden", (FailureKind::Auth, "403")),
        ("400 Bad Request", (FailureKind::Other, "400")),
    ] {
        let (at, served) = counting_http_server(status, quoted).await;
        let endpoint = format!("{at}/?token=SECRETsig&to=");
        let vars = [
            ("HEPH_S3_ENDPOINT", &*endpoint),
            ("HEPH_S3_ALLOW_HTTP", "true"),
        ];
        let req = OpenRequest {
            credentialed: true,
            ..request(&vars)
        };
        same::failures(&S3Backend, &*backend, ctx(), &req, answer).await;
        let asked = served.load(Ordering::Relaxed);
        assert_eq!(asked, 2 * 6, "one for each request, here and there");
    }
}

/// An endpoint's query reaches the store as it always has: ahead of the
/// object's path, since the client library appends that to the endpoint's
/// text. A listing has a query of its own, which replaces it. A user part and
/// a fragment reach nobody.
#[tokio::test]
async fn an_endpoints_query_is_sent_as_written() {
    let (at, _, heads) =
        recording_http_server("403 Forbidden", s3_error_body!("AccessDenied")).await;
    let endpoint = format!(
        "{}/?token=SECRETsig&to=",
        at.replace("//", "//SECRETu:SECRETp@")
    );
    let req = OpenRequest {
        options: opts(Some(&endpoint), None),
        ..request(&[])
    };
    let sent = requests_of(&build(&req, None).expect("open"), &heads).await;
    assert_eq!(
        sent,
        [
            "GET /?token=SECRETsig&to=/some-bucket/prefix/k HTTP/1.1",
            "PUT /?token=SECRETsig&to=/some-bucket/prefix/k HTTP/1.1",
            "HEAD /?token=SECRETsig&to=/some-bucket/prefix/k HTTP/1.1",
            "GET /?list-type=2&prefix=prefix%2Fk%2F HTTP/1.1",
        ]
    );
}

/// The query is sent, and object_store quotes each request's URL, so it is
/// hidden in the errors of a store that refuses, fails or is not there, and
/// in the store's debug output. What it stood in stays, and so does the kind.
#[tokio::test]
async fn no_error_holds_the_query_of_an_endpoint() {
    let quoted = "<Error><Code>AccessDenied</Code><Url>/?token=SECRETsig</Url></Error>";
    for (status, says) in [
        ("403 Forbidden", "403"),
        ("500 Internal Server Error", "500"),
        ("gone", "error sending request"),
    ] {
        let at = match status {
            "gone" => "http://127.0.0.1:1".to_owned(),
            _ => canned_http_server(status, quoted).await,
        };
        let endpoint = format!("{at}/?token=SECRETsig&to=");
        let vars = [
            ("HEPH_S3_ENDPOINT", endpoint.as_str()),
            ("HEPH_S3_ALLOW_HTTP", "true"),
        ];
        let once = RetryConfig {
            max_retries: 0,
            ..Default::default()
        };
        let backend = build_retrying(&request(&vars), None, once).expect("open");
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("blob");
        std::fs::write(&file, b"v").expect("blob");
        for e in [
            backend.read_small("k").await.expect_err(status),
            backend.get_to_file("k", &file).await.expect_err(status),
            backend.write_small("k", b"v").await.expect_err(status),
            backend.put_from_file("k", &file).await.expect_err(status),
            backend.exists("k").await.expect_err(status),
            backend.list_names("k").await.expect_err(status),
        ] {
            tells_no_secret(&e, says);
            tells_no_secret(&e, &at);
        }
        let read = backend.read_small("k").await.expect_err(status);
        assert_eq!(is_auth(&read), status.starts_with("403"), "{read:#}");
        tells_no_secret(&read, "/?…/some-bucket/prefix/k");
        let store = format!("{:?}", backend.store());
        assert!(!store.contains("SECRET"), "the store's debug output");
    }
}
