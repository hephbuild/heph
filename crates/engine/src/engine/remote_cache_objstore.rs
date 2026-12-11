//! [`CacheBackend`] backed by the `object_store` crate. A single backend
//! type serves every supported URI scheme — `s3://`, `gs://`, `az://`,
//! `http(s)://`, `memory://`, `file://`. GCS, S3, Azure, and HTTP each go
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
//! All transfers are streamed: a read copies the object's byte stream into the
//! host's file, and a write goes through object_store's multipart [`BufWriter`],
//! so a blob is never held whole in memory. The backend bounds both directions'
//! stalls itself (an [`InactivityReader`] on a read, [`BLOB_WRITE_STALL_TIMEOUT`]
//! per write), and types a refused credential as [`BackendFailure::AUTH`].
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
use enclose::enclose;
use futures::TryStreamExt;
use google_cloud_auth::credentials::external_account::Builder as ExternalAccountBuilder;
use google_cloud_auth::credentials::{AccessTokenCredentials, Builder as AdcBuilder};
use hplugin::cache_backend::{BackendFailure, CacheBackend};
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey};
use object_store::azure::{AzureConfigKey, MicrosoftAzureBuilder};
use object_store::buffered::BufWriter;
use object_store::client::{HttpClient, HttpConnector};
use object_store::gcp::{
    GcpCredential, GcpCredentialProvider, GoogleCloudStorageBuilder, GoogleConfigKey,
};
use object_store::http::HttpBuilder;
use object_store::limit::LimitStore;
use object_store::{
    ClientConfigKey, ClientOptions, CredentialProvider, ObjectStore, ObjectStoreExt,
    ObjectStoreScheme, RetryConfig, parse_url_opts, path::Path as ObjPath,
};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWriteExt as _, ReadBuf};
use tokio::sync::OnceCell;
use tokio::time::{Instant, Sleep, sleep};
use tokio_util::io::StreamReader;
use url::Url;

/// OAuth scope for read/write access to GCS objects — what a remote cache needs.
const GCS_SCOPE: &str = "https://www.googleapis.com/auth/devstorage.read_write";

// Liveness for a cache transfer.
//
// object_store's GCS/S3 client is HTTP/1.1 (its `ClientOptions` default is
// `http1_only`), so there is no HTTP/2 keep-alive ping to detect a dead or
// trickling peer — the only liveness knob that actually applies is the
// per-request timeout. A *disabled* timeout (a previous attempt at supporting
// multi-GiB blobs) is therefore unsafe: a stalled or pathologically slow
// connection is never reset and the transfer hangs indefinitely.
//
// So we keep the timeout FINITE but generous — enough for a large blob on a
// healthy link, while a genuinely stuck attempt is aborted and object_store
// resumes from the current offset via a `Range` request on a fresh connection
// (usually fast). During a transfer, [`InactivityReader`] adds a tighter bound:
// if no bytes arrive for `INACTIVITY_TIMEOUT`, the read fails fast rather than
// waiting out the whole request timeout.

/// Per-request (per-attempt) timeout. Lifted well above object_store's 30s
/// default so a large blob isn't chopped mid-body, but finite so a stalled or
/// trickling connection is eventually reset and resumed.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Abort a transfer that delivers no bytes for this long — catches a stall
/// without waiting out the full [`REQUEST_TIMEOUT`].
const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(60);

/// HTTP connector that replaces object_store's HTTP/1.1-only client with a
/// reqwest client that negotiates HTTP/2 via ALPN and gracefully falls back to
/// HTTP/1.1 — matching the Go client, and honoring `HTTP(S)_PROXY`/`NO_PROXY`
/// from the environment.
///
/// Why: object_store's `ClientOptions` defaults to `http1_only` and offers no
/// ALPN-negotiate mode (only force-h1 or force-h2-prior-knowledge). Under a wide
/// `//...` fan-out that opens a request per cache artifact, HTTP/1.1 needs a
/// fresh TCP+TLS connection per concurrent request; they pile up (TIME_WAIT /
/// ephemeral-port / conntrack exhaustion) until new connects time out ("error
/// sending request"). HTTP/2 multiplexes every request onto a handful of
/// connections. object_store lets us swap the client via `with_http_connector`.
#[derive(Debug)]
struct NegotiatingConnector;

impl HttpConnector for NegotiatingConnector {
    fn connect(&self, _options: &ClientOptions) -> object_store::Result<HttpClient> {
        // reqwest's rustls backend uses the process-default crypto provider.
        ensure_rustls_provider_installed();
        // Default builder = ALPN offering h2 + http/1.1 (server picks), env
        // proxies honored, no gzip/brotli features so blobs aren't decompressed.
        //
        // `http2_adaptive_window` grows the HTTP/2 flow-control window under load
        // (like Go's client). Without it, multiplexing every transfer over one
        // connection would throttle aggregate throughput on a fixed 64 KiB
        // window — the very reason object_store defaults to HTTP/1.1. With it, we
        // get h2's few-connections benefit *and* full throughput.
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .http2_adaptive_window(true)
            .build()
            .map_err(|e| object_store::Error::Generic {
                store: "remote-cache",
                source: Box::new(e),
            })?;
        Ok(HttpClient::new(client))
    }
}

/// Retry budget for the explicit store builders. The default (10 retries /
/// 180s elapsed) is sized for small objects; a genuine reset deep into a
/// multi-GiB transfer would hit the 180s elapsed cap and fail despite using a
/// single retry. Widen it so resume-via-`Range` has room.
///
/// object_store's retry clock (`retry.rs`) starts once per logical GET and
/// keeps running across every mid-stream `Range`-resume attempt — it is not
/// reset per attempt. `retry_timeout` therefore has to cover a *whole*
/// transfer's retry chain, not one [`REQUEST_TIMEOUT`] attempt: setting it
/// equal to (or below) `REQUEST_TIMEOUT` means the very first attempt on a
/// large/slow blob exhausts the retry clock at the same moment it hits the
/// per-request timeout, leaving zero budget for the resume retries
/// `max_retries` promises. Keep this several multiples of `REQUEST_TIMEOUT`
/// (a guard test enforces the margin) — still comfortably under GCS's ~1h
/// token lifetime.
fn retry_config() -> RetryConfig {
    RetryConfig {
        max_retries: 20,
        retry_timeout: Duration::from_secs(30 * 60),
        ..Default::default()
    }
}

/// Fold `opts` onto `$builder::new().with_url($url)` exactly as
/// `object_store::parse_url_opts`'s internal `builder_opts!` macro does: each
/// `(key, value)` that parses as the builder's own `ConfigKey` is applied via
/// `with_config`, everything else (most of the process environment) is
/// silently skipped. A macro rather than a generic fn because
/// `AmazonS3Builder`/`MicrosoftAzureBuilder`/`HttpBuilder` share no common
/// trait for `with_config`/`ConfigKey` — `parse_url_opts` hits the same wall
/// and works around it the same way.
macro_rules! build_with_opts {
    ($builder:ty, $url:expr, $opts:expr) => {
        $opts.into_iter().fold(
            <$builder>::new().with_url($url.to_string()),
            |builder, (key, value): (String, String)| match key.to_ascii_lowercase().parse() {
                Ok(k) => builder.with_config(k, value),
                Err(_) => builder,
            },
        )
    };
}

/// Extra options fed to [`parse_url_opts`] for networked schemes (s3/azure/http):
/// a finite request timeout above object_store's 30s default. GCS does not use
/// this path — it goes through [`NegotiatingConnector`]. Local schemes (`file`,
/// `memory`) have no HTTP client and reject client config keys, so they get
/// nothing.
fn transfer_opts(scheme: &str) -> Vec<(String, String)> {
    match scheme {
        "file" | "memory" => Vec::new(),
        _ => vec![(
            "timeout".to_string(),
            format!("{}s", REQUEST_TIMEOUT.as_secs()),
        )],
    }
}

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

/// The environment one store builder should see, split by whether it was aimed
/// at heph.
///
/// Three sources can describe a store, in order of how specifically they name
/// it: this one cache (`HEPH_CACHE_<NAME>_*`), any cache of this kind
/// (`HEPH_S3_*` and friends), and the ambient cloud environment. **The most
/// specific source that says anything configures the store, alone** — the
/// sources never merge, not even with each other.
///
/// That is deliberate, because a credential set is atomic. Merging per key
/// would let an `AWS_SESSION_TOKEN` left over from an SSO login ride along with
/// a `HEPH_S3_ACCESS_KEY_ID` / `HEPH_S3_SECRET_ACCESS_KEY` pair meant for R2,
/// signing every request with a token that key never issued — a 403 with no
/// trace of its cause in either the config or the variables the user set. So
/// naming one setting in a namespace means naming all of them there, which is
/// the point: the cache's credentials stop being a function of whatever else
/// the shell happens to carry.
///
/// The config file's `endpoint`/`region` (see [`StoreOptions`]) still win over
/// all three — they are the repo's own statement of where its cache lives.
#[derive(Debug, Default)]
struct SchemeEnv {
    /// `HEPH_<KIND>_*` entries: prefix stripped, name lowercased, each already
    /// validated against the builder's own `ConfigKey`.
    scoped: Vec<(String, String)>,
    /// Everything else, verbatim — the ambient environment the builder's own
    /// `from_env` would read. Empty whenever `scoped` is not.
    ambient: Vec<(String, String)>,
}

impl SchemeEnv {
    /// Split `env` around `prefixes` — most specific first — rejecting a scoped
    /// name the builder does not know.
    ///
    /// `K` is the builder's own config-key type, whose `FromStr` decides what is
    /// a real setting. Unlike the ambient environment — where most variables
    /// have nothing to do with object storage and silently skipping them is the
    /// only option — every `prefixes` entry is heph's namespace, so a name that
    /// does not parse is a typo. Failing here names it at engine startup instead
    /// of surfacing later as an unexplained missing credential. A typo is
    /// rejected even in a namespace this store ends up not using: it is still a
    /// mistake, and reporting it only once a *different* variable is unset would
    /// be the worst of both.
    fn split<K: std::str::FromStr>(
        prefixes: &[&str],
        env: impl IntoIterator<Item = (String, String)>,
    ) -> anyhow::Result<Self> {
        // One bucket per namespace, in the order given — most specific first.
        let mut buckets: Vec<(&str, Vec<(String, String)>)> = prefixes
            .iter()
            .map(|prefix| (*prefix, Vec::new()))
            .collect();
        let mut ambient = Vec::new();
        for (name, value) in env {
            let matched = buckets.iter_mut().find_map(|(prefix, bucket)| {
                let rest = strip_prefix_ascii_case(&name, prefix)?;
                Some((*prefix, rest.to_ascii_lowercase(), bucket))
            });
            let Some((prefix, key, bucket)) = matched else {
                ambient.push((name, value));
                continue;
            };
            if key.parse::<K>().is_err() {
                anyhow::bail!(
                    "unknown remote cache setting `{name}`: `{prefix}` is heph's own \
                     namespace, and `{key}` is not a setting this store understands"
                );
            }
            bucket.push((key, value));
        }
        // The most specific namespace that says anything takes the store; the
        // ambient environment only survives if none of them did.
        let scoped = buckets
            .into_iter()
            .map(|(_, bucket)| bucket)
            .find(|bucket| !bucket.is_empty())
            .unwrap_or_default();
        if !scoped.is_empty() {
            ambient.clear();
        }
        Ok(Self { scoped, ambient })
    }

    /// The `(key, value)` list to fold onto a builder. Order *is* precedence,
    /// since `with_config` overwrites: the ambient environment first, then
    /// heph's fixed transfer settings — so a stray `TIMEOUT` in the environment,
    /// aimed at nothing in particular, cannot chop a multi-GiB transfer — then
    /// the scoped namespace last, because `HEPH_<KIND>_TIMEOUT` *is* aimed at
    /// this cache and gets the last word.
    fn opts(self, scheme: &str) -> Vec<(String, String)> {
        self.ambient
            .into_iter()
            .chain(transfer_opts(scheme))
            .chain(self.scoped)
            .collect()
    }
}

/// `str::strip_prefix`, case-insensitive over ASCII. Environment variable names
/// are conventionally uppercase, but nothing enforces it and a lowercase
/// `heph_s3_access_key_id` should not silently become an ambient variable.
fn strip_prefix_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    // `split_at_checked` rather than indexing: a name shorter than the prefix,
    // or one whose first character is multi-byte, has no boundary there.
    let (head, rest) = s.split_at_checked(prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then_some(rest)
}

/// Per-cache connection settings that have no place in the cache URI, from
/// `caches: { <name>: { endpoint, region } }`.
///
/// Both are S3-only: they exist to point an `s3://bucket/prefix` cache at an
/// S3-compatible service that is not AWS (Cloudflare R2, MinIO, Ceph, …), where
/// the URI still names the bucket and the prefix and the endpoint names the host
/// to talk to. Setting either on any other scheme is rejected by
/// [`ObjStoreBackend::from_uri`] rather than silently ignored.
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

/// One remote object store plus the path prefix carved out of its URI. Object
/// keys handed to [`CacheBackend`] are joined under `prefix`, so two
/// repos can share a bucket by pointing at distinct prefixes (`s3://b/repo-a`,
/// `s3://b/repo-b`).
pub struct ObjStoreBackend {
    store: Arc<dyn ObjectStore>,
    prefix: ObjPath,
    /// See [`ObjStoreBackend::auth_remedy`].
    remedy: Option<&'static str>,
}

impl ObjStoreBackend {
    /// Build a backend from a cache URI. Pure/synchronous — constructs the
    /// client only; no network or credential validation happens here (the first
    /// real request surfaces auth errors). Env vars supply credentials.
    ///
    /// `max_concurrency` caps in-flight requests to this store via
    /// [`LimitStore`], so a wide build fan-out can't open thousands of
    /// simultaneous connections. `opts` carries the S3-only endpoint/region
    /// overrides; see [`StoreOptions`].
    pub fn from_uri(
        uri: &str,
        max_concurrency: usize,
        opts_override: &StoreOptions<'_>,
    ) -> anyhow::Result<Self> {
        Self::from_uri_with_env(uri, max_concurrency, opts_override, std::env::vars())
    }

    /// [`from_uri`](Self::from_uri) with the environment passed in, so the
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
    ) -> anyhow::Result<Self> {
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
                genv.scoped.iter().fold(
                    GoogleCloudStorageBuilder::new(),
                    |builder, (key, value)| {
                        match key.parse() {
                            Ok(k) => builder.with_config(k, value),
                            // Unreachable: `split` already parsed every key.
                            Err(_) => builder,
                        }
                    },
                )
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
                return Ok(Self::assemble(
                    Box::new(store),
                    prefix,
                    None,
                    max_concurrency,
                ));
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
                .with_credentials(auth_classifying(resolved.credentials()))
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
                        return Ok(Self::assemble(Box::new(store), path, None, max_concurrency));
                    }
                    // Built twice, as for GCS: see [`AuthClassifying`].
                    let resolved = builder
                        .clone()
                        .build()
                        .with_context(|| format!("build S3 store for {uri}"))?;
                    // No remedy: object_store reads S3 credentials from the
                    // environment only, and no login command refreshes that.
                    let store = builder
                        .with_credentials(auth_classifying(resolved.credentials()))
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
                    let builder = build_with_opts!(MicrosoftAzureBuilder, uri, opts)
                        .with_retry(retry_config());
                    if let Some(cell) = opts_override.credential {
                        let store = builder
                            .with_credentials(Arc::new(CellAzureProvider(Arc::clone(cell))))
                            .build()
                            .with_context(|| format!("build Azure store for {uri}"))?;
                        return Ok(Self::assemble(Box::new(store), path, None, max_concurrency));
                    }
                    let remedy = azure_cli_login_remedy(&builder);
                    // Built twice, as for GCS: see [`AuthClassifying`].
                    let resolved = builder
                        .clone()
                        .build()
                        .with_context(|| format!("build Azure store for {uri}"))?;
                    let store = builder
                        .with_credentials(auth_classifying(resolved.credentials()))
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
                    let builder =
                        build_with_opts!(HttpBuilder, base, opts).with_retry(retry_config());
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
        Ok(Self::assemble(store, prefix, remedy, max_concurrency))
    }

    fn assemble(
        store: Box<dyn ObjectStore>,
        prefix: ObjPath,
        remedy: Option<&'static str>,
        max_concurrency: usize,
    ) -> Self {
        let store: Arc<dyn ObjectStore> = Arc::new(LimitStore::new(store, max_concurrency));
        Self {
            store,
            prefix,
            remedy,
        }
    }

    /// Join a logical cache key under the configured prefix. `Path::from`
    /// normalizes the segments, so a leading slash from an empty prefix (the
    /// `memory://` / bucket-root case) is dropped.
    pub(super) fn object_path(&self, key: &str) -> ObjPath {
        ObjPath::from(format!("{}/{}", self.prefix, key))
    }
}

/// `AsyncRead` adapter that fails a transfer stalled for `timeout` — no bytes
/// delivered within the window. The object_store GCS client is HTTP/1.1 with no
/// keep-alive ping, so without this a dead-but-not-closed connection would hang
/// until the (generous) per-request timeout; this bounds a stall tightly. The
/// deadline is extended on every read that yields bytes.
/// Flush interval for the diag byte counter.
///
/// Bumping a shared atomic per 8 KiB chunk would put ~100k contended RMWs on one
/// cache line during a cold multi-GB pull. Accumulating locally and flushing per
/// MiB keeps the counter useful — the reporting window is 60s, far longer than
/// the time to move a MiB on any link worth diagnosing — at a fraction of the
/// traffic.
const BYTES_FLUSH: u64 = 1 << 20;

struct InactivityReader<R> {
    inner: R,
    timeout: Duration,
    deadline: Pin<Box<Sleep>>,
    /// Bytes read since the last flush to the diag table.
    pending: u64,
}

impl<R> InactivityReader<R> {
    fn new(inner: R, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            deadline: Box::pin(sleep(timeout)),
            pending: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for InactivityReader<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        match Pin::new(&mut this.inner).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                // Any forward progress (bytes read) resets the inactivity clock.
                // EOF (a ready read with no new bytes) passes through untouched.
                let read = buf.filled().len().saturating_sub(before);
                if read != 0 {
                    let next = Instant::now() + this.timeout;
                    this.deadline.as_mut().reset(next);
                    // Bytes moving is what separates "stalled" from "slow" — with
                    // only counts and ages, a wedged socket and a slow link look
                    // identical.
                    this.pending += read as u64;
                    if this.pending >= BYTES_FLUSH {
                        crate::engine::diag::global()
                            .add_bytes(crate::engine::diag::Op::RemoteCacheRead, this.pending);
                        this.pending = 0;
                    }
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => match this.deadline.as_mut().poll(cx) {
                Poll::Ready(()) => Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("remote read stalled: no data for {:?}", this.timeout),
                ))),
                Poll::Pending => Poll::Pending,
            },
        }
    }
}

impl<R> Drop for InactivityReader<R> {
    fn drop(&mut self) {
        // Flush the tail, including on a cancelled transfer — otherwise the last
        // partial MiB of every pull is lost and a run that moved real bytes can
        // report zero.
        if self.pending != 0 {
            crate::engine::diag::global()
                .add_bytes(crate::engine::diag::Op::RemoteCacheRead, self.pending);
        }
    }
}

/// Convert a mid-stream object_store error into the `io::Error` that
/// [`StreamReader`] requires, folding the object path into the message so a
/// body-read failure names the artifact instead of a bare HTTP error.
fn stream_read_err(path: &ObjPath, e: object_store::Error) -> std::io::Error {
    std::io::Error::other(format!("remote object {path} stream error: {e}"))
}

/// Bound on opening an object for a read: a request/response round trip with
/// no body yet, while the body that follows is bounded by the
/// [`InactivityReader`]. Without it a wedged GET rides `object_store`'s full
/// retry budget while the host holds a bulk slot for it.
const OPEN_TIMEOUT: Duration = Duration::from_secs(60);

/// Hard cap on a single write call of a blob upload, queue-free (the host
/// already holds the slot) but generous enough to cover a full multipart part
/// plus object_store's retries of it.
///
/// The download side has [`InactivityReader`] bounding a stalled stream; without
/// this the *upload* side had no stall bound at all short of the host's whole-push
/// deadline, so a wedged push held one of the cache's bulk slots for half an hour.
const BLOB_WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// Chunk a file is uploaded in. One part of object_store's `BufWriter` (10 MiB)
/// is flushed per full buffer, so the part is the granularity a stall is
/// detected at.
const UPLOAD_CHUNK: usize = 256 * 1024;

/// Write buffer in front of a downloading blob's file. Bounded memory: one per
/// in-flight download, and downloads are capped by the host's bulk slots.
const BLOB_TEMP_WRITE_BUFFER: usize = 1 << 20;

/// The smallest such buffer: `tokio::io::copy`'s own chunk, below which a
/// buffer saves no write.
const BLOB_TEMP_WRITE_BUFFER_MIN: usize = 8 * 1024;

/// The write buffer for an object the store says is `size` bytes: no larger
/// than the object, so a small one does not allocate a whole
/// [`BLOB_TEMP_WRITE_BUFFER`], and never under [`BLOB_TEMP_WRITE_BUFFER_MIN`].
fn blob_temp_write_buffer(size: u64) -> usize {
    usize::try_from(size)
        .unwrap_or(usize::MAX)
        .clamp(BLOB_TEMP_WRITE_BUFFER_MIN, BLOB_TEMP_WRITE_BUFFER)
}

/// Await one step of an upload under [`BLOB_WRITE_STALL_TIMEOUT`], naming the step
/// and the object so a stall says which write wedged.
async fn bounded<T, E, F>(fut: F, what: &str, path: &ObjPath) -> anyhow::Result<T>
where
    F: Future<Output = Result<T, E>>,
    E: Into<anyhow::Error>,
{
    tokio::time::timeout(BLOB_WRITE_STALL_TIMEOUT, fut)
        .await
        .with_context(|| {
            format!("{what} remote object {path} stalled for {BLOB_WRITE_STALL_TIMEOUT:?}")
        })?
        .map_err(Into::into)
        .with_context(|| format!("{what} remote object {path}"))
}

/// A remote cache refused who we are, or we could not establish who we are: a
/// 401/403 from the store, or a credential that could not be obtained for a
/// reason other than the network (an expired login, a revoked key, an
/// unreadable credential file).
///
/// Failures only this backend can classify (a token-endpoint rejection arrives
/// as an opaque store error) carry it in their chain; [`is_auth_chain`]
/// recognizes it, and the store's own 401/403 variants, and [`mark`] turns
/// either into the [`BackendFailure::AUTH`] the host acts on.
#[derive(Debug)]
struct AuthError(Box<dyn std::error::Error + Send + Sync>);

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("authentication failed")
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Whether `e` is an [`AuthError`]-class failure anywhere in its chain.
fn is_auth_chain(e: &anyhow::Error) -> bool {
    e.chain().any(is_auth_link)
}

/// One link of [`is_auth_chain`]. An `io::Error` built around another error
/// (object_store's `BufWriter` reports a failed upload that way) hides it from
/// `source()`, so it is unwrapped by hand.
fn is_auth_link(e: &(dyn std::error::Error + 'static)) -> bool {
    if e.is::<AuthError>() {
        return true;
    }
    if let Some(os) = e.downcast_ref::<object_store::Error>() {
        return matches!(
            os,
            object_store::Error::Unauthenticated { .. }
                | object_store::Error::PermissionDenied { .. }
        );
    }
    e.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
        .is_some_and(|inner| is_auth_link(inner))
}

/// Type `e` for the host: [`BackendFailure::AUTH`] when the store refused the
/// credential, unchanged otherwise.
fn mark(e: anyhow::Error) -> anyhow::Error {
    if is_auth_chain(&e) {
        e.context(BackendFailure::AUTH)
    } else {
        e
    }
}

impl ObjStoreBackend {
    /// The command that renews this backend's credential (`az login`), shown
    /// when it is refused. Only for a credential with a known way to renew it
    /// — a CLI login — and `None` otherwise: a remedy that is a guess sends the
    /// user the wrong way.
    pub fn auth_remedy(&self) -> Option<&'static str> {
        self.remedy
    }

    /// `key`'s object as a stream bounded by [`INACTIVITY_TIMEOUT`], with its
    /// size; `None` when there is no such object. The open is bounded by
    /// [`OPEN_TIMEOUT`].
    async fn open_sized(
        &self,
        key: &str,
    ) -> anyhow::Result<Option<(Pin<Box<dyn AsyncRead + Send>>, u64)>> {
        let path = self.object_path(key);
        let got = tokio::time::timeout(OPEN_TIMEOUT, self.store.get(&path))
            .await
            .with_context(|| {
                format!("open remote object {path} timed out after {OPEN_TIMEOUT:?}")
            })?;
        match got {
            Ok(res) => {
                let size = res.meta.size;
                let stream = res
                    .into_stream()
                    .map_err(enclose!((path) move |e| stream_read_err(&path, e)));
                let reader = InactivityReader::new(StreamReader::new(stream), INACTIVITY_TIMEOUT);
                Ok(Some((Box::pin(reader), size)))
            }
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => {
                Err(classify_store_error(e)).with_context(|| format!("open remote object {path}"))
            }
        }
    }

    /// [`Self::open_sized`] without the size, its failure typed as the trait
    /// methods type theirs.
    #[cfg(test)]
    async fn open_read(&self, key: &str) -> anyhow::Result<Option<Pin<Box<dyn AsyncRead + Send>>>> {
        Ok(self.open_sized(key).await.map_err(mark)?.map(|(r, _)| r))
    }

    async fn get_to_file_inner(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        let Some((mut reader, size)) = self.open_sized(key).await? else {
            return Ok(None);
        };
        // Buffered because `tokio::io::copy` writes in 8 KiB chunks and every
        // `poll_write` on a bare `tokio::fs::File` is a `spawn_blocking` round
        // trip: ~131k blocking-pool dispatches per GiB pulled. The buffer turns
        // that into one per MiB, or one per reader stall (`copy` flushes when
        // the reader is pending). `shutdown` below flushes the tail.
        let file = tokio::fs::File::create(dest)
            .await
            .with_context(|| format!("create {}", dest.display()))?;
        let mut file = tokio::io::BufWriter::with_capacity(blob_temp_write_buffer(size), file);
        let n = tokio::io::copy(&mut reader, &mut file)
            .await
            .with_context(|| format!("stream remote object {}", self.object_path(key)))?;
        file.shutdown()
            .await
            .with_context(|| format!("flush {}", dest.display()))?;
        Ok(Some(n))
    }

    /// Stream the file at `src` to `key` through the multipart writer.
    ///
    /// Copied by hand rather than with `tokio::io::copy` so every write can
    /// carry a [`BLOB_WRITE_STALL_TIMEOUT`]: the host cannot see an upload's
    /// progress, so without a per-write bound a wedged push holds one of the
    /// cache's bulk slots until the host's whole-push deadline.
    async fn put_from_file_inner(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let path = self.object_path(key);
        let mut file = tokio::fs::File::open(src)
            .await
            .with_context(|| format!("open temp blob {}", src.display()))?;
        let mut w = self.writer(path.clone());
        let mut buf = vec![0u8; UPLOAD_CHUNK];
        loop {
            let n = file
                .read(&mut buf)
                .await
                .with_context(|| format!("read temp blob {}", src.display()))?;
            if n == 0 {
                break;
            }
            let chunk = buf.get(..n).context("short read from temp blob")?;
            bounded(w.write_all(chunk), "stream blob to", &path).await?;
        }
        bounded(w.shutdown(), "finalize", &path).await
    }

    async fn write_small_inner(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        use tokio::io::AsyncWriteExt;

        let path = self.object_path(key);
        let mut w = self.writer(path.clone());
        bounded(w.write_all(bytes), "write", &path).await?;
        bounded(w.shutdown(), "finalize", &path).await
    }

    /// A multipart writer for `path`.
    fn writer(&self, path: ObjPath) -> BufWriter {
        // `BufWriter` performs a multipart upload under the hood, finalized on
        // `poll_shutdown`.
        //
        // `with_max_concurrency(1)` is load-bearing, not tuning. At its default
        // of 8 the writer spawns up to eight `put_part` tasks, and **each one
        // takes its own permit from the store-wide `LimitStore`** — so one heph
        // blob slot expands to eight store requests. That breaks the 1:1
        // slot-to-request invariant `split_request_budget` is built on: the
        // metadata reserve's real store headroom is only the metadata share, so
        // a few dozen concurrent uploads exhaust the whole store budget, a
        // manifest read then starts its `METADATA_TIMEOUT` clock while queued
        // behind blob parts whose own stall bound is ten minutes, and three such
        // timeouts trip the breaker — dropping a *healthy* cache for the rest of
        // the run. That is the failure PR #178 fixed one layer out.
        //
        // Raising the `LimitStore` ceiling instead would defeat the connection
        // bound it exists to impose. The cost is losing part pipelining on a
        // high-latency link for multi-GiB blobs; `REVISION_BLOB_CONCURRENCY`
        // still fans out across blobs, and can be raised if throughput regresses.
        BufWriter::new(self.store.clone(), path).with_max_concurrency(1)
    }

    async fn exists_inner(&self, key: &str) -> anyhow::Result<bool> {
        let path = self.object_path(key);
        match self.store.head(&path).await {
            Ok(_) => Ok(true),
            Err(object_store::Error::NotFound { .. }) => Ok(false),
            Err(e) => {
                Err(classify_store_error(e)).with_context(|| format!("head remote object {path}"))
            }
        }
    }

    async fn list_names_inner(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        let path = self.object_path(prefix);
        let mut names = Vec::new();
        let mut objects = self.store.list(Some(&path));
        while let Some(meta) = objects
            .try_next()
            .await
            .map_err(classify_store_error)
            .with_context(|| format!("list remote objects under {path}"))?
        {
            // Keys never nest below a revision, so the filename is the artifact
            // name as written by `RemoteCacheSet::key`.
            if let Some(name) = meta.location.filename() {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }
}

/// Every method's failure goes through [`mark`], so a refused credential
/// reaches the host typed whichever call met it.
#[async_trait]
impl CacheBackend for ObjStoreBackend {
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>> {
        self.get_to_file_inner(key, dest).await.map_err(mark)
    }

    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()> {
        self.put_from_file_inner(key, src).await.map_err(mark)
    }

    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        use tokio::io::AsyncReadExt;

        let read = async {
            let Some((mut r, _)) = self.open_sized(key).await? else {
                return Ok(None);
            };
            let mut buf = Vec::new();
            r.read_to_end(&mut buf)
                .await
                .with_context(|| format!("read remote object {}", self.object_path(key)))?;
            Ok(Some(buf))
        };
        read.await.map_err(mark)
    }

    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.write_small_inner(key, bytes).await.map_err(mark)
    }

    async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        self.exists_inner(key).await.map_err(mark)
    }

    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>> {
        self.list_names_inner(prefix).await.map_err(mark)
    }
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

/// Wraps a store's credential provider so a credential that cannot be obtained
/// is reported as an [`AuthError`] the breaker can act on.
///
/// A store's own 401/403 already arrives typed (`Unauthenticated` /
/// `PermissionDenied`), but a failure to *get* a credential does not: an
/// expired gcloud login is a 400 from the token endpoint, wrapped by
/// object_store as an opaque `Generic` error whose status is unreachable from
/// outside the crate. Without this the breaker treats it as an outage and
/// re-probes it on a backoff for the whole run. The seam is the same
/// `CredentialProvider` for GCS, S3 and Azure, so one wrapper covers all three.
#[derive(Debug)]
struct AuthClassifying<T>(Arc<dyn CredentialProvider<Credential = T>>);

#[async_trait]
impl<T: std::fmt::Debug + Send + Sync + 'static> CredentialProvider for AuthClassifying<T> {
    type Credential = T;

    async fn get_credential(&self) -> object_store::Result<Arc<T>> {
        self.0
            .get_credential()
            .await
            .map_err(classify_credential_error)
    }
}

/// Wrap `provider` in [`AuthClassifying`].
fn auth_classifying<T: std::fmt::Debug + Send + Sync + 'static>(
    provider: &Arc<dyn CredentialProvider<Credential = T>>,
) -> Arc<dyn CredentialProvider<Credential = T>> {
    Arc::new(AuthClassifying(Arc::clone(provider)))
}

/// Mark a credential failure as an [`AuthError`] unless it is transient. Keeps
/// a `Generic` error's store name so the message reads as it did.
fn classify_credential_error(e: object_store::Error) -> object_store::Error {
    if credential_error_is_transient(&e) {
        return e;
    }
    match e {
        object_store::Error::Generic { store, source } => object_store::Error::Generic {
            store,
            source: Box::new(AuthError(source)),
        },
        e => object_store::Error::Generic {
            store: "remote-cache",
            source: Box::new(AuthError(Box::new(e))),
        },
    }
}

/// Whether a credential failure may heal on its own: the token endpoint was
/// unreachable (object_store's `HttpError` — connect, timeout, reset), or
/// `google-cloud-auth` says so. Anything else is the endpoint *answering* with a
/// refusal, or a credential that cannot be read or parsed — neither heals
/// within a run.
fn credential_error_is_transient(e: &object_store::Error) -> bool {
    let mut link: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = link {
        if err.is::<object_store::client::HttpError>() {
            return true;
        }
        if let Some(gcp) = err.downcast_ref::<google_cloud_auth::errors::CredentialsError>() {
            return gcp.is_transient();
        }
        link = err.source();
    }
    false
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
                source: Box::new(AuthError(source)),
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

/// Whether a boolean option held as written reads as true. A flag set from the
/// environment keeps its spelling; these are the ones object_store's own
/// parser (`config.rs`) accepts as true.
fn config_on(value: Option<String>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes" | "y"
        )
    })
}

/// Read the `type` field of an ADC JSON file. Returns `None` if the file is
/// missing or unparseable — detection then falls through to object_store, which
/// surfaces its own error.
fn read_adc_type(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    json.get("type")?.as_str().map(str::to_owned)
}

/// Install the ring rustls crypto provider as the process-wide default, once.
/// `google-cloud-auth`'s reqwest is built with `rustls-no-provider`, so the
/// first TLS handshake panics unless a default provider is installed. Idempotent:
/// `install_default` errors if one is already set, which we ignore.
fn ensure_rustls_provider_installed() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err means another provider was already installed — equally fine.
        let _already_installed = rustls::crypto::ring::default_provider().install_default();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn put(backend: &ObjStoreBackend, key: &str, data: &[u8]) {
        backend.write_small(key, data).await.expect("write_small");
    }

    async fn get(backend: &ObjStoreBackend, key: &str) -> Option<Vec<u8>> {
        backend.read_small(key).await.expect("read_small")
    }

    /// One heph blob slot must mean one store request.
    ///
    /// `split_request_budget` divides a cache's `concurrency` into a metadata
    /// reserve and a bulk pool on exactly that basis, so the store's own
    /// `LimitStore` is never the binding constraint. `BufWriter` at its default
    /// concurrency breaks it: it spawns up to eight `put_part` tasks per writer,
    /// each taking its own store permit, and the metadata reserve's real store
    /// headroom collapses. A manifest read then starts its `METADATA_TIMEOUT`
    /// clock while queued behind blob parts bounded at ten minutes, and three of
    /// those trip the breaker on a cache that is perfectly healthy.
    #[tokio::test]
    async fn a_multipart_upload_takes_one_store_request_at_a_time() {
        use object_store::{
            GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, PutMultipartOptions,
            PutOptions, PutPayload, PutResult, Result as OsResult, UploadPart,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        /// Delegates to an in-memory store, recording peak concurrent parts.
        #[derive(Debug)]
        struct PartCountingStore {
            inner: Arc<dyn ObjectStore>,
            inflight: Arc<AtomicUsize>,
            peak: Arc<AtomicUsize>,
        }

        impl std::fmt::Display for PartCountingStore {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("PartCountingStore")
            }
        }

        struct CountingUpload {
            inner: Box<dyn MultipartUpload>,
            inflight: Arc<AtomicUsize>,
            peak: Arc<AtomicUsize>,
        }

        impl std::fmt::Debug for CountingUpload {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("CountingUpload")
            }
        }

        #[async_trait::async_trait]
        impl MultipartUpload for CountingUpload {
            fn put_part(&mut self, data: PutPayload) -> UploadPart {
                let n = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(n, Ordering::SeqCst);
                let part = self.inner.put_part(data);
                let inflight = Arc::clone(&self.inflight);
                Box::pin(async move {
                    // Slow enough that overlapping parts overlap observably.
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let r = part.await;
                    inflight.fetch_sub(1, Ordering::SeqCst);
                    r
                })
            }
            async fn complete(&mut self) -> OsResult<PutResult> {
                self.inner.complete().await
            }
            async fn abort(&mut self) -> OsResult<()> {
                self.inner.abort().await
            }
        }

        #[async_trait::async_trait]
        impl ObjectStore for PartCountingStore {
            async fn put_opts(
                &self,
                location: &ObjPath,
                payload: PutPayload,
                opts: PutOptions,
            ) -> OsResult<PutResult> {
                self.inner.put_opts(location, payload, opts).await
            }
            async fn put_multipart_opts(
                &self,
                location: &ObjPath,
                opts: PutMultipartOptions,
            ) -> OsResult<Box<dyn MultipartUpload>> {
                let inner = self.inner.put_multipart_opts(location, opts).await?;
                Ok(Box::new(CountingUpload {
                    inner,
                    inflight: Arc::clone(&self.inflight),
                    peak: Arc::clone(&self.peak),
                }))
            }
            async fn get_opts(&self, location: &ObjPath, opts: GetOptions) -> OsResult<GetResult> {
                self.inner.get_opts(location, opts).await
            }
            fn delete_stream(
                &self,
                locations: futures::stream::BoxStream<'static, OsResult<ObjPath>>,
            ) -> futures::stream::BoxStream<'static, OsResult<ObjPath>> {
                self.inner.delete_stream(locations)
            }
            fn list(
                &self,
                prefix: Option<&ObjPath>,
            ) -> futures::stream::BoxStream<'static, OsResult<ObjectMeta>> {
                self.inner.list(prefix)
            }
            async fn list_with_delimiter(&self, prefix: Option<&ObjPath>) -> OsResult<ListResult> {
                self.inner.list_with_delimiter(prefix).await
            }
            async fn copy_opts(
                &self,
                from: &ObjPath,
                to: &ObjPath,
                opts: object_store::CopyOptions,
            ) -> OsResult<()> {
                self.inner.copy_opts(from, to, opts).await
            }
        }

        let (inflight, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let backend = ObjStoreBackend {
            store: Arc::new(PartCountingStore {
                inner: Arc::new(object_store::memory::InMemory::new()),
                inflight: Arc::clone(&inflight),
                peak: Arc::clone(&peak),
            }),
            prefix: ObjPath::from("repo"),
            remedy: None,
        };

        // Several parts' worth: `BufWriter`'s default part size is 10 MiB, and
        // at its default concurrency of 8 these would overlap.
        //
        // Through the upload path, which writes in chunks rather than one
        // 45 MiB call: the bound applies *between* writes, and a single
        // `write` of several parts' worth splits them internally with no
        // capacity check.
        let blob = vec![0u8; 45 * 1024 * 1024];
        let src = tempfile::NamedTempFile::new().expect("temp");
        std::fs::write(src.path(), &blob).expect("write src");
        backend
            .put_from_file("big.blob", src.path())
            .await
            .expect("put_from_file");
        let dest = tempfile::NamedTempFile::new().expect("temp");
        assert_eq!(
            backend
                .get_to_file("big.blob", dest.path())
                .await
                .expect("get_to_file"),
            Some(blob.len() as u64)
        );
        assert_eq!(std::fs::read(dest.path()).expect("read dest"), blob);

        assert!(
            peak.load(Ordering::SeqCst) > 0,
            "the upload must actually have gone multipart"
        );
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "one blob slot must never expand into several store requests",
        );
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
        ObjStoreBackend {
            store: Arc::new(
                builder
                    .with_credentials(auth_classifying(resolved.credentials()))
                    .build()
                    .expect("build Azure store"),
            ),
            prefix: ObjPath::from("repo"),
            remedy: None,
        }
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
            builder = builder.with_credentials(auth_classifying(&creds));
        }
        ObjStoreBackend {
            store: Arc::new(builder.build().expect("build S3 store")),
            prefix: ObjPath::from("repo"),
            remedy: None,
        }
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

    /// Every shape an auth failure reaches the classifier in, and the near
    /// misses that must still go through the ordinary backoff; and what the
    /// classifier finds is what the host reads, typed.
    #[test]
    fn auth_failure_is_recognized_through_wrappers() {
        let unauth = || object_store::Error::Unauthenticated {
            path: "p".into(),
            source: "401".into(),
        };
        let denied = object_store::Error::PermissionDenied {
            path: "p".into(),
            source: "403".into(),
        };
        // A store's own 401/403, under context.
        assert!(is_auth_chain(
            &anyhow::Error::new(unauth()).context("open remote object")
        ));
        assert!(is_auth_chain(&anyhow::Error::new(denied)));
        // Behind an io::Error, as `BufWriter` reports a failed upload.
        let io = std::io::Error::other(unauth());
        assert!(is_auth_chain(
            &anyhow::Error::new(io).context("upload blob")
        ));
        // Behind a store error, as `AuthClassifying` reports a credential.
        let tagged = object_store::Error::Generic {
            store: "GCS",
            source: Box::new(AuthError("invalid_rapt".into())),
        };
        let tagged = anyhow::Error::new(tagged);
        assert!(is_auth_chain(&tagged));
        assert!(crate::engine::remote_cache::is_auth_failure(&mark(tagged)));

        // Not auth: a generic store error, a missing object, a bare io error
        // whose kind merely reads like one.
        let generic = object_store::Error::Generic {
            store: "GCS",
            source: "503 Service Unavailable".into(),
        };
        let generic = anyhow::Error::new(generic);
        assert!(!is_auth_chain(&generic));
        assert!(!crate::engine::remote_cache::is_auth_failure(&mark(
            generic
        )));
        let missing = object_store::Error::NotFound {
            path: "p".into(),
            source: "404".into(),
        };
        assert!(!is_auth_chain(&anyhow::Error::new(missing)));
        let io = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        assert!(!is_auth_chain(&anyhow::Error::new(io)));
        assert!(!is_auth_chain(&anyhow::anyhow!("auth failed")));
    }

    /// A small blob gets a buffer its own size, not a whole MiB; a tiny one
    /// gets the floor, and a large one the cap.
    #[test]
    fn a_blob_temp_buffer_is_sized_to_the_blob_within_bounds() {
        assert_eq!(blob_temp_write_buffer(0), BLOB_TEMP_WRITE_BUFFER_MIN);
        assert_eq!(blob_temp_write_buffer(100), BLOB_TEMP_WRITE_BUFFER_MIN);
        assert_eq!(blob_temp_write_buffer(100_000), 100_000);
        assert_eq!(
            blob_temp_write_buffer(BLOB_TEMP_WRITE_BUFFER as u64),
            BLOB_TEMP_WRITE_BUFFER
        );
        assert_eq!(blob_temp_write_buffer(u64::MAX), BLOB_TEMP_WRITE_BUFFER);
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
            .with_credentials(auth_classifying(&creds))
            .with_retry(RetryConfig {
                max_retries: 0,
                ..Default::default()
            })
            .build()
            .expect("build GCS store");
        ObjStoreBackend {
            store: Arc::new(store),
            prefix: ObjPath::from("repo"),
            remedy: None,
        }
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
            ObjStoreBackend::from_uri_with_env(
                "az://c/repo",
                4,
                &StoreOptions::default(),
                env(extra),
            )
            .expect("build Azure backend")
        };
        assert_eq!(
            build(&[("AZURE_USE_AZURE_CLI", "true")]).auth_remedy(),
            Some("az login")
        );
        assert_eq!(build(&[]).auth_remedy(), None);
        let s3 = ObjStoreBackend::from_uri_with_env(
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
        let transient = classify_credential_error(gcs_error(CredentialsError::from_msg(
            true,
            "sts unavailable",
        )));
        assert!(!crate::engine::remote_cache::is_auth_failure(&mark(
            anyhow::Error::new(transient)
        )));
        let permanent = classify_credential_error(gcs_error(CredentialsError::from_msg(
            false,
            "invalid_grant",
        )));
        assert!(crate::engine::remote_cache::is_auth_failure(&mark(
            anyhow::Error::new(permanent)
        )));
    }

    #[tokio::test]
    async fn memory_backend_streams_under_prefix() {
        let backend = ObjStoreBackend::from_uri("memory:///repo-a", 10, &StoreOptions::default())
            .expect("backend");
        assert!(!backend.exists("k/v").await.expect("exists"));
        assert!(get(&backend, "k/v").await.is_none());

        put(&backend, "k/v", b"hello").await;
        assert!(backend.exists("k/v").await.expect("exists"));
        assert_eq!(get(&backend, "k/v").await.expect("present"), b"hello");
    }

    #[test]
    fn stream_read_err_names_object_path_and_keeps_cause() {
        let path = ObjPath::from("repo-a/cas/deadbeef");
        let e = object_store::Error::Generic {
            store: "S3",
            source: "connection reset".into(),
        };
        let msg = stream_read_err(&path, e).to_string();
        // Path identifies the artifact; original error text is folded in so a
        // mid-stream body failure stays diagnosable.
        assert!(msg.contains("repo-a/cas/deadbeef"), "msg: {msg}");
        assert!(msg.contains("connection reset"), "msg: {msg}");
    }

    #[tokio::test]
    async fn file_backend_streams() {
        let dir = tempfile::tempdir().expect("tempdir");
        let uri = format!("file://{}", dir.path().display());
        let backend =
            ObjStoreBackend::from_uri(&uri, 10, &StoreOptions::default()).expect("backend");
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

    #[test]
    fn transfer_opts_sets_finite_timeout_on_networked_schemes_only() {
        // s3/azure/http lift the total timeout above object_store's 30s default
        // while keeping it finite. GCS uses the connector, not this path.
        for scheme in ["s3", "az", "http", "https"] {
            let opts = transfer_opts(scheme);
            assert_eq!(
                opts.iter()
                    .find(|(k, _)| k == "timeout")
                    .map(|(_, v)| v.as_str()),
                Some(format!("{}s", REQUEST_TIMEOUT.as_secs()).as_str()),
                "scheme {scheme} should carry the finite request timeout"
            );
        }
        // Local schemes have no HTTP client and reject client config keys.
        assert!(transfer_opts("file").is_empty());
        assert!(transfer_opts("memory").is_empty());
    }

    /// object_store's retry clock runs for the whole GET, including
    /// mid-stream `Range`-resume attempts — it does not reset per attempt.
    /// If `retry_timeout` were <= `REQUEST_TIMEOUT`, the first attempt on a
    /// large/slow blob would exhaust the retry clock the instant it hit the
    /// per-request timeout, leaving zero budget for any resume retry despite
    /// `max_retries` promising 20. Guards against the regression where both
    /// were narrowed to the same 5 minutes.
    #[test]
    fn retry_timeout_stays_well_above_request_timeout() {
        let retry_timeout = retry_config().retry_timeout;
        assert!(
            retry_timeout >= REQUEST_TIMEOUT * 3,
            "retry_timeout ({retry_timeout:?}) must stay several multiples of \
             REQUEST_TIMEOUT ({REQUEST_TIMEOUT:?}) so resume-via-Range retries \
             have room after the first attempt hits its per-request timeout"
        );
    }

    #[test]
    fn negotiating_connector_builds_a_client() {
        // Smoke test: the connector builds an ALPN-negotiating reqwest client
        // (installs the rustls provider, honors env proxies) without error.
        HttpConnector::connect(&NegotiatingConnector, &ClientOptions::default())
            .expect("connector builds a client");
    }

    #[tokio::test]
    async fn inactivity_reader_passes_data_through() {
        use tokio::io::AsyncReadExt;
        let data: &[u8] = b"hello remote cache world";
        let mut r = InactivityReader::new(data, Duration::from_secs(30));
        let mut out = Vec::new();
        r.read_to_end(&mut out).await.expect("read");
        assert_eq!(out, data);
    }

    #[tokio::test]
    async fn inactivity_reader_times_out_on_stall() {
        use tokio::io::AsyncReadExt;

        // A reader that never yields bytes and never wakes — only the inactivity
        // deadline can make progress.
        struct Never;
        impl AsyncRead for Never {
            fn poll_read(
                self: Pin<&mut Self>,
                _cx: &mut TaskContext<'_>,
                _buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }

        let mut r = InactivityReader::new(Never, Duration::from_millis(50));
        let mut buf = [0u8; 16];
        let err = r.read(&mut buf).await.expect_err("must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn retry_config_widens_budget_within_token_lifetime() {
        let r = retry_config();
        // Bigger than the 10-retry / 180s default so resume-via-Range survives a
        // reset deep into a long transfer...
        assert!(r.max_retries > 10);
        assert!(r.retry_timeout > Duration::from_secs(180));
        // ...but under the ~1h GCS bearer lifetime.
        assert!(r.retry_timeout < Duration::from_secs(60 * 60));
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
    /// Deliberately routes through [`ObjStoreBackend::from_uri`] itself,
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
            ObjStoreBackend::from_uri("s3://some-bucket/prefix", 10, &StoreOptions::default())
                .expect("backend");
        assert_wires_retry_config(&*backend.store, "S3");
    }

    #[test]
    fn azure_scheme_wires_retry_config_not_object_store_default() {
        let backend = ObjStoreBackend::from_uri(
            "abfss://some-container@some-account.dfs.core.windows.net/prefix",
            10,
            &StoreOptions::default(),
        )
        .expect("backend");
        assert_wires_retry_config(&*backend.store, "Azure");
    }

    /// A custom endpoint has to reach the built client, not just the builder:
    /// object_store folds it into `S3Config::bucket_endpoint`, which is what
    /// every request URL is built from. Same Debug-introspection trick (and the
    /// same never-print-the-string rule) as [`assert_wires_retry_config`].
    #[test]
    fn s3_endpoint_and_region_reach_the_built_store() {
        let backend = ObjStoreBackend::from_uri(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri(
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
            !format!("{:?}", backend.store).contains("allow_http: Parsed(true)"),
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
            let err = ObjStoreBackend::from_uri(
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

            let err = ObjStoreBackend::from_uri(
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
            ObjStoreBackend::from_uri("http://example.com/prefix", 10, &StoreOptions::default())
                .expect("backend");
        assert_wires_retry_config(&*backend.store, "HTTP");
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
        assert!(
            debug.contains("https://from-config.invalid/some-bucket"),
            "the config endpoint must outrank a scoped one"
        );
        assert!(!debug.contains("scoped.invalid"));
    }

    #[test]
    fn azure_scoped_env_replaces_the_ambient_endpoint() {
        let backend = ObjStoreBackend::from_uri_with_env(
            "abfss://some-container@some-account.dfs.core.windows.net/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("AZURE_STORAGE_ENDPOINT", "https://ambient.invalid"),
                ("HEPH_AZURE_ENDPOINT", "https://scoped.invalid"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store);
        assert!(
            debug.contains("scoped.invalid"),
            "the HEPH_AZURE_ endpoint never reached the Azure client"
        );
        assert!(!debug.contains("ambient.invalid"));
    }

    #[test]
    fn http_scoped_env_reaches_the_built_store() {
        let backend = ObjStoreBackend::from_uri_with_env(
            "https://example.com/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("PROXY_URL", "http://ambient.invalid:3128"),
                ("HEPH_HTTP_PROXY_URL", "http://scoped.invalid:3128"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
            "gs://some-bucket/prefix",
            10,
            &StoreOptions::default(),
            env(&[("HEPH_GCS_BEARER_TOKEN", "scoped-bearer-token")]),
        )
        .expect("backend");
        assert!(
            format!("{:?}", backend.store).contains("scoped-bearer-token"),
            "the HEPH_GCS_ bearer token never reached the GCS client"
        );
        assert_eq!(backend.prefix.as_ref(), "prefix");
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
            let backend = ObjStoreBackend::from_uri_with_env(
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
            let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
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
        let backend = ObjStoreBackend::from_uri_with_env(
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
        let debug = format!("{:?}", backend.store);
        assert!(debug.contains("KINDKEYID"));
        assert!(!debug.contains("OTHERCACHEKEYID"));
        assert!(!debug.contains("AMBIENTKEYID"));
    }

    /// The namespace is heph's whichever prefix it arrived under, so a typo in
    /// the per-cache one is caught the same way.
    #[test]
    fn an_unknown_setting_in_a_cache_namespace_is_rejected() {
        let prefix = cache_env_prefix("r2");
        let err = ObjStoreBackend::from_uri_with_env(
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
