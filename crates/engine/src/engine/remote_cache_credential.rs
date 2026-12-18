//! The half of a credentialed remote cache that knows its backends: how a
//! credential's material maps onto each cache client, and the providers and
//! connector that hand the cell's current material to that client.
//!
//! Everything that maps a credential's material onto a cache client lives in
//! [`client_material`] and the providers below it: the one place that knows the
//! field names of each material kind. It names vendors, so it sits with the
//! remote cache backends, outside the engine core's D1 gate until those leave
//! core (stage 5, D16). The cache's credential state machine is
//! [`super::cache_credential`].

use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::credential::Material;
use async_trait::async_trait;
use object_store::CredentialProvider;
use object_store::aws::AwsCredential;
use object_store::azure::AzureCredential;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use object_store::gcp::GcpCredential;
use std::sync::Arc;

/// Material in the shape one cache client takes. Never `Debug`-printed with its
/// values: see the manual impl.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum ClientMaterial {
    /// `s3://`: an AWS key pair and optional session token.
    Aws {
        key_id: String,
        secret: String,
        token: Option<String>,
    },
    /// `gs://`, `az://`, `http(s)://`: `Authorization: Bearer <token>`.
    Bearer(String),
    /// `http(s)://`: `Authorization: Basic …`.
    Basic { username: String, password: String },
}

impl std::fmt::Debug for ClientMaterial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ClientMaterial::Aws { .. } => "Aws(..)",
            ClientMaterial::Bearer(_) => "Bearer(..)",
            ClientMaterial::Basic { .. } => "Basic(..)",
        })
    }
}

/// The material a cache scheme takes did not come out of the credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KindMismatch {
    /// What the scheme accepts, e.g. `aws` or `bearer or basic`.
    pub accepts: &'static str,
    /// The field names the credential yielded, sorted; never their values.
    pub yielded: Vec<String>,
    /// The first required field that is missing, when a kind was half there.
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

/// The first of `names` that `material` has a field for.
fn field<'m>(material: &'m Material, names: &[&str]) -> Option<&'m String> {
    names.iter().find_map(|n| material.fields.get(*n))
}

/// Map `material` onto the client for `backend_kind` (see
/// [`RemoteCacheDef::backend_kind`](crate::engine::RemoteCacheDef::backend_kind)).
///
/// The kind check of I14, typed structurally from the field names until
/// sources declare their kind: `aws` is `access_key_id` and
/// `secret_access_key` (PascalCase too) with an optional `session_token`;
/// `bearer` is `token`; `basic` is `username` and `password`.
pub(crate) fn client_material(
    backend_kind: &str,
    material: &Material,
) -> Result<ClientMaterial, KindMismatch> {
    let mismatch = |accepts: &'static str, missing: Option<&'static str>| KindMismatch {
        accepts,
        yielded: material.fields.keys().cloned().collect(),
        missing,
    };
    let bearer = || {
        field(material, &["token"])
            .cloned()
            .map(ClientMaterial::Bearer)
    };
    match backend_kind {
        "s3" => {
            let key_id = field(material, &["access_key_id", "AccessKeyId"]);
            let secret = field(material, &["secret_access_key", "SecretAccessKey"]);
            match (key_id, secret) {
                (Some(key_id), Some(secret)) => Ok(ClientMaterial::Aws {
                    key_id: key_id.clone(),
                    secret: secret.clone(),
                    token: field(material, &["session_token", "SessionToken"]).cloned(),
                }),
                (Some(_), None) => Err(mismatch("aws", Some("secret_access_key"))),
                (None, Some(_)) => Err(mismatch("aws", Some("access_key_id"))),
                (None, None) => Err(mismatch("aws", None)),
            }
        }
        "gcs" | "azure" => bearer().ok_or_else(|| mismatch("bearer", None)),
        "http" => bearer()
            .or_else(|| {
                let username = field(material, &["username"])?;
                let password = field(material, &["password"])?;
                Some(ClientMaterial::Basic {
                    username: username.clone(),
                    password: password.clone(),
                })
            })
            .ok_or_else(|| mismatch("bearer or basic", None)),
        _ => Err(mismatch("", None)),
    }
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

/// `s3://`: the credential's `aws` material.
#[derive(Debug)]
pub(crate) struct CellAwsProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellAwsProvider {
    type Credential = AwsCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AwsCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Aws {
                key_id,
                secret,
                token,
            } => Ok(Arc::new(AwsCredential {
                key_id: key_id.clone(),
                secret_key: secret.clone(),
                token: token.clone(),
            })),
            _ => Err(no_material(&self.0, "aws")),
        }
    }
}

/// `gs://`: the credential's bearer token.
#[derive(Debug)]
pub(crate) struct CellGcpProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellGcpProvider {
    type Credential = GcpCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<GcpCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Bearer(token) => Ok(Arc::new(GcpCredential {
                bearer: token.clone(),
            })),
            _ => Err(no_material(&self.0, "bearer")),
        }
    }
}

/// `az://`: the credential's bearer token.
#[derive(Debug)]
pub(crate) struct CellAzureProvider(pub(crate) Arc<CacheCredentialCell>);

#[async_trait]
impl CredentialProvider for CellAzureProvider {
    type Credential = AzureCredential;

    async fn get_credential(&self) -> object_store::Result<Arc<AzureCredential>> {
        match &*self.0.material_for_op().await? {
            ClientMaterial::Bearer(token) => {
                Ok(Arc::new(AzureCredential::BearerToken(token.clone())))
            }
            _ => Err(no_material(&self.0, "bearer")),
        }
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
        let value = match &*material {
            ClientMaterial::Bearer(token) => format!("Bearer {token}"),
            ClientMaterial::Basic { username, password } => {
                use base64::Engine as _;
                format!(
                    "Basic {}",
                    base64::engine::general_purpose::STANDARD
                        .encode(format!("{username}:{password}"))
                )
            }
            _ => {
                return Err(HttpError::new(
                    HttpErrorKind::Unknown,
                    no_material(&self.cell, "bearer or basic"),
                ));
            }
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

    /// I14, one row per scheme: what each cache kind accepts and refuses.
    #[test]
    fn a_cache_kind_must_fit_its_scheme() {
        let aws = material(&[("access_key_id", "AK"), ("secret_access_key", "SK")]);
        let aws_pascal = material(&[
            ("AccessKeyId", "AK"),
            ("SecretAccessKey", "SK"),
            ("SessionToken", "ST"),
        ]);
        let bearer = material(&[("token", "T")]);
        let basic = material(&[("username", "u"), ("password", "p")]);
        let half_aws = material(&[("access_key_id", "AK")]);

        // s3: aws only.
        assert_eq!(
            client_material("s3", &aws),
            Ok(ClientMaterial::Aws {
                key_id: "AK".into(),
                secret: "SK".into(),
                token: None
            })
        );
        assert_eq!(
            client_material("s3", &aws_pascal),
            Ok(ClientMaterial::Aws {
                key_id: "AK".into(),
                secret: "SK".into(),
                token: Some("ST".into())
            })
        );
        let refused = client_material("s3", &bearer).expect_err("bearer-only to s3");
        assert_eq!(refused.accepts, "aws");
        assert_eq!(refused.yielded, vec!["token".to_owned()]);
        let half = client_material("s3", &half_aws).expect_err("half aws");
        assert_eq!(half.missing, Some("secret_access_key"));
        assert!(half.to_string().contains("secret_access_key"), "{half}");

        // gs, az: bearer only.
        for kind in ["gcs", "azure"] {
            assert_eq!(
                client_material(kind, &bearer),
                Ok(ClientMaterial::Bearer("T".into()))
            );
            assert_eq!(
                client_material(kind, &aws)
                    .expect_err("aws to bearer cache")
                    .accepts,
                "bearer"
            );
            assert!(
                client_material(kind, &basic).is_err(),
                "{kind} takes no basic"
            );
        }

        // http(s): bearer, or basic; bearer wins when both are there.
        assert_eq!(
            client_material("http", &bearer),
            Ok(ClientMaterial::Bearer("T".into()))
        );
        assert_eq!(
            client_material("http", &basic),
            Ok(ClientMaterial::Basic {
                username: "u".into(),
                password: "p".into()
            })
        );
        let both = material(&[("token", "T"), ("username", "u"), ("password", "p")]);
        assert_eq!(
            client_material("http", &both),
            Ok(ClientMaterial::Bearer("T".into()))
        );
        assert!(client_material("http", &aws).is_err());
        assert!(client_material("http", &material(&[("username", "u")])).is_err());

        // file, memory: no client, no credential.
        for kind in ["file", "memory", "other"] {
            let e = client_material(kind, &bearer).expect_err("no credential here");
            assert!(e.to_string().contains("takes no credential"), "{e}");
        }
    }

    /// A mismatch names fields, never values.
    #[test]
    fn a_kind_mismatch_never_quotes_material() {
        let secret = "s3cr3t-value";
        let e = client_material("s3", &material(&[("token", secret)])).expect_err("mismatch");
        assert!(!e.to_string().contains(secret), "{e}");
        assert!(!format!("{e:?}").contains(secret), "{e:?}");
        let m = client_material("gcs", &material(&[("token", secret)])).expect("bearer");
        assert!(!format!("{m:?}").contains(secret), "{m:?}");
    }
}
