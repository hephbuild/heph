//! What every vendor cache backend plugin does the same way when it builds its
//! store: the environment namespaces it reads, the `.hephconfig` settings it
//! refuses, the store built behind the kit's auth classifier, and the host's
//! refusal to hand it material turned into a store error.
//!
//! Written once here so the three plugins cannot drift: a backend that types a
//! host refusal differently from the others would turn a cache off without
//! the remedy, or retry a credential that will never work.

use crate::auth::{AuthError, auth_classifying, no_transient_source};
use anyhow::Context as _;
use hplugin::cache_backend::{BackendFailure, FailureKind, OpenRequest};
use object_store::CredentialProvider;
use std::sync::Arc;

/// The environment namespaces a cache reads, most specific first: the cache's
/// own `HEPH_CACHE_<NAME>_` (when the host names one), then every cache of the
/// backend's kind (`backend_prefix`). See [`SchemeEnv`](crate::SchemeEnv) for
/// what the order buys.
pub fn env_prefixes<'a>(req: &'a OpenRequest, backend_prefix: &'a str) -> Vec<&'a str> {
    [req.cache_env_prefix.as_str(), backend_prefix]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect()
}

/// Refuse a cache's `endpoint` and `region`, which are S3's settings, on any
/// other backend. Silently dropping them would leave a cache pointed at the
/// wrong host with nothing in the output saying so.
pub fn reject_endpoint_and_region(req: &OpenRequest) -> anyhow::Result<()> {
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

/// The host's failure to hand a cache credential's material, as an error of
/// `store`. A refusal the host typed stays one (an [`AuthError`], so the cache
/// is turned off with its remedy); anything else (a credential skipped or
/// lapsed) stays the host's to read.
pub fn material_error(store: &'static str, e: anyhow::Error) -> object_store::Error {
    let auth = BackendFailure::kind_of(&e) == FailureKind::Auth;
    let source: Box<dyn std::error::Error + Send + Sync> = e.into();
    object_store::Error::Generic {
        store,
        source: if auth {
            Box::new(AuthError::new(source))
        } else {
            source
        },
    }
}

/// A vendor store builder, as [`build_auth_classified`] needs it.
pub trait ClassifiedBuilder: Clone {
    /// The store it builds.
    type Store;
    /// The credential the store signs with.
    type Credential: std::fmt::Debug + Send + Sync + 'static;
    /// The store's name in an error: `S3`, `GCS`, `Azure`.
    const STORE: &'static str;

    fn build_store(self) -> object_store::Result<Self::Store>;
    /// The credential provider `store` resolved.
    fn resolved(store: &Self::Store)
    -> &Arc<dyn CredentialProvider<Credential = Self::Credential>>;
    fn with_provider(
        self,
        provider: Arc<dyn CredentialProvider<Credential = Self::Credential>>,
    ) -> Self;
}

/// Build `builder`'s store with the credential provider it would pick on its
/// own, run behind [`auth_classifying`], so a credential source's refusal
/// reaches the host as an auth failure.
///
/// Built twice: the first build resolves the provider, the second runs it
/// behind the classifier. Neither build touches the network.
pub fn build_auth_classified<B: ClassifiedBuilder>(
    builder: B,
    uri: &str,
) -> anyhow::Result<B::Store> {
    let resolved = builder
        .clone()
        .build_store()
        .with_context(|| format!("build {} store for {uri}", B::STORE))?;
    builder
        .with_provider(auth_classifying(
            B::resolved(&resolved),
            no_transient_source,
        ))
        .build_store()
        .with_context(|| format!("build {} store for {uri}", B::STORE))
}

/// [`ClassifiedBuilder`] for one object_store builder.
macro_rules! classified_builder {
    ($feature:literal, $module:ident, $builder:ident, $store:ident, $credential:ident, $name:literal) => {
        #[cfg(feature = $feature)]
        impl ClassifiedBuilder for object_store::$module::$builder {
            type Store = object_store::$module::$store;
            type Credential = object_store::$module::$credential;
            const STORE: &'static str = $name;

            fn build_store(self) -> object_store::Result<Self::Store> {
                self.build()
            }

            fn resolved(
                store: &Self::Store,
            ) -> &Arc<dyn CredentialProvider<Credential = Self::Credential>> {
                store.credentials()
            }

            fn with_provider(
                self,
                provider: Arc<dyn CredentialProvider<Credential = Self::Credential>>,
            ) -> Self {
                self.with_credentials(provider)
            }
        }
    };
}

classified_builder!("aws", aws, AmazonS3Builder, AmazonS3, AwsCredential, "S3");
classified_builder!(
    "gcp",
    gcp,
    GoogleCloudStorageBuilder,
    GoogleCloudStorage,
    GcpCredential,
    "GCS"
);
classified_builder!(
    "azure",
    azure,
    MicrosoftAzureBuilder,
    MicrosoftAzure,
    AzureCredential,
    "Azure"
);

#[cfg(test)]
mod tests {
    use super::*;

    fn req(endpoint: Option<&str>, region: Option<&str>, prefix: &str) -> OpenRequest {
        OpenRequest {
            uri: "gs://bucket/p".to_owned(),
            endpoint: endpoint.map(str::to_owned),
            region: region.map(str::to_owned),
            cache_env_prefix: prefix.to_owned(),
            ..OpenRequest::default()
        }
    }

    #[test]
    fn the_cache_namespace_outranks_the_backend_one() {
        let r = req(None, None, "HEPH_CACHE_CI_");
        assert_eq!(
            env_prefixes(&r, "HEPH_GCS_"),
            ["HEPH_CACHE_CI_", "HEPH_GCS_"]
        );
        let r = req(None, None, "");
        assert_eq!(env_prefixes(&r, "HEPH_GCS_"), ["HEPH_GCS_"]);
    }

    #[test]
    fn endpoint_and_region_are_refused_naming_the_field() {
        reject_endpoint_and_region(&req(None, None, "")).expect("neither set");
        let err = reject_endpoint_and_region(&req(Some("http://x"), Some("r"), ""))
            .expect_err("endpoint refused");
        assert!(err.to_string().contains("`endpoint`"), "{err}");
        let err =
            reject_endpoint_and_region(&req(None, Some("r"), "")).expect_err("region refused");
        assert!(err.to_string().contains("`region`"), "{err}");
    }

    #[test]
    fn a_typed_host_refusal_stays_an_auth_error() {
        let refused = material_error("GCS", BackendFailure::auth(anyhow::anyhow!("no")));
        assert!(crate::is_auth_chain(&anyhow::Error::new(refused)));
        let lapsed = material_error("GCS", anyhow::anyhow!("lapsed"));
        assert!(!crate::is_auth_chain(&anyhow::Error::new(lapsed)));
        // A host skip, as the SDK hands it over (its marker under a link of
        // its own), is boxed without losing the marker and is not an auth
        // failure.
        let skip = anyhow::Error::new(BackendFailure::new(
            FailureKind::Skip,
            anyhow::anyhow!("skipped"),
        ))
        .context("the host's answer to material");
        let skipped = anyhow::Error::new(material_error("GCS", skip));
        assert!(!crate::is_auth_chain(&skipped));
        assert_eq!(BackendFailure::kind_of(&skipped), FailureKind::Skip);
    }
}
