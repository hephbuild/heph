//! The gcp plugin's remote cache backend: `gs://` caches on Google Cloud
//! Storage, over the `cache-objstore` kit's object_store backend.
//!
//! Core keeps the cache's keys, manifests, codec and circuit breaker. This
//! module only builds the GCS store for a cache URI and returns the kit's
//! [`ObjStoreBackend`]. What it decides:
//!
//! - **Who signs.** A cache that names a credential signs with that
//!   credential's `bearer` material, asked of the host on each request, and
//!   with nothing else. A cache that names none sends its requests unsigned:
//!   a public bucket still reads, a private one refuses. No service account,
//!   bearer token, Application Default Credentials file or metadata server
//!   is ever consulted.
//! - **Which environment.** `HEPH_CACHE_<NAME>_*`, then `HEPH_GCS_*`, then the
//!   ambient `GOOGLE_*` variables: the most specific namespace that says
//!   anything configures the store alone (see [`SchemeEnv`]), and only where
//!   the store is and how to reach it ([`signs`] lists what signs). A signing
//!   setting in heph's namespaces on a cache naming no credential is refused
//!   ([`cache_objstore::SigningSetting`]); an ambient one is ignored. All of
//!   it is read from the environment the host hands the backend, never from
//!   the process.

use anyhow::Context;
use async_trait::async_trait;
use cache_objstore::{
    Endpoint, MaterialCredential, NegotiatingConnector, NoCredential, ObjStoreBackend, SchemeEnv,
    Signing, StatusConnector, bucket_uri, env_prefixes, object_prefix, parse_uri, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, OpenRequest, Opened,
};
use hplugin::credential::Material;
use object_store::RetryConfig;
use object_store::gcp::{GcpCredential, GoogleCloudStorageBuilder, GoogleConfigKey};
use std::sync::Arc;

/// The backend component's local name: `gcp.gcs`.
const COMPONENT: &str = "gcs";

/// The URI scheme it serves.
const SCHEME: &str = "gs";

/// The store's name in the errors this plugin adds, as object_store spells
/// its own.
const STORE: &str = "GCS";

/// Env-var prefix that scopes a `gs://` cache setting to heph. The suffix is
/// the store's own setting name, with or without its `GOOGLE_` half:
/// `HEPH_GCS_BASE_URL` for `GOOGLE_BASE_URL`. See [`SchemeEnv`] for why
/// heph's caches get namespaces of their own.
pub const GCS_ENV_PREFIX: &str = "HEPH_GCS_";

/// Whether a GCS setting chooses who signs: every one but where the bucket
/// is and how to reach it. A setting object_store adds later counts as one
/// until it is classified here.
pub fn signs(key: &GoogleConfigKey) -> bool {
    !matches!(
        key,
        GoogleConfigKey::Bucket
            | GoogleConfigKey::BaseUrl
            | GoogleConfigKey::SkipSignature
            | GoogleConfigKey::Client(_)
    )
}

/// Every cache backend this plugin provides.
pub fn cache_backends() -> Vec<Arc<dyn CacheBackendFactory>> {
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
            // auth's `bearer` kind: `token`.
            accepts: vec!["bearer".to_owned()],
            env_namespace: GCS_ENV_PREFIX.to_owned(),
            kind_label: "gcs".to_owned(),
            // None: `https://storage.googleapis.com/<bucket>/…` is a plain
            // HTTP cache (a public bucket read unsigned). Claiming the host
            // would refuse existing configs that use it.
            https_hosts: Vec::new(),
        }
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        // No remedy: a credentialed cache has the host's, and an unsigned
        // one has no credential to renew.
        Ok(Opened {
            backend: Arc::new(build(&req, ctx)?),
            remedy: None,
        })
    }
}

/// The store for one cache, as [`GcsBackend::open`] builds it. Synchronous:
/// nothing here touches the network, so no credential is read until the first
/// operation.
pub fn build(req: &OpenRequest, ctx: Arc<dyn BackendContext>) -> anyhow::Result<ObjStoreBackend> {
    build_retrying(req, ctx, retry_config())
}

/// [`build`], its requests retried as `retry` says.
fn build_retrying(
    req: &OpenRequest,
    ctx: Arc<dyn BackendContext>,
    retry: RetryConfig,
) -> anyhow::Result<ObjStoreBackend> {
    let url = parse_uri(&req.uri)?;
    let bucket = bucket_uri(&url);
    anyhow::ensure!(
        url.host_str().is_some(),
        "the gcp cache backend serves gs://bucket caches, not {bucket}"
    );
    // No cache option: `endpoint` or `region` would point the cache
    // somewhere its config does not say.
    req.take_only_options(&[])?;
    let prefixes = env_prefixes(req, GCS_ENV_PREFIX);
    let genv = SchemeEnv::split_signing::<GoogleConfigKey>(
        &prefixes,
        req.env.iter().cloned(),
        Signing {
            signs,
            credentialed: req.credentialed,
        },
    )?;
    // Ambient: the `GOOGLE_*` names object_store's own `from_env` reads, from
    // the handed environment. Folding the whole environment instead would let
    // a bare `BUCKET` or `BASE_URL` redirect the cache. Scoped: only what the
    // namespace says, nothing ambient.
    let settings = if genv.scoped.is_empty() {
        genv.ambient
            .into_iter()
            .filter(|(key, _)| key.starts_with("GOOGLE_"))
            .map(|(key, value)| (key.to_ascii_lowercase(), value))
            .collect()
    } else {
        genv.scoped
    };
    let builder = settings.iter().fold(
        GoogleCloudStorageBuilder::new(),
        |builder, (key, value)| match key.parse() {
            Ok(k) => builder.with_config(k, value),
            Err(_) => builder,
        },
    );
    // The store's errors quote it.
    let endpoint = builder
        .get_config_value(&GoogleConfigKey::BaseUrl)
        .map(|value| Endpoint::parse(&value))
        .transpose()?;
    let builder = match &endpoint {
        Some(endpoint) => builder.with_base_url(endpoint.url()),
        None => builder,
    };
    // HTTP/2 (falling back to HTTP/1.1). object_store's default is HTTP/1.1
    // only, which opens a great many connections.
    let builder = builder
        .with_url(bucket.as_str())
        .with_retry(retry)
        .with_http_connector(StatusConnector(NegotiatingConnector::new(bucket.as_str())));
    // The builder consumes only the bucket from the URL; the key prefix is the
    // path, as `parse_url_opts` would take it.
    let prefix = object_prefix(&url)?;
    // Either way the store is handed its credential provider, so its build
    // resolves none of its own (it would read an ADC file under the
    // process's `$HOME`).
    let builder = if req.credentialed {
        // The cache's credential is its only identity.
        builder
            .with_skip_signature(false)
            .with_credentials(Arc::new(MaterialCredential::new(
                ctx,
                STORE,
                gcp_credential,
            )))
    } else {
        builder
            .with_skip_signature(true)
            .with_credentials(Arc::new(NoCredential::new(STORE)))
    };
    let store = builder
        .build()
        .with_context(|| format!("build GCS store for {bucket}"))?;
    Ok(ObjStoreBackend::new(Box::new(store), prefix, req.concurrency.max(1)).hiding(endpoint))
}

/// A credentialed cache's signer: the cache credential's bearer `token`.
/// Core checks the kind before material reaches a backend; a credential
/// without a token is refused here all the same.
fn gcp_credential(material: &Material) -> anyhow::Result<GcpCredential> {
    match material.field(&["token"]) {
        Some(token) => Ok(GcpCredential {
            bearer: token.to_owned(),
        }),
        None => anyhow::bail!("the cache credential has no bearer material (`token`)"),
    }
}

#[cfg(test)]
mod fake_gcs;
#[cfg(test)]
mod tests;
