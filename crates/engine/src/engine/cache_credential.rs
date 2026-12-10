//! A remote cache that names a credential (`caches.<name>.credential`).
//!
//! The cache starts out unusable: it is never probed, read or written until its
//! credential's material is in hand. The first fetch happens lazily, at the
//! pre-lock point of a target that missed locally and would look in the
//! remote cache (D10, D18): between dropping the target's read lock and taking
//! its write lock, so the frame holds no per-addr lock while the credential's
//! tools build. A fully local run never gets there and acquires nothing.
//!
//! The fetch resolves tools, runs the source, then checks the material's kind
//! against the cache's scheme (I14) and enables the cache. Any failure,
//! mismatch included, disables only this cache for the run and the build goes
//! on (I12). A cancelled fetch leaves the cache as it found it (D30).
//!
//! Everything that maps a credential's material onto a cache client lives in
//! [`client_material`] and the providers below it: the one place that knows the
//! field names of each material kind.

use crate::engine::Engine;
use crate::engine::credential::{Chain, Material};
use crate::engine::request_state::RequestState;
use async_trait::async_trait;
use hmodel::htaddr::Addr;
use object_store::CredentialProvider;
use object_store::aws::AwsCredential;
use object_store::azure::AzureCredential;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
};
use object_store::gcp::GcpCredential;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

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
pub struct KindMismatch {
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

/// Where a credentialed cache stands for this engine.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CacheCredentialState {
    /// Nothing has needed the cache yet.
    NotBootstrapped,
    /// A first fetch is running.
    Fetching,
    /// The cache has material and is used like any other.
    Enabled,
    /// The cache is skipped for the rest of the run.
    Disabled {
        /// `acquire` (the credential could not be acquired) or `kind` (its
        /// material does not fit the cache's scheme).
        phase: &'static str,
        /// One line, never material.
        reason: String,
        /// The command that signs in again, as argv.
        remedy: Vec<String>,
    },
}

/// One credentialed cache's credential: its state and its current material.
/// Shared by the engine, which fetches, and the cache's client, which only
/// reads (it never starts a fetch, D11).
pub(crate) struct CacheCredentialCell {
    cache: String,
    credential: Addr,
    backend_kind: &'static str,
    /// `heph auth login <credential>`, for the warnings.
    remedy: String,
    state: parking_lot::Mutex<CacheCredentialState>,
    /// Mirrors `state == Enabled`, for the per-request check.
    enabled: AtomicBool,
    material: parking_lot::RwLock<Option<Arc<ClientMaterial>>>,
}

impl std::fmt::Debug for CacheCredentialCell {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CacheCredentialCell")
            .field("cache", &self.cache)
            .field("credential", &self.credential)
            .field("state", &*self.state.lock())
            .finish_non_exhaustive()
    }
}

impl CacheCredentialCell {
    pub(crate) fn new(cache: &str, credential: &Addr, backend_kind: &'static str) -> Arc<Self> {
        Arc::new(Self {
            cache: cache.to_owned(),
            credential: credential.clone(),
            backend_kind,
            remedy: format!("heph auth login {}", credential.format()),
            state: parking_lot::Mutex::new(CacheCredentialState::NotBootstrapped),
            enabled: AtomicBool::new(false),
            material: parking_lot::RwLock::new(None),
        })
    }

    /// The cell for `def`, when it names a credential.
    pub(crate) fn for_def(def: &crate::engine::RemoteCacheDef) -> Option<Arc<Self>> {
        def.credential
            .as_ref()
            .map(|addr| Self::new(&def.name, addr, def.backend_kind()))
    }

    /// The sign-in command, for an auth failure after the cache was enabled.
    pub(crate) fn remedy(&self) -> &str {
        &self.remedy
    }

    pub(crate) fn enabled(&self) -> bool {
        // Acquire pairs with the Release in `enable`: a reader that sees the
        // flag sees the material stored before it.
        self.enabled.load(Ordering::Acquire)
    }

    pub(crate) fn state(&self) -> CacheCredentialState {
        self.state.lock().clone()
    }

    fn current(&self) -> Option<Arc<ClientMaterial>> {
        self.material.read().clone()
    }

    /// Claim the first fetch: `Some` only for the one caller that moves the
    /// cell out of `NotBootstrapped`. Anyone else finds it fetching, enabled
    /// or disabled, and does not wait (see [`Engine::bootstrap_cache_credentials`]).
    fn claim(self: &Arc<Self>) -> Option<FetchClaim> {
        let mut state = self.state.lock();
        if *state != CacheCredentialState::NotBootstrapped {
            return None;
        }
        *state = CacheCredentialState::Fetching;
        Some(FetchClaim {
            cell: Arc::clone(self),
            settled: false,
        })
    }
}

/// The right to settle one first fetch. Dropped unsettled (the fetch was
/// cancelled, or its future dropped), it puts the cell back to
/// `NotBootstrapped`, so the next lookup fetches afresh (D30).
struct FetchClaim {
    cell: Arc<CacheCredentialCell>,
    settled: bool,
}

impl FetchClaim {
    fn enable(mut self, material: ClientMaterial) {
        *self.cell.material.write() = Some(Arc::new(material));
        *self.cell.state.lock() = CacheCredentialState::Enabled;
        self.cell.enabled.store(true, Ordering::Release);
        self.settled = true;
    }

    fn disable(mut self, phase: &'static str, reason: String) {
        let remedy = self
            .cell
            .remedy
            .split(' ')
            .map(str::to_owned)
            .collect::<Vec<_>>();
        tracing::warn!(
            cache = %self.cell.cache,
            credential = %self.cell.credential,
            phase,
            "remote cache {:?}: credential {} {}; builds continue without it for the rest \
             of this run. To sign in again, run `{}`",
            self.cell.cache,
            self.cell.credential,
            reason,
            self.cell.remedy,
        );
        *self.cell.state.lock() = CacheCredentialState::Disabled {
            phase,
            reason,
            remedy,
        };
        self.settled = true;
    }
}

impl Drop for FetchClaim {
    fn drop(&mut self) {
        if !self.settled {
            *self.cell.state.lock() = CacheCredentialState::NotBootstrapped;
        }
    }
}

impl Engine {
    /// The pre-lock point of a target that missed locally (D18): make the
    /// first fetch of every credentialed cache that has not had one, so its
    /// lookup under the write lock can use it.
    ///
    /// `remote` is whether the target looks in the remote cache at all; one
    /// that does not (remote off, `max_age_local`) never fetches. A fetch
    /// already running, in this request or another, is not waited on: the
    /// lookup skips that cache, which can only cost a remote hit. Waiting
    /// could be a wait on itself, since the fetch builds tools whose own
    /// pre-lock points come through here.
    ///
    /// Never fails the target (I12): a failed fetch disables the cache with a
    /// warning naming the sign-in command.
    pub(crate) async fn bootstrap_cache_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        remote: bool,
    ) {
        if !remote {
            return;
        }
        for cell in self.remote_caches.credential_cells() {
            let Some(claim) = cell.claim() else {
                continue;
            };
            let fetched = self
                .acquire_credential(rs, &cell.credential, &Chain::root())
                .await;
            match fetched {
                Ok(acquired) => match client_material(cell.backend_kind, &acquired.material) {
                    Ok(material) => claim.enable(material),
                    Err(mismatch) => {
                        claim.disable("kind", format!("does not fit the cache: {mismatch}"))
                    }
                },
                // Cancelled: the claim's drop puts the cell back, and nothing
                // is remembered as a failure (D30).
                Err(e)
                    if hplugin::error::is_cancelled(&e)
                        || hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) => {}
                Err(e) => {
                    let (line, _) =
                        crate::engine::remote_cache::one_line(&hcore::hmemoizer::chain_message(&e));
                    claim.disable("acquire", format!("could not be acquired ({line})"));
                }
            }
        }
    }
}

/// The error a client sees when it is asked for material it does not have.
/// Unreachable while the cache is consulted only once enabled.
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Aws {
                key_id,
                secret,
                token,
            }) => Ok(Arc::new(AwsCredential {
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => Ok(Arc::new(GcpCredential {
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
        match self.0.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => {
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
        let value = match self.cell.current().as_deref() {
            Some(ClientMaterial::Bearer(token)) => format!("Bearer {token}"),
            Some(ClientMaterial::Basic { username, password }) => {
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

    #[test]
    fn a_dropped_claim_leaves_the_cell_unbootstrapped_and_a_settled_one_sticks() {
        let addr = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let cell = CacheCredentialCell::new("main", &addr, "http");
        let claim = cell.claim().expect("first claim");
        assert!(
            cell.claim().is_none(),
            "a running fetch is not claimed twice"
        );
        drop(claim);
        assert_eq!(cell.state(), CacheCredentialState::NotBootstrapped);

        cell.claim()
            .expect("claim again")
            .disable("acquire", "could not be acquired (x)".into());
        assert!(
            cell.claim().is_none(),
            "a disabled cache is not fetched again"
        );
        assert!(!cell.enabled());
        match cell.state() {
            CacheCredentialState::Disabled { remedy, .. } => {
                assert_eq!(remedy, ["heph", "auth", "login", "//auth:cache"]);
            }
            other => panic!("not disabled: {other:?}"),
        }
    }
}
