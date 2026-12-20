//! What every vendor cache backend plugin does the same way when it builds its
//! store: the environment namespaces it reads, the host's refusal to hand it
//! material turned into a store error, a credentialed cache's signer over
//! that material ([`MaterialCredential`]), and an unsigned cache's
//! ([`NoCredential`]).
//!
//! Written once here so the three plugins cannot drift: a backend that types a
//! host refusal differently from the others would turn a cache off without
//! the remedy, or retry a credential that will never work.

use crate::auth::AuthError;
use hplugin::cache_backend::{BackendContext, BackendFailure, FailureKind, OpenRequest};
use hplugin::credential::Material;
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

/// A credentialed cache's signer: the cache credential's material, asked of
/// the host on every request (the host decides whether what it holds is
/// still good, and refreshes it in place), turned into the store's
/// credential by `convert`.
///
/// The host's failure to hand material is classified by
/// [`material_error`]. Material `convert` refuses is an [`AuthError`]: the
/// host checked the kind before it reached the backend, so material that
/// still lacks what the store signs with is a credential that will never
/// work, not a request to retry.
pub struct MaterialCredential<C> {
    ctx: Arc<dyn BackendContext>,
    store: &'static str,
    convert: fn(&Material) -> anyhow::Result<C>,
}

impl<C> MaterialCredential<C> {
    /// The signer of `store` (a backend's store name) over `ctx`'s material.
    pub fn new(
        ctx: Arc<dyn BackendContext>,
        store: &'static str,
        convert: fn(&Material) -> anyhow::Result<C>,
    ) -> Self {
        Self {
            ctx,
            store,
            convert,
        }
    }
}

impl<C> std::fmt::Debug for MaterialCredential<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaterialCredential")
            .field("store", &self.store)
            .finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl<C: std::fmt::Debug + Send + Sync + 'static> CredentialProvider for MaterialCredential<C> {
    type Credential = C;

    async fn get_credential(&self) -> object_store::Result<Arc<C>> {
        let material = self
            .ctx
            .material()
            .await
            .map_err(|e| material_error(self.store, e))?;
        (self.convert)(&material)
            .map(Arc::new)
            .map_err(|e| object_store::Error::Generic {
                store: self.store,
                source: Box::new(AuthError::new(e.into())),
            })
    }
}

/// An unsigned cache's credential provider: a cache that names no credential
/// sends every request unsigned (its store built with `skip_signature`), and
/// this stands where the store would otherwise resolve a credential of its
/// own from the environment, a file or an instance endpoint.
///
/// Never asked while the store skips signing. Asked anyway, it refuses, as a
/// refused credential, rather than sign with anything.
pub struct NoCredential<C> {
    store: &'static str,
    credential: std::marker::PhantomData<fn() -> C>,
}

impl<C> NoCredential<C> {
    /// The provider of an unsigned `store`.
    pub fn new(store: &'static str) -> Self {
        Self {
            store,
            credential: std::marker::PhantomData,
        }
    }
}

impl<C> std::fmt::Debug for NoCredential<C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NoCredential")
            .field("store", &self.store)
            .finish()
    }
}

#[async_trait::async_trait]
impl<C: std::fmt::Debug + Send + Sync + 'static> CredentialProvider for NoCredential<C> {
    type Credential = C;

    async fn get_credential(&self) -> object_store::Result<Arc<C>> {
        Err(object_store::Error::Generic {
            store: self.store,
            source: Box::new(AuthError::new(
                "the cache names no credential, so its requests are sent unsigned".into(),
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(prefix: &str) -> OpenRequest {
        OpenRequest {
            uri: "gs://bucket/p".to_owned(),
            cache_env_prefix: prefix.to_owned(),
            ..OpenRequest::default()
        }
    }

    #[test]
    fn the_cache_namespace_outranks_the_backend_one() {
        let r = req("HEPH_CACHE_CI_");
        assert_eq!(
            env_prefixes(&r, "HEPH_OBJSTORE_"),
            ["HEPH_CACHE_CI_", "HEPH_OBJSTORE_"]
        );
        let r = req("");
        assert_eq!(env_prefixes(&r, "HEPH_OBJSTORE_"), ["HEPH_OBJSTORE_"]);
    }

    #[test]
    fn a_typed_host_refusal_stays_an_auth_error() {
        let refused = material_error("STORE", BackendFailure::auth(anyhow::anyhow!("no")));
        assert!(crate::is_auth_chain(&anyhow::Error::new(refused)));
        let lapsed = material_error("STORE", anyhow::anyhow!("lapsed"));
        assert!(!crate::is_auth_chain(&anyhow::Error::new(lapsed)));
        // A host skip, as the SDK hands it over (its marker under a link of
        // its own), is boxed without losing the marker and is not an auth
        // failure.
        let skip = anyhow::Error::new(BackendFailure::new(
            FailureKind::Skip,
            anyhow::anyhow!("skipped"),
        ))
        .context("the host's answer to material");
        let skipped = anyhow::Error::new(material_error("STORE", skip));
        assert!(!crate::is_auth_chain(&skipped));
        assert_eq!(BackendFailure::kind_of(&skipped), FailureKind::Skip);
    }

    /// The host's material, or its refusal to give any.
    struct Ctx(Option<Material>);

    #[async_trait::async_trait]
    impl BackendContext for Ctx {
        async fn material(&self) -> anyhow::Result<Material> {
            self.0
                .clone()
                .ok_or_else(|| BackendFailure::auth(anyhow::anyhow!("refused")))
        }
    }

    fn token(material: &Material) -> anyhow::Result<String> {
        material
            .field(&["token"])
            .map(str::to_owned)
            .ok_or_else(|| anyhow::anyhow!("no token"))
    }

    /// Every backend's signer classifies alike: converted material signs,
    /// material it cannot sign with and a host refusal are auth failures.
    #[tokio::test]
    async fn the_signer_classifies_missing_material_as_auth() {
        let material = |pairs: &[(&str, &str)]| Material {
            fields: pairs
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Material::default()
        };
        let signer = |m: Option<Material>| MaterialCredential::new(Arc::new(Ctx(m)), "X", token);
        let signed = signer(Some(material(&[("token", "t")])))
            .get_credential()
            .await
            .expect("signs");
        assert_eq!(*signed, "t");
        for m in [Some(material(&[("other", "o")])), None] {
            let err = signer(m).get_credential().await.expect_err("cannot sign");
            assert!(crate::is_auth_chain(&anyhow::Error::new(err)));
        }
    }

    /// An unsigned cache's provider yields no credential, ever: asked (it
    /// should not be, while the store skips signing), it refuses as a
    /// refused credential, so a store that asked anyway disables the cache
    /// instead of signing with something.
    #[tokio::test]
    async fn no_credential_refuses_as_auth() {
        let provider = NoCredential::<String>::new("X");
        let err = provider.get_credential().await.expect_err("never signs");
        let err = crate::mark(anyhow::Error::new(err));
        assert_eq!(BackendFailure::kind_of(&err), FailureKind::Auth);
        assert!(format!("{err:#}").contains("sent unsigned"), "{err:#}");
    }
}
