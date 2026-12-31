//! What every vendor cache backend plugin does the same way when it builds its
//! store:
//! - the environment namespaces it reads ([`env_prefixes`]);
//! - the store error for a host that does not hand over material
//!   ([`material_error`]);
//! - the signer of a cache that names a credential ([`MaterialCredential`]), and
//!   of one that names none ([`NoCredential`]).
//!
//! It is written once so that the plugins cannot differ. A backend that types a
//! host refusal differently from the others would turn a cache off without the
//! remedy, or retry a credential that will never work.

use crate::auth::AuthError;
use hplugin::cache_backend::{BackendContext, BackendFailure, FailureKind, OpenRequest};
use hplugin::credential::Material;
use object_store::CredentialProvider;
use std::sync::Arc;

/// The environment namespaces a cache reads, most specific first: the cache's
/// own `HEPH_CACHE_<NAME>_` (when the host names one), then every cache of the
/// backend's kind (`backend_prefix`). See [`SchemeEnv`](crate::SchemeEnv) for
/// what the order decides.
pub fn env_prefixes<'a>(req: &'a OpenRequest, backend_prefix: &'a str) -> Vec<&'a str> {
    [req.cache_env_prefix.as_str(), backend_prefix]
        .into_iter()
        .filter(|p| !p.is_empty())
        .collect()
}

/// The host's failure to hand over the material of a cache credential, as an
/// error of `store`. A failure that the host typed as a refusal becomes an
/// [`AuthError`], so the cache is turned off with its remedy. Anything else (a
/// credential skipped or lapsed) is wrapped as it is, for the host to read.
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

/// The signer of a cache that names a credential. It asks the host for the
/// credential's material on every request, and `convert` turns that into the
/// store's credential. The host decides whether the material it holds is still
/// good, and refreshes it in place.
///
/// [`material_error`] classifies the host's failure to hand over material.
/// Material that `convert` refuses is an [`AuthError`]. The host checked its
/// kind before the backend got it, so if it lacks what the store signs with, the
/// credential will never work and a retry cannot help.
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

/// The credential provider of a cache that names no credential. Such a cache
/// sends every request unsigned: its store is built with `skip_signature`.
/// Without this provider, the store would find a credential of its own in the
/// environment, a file or an instance endpoint.
///
/// The store never asks it while it skips signing. If it is asked anyway, it
/// fails as a refused credential, so nothing is signed.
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
        // The SDK hands over a host skip with its marker under a link of its
        // own. Boxing it keeps the marker, and it is not an auth failure.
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

    /// Material that converts signs. Material that does not convert and a host
    /// refusal are both auth failures.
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

    /// The provider of an unsigned cache never yields a credential. A store that
    /// skips signing should not ask for one. If it asks anyway, the failure is a
    /// refused credential, which turns the cache off.
    #[tokio::test]
    async fn no_credential_refuses_as_auth() {
        let provider = NoCredential::<String>::new("X");
        let err = provider.get_credential().await.expect_err("never signs");
        let err = crate::mark(anyhow::Error::new(err));
        assert_eq!(BackendFailure::kind_of(&err), FailureKind::Auth);
        assert!(format!("{err:#}").contains("sent unsigned"), "{err:#}");
    }
}
