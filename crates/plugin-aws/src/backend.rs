//! The aws plugin's remote cache backend: `s3://` and `s3a://` caches.
//!
//! It builds an `object_store` S3 client for each cache and hands it to the
//! `cache-objstore` kit. The kit owns the transfers, their stall bounds and
//! the typing of a refused credential. This module holds what is specific to
//! S3:
//!
//! - The environment: `HEPH_CACHE_<NAME>_*`, then `HEPH_S3_*`, then the
//!   ambient `AWS_*`. The most specific source that sets anything configures
//!   the store alone (see [`SchemeEnv`]). The host hands the backend this
//!   environment. The backend never reads the plugin's own process.
//! - The cache's options, `endpoint` and `region` ([`OPTIONS`]), from
//!   `.hephconfig`. They outrank all three sources. An `http://` endpoint
//!   allows plaintext. Any other option is refused.
//! - The `https://` hosts of AWS's S3, path style and virtual-hosted
//!   ([`https_hosts`]). The host refuses them as a plain HTTP cache and
//!   rewrites them onto `s3://`. Any other S3-compatible store is reached as
//!   `s3://` with an `endpoint`: this backend knows the protocol, not who
//!   serves it.
//! - The cache's credential. With one, the store signs only with its `aws`
//!   material, which it asks of the host ([`BackendContext::material`]) on
//!   each request. Without one, requests go out unsigned. No key, token,
//!   profile or instance endpoint from the environment signs ([`signs`]). On
//!   a cache that names no credential, a signing setting in heph's namespaces
//!   is refused ([`cache_objstore::SigningSetting`]). An ambient one is
//!   ignored.
//! - The credential refusals that S3 does not answer with 401 or 403. An
//!   expired session token is a **400**, recognized by its `<Code>`
//!   ([`S3_AUTH_ERROR_CODES`]).

use cache_objstore::{
    AuthError, Endpoint, MaterialCredential, NoCredential, ObjStoreBackend, SchemeEnv, Signing,
    StatusConnector, bucket_uri, build_with_opts, ensure_rustls_provider_installed, env_prefixes,
    object_prefix, parse_uri, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, HostRewrite, HttpsHost, OpenRequest, Opened,
};
use hplugin::credential::Material;
use object_store::aws::{AmazonS3Builder, AmazonS3ConfigKey, AwsCredential};
use object_store::{ObjectStore, RetryConfig, path::Path as ObjPath};
use std::sync::Arc;
use url::Url;

use crate::{AWS_ACCESS_KEY_ID, AWS_KIND, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN};

/// Whether an S3 setting chooses who signs: a key, a session token, or
/// where a credential comes from (instance metadata, a container or EKS
/// pod endpoint, a web identity token, a role to assume). Every setting
/// about where the bucket is and how requests look is not. A setting
/// object_store adds later counts as one until it is classified here.
pub fn signs(key: &AmazonS3ConfigKey) -> bool {
    !matches!(
        key,
        AmazonS3ConfigKey::Region
            | AmazonS3ConfigKey::DefaultRegion
            | AmazonS3ConfigKey::Bucket
            | AmazonS3ConfigKey::Endpoint
            | AmazonS3ConfigKey::S3Endpoint
            | AmazonS3ConfigKey::VirtualHostedStyleRequest
            | AmazonS3ConfigKey::UnsignedPayload
            | AmazonS3ConfigKey::Checksum
            | AmazonS3ConfigKey::CopyIfNotExists
            | AmazonS3ConfigKey::ConditionalPut
            | AmazonS3ConfigKey::SkipSignature
            | AmazonS3ConfigKey::DisableTagging
            | AmazonS3ConfigKey::DisableBulkDelete
            | AmazonS3ConfigKey::S3Express
            | AmazonS3ConfigKey::RequestPayer
            | AmazonS3ConfigKey::Client(_)
            | AmazonS3ConfigKey::Encryption(_)
    )
}

/// The schemes this backend serves. `s3a` is Hadoop's spelling of the same
/// store, which object_store reads as `s3`.
pub const S3_SCHEMES: &[&str] = &["s3", "s3a"];

/// Environment-variable namespace for every `s3://` cache. Each name is the
/// prefix plus the AWS setting name: `HEPH_S3_ACCESS_KEY_ID` for
/// `AWS_ACCESS_KEY_ID`, `HEPH_S3_ENDPOINT_URL` for `AWS_ENDPOINT_URL`, and so
/// on. object_store's own alias table accepts the
/// names with or without `aws_`, so the `AWS_` part of the name is optional and
/// equivalent (`HEPH_S3_AWS_ACCESS_KEY_ID` names the same setting).
///
/// Two `s3://` caches can live in different accounts, so one cache's own
/// `HEPH_CACHE_<NAME>_*` namespace outranks this one. The host hands it in
/// [`OpenRequest::cache_env_prefix`].
pub const S3_ENV_PREFIX: &str = "HEPH_S3_";

/// The component's local name: it is the aws plugin's `aws.s3`.
pub const S3_BACKEND: &str = "s3";

/// The cache option naming a service to talk to instead of AWS (any
/// S3-compatible store).
pub const ENDPOINT: &str = "endpoint";
/// The cache option naming the region requests are signed for.
pub const REGION: &str = "region";
/// Every cache option this backend takes.
pub const OPTIONS: &[&str] = &[ENDPOINT, REGION];

/// The `https://` hosts AWS's S3 answers on, each written on `s3://`: path
/// style (`s3[.-]<region>.amazonaws.com/<bucket>/…`, and `s3-fips.…`) and
/// virtual-hosted (`<bucket>.s3[.-]<region>.amazonaws.com/…`). Only these are
/// claimed: any other `amazonaws.com` host (an API gateway, a load balancer,
/// even one named `s3-…`) is another service, and stays a plain HTTP cache.
/// No other S3-compatible store's host is claimed: such a store is written as
/// `s3://<bucket>/…` with an `endpoint`.
pub fn https_hosts() -> Vec<HttpsHost> {
    let rewrite = |host: &str, uri: &str| HostRewrite {
        host: host.to_owned(),
        uri: uri.to_owned(),
        options: Default::default(),
    };
    vec![HttpsHost {
        suffix: "amazonaws.com".to_owned(),
        // Virtual-hosted first: a bucket named `s3` would match the path
        // style's `s3.**` too, and lose its name to the path.
        rewrites: vec![
            rewrite("{bucket}.s3.**", "s3://{bucket}/{path}"),
            rewrite("{bucket}.s3-**", "s3://{bucket}/{path}"),
            rewrite("s3.**", "s3://{first}/{rest}"),
            rewrite("s3-fips.**", "s3://{first}/{rest}"),
            // The legacy dash-region host is one label
            // (`s3-us-west-2.amazonaws.com`): `*` stops at it, so a load
            // balancer named `s3-…` (`s3-x-1.<region>.elb.…`) is not taken
            // for it.
            rewrite("s3-*.amazonaws.com", "s3://{first}/{rest}"),
        ],
    }]
}

/// The S3 error codes for a refused credential that S3 answers with a
/// **400**, not a 401 or 403. object_store reports them as an opaque
/// `Generic` error, not as `Unauthenticated`. The most common is an expired
/// `AWS_SESSION_TOKEN` (e.g. one exported from an SSO login).
pub const S3_AUTH_ERROR_CODES: &[&str] = &["ExpiredToken", "InvalidToken", "TokenRefreshRequired"];

/// Every cache backend this plugin provides.
pub fn cache_backends() -> Vec<Arc<dyn CacheBackendFactory>> {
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
            accepts: vec![AWS_KIND.to_owned()],
            env_namespace: S3_ENV_PREFIX.to_owned(),
            kind_label: "s3".to_owned(),
            https_hosts: https_hosts(),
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
    build_retrying(req, credential, retry_config())
}

/// [`build`], its requests retried as `retry` says.
fn build_retrying(
    req: &OpenRequest,
    credential: Option<Arc<dyn BackendContext>>,
    retry: RetryConfig,
) -> anyhow::Result<ObjStoreBackend> {
    use anyhow::Context as _;

    req.take_only_options(OPTIONS)?;
    let url = parse_uri(&req.uri)?;
    let prefix = reject_non_s3(&url)?;
    let bucket = bucket_uri(&url);
    let prefixes = env_prefixes(req, S3_ENV_PREFIX);
    // Each builder's `ConfigKey::from_str` accepts only its own known aliases,
    // so unrelated ambient variables are skipped. An unknown setting with
    // heph's prefix is an error, and a known one replaces the whole ambient
    // environment ([`SchemeEnv`]). The list also holds a long but finite
    // request timeout. [`SchemeEnv::opts`] explains its place in the order.
    // No setting that chooses who signs is kept ([`signs`]): the cache's
    // credential signs, or nothing does.
    let signing = Signing {
        signs,
        credentialed: credential.is_some(),
    };
    let opts =
        SchemeEnv::split_signing::<AmazonS3ConfigKey>(&prefixes, req.env.iter().cloned(), signing)?
            .opts(url.scheme());
    let mut builder = build_with_opts!(AmazonS3Builder, bucket, opts)
        .with_retry(retry)
        .with_http_connector(<StatusConnector>::default());
    // Applied after the environment, so an endpoint or region written in
    // `.hephconfig` wins over `AWS_ENDPOINT_URL` or `AWS_REGION`. The repo's
    // own config says more specifically where its cache is.
    if let Some(endpoint) = req.option(ENDPOINT) {
        builder = builder.with_endpoint(endpoint);
        if endpoint.starts_with("http://") {
            // object_store refuses plaintext HTTP unless told to allow it.
            // An `http://` endpoint in the config allows it.
            builder = builder.with_allow_http(true);
        }
    }
    // Collected whether they come from the config or the environment, because
    // the store's errors quote them and the backend must hide them.
    let mut endpoints = Vec::new();
    for key in [AmazonS3ConfigKey::Endpoint, AmazonS3ConfigKey::S3Endpoint] {
        if let Some(value) = builder.get_config_value(&key) {
            let endpoint = Endpoint::parse(&value)?;
            builder = builder.with_config(key, endpoint.url());
            endpoints.push(endpoint);
        }
    }
    if let Some(region) = req.option(REGION) {
        builder = builder.with_region(region);
    }
    // The cdylib has its own statics, so its own crypto provider.
    ensure_rustls_provider_installed();
    // Either way the store is handed its credential provider, so its build
    // resolves none of its own (instance metadata, a web identity file).
    let builder = match credential {
        Some(ctx) => builder
            .with_skip_signature(false)
            .with_credentials(Arc::new(MaterialCredential::new(ctx, "S3", aws_credential))),
        None => builder
            .with_skip_signature(true)
            .with_credentials(Arc::new(NoCredential::new("S3"))),
    };
    let store = builder
        .build()
        .with_context(|| format!("build S3 store for {bucket}"))?;
    Ok(assemble(Box::new(store), prefix, req.concurrency).hiding(endpoints))
}

/// The kit's backend over `store`, with S3's credential refusals classified
/// by [`classify_store_error`]. `concurrency` bounds the requests in flight.
pub fn assemble(
    store: Box<dyn ObjectStore>,
    prefix: ObjPath,
    concurrency: usize,
) -> ObjStoreBackend {
    // A bound of 0 would wait forever on the first request.
    ObjStoreBackend::new(store, prefix, concurrency.max(1))
        .with_store_error_classifier(classify_store_error)
}

/// The object prefix of an `s3://` (or `s3a://`) URI. The host routes only
/// this backend's schemes here; anything else, or an S3 URI with no bucket, is
/// refused rather than built into a store that points somewhere the config
/// does not say.
fn reject_non_s3(url: &Url) -> anyhow::Result<ObjPath> {
    anyhow::ensure!(
        S3_SCHEMES.contains(&url.scheme()) && url.host_str().is_some(),
        "the aws cache backend serves s3://bucket and s3a://bucket caches, not {}",
        bucket_uri(url)
    );
    object_prefix(url)
}

/// Mark a store error whose code is one of [`S3_AUTH_ERROR_CODES`] as an
/// [`AuthError`]. Pass every other error through.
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
/// one of [`S3_AUTH_ERROR_CODES`]. The whole code is compared, so
/// `ExpiredTokenFoo` does not match, nor does a code elsewhere in the message
/// (in an object key).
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

/// `material` as an S3 signing credential: `access_key_id` and
/// `secret_access_key` with an optional `session_token`, each under any of
/// the spellings the `aws` kind declares (PascalCase too, as the AWS
/// CLI spells them). The host checks the material against the same spellings.
/// Any other material is refused naming what is missing, never with a value.
pub fn aws_credential(material: &Material) -> anyhow::Result<AwsCredential> {
    let key_id = material.field(AWS_ACCESS_KEY_ID);
    let secret = material.field(AWS_SECRET_ACCESS_KEY);
    match (key_id, secret) {
        (Some(key_id), Some(secret)) => Ok(AwsCredential {
            key_id: key_id.to_owned(),
            secret_key: secret.to_owned(),
            token: material.field(AWS_SESSION_TOKEN).map(str::to_owned),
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
