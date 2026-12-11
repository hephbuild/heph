//! The aws plugin's remote cache backend: `s3://` and `s3a://` caches (D16).
//!
//! It builds an `object_store` S3 client for each cache and hands it to the
//! `cache-objstore` kit, which owns the transfers, their stall bounds and the
//! typing of a refused credential. What is S3's own lives here:
//!
//! - the environment: `HEPH_CACHE_<NAME>_*`, then `HEPH_S3_*`, then the
//!   ambient `AWS_*`, the most specific that says anything taking the store
//!   alone (see [`SchemeEnv`]), all read from the environment the host hands
//!   the backend, never from the plugin's own process;
//! - the cache's `endpoint` and `region` from `.hephconfig`, which outrank all
//!   three, and the `http://` endpoint opt-in to plaintext;
//! - the cache's credential: with one, its `aws` material, asked of the host
//!   ([`BackendContext::material`]) on each request, is the only identity the
//!   store signs with;
//! - S3's credential refusals in disguise: an expired session token is a
//!   **400**, read from its `<Code>` ([`S3_AUTH_ERROR_CODES`]).

use cache_objstore::object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, AwsCredential};
use cache_objstore::object_store::{
    self, CredentialProvider, ObjectStore, ObjectStoreScheme, path::Path as ObjPath,
};
use cache_objstore::{
    AuthError, ObjStoreBackend, SchemeEnv, auth_classifying, build_with_opts,
    ensure_rustls_provider_installed, no_transient_source, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, BackendFailure, CacheBackendFactory, FailureKind, OpenRequest,
    Opened,
};
use hplugin::credential::Material;
use hplugin::credential::source::MaterialKind;
use std::sync::Arc;
use url::Url;

use crate::{AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN};

/// The schemes this backend serves. `s3a` is Hadoop's spelling of the same
/// store, which object_store reads as `s3`.
pub const S3_SCHEMES: &[&str] = &["s3", "s3a"];

/// Environment-variable namespace for every `s3://` cache. Each name is the
/// prefix plus the AWS setting name, so the translation is mechanical:
/// `HEPH_S3_ACCESS_KEY_ID` for `AWS_ACCESS_KEY_ID`, `HEPH_S3_ENDPOINT_URL` for
/// `AWS_ENDPOINT_URL`, and so on. object_store's own alias table accepts the
/// names with or without `aws_`, so the `AWS_` part of the name is optional and
/// equivalent (`HEPH_S3_AWS_ACCESS_KEY_ID` names the same setting).
///
/// A store kind is not always specific enough — two `s3://` caches can live in
/// different accounts — so one cache's own `HEPH_CACHE_<NAME>_*` namespace,
/// which the host hands in [`OpenRequest::cache_env_prefix`], outranks this.
pub const S3_ENV_PREFIX: &str = "HEPH_S3_";

/// The component's local name: it is the aws plugin's `aws.s3`.
pub const S3_BACKEND: &str = "s3";

/// S3 error codes meaning the request's credentials are no good, which S3
/// answers with a **400** rather than 401/403 — so object_store reports them
/// as an opaque `Generic` error instead of `Unauthenticated`. The commonest is
/// an expired `AWS_SESSION_TOKEN` (e.g. one exported from an SSO login).
pub const S3_AUTH_ERROR_CODES: &[&str] = &["ExpiredToken", "InvalidToken", "TokenRefreshRequired"];

/// Every cache backend this plugin provides.
pub fn backends() -> Vec<Arc<dyn CacheBackendFactory>> {
    vec![Arc::new(S3Backend)]
}

/// `s3://` and `s3a://` caches.
#[derive(Debug)]
pub struct S3Backend;

#[async_trait::async_trait]
impl CacheBackendFactory for S3Backend {
    fn name(&self) -> &str {
        S3_BACKEND
    }

    fn declaration(&self) -> BackendDecl {
        BackendDecl {
            schemes: S3_SCHEMES.iter().map(|s| (*s).to_owned()).collect(),
            accepts: vec![MaterialKind::Aws],
            env_namespace: S3_ENV_PREFIX.to_owned(),
            kind_label: "s3".to_owned(),
        }
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        let credential = req.credentialed.then_some(ctx);
        let backend = build(&req, credential)?;
        // No remedy: object_store reads S3 credentials from the environment
        // only, and no login command refreshes that; a cache credential has
        // the host's own.
        Ok(Opened {
            backend: Arc::new(backend),
            remedy: None,
        })
    }
}

/// The backend for one cache. Pure and synchronous: it builds the client only,
/// and no request is made, so no credential is read, until the first
/// operation.
///
/// `credential`: the cache's credential, when it names one. Its material is
/// then the only identity the store signs with; endpoint, region and transfer
/// settings still apply.
pub fn build(
    req: &OpenRequest,
    credential: Option<Arc<dyn BackendContext>>,
) -> anyhow::Result<ObjStoreBackend> {
    use anyhow::Context as _;

    let uri = req.uri.as_str();
    let url = Url::parse(uri).with_context(|| format!("parse remote cache uri {uri}"))?;
    let prefix = reject_non_s3(&url)?;
    let prefixes: Vec<&str> = Some(req.cache_env_prefix.as_str())
        .filter(|p| !p.is_empty())
        .into_iter()
        .chain(std::iter::once(S3_ENV_PREFIX))
        .collect();
    // Each builder's `ConfigKey::from_str` accepts only its own known aliases,
    // so unrelated variables are skipped — unless they carry heph's prefix,
    // which replaces the ambient environment outright ([`SchemeEnv`]). The
    // list also carries a lifted-but-finite request timeout; see
    // [`SchemeEnv::opts`] for why it sits where it does.
    let opts = SchemeEnv::split::<AmazonS3ConfigKey>(&prefixes, req.env.iter().cloned())?
        .opts(url.scheme());
    let mut builder = build_with_opts!(AmazonS3Builder, uri, opts).with_retry(retry_config());
    // Applied *after* the env fold so an endpoint/region written in
    // `.hephconfig` wins over an ambient `AWS_ENDPOINT_URL` / `AWS_REGION` —
    // the repo's own config is the more specific statement of where its cache
    // lives.
    if let Some(endpoint) = &req.endpoint {
        builder = builder.with_endpoint(endpoint);
        if endpoint.starts_with("http://") {
            // object_store refuses plaintext HTTP unless asked; spelling out
            // `http://` in the config is the ask.
            builder = builder.with_allow_http(true);
        }
    }
    if let Some(region) = &req.region {
        builder = builder.with_region(region);
    }
    // The cdylib has its own statics, so its own crypto provider.
    ensure_rustls_provider_installed();
    let store = match credential {
        Some(ctx) => builder
            .with_credentials(Arc::new(ContextAwsProvider(ctx)))
            .build()
            .with_context(|| format!("build S3 store for {uri}"))?,
        None => {
            // Built twice: the first build resolves the credential provider
            // the builder would pick, the second runs it behind the kit's
            // auth classification. Neither build touches the network.
            let resolved = builder
                .clone()
                .build()
                .with_context(|| format!("build S3 store for {uri}"))?;
            builder
                .with_credentials(auth_classifying(
                    resolved.credentials(),
                    no_transient_source,
                ))
                .build()
                .with_context(|| format!("build S3 store for {uri}"))?
        }
    };
    Ok(assemble(Box::new(store), prefix, req.concurrency))
}

/// The kit's backend over `store`, S3's disguised credential refusals
/// classified. `concurrency` bounds the requests in flight.
pub fn assemble(
    store: Box<dyn ObjectStore>,
    prefix: ObjPath,
    concurrency: usize,
) -> ObjStoreBackend {
    // A bound of 0 would wait forever on the first request.
    ObjStoreBackend::new(store, prefix, None, concurrency.max(1))
        .with_store_error_classifier(classify_store_error)
}

/// The object prefix of an `s3://` (or `s3a://`) URI. The host routes only
/// this backend's schemes here; anything else, or an S3 URI with no bucket, is
/// refused rather than built into a store that points somewhere the config
/// does not say.
fn reject_non_s3(url: &Url) -> anyhow::Result<ObjPath> {
    match ObjectStoreScheme::parse(url) {
        Ok((ObjectStoreScheme::AmazonS3, path)) if S3_SCHEMES.contains(&url.scheme()) => Ok(path),
        _ => anyhow::bail!(
            "the aws cache backend serves s3://bucket and s3a://bucket caches, not {url}"
        ),
    }
}

/// Mark a store error that is an S3 credential rejection in disguise (see
/// [`S3_AUTH_ERROR_CODES`]) as an [`AuthError`]; pass everything else through.
///
/// The status is crate-private in object_store, so the code is read from the
/// response body it folds into the message. A `HEAD` response has no body and
/// cannot be classified this way; a cache's first `GET` (a manifest read)
/// still is, and disables it for every op.
pub fn classify_store_error(e: object_store::Error) -> object_store::Error {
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
pub fn has_s3_auth_code(e: &(dyn std::error::Error + 'static)) -> bool {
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

/// The cache credential's `aws` material, asked of the host on every request:
/// the host decides whether what it holds is still good, and refreshes it when
/// it is not.
struct ContextAwsProvider(Arc<dyn BackendContext>);

impl std::fmt::Debug for ContextAwsProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContextAwsProvider")
    }
}

#[async_trait::async_trait]
impl CredentialProvider for ContextAwsProvider {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        let material = self.0.material().await.map_err(|e| {
            // A refusal the host typed stays one; anything else (a skipped
            // or lapsed credential) is the host's to read.
            let auth = BackendFailure::kind_of(&e) == FailureKind::Auth;
            let source: Box<dyn std::error::Error + Send + Sync> = e.into();
            object_store::Error::Generic {
                store: "S3",
                source: if auth {
                    Box::new(AuthError::new(source))
                } else {
                    source
                },
            }
        })?;
        aws_credential(&material)
            .map(Arc::new)
            .map_err(|e| object_store::Error::Generic {
                store: "S3",
                source: e.into(),
            })
    }
}

/// The first of `names` that `material` has a field for.
fn field<'m>(material: &'m Material, names: &[&str]) -> Option<&'m String> {
    names.iter().find_map(|n| material.fields.get(*n))
}

/// `material` as an S3 signing credential: `access_key_id` and
/// `secret_access_key` (PascalCase too, as the AWS CLI spells them) with an
/// optional `session_token`. Any other material is refused naming what is
/// missing, never with a value.
pub fn aws_credential(material: &Material) -> anyhow::Result<AwsCredential> {
    let key_id = field(material, AWS_ACCESS_KEY_ID);
    let secret = field(material, AWS_SECRET_ACCESS_KEY);
    match (key_id, secret) {
        (Some(key_id), Some(secret)) => Ok(AwsCredential {
            key_id: key_id.clone(),
            secret_key: secret.clone(),
            token: field(material, AWS_SESSION_TOKEN).cloned(),
        }),
        (key_id, _) => {
            let missing = if key_id.is_some() {
                "secret_access_key"
            } else {
                "access_key_id"
            };
            anyhow::bail!(
                "the cache takes aws material; the credential has no `{missing}` (it yielded \
                 fields [{}])",
                material
                    .fields
                    .keys()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        }
    }
}

#[cfg(test)]
mod fake_s3;
#[cfg(test)]
mod tests;
