//! The gcp plugin's remote cache backend: `gs://` caches on Google Cloud
//! Storage, over the `cache-objstore` kit's object_store backend.
//!
//! Core keeps the cache's keys, manifests, codec and breaker (D16); this only
//! builds the GCS store for a cache URI and hands back the kit's
//! [`ObjStoreBackend`]. What it decides:
//!
//! - **Who signs.** A cache that names a credential signs with that
//!   credential's `bearer` material, asked of the host on each request, and
//!   with nothing else. Otherwise the store's own resolution applies: a
//!   service account, a bearer token, or Application Default Credentials.
//! - **Which environment.** `HEPH_CACHE_<NAME>_*`, then `HEPH_GCS_*`, then the
//!   ambient `GOOGLE_*` and `SERVICE_ACCOUNT` variables: the most specific
//!   namespace that says anything configures the store alone (see
//!   [`SchemeEnv`]). All of it is read from the environment the host hands
//!   the backend, never from the process.
//! - **No authentication protocol of its own.** object_store decodes
//!   `service_account` and `authorized_user` credential files; an
//!   `external_account` file (workload identity federation) is refused at open
//!   with [`ExternalAccountAdc`], which points at a cache credential instead
//!   (O3). The STS exchange is not done here.

use anyhow::Context;
use async_trait::async_trait;
use cache_objstore::object_store::gcp::{
    GcpCredential, GoogleCloudStorageBuilder, GoogleConfigKey,
};
use cache_objstore::object_store::path::Path as ObjPath;
use cache_objstore::object_store::{self, CredentialProvider};
use cache_objstore::{
    AuthError, NegotiatingConnector, ObjStoreBackend, SchemeEnv, auth_classifying, config_on,
    no_transient_source, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, BackendFailure, CacheBackendFactory, FailureKind, OpenRequest,
    Opened,
};
use hplugin::credential::source::MaterialKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use url::Url;

/// The backend component's local name: `gcp.gcs`.
const COMPONENT: &str = "gcs";

/// The URI scheme it serves.
const SCHEME: &str = "gs";

/// Env-var prefix that scopes a `gs://` cache setting to heph. The suffix is
/// the store's own setting name, with or without its `GOOGLE_` half:
/// `HEPH_GCS_SERVICE_ACCOUNT` for `GOOGLE_SERVICE_ACCOUNT`. See [`SchemeEnv`]
/// for why heph's caches get namespaces of their own.
pub const GCS_ENV_PREFIX: &str = "HEPH_GCS_";

/// The command that renews a gcloud user login.
const GCLOUD_LOGIN: &str = "gcloud auth application-default login";

/// Where gcloud writes that login, under `$HOME`.
const GCLOUD_ADC: &str = ".config/gcloud/application_default_credentials.json";

/// Every cache backend this plugin provides.
pub fn backends() -> Vec<Arc<dyn CacheBackendFactory>> {
    vec![Arc::new(GcsBackend)]
}

/// `gs://` caches.
#[derive(Debug)]
pub struct GcsBackend;

#[async_trait]
impl CacheBackendFactory for GcsBackend {
    fn name(&self) -> &str {
        COMPONENT
    }

    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: vec![SCHEME.to_owned()],
            accepts: vec![MaterialKind::Bearer],
            env_namespace: GCS_ENV_PREFIX.to_owned(),
            kind_label: "gcs".to_owned(),
        }
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        let (backend, remedy) = open_gcs(ctx, &req)?;
        Ok(Opened {
            backend: Arc::new(backend),
            remedy: remedy.map(str::to_owned),
        })
    }
}

/// An `external_account` credential file (workload identity federation, e.g.
/// what `google-github-actions/auth` writes in CI) where the store would read
/// Application Default Credentials. object_store cannot decode one, and this
/// backend does no token exchange of its own: the cache names a credential
/// instead, whose source does the federation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalAccountAdc {
    /// The credential file.
    pub path: PathBuf,
}

impl std::fmt::Display for ExternalAccountAdc {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} holds an external_account credential, which a gs:// cache does not \
             support, so the cache is off from its first use: name a credential on the \
             cache instead (`credential:` under the cache in .hephconfig), an \
             `auth.credential` target whose source yields an access token, e.g. \
             `heph.auth.exec([\"gcloud\", \"auth\", \"print-access-token\"])` or \
             `heph.auth.oidc(...)` (see docs/CREDENTIALS.md)",
            self.path.display()
        )
    }
}

impl std::error::Error for ExternalAccountAdc {}

/// The handed environment's value for `name`, last one wins as in a process
/// environment.
fn env_var<'e>(env: &'e [(String, String)], name: &str) -> Option<&'e str> {
    env.iter()
        .rev()
        .find_map(|(k, v)| (k == name).then_some(v.as_str()))
}

/// The store for one cache, as [`GcsBackend::open`] builds it. Synchronous:
/// nothing here touches the network, so no credential is read until the first
/// operation.
pub fn build(req: &OpenRequest, ctx: Arc<dyn BackendContext>) -> anyhow::Result<ObjStoreBackend> {
    open_gcs(ctx, req).map(|(backend, _)| backend)
}

/// The store for one cache, and the command that renews its credential when
/// that is a gcloud login. Synchronous: nothing here touches the network, so
/// the first request surfaces a refused credential.
fn open_gcs(
    ctx: Arc<dyn BackendContext>,
    req: &OpenRequest,
) -> anyhow::Result<(ObjStoreBackend, Option<&'static str>)> {
    let uri = req.uri.as_str();
    let url = Url::parse(uri).with_context(|| format!("parse remote cache uri {uri}"))?;
    reject_endpoint_and_region(req)?;
    let prefixes: Vec<&str> = [req.cache_env_prefix.as_str(), GCS_ENV_PREFIX]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect();
    let genv = SchemeEnv::split::<GoogleConfigKey>(&prefixes, req.env.iter().cloned())?;
    // Ambient: what object_store's own `from_env` reads, from the handed
    // environment: the bare `SERVICE_ACCOUNT` and `GOOGLE_*`. Folding the whole
    // environment instead would let a bare `BUCKET` or `BASE_URL` redirect the
    // cache. Scoped: only what the namespace says, nothing ambient.
    let builder = if genv.scoped.is_empty() {
        ambient_builder(&genv.ambient)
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
    // HTTP/2 (falling back to HTTP/1.1) instead of object_store's
    // connection-storming HTTP/1.1-only default.
    let mut builder = builder
        .with_url(uri)
        .with_retry(retry_config())
        .with_http_connector(NegotiatingConnector);
    // The builder consumes only the bucket from the URL; the key prefix is the
    // path, as `parse_url_opts` would take it.
    let prefix = ObjPath::from_url_path(url.path())
        .with_context(|| format!("parse object prefix from {uri}"))?;
    let concurrency = req.concurrency.max(1);
    if req.credentialed {
        // The cache's credential is its only identity: no ADC, no
        // external_account check, and no gcloud remedy (the host has its own).
        let store = builder
            .with_credentials(Arc::new(ContextGcpProvider(ctx)))
            .build()
            .with_context(|| format!("build GCS store for {uri}"))?;
        return Ok((
            ObjStoreBackend::new(Box::new(store), prefix, None, concurrency),
            None,
        ));
    }
    let home = env_var(&req.env, "HOME").map(|h| Path::new(h).join(GCLOUD_ADC));
    if let Some(adc) = adc_file(&builder, home.as_deref()) {
        if read_adc_type(&adc).as_deref() == Some("external_account") {
            return Err(BackendFailure::auth(anyhow::Error::new(
                ExternalAccountAdc { path: adc },
            )));
        }
        // Named rather than left to object_store, which would look under the
        // process's `$HOME` instead of the handed one.
        builder = builder.with_config(
            GoogleConfigKey::ApplicationCredentials,
            adc.to_string_lossy(),
        );
    }
    // With `CLOUDSDK_CONFIG` set, gcloud logs in to a file object_store never
    // reads.
    let remedy = match (&home, env_var(&req.env, "CLOUDSDK_CONFIG")) {
        (Some(gcloud), None) => gcloud_login_remedy(&builder, gcloud),
        _ => None,
    };
    // Built twice: the first build resolves the credential provider the
    // builder would pick, the second runs it behind `auth_classifying`, so a
    // token endpoint's refusal reaches the host as an auth failure. Neither
    // build touches the network.
    let resolved = builder
        .clone()
        .build()
        .with_context(|| format!("build GCS store for {uri}"))?;
    let store = builder
        .with_credentials(auth_classifying(
            resolved.credentials(),
            no_transient_source,
        ))
        .build()
        .with_context(|| format!("build GCS store for {uri}"))?;
    Ok((
        ObjStoreBackend::new(Box::new(store), prefix, remedy, concurrency),
        remedy,
    ))
}

/// `endpoint` and `region` are S3's. Silently dropping them would leave a
/// cache pointed at the wrong host with nothing in the output saying so.
fn reject_endpoint_and_region(req: &OpenRequest) -> anyhow::Result<()> {
    let field = match (&req.endpoint, &req.region) {
        (Some(_), _) => "endpoint",
        (_, Some(_)) => "region",
        _ => return Ok(()),
    };
    anyhow::bail!(
        "`{field}` is only supported for s3:// remote caches, not {}",
        req.uri
    )
}

/// object_store's `GoogleCloudStorageBuilder::from_env`, over `env` rather
/// than the process environment: `SERVICE_ACCOUNT`, then every `GOOGLE_*`
/// name that is a setting of the store.
fn ambient_builder(env: &[(String, String)]) -> GoogleCloudStorageBuilder {
    let mut builder = GoogleCloudStorageBuilder::new();
    if let Some(path) = env_var(env, "SERVICE_ACCOUNT") {
        builder = builder.with_service_account_path(path);
    }
    env.iter()
        .filter(|(key, _)| key.starts_with("GOOGLE_"))
        .fold(builder, |builder, (key, value)| {
            match key.to_ascii_lowercase().parse() {
                Ok(k) => builder.with_config(k, value),
                Err(_) => builder,
            }
        })
}

/// The Application Default Credentials file `builder` would read, if any.
///
/// Mirrors object_store 0.14's `GoogleCloudStorageBuilder::build`: a service
/// account (path or key) or a bearer token is taken before any ADC file; the
/// ADC file is `ApplicationCredentials`, or else gcloud's file under `$HOME`
/// when it exists.
fn adc_file(builder: &GoogleCloudStorageBuilder, gcloud_adc: Option<&Path>) -> Option<PathBuf> {
    let get = |key| builder.get_config_value(&key);
    if get(GoogleConfigKey::ServiceAccount).is_some()
        || get(GoogleConfigKey::ServiceAccountKey).is_some()
        || get(GoogleConfigKey::BearerToken).is_some()
    {
        return None;
    }
    if let Some(path) = get(GoogleConfigKey::ApplicationCredentials) {
        return Some(PathBuf::from(path));
    }
    gcloud_adc.filter(|p| p.exists()).map(Path::to_owned)
}

/// The command that renews the credential `builder` resolves, when that is a
/// user login gcloud wrote to `gcloud_adc`: `gcloud auth application-default
/// login`. Google refuses that login's refresh token once it expires or needs
/// re-authentication (`invalid_grant`), and logging in again rewrites the file.
///
/// Mirrors object_store 0.14's `GoogleCloudStorageBuilder::build`: a service
/// account (path or key) or a bearer token is taken before any ADC file, and
/// the ADC file is `ApplicationCredentials` or else the gcloud path. Any other
/// credential — a service account, a user login kept elsewhere, an unsigned
/// store — gets no remedy, since that command does not renew it. The caller
/// does not ask when gcloud writes elsewhere (`CLOUDSDK_CONFIG`).
fn gcloud_login_remedy(
    builder: &GoogleCloudStorageBuilder,
    gcloud_adc: &Path,
) -> Option<&'static str> {
    if config_on(builder.get_config_value(&GoogleConfigKey::SkipSignature)) {
        return None;
    }
    let adc = adc_file(builder, Some(gcloud_adc))?;
    (adc == gcloud_adc && read_adc_type(&adc).as_deref() == Some("authorized_user"))
        .then_some(GCLOUD_LOGIN)
}

/// The `type` field of a Google credential file, from its parsed JSON; `None`
/// when the file is missing, is not JSON, or has no string `type`.
fn read_adc_type(path: &Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    json.get("type")?.as_str().map(str::to_owned)
}

/// A credentialed cache's signer: the cache credential's bearer token, asked
/// of the host on every request (the host caches and refreshes it).
struct ContextGcpProvider(Arc<dyn BackendContext>);

impl std::fmt::Debug for ContextGcpProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContextGcpProvider")
    }
}

#[async_trait]
impl CredentialProvider for ContextGcpProvider {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        let material = self.0.material().await.map_err(|e| {
            // The host's own verdict on why there is no material is kept: a
            // refusal stays a refusal, anything else stays retryable.
            let auth = BackendFailure::kind_of(&e) == FailureKind::Auth;
            let source: Box<dyn std::error::Error + Send + Sync> = e.into();
            gcs_error(if auth {
                Box::new(AuthError::new(source))
            } else {
                source
            })
        })?;
        match material.fields.get("token") {
            Some(token) => Ok(Arc::new(GcpCredential {
                bearer: token.clone(),
            })),
            // Core checks the kind before material reaches a backend; a
            // credential without a token is refused here all the same.
            None => Err(gcs_error(Box::new(AuthError::new(
                "the cache credential has no bearer material (`token`)".into(),
            )))),
        }
    }
}

/// `source` as an object_store GCS error.
fn gcs_error(source: Box<dyn std::error::Error + Send + Sync>) -> object_store::Error {
    object_store::Error::Generic {
        store: "GCS",
        source,
    }
}

#[cfg(test)]
mod fake_gcs;
#[cfg(test)]
mod tests;
