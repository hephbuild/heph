//! The half of a credentialed remote cache that meets its backend: whether a
//! credential's material fits what the cache's backend accepts, and the
//! connector that signs core's own `http(s)://` cache with it.
//!
//! What a scheme accepts is the backend's to declare (`BackendDecl::accepts`,
//! D16): a plugin backend reads the material it was handed through its
//! `BackendContext`, and core knows the field names of no vendor. The
//! cache's credential state machine is [`super::cache_credential`].

use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::credential::Material;
use async_trait::async_trait;
use hplugin::credential::source::MaterialKind;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use std::sync::Arc;

/// What core's `http(s)://` backend accepts, in order of preference: a bearer
/// token wins over a username and password when both are there.
pub(crate) const HTTP_ACCEPTS: &[MaterialKind] = &[MaterialKind::Bearer, MaterialKind::Basic];

/// The material a cache's backend accepts did not come out of the credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KindMismatch {
    /// What the backend accepts, e.g. `bearer or basic`; empty when it takes
    /// no credential.
    pub accepts: String,
    /// The field names the credential yielded, sorted; never their values.
    pub yielded: Vec<String>,
    /// The first required field that is missing, when an accepted kind was
    /// half there.
    pub missing: Option<&'static str>,
}

impl std::fmt::Display for KindMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.accepts.is_empty() {
            return f.write_str("this kind of cache takes no credential");
        }
        write!(f, "the cache takes {} material", self.accepts)?;
        match &self.missing {
            Some(missing) => write!(f, "; the credential has no `{missing}`")?,
            None => write!(
                f,
                "; the credential yielded {}",
                if self.yielded.is_empty() {
                    "no fields".to_owned()
                } else {
                    format!("fields [{}]", self.yielded.join(", "))
                }
            )?,
        }
        Ok(())
    }
}

impl std::error::Error for KindMismatch {}

/// The kind of `accepts`, in its order, that `material` is (I14): the check a
/// cache's credential passes before its material reaches the backend.
pub(crate) fn fit_kind(
    accepts: &[MaterialKind],
    material: &Material,
) -> Result<MaterialKind, KindMismatch> {
    if let Some(kind) = accepts.iter().find(|k| k.check(material).is_ok()) {
        return Ok(*kind);
    }
    // A kind half there is the likelier intent: name what it lacks.
    let missing = accepts.iter().find_map(|k| {
        let half = k
            .required()
            .iter()
            .any(|spellings| material.field(spellings).is_some());
        half.then(|| k.check(material).err()).flatten()
    });
    Err(KindMismatch {
        accepts: accepts
            .iter()
            .map(|k| k.as_str())
            .collect::<Vec<_>>()
            .join(" or "),
        yielded: material.fields.keys().cloned().collect(),
        missing,
    })
}

fn no_material(cell: &CacheCredentialCell, wanted: &str) -> object_store::Error {
    object_store::Error::Generic {
        store: "remote-cache",
        source: format!(
            "credential {} has no {wanted} material for cache {:?}",
            cell.credential, cell.cache
        )
        .into(),
    }
}

/// `http(s)://`: object_store's HTTP store signs nothing, so the connector
/// wraps the client it would have built and sets `Authorization` on each
/// request from the credential's current material.
#[derive(Debug)]
pub(crate) struct CellHttpConnector<C> {
    pub(crate) inner: C,
    pub(crate) cell: Arc<CacheCredentialCell>,
}

impl<C: HttpConnector> HttpConnector for CellHttpConnector<C> {
    fn connect(&self, options: &object_store::ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(AuthorizingService {
            inner: self.inner.connect(options)?,
            cell: Arc::clone(&self.cell),
        }))
    }
}

#[derive(Debug)]
struct AuthorizingService {
    inner: HttpClient,
    cell: Arc<CacheCredentialCell>,
}

/// The `Authorization` value for `material`, by [`HTTP_ACCEPTS`]' order.
fn authorization(material: &Material) -> Option<String> {
    match fit_kind(HTTP_ACCEPTS, material).ok()? {
        MaterialKind::Bearer => Some(format!("Bearer {}", material.field(&["token"])?)),
        MaterialKind::Basic => {
            use base64::Engine as _;
            let username = material.field(&["username"])?;
            let password = material.field(&["password"])?;
            Some(format!(
                "Basic {}",
                base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"))
            ))
        }
        _ => None,
    }
}

#[async_trait]
impl HttpService for AuthorizingService {
    async fn call(&self, mut req: HttpRequest) -> Result<HttpResponse, HttpError> {
        // Not retried by the client (`Unknown`): a skip is not a transport
        // failure.
        let material = self
            .cell
            .material_for_op()
            .await
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))?;
        let Some(value) = authorization(&material) else {
            return Err(HttpError::new(
                HttpErrorKind::Unknown,
                no_material(&self.cell, "bearer or basic"),
            ));
        };
        // The parse error quotes nothing, but is dropped all the same: the
        // value is material.
        let mut value = reqwest::header::HeaderValue::from_str(&value).map_err(
            |_invalid: reqwest::header::InvalidHeaderValue| {
                HttpError::new(
                    HttpErrorKind::Request,
                    no_material(&self.cell, "header-safe"),
                )
            },
        )?;
        value.set_sensitive(true);
        req.headers_mut()
            .insert(reqwest::header::AUTHORIZATION, value);
        self.inner.execute(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn material(fields: &[(&str, &str)]) -> Material {
        Material {
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
            ..Material::default()
        }
    }

    /// I14, by what a backend declares: the first accepted kind the material
    /// is wins, a half-there kind names its missing field, and a backend that
    /// accepts nothing takes no credential.
    #[test]
    fn material_fits_the_first_kind_a_backend_accepts() {
        let pair = material(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
        let pascal = material(&[
            ("AccessKeyId", "AK"),
            ("SecretAccessKey", "SK"),
            ("SessionToken", "ST"),
        ]);
        let bearer = material(&[("token", "T")]);
        let basic = material(&[("username", "u"), ("password", "p")]);
        let both = material(&[("token", "T"), ("username", "u"), ("password", "p")]);
        let half_pair = material(&[("access_key_id", "AK")]);

        let key_pair = &[MaterialKind::Aws][..];
        let token = &[MaterialKind::Bearer][..];
        assert_eq!(fit_kind(key_pair, &pair), Ok(MaterialKind::Aws));
        assert_eq!(fit_kind(key_pair, &pascal), Ok(MaterialKind::Aws));
        let refused = fit_kind(key_pair, &bearer).expect_err("bearer to a key pair");
        assert_eq!(refused.accepts, "aws");
        assert_eq!(refused.yielded, vec!["token".to_owned()]);
        assert_eq!(refused.missing, None);
        let half = fit_kind(key_pair, &half_pair).expect_err("half a key pair");
        assert_eq!(half.missing, Some("secret_access_key"));
        assert!(half.to_string().contains("secret_access_key"), "{half}");

        assert_eq!(fit_kind(token, &bearer), Ok(MaterialKind::Bearer));
        assert_eq!(fit_kind(token, &pair).expect_err("pair").accepts, "bearer");
        assert!(fit_kind(token, &basic).is_err());

        assert_eq!(fit_kind(HTTP_ACCEPTS, &bearer), Ok(MaterialKind::Bearer));
        assert_eq!(fit_kind(HTTP_ACCEPTS, &basic), Ok(MaterialKind::Basic));
        assert_eq!(fit_kind(HTTP_ACCEPTS, &both), Ok(MaterialKind::Bearer));
        let e = fit_kind(HTTP_ACCEPTS, &pair).expect_err("pair to http");
        assert_eq!(e.accepts, "bearer or basic");
        assert_eq!(
            fit_kind(HTTP_ACCEPTS, &material(&[("username", "u")]))
                .expect_err("half basic")
                .missing,
            Some("password")
        );

        let e = fit_kind(&[], &bearer).expect_err("no credential here");
        assert!(e.to_string().contains("takes no credential"), "{e}");
    }

    /// `http(s)://` signs with a bearer token over a username and password.
    #[test]
    fn the_http_authorization_prefers_the_bearer_token() {
        assert_eq!(
            authorization(&material(&[
                ("token", "T"),
                ("username", "u"),
                ("password", "p")
            ])),
            Some("Bearer T".to_owned())
        );
        assert_eq!(
            authorization(&material(&[("username", "u"), ("password", "p")])),
            Some("Basic dTpw".to_owned())
        );
        assert_eq!(authorization(&material(&[("id_token", "I")])), None);
    }

    /// A mismatch names fields, never values.
    #[test]
    fn a_kind_mismatch_never_quotes_material() {
        let secret = "s3cr3t-value";
        let e =
            fit_kind(&[MaterialKind::Aws], &material(&[("token", secret)])).expect_err("mismatch");
        assert!(!e.to_string().contains(secret), "{e}");
        assert!(!format!("{e:?}").contains(secret), "{e:?}");
    }
}
