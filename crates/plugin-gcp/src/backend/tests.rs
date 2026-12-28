use super::fake_gcs::FakeGcs;
use super::*;
use cache_objstore::SigningSetting;
use hplugin::cache_backend::{BackendFailure, FailureKind};
use hplugin::credential::Material;

const BUCKET: &str = "bucket";

/// Env pairs, spelled the way a shell would.
fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    vars.iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

/// A host context holding `material`, or no credential at all.
struct Ctx(Option<Material>);

#[async_trait]
impl BackendContext for Ctx {
    async fn material(&self) -> anyhow::Result<Material> {
        self.0
            .clone()
            .ok_or_else(|| anyhow::anyhow!("this cache names no credential"))
    }
}

fn no_credential() -> Arc<dyn BackendContext> {
    Arc::new(Ctx(None))
}

fn material(fields: &[(&str, &str)]) -> Arc<dyn BackendContext> {
    Arc::new(Ctx(Some(Material {
        fields: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        ..Default::default()
    })))
}

fn request(uri: &str, cache_env_prefix: &str, vars: &[(&str, &str)]) -> OpenRequest {
    OpenRequest {
        uri: uri.to_owned(),
        concurrency: 4,
        cache_env_prefix: cache_env_prefix.to_owned(),
        env: env(vars),
        ..Default::default()
    }
}

/// Open through the factory, as the host does.
async fn open(ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
    GcsBackend.open(ctx, req).await
}

/// The store's Debug, which shows where it sends requests.
fn store_debug(req: &OpenRequest) -> String {
    let backend = build(req, no_credential()).expect("open");
    format!("{:?}", backend.store())
}

/// Every variable that would have signed a `gs://` cache before it took only
/// its credential: the ambient `GOOGLE_*` settings, and an Application
/// Default Credentials file where gcloud writes it under the handed `HOME`.
/// The home is returned to keep it alive.
fn ambient_signing(dir: &std::path::Path) -> (Vec<(String, String)>, String) {
    let adc = dir.join("adc.json");
    std::fs::write(
        &adc,
        r#"{"type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": "r"}"#,
    )
    .expect("write adc");
    let home = dir.join("home");
    let gcloud = home.join(".config/gcloud/application_default_credentials.json");
    std::fs::create_dir_all(gcloud.parent().expect("parent")).expect("mkdir");
    std::fs::copy(&adc, &gcloud).expect("copy adc");
    let home = home.to_string_lossy().into_owned();
    (
        env(&[
            ("GOOGLE_BEARER_TOKEN", "ambient-token"),
            ("GOOGLE_APPLICATION_CREDENTIALS", &adc.to_string_lossy()),
            ("GOOGLE_SERVICE_ACCOUNT", &adc.to_string_lossy()),
            ("HOME", &home),
        ]),
        home,
    )
}

#[test]
fn the_declaration_serves_gs_with_bearer_material() {
    let decl = GcsBackend.declaration();
    assert_eq!(decl.schemes, ["gs"]);
    assert_eq!(decl.accepts, ["bearer"]);
    assert_eq!(decl.env_namespace, "HEPH_GCS_");
    assert_eq!(decl.kind_label, "gcs");
    assert_eq!(GcsBackend.name(), "gcs");
}

/// The plugin half of `a_dlopened_backend_round_trips`: every operation
/// against a GCS XML API, a 0-byte object and one big enough to go up in
/// parts included, located by the handed `HEPH_GCS_*` namespace and signed
/// with exactly the cache credential's bearer token, on every request.
#[tokio::test]
async fn a_backend_round_trips() {
    let fake = FakeGcs::start(BUCKET).await;
    fake.state().private = true;
    let mut req = request(
        "gs://bucket/repo",
        "HEPH_CACHE_MAIN_",
        &[
            ("HEPH_GCS_BASE_URL", &fake.base_url),
            ("GOOGLE_BEARER_TOKEN", "ambient-token"),
        ],
    );
    req.credentialed = true;
    let opened = open(material(&[("token", "cell-token")]), req)
        .await
        .expect("open");
    assert_eq!(opened.remedy, None, "the host owns a credential's remedy");
    let backend = opened.backend;
    let dir = tempfile::tempdir().expect("tempdir");

    // Small objects.
    assert_eq!(backend.read_small("m").await.expect("read"), None);
    assert!(!backend.exists("m").await.expect("exists"));
    backend.write_small("m", b"manifest").await.expect("write");
    assert_eq!(
        backend.read_small("m").await.expect("read").as_deref(),
        Some(&b"manifest"[..])
    );
    assert!(backend.exists("m").await.expect("exists"));

    // A 0-byte blob.
    let empty = dir.path().join("empty");
    std::fs::write(&empty, b"").expect("write");
    backend.put_from_file("t/empty", &empty).await.expect("put");
    // Created first, as the host does: the backend only opens it.
    let got = dir.path().join("got-empty");
    std::fs::write(&got, b"").expect("create dest");
    assert_eq!(
        backend.get_to_file("t/empty", &got).await.expect("get"),
        Some(0)
    );
    assert_eq!(std::fs::read(&got).expect("read").len(), 0);

    // A blob over one part (object_store's writer uploads 10 MiB parts).
    let big: Vec<u8> = (0..(10 << 20) + 4096)
        .map(|i: usize| u8::try_from(i % 251).unwrap_or_default())
        .collect();
    let src = dir.path().join("big");
    std::fs::write(&src, &big).expect("write");
    backend.put_from_file("t/big", &src).await.expect("put");
    assert!(fake.state().parts >= 2, "went up in parts");
    let got = dir.path().join("got-big");
    std::fs::write(&got, b"").expect("create dest");
    assert_eq!(
        backend.get_to_file("t/big", &got).await.expect("get"),
        Some(big.len() as u64)
    );
    assert!(std::fs::read(&got).expect("read") == big, "same bytes back");
    assert_eq!(
        backend
            .get_to_file("t/absent", &dir.path().join("absent"))
            .await
            .expect("get"),
        None
    );

    // Keys sit under the URI's prefix; a listing names the last segment.
    let mut names = backend.list_names("t").await.expect("list");
    names.sort();
    assert_eq!(names, ["big", "empty"]);
    assert!(fake.state().objects.contains_key("repo/t/big"));

    let st = fake.state();
    assert!(
        st.auth.iter().all(|a| a == "Bearer cell-token"),
        "every request signed with the credential's token: {:?}",
        st.auth
    );
}

/// A cache naming a credential signs with its bearer material, asked of the
/// host, and with nothing from the environment: a signing setting in heph's
/// namespace is dropped (not refused), and an ambient one ignored.
#[tokio::test]
async fn a_credentialed_cache_signs_with_the_credentials_bearer() {
    let fake = FakeGcs::start(BUCKET).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut vars, _home) = ambient_signing(dir.path());
    vars.extend(env(&[
        ("HEPH_GCS_BASE_URL", &fake.base_url),
        ("HEPH_GCS_BEARER_TOKEN", "scoped-token"),
    ]));
    let req = OpenRequest {
        env: vars,
        credentialed: true,
        ..request("gs://bucket/repo", "", &[])
    };
    let opened = open(material(&[("token", "cell-token")]), req)
        .await
        .expect("open");
    assert_eq!(opened.remedy, None);
    opened.backend.write_small("k", b"v").await.expect("write");
    assert_eq!(fake.state().auth, ["Bearer cell-token"]);
}

/// A cache naming no credential sends every request unsigned, whatever the
/// environment holds: no ambient `GOOGLE_*` token, service account or ADC
/// file, and no ADC under `HOME`, signs it. A public bucket still reads.
#[tokio::test]
async fn an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials() {
    let fake = FakeGcs::start(BUCKET).await;
    fake.state()
        .objects
        .insert("repo/k".to_owned(), b"public".to_vec());
    let dir = tempfile::tempdir().expect("tempdir");
    let (mut vars, _home) = ambient_signing(dir.path());
    vars.extend(env(&[("GOOGLE_BASE_URL", &fake.base_url)]));
    let req = OpenRequest {
        env: vars,
        ..request("gs://bucket/repo", "", &[])
    };
    let opened = open(no_credential(), req).await.expect("open");
    assert_eq!(opened.remedy, None, "nothing to renew");
    assert_eq!(
        opened.backend.read_small("k").await.expect("public read"),
        Some(b"public".to_vec())
    );
    let st = fake.state();
    assert!(!st.auth.is_empty(), "the fake saw the request");
    assert!(
        st.auth.iter().all(String::is_empty),
        "no request carries an Authorization header: {:?}",
        st.auth
    );
}

/// A private bucket refuses an unsigned cache; the refusal reaches the host
/// as a refused credential, so the cache is turned off, not retried.
#[tokio::test]
async fn a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure() {
    let fake = FakeGcs::start(BUCKET).await;
    fake.state().private = true;
    let backend = open(
        no_credential(),
        request(
            "gs://bucket/repo",
            "",
            &[("HEPH_GCS_BASE_URL", &fake.base_url)],
        ),
    )
    .await
    .expect("open")
    .backend;
    let e = backend.read_small("k").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let e = backend.write_small("k", b"v").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let e = backend.list_names("t").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert!(fake.state().auth.iter().all(String::is_empty));
}

/// A setting in heph's own namespaces that would choose who signs is refused
/// on a cache naming no credential, typed and as a refused credential, naming
/// the variable: it was set for heph on purpose, and only `credential:`
/// signs.
#[tokio::test]
async fn a_heph_signing_setting_without_a_credential_is_refused() {
    for name in [
        "HEPH_GCS_BEARER_TOKEN",
        "HEPH_GCS_APPLICATION_CREDENTIALS",
        "HEPH_GCS_SERVICE_ACCOUNT_KEY",
        "HEPH_CACHE_MAIN_SERVICE_ACCOUNT",
    ] {
        let e = open(
            no_credential(),
            request("gs://bucket/repo", "HEPH_CACHE_MAIN_", &[(name, "x")]),
        )
        .await
        .expect_err(name);
        assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{name}");
        let refused = e
            .chain()
            .find_map(|l| l.downcast_ref::<SigningSetting>())
            .unwrap_or_else(|| panic!("{name}: typed: {e:#}"));
        assert_eq!(refused.variable, name);
        assert!(format!("{e:#}").contains("credential:"), "{e:#}");
    }
}

/// Which settings sign: every one but where the bucket is and how to reach
/// it.
#[test]
fn signs_classifies_only_location_as_not_signing() {
    for key in [
        GoogleConfigKey::BearerToken,
        GoogleConfigKey::ServiceAccount,
        GoogleConfigKey::ServiceAccountKey,
        GoogleConfigKey::ApplicationCredentials,
    ] {
        assert!(signs(&key), "{key:?}");
    }
    for key in [
        GoogleConfigKey::Bucket,
        GoogleConfigKey::BaseUrl,
        GoogleConfigKey::SkipSignature,
    ] {
        assert!(!signs(&key), "{key:?}");
    }
}

/// I14's gcs row: a `gs://` cache takes `bearer` material only. Core checks
/// the kind first; material without a token is still refused here, as a
/// refused credential, naming what it lacks.
#[tokio::test]
async fn a_cache_kind_must_fit_its_scheme() {
    let fake = FakeGcs::start(BUCKET).await;
    let mut req = request(
        "gs://bucket/repo",
        "",
        &[("HEPH_GCS_BASE_URL", &fake.base_url)],
    );
    req.credentialed = true;
    let aws = material(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
    let backend = open(aws, req).await.expect("open").backend;
    let e = backend.exists("k").await.expect_err("no bearer material");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert!(format!("{e:#}").contains("bearer"), "{e:#}");
    assert!(fake.state().auth.is_empty(), "nothing sent unsigned");
}

/// A host that cannot produce the material says whether it was refused; the
/// backend keeps that verdict rather than calling every failure a refusal.
#[tokio::test]
async fn the_hosts_material_failure_keeps_its_kind() {
    struct Failing(FailureKind);
    #[async_trait]
    impl BackendContext for Failing {
        async fn material(&self) -> anyhow::Result<Material> {
            let e = anyhow::anyhow!("acquire failed");
            Err(match self.0 {
                FailureKind::Other => e,
                // As the SDK hands a typed failure over: its marker under a
                // link of its own.
                kind => anyhow::Error::new(BackendFailure::new(kind, e))
                    .context("the host's answer to material"),
            })
        }
    }
    let fake = FakeGcs::start(BUCKET).await;
    for kind in [FailureKind::Auth, FailureKind::Other, FailureKind::Skip] {
        let mut req = request(
            "gs://bucket/repo",
            "",
            &[("HEPH_GCS_BASE_URL", &fake.base_url)],
        );
        req.credentialed = true;
        let backend = open(Arc::new(Failing(kind)), req)
            .await
            .expect("open")
            .backend;
        let e = backend.exists("k").await.expect_err("no material");
        assert_eq!(BackendFailure::kind_of(&e), kind, "{e:#}");
        assert!(format!("{e:#}").contains("acquire failed"), "{e:#}");
    }
}

/// The backend takes no cache option: `endpoint` or `region` on a `gs://`
/// cache would point it somewhere the config does not say.
#[tokio::test]
async fn endpoint_or_region_on_gs_is_rejected() {
    let uri = "gs://some-bucket/prefix";
    let mut req = request(uri, "", &[]);
    req.options
        .insert("endpoint".to_owned(), "https://example.invalid".to_owned());
    let e = open(no_credential(), req).await.expect_err("endpoint");
    let msg = format!("{e:#}");
    assert!(msg.contains("`endpoint`") && msg.contains(uri), "{msg}");
    let mut req = request(uri, "", &[]);
    req.options.insert("region".to_owned(), "auto".to_owned());
    let e = open(no_credential(), req).await.expect_err("region");
    assert!(format!("{e:#}").contains("`region`"), "{e:#}");
}

/// GCS's https host stays a plain HTTP cache, as it always was: the
/// backend claims no https host.
#[test]
fn it_claims_no_https_host() {
    let decl = GcsBackend.declaration();
    assert!(decl.https_hosts.is_empty());
    assert_eq!(decl.claim_https("storage.googleapis.com", "/bkt/a"), None);
}

/// The scoped path reads no ambient variable, so a `HEPH_GCS_*` location
/// configures the store on its own.
#[test]
fn gcs_scoped_env_configures_the_store() {
    let req = request(
        "gs://some-bucket/prefix",
        "",
        &[
            ("HEPH_GCS_BASE_URL", "https://scoped.invalid"),
            ("GOOGLE_BASE_URL", "https://ambient.invalid"),
        ],
    );
    let backend = build(&req, no_credential()).expect("open");
    let debug = format!("{:?}", backend.store());
    assert!(
        debug.contains("scoped.invalid"),
        "the HEPH_GCS_ base url never reached the GCS client: {debug}"
    );
    assert!(!debug.contains("ambient.invalid"));
    assert_eq!(backend.prefix().as_ref(), "prefix");
}

/// With nothing scoped, the ambient `GOOGLE_*` location variables configure
/// the store, read from the handed environment; an ambient token does not
/// reach it, and a bare variable that is not one of them redirects nothing.
#[test]
fn gcs_ambient_google_variables_still_locate_the_store() {
    let debug = store_debug(&request(
        "gs://some-bucket/prefix",
        "",
        &[
            ("GOOGLE_BASE_URL", "https://ambient.invalid"),
            ("GOOGLE_BEARER_TOKEN", "ambient-bearer-token"),
            ("BASE_URL", "https://bare.invalid"),
        ],
    ));
    assert!(debug.contains("ambient.invalid"), "{debug}");
    assert!(!debug.contains("ambient-bearer-token"), "{debug}");
    assert!(!debug.contains("bare.invalid"), "{debug}");
}

/// `HEPH_GCS_` is heph's own namespace, so a name the store does not know is a
/// typo, not an unrelated variable; failing names it.
#[tokio::test]
async fn an_unknown_scoped_setting_is_rejected_by_name() {
    for name in [
        "HEPH_GCS_NOPE",
        "HEPH_CACHE_MAIN_NOPE",
        "HEPH_GCS_ACCESS_KEY_ID",
    ] {
        let e = open(
            no_credential(),
            request("gs://bucket/repo", "HEPH_CACHE_MAIN_", &[(name, "x")]),
        )
        .await
        .expect_err(name);
        assert!(format!("{e:#}").contains(name), "{e:#}");
    }
}

/// Two `gs://` caches can live in two places: each reads its own
/// `HEPH_CACHE_<NAME>_*` namespace.
#[test]
fn each_cache_reads_its_own_namespace() {
    let vars = [
        ("HEPH_CACHE_A_BASE_URL", "https://a.invalid"),
        ("HEPH_CACHE_B_BASE_URL", "https://b.invalid"),
    ];
    let a = store_debug(&request("gs://a/p", "HEPH_CACHE_A_", &vars));
    let b = store_debug(&request("gs://b/p", "HEPH_CACHE_B_", &vars));
    assert!(a.contains("a.invalid") && !a.contains("b.invalid"));
    assert!(b.contains("b.invalid") && !b.contains("a.invalid"));
}

/// The most specific namespace that says anything configures the store alone;
/// a cache with nothing of its own falls back to the kind's.
#[test]
fn the_most_specific_namespace_takes_the_store_alone() {
    let vars = [
        ("HEPH_CACHE_A_BASE_URL", "https://own.invalid"),
        ("HEPH_GCS_BASE_URL", "https://kind.invalid"),
        ("GOOGLE_BASE_URL", "https://ambient.invalid"),
    ];
    let a = store_debug(&request("gs://a/p", "HEPH_CACHE_A_", &vars));
    assert!(a.contains("own.invalid"), "own namespace");
    assert!(!a.contains("kind.invalid") && !a.contains("ambient.invalid"));
    let other = store_debug(&request("gs://a/p", "HEPH_CACHE_OTHER_", &vars));
    assert!(other.contains("kind.invalid"));
    assert!(!other.contains("ambient.invalid"));
}
