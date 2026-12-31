use super::*;
use crate::linked_tests::linked_backend;
use cache_objstore::object_store::memory::InMemory;
use hplugin::cache_backend::{BackendFailure, CacheBackend, FailureKind};
use hplugin::credential::source::MaterialKindDecl;
use plugin_testkit::same::{self, no_secret as tells_no_secret};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

// ---------------------------------------------------------------- helpers

/// Env pairs, spelled the way a shell would.
fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
    vars.iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

/// A cache on `uri`, read from `vars`, as the host opens it.
fn request(uri: &str, vars: &[(&str, &str)]) -> OpenRequest {
    OpenRequest {
        uri: uri.to_owned(),
        concurrency: 10,
        env: env(vars),
        ..OpenRequest::default()
    }
}

const ABFSS: &str = "abfss://some-container@some-account.dfs.core.windows.net/prefix";

/// A host context holding `material`, or refusing as `refusal` says.
struct FakeCtx {
    material: Option<Material>,
    asked: AtomicUsize,
}

impl FakeCtx {
    fn token(token: &str) -> Arc<Self> {
        Self::with(&[("token", token)])
    }

    fn with(fields: &[(&str, &str)]) -> Arc<Self> {
        Arc::new(Self {
            material: Some(material(fields)),
            asked: AtomicUsize::new(0),
        })
    }

    fn refusing() -> Arc<Self> {
        Arc::new(Self {
            material: None,
            asked: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl BackendContext for FakeCtx {
    async fn material(&self) -> anyhow::Result<Material> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        match &self.material {
            Some(m) => Ok(m.clone()),
            None => Err(BackendFailure::auth(anyhow::anyhow!(
                "the token was revoked"
            ))),
        }
    }
}

fn material(fields: &[(&str, &str)]) -> Material {
    Material {
        fields: fields
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        ..Material::default()
    }
}

fn no_ctx() -> Arc<dyn BackendContext> {
    FakeCtx::refusing()
}

/// Build a backend as [`Azure::open`] does, failing the test if it cannot.
fn open(req: &OpenRequest) -> ObjStoreBackend {
    open_backend(req, no_ctx()).expect("build Azure backend")
}

/// The Debug of a backend's store. Never embedded in an assertion message:
/// it carries whatever credentials the environment configured.
fn store_debug(backend: &ObjStoreBackend) -> String {
    format!("{:?}", backend.store())
}

/// An HTTP server on loopback that answers every request with `status` and
/// `body`, standing in for Azure. Returns its base URL, how many requests it
/// has answered, and each request's head.
async fn canned_http_server(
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
                // An object's metadata on every answer, which a 200 to a read
                // needs and a refusal ignores.
                let resp = format!(
                    "HTTP/1.1 {status}\r\ncontent-type: application/xml\r\n\
                     last-modified: Thu, 01 Jan 2026 00:00:00 GMT\r\netag: \"e\"\r\n\
                     content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _closed = sock.write_all(resp.as_bytes()).await;
            });
        }
    });
    (format!("http://{addr}"), served, heads)
}

/// Azure's refusal of a request it could not authenticate.
const AZURE_AUTH_FAILED: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?><Error>\
    <Code>AuthenticationFailed</Code>\
    <Message>Server failed to authenticate the request.</Message></Error>";

/// An `az://` cache pointed at `endpoint`, located from the `HEPH_AZURE_`
/// namespace, as a user would configure it. It names no credential, so its
/// requests go out unsigned unless a test makes it credentialed.
fn local_azure(endpoint: &str) -> OpenRequest {
    request(
        "az://container/repo",
        &[
            ("HEPH_AZURE_ACCOUNT_NAME", "account"),
            ("HEPH_AZURE_ENDPOINT", endpoint),
            ("HEPH_AZURE_ALLOW_HTTP", "true"),
        ],
    )
}

// ------------------------------------------------- declaration and kinds

/// Each scheme this plugin serves is declared, and a cache on it accepts
/// bearer material and nothing else.
#[test]
fn a_cache_kind_must_fit_its_scheme() {
    let decl = declaration();
    assert_eq!(decl.env_namespace, "HEPH_AZURE_");
    assert_eq!(decl.kind_label, "azure");
    let bearer = material(&[("token", "T")]);
    let aws = material(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
    let basic = material(&[("username", "u"), ("password", "p")]);
    // The kinds the host would hold: auth's and the aws plugin's.
    let kinds = [
        MaterialKindDecl::new("bearer", &["token"], &[]),
        MaterialKindDecl::new("basic", &["username", "password"], &[]),
        MaterialKindDecl::new(
            "aws",
            &["access_key_id", "secret_access_key"],
            &["session_token"],
        ),
    ];
    let kind_of =
        |m: &Material| MaterialKindDecl::infer(&m.fields.keys().cloned().collect(), &kinds);
    for scheme in ["az", "adl", "azure", "abfs", "abfss"] {
        assert!(
            decl.schemes.iter().any(|s| s == scheme),
            "{scheme} is not declared"
        );
        assert_eq!(decl.accepts, ["bearer"], "{scheme}");
        let accepts =
            |m: &Material| kind_of(m).is_some_and(|k| decl.accepts.iter().any(|a| a == k));
        assert!(accepts(&bearer), "{scheme} refuses bearer");
        assert!(!accepts(&aws), "{scheme} accepts aws");
        assert!(!accepts(&basic), "{scheme} accepts basic");
    }
    assert_eq!(decl.schemes.len(), 5, "{:?}", decl.schemes);

    assert_eq!(bearer_token(&bearer).expect("bearer"), "T");
    let refused = bearer_token(&aws).expect_err("aws to an Azure cache");
    let msg = format!("{refused:#}");
    assert!(
        msg.contains("access_key_id, secret_access_key") && msg.contains("bearer"),
        "{msg}"
    );
    assert!(!msg.contains("AK") && !msg.contains("SK"), "{msg}");
    let empty = format!("{:#}", bearer_token(&Material::default()).unwrap_err());
    assert!(empty.contains("no fields"), "{empty}");
}

/// Every scheme the plugin declares opens: object_store's Azure store
/// recognizes each spelling.
#[test]
fn every_declared_scheme_opens() {
    for scheme in SCHEMES {
        // The one form every spelling takes: the container as the host, the
        // account from the environment.
        let uri = format!("{scheme}://container/prefix");
        let backend = open_backend(
            &request(&uri, &[("AZURE_STORAGE_ACCOUNT_NAME", "account")]),
            no_ctx(),
        );
        assert!(backend.is_ok(), "{uri}: {:#}", backend.err().unwrap());
    }
    let err = open_backend(&request("s3://bucket/prefix", &[]), no_ctx())
        .err()
        .expect("an S3 uri is not this backend's");
    assert!(format!("{err:#}").contains("s3://bucket "), "{err:#}");
}

// ------------------------------------------------- store configuration

/// object_store's `RetryConfig::default()` (10 retries / 180s) is not what an
/// Azure cache runs with: [`retry_config`] is. Debug-formatting the built
/// store surfaces the value without a public getter; the string is never
/// printed, since the environment's credentials end up inside the store.
#[test]
fn azure_scheme_wires_retry_config_not_object_store_default() {
    let debug = store_debug(&open(&request(ABFSS, &[])));
    let want = retry_config();
    assert!(
        debug.contains(&format!("max_retries: {}", want.max_retries)),
        "Azure store missing retry_config()'s max_retries wiring"
    );
    assert!(
        !debug.contains("max_retries: 10"),
        "Azure store still carries object_store's RetryConfig::default() (max_retries: 10)"
    );
}

/// The backend takes no cache option: `endpoint` or `region` on an Azure
/// cache would point it somewhere the config does not say, so the open
/// fails, naming the option and the scheme.
#[test]
fn endpoint_or_region_on_an_azure_scheme_is_rejected() {
    let with = |uri: &str, key: &str, value: &str| OpenRequest {
        options: [(key.to_owned(), value.to_owned())].into(),
        ..request(uri, &[])
    };
    for scheme in SCHEMES {
        let uri = format!("{scheme}://container@account.dfs.core.windows.net/prefix");
        let err = open_backend(&with(&uri, "endpoint", "https://example.invalid"), no_ctx())
            .err()
            .expect("endpoint on an Azure cache must not be accepted");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("`endpoint`") && msg.contains(&format!("{scheme}://")),
            "{msg}"
        );

        let err = open_backend(&with(&uri, "region", "auto"), no_ctx())
            .err()
            .expect("region on an Azure cache must not be accepted");
        assert!(format!("{err:#}").contains("`region`"), "{err:#}");

        // Any option at all: the backend takes none.
        let err = open_backend(&with(&uri, "account", "acct"), no_ctx())
            .err()
            .expect("no option is accepted");
        assert!(format!("{err:#}").contains("`account`"), "{err:#}");
    }
}

/// The https hosts of every store this backend serves are claimed, and
/// written on `az://` with the account kept (what the host's refusal
/// names).
#[test]
fn its_https_hosts_rewrite_onto_az() {
    let decl = declaration();
    for (host, want) in [
        (
            "acct.blob.core.windows.net",
            "az://container@acct.blob.core.windows.net/a/b",
        ),
        (
            "acct.dfs.core.windows.net",
            "az://container@acct.dfs.core.windows.net/a/b",
        ),
        (
            "onelake.dfs.fabric.microsoft.com",
            "az://container@onelake.dfs.fabric.microsoft.com/a/b",
        ),
        (
            "onelake.blob.fabric.microsoft.com",
            "az://container@onelake.blob.fabric.microsoft.com/a/b",
        ),
    ] {
        let claim = decl.claim_https(host, "/container/a/b/").expect(host);
        assert_eq!(claim.scheme, "az", "{host}");
        assert_eq!(claim.rewrite.as_deref(), Some(want), "{host}");
        assert!(claim.options.is_empty(), "{host}");
    }
    let claim = decl
        .claim_https("acct.blob.core.windows.net", "/")
        .expect("claimed without a container");
    assert_eq!(claim.rewrite, None);
    assert_eq!(decl.claim_https("windows.net", "/c"), None);
    assert_eq!(decl.claim_https("evilblob.core.windows.net", "/c"), None);
}

// ------------------------------------------------- HEPH_AZURE_ namespace

/// One `HEPH_AZURE_*` variable replaces the ambient environment and does not
/// merge into it. A merge per key would leak an ambient key into a cache that
/// named its own.
#[test]
fn one_scoped_var_replaces_the_whole_ambient_environment() {
    let split = SchemeEnv::split::<AzureConfigKey>(
        &[AZURE_ENV_PREFIX],
        env(&[
            ("AZURE_STORAGE_ACCOUNT_NAME", "ambient"),
            ("AZURE_STORAGE_ACCOUNT_KEY", "ambient-key"),
            ("PATH", "/usr/bin"),
            ("HEPH_AZURE_ACCOUNT_NAME", "scoped"),
        ]),
    )
    .expect("split");
    assert_eq!(
        split.scoped,
        env(&[("account_name", "scoped")]),
        "prefix must be stripped and the name lowercased"
    );
    assert!(
        split.ambient.is_empty(),
        "a scoped variable must drop the ambient environment, not merge with it"
    );
}

/// With nothing scoped, the ambient environment passes through untouched:
/// ambient `AZURE_*` variables keep configuring the cache.
#[test]
fn without_a_scoped_var_the_ambient_environment_passes_through() {
    let split = SchemeEnv::split::<AzureConfigKey>(
        &[AZURE_ENV_PREFIX],
        env(&[
            ("AZURE_STORAGE_ACCOUNT_NAME", "ambient"),
            ("PATH", "/usr/bin"),
        ]),
    )
    .expect("split");
    assert!(split.scoped.is_empty());
    assert_eq!(
        split.ambient,
        env(&[
            ("AZURE_STORAGE_ACCOUNT_NAME", "ambient"),
            ("PATH", "/usr/bin")
        ])
    );
}

/// `HEPH_AZURE_` is heph's own namespace, so a name the store does not know
/// is a typo, and an S3 setting is not an Azure one.
#[test]
fn an_unknown_scoped_setting_is_rejected_by_name() {
    let err = open_backend(
        &request(ABFSS, &[("HEPH_AZURE_ACOUNT_NAME", "typo")]),
        no_ctx(),
    )
    .err()
    .expect("an unknown scoped setting must not be ignored");
    let msg = format!("{err:#}");
    assert!(
        msg.contains("HEPH_AZURE_ACOUNT_NAME") && msg.contains("acount_name"),
        "{msg}"
    );
    for name in ["HEPH_AZURE_NOPE", "HEPH_AZURE_SECRET_ACCESS_KEY"] {
        assert!(
            SchemeEnv::split::<AzureConfigKey>(&[AZURE_ENV_PREFIX], env(&[(name, "x")])).is_err(),
            "{name} must be rejected"
        );
    }
}

/// A bare `HEPH_AZURE_` with nothing after it names no setting at all.
#[test]
fn a_bare_prefix_is_rejected() {
    let split =
        SchemeEnv::split::<AzureConfigKey>(&[AZURE_ENV_PREFIX], env(&[("HEPH_AZURE_", "x")]));
    assert!(split.is_err(), "a bare prefix was accepted");
}

/// A lowercase spelling must not fall through to the ambient side, where it
/// would be silently ignored and leave the ambient credentials in play.
#[test]
fn the_prefix_matches_case_insensitively() {
    let split = SchemeEnv::split::<AzureConfigKey>(
        &[AZURE_ENV_PREFIX],
        env(&[("heph_azure_account_name", "scoped")]),
    )
    .expect("split");
    assert_eq!(split.scoped, env(&[("account_name", "scoped")]));
}

#[test]
fn azure_scoped_env_replaces_the_ambient_endpoint() {
    let debug = store_debug(&open(&request(
        ABFSS,
        &[
            ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
            ("HEPH_AZURE_ENDPOINT", "https://scoped.invalid"),
        ],
    )));
    assert!(
        debug.contains("scoped.invalid"),
        "the HEPH_AZURE_ endpoint never reached the Azure client"
    );
    assert!(!debug.contains("ambient.invalid"));
}

// ------------------------------------------- the cache's own namespace

/// Two Azure caches in two accounts, each with its own endpoint, from one
/// shell: each reads the `HEPH_CACHE_<NAME>_` prefix the host hands it.
#[test]
fn each_cache_reads_its_own_namespace() {
    let shell = [
        ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
        ("HEPH_CACHE_EU_ENDPOINT", "https://eu.invalid"),
        ("HEPH_CACHE_US_ENDPOINT", "https://us.invalid"),
    ];
    for (prefix, want, other) in [
        ("HEPH_CACHE_EU_", "eu.invalid", "us.invalid"),
        ("HEPH_CACHE_US_", "us.invalid", "eu.invalid"),
    ] {
        let debug = store_debug(&open(&OpenRequest {
            cache_env_prefix: prefix.to_owned(),
            ..request(ABFSS, &shell)
        }));
        assert!(debug.contains(want), "{prefix} did not read its namespace");
        assert!(!debug.contains(other), "{prefix} read another cache's");
        assert!(!debug.contains("ambient.invalid"));
    }
}

/// The cache's own namespace takes precedence over its kind's, and that one
/// over the ambient environment. Only the first one present is read.
#[test]
fn the_most_specific_namespace_takes_the_store_alone() {
    let debug = store_debug(&open(&OpenRequest {
        cache_env_prefix: "HEPH_CACHE_EU_".to_owned(),
        ..request(
            ABFSS,
            &[
                ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
                ("HEPH_AZURE_ENDPOINT", "https://kind.invalid"),
                ("HEPH_AZURE_CONTAINER_NAME", "kind-container"),
                ("HEPH_CACHE_EU_ENDPOINT", "https://cache.invalid"),
            ],
        )
    }));
    assert!(debug.contains("cache.invalid"));
    assert!(
        !debug.contains("kind.invalid"),
        "the per-kind namespace must not outrank the cache's own"
    );
    assert!(
        !debug.contains("kind-container"),
        "a setting from a namespace that lost must not survive"
    );
    assert!(!debug.contains("ambient.invalid"));
}

/// The per-cache namespace is opt-in: a cache that says nothing about itself
/// falls back to its kind's.
#[test]
fn a_cache_without_its_own_namespace_falls_back_to_the_kind() {
    let debug = store_debug(&open(&OpenRequest {
        cache_env_prefix: "HEPH_CACHE_US_".to_owned(),
        ..request(
            ABFSS,
            &[
                ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
                ("HEPH_AZURE_ENDPOINT", "https://kind.invalid"),
                ("HEPH_CACHE_EU_ENDPOINT", "https://other-cache.invalid"),
            ],
        )
    }));
    assert!(debug.contains("kind.invalid"));
    assert!(!debug.contains("other-cache.invalid"));
    assert!(!debug.contains("ambient.invalid"));
}

/// A typo in the cache's own namespace is caught as one in the kind's is.
#[test]
fn an_unknown_setting_in_a_cache_namespace_is_rejected() {
    let err = open_backend(
        &OpenRequest {
            cache_env_prefix: "HEPH_CACHE_EU_".to_owned(),
            ..request(ABFSS, &[("HEPH_CACHE_EU_ENDPOIN", "typo")])
        },
        no_ctx(),
    )
    .err()
    .expect("a typo in the cache namespace must not be ignored");
    assert!(
        format!("{err:#}").contains("HEPH_CACHE_EU_ENDPOIN"),
        "{err:#}"
    );
}

// ------------------------------------------------------------ refusals

/// Azure refuses with an XML document: the failure is typed as a refused
/// credential and keeps the server's code and message for the warning.
#[tokio::test]
async fn an_azure_refusal_is_an_auth_failure_with_the_servers_reason() {
    let (endpoint, _, _) = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
    let e = open(&local_azure(&endpoint))
        .read_small("k")
        .await
        .expect_err("403");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let chain = format!("{e:#}");
    assert!(
        chain.contains("AuthenticationFailed")
            && chain.contains("Server failed to authenticate the request."),
        "{chain}"
    );
}

/// A refused credential is asked once: retrying cannot change the answer.
#[tokio::test]
async fn an_auth_refusal_is_sent_once() {
    for status in ["401 Unauthorized", "403 Forbidden"] {
        let (endpoint, served, _) = canned_http_server(status, AZURE_AUTH_FAILED).await;
        let e = open(&local_azure(&endpoint))
            .exists("k")
            .await
            .expect_err("refused");
        assert_eq!(
            BackendFailure::kind_of(&e),
            FailureKind::Auth,
            "{status}: {e:#}"
        );
        assert_eq!(served.load(Ordering::Relaxed), 1, "{status} retried");

        let (endpoint, served, _) = canned_http_server(status, AZURE_AUTH_FAILED).await;
        let e = open(&local_azure(&endpoint))
            .list_names("k")
            .await
            .expect_err("refused");
        assert_eq!(
            BackendFailure::kind_of(&e),
            FailureKind::Auth,
            "{status} on a listing: {e:#}"
        );
        assert_eq!(
            served.load(Ordering::Relaxed),
            1,
            "{status} on a listing retried"
        );
    }
}

// ---------------------------------------------------- credentialed caches

/// A credentialed cache signs with the host's bearer token and nothing else:
/// an account key in the namespace (dropped, not refused, beside a
/// credential) does not sign it.
#[tokio::test]
async fn a_credentialed_cache_signs_with_the_hosts_token() {
    let (endpoint, _, heads) = canned_http_server("404 Not Found", "").await;
    let ctx = FakeCtx::token("t0k3n");
    let mut req = OpenRequest {
        credentialed: true,
        ..local_azure(&endpoint)
    };
    req.env.extend(env(&[
        ("HEPH_AZURE_ACCESS_KEY", "a2V5"),
        ("HEPH_AZURE_SAS_KEY", "sv=scoped"),
    ]));
    let backend = open_backend(&req, ctx.clone()).expect("open");
    assert!(!backend.exists("k").await.expect("a 404 is absent"));
    let heads = heads.lock().unwrap();
    let head = heads.first().expect("one request").to_ascii_lowercase();
    assert!(head.contains("authorization: bearer t0k3n"), "{head}");
    assert!(!head.contains("sharedkey"), "{head}");
    assert!(!head.contains("sv=scoped"), "{head}");
    assert!(ctx.asked.load(Ordering::Relaxed) >= 1);
}

// ------------------------------------- caches naming no credential

/// The ambient settings with which object_store would sign on its own: an
/// account key, a SAS, a bearer token, a service principal, a federated token
/// file and the Azure CLI. The location settings beside them are ambient too.
/// So no heph-scoped variable drops the ambient environment, and each signing
/// setting must be ignored by itself.
fn ambient_azure(endpoint: &str) -> OpenRequest {
    request(
        "az://container/repo",
        &[
            ("AZURE_STORAGE_ACCOUNT_NAME", "account"),
            ("AZURE_STORAGE_ENDPOINT", endpoint),
            ("AZURE_ALLOW_HTTP", "true"),
            ("AZURE_STORAGE_ACCOUNT_KEY", "a2V5"),
            ("AZURE_STORAGE_SAS_KEY", "sv=ambient"),
            ("AZURE_STORAGE_TOKEN", "ambient-token"),
            ("AZURE_CLIENT_ID", "ambient-client"),
            ("AZURE_CLIENT_SECRET", "ambient-secret"),
            ("AZURE_TENANT_ID", "ambient-tenant"),
            ("AZURE_FEDERATED_TOKEN_FILE", "/nonexistent/token"),
            ("AZURE_USE_AZURE_CLI", "true"),
        ],
    )
}

/// No request head the server saw carries a signature: no `Authorization`
/// header, no SAS in the query.
fn assert_unsigned(heads: &Mutex<Vec<String>>) {
    let heads = heads.lock().unwrap();
    assert!(!heads.is_empty(), "the server saw the requests");
    for head in heads.iter() {
        let head = head.to_ascii_lowercase();
        assert!(!head.contains("authorization:"), "{head}");
        assert!(!head.contains("sig=") && !head.contains("sv="), "{head}");
    }
}

/// A cache naming no credential sends every request unsigned, whatever the
/// environment holds: no ambient key, SAS, token, service principal or CLI
/// login signs it. A public container still reads.
#[tokio::test]
async fn an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials() {
    let (endpoint, _, heads) = canned_http_server("200 OK", "public").await;
    let opened = Azure::default()
        .open(no_ctx(), ambient_azure(&endpoint))
        .await
        .expect("open");
    assert_eq!(opened.remedy, None, "nothing to renew");
    assert_eq!(
        opened.backend.read_small("k").await.expect("public read"),
        Some(b"public".to_vec())
    );
    assert_unsigned(&heads);
}

/// A private container refuses an unsigned cache; the refusal reaches the
/// host as a refused credential, so the cache is turned off, not retried.
#[tokio::test]
async fn a_private_container_refusing_an_unsigned_cache_is_an_auth_failure() {
    let (endpoint, _, heads) = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
    let backend = open(&ambient_azure(&endpoint));
    let e = backend.read_small("k").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let e = backend.write_small("k", b"v").await.expect_err("private");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert_unsigned(&heads);
}

/// A setting in heph's own namespaces that would choose who signs is refused
/// on a cache naming no credential, typed and as a refused credential,
/// naming the variable and never its value.
#[tokio::test]
async fn a_heph_signing_setting_without_a_credential_is_refused() {
    for name in [
        "HEPH_AZURE_ACCESS_KEY",
        "HEPH_AZURE_SAS_KEY",
        "HEPH_AZURE_TOKEN",
        "HEPH_AZURE_USE_AZURE_CLI",
        "HEPH_CACHE_MAIN_CLIENT_SECRET",
    ] {
        let req = OpenRequest {
            cache_env_prefix: "HEPH_CACHE_MAIN_".to_owned(),
            ..request("az://container/repo", &[(name, "secret-value")])
        };
        let e = Azure::default()
            .open(no_ctx(), req)
            .await
            .err()
            .unwrap_or_else(|| panic!("{name} was not refused"));
        assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{name}");
        let refused = e
            .chain()
            .find_map(|l| l.downcast_ref::<cache_objstore::SigningSetting>())
            .unwrap_or_else(|| panic!("{name}: typed: {e:#}"));
        assert_eq!(refused.variable, name);
        let msg = format!("{e:#}");
        assert!(msg.contains("credential:"), "{msg}");
        assert!(!msg.contains("secret-value"), "a value leaked: {msg}");
    }
}

/// A refusal the host typed stays a refusal across the plugin's client, so
/// the cache is turned off with the remedy, not retried.
#[tokio::test]
async fn a_refused_material_is_an_auth_failure() {
    let (endpoint, served, _) = canned_http_server("200 OK", "").await;
    let req = OpenRequest {
        credentialed: true,
        ..local_azure(&endpoint)
    };
    let e = open_backend(&req, FakeCtx::refusing())
        .expect("open")
        .read_small("k")
        .await
        .expect_err("no material");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    assert!(format!("{e:#}").contains("the token was revoked"), "{e:#}");
    assert_eq!(served.load(Ordering::Relaxed), 0, "sent unsigned");
}

/// The host's material failure keeps its kind through the store: a refusal
/// stays an auth failure, a skip stays a skip, and anything else becomes
/// neither.
#[tokio::test(flavor = "multi_thread")]
async fn the_hosts_material_failure_keeps_its_kind() {
    struct Failing(FailureKind);
    #[async_trait]
    impl BackendContext for Failing {
        async fn material(&self) -> anyhow::Result<Material> {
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
    let (endpoint, served, _) = canned_http_server("200 OK", "").await;
    let here: Arc<dyn CacheBackendFactory> = Arc::new(Azure::default());
    let there = linked_backend(Arc::clone(&here));
    let kinds = [FailureKind::Auth, FailureKind::Other, FailureKind::Skip];
    let each = [here, there].into_iter();
    for (factory, kind) in each.flat_map(|f| kinds.map(|kind| (Arc::clone(&f), kind))) {
        let req = OpenRequest {
            credentialed: true,
            ..local_azure(&endpoint)
        };
        let opened = factory.open(Arc::new(Failing(kind)), req).await;
        let e = opened
            .expect("open")
            .backend
            .read_small("k")
            .await
            .expect_err("no material");
        assert_eq!(BackendFailure::kind_of(&e), kind, "{kind:?}: {e:#}");
        assert!(format!("{e:#}").contains("token expired"), "{e:#}");
    }
    assert_eq!(served.load(Ordering::Relaxed), 0, "sent unsigned");
}

/// Material of another kind is a credential that will never sign, an auth
/// failure as on every backend: it names what it yielded, and no request is
/// sent.
#[tokio::test]
async fn material_of_another_kind_is_refused_naming_its_fields() {
    let (endpoint, served, _) = canned_http_server("200 OK", "").await;
    let req = OpenRequest {
        credentialed: true,
        ..local_azure(&endpoint)
    };
    let ctx = FakeCtx::with(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
    let e = open_backend(&req, ctx)
        .expect("open")
        .read_small("k")
        .await
        .expect_err("aws material");
    assert_eq!(BackendFailure::kind_of(&e), FailureKind::Auth, "{e:#}");
    let msg = format!("{e:#}");
    assert!(
        msg.contains("access_key_id") && msg.contains("bearer"),
        "{msg}"
    );
    assert!(!msg.contains("SK"), "{msg}");
    assert_eq!(served.load(Ordering::Relaxed), 0, "sent unsigned");
}

// ------------------------------------------------------------ round trip

/// Larger than object_store's `BufWriter` capacity (10 MiB), so the upload is
/// a multipart one of three parts.
const MULTI_PART: usize = 25 * 1024 * 1024;

/// The support for `a_dlopened_backend_round_trips`, in-process: this
/// plugin's backend as heph has it over the plugin interface, over an
/// in-memory store in place of Azure. Read, write, exists, list; a 0-byte and
/// a multi-part object.
#[test]
fn a_backend_round_trips_through_the_seam() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    let host = {
        let _entered = runtime.enter();
        linked_backend(in_memory())
    };
    // It stays with the plugin: heph reads nothing of it.
    let expected = BackendDecl {
        env_namespace: String::new(),
        ..declaration()
    };
    assert_eq!(host.declaration(), expected);
    round_trips(&*host);
}

/// The backend over a store in memory.
fn in_memory() -> Arc<dyn CacheBackendFactory> {
    Arc::new(Azure {
        source: StoreSource::Fixed(Arc::new(InMemory::new())),
    })
}

fn round_trips(host: &dyn CacheBackendFactory) {
    assert_eq!(host.name(), "");
    let dir = tempfile::tempdir().expect("tempdir");
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    rt.block_on(async {
        let opened = host
            .open(FakeCtx::token("t"), request(ABFSS, &[]))
            .await
            .expect("open");
        assert_eq!(opened.remedy, None);
        let b = &*opened.backend;

        let big: Vec<u8> = (0..MULTI_PART).map(|i| (i % 251) as u8).collect();
        let objects: [(&str, &[u8]); 3] = [
            ("rev/a/blob", b"blob bytes"),
            ("rev/a/zero", b""),
            ("rev/a/big", &big),
        ];
        for (key, bytes) in objects {
            let src = dir.path().join("src");
            std::fs::write(&src, bytes).expect("write src");
            b.put_from_file(key, &src).await.expect("put_from_file");
            // Created first, as the host does: the backend only opens it.
            let dest = dir.path().join("dest");
            std::fs::write(&dest, b"").expect("create dest");
            let got = b.get_to_file(key, &dest).await.expect("get_to_file");
            assert_eq!(got, Some(bytes.len() as u64), "{key}");
            assert!(std::fs::read(&dest).expect("read dest") == bytes, "{key}");
            assert!(b.exists(key).await.expect("exists"), "{key}");
        }
        let dest = dir.path().join("absent");
        assert_eq!(b.get_to_file("rev/a/none", &dest).await.expect("get"), None);
        assert!(!b.exists("rev/a/none").await.expect("exists"));

        b.write_small("rev/m", b"\x00manifest\xff")
            .await
            .expect("write_small");
        b.write_small("rev/e", b"")
            .await
            .expect("write_small empty");
        assert_eq!(
            b.read_small("rev/m").await.expect("read_small"),
            Some(b"\x00manifest\xff".to_vec())
        );
        assert_eq!(b.read_small("rev/e").await.expect("read"), Some(Vec::new()));
        assert_eq!(b.read_small("rev/none").await.expect("read"), None);

        let mut names = b.list_names("rev/a/").await.expect("list_names");
        names.sort();
        assert_eq!(names, ["big", "blob", "zero"]);
        assert!(b.list_names("nothing/").await.expect("list").is_empty());
    });
}

// --------------------------------- what an error says of the cache's URI

/// What heph is told over the plugin interface holds no secret either: of
/// an open that fails, and of each request to a store that answers with one.
/// Each error keeps its class.
#[tokio::test(flavor = "multi_thread")]
async fn no_error_over_the_new_interface_holds_a_secret() {
    let there = linked_backend(Arc::new(Azure::default()));
    let nowhere = request("az://SECRETu:SECRETp@b:port/p?sig=SECRETq", &[]);
    let e = there.open(FakeCtx::token("SECRETt"), nowhere).await;
    tells_no_secret(&e.expect_err("refused"), "invalid port");

    let quoted = "<Error><Message>Signature did not match: SECRETsig+1=</Message></Error>";
    for (status, answer) in [
        ("403 Forbidden", (FailureKind::Auth, "403")),
        ("400 Bad Request", (FailureKind::Other, "400")),
    ] {
        let (at, _, _) = canned_http_server(status, quoted).await;
        let req = OpenRequest {
            credentialed: true,
            ..local_azure(&format!("{at}/?sv=2024-11-04&sig=SECRETsig%2B1%3D"))
        };
        let ctx = FakeCtx::token("SECRETt");
        same::failures(&Azure::default(), &*there, ctx, &req, answer).await;
    }
}

/// A cache's URI may hold a password: an error names its scheme, container
/// and account. The user part is the container before an account's host, and
/// is shown only there and only without a password.
#[test]
fn no_error_of_an_open_holds_the_uris_user_password_or_query() {
    const URI: &str = "az://SECRETu:SECRETp@acct.blob.core.windows.net/prefix?sig=SECRETq";
    let account = "az://acct.blob.core.windows.net";
    for (uri, vars, says) in [
        // Not a URI: none of it is known to be the container.
        (
            "az://SECRETu:SECRETp@b:port/p?sig=SECRETq",
            None,
            "invalid port",
        ),
        ("az://SECRETu:SECRETp@", None, "empty host"),
        ("//SECRETu:SECRETp@b/p", None, "relative URL"),
        // No container, or not one of this backend's.
        ("SECRETu:SECRETp@b/p", None, "no bucket"),
        ("az:SECRETu:SECRETp@b/p", None, "no bucket"),
        ("az:///p?sig=SECRETq", None, "no bucket"),
        ("gs://SECRETu:SECRETp@b/p?sig=SECRETq", None, "gs://b"),
        // A password that starts with a slash is read as the path.
        ("az://id:/SECRET//p@b/p", None, "the path of az://id "),
        (URI, Some(("HEPH_AZURE_NOPE", "v")), "HEPH_AZURE_NOPE"),
        (URI, Some(("HEPH_AZURE_SAS_KEY", "v")), "HEPH_AZURE_SAS_KEY"),
        // The client library's own.
        (URI, Some(("HEPH_AZURE_USE_EMULATOR", "v")), account),
        (
            "az://SECRETu:SECRETp@container/p?sig=SECRETq",
            None,
            "az://container",
        ),
        ("az://SECRETu@container/p", None, "az://container"),
        ("adl://SECRETu:SECRETp@a.example/p", None, "adl://a.example"),
        (
            "az://ours@a.example/p?sig=SECRETq",
            None,
            "az://ours@a.example",
        ),
    ] {
        let e = open_backend(&request(uri, vars.as_slice()), no_ctx());
        tells_no_secret(&e.err().expect("refused"), says);
    }
}

/// The same holds once the cache is open: the store keeps none of them, except
/// a user part that is the container.
#[tokio::test]
async fn no_error_of_a_request_holds_the_uris_user_password_or_query() {
    let (endpoint, _, _) = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
    let backend = open(&OpenRequest {
        uri: "az://ours:SECRETp@acct.blob.core.windows.net/repo?sig=SECRETq".to_owned(),
        ..local_azure(&endpoint)
    });
    assert_eq!(backend.prefix().as_ref(), "repo");
    let store = store_debug(&backend);
    assert!(store.contains("ours") && !store.contains("SECRET"));
    let read = backend.read_small("k").await.expect_err("403");
    let write = backend.write_small("k", b"v").await.expect_err("403");
    let list = backend.list_names("k").await.expect_err("403");
    for e in [read, write, list] {
        tells_no_secret(&e, "ours");
    }
}

/// An endpoint may hold a login too. The option is refused by its name; the
/// environment's reaches the store, whose errors quote each request's URL.
#[tokio::test]
async fn no_error_holds_the_login_of_an_endpoint() {
    let refused = |req: &OpenRequest| open_backend(req, no_ctx()).err().expect("refused");
    let login = "http://SECRETu:SECRETp@h/?sig=SECRETq";
    let option = OpenRequest {
        options: [("endpoint".to_owned(), login.to_owned())].into(),
        ..request("az://container/repo", &[])
    };
    tells_no_secret(&refused(&option), "`endpoint`");

    let (at, _, _) = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
    let backend = open(&local_azure(
        &at.replace("http://", "http://SECRETu:SECRETp@"),
    ));
    let store = store_debug(&backend);
    let read = backend.read_small("k").await.expect_err("403");
    let write = backend.write_small("k", b"v").await.expect_err("403");
    let list = backend.list_names("k").await.expect_err("403");
    for e in [read, write, list] {
        tells_no_secret(&e, &at);
    }
    assert!(!store.contains("SECRET"), "the store's debug output");

    tells_no_secret(
        &refused(&local_azure("http://SECRETu:SECRETp@h:port")),
        "port",
    );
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

/// An endpoint's query is sent to the store as written, so a SAS in it signs a
/// read, a write and a probe. A listing has a query of its own, which replaces
/// it. A user part and a fragment are never sent.
#[tokio::test]
async fn an_endpoints_query_is_sent_as_written() {
    let (at, _, heads) = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
    let login = at.replace("//", "//SECRETu:SECRETp@");
    let endpoint = format!("{login}/?sv=2024-11-04&sig=SECRETsig%2B1%3D#SECRETf");
    let sent = requests_of(&open(&local_azure(&endpoint)), &heads).await;
    assert_eq!(
        sent,
        [
            "GET /container/repo/k?sv=2024-11-04&sig=SECRETsig%2B1%3D HTTP/1.1",
            "PUT /container/repo/k?sv=2024-11-04&sig=SECRETsig%2B1%3D HTTP/1.1",
            "HEAD /container/repo/k?sv=2024-11-04&sig=SECRETsig%2B1%3D HTTP/1.1",
            "GET /container?restype=container&comp=list&prefix=repo%2Fk%2F HTTP/1.1",
        ]
    );
}

/// The query is sent, and object_store quotes each request's URL. So the query
/// is hidden in the errors of a store that refuses, fails or is not there, and
/// in the store's debug output. The rest of the message stays, and so does the
/// kind of the error.
#[tokio::test]
async fn no_error_holds_the_query_of_an_endpoint() {
    let quoted = "<Error><Message>Signature did not match: SECRETsig+1=</Message></Error>";
    for (status, says) in [
        ("403 Forbidden", "403"),
        ("500 Internal Server Error", "500"),
        ("gone", "error sending request"),
    ] {
        let at = match status {
            "gone" => "http://127.0.0.1:1".to_owned(),
            _ => canned_http_server(status, quoted).await.0,
        };
        let req = local_azure(&format!("{at}/?sv=2024-11-04&sig=SECRETsig%2B1%3D"));
        let once = RetryConfig {
            max_retries: 0,
            ..Default::default()
        };
        let backend = open_retrying(&req, no_ctx(), once).expect("open");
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
        let refused = BackendFailure::kind_of(&read) == FailureKind::Auth;
        assert_eq!(refused, status.starts_with("403"), "{read:#}");
        tells_no_secret(&read, "/container/repo/k?…");
        assert!(!store_debug(&backend).contains("SECRET"), "debug output");
    }
}
