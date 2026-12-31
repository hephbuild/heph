//! The backend side of a remote cache with a credential: whether the
//! credential's material fits what the cache's backend accepts, and the
//! connector that signs core's own `http(s)://` cache with it.
//!
//! The backend declares what a scheme accepts (`BackendDecl::accepts`). A plugin
//! backend reads the material it was handed through its `BackendContext`, and
//! core knows the field names of no vendor. The cache's credential state machine
//! is [`super::cache_credential`].

use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::credential::Material;
use async_trait::async_trait;
use hplugin::credential::source::MaterialKindDecl;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use std::sync::Arc;

/// The kind holding a bearer `token`, as the auth plugin registers it.
const BEARER: &str = "bearer";
/// The kind holding a `username` and a `password`, as the auth plugin
/// registers it.
const BASIC: &str = "basic";

/// What core's `http(s)://` backend accepts, by kind name, in order of
/// preference: a bearer token wins over a username and password when both
/// are there.
pub(crate) const HTTP_ACCEPTS: &[&str] = &[BEARER, BASIC];

/// What a cache's backend accepts: the kind names it declared, in its order,
/// and the registered declaration of each. The plugin that knows a kind
/// registers it, and core never knows one. A name no plugin registered fits no
/// material.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Accepts {
    names: Vec<String>,
    kinds: Vec<MaterialKindDecl>,
}

impl Accepts {
    /// `names`, resolved against the registered `kinds`.
    pub(crate) fn resolve<S: AsRef<str>>(names: &[S], kinds: &[MaterialKindDecl]) -> Self {
        let names: Vec<String> = names.iter().map(|n| n.as_ref().to_owned()).collect();
        let kinds = names
            .iter()
            .filter_map(|n| kinds.iter().find(|k| &k.name == n).cloned())
            .collect();
        Self { names, kinds }
    }

    /// Core's `http(s)://` accepts, over the bearer and basic kinds as the
    /// auth plugin declares them.
    #[cfg(test)]
    pub(crate) fn http_for_tests() -> Self {
        Self::resolve(
            HTTP_ACCEPTS,
            &[
                MaterialKindDecl::new(BEARER, &["token"], &[]),
                MaterialKindDecl::new(BASIC, &["username", "password"], &[]),
            ],
        )
    }

    /// The registered declaration of the accepted kind `name`.
    fn decl(&self, name: &str) -> Option<&MaterialKindDecl> {
        self.kinds.iter().find(|k| k.name == name)
    }

    /// The first accepted kind no plugin registered, which no material can
    /// fit.
    pub(crate) fn unregistered(&self) -> Option<&str> {
        self.names
            .iter()
            .find(|n| self.decl(n).is_none())
            .map(String::as_str)
    }
}

/// A cache names a credential, and its backend accepts a material kind no
/// configured plugin registers: no material could ever fit it. Raised when
/// the remote caches are built, never at config parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnregisteredCacheKind {
    /// The cache's name in `caches:`.
    pub cache: String,
    /// The accepted kind's name.
    pub kind: String,
}

impl std::fmt::Display for UnregisteredCacheKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache `{}` takes `{}` credential material, a kind no configured plugin \
             registers: add the plugin that declares it to `plugins:` in `.hephconfig` \
             (`heph tool plugin list` lists what each configured plugin provides)",
            self.cache, self.kind
        )
    }
}

impl std::error::Error for UnregisteredCacheKind {}

/// The material a cache's backend accepts did not come out of the credential.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KindMismatch {
    /// What the backend accepts, e.g. `bearer or basic`. Empty when it takes no
    /// credential.
    pub accepts: String,
    /// The field names the credential yielded, sorted. Never their values.
    pub yielded: Vec<String>,
    /// The first required field that is missing, when the material had some
    /// fields of an accepted kind.
    pub missing: Option<String>,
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

/// The first kind of `accepts`, in its order, that `material` fits. A cache's
/// credential passes this check before its material reaches the backend.
pub(crate) fn fit_kind<'a>(
    accepts: &'a Accepts,
    material: &Material,
) -> Result<&'a str, KindMismatch> {
    let decls = || accepts.names.iter().filter_map(|n| accepts.decl(n));
    if let Some(kind) = decls().find(|k| k.check(material).is_ok()) {
        return Ok(kind.name.as_str());
    }
    // A kind with some of its fields present is probably the one meant, so name
    // the field it lacks.
    let missing = decls().find_map(|k| {
        let half = k
            .fields
            .iter()
            .any(|f| k.spellings(f).any(|n| material.fields.contains_key(n)));
        half.then(|| k.check(material).err().map(str::to_owned))
            .flatten()
    });
    Err(KindMismatch {
        accepts: accepts.names.join(" or "),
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

/// The connector of an `http(s)://` cache. The HTTP store of `object_store` signs
/// nothing. So the connector wraps the client the store would have built, and
/// sets `Authorization` on each request from the credential's current material.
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

/// The `Authorization` value for `material`, in the order of `accepts` (the
/// cell's, resolved from [`HTTP_ACCEPTS`]). Each field is read under the
/// spellings its registered kind declares, as in the kind check.
fn authorization(accepts: &Accepts, material: &Material) -> Option<String> {
    let name = fit_kind(accepts, material).ok()?;
    let kind = accepts.decl(name)?;
    match name {
        BEARER => Some(format!("Bearer {}", kind.field(material, "token")?)),
        BASIC => {
            use base64::Engine as _;
            let username = kind.field(material, "username")?;
            let password = kind.field(material, "password")?;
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
        // `Unknown`, so the client does not retry: a skipped operation is not a
        // transport failure.
        let material = self
            .cell
            .material_for_op()
            .await
            .map_err(|e| HttpError::new(HttpErrorKind::Unknown, e))?;
        let Some(value) = authorization(self.cell.accepts(), &material) else {
            return Err(HttpError::new(
                HttpErrorKind::Unknown,
                no_material(&self.cell, "bearer or basic"),
            ));
        };
        // The parse error quotes nothing, but it is dropped too, because the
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

    /// The first accepted kind that the material fits wins. When only some
    /// fields of a kind are there, the error names the missing one. A backend
    /// that accepts nothing takes no credential.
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

        let kinds = kinds();
        let key_pair = Accepts::resolve(&["pair"], &kinds);
        let token = Accepts::resolve(&[BEARER], &kinds);
        let http = Accepts::resolve(HTTP_ACCEPTS, &kinds);
        assert_eq!(fit_kind(&key_pair, &pair), Ok("pair"));
        // A registered alias spelling fits too.
        assert_eq!(fit_kind(&key_pair, &pascal), Ok("pair"));
        let refused = fit_kind(&key_pair, &bearer).expect_err("bearer to a key pair");
        assert_eq!(refused.accepts, "pair");
        assert_eq!(refused.yielded, vec!["token".to_owned()]);
        assert_eq!(refused.missing, None);
        let half = fit_kind(&key_pair, &half_pair).expect_err("half a key pair");
        assert_eq!(half.missing.as_deref(), Some("secret_access_key"));
        assert!(half.to_string().contains("secret_access_key"), "{half}");

        assert_eq!(fit_kind(&token, &bearer), Ok(BEARER));
        assert_eq!(fit_kind(&token, &pair).expect_err("pair").accepts, "bearer");
        assert!(fit_kind(&token, &basic).is_err());

        assert_eq!(fit_kind(&http, &bearer), Ok(BEARER));
        assert_eq!(fit_kind(&http, &basic), Ok(BASIC));
        assert_eq!(fit_kind(&http, &both), Ok(BEARER));
        let e = fit_kind(&http, &pair).expect_err("pair to http");
        assert_eq!(e.accepts, "bearer or basic");
        assert_eq!(
            fit_kind(&http, &material(&[("username", "u")]))
                .expect_err("half basic")
                .missing
                .as_deref(),
            Some("password")
        );

        let e = fit_kind(&Accepts::default(), &bearer).expect_err("no credential here");
        assert!(e.to_string().contains("takes no credential"), "{e}");

        // A kind no plugin registered fits nothing, and is still named.
        let unknown = Accepts::resolve(&["unregistered"], &kinds);
        let e = fit_kind(&unknown, &bearer).expect_err("unregistered kind");
        assert_eq!(e.accepts, "unregistered");
    }

    /// The kinds a host would hold: those of the auth plugin, and a key pair
    /// whose plugin declares PascalCase aliases, the spelling that a vendor's
    /// token service answers with.
    fn kinds() -> Vec<MaterialKindDecl> {
        vec![
            MaterialKindDecl::new(BEARER, &["token"], &[]),
            MaterialKindDecl::new(BASIC, &["username", "password"], &[]),
            MaterialKindDecl::new(
                "pair",
                &["access_key_id", "secret_access_key"],
                &["session_token"],
            )
            .with_aliases("access_key_id", &["AccessKeyId"])
            .with_aliases("secret_access_key", &["SecretAccessKey"])
            .with_aliases("session_token", &["SessionToken"]),
        ]
    }

    /// `http(s)://` signs with a bearer token over a username and password.
    #[test]
    fn the_http_authorization_prefers_the_bearer_token() {
        let http = Accepts::resolve(HTTP_ACCEPTS, &kinds());
        let authorization = |m: &Material| authorization(&http, m);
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

        // A field under a spelling its kind declares is read, as the kind
        // check accepted it.
        let aliased = Accepts::resolve(
            HTTP_ACCEPTS,
            &[
                MaterialKindDecl::new(BEARER, &["token"], &[]).with_aliases("token", &["Token"]),
                MaterialKindDecl::new(BASIC, &["username", "password"], &[]),
            ],
        );
        assert_eq!(
            super::authorization(&aliased, &material(&[("Token", "T")])),
            Some("Bearer T".to_owned())
        );
    }

    /// A mismatch names fields, never values.
    #[test]
    fn a_kind_mismatch_never_quotes_material() {
        let secret = "s3cr3t-value";
        let pair = Accepts::resolve(&["pair"], &kinds());
        let e = fit_kind(&pair, &material(&[("token", secret)])).expect_err("mismatch");
        assert!(!e.to_string().contains(secret), "{e}");
        assert!(!format!("{e:?}").contains(secret), "{e:?}");
    }
}
