//! Builds the `cache-objstore` kit's [`ObjStoreBackend`] for a cache URI. One
//! backend type serves every scheme this engine still builds itself —
//! `s3://`, `gs://`, `az://` (until their backend plugins replace this
//! fallback), `http(s)://`, `memory://`, `file://`. GCS, S3, Azure, and HTTP each go
//! through their own `object_store` builder (so every networked scheme can
//! carry [`retry_config()`] directly); `file`/`memory` fall back to
//! `object_store::parse_url_opts`, which dispatches on the scheme and returns
//! the right store. Credentials are read from the process environment (e.g.
//! `AWS_ACCESS_KEY_ID`, `GOOGLE_SERVICE_ACCOUNT`) by feeding `std::env::vars()`
//! to the builder, mirroring each builder's `from_env` — or, when the ambient
//! cloud environment belongs to something other than the cache, from heph's own
//! `HEPH_CACHE_<NAME>_*` / `HEPH_S3_*` / `HEPH_GCS_*` / `HEPH_AZURE_*` /
//! `HEPH_HTTP_*` namespaces; see [`SchemeEnv`]. An `s3://` cache can
//! additionally be pointed at a non-AWS S3-compatible service from the config
//! file — see [`StoreOptions`].
//!
//! The transfers, their stall bounds and the typing of a refused credential are
//! the kit's; see `cache_objstore`.
//!
//! One credential type needs special handling. object_store's GCS builder reads
//! Application Default Credentials itself and only decodes `service_account` and
//! `authorized_user` files — an `external_account` ADC (GCP workload identity
//! federation, e.g. what `google-github-actions/auth` writes in CI) fails to
//! parse before any request is made. For that case only, we mint a bearer token
//! out-of-band with `google-cloud-auth` (which does the STS token exchange and
//! service-account impersonation in-process) and hand it to the GCS builder via
//! [`object_store::gcp::GoogleCloudStorageBuilder::with_credentials`], which then
//! skips ADC parsing entirely. Every other scheme and credential type is left on
//! object_store's native path.

use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::remote_cache_credential::{
    CellAwsProvider, CellAzureProvider, CellGcpProvider, CellHttpConnector,
};
use anyhow::Context;
use async_trait::async_trait;
use cache_objstore::object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
use cache_objstore::object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
use cache_objstore::object_store::gcp::{
    GcpCredential, GcpCredentialProvider, GoogleCloudStorageBuilder, GoogleConfigKey,
};
use cache_objstore::{
    AuthError, NegotiatingConnector, ObjStoreBackend, SchemeEnv, auth_classifying, build_with_opts,
    config_on, ensure_rustls_provider_installed, retry_config,
};
use google_cloud_auth::credentials::external_account::Builder as ExternalAccountBuilder;
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder as AdcBuilder};
use object_store::http::HttpBuilder;
use object_store::{
    ClientConfigKey, CredentialProvider, ObjectStore, ObjectStoreScheme, parse_url_opts,
    path::Path as ObjPath,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::OnceCell;
use url::Url;

/// OAuth scope for read/write access to GCS objects — what a remote cache needs.
const GCS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

/// Env-var prefix that scopes a remote-cache setting to heph, one per store kind.
///
/// The ambient cloud environment is not heph's to claim: it is shared with every
/// other tool on the machine *and* with the targets heph builds. A repo whose
/// cache lives in Cloudflare R2 needs `AWS_ACCESS_KEY_ID` to hold an R2 key —
/// which is then the wrong key for every rule that talks to real AWS, and there
/// is only one of that name. These prefixes give the cache credentials of its
/// own instead of fighting over the shared names. The suffix is the store's own
/// setting name, so the translation is mechanical: `HEPH_S3_ACCESS_KEY_ID` for
/// `AWS_ACCESS_KEY_ID`, `HEPH_S3_ENDPOINT_URL` for `AWS_ENDPOINT_URL`,
/// `HEPH_GCS_SERVICE_ACCOUNT` for `GOOGLE_SERVICE_ACCOUNT`,
/// `HEPH_AZURE_ACCOUNT_NAME` for `AZURE_STORAGE_ACCOUNT_NAME`. The vendor half
/// of the name is optional and equivalent (`HEPH_S3_AWS_ACCESS_KEY_ID` names the
/// same setting), because the builders accept both spellings themselves.
///
/// A store kind is not always specific enough — two `s3://` caches can live in
/// two different accounts — so each cache also has a namespace of its own,
/// [`cache_env_prefix`], which outranks this one.
const S3_ENV_PREFIX: &str = "HEPH_S3_";
/// `gs://` counterpart of [`S3_ENV_PREFIX`].
const GCS_ENV_PREFIX: &str = "HEPH_GCS_";
/// `az://`/`abfss://` counterpart of [`S3_ENV_PREFIX`].
const AZURE_ENV_PREFIX: &str = "HEPH_AZURE_";
/// `http(s)://` counterpart of [`S3_ENV_PREFIX`].
const HTTP_ENV_PREFIX: &str = "HEPH_HTTP_";
/// Namespace under which each individual cache gets its own prefix.
const CACHE_ENV_PREFIX: &str = "HEPH_CACHE_";

/// The env-var prefix carrying one named cache's settings:
/// `HEPH_CACHE_<NAME>_`, the cache's own name from `caches:` uppercased with
/// every character outside `[A-Za-z0-9]` replaced by `_` — a shell variable
/// cannot spell the rest, and a cache named `build-cache` should not be
/// unreachable for it.
///
/// This is what lets two caches of the same kind hold different credentials:
/// `caches: { r2: …, corp: … }` reads `HEPH_CACHE_R2_ACCESS_KEY_ID` and
/// `HEPH_CACHE_CORP_ACCESS_KEY_ID`. No config field selects it — the name in
/// `caches:` already identifies the cache, and a second place to write it down
/// is a second place for it to be wrong.
///
/// Because the mapping is not injective (`a-b` and `a_b` collide),
/// [`RemoteCacheSet::new`](crate::engine::RemoteCacheSet::new) rejects a config
/// whose caches share a prefix rather than letting one silently answer for the
/// other.
pub fn cache_env_prefix(name: &str) -> String {
    let mut prefix = String::with_capacity(CACHE_ENV_PREFIX.len() + name.len() + 1);
    prefix.push_str(CACHE_ENV_PREFIX);
    prefix.extend(name.chars().map(|c| {
        if c.is_ascii_alphanumeric() {
            c.to_ascii_uppercase()
        } else {
            '_'
        }
    }));
    prefix.push('_');
    prefix
}

/// Per-cache connection settings that have no place in the cache URI, from
/// `caches: { <name>: { endpoint, region } }`.
///
/// Both are S3-only: they exist to point an `s3://bucket/prefix` cache at an
/// S3-compatible service that is not AWS (Cloudflare R2, MinIO, Ceph, …), where
/// the URI still names the bucket and the prefix and the endpoint names the host
/// to talk to. Setting either on any other scheme is rejected by
/// [`from_uri`] rather than silently ignored.
///
/// Both override the corresponding environment variable (`AWS_ENDPOINT_URL`,
/// `AWS_REGION`), which stays supported for the case where the endpoint is a
/// property of the machine rather than of the repo.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoreOptions<'a> {
    /// Base URL of the service, e.g. `https://<account>.r2.cloudflarestorage.com`
    /// or `http://localhost:9000`. An `http://` endpoint also lifts
    /// object_store's plaintext-HTTP block, which otherwise rejects every
    /// request to it — writing `http://` is the opt-in.
    pub endpoint: Option<&'a str>,
    /// Region to sign requests for. Unset leaves object_store's own resolution
    /// (`AWS_REGION`, else `us-east-1`) in place.
    pub region: Option<&'a str>,
    /// This cache's own env-var namespace, `HEPH_CACHE_<NAME>_` — see
    /// [`cache_env_prefix`], which builds it, and [`SchemeEnv`], which ranks it
    /// above the per-kind namespace and the ambient environment. Unlike
    /// `endpoint`/`region` this applies to every scheme, so it is not part of
    /// [`StoreOptions::reject_non_s3`].
    pub cache_env_prefix: Option<&'a str>,
    /// The cache's credential (`caches.<name>.credential`). When set, it is the
    /// only identity the store signs with: s3/gs/az take its material as their
    /// credential provider, http(s) sets `Authorization` from it on every
    /// request, and no `HEPH_*` or ambient variable supplies a credential.
    /// Endpoint, region and transfer settings still apply.
    pub credential: Option<&'a Arc<CacheCredentialCell>>,
    /// Lift object_store's plaintext-HTTP block on an `http://` cache, as
    /// `HEPH_HTTP_ALLOW_HTTP=true` does. Only an engine built for tests sets
    /// it, so a test's local server needs no process-wide variable.
    pub allow_http: bool,
}

impl StoreOptions<'_> {
    /// Reject endpoint/region on a store that has no notion of them. Silently
    /// dropping them would leave a cache pointed at the wrong host with nothing
    /// in the output saying so; failing at startup names the field and the URI.
    fn reject_non_s3(&self, uri: &str) -> anyhow::Result<()> {
        let field = match (self.endpoint, self.region) {
            (Some(_), _) => "endpoint",
            (_, Some(_)) => "region",
            _ => return Ok(()),
        };
        anyhow::bail!("`{field}` is only supported for s3:// remote caches, not {uri}")
    }

    /// The namespaces this store reads, most specific first: this one cache,
    /// then every cache of this kind. See [`SchemeEnv`] for what "most specific
    /// first" buys.
    fn prefixes<'p>(&'p self, scheme_prefix: &'p str) -> Vec<&'p str> {
        self.cache_env_prefix
            .into_iter()
            .chain(std::iter::once(scheme_prefix))
            .collect()
    }
}

/// Build a backend from a cache URI. Pure/synchronous — constructs the
/// client only; no network or credential validation happens here (the first
/// real request surfaces auth errors). Env vars supply credentials.
///
/// `max_concurrency` caps in-flight requests to this store via
/// [`ObjStoreBackend::new`]'s request bound, so a wide build fan-out can't
/// open thousands of simultaneous connections. `opts` carries the S3-only
/// endpoint/region overrides; see [`StoreOptions`].
pub fn from_uri(
    uri: &str,
    max_concurrency: usize,
    opts_override: &StoreOptions<'_>,
) -> anyhow::Result<ObjStoreBackend> {
    from_uri_with_env(uri, max_concurrency, opts_override, std::env::vars())
}

/// [`from_uri`] with the environment passed in, so the
/// credential-namespace rules of [`SchemeEnv`] are testable without mutating
/// — and racing on — the process environment.
///
/// One seam is not covered by `env`: the `gs://` *ambient* path delegates to
/// object_store's own `from_env`, which reads the process environment
/// directly (and reads it more narrowly than folding everything would — see
/// there). `env` still decides whether that path is taken at all.
pub(super) fn from_uri_with_env(
    uri: &str,
    max_concurrency: usize,
    opts_override: &StoreOptions<'_>,
    env: impl IntoIterator<Item = (String, String)>,
) -> anyhow::Result<ObjStoreBackend> {
    let url = Url::parse(uri).with_context(|| format!("parse remote cache uri {uri}"))?;
    // `remedy`: how the user renews the credential the store resolves, when
    // that is a CLI login; see [`ObjStoreBackend::auth_remedy`].
    type Built = (Box<dyn ObjectStore>, ObjPath, Option<&'static str>);
    let (store, prefix, remedy): Built = if url.scheme() == "gs" {
        opts_override.reject_non_s3(uri)?;
        let genv =
            SchemeEnv::split::<GoogleConfigKey>(&opts_override.prefixes(GCS_ENV_PREFIX), env)?;
        let external = external_account_source(&genv);
        // Ambient: object_store's own `from_env`, which also honors the bare
        // `SERVICE_ACCOUNT` variable and restricts itself to `GOOGLE_*` —
        // folding the whole environment here instead would let a bare
        // `BUCKET` or `BASE_URL` redirect the cache. Scoped: only what the
        // `HEPH_GCS_*` namespace says, nothing ambient.
        let mut builder = if genv.scoped.is_empty() {
            GoogleCloudStorageBuilder::from_env()
        } else {
            genv.scoped
                .iter()
                .fold(GoogleCloudStorageBuilder::new(), |builder, (key, value)| {
                    match key.parse() {
                        Ok(k) => builder.with_config(k, value),
                        // Unreachable: `split` already parsed every key.
                        Err(_) => builder,
                    }
                })
        };
        // Always drive GCS through the NegotiatingConnector so transfers use
        // HTTP/2 (falling back to HTTP/1.1) instead of object_store's
        // connection-storming HTTP/1.1-only default.
        builder = builder
            .with_url(uri)
            .with_retry(retry_config())
            .with_http_connector(NegotiatingConnector);
        if let Some(cell) = opts_override.credential {
            // The cache's credential is its only identity: no ADC, no
            // external_account, and no gcloud remedy (the cell has its own).
            let store = builder
                .with_credentials(Arc::new(CellGcpProvider(Arc::clone(cell))))
                .build()
                .with_context(|| format!("build GCS store for {uri}"))?;
            let prefix = ObjPath::from_url_path(url.path())
                .with_context(|| format!("parse object prefix from {uri}"))?;
            return Ok(assemble(Box::new(store), prefix, None, max_concurrency));
        }
        // Read off the assembled builder, so it follows the credential
        // object_store will actually use. An external_account credential
        // is not a gcloud login.
        // With `CLOUDSDK_CONFIG` set, gcloud logs in to a file object_store
        // never reads.
        let gcloud_writes_default = std::env::var_os("CLOUDSDK_CONFIG").is_none();
        let remedy = match external {
            None if gcloud_writes_default => {
                gcloud_adc_path().and_then(|gcloud| gcloud_login_remedy(&builder, &gcloud))
            }
            _ => None,
        };
        if let Some(source) = external {
            // object_store can't decode an external_account credential.
            // Inject a `google-cloud-auth`-backed bearer provider so the
            // builder skips ADC parsing; the federation handshake happens
            // lazily on the first request inside the provider.
            let provider: GcpCredentialProvider =
                Arc::new(ExternalAccountCredentialProvider::new(source));
            builder = builder.with_credentials(provider);
        }
        // Built twice: the first build resolves the credential provider the
        // builder would pick, the second runs it behind
        // [`AuthClassifying`]. Neither build touches the network.
        let resolved = builder
            .clone()
            .build()
            .with_context(|| format!("build GCS store for {uri}"))?;
        let store = builder
            .with_credentials(auth_classifying(resolved.credentials(), gcp_transience))
            .build()
            .with_context(|| format!("build GCS store for {uri}"))?;
        // The builder consumes only the bucket from the URL; derive the key
        // prefix exactly as `parse_url_opts` would (path minus the leading
        // slash, percent-decoded).
        let prefix = ObjPath::from_url_path(url.path())
            .with_context(|| format!("parse object prefix from {uri}"))?;
        (Box::new(store), prefix, remedy)
    } else {
        // s3/azure/http: dedicated per-scheme builders so each carries
        // `retry_config()` directly, the same policy GCS gets above.
        // `parse_url_opts`'s generic dispatch has no string `ConfigKey`
        // for retry_timeout/max_retries, so these three schemes used to
        // silently fall back to object_store's `RetryConfig::default()`
        // (180s) — already below `REQUEST_TIMEOUT`, and the same
        // resume-via-`Range`-defeating bug class fixed for GCS above,
        // just never wired for the other three schemes at all.
        //
        // `ObjectStoreScheme::parse` gives the same host-aware scheme
        // detection `parse_url_opts` uses internally (e.g.
        // `https://bucket.s3.<region>.amazonaws.com` still routes to S3,
        // not a generic HTTP store) — this is a mechanical swap of
        // builder, not a change to which store a URI resolves to.
        let (scheme, path) = ObjectStoreScheme::parse(&url)
            .with_context(|| format!("recognize remote cache uri scheme {uri}"))?;
        // Environment pass-through, same as the GCS builder above: each
        // builder's `ConfigKey::from_str` accepts only its own known
        // aliases, so unrelated vars are silently skipped — unless they
        // carry the builder's `HEPH_<KIND>_*` prefix, which replaces the
        // ambient environment outright ([`SchemeEnv`]). The list also
        // carries a lifted-but-finite request timeout; see
        // [`SchemeEnv::opts`] for why it sits where it does.
        let (store, remedy): (Box<dyn ObjectStore>, _) = match scheme {
            ObjectStoreScheme::AmazonS3 => {
                let opts = SchemeEnv::split::<AmazonS3ConfigKey>(
                    &opts_override.prefixes(S3_ENV_PREFIX),
                    env,
                )?
                .opts(url.scheme());
                let mut builder =
                    build_with_opts!(AmazonS3Builder, uri, opts).with_retry(retry_config());
                // Applied *after* the env fold so an endpoint/region written
                // in `.hephconfig` wins over an ambient `AWS_ENDPOINT_URL` /
                // `AWS_REGION` — the repo's own config is the more specific
                // statement of where its cache lives.
                if let Some(endpoint) = opts_override.endpoint {
                    builder = builder.with_endpoint(endpoint);
                    if endpoint.starts_with("http://") {
                        // object_store refuses plaintext HTTP unless asked;
                        // spelling out `http://` in the config is the ask.
                        builder = builder.with_allow_http(true);
                    }
                }
                if let Some(region) = opts_override.region {
                    builder = builder.with_region(region);
                }
                if let Some(cell) = opts_override.credential {
                    let store = builder
                        .with_credentials(Arc::new(CellAwsProvider(Arc::clone(cell))))
                        .build()
                        .with_context(|| format!("build S3 store for {uri}"))?;
                    return Ok(assemble(Box::new(store), path, None, max_concurrency));
                }
                // Built twice, as for GCS: see [`AuthClassifying`].
                let resolved = builder
                    .clone()
                    .build()
                    .with_context(|| format!("build S3 store for {uri}"))?;
                // No remedy: object_store reads S3 credentials from the
                // environment only, and no login command refreshes that.
                let store = builder
                    .with_credentials(auth_classifying(resolved.credentials(), gcp_transience))
                    .build()
                    .with_context(|| format!("build S3 store for {uri}"))?;
                (Box::new(store), None)
            }
            ObjectStoreScheme::MicrosoftAzure => {
                opts_override.reject_non_s3(uri)?;
                let opts = SchemeEnv::split::<AzureConfigKey>(
                    &opts_override.prefixes(AZURE_ENV_PREFIX),
                    env,
                )?
                .opts(url.scheme());
                let builder =
                    build_with_opts!(MicrosoftAzureBuilder, uri, opts).with_retry(retry_config());
                if let Some(cell) = opts_override.credential {
                    let store = builder
                        .with_credentials(Arc::new(CellAzureProvider(Arc::clone(cell))))
                        .build()
                        .with_context(|| format!("build Azure store for {uri}"))?;
                    return Ok(assemble(Box::new(store), path, None, max_concurrency));
                }
                let remedy = azure_cli_login_remedy(&builder);
                // Built twice, as for GCS: see [`AuthClassifying`].
                let resolved = builder
                    .clone()
                    .build()
                    .with_context(|| format!("build Azure store for {uri}"))?;
                let store = builder
                    .with_credentials(auth_classifying(resolved.credentials(), gcp_transience))
                    .build()
                    .with_context(|| format!("build Azure store for {uri}"))?;
                (Box::new(store), remedy)
            }
            ObjectStoreScheme::Http => {
                opts_override.reject_non_s3(uri)?;
                let mut opts = SchemeEnv::split::<ClientConfigKey>(
                    &opts_override.prefixes(HTTP_ENV_PREFIX),
                    env,
                )?
                .opts(url.scheme());
                if opts_override.allow_http {
                    opts.push(("allow_http".to_owned(), "true".to_owned()));
                }
                let base = &url[..url::Position::BeforePath];
                let builder = build_with_opts!(HttpBuilder, base, opts).with_retry(retry_config());
                // object_store's HTTP store signs nothing: with a credential
                // the client sets `Authorization` on each request itself.
                let builder = match opts_override.credential {
                    Some(cell) => builder.with_http_connector(CellHttpConnector {
                        inner: object_store::client::ReqwestConnector::default(),
                        cell: Arc::clone(cell),
                    }),
                    None => builder,
                };
                let store = builder
                    .build()
                    .with_context(|| format!("build HTTP store for {uri}"))?;
                (Box::new(store), None)
            }
            // `file`/`memory`: no network client, no retry semantics — and
            // no credentials, so no `HEPH_*` namespace to carve out either.
            _ => {
                opts_override.reject_non_s3(uri)?;
                let (store, _) = parse_url_opts(&url, env)
                    .with_context(|| format!("open remote cache store for {uri}"))?;
                (store, None)
            }
        };
        (store, path, remedy)
    };
    Ok(assemble(store, prefix, remedy, max_concurrency))
}

/// The kit's backend over `store`, with what this engine adds to it: S3's
/// disguised credential refusals classified, and read bytes counted in the
/// diag table.
fn assemble(
    store: Box<dyn ObjectStore>,
    prefix: ObjPath,
    remedy: Option<&'static str>,
    max_concurrency: usize,
) -> ObjStoreBackend {
    ObjStoreBackend::new(store, prefix, remedy, max_concurrency)
        .with_store_error_classifier(classify_store_error)
        .with_read_counter(Arc::new(|bytes| {
            crate::engine::diag::global()
                .add_bytes(crate::engine::diag::Op::RemoteCacheRead, bytes);
        }))
}

/// Where an `external_account` credential is read from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExternalAccountSource {
    /// The ambient Application Default Credentials, resolved by
    /// `google-cloud-auth`'s own environment lookup — the same file
    /// object_store would have loaded.
    Adc,
    /// The file named by `HEPH_GCS_APPLICATION_CREDENTIALS`. In scoped mode the
    /// ambient ADC is deliberately not consulted, so the file is read here and
    /// handed to `google-cloud-auth` directly rather than through its env
    /// resolution, which would find the ambient one instead.
    File(PathBuf),
}

/// Mints GCS bearer tokens from an `external_account` credential via
/// `google-cloud-auth`.
///
/// object_store calls [`get_credential`](CredentialProvider::get_credential) on
/// every request; the underlying [`AccessTokenCredentials`] caches the token and
/// refreshes it near expiry, so the expensive STS exchange happens once per token
/// lifetime, not once per request. Construction is deferred to the first call
/// (and memoized via [`OnceCell`]) so `from_uri` stays synchronous and a
/// misconfigured cache never blocks engine startup on a network handshake.
struct ExternalAccountCredentialProvider {
    source: ExternalAccountSource,
    creds: OnceCell<AccessTokenCredentials>,
}

impl ExternalAccountCredentialProvider {
    fn new(source: ExternalAccountSource) -> Self {
        Self {
            source,
            creds: OnceCell::new(),
        }
    }
}

impl std::fmt::Debug for ExternalAccountCredentialProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExternalAccountCredentialProvider")
            .field("source", &self.source)
            .field("initialized", &self.creds.initialized())
            .finish()
    }
}

#[async_trait]
impl CredentialProvider for ExternalAccountCredentialProvider {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        let creds = self
            .creds
            .get_or_try_init(|| async {
                ensure_rustls_provider_installed();
                match &self.source {
                    ExternalAccountSource::Adc => AdcBuilder::default()
                        .with_scopes([GCS_SCOPE])
                        .build_access_token_credentials()
                        .map_err(gcs_error),
                    ExternalAccountSource::File(path) => {
                        let bytes = std::fs::read(path).map_err(|e| {
                            gcs_error(anyhow::anyhow!(
                                "read {GCS_ENV_PREFIX}APPLICATION_CREDENTIALS ({}): {e}",
                                path.display()
                            ))
                        })?;
                        let json = serde_json::from_slice(&bytes).map_err(|e| {
                            gcs_error(anyhow::anyhow!("parse {}: {e}", path.display()))
                        })?;
                        ExternalAccountBuilder::new(json)
                            .with_scopes([GCS_SCOPE])
                            .build_access_token_credentials()
                            .map_err(gcs_error)
                    }
                }
            })
            .await?;
        let token = creds.access_token().await.map_err(gcs_error)?;
        Ok(Arc::new(GcpCredential {
            bearer: token.token,
        }))
    }
}

/// S3 error codes meaning the request's credentials are no good, which S3
/// answers with a **400** rather than 401/403 — so object_store reports them
/// as an opaque `Generic` error instead of `Unauthenticated`. The commonest is
/// an expired `AWS_SESSION_TOKEN` (e.g. one exported from an SSO login).
const S3_AUTH_ERROR_CODES: &[&str] = &["ExpiredToken", "InvalidToken", "TokenRefreshRequired"];

/// Mark a store error that is an S3 credential rejection in disguise (see
/// [`S3_AUTH_ERROR_CODES`]) as an [`AuthError`]; pass everything else through.
///
/// The status is crate-private in object_store, so the code is read from the
/// response body it folds into the message. A `HEAD` response has no body and
/// cannot be classified this way; a cache's first `GET` (a manifest read)
/// still is, and disables it for every op.
fn classify_store_error(e: object_store::Error) -> object_store::Error {
    match e {
        object_store::Error::Generic { store, source }
            if store == "S3" && has_s3_auth_code(&*source) =>
        {
            object_store::Error::Generic {
                store,
                source: Box::new(AuthError::new(source)),
            }
        }
        e => e,
    }
}

/// Whether any link of `e`'s chain carries an S3 error body whose `<Code>` is
/// one of [`S3_AUTH_ERROR_CODES`] — compared whole, so `ExpiredTokenFoo` or the
/// code merely appearing elsewhere in the message (an object key) does not
/// match.
fn has_s3_auth_code(e: &(dyn std::error::Error + 'static)) -> bool {
    let mut link = Some(e);
    while let Some(err) = link {
        let msg = err.to_string();
        let code = msg
            .split_once("<Code>")
            .and_then(|(_, rest)| rest.split_once("</Code>"))
            .map(|(code, _)| code);
        if code.is_some_and(|code| S3_AUTH_ERROR_CODES.contains(&code)) {
            return true;
        }
        link = err.source();
    }
    false
}

/// The kit's [`TransientCheck`](cache_objstore::TransientCheck) for the
/// `external_account` path: `google-cloud-auth` says itself whether a failure
/// may heal. Asked on every store's credential failures, where it has no
/// verdict on any other link.
fn gcp_transience(e: &(dyn std::error::Error + 'static)) -> Option<bool> {
    e.downcast_ref::<google_cloud_auth::errors::CredentialsError>()
        .map(google_cloud_auth::errors::CredentialsError::is_transient)
}

/// Wrap any error as an object_store GCS error.
fn gcs_error(source: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> object_store::Error {
    object_store::Error::Generic {
        store: "GCS",
        source: source.into(),
    }
}

/// Which `external_account` credential — if any — object_store's GCS builder
/// would choke on, and where to read it from.
///
/// `external_account` (workload identity federation, e.g. what
/// `google-github-actions/auth` writes in CI) is the one credential shape
/// object_store refuses to decode, so it has to be minted out-of-band. Which
/// file that is follows the same rule as every other setting: ambient mode looks
/// at the ADC object_store itself would load, scoped mode looks only at
/// `HEPH_GCS_APPLICATION_CREDENTIALS`. Without the second half, a scoped cache
/// pointed at a federated identity would fail inside object_store's parser with
/// no mention of the variable that selected the file.
fn external_account_source(env: &SchemeEnv) -> Option<ExternalAccountSource> {
    if env.scoped.is_empty() {
        let path = adc_credential_path()?;
        return is_external_account(&path).then_some(ExternalAccountSource::Adc);
    }
    let path = env.scoped.iter().find_map(|(key, value)| {
        // `split` lowercases and strips the prefix; object_store accepts the
        // name with or without its `google_` half, so both spellings arrive.
        matches!(
            key.as_str(),
            "application_credentials" | "google_application_credentials"
        )
        .then(|| PathBuf::from(value))
    })?;
    is_external_account(&path).then_some(ExternalAccountSource::File(path))
}

/// True when `path` holds an `external_account` credential file.
fn is_external_account(path: &Path) -> bool {
    read_adc_type(path).as_deref() == Some("external_account")
}

/// Resolve the ADC file the GCS builder would read: `GOOGLE_APPLICATION_CREDENTIALS`
/// if set, else the gcloud well-known location under `$HOME`. Mirrors
/// object_store's own resolution so detection matches what would actually load.
fn adc_credential_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("GOOGLE_APPLICATION_CREDENTIALS") {
        return Some(PathBuf::from(p));
    }
    let path = gcloud_adc_path()?;
    path.exists().then_some(path)
}

/// Where `gcloud auth application-default login` writes its credential.
fn gcloud_adc_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join(".config/gcloud/application_default_credentials.json"))
}

/// The command that renews the credential `builder` resolves, when that is a
/// user login gcloud wrote to `gcloud_adc`: `gcloud auth application-default
/// login`. Google refuses that login's refresh token once it expires or needs
/// re-authentication (`invalid_grant`), and logging in again rewrites the file.
///
/// Mirrors object_store 0.14's `GoogleCloudStorageBuilder::build`: a service
/// account (path or key) is taken before any ADC file, and the ADC file is
/// `ApplicationCredentials` or else the gcloud path. Any other credential —
/// a service account, a user login kept elsewhere, an unsigned store — gets no
/// remedy, since that command does not renew it. The caller does not ask when
/// gcloud writes elsewhere (`CLOUDSDK_CONFIG`).
fn gcloud_login_remedy(
    builder: &GoogleCloudStorageBuilder,
    gcloud_adc: &Path,
) -> Option<&'static str> {
    let get = |key| builder.get_config_value(&key);
    if get(GoogleConfigKey::ServiceAccount).is_some()
        || get(GoogleConfigKey::ServiceAccountKey).is_some()
        || config_on(get(GoogleConfigKey::SkipSignature))
    {
        return None;
    }
    let adc = get(GoogleConfigKey::ApplicationCredentials)
        .map_or_else(|| gcloud_adc.to_owned(), PathBuf::from);
    (adc == gcloud_adc && read_adc_type(&adc).as_deref() == Some("authorized_user"))
        .then_some("gcloud auth application-default login")
}

/// The command that renews the credential `builder` resolves, when that is the
/// Azure CLI's login (`az account get-access-token`): `az login`.
///
/// Mirrors object_store 0.14's `MicrosoftAzureBuilder::build`: the emulator
/// and an unsigned store use no login; an explicit `CredentialType` decides
/// outright; under `auto` (`resolve_credential_auto`) the CLI is the last
/// configured choice, after any key, token, SAS or service principal — each
/// taken when merely present, even empty, as object_store does.
fn azure_cli_login_remedy(builder: &MicrosoftAzureBuilder) -> Option<&'static str> {
    let get = |key| builder.get_config_value(&key);
    if config_on(get(AzureConfigKey::UseEmulator)) || config_on(get(AzureConfigKey::SkipSignature))
    {
        return None;
    }
    let cli = match get(AzureConfigKey::CredentialType).as_deref() {
        None | Some("auto") => {
            config_on(get(AzureConfigKey::UseAzureCli))
                && ![
                    AzureConfigKey::FabricSessionToken,
                    AzureConfigKey::Token,
                    AzureConfigKey::AccessKey,
                    AzureConfigKey::ClientId,
                    AzureConfigKey::SasKey,
                ]
                .into_iter()
                .any(|key| get(key).is_some())
        }
        Some(kind) => kind == "azure_cli",
    };
    cli.then_some("az login")
}

/// Read the `type` field of an ADC JSON file. Returns `None` if the file is
/// missing or unparseable — detection then falls through to object_store, which
/// surfaces its own error.
fn read_adc_type(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    json.get("type")?.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cache_objstore::{REQUEST_TIMEOUT, classify_credential_error, mark};
    use hplugin::cache_backend::CacheBackend;
    use object_store::RetryConfig;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn put(backend: &ObjStoreBackend, key: &str, data: &[u8]) {
        backend.write_small(key, data).await.expect("write_small");
    }

    async fn get(backend: &ObjStoreBackend, key: &str) -> Option<Vec<u8>> {
        backend.read_small(key).await.expect("read_small")
    }

    /// Credential provider that always fails with `err`, for any store's
    /// credential type.
    #[derive(Debug)]
    struct FailingCredentials<T>(fn() -> object_store::Error, std::marker::PhantomData<T>);

    #[async_trait]
    impl<T: std::fmt::Debug + Send + Sync + 'static> CredentialProvider for FailingCredentials<T> {
        type Credential = T;
        async fn get_credential(&self) -> object_store::Result<Arc<T>> {
            Err((self.0)())
        }
    }

    fn failing_credentials<T: std::fmt::Debug + Send + Sync + 'static>(
        err: fn() -> object_store::Error,
    ) -> Arc<dyn CredentialProvider<Credential = T>> {
        Arc::new(FailingCredentials(err, std::marker::PhantomData))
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

    /// An Azure Blob backend pointed at `endpoint` with a static account key,
    /// allowed `max_retries` — as `from_uri` builds it, with the retry budget
    /// left open so a test can see whether it is spent.
    fn azure_backend(endpoint: &str, max_retries: usize) -> ObjStoreBackend {
        let builder = MicrosoftAzureBuilder::new()
            .with_account("account")
            .with_container_name("container")
            .with_access_key("a2V5")
            .with_endpoint(endpoint.to_owned())
            .with_allow_http(true)
            .with_retry(RetryConfig {
                max_retries,
                ..Default::default()
            });
        let resolved = builder.clone().build().expect("build Azure store");
        test_backend(Arc::new(
            builder
                .with_credentials(auth_classifying(resolved.credentials(), gcp_transience))
                .build()
                .expect("build Azure store"),
        ))
    }

    /// A backend over `store` under `repo`, its store errors classified as
    /// [`assemble`] classifies them.
    fn test_backend(store: Arc<dyn ObjectStore>) -> ObjStoreBackend {
        ObjStoreBackend::over(store, ObjPath::from("repo"), None)
            .with_store_error_classifier(classify_store_error)
    }

    /// An S3 backend pointed at `endpoint` with static credentials, behind
    /// [`AuthClassifying`] as `from_uri` builds it.
    fn s3_backend(
        endpoint: &str,
        creds: Option<Arc<dyn CredentialProvider<Credential = object_store::aws::AwsCredential>>>,
    ) -> ObjStoreBackend {
        s3_backend_retrying(endpoint, creds, 0)
    }

    /// [`s3_backend`], allowed `max_retries`.
    fn s3_backend_retrying(
        endpoint: &str,
        creds: Option<Arc<dyn CredentialProvider<Credential = object_store::aws::AwsCredential>>>,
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
            builder = builder.with_credentials(auth_classifying(&creds, gcp_transience));
        }
        test_backend(Arc::new(builder.build().expect("build S3 store")))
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
        assert!(
            crate::engine::remote_cache::is_auth_failure(&e),
            "open_read: {e:#}"
        );
        let e = backend.list_names("k").await.expect_err("400");
        assert!(
            crate::engine::remote_cache::is_auth_failure(&e),
            "list: {e:#}"
        );
    }

    /// Any other 400 from S3 is not a credential problem and stays on the
    /// breaker's backoff.
    #[tokio::test]
    async fn another_s3_400_is_not_an_auth_failure() {
        let endpoint =
            canned_http_server("400 Bad Request", s3_error_body!("InvalidArgument")).await;
        let backend = s3_backend(&endpoint, None);
        let e = backend.open_read("k").await.err().expect("400");
        assert!(!crate::engine::remote_cache::is_auth_failure(&e), "{e:#}");
    }

    /// S3's own 403 arrives typed and needs no body.
    #[tokio::test]
    async fn an_s3_403_is_an_auth_failure() {
        let endpoint =
            canned_http_server("403 Forbidden", s3_error_body!("InvalidAccessKeyId")).await;
        let backend = s3_backend(&endpoint, None);
        let e = backend.exists("k").await.expect_err("403");
        assert!(crate::engine::remote_cache::is_auth_failure(&e), "{e:#}");
    }

    /// A refused S3 credential fetch (an STS web-identity exchange, the
    /// metadata endpoint) is an auth failure, as for GCS.
    #[tokio::test]
    async fn a_refused_s3_credential_is_an_auth_failure() {
        let creds = failing_credentials(|| object_store::Error::Generic {
            store: "S3",
            source: "Error performing AssumeRoleWithWebIdentity: 400 InvalidIdentityToken".into(),
        });
        // Never reached: the credential is fetched before the request is sent.
        let backend = s3_backend("http://127.0.0.1:9", Some(creds));
        let e = backend.exists("k").await.expect_err("credential fails");
        assert!(crate::engine::remote_cache::is_auth_failure(&e), "{e:#}");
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
        assert!(!crate::engine::remote_cache::is_auth_failure(
            &anyhow::Error::new(gcs)
        ));
    }

    /// A GCS backend whose credential provider fails with `err`, behind
    /// [`AuthClassifying`] as `from_uri` builds it. The credential is fetched
    /// before any request is sent, so this never reaches the network.
    fn gcs_backend_failing_with(err: fn() -> object_store::Error) -> ObjStoreBackend {
        let creds: GcpCredentialProvider = failing_credentials(err);
        let store = GoogleCloudStorageBuilder::new()
            .with_bucket_name("bucket")
            .with_credentials(auth_classifying(&creds, gcp_transience))
            .with_retry(RetryConfig {
                max_retries: 0,
                ..Default::default()
            })
            .build()
            .expect("build GCS store");
        test_backend(Arc::new(store))
    }

    /// The reported failure: an expired gcloud login is a 400 from the token
    /// endpoint, which object_store hands back as an opaque `Generic` error. It
    /// must reach the breaker as an auth failure, through every backend op.
    #[tokio::test]
    async fn a_refused_credential_is_an_auth_failure() {
        let backend = gcs_backend_failing_with(|| {
            gcs_error(anyhow::anyhow!(
                "Error performing token request: 400 Bad Request: invalid_grant (invalid_rapt)"
            ))
        });
        let e = backend.exists("k").await.expect_err("credential fails");
        assert!(
            crate::engine::remote_cache::is_auth_failure(&e),
            "exists: {e:#}"
        );
        assert!(
            format!("{e:#}").contains("invalid_rapt"),
            "cause kept: {e:#}"
        );
        let e = backend
            .open_read("k")
            .await
            .err()
            .expect("credential fails");
        assert!(
            crate::engine::remote_cache::is_auth_failure(&e),
            "open_read: {e:#}"
        );
        let e = backend.list_names("k").await.expect_err("credential fails");
        assert!(
            crate::engine::remote_cache::is_auth_failure(&e),
            "list: {e:#}"
        );
    }

    /// The warning for an expired gcloud login is one line: the token
    /// endpoint's own reason, not its multi-line JSON response, and the command
    /// that renews the login — not the cause chain with that response in it
    /// three times.
    #[tokio::test]
    async fn a_refused_gcloud_login_warns_with_its_reason_and_remedy() {
        let backend = gcs_backend_failing_with(|| {
            gcs_error(
                anyhow::anyhow!(
                    "Server returned non-2xx status code: 400 Bad Request: {{\n  \
                     \"error\": \"invalid_grant\",\n  \
                     \"error_description\": \"reauth related error (invalid_rapt)\",\n  \
                     \"error_uri\": \"https://support.google.com/a/answer/9368756\",\n  \
                     \"error_subtype\": \"invalid_rapt\"\n}}"
                )
                .context("Error performing POST https://accounts.google.com/o/oauth2/token")
                .context("Error performing token request"),
            )
        });
        let e = backend
            .open_read("k")
            .await
            .err()
            .expect("credential fails");
        assert_eq!(
            crate::engine::remote_cache::auth_warning("main", &e, Some(GCLOUD_LOGIN)),
            "remote cache \"main\": authentication failed (invalid_grant: reauth related \
             error (invalid_rapt)); builds continue without it for the rest of this run \
             (HEPH_LOG=debug shows the full error). To sign in again, run \
             `gcloud auth application-default login`",
        );

        // A refusal with no response body and no known remedy still says why.
        let backend =
            gcs_backend_failing_with(|| gcs_error(anyhow::anyhow!("401 Unauthorized: bad key")));
        let e = backend.exists("k").await.expect_err("credential fails");
        let msg = crate::engine::remote_cache::auth_warning("main", &e, backend.auth_remedy());
        assert!(msg.contains("401 Unauthorized: bad key);"), "{msg}");
        assert!(!msg.contains("sign in"), "{msg}");
    }

    /// S3 and Azure refuse with an XML document; the warning carries its code
    /// and message, whether the refusal is a 400 (an expired S3 session token)
    /// or a typed 401/403.
    #[tokio::test]
    async fn s3_and_azure_refusals_warn_with_the_servers_reason() {
        let warn = |e: &anyhow::Error| crate::engine::remote_cache::auth_warning("c", e, None);
        let reason = "authentication failed (ExpiredToken: The provided token has expired.);";

        let endpoint = canned_http_server("400 Bad Request", s3_error_body!("ExpiredToken")).await;
        let e = s3_backend(&endpoint, None)
            .open_read("k")
            .await
            .err()
            .expect("400");
        assert!(warn(&e).contains(reason), "{}", warn(&e));

        let endpoint = canned_http_server("403 Forbidden", s3_error_body!("ExpiredToken")).await;
        let e = s3_backend(&endpoint, None)
            .open_read("k")
            .await
            .err()
            .expect("403");
        assert!(warn(&e).contains(reason), "{}", warn(&e));

        let endpoint = canned_http_server("403 Forbidden", AZURE_AUTH_FAILED).await;
        let e = azure_backend(&endpoint, 0)
            .open_read("k")
            .await
            .err()
            .expect("403");
        assert!(crate::engine::remote_cache::is_auth_failure(&e), "{e:#}");
        assert!(
            warn(&e).contains(
                "authentication failed (AuthenticationFailed: Server failed to \
                 authenticate the request.);"
            ),
            "{}",
            warn(&e)
        );
    }

    /// A real object_store refusal whose body nothing parses: the rendered
    /// chain writes every frame whole, as `{:#}` does — object_store's error
    /// embeds its source, so the body repeats, since no renderer cuts a frame
    /// against its source's text — and the warning keeps it on one line.
    #[tokio::test]
    async fn an_unparsed_refusal_body_is_rendered_whole_on_one_line() {
        let endpoint = canned_http_server("403 Forbidden", "denied\nby policy").await;
        let e = s3_backend(&endpoint, None)
            .open_read("k")
            .await
            .err()
            .expect("403");
        let whole = format!("{e:#}").matches("by policy").count();
        assert!(whole > 1, "the chain no longer embeds the body: {e:#}");
        let chain = hcore::hmemoizer::chain_message(&e);
        assert_eq!(chain.matches("by policy").count(), whole, "{chain}");
        let msg = crate::engine::remote_cache::auth_warning("c", &e, None);
        assert!(!msg.contains('\n'), "{msg}");
        assert!(msg.contains("denied by policy"), "{msg}");
    }

    /// Azure's refusal of a request it could not authenticate.
    const AZURE_AUTH_FAILED: &str = "<?xml version=\"1.0\" encoding=\"utf-8\"?><Error>\
        <Code>AuthenticationFailed</Code>\
        <Message>Server failed to authenticate the request.</Message></Error>";

    /// A refused credential is asked once, on every store: retrying cannot
    /// change the answer. The retry budget is left open (3) so a retry would
    /// show, and a 503 proves the server counts the retries it is sent.
    #[tokio::test]
    async fn an_auth_refusal_is_sent_once_on_every_store() {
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
            assert!(
                crate::engine::remote_cache::is_auth_failure(&e),
                "S3 {status}: {e:#}"
            );
            assert_eq!(served.load(Ordering::Relaxed), 1, "S3 {status} retried");
        }
        for status in ["401 Unauthorized", "403 Forbidden"] {
            let (endpoint, served) = counting_http_server(status, AZURE_AUTH_FAILED).await;
            let e = azure_backend(&endpoint, 3)
                .open_read("k")
                .await
                .err()
                .expect("refused");
            assert!(
                crate::engine::remote_cache::is_auth_failure(&e),
                "Azure {status}: {e:#}"
            );
            assert_eq!(served.load(Ordering::Relaxed), 1, "Azure {status} retried");
        }

        let (endpoint, served) = counting_http_server("503 Service Unavailable", "").await;
        let _unavailable = s3_backend_retrying(&endpoint, None, 3).open_read("k").await;
        assert_eq!(served.load(Ordering::Relaxed), 4, "a 503 is retried");
    }

    const GCLOUD_LOGIN: &str = "gcloud auth application-default login";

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
        // A service account is taken before the ADC file; an unsigned store
        // uses no credential.
        for (key, value) in [
            (GoogleConfigKey::ServiceAccount, "/k/sa.json"),
            (GoogleConfigKey::ServiceAccountKey, "{}"),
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

    /// `az login` renews only the Azure CLI's credential, which object_store
    /// uses when told to, or when asked to and nothing it prefers is configured.
    #[test]
    fn azure_cli_login_remedy_needs_the_cli_to_be_the_credential() {
        let base = || MicrosoftAzureBuilder::new().with_account("a");
        let cli = || base().with_config(AzureConfigKey::UseAzureCli, "yes");
        assert_eq!(azure_cli_login_remedy(&cli()), Some("az login"));
        assert_eq!(azure_cli_login_remedy(&base()), None, "managed identity");
        let typed = |kind| base().with_config(AzureConfigKey::CredentialType, kind);
        assert_eq!(
            azure_cli_login_remedy(&typed("azure_cli")),
            Some("az login")
        );
        assert_eq!(
            azure_cli_login_remedy(&typed("auto").with_config(AzureConfigKey::UseAzureCli, "1")),
            Some("az login")
        );
        assert_eq!(
            azure_cli_login_remedy(
                &typed("managed_identity").with_config(AzureConfigKey::UseAzureCli, "true")
            ),
            None,
            "an explicit credential type wins over the CLI flag"
        );
        for (key, value) in [
            (AzureConfigKey::AccessKey, "a2V5"),
            // Present but empty is still taken, as object_store does.
            (AzureConfigKey::AccessKey, ""),
            (AzureConfigKey::Token, "bearer"),
            (AzureConfigKey::ClientId, "id"),
            (AzureConfigKey::SasKey, "sv=1"),
            (AzureConfigKey::FabricSessionToken, "t"),
            (AzureConfigKey::UseEmulator, "true"),
            (AzureConfigKey::SkipSignature, "1"),
        ] {
            assert_eq!(
                azure_cli_login_remedy(&cli().with_config(key, value)),
                None,
                "{key:?}={value:?} is taken before the CLI"
            );
        }
    }

    /// The remedy reaches the backend `from_uri` builds, from the environment
    /// it is given.
    #[test]
    fn from_uri_carries_the_azure_cli_remedy() {
        let env = |extra: &[(&str, &str)]| {
            [("AZURE_STORAGE_ACCOUNT_NAME", "a")]
                .iter()
                .chain(extra)
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect::<Vec<_>>()
        };
        let build = |extra: &[(&str, &str)]| {
            from_uri_with_env("az://c/repo", 4, &StoreOptions::default(), env(extra))
                .expect("build Azure backend")
        };
        assert_eq!(
            build(&[("AZURE_USE_AZURE_CLI", "true")]).auth_remedy(),
            Some("az login")
        );
        assert_eq!(build(&[]).auth_remedy(), None);
        let s3 = from_uri_with_env(
            "s3://b/repo",
            4,
            &StoreOptions::default(),
            env(&[("AWS_REGION", "us-east-1")]),
        )
        .expect("build S3 backend");
        assert_eq!(s3.auth_remedy(), None);
    }

    /// A token endpoint that could not be reached is an outage, not a refusal:
    /// it stays on the breaker's backoff.
    #[tokio::test]
    async fn an_unreachable_token_endpoint_is_not_an_auth_failure() {
        let backend = gcs_backend_failing_with(|| {
            gcs_error(object_store::client::HttpError::new(
                object_store::client::HttpErrorKind::Connect,
                std::io::Error::from(std::io::ErrorKind::ConnectionRefused),
            ))
        });
        let e = backend.exists("k").await.expect_err("credential fails");
        assert!(!crate::engine::remote_cache::is_auth_failure(&e), "{e:#}");
    }

    /// `google-cloud-auth` (the `external_account` path) says itself whether a
    /// failure is transient; that verdict is taken as-is.
    #[test]
    fn google_cloud_auth_transience_is_respected() {
        use google_cloud_auth::errors::CredentialsError;
        let transient = classify_credential_error(
            gcs_error(CredentialsError::from_msg(true, "sts unavailable")),
            gcp_transience,
        );
        assert!(!crate::engine::remote_cache::is_auth_failure(&mark(
            anyhow::Error::new(transient)
        )));
        let permanent = classify_credential_error(
            gcs_error(CredentialsError::from_msg(false, "invalid_grant")),
            gcp_transience,
        );
        assert!(crate::engine::remote_cache::is_auth_failure(&mark(
            anyhow::Error::new(permanent)
        )));
    }

    #[tokio::test]
    async fn memory_backend_streams_under_prefix() {
        let backend = from_uri("memory:///repo-a", 10, &StoreOptions::default()).expect("backend");
        assert!(!backend.exists("k/v").await.expect("exists"));
        assert!(get(&backend, "k/v").await.is_none());

        put(&backend, "k/v", b"hello").await;
        assert!(backend.exists("k/v").await.expect("exists"));
        assert_eq!(get(&backend, "k/v").await.expect("present"), b"hello");
    }

    #[tokio::test]
    async fn file_backend_streams() {
        let dir = tempfile::tempdir().expect("tempdir");
        let uri = format!("file://{}", dir.path().display());
        let backend = from_uri(&uri, 10, &StoreOptions::default()).expect("backend");
        put(&backend, "a/b/c", b"payload").await;
        assert_eq!(get(&backend, "a/b/c").await.expect("present"), b"payload");
    }

    fn write_adc(dir: &std::path::Path, body: &str) -> PathBuf {
        let path = dir.join("adc.json");
        std::fs::write(&path, body).expect("write adc");
        path
    }

    #[test]
    fn read_adc_type_classifies_external_account() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Minified, single-line — the exact shape google-github-actions/auth
        // writes and that object_store fails to decode.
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

    /// Regression guard for the bug this fix closes: s3/azure/http used to
    /// build via the generic `parse_url_opts` path, which has no string
    /// `ConfigKey` for retry_timeout/max_retries, so all three silently fell
    /// back to `RetryConfig::default()` (10 retries / 180s) instead of
    /// [`retry_config()`] — the same policy GCS gets via its dedicated
    /// builder. Every layer down to `RetryConfig` derives `Debug`, so
    /// Debug-formatting the built store (through the `dyn ObjectStore` trait
    /// object, itself `Debug`) surfaces the value without a public getter.
    ///
    /// Deliberately routes through [`from_uri`] itself,
    /// not a hand-built store — a hand-built one would still pass if a
    /// future edit dropped `.with_retry(retry_config())` from the actual
    /// match arm. And deliberately never embeds the Debug string in an
    /// assertion message: `from_uri` folds the live process environment into
    /// these builders, so any real `AWS_*` credentials in scope end up inside
    /// the store — printing its Debug output on failure would risk leaking
    /// them into CI logs, even though `AwsCredential`'s `Debug` impl currently
    /// redacts secrets. This repo's CI no longer supplies any: the build cache
    /// moved from sccache, which needed `AWS_ACCESS_KEY_ID` /
    /// `AWS_SECRET_ACCESS_KEY`, to kache, which reads its own
    /// `KACHE_S3_ACCESS_KEY` / `KACHE_S3_SECRET_KEY` that these builders do not
    /// look at. Keep the practice regardless — it costs nothing, and it is one
    /// `AWS_PROFILE` in a developer's shell away from mattering again.
    fn assert_wires_retry_config(store: &dyn ObjectStore, scheme: &str) {
        let debug = format!("{store:?}");
        let want = retry_config();
        assert!(
            debug.contains(&format!("max_retries: {}", want.max_retries)),
            "{scheme} store missing retry_config()'s max_retries wiring"
        );
        assert!(
            !debug.contains("max_retries: 10"),
            "{scheme} store still carries object_store's RetryConfig::default() (max_retries: 10)"
        );
    }

    #[test]
    fn s3_scheme_wires_retry_config_not_object_store_default() {
        let backend =
            from_uri("s3://some-bucket/prefix", 10, &StoreOptions::default()).expect("backend");
        assert_wires_retry_config(&**backend.store(), "S3");
    }

    #[test]
    fn azure_scheme_wires_retry_config_not_object_store_default() {
        let backend = from_uri(
            "abfss://some-container@some-account.dfs.core.windows.net/prefix",
            10,
            &StoreOptions::default(),
        )
        .expect("backend");
        assert_wires_retry_config(&**backend.store(), "Azure");
    }

    /// A custom endpoint has to reach the built client, not just the builder:
    /// object_store folds it into `S3Config::bucket_endpoint`, which is what
    /// every request URL is built from. Same Debug-introspection trick (and the
    /// same never-print-the-string rule) as [`assert_wires_retry_config`].
    #[test]
    fn s3_endpoint_and_region_reach_the_built_store() {
        let backend = from_uri(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                endpoint: Some("https://accountid.r2.cloudflarestorage.com"),
                region: Some("auto"),
                cache_env_prefix: None,
                ..Default::default()
            },
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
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

    /// A plaintext endpoint (a local MinIO, a test double) is otherwise refused
    /// by object_store's `allow_http` guard on the first request — writing
    /// `http://` in the config is the opt-in, so nothing else has to be set.
    #[test]
    fn s3_http_endpoint_opts_into_plaintext() {
        let backend = from_uri(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                endpoint: Some("http://localhost:9000"),
                region: None,
                cache_env_prefix: None,
                ..Default::default()
            },
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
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
    /// scheme actually written, so a typo elsewhere can't silently downgrade a
    /// TLS connection.
    #[test]
    fn s3_https_endpoint_leaves_plaintext_blocked() {
        let backend = from_uri(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                endpoint: Some("https://accountid.r2.cloudflarestorage.com"),
                region: None,
                cache_env_prefix: None,
                ..Default::default()
            },
        )
        .expect("backend");
        assert!(
            !format!("{:?}", backend.store()).contains("allow_http: Parsed(true)"),
            "an https:// endpoint must leave plaintext HTTP blocked"
        );
    }

    /// Endpoint/region are S3-only. On any other scheme they are a config
    /// mistake, and silently dropping them would leave the cache pointed
    /// somewhere the config does not say — fail at startup, naming the field.
    #[test]
    fn endpoint_or_region_on_a_non_s3_scheme_is_rejected() {
        for uri in [
            "gs://some-bucket/prefix",
            "abfss://some-container@some-account.dfs.core.windows.net/prefix",
            "https://example.com/prefix",
            "memory:///repo-a",
        ] {
            let err = from_uri(
                uri,
                10,
                &StoreOptions {
                    endpoint: Some("https://example.invalid"),
                    region: None,
                    cache_env_prefix: None,
                    ..Default::default()
                },
            )
            .err()
            .expect("endpoint on a non-s3 scheme must not be accepted");
            let msg = format!("{err:#}");
            assert!(msg.contains("endpoint") && msg.contains(uri), "{msg}");

            let err = from_uri(
                uri,
                10,
                &StoreOptions {
                    endpoint: None,
                    region: Some("auto"),
                    cache_env_prefix: None,
                    ..Default::default()
                },
            )
            .err()
            .expect("region on a non-s3 scheme must not be accepted");
            assert!(format!("{err:#}").contains("region"), "{err:#}");
        }
    }

    #[test]
    fn http_scheme_wires_retry_config_not_object_store_default() {
        let backend =
            from_uri("http://example.com/prefix", 10, &StoreOptions::default()).expect("backend");
        assert_wires_retry_config(&**backend.store(), "HTTP");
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

    /// Env pairs, spelled the way a shell would.
    fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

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

    /// `HEPH_S3_` is heph's own namespace, so a name the store does not know is
    /// a typo, not an unrelated variable. Silently skipping it — the only
    /// option for the ambient environment — would surface much later as a
    /// missing credential with nothing pointing at the misspelling.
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

        // Every scheme's namespace validates against its own store's keys: an
        // Azure setting is not an S3 setting.
        assert!(
            SchemeEnv::split::<AmazonS3ConfigKey>(
                &[S3_ENV_PREFIX],
                env(&[("HEPH_S3_ACCOUNT_NAME", "not-an-s3-setting")])
            )
            .is_err()
        );
        for (prefix, name) in [
            (GCS_ENV_PREFIX, "HEPH_GCS_NOPE"),
            (AZURE_ENV_PREFIX, "HEPH_AZURE_NOPE"),
            (HTTP_ENV_PREFIX, "HEPH_HTTP_NOPE"),
        ] {
            let one = env(&[(name, "x")]);
            let rejected = match prefix {
                GCS_ENV_PREFIX => SchemeEnv::split::<GoogleConfigKey>(&[prefix], one).is_err(),
                AZURE_ENV_PREFIX => SchemeEnv::split::<AzureConfigKey>(&[prefix], one).is_err(),
                _ => SchemeEnv::split::<ClientConfigKey>(&[prefix], one).is_err(),
            };
            assert!(rejected, "{name} must be rejected");
        }
    }

    /// A bare `HEPH_S3_` with nothing after it names no setting at all.
    #[test]
    fn a_bare_prefix_is_rejected() {
        assert!(
            SchemeEnv::split::<AmazonS3ConfigKey>(&[S3_ENV_PREFIX], env(&[("HEPH_S3_", "x")]))
                .is_err()
        );
    }

    /// Environment variable names are conventionally uppercase but nothing
    /// enforces it; a lowercase spelling must not fall through to the ambient
    /// side, where it would be silently ignored *and* leave the real
    /// credentials in play.
    #[test]
    fn the_prefix_matches_case_insensitively() {
        let split = SchemeEnv::split::<AmazonS3ConfigKey>(
            &[S3_ENV_PREFIX],
            env(&[("heph_s3_access_key_id", "scoped")]),
        )
        .expect("split");
        assert_eq!(split.scoped, env(&[("access_key_id", "scoped")]));
    }

    /// A short name cannot be indexed at the prefix length, and a multi-byte
    /// first character cannot be sliced there at all.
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
    /// environment (an untargeted `TIMEOUT` must not chop a multi-GiB
    /// transfer), and the scoped namespace outranks both — it is an explicit
    /// statement about this cache.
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
            opts[last].1, "42s",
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

    /// The reported bug, end to end: the shell holds real AWS credentials for
    /// the rules being built, and the cache lives in R2. The store must sign
    /// with the heph key — and must *not* carry the ambient session token,
    /// which would make every request fail a signature it never issued.
    #[test]
    fn s3_scoped_env_replaces_ambient_aws_credentials() {
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
                ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
                ("AWS_SESSION_TOKEN", "ambient-session-token"),
                ("HEPH_S3_ACCESS_KEY_ID", "SCOPEDKEYID"),
                ("HEPH_S3_SECRET_ACCESS_KEY", "scoped-secret"),
            ]),
        )
        .expect("backend");
        // Same never-print-the-Debug-string rule as `assert_wires_retry_config`:
        // `AwsCredential`'s Debug redacts the secret but not the key id.
        let debug = format!("{:?}", backend.store());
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

    /// Control for the above: with no `HEPH_S3_*` set, the ambient AWS
    /// environment is still exactly what configures the store.
    #[test]
    fn s3_ambient_aws_credentials_still_configure_the_store() {
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
                ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
                ("AWS_SESSION_TOKEN", "ambient-session-token"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(debug.contains("AMBIENTKEYID"));
        assert!(
            debug.contains("token: Some"),
            "an ambient session token belongs to the ambient credential set"
        );
    }

    /// The endpoint is how an `s3://` URI reaches a non-AWS service, so it has
    /// to be settable from the namespace too — a machine whose cache endpoint
    /// is not the repo's business.
    #[test]
    fn s3_scoped_env_can_redirect_the_endpoint() {
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("AWS_ENDPOINT_URL", "https://ambient.invalid"),
                ("HEPH_S3_ENDPOINT_URL", "https://scoped.invalid"),
                ("HEPH_S3_REGION", "auto"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("https://scoped.invalid/some-bucket"),
            "the scoped endpoint never reached the S3 client's request URL"
        );
        assert!(!debug.contains("ambient.invalid"));
        assert!(debug.contains("auto"));
    }

    /// The config file is the repo's own statement of where its cache lives, so
    /// it outranks the environment — the scoped namespace included.
    #[test]
    fn config_endpoint_outranks_the_scoped_env() {
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                endpoint: Some("https://from-config.invalid"),
                region: None,
                cache_env_prefix: None,
                ..Default::default()
            },
            env(&[("HEPH_S3_ENDPOINT_URL", "https://scoped.invalid")]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("https://from-config.invalid/some-bucket"),
            "the config endpoint must outrank a scoped one"
        );
        assert!(!debug.contains("scoped.invalid"));
    }

    #[test]
    fn azure_scoped_env_replaces_the_ambient_endpoint() {
        let backend = from_uri_with_env(
            "abfss://some-container@some-account.dfs.core.windows.net/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
                ("HEPH_AZURE_ENDPOINT", "https://scoped.invalid"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("scoped.invalid"),
            "the HEPH_AZURE_ endpoint never reached the Azure client"
        );
        assert!(!debug.contains("ambient.invalid"));
    }

    #[test]
    fn http_scoped_env_reaches_the_built_store() {
        let backend = from_uri_with_env(
            "https://example.com/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("PROXY_URL", "http://ambient.invalid:3128"),
                ("HEPH_HTTP_PROXY_URL", "http://scoped.invalid:3128"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("scoped.invalid:3128"),
            "the HEPH_HTTP_ proxy never reached the HTTP client"
        );
        assert!(!debug.contains("ambient.invalid"));
    }

    /// GCS's ambient path is object_store's own `from_env`, which reads the
    /// process environment; the scoped path must not, so a `HEPH_GCS_*`
    /// credential has to configure the store on its own.
    #[test]
    fn gcs_scoped_env_configures_the_store() {
        let backend = from_uri_with_env(
            "gs://some-bucket/prefix",
            10,
            &StoreOptions::default(),
            env(&[("HEPH_GCS_BEARER_TOKEN", "scoped-bearer-token")]),
        )
        .expect("backend");
        assert!(
            format!("{:?}", backend.store()).contains("scoped-bearer-token"),
            "the HEPH_GCS_ bearer token never reached the GCS client"
        );
        assert_eq!(backend.prefix().as_ref(), "prefix");
    }

    /// `external_account` is the one credential shape object_store cannot
    /// decode, so it is minted out-of-band — and in scoped mode the file to
    /// mint it from is the scoped one, never the ambient ADC.
    #[test]
    fn external_account_source_follows_the_scoped_namespace() {
        let dir = tempfile::tempdir().expect("tempdir");
        let federated = write_adc(dir.path(), r#"{"type": "external_account"}"#);
        let scoped = SchemeEnv::split::<GoogleConfigKey>(
            &[GCS_ENV_PREFIX],
            env(&[(
                "HEPH_GCS_APPLICATION_CREDENTIALS",
                &federated.to_string_lossy(),
            )]),
        )
        .expect("split");
        assert_eq!(
            external_account_source(&scoped),
            Some(ExternalAccountSource::File(federated))
        );

        // A service-account key is decodable by object_store itself — no
        // out-of-band provider, or the native path would be bypassed for a
        // credential type that works.
        let sa = dir.path().join("sa.json");
        std::fs::write(&sa, r#"{"type": "service_account"}"#).expect("write");
        let scoped = SchemeEnv::split::<GoogleConfigKey>(
            &[GCS_ENV_PREFIX],
            env(&[("HEPH_GCS_APPLICATION_CREDENTIALS", &sa.to_string_lossy())]),
        )
        .expect("split");
        assert_eq!(external_account_source(&scoped), None);

        // Scoped, but saying nothing about credentials: the ambient ADC is out
        // of scope, so there is nothing to mint from.
        let scoped = SchemeEnv::split::<GoogleConfigKey>(
            &[GCS_ENV_PREFIX],
            env(&[("HEPH_GCS_BUCKET", "b")]),
        )
        .expect("split");
        assert_eq!(external_account_source(&scoped), None);
    }

    /// A shell variable can only spell `[A-Za-z0-9_]`, so every other character
    /// in a cache name has to flatten to `_` — otherwise a cache named
    /// `build-cache` would have a namespace nobody can set.
    #[test]
    fn cache_env_prefix_flattens_a_name_to_something_a_shell_can_spell() {
        assert_eq!(cache_env_prefix("r2"), "HEPH_CACHE_R2_");
        assert_eq!(cache_env_prefix("build-cache"), "HEPH_CACHE_BUILD_CACHE_");
        assert_eq!(cache_env_prefix("eu.west"), "HEPH_CACHE_EU_WEST_");
        assert_eq!(cache_env_prefix("Café"), "HEPH_CACHE_CAF__");
        assert_eq!(cache_env_prefix(""), "HEPH_CACHE__");
    }

    /// The whole point of the per-cache namespace: two `s3://` caches in two
    /// accounts, each signing with its own key, from one shell.
    #[test]
    fn each_cache_reads_its_own_namespace() {
        let shell = env(&[
            ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
            ("AWS_SECRET_ACCESS_KEY", "ambient-secret"),
            ("HEPH_CACHE_R2_ACCESS_KEY_ID", "R2KEYID"),
            ("HEPH_CACHE_R2_SECRET_ACCESS_KEY", "r2-secret"),
            ("HEPH_CACHE_CORP_ACCESS_KEY_ID", "CORPKEYID"),
            ("HEPH_CACHE_CORP_SECRET_ACCESS_KEY", "corp-secret"),
        ]);
        for (cache, want, other) in [
            ("r2", "R2KEYID", "CORPKEYID"),
            ("corp", "CORPKEYID", "R2KEYID"),
        ] {
            let prefix = cache_env_prefix(cache);
            let backend = from_uri_with_env(
                "s3://some-bucket/prefix",
                10,
                &StoreOptions {
                    cache_env_prefix: Some(&prefix),
                    ..Default::default()
                },
                shell.clone(),
            )
            .expect("backend");
            // Never printed: `AwsCredential`'s Debug redacts the secret but not
            // the key id.
            let debug = format!("{:?}", backend.store());
            assert!(
                debug.contains(want),
                "cache `{cache}` did not read its own namespace"
            );
            assert!(
                !debug.contains(other),
                "cache `{cache}` read another cache's key"
            );
            assert!(!debug.contains("AMBIENTKEYID"));
        }
    }

    /// Specificity decides, and only the winner applies: naming this cache beats
    /// naming its kind, which beats the ambient environment. The loser does not
    /// contribute leftovers — that is the same atomicity rule that keeps a
    /// session token from riding along with a static key pair.
    #[test]
    fn the_most_specific_namespace_takes_the_store_alone() {
        let prefix = cache_env_prefix("r2");
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                cache_env_prefix: Some(&prefix),
                ..Default::default()
            },
            env(&[
                ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
                ("AWS_SESSION_TOKEN", "ambient-session-token"),
                ("HEPH_S3_ACCESS_KEY_ID", "KINDKEYID"),
                ("HEPH_S3_SESSION_TOKEN", "kind-session-token"),
                ("HEPH_CACHE_R2_ACCESS_KEY_ID", "CACHEKEYID"),
                ("HEPH_CACHE_R2_SECRET_ACCESS_KEY", "cache-secret"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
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
        let prefix = cache_env_prefix("corp");
        let backend = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                cache_env_prefix: Some(&prefix),
                ..Default::default()
            },
            env(&[
                ("AWS_ACCESS_KEY_ID", "AMBIENTKEYID"),
                ("HEPH_S3_ACCESS_KEY_ID", "KINDKEYID"),
                ("HEPH_S3_SECRET_ACCESS_KEY", "kind-secret"),
                ("HEPH_CACHE_R2_ACCESS_KEY_ID", "OTHERCACHEKEYID"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(debug.contains("KINDKEYID"));
        assert!(!debug.contains("OTHERCACHEKEYID"));
        assert!(!debug.contains("AMBIENTKEYID"));
    }

    /// The namespace is heph's whichever prefix it arrived under, so a typo in
    /// the per-cache one is caught the same way.
    #[test]
    fn an_unknown_setting_in_a_cache_namespace_is_rejected() {
        let prefix = cache_env_prefix("r2");
        let err = from_uri_with_env(
            "s3://some-bucket/prefix",
            10,
            &StoreOptions {
                cache_env_prefix: Some(&prefix),
                ..Default::default()
            },
            env(&[("HEPH_CACHE_R2_ACCES_KEY_ID", "typo")]),
        )
        .err()
        .expect("a typo in the cache namespace must not be ignored");
        assert!(
            format!("{err:#}").contains("HEPH_CACHE_R2_ACCES_KEY_ID"),
            "{err:#}"
        );
    }
}
