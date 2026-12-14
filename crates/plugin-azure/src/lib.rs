//! The azure plugin's remote cache backend: `az://`, `adl://`, `azure://`,
//! `abfs://` and `abfss://` caches on Azure Blob Storage (and ADLS Gen2), over
//! the `cache-objstore` kit with object_store's Azure store; and its BUILD
//! function, `heph.azure.workload` ([`functions`]).
//!
//! What this plugin owns, and core no longer knows:
//! - the schemes, and which material a credentialed cache takes (`bearer`);
//! - the `HEPH_AZURE_*` namespace, the cache's own `HEPH_CACHE_<NAME>_*` one
//!   (whose prefix the host hands it), and the ambient `AZURE_*` variables,
//!   all read from the environment the host hands it in the open request,
//!   never from the process;
//! - the remedy for a refused Azure CLI login, `az login`;
//! - the `https://` hosts of Blob Storage, ADLS Gen2 and Fabric
//!   ([`HTTPS_HOSTS`]), which the host refuses as a plain HTTP cache and
//!   rewrites onto `az://<container>@<account host>/…`;
//! - which cache options it takes: none.
//!
//! A cache naming a credential signs with that credential's bearer token and
//! nothing else: no `HEPH_*` or ambient variable supplies a credential, and the
//! token is asked of the host, which keeps and refreshes it.

use anyhow::Context as _;
use async_trait::async_trait;
use cache_objstore::{
    ObjStoreBackend, SchemeEnv, build_auth_classified, build_with_opts, classified_builder,
    config_on, ensure_rustls_provider_installed, env_prefixes, material_error, retry_config,
};
use hplugin::cache_backend::{
    BackendContext, BackendDecl, CacheBackendFactory, HostRewrite, HttpsHost, OpenRequest, Opened,
};
use hplugin::credential::Material;
#[cfg(test)]
use object_store::ObjectStore;
use object_store::azure::{AzureConfigKey, AzureCredential, MicrosoftAzure, MicrosoftAzureBuilder};
#[cfg(test)]
use object_store::path::Path as ObjPath;
use object_store::{CredentialProvider, ObjectStoreScheme};
use std::sync::Arc;
use url::Url;

pub mod functions;

classified_builder!(AzureBuilder(MicrosoftAzureBuilder) -> MicrosoftAzure, AzureCredential, "Azure");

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

/// The env-var prefix that scopes a setting to heph's Azure caches: the
/// suffix is any name object_store's `AzureConfigKey` accepts, matched
/// case-insensitively, so `HEPH_AZURE_ACCOUNT_NAME` is
/// `AZURE_STORAGE_ACCOUNT_NAME`. The suffix is that name verbatim, never a
/// shortened one: the full `HEPH_AZURE_AZURE_STORAGE_ACCOUNT_NAME` names the
/// same setting, but `HEPH_AZURE_STORAGE_ACCOUNT_NAME` is refused
/// (`storage_account_name` is no setting). One variable under it replaces the
/// whole ambient environment; see [`SchemeEnv`]. A cache's own
/// `HEPH_CACHE_<NAME>_` namespace outranks it.
pub const AZURE_ENV_PREFIX: &str = "HEPH_AZURE_";

/// The label of these caches in telemetry and diagnostics.
pub const KIND_LABEL: &str = "azure";

/// The command that renews an Azure CLI login.
pub const AZ_LOGIN: &str = "az login";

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
                ObjStoreBackend::over(Arc::clone(store), ObjPath::from("repo"), None)
            }
        };
        Ok(Opened {
            remedy: backend.auth_remedy().map(str::to_owned),
            backend: Arc::new(backend),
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
                    host: "*".to_owned(),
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
    let uri = req.uri.as_str();
    req.take_only_options(&[])?;
    let url = Url::parse(uri).with_context(|| format!("parse remote cache uri {uri}"))?;
    let (scheme, path) = ObjectStoreScheme::parse(&url)
        .with_context(|| format!("recognize remote cache uri scheme {uri}"))?;
    if scheme != ObjectStoreScheme::MicrosoftAzure {
        anyhow::bail!("{uri} is not an Azure Blob Storage uri");
    }
    // The cache's own namespace first, then every Azure cache's: the most
    // specific one that says anything takes the store.
    let prefixes = env_prefixes(req, AZURE_ENV_PREFIX);
    let opts =
        SchemeEnv::split::<AzureConfigKey>(&prefixes, req.env.iter().cloned())?.opts(url.scheme());
    // A cdylib has its own statics, so its own TLS provider.
    ensure_rustls_provider_installed();
    let builder = build_with_opts!(MicrosoftAzureBuilder, uri, opts).with_retry(retry_config());
    let concurrency = req.concurrency.max(1);
    if req.credentialed {
        // The cache's credential is its only identity, and the host owns its
        // remedy.
        let store = builder
            .with_credentials(Arc::new(ContextCredential(ctx)))
            .build()
            .with_context(|| format!("build Azure store for {uri}"))?;
        return Ok(ObjStoreBackend::new(
            Box::new(store),
            path,
            None,
            concurrency,
        ));
    }
    let remedy = azure_cli_login_remedy(&builder);
    let store = build_auth_classified(AzureBuilder(builder), uri)?;
    Ok(ObjStoreBackend::new(
        Box::new(store),
        path,
        remedy,
        concurrency,
    ))
}

/// The command that renews the credential `builder` resolves, when that is the
/// Azure CLI's login (`az account get-access-token`): `az login`.
///
/// Mirrors object_store 0.14's `MicrosoftAzureBuilder::build`: the emulator
/// and an unsigned store use no login; an explicit `CredentialType` decides
/// outright; under `auto` (`resolve_credential_auto`) the CLI is the last
/// configured choice, after any key, token, SAS or service principal — each
/// taken when merely present, even empty, as object_store does.
pub fn azure_cli_login_remedy(builder: &MicrosoftAzureBuilder) -> Option<&'static str> {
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
    cli.then_some(AZ_LOGIN)
}

/// The cache credential's bearer token, asked of the host on each request
/// the store signs: the host keeps the material and refreshes it in place, so
/// a token it renewed is the one the next request carries.
struct ContextCredential(Arc<dyn BackendContext>);

impl std::fmt::Debug for ContextCredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ContextCredential")
    }
}

#[async_trait]
impl CredentialProvider for ContextCredential {
    type Credential = AzureCredential;

    async fn get_credential(&self) -> cache_objstore::object_store::Result<Arc<AzureCredential>> {
        // A refusal the host typed stays a refusal, so the cache is turned
        // off with the remedy rather than retried.
        let material = self
            .0
            .material()
            .await
            .map_err(|e| material_error(STORE, e))?;
        bearer_token(&material)
            .map(|token| Arc::new(AzureCredential::BearerToken(token.to_owned())))
            .map_err(|e| cache_objstore::object_store::Error::Generic {
                store: STORE,
                source: e.into(),
            })
    }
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
mod tests;
