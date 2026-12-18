use super::fake_gcs::FakeGcs;
use super::*;
use cache_objstore::object_store::gcp::GcpCredentialProvider;
use cache_objstore::object_store::{CredentialProvider, ObjectStore, RetryConfig};
use cache_objstore::{auth_classifying, no_transient_source};
use hplugin::cache_backend::{CacheBackend, FailureKind};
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

/// The store's Debug, which shows its configured bearer token.
fn store_debug(req: &OpenRequest) -> String {
    let (backend, _) = open_gcs(no_credential(), req).expect("open");
    format!("{:?}", backend.store())
}

fn write_adc(dir: &Path, body: &str) -> PathBuf {
    let path = dir.join("adc.json");
    std::fs::write(&path, body).expect("write adc");
    path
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
/// parts included, configured from the handed `HEPH_GCS_*` namespace.
#[tokio::test]
async fn a_backend_round_trips() {
    let fake = FakeGcs::start(BUCKET).await;
    let opened = open(
        no_credential(),
        request(
            "gs://bucket/repo",
            "HEPH_CACHE_MAIN_",
            &[
                ("HEPH_GCS_BASE_URL", &fake.base_url),
                ("HEPH_GCS_BEARER_TOKEN", "scoped-token"),
            ],
        ),
    )
    .await
    .expect("open");
    assert_eq!(opened.remedy, None, "a bearer token is no gcloud login");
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
        st.auth.iter().all(|a| a == "Bearer scoped-token"),
        "every request signed with the scoped token: {:?}",
        st.auth
    );
}

/// A cache naming a credential signs with its bearer material, asked of the
/// host, and with nothing from the environment: not the namespace's token,
/// and not an ambient ADC, external_account or not.
#[tokio::test]
async fn a_credentialed_cache_signs_with_the_credentials_bearer() {
    let fake = FakeGcs::start(BUCKET).await;
    let dir = tempfile::tempdir().expect("tempdir");
    let federated = write_adc(dir.path(), r#"{"type": "external_account"}"#);
    let mut req = request(
        "gs://bucket/repo",
        "",
        &[
            ("HEPH_GCS_BASE_URL", &fake.base_url),
            ("HEPH_GCS_BEARER_TOKEN", "scoped-token"),
            (
                "HEPH_GCS_APPLICATION_CREDENTIALS",
                &federated.to_string_lossy(),
            ),
        ],
    );
    req.credentialed = true;
    let opened = open(material(&[("token", "cell-token")]), req)
        .await
        .expect("open");
    assert_eq!(opened.remedy, None);
    opened.backend.write_small("k", b"v").await.expect("write");
    assert_eq!(fake.state().auth, ["Bearer cell-token"]);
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

/// O3: no token exchange in the backend. An `external_account` file where the
/// store would read Application Default Credentials is refused at open, typed,
/// as a refused credential (the cache is turned off, not retried), pointing at
/// a cache credential, whichever way the file was found. The type is read from
/// the parsed JSON.
#[tokio::test]
async fn an_external_account_adc_is_refused_pointing_at_a_cache_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    // Minified, single-line: the exact shape google-github-actions/auth writes.
    let federated = write_adc(
        dir.path(),
        r#"{"type":"external_account","audience":"//iam.googleapis.com/x","token_url":"https://sts.googleapis.com/v1/token"}"#,
    );
    let federated = federated.to_string_lossy().into_owned();
    let home = dir.path().join("home");
    let gcloud = home.join(GCLOUD_ADC);
    std::fs::create_dir_all(gcloud.parent().expect("parent")).expect("mkdir");
    std::fs::write(&gcloud, r#"{"type": "external_account"}"#).expect("write");
    let home = home.to_string_lossy().into_owned();
    for (why, vars, path) in [
        (
            "ambient",
            vec![("GOOGLE_APPLICATION_CREDENTIALS", federated.as_str())],
            PathBuf::from(&federated),
        ),
        (
            "scoped",
            vec![("HEPH_GCS_APPLICATION_CREDENTIALS", federated.as_str())],
            PathBuf::from(&federated),
        ),
        (
            "gcloud's file",
            vec![("HOME", home.as_str())],
            gcloud.clone(),
        ),
    ] {
        let e = open(no_credential(), request("gs://bucket/repo", "", &vars))
            .await
            .expect_err(why);
        assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{why}");
        let typed = e
            .chain()
            .find_map(|l| l.downcast_ref::<ExternalAccountAdc>())
            .unwrap_or_else(|| panic!("{why}: typed: {e:#}"));
        assert_eq!(typed.path, path, "{why}");
        let msg = format!("{e:#}");
        assert!(msg.contains("credential:"), "{why}: {msg}");
        // The recipe is in the message itself, for a reader without the docs.
        assert!(
            msg.contains(r#"heph.gcp.access_token(tools = "//tools:gcloud")"#),
            "{why}: {msg}"
        );
        assert!(
            msg.contains(
                r#"heph.auth.exec(["gcloud", "auth", "print-access-token"], kind = "bearer")"#
            ),
            "{why}: {msg}"
        );
        // An `oidc` source yields an `id_token`, which the cache refuses.
        assert!(!msg.contains("heph.auth.oidc"), "{why}: {msg}");
        assert!(msg.contains("from its first use"), "{why}: {msg}");
    }

    // A text match would refuse this one: its type is a service account.
    let sa_mentioning = write_adc(
        dir.path(),
        r#"{"type": "service_account", "note": "\"type\": \"external_account\""}"#,
    );
    assert_eq!(
        read_adc_type(&sa_mentioning).as_deref(),
        Some("service_account")
    );

    // Scoped, but saying nothing about credentials: the ambient file is out
    // of scope, and the store opens.
    open(
        no_credential(),
        request(
            "gs://bucket/repo",
            "",
            &[
                ("GOOGLE_APPLICATION_CREDENTIALS", &federated),
                ("HEPH_GCS_BEARER_TOKEN", "t"),
            ],
        ),
    )
    .await
    .expect("the scoped namespace takes the store");
}

/// Only a user login at gcloud's own path, used because nothing object_store
/// prefers is configured, is renewed by logging in again.
#[test]
fn gcloud_login_remedy_needs_the_gcloud_login_to_be_the_credential() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gcloud = dir.path().join("application_default_credentials.json");
    std::fs::write(&gcloud, r#"{"type": "authorized_user"}"#).expect("write");
    let base = || GoogleCloudStorageBuilder::new().with_bucket_name("b");
    let at = |path: &Path| {
        base().with_config(
            GoogleConfigKey::ApplicationCredentials,
            path.to_string_lossy(),
        )
    };
    // The default location, found or named.
    assert_eq!(gcloud_login_remedy(&base(), &gcloud), Some(GCLOUD_LOGIN));
    assert_eq!(
        gcloud_login_remedy(&at(&gcloud), &gcloud),
        Some(GCLOUD_LOGIN)
    );
    // The same login copied elsewhere: gcloud would renew a different file.
    let elsewhere = write_adc(dir.path(), r#"{"type": "authorized_user"}"#);
    assert_eq!(gcloud_login_remedy(&at(&elsewhere), &gcloud), None);
    // A service account or a bearer token is taken before the ADC file; an
    // unsigned store uses no credential.
    for (key, value) in [
        (GoogleConfigKey::ServiceAccount, "/k/sa.json"),
        (GoogleConfigKey::ServiceAccountKey, "{}"),
        (GoogleConfigKey::BearerToken, "t"),
        (GoogleConfigKey::SkipSignature, "true"),
    ] {
        assert_eq!(
            gcloud_login_remedy(&base().with_config(key, value), &gcloud),
            None,
            "{key:?}"
        );
    }
    // Not a user login.
    for body in [
        r#"{"type": "service_account"}"#,
        r#"{"type": "external_account"}"#,
        "not json",
    ] {
        std::fs::write(&gcloud, body).expect("write");
        assert_eq!(gcloud_login_remedy(&base(), &gcloud), None, "{body}");
    }
    std::fs::remove_file(&gcloud).expect("remove");
    assert_eq!(gcloud_login_remedy(&base(), &gcloud), None, "missing");
}

/// The remedy is found from the handed `HOME`, and not when gcloud writes
/// elsewhere (`CLOUDSDK_CONFIG`).
#[tokio::test]
async fn open_carries_the_gcloud_remedy_from_the_handed_home() {
    let dir = tempfile::tempdir().expect("tempdir");
    let gcloud = dir.path().join(GCLOUD_ADC);
    std::fs::create_dir_all(gcloud.parent().expect("parent")).expect("mkdir");
    std::fs::write(
        &gcloud,
        r#"{"type": "authorized_user", "client_id": "c", "client_secret": "s", "refresh_token": "r"}"#,
    )
    .expect("write");
    let home = dir.path().to_string_lossy().into_owned();
    let opened = open(
        no_credential(),
        request("gs://bucket/repo", "", &[("HOME", &home)]),
    )
    .await
    .expect("open");
    assert_eq!(opened.remedy.as_deref(), Some(GCLOUD_LOGIN));
    let opened = open(
        no_credential(),
        request(
            "gs://bucket/repo",
            "",
            &[("HOME", &home), ("CLOUDSDK_CONFIG", "/elsewhere")],
        ),
    )
    .await
    .expect("open");
    assert_eq!(opened.remedy, None);
}

#[test]
fn read_adc_type_classifies_external_account() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_adc(
        dir.path(),
        r#"{"type":"external_account","audience":"//iam.googleapis.com/x","token_url":"https://sts.googleapis.com/v1/token"}"#,
    );
    assert_eq!(read_adc_type(&path).as_deref(), Some("external_account"));
}

#[test]
fn read_adc_type_classifies_authorized_user() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = write_adc(
        dir.path(),
        r#"{"type": "authorized_user", "client_id": "x", "refresh_token": "y"}"#,
    );
    assert_eq!(read_adc_type(&path).as_deref(), Some("authorized_user"));
}

#[test]
fn read_adc_type_none_on_missing_or_garbage() {
    let dir = tempfile::tempdir().expect("tempdir");
    assert_eq!(read_adc_type(&dir.path().join("nope.json")), None);
    let garbage = write_adc(dir.path(), "not json at all");
    assert_eq!(read_adc_type(&garbage), None);
    let no_type = write_adc(dir.path(), r#"{"audience": "x"}"#);
    assert_eq!(read_adc_type(&no_type), None);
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

/// The scoped path reads no ambient variable, so a `HEPH_GCS_*` credential
/// configures the store on its own.
#[test]
fn gcs_scoped_env_configures_the_store() {
    let req = request(
        "gs://some-bucket/prefix",
        "",
        &[
            ("HEPH_GCS_BEARER_TOKEN", "scoped-bearer-token"),
            ("GOOGLE_BEARER_TOKEN", "ambient-bearer-token"),
        ],
    );
    let (backend, _) = open_gcs(no_credential(), &req).expect("open");
    let debug = format!("{:?}", backend.store());
    assert!(
        debug.contains("scoped-bearer-token"),
        "the HEPH_GCS_ bearer token never reached the GCS client"
    );
    assert!(!debug.contains("ambient-bearer-token"));
    assert_eq!(backend.prefix().as_ref(), "prefix");
}

/// With nothing scoped, the ambient `GOOGLE_*` variables configure the store,
/// as object_store's own `from_env` would, read from the handed environment;
/// a bare variable that is not one of them redirects nothing.
#[test]
fn gcs_ambient_google_variables_still_configure_the_store() {
    let debug = store_debug(&request(
        "gs://some-bucket/prefix",
        "",
        &[
            ("GOOGLE_BEARER_TOKEN", "ambient-bearer-token"),
            ("BASE_URL", "https://ambient.invalid"),
        ],
    ));
    assert!(debug.contains("ambient-bearer-token"));
    assert!(!debug.contains("ambient.invalid"));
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

/// Two `gs://` caches can hold two identities: each reads its own
/// `HEPH_CACHE_<NAME>_*` namespace.
#[test]
fn each_cache_reads_its_own_namespace() {
    let vars = [
        ("HEPH_CACHE_A_BEARER_TOKEN", "token-a"),
        ("HEPH_CACHE_B_BEARER_TOKEN", "token-b"),
    ];
    let a = store_debug(&request("gs://a/p", "HEPH_CACHE_A_", &vars));
    let b = store_debug(&request("gs://b/p", "HEPH_CACHE_B_", &vars));
    assert!(a.contains("token-a") && !a.contains("token-b"));
    assert!(b.contains("token-b") && !b.contains("token-a"));
}

/// The most specific namespace that says anything configures the store alone;
/// a cache with nothing of its own falls back to the kind's.
#[test]
fn the_most_specific_namespace_takes_the_store_alone() {
    let vars = [
        ("HEPH_CACHE_A_BEARER_TOKEN", "token-a"),
        ("HEPH_GCS_BEARER_TOKEN", "token-kind"),
        ("HEPH_GCS_BASE_URL", "https://kind.invalid"),
        ("GOOGLE_BEARER_TOKEN", "token-ambient"),
    ];
    let a = store_debug(&request("gs://a/p", "HEPH_CACHE_A_", &vars));
    assert!(a.contains("token-a"), "own namespace");
    assert!(!a.contains("token-kind") && !a.contains("kind.invalid"));
    assert!(!a.contains("token-ambient"));
    let other = store_debug(&request("gs://a/p", "HEPH_CACHE_OTHER_", &vars));
    assert!(other.contains("token-kind") && other.contains("kind.invalid"));
    assert!(!other.contains("token-ambient"));
}

/// `source` as an object_store GCS error.
fn gcs_error(source: Box<dyn std::error::Error + Send + Sync>) -> object_store::Error {
    object_store::Error::Generic {
        store: "GCS",
        source,
    }
}

/// A GCS backend whose credential provider fails with `err`, behind
/// `auth_classifying` as `open_gcs` builds it. The credential is fetched
/// before any request is sent, so this never reaches the network.
fn gcs_backend_failing_with(err: fn() -> object_store::Error) -> ObjStoreBackend {
    #[derive(Debug)]
    struct Failing(fn() -> object_store::Error);
    #[async_trait]
    impl CredentialProvider for Failing {
        type Credential = GcpCredential;
        async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
            Err((self.0)())
        }
    }
    let creds: GcpCredentialProvider = Arc::new(Failing(err));
    let store = GoogleCloudStorageBuilder::new()
        .with_bucket_name("bucket")
        .with_credentials(auth_classifying(&creds, no_transient_source))
        .with_retry(RetryConfig {
            max_retries: 0,
            ..Default::default()
        })
        .build()
        .expect("build GCS store");
    let store: Arc<dyn ObjectStore> = Arc::new(store);
    ObjStoreBackend::over(store, ObjPath::from("repo"), None)
}

/// An expired gcloud login is a 400 from the token endpoint, which object_store
/// hands back as an opaque `Generic` error. It reaches the host as an auth
/// failure, through every op, its cause kept.
#[tokio::test]
async fn a_refused_credential_is_an_auth_failure() {
    let backend = gcs_backend_failing_with(|| {
        gcs_error(
            "Error performing token request: 400 Bad Request: invalid_grant (invalid_rapt)".into(),
        )
    });
    let e = backend.exists("k").await.expect_err("credential fails");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert!(format!("{e:#}").contains("invalid_rapt"), "{e:#}");
    let dir = tempfile::tempdir().expect("tempdir");
    let e = backend
        .get_to_file("k", &dir.path().join("k"))
        .await
        .expect_err("credential fails");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let e = backend.list_names("k").await.expect_err("credential fails");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
}

/// A token endpoint that could not be reached is an outage, not a refusal: it
/// stays on the breaker's backoff.
#[tokio::test]
async fn an_unreachable_token_endpoint_is_not_an_auth_failure() {
    let backend = gcs_backend_failing_with(|| {
        gcs_error(Box::new(object_store::client::HttpError::new(
            object_store::client::HttpErrorKind::Connect,
            std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
        )))
    });
    let e = backend.exists("k").await.expect_err("credential fails");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Other, "{e:#}");
}
