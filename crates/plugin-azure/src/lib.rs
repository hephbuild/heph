//! The azure plugin's remote cache backend, and its BUILD functions
//! ([`functions`]). One of them, `heph.azure.blob(...)`, downloads one blob
//! ([`blob`]). The backend serves `az://`, `adl://`, `azure://`, `abfs://` and
//! `abfss://` caches on Azure Blob Storage and ADLS Gen2. It uses the
//! `cache-objstore` kit with object_store's Azure store.
//!
//! What this plugin owns, and core does not know:
//! - the schemes, and which material a credentialed cache takes (`bearer`);
//! - the environment variables: the `HEPH_AZURE_*` namespace, the cache's own
//!   `HEPH_CACHE_<NAME>_*` one (the host hands over its prefix), and the
//!   ambient `AZURE_*` variables. It reads them from the environment in the
//!   host's open request, never from the process;
//! - which of those settings choose who signs ([`signs`]). It uses none of
//!   them, and refuses one in heph's namespaces on a cache naming no
//!   credential ([`cache_objstore::SigningSetting`]);
//! - the `https://` hosts of Blob Storage, ADLS Gen2 and Fabric
//!   ([`HTTPS_HOSTS`]), which the host refuses as a plain HTTP cache and
//!   rewrites onto `az://<container>@<account host>/…`;
//! - which cache options it takes: none.
//!
//! A cache naming a credential signs with that credential's bearer token and
//! nothing else: no `HEPH_*` or ambient variable supplies a credential. The
//! backend asks the host for the token, and the host keeps and refreshes it. A
//! cache naming no credential sends its requests unsigned.

use async_trait::async_trait;
use cache_objstore::{
    Endpoint, MaterialCredential, NoCredential, ObjStoreBackend, SchemeEnv, Signing,
    StatusConnector, bucket_uri, build_with_opts, ensure_rustls_provider_installed, env_prefixes,
    object_prefix, parse_uri, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, HostRewrite, HttpsHost, OpenRequest, Opened,
};
use hplugin::credential::Material;
#[cfg(test)]
use object_store::ObjectStore;
use object_store::RetryConfig;
use object_store::azure::{AzureConfigKey, AzureCredential, MicrosoftAzureBuilder};
#[cfg(test)]
use object_store::path::Path as ObjPath;
use std::sync::Arc;
use url::Url;

// The `htspec` derive macros expand to `crate::htvalue` / `crate::htspec`.
pub(crate) use hcore::htvalue;
pub(crate) use hplugin::htspec;

mod blob;
pub mod functions;

/// The material kind this backend accepts, by the name auth registers it
/// under, and its one field.
const BEARER_KIND: &str = "bearer";
const BEARER_TOKEN: &str = "token";

/// This plugin's name, as its manifest entry spells it.
pub const PLUGIN: &str = "azure";

/// The URI schemes this backend serves: every spelling object_store's Azure
/// store recognizes.
pub const SCHEMES: [&str; 5] = ["az", "adl", "azure", "abfs", "abfss"];

/// The `https://` host suffixes of the stores this backend serves: Blob
/// Storage, ADLS Gen2 and their Fabric counterparts.
pub const HTTPS_HOSTS: [&str; 4] = [
    "blob.core.windows.net",
    "dfs.core.windows.net",
    "blob.fabric.microsoft.com",
    "dfs.fabric.microsoft.com",
];

/// `https://<account host>/<container>/<path>` on `az://`, which keeps the
/// account: object_store reads it from the user part's host.
const HTTPS_REWRITE: &str = "az://{first}@{host}/{rest}";

/// The prefix of an environment variable that sets heph's Azure caches only.
/// The suffix is any name object_store's `AzureConfigKey` accepts, matched
/// case-insensitively, so `HEPH_AZURE_ACCOUNT_NAME` is
/// `AZURE_STORAGE_ACCOUNT_NAME`. The suffix is that name verbatim, never a
/// shortened one. The full `HEPH_AZURE_AZURE_STORAGE_ACCOUNT_NAME` names the
/// same setting, but `HEPH_AZURE_STORAGE_ACCOUNT_NAME` is refused, because
/// `storage_account_name` is not a setting. One variable with this prefix
/// replaces the whole ambient environment; see [`SchemeEnv`]. A cache's own
/// `HEPH_CACHE_<NAME>_` namespace takes precedence over it.
pub const AZURE_ENV_PREFIX: &str = "HEPH_AZURE_";

/// The label of these caches in telemetry and diagnostics.
pub const KIND_LABEL: &str = "azure";

/// The store name object_store gives its Azure errors, kept on the errors
/// this plugin adds so they read alike.
const STORE: &str = "MicrosoftAzure";

/// Every cache backend this plugin provides.
pub fn cache_backends() -> Vec<Arc<dyn CacheBackendFactory>> {
    vec![Arc::new(Azure::default())]
}

/// The Azure cache backend. Its component has no local name: it is reachable
/// as the plugin, `azure`.
#[derive(Default)]
pub struct Azure {
    /// Where the store comes from: the URI, or (in tests) a fixed store.
    source: StoreSource,
}

#[derive(Default)]
enum StoreSource {
    /// Built from the cache's URI and the environment, as a real cache is.
    #[default]
    Uri,
    /// A store a test hands in, behind the same assembly as a real one.
    #[cfg(test)]
    Fixed(Arc<dyn ObjectStore>),
}

impl std::fmt::Debug for Azure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Azure")
    }
}

#[async_trait]
impl CacheBackendFactory for Azure {
    fn name(&self) -> &str {
        ""
    }

    fn declaration(&self) -> BackendDecl {
        declaration()
    }

    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened> {
        let backend = match &self.source {
            StoreSource::Uri => open_backend(&req, ctx)?,
            #[cfg(test)]
            StoreSource::Fixed(store) => {
                ObjStoreBackend::over(Arc::clone(store), ObjPath::from("repo"))
            }
        };
        // No remedy: a credentialed cache has the host's, and an unsigned
        // one has no credential to renew.
        Ok(Opened {
            backend: Arc::new(backend),
            remedy: None,
        })
    }
}

/// What this backend serves: [`SCHEMES`], with a credential's `bearer` token.
pub fn declaration() -> BackendDecl {
    BackendDecl {
        schemes: SCHEMES.iter().map(|s| (*s).to_owned()).collect(),
        accepts: vec![BEARER_KIND.to_owned()],
        env_namespace: AZURE_ENV_PREFIX.to_owned(),
        kind_label: KIND_LABEL.to_owned(),
        https_hosts: HTTPS_HOSTS
            .iter()
            .map(|suffix| HttpsHost {
                suffix: (*suffix).to_owned(),
                rewrites: vec![HostRewrite {
                    host: "**".to_owned(),
                    uri: HTTPS_REWRITE.to_owned(),
                    options: Default::default(),
                }],
            })
            .collect(),
    }
}

/// Build the backend for one cache. Synchronous and offline: it constructs
/// the client only, and the first request surfaces a refused credential.
///
/// Every cache option (`endpoint`, `region`) is refused rather than dropped:
/// a cache pointed at a host its config does not name would otherwise fail
/// with nothing saying why. An Azure endpoint goes in `HEPH_AZURE_ENDPOINT`
/// (or the cache's own namespace) instead.
pub fn open_backend(
    req: &OpenRequest,
    ctx: Arc<dyn BackendContext>,
) -> anyhow::Result<ObjStoreBackend> {
    open_retrying(req, ctx, retry_config())
}

/// [`open_backend`], its requests retried as `retry` says.
fn open_retrying(
    req: &OpenRequest,
    ctx: Arc<dyn BackendContext>,
    retry: RetryConfig,
) -> anyhow::Result<ObjStoreBackend> {
    req.take_only_options(&[])?;
    let url = parse_uri(&req.uri)?;
    let container = shown_uri(&url);
    // The host routes only these schemes here: it has rewritten an `https://`
    // host of [`HTTPS_HOSTS`] onto `az://`.
    anyhow::ensure!(
        SCHEMES.contains(&url.scheme()) && url.host_str().is_some(),
        "{container} is not an Azure Blob Storage uri"
    );
    let path = object_prefix(&url)?;
    // The cache's own namespace first, then every Azure cache's: the most
    // specific one that says anything takes the store.
    let prefixes = env_prefixes(req, AZURE_ENV_PREFIX);
    // No setting choosing who signs survives ([`signs`]): the cache's
    // credential signs, or nothing does.
    let signing = Signing {
        signs,
        credentialed: req.credentialed,
    };
    let opts =
        SchemeEnv::split_signing::<AzureConfigKey>(&prefixes, req.env.iter().cloned(), signing)?
            .opts(url.scheme());
    // A cdylib has its own statics, so its own TLS provider.
    ensure_rustls_provider_installed();
    let store_uri = store_uri(&url);
    let builder = build_with_opts!(MicrosoftAzureBuilder, store_uri, opts)
        .with_retry(retry)
        .with_http_connector(<StatusConnector>::default());
    // The store's errors quote it.
    let endpoint = builder
        .get_config_value(&AzureConfigKey::Endpoint)
        .map(|value| Endpoint::parse(&value))
        .transpose()?;
    let builder = match &endpoint {
        Some(endpoint) => builder.with_endpoint(endpoint.url().to_owned()),
        None => builder,
    };
    // Either way the store is handed its credential provider, so its build
    // resolves none of its own (a CLI login, a managed identity).
    let builder = if req.credentialed {
        // The cache's credential is its only identity, and the host owns its
        // remedy.
        builder
            .with_skip_signature(false)
            .with_credentials(Arc::new(MaterialCredential::new(
                ctx,
                STORE,
                azure_credential,
            )))
    } else {
        builder
            .with_skip_signature(true)
            .with_credentials(Arc::new(NoCredential::new(STORE)))
    };
    let store = builder.build().map_err(|e| {
        let building = format!("build Azure store for {container}");
        if container == store_uri {
            anyhow::Error::new(e).context(building)
        } else {
            // It may quote the user part, which `container` leaves out.
            anyhow::anyhow!(
                "{building}: the reason is not shown, since the uri has a user part that may be \
                 a login; write az://<container>/… or \
                 az://<container>@<account>.blob.core.windows.net/…, without a password"
            )
        }
    })?;
    Ok(ObjStoreBackend::new(Box::new(store), path, req.concurrency.max(1)).hiding(endpoint))
}

/// All that object_store's builder reads of a cache's URI: the scheme, the
/// host, and the user part, which is the container before an account's host.
fn store_uri(url: &Url) -> String {
    match (url.username(), url.host_str()) {
        ("", _) | (_, None) => bucket_uri(url),
        (user, Some(host)) => format!("{}://{user}@{host}", url.scheme()),
    }
}

/// What an error says of a cache's URI: [`store_uri`], without a user part
/// that may be a login and not a container. That is a user part beside a
/// password, or before a host that is a container itself (it has no dot).
fn shown_uri(url: &Url) -> String {
    let account = url.host_str().is_some_and(|host| host.contains('.'));
    if account && url.password().is_none() {
        store_uri(url)
    } else {
        bucket_uri(url)
    }
}

/// Whether an Azure setting chooses who signs: a key, a SAS, a token, a
/// service principal, a managed identity, the CLI, a Fabric session, or the
/// credential type. A setting that says where the account and container are,
/// or how to reach them, does not. A setting that a later object_store adds
/// counts as one that signs until it is classified here.
pub fn signs(key: &AzureConfigKey) -> bool {
    !matches!(
        key,
        AzureConfigKey::AccountName
            | AzureConfigKey::UseEmulator
            | AzureConfigKey::Endpoint
            | AzureConfigKey::UseFabricEndpoint
            | AzureConfigKey::SkipSignature
            | AzureConfigKey::ContainerName
            | AzureConfigKey::DisableTagging
            | AzureConfigKey::EncryptionKey
            | AzureConfigKey::Client(_)
    )
}

/// The cache credential's bearer token as the store's credential. The store
/// asks the host for it on each request it signs. The host keeps the material
/// and refreshes it in place, so the next request carries a renewed token.
fn azure_credential(material: &Material) -> anyhow::Result<AzureCredential> {
    bearer_token(material).map(|token| AzureCredential::BearerToken(token.to_owned()))
}

/// The `token` of `material`, the one kind this backend accepts. Names the
/// fields it did yield, never their values.
pub fn bearer_token(material: &Material) -> anyhow::Result<&str> {
    if let Some(token) = material.field(&[BEARER_TOKEN]) {
        return Ok(token);
    }
    let yielded: Vec<&str> = material.fields.keys().map(String::as_str).collect();
    anyhow::bail!(
        "the cache credential has no bearer material: it yields {}; an Azure cache \
         accepts bearer (`token`)",
        if yielded.is_empty() {
            "no fields".to_owned()
        } else {
            yielded.join(", ")
        }
    )
}

#[cfg(test)]
mod linked_tests;
#[cfg(test)]
mod tests;
