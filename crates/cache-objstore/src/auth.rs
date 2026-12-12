//! Which failures are a refused credential, typed for the host.

use async_trait::async_trait;
use hplugin::cache_backend::{BackendFailure, FailureKind};
use object_store::CredentialProvider;
use std::sync::Arc;

/// A remote cache refused who we are, or we could not establish who we are: a
/// 401/403 from the store, or a credential that could not be obtained for a
/// reason other than the network (an expired login, a revoked key, an
/// unreadable credential file).
///
/// Failures only this backend can classify (a token-endpoint rejection arrives
/// as an opaque store error) carry it in their chain; [`is_auth_chain`]
/// recognizes it, and the store's own 401/403 variants, and [`mark`] turns
/// either into the [`BackendFailure`] the host acts on.
#[derive(Debug)]
pub struct AuthError(Box<dyn std::error::Error + Send + Sync>);

impl AuthError {
    /// `source`, classified as a refused credential.
    pub fn new(source: Box<dyn std::error::Error + Send + Sync>) -> Self {
        Self(source)
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("authentication failed")
    }
}

impl std::error::Error for AuthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.0)
    }
}

/// Whether `e` is an [`AuthError`]-class failure anywhere in its chain.
pub fn is_auth_chain(e: &anyhow::Error) -> bool {
    e.chain().any(is_auth_link)
}

/// One link of [`is_auth_chain`]. An `io::Error` built around another error
/// (object_store's `BufWriter` reports a failed upload that way) hides it from
/// `source()`, so it is unwrapped by hand.
fn is_auth_link(e: &(dyn std::error::Error + 'static)) -> bool {
    if e.is::<AuthError>() {
        return true;
    }
    if let Some(os) = e.downcast_ref::<object_store::Error>() {
        return matches!(
            os,
            object_store::Error::Unauthenticated { .. }
                | object_store::Error::PermissionDenied { .. }
        );
    }
    e.downcast_ref::<std::io::Error>()
        .and_then(std::io::Error::get_ref)
        .is_some_and(|inner| is_auth_link(inner))
}

/// Whether `link`, or any error under it, is the host's
/// [`FailureKind::Skip`]: the operation's credential made it skip. Unwraps an
/// `io::Error` by hand, as [`is_auth_link`] does.
fn is_host_skip(link: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(link);
    while let Some(e) = cur {
        if e.downcast_ref::<BackendFailure>()
            .is_some_and(|f| f.kind() == FailureKind::Skip)
        {
            return true;
        }
        if let Some(inner) = e
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            && is_host_skip(inner)
        {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Type `e` for the host: wrapped in [`BackendFailure::auth`] when the store refused the
/// credential, unchanged otherwise. An operation the host's credential skipped
/// stays a skip, whatever wraps it: it was never the store's verdict.
pub fn mark(e: anyhow::Error) -> anyhow::Error {
    if is_host_skip(e.as_ref()) {
        return e;
    }
    if is_auth_chain(&e) {
        BackendFailure::auth(e)
    } else {
        e
    }
}

/// Wraps a store's credential provider so a credential that cannot be obtained
/// is reported as an [`AuthError`] the breaker can act on.
///
/// A store's own 401/403 already arrives typed (`Unauthenticated` /
/// `PermissionDenied`), but a failure to *get* a credential does not: an
/// expired gcloud login is a 400 from the token endpoint, wrapped by
/// object_store as an opaque `Generic` error whose status is unreachable from
/// outside the crate. Without this the breaker treats it as an outage and
/// re-probes it on a backoff for the whole run. The seam is the same
/// `CredentialProvider` for GCS, S3 and Azure, so one wrapper covers all three.
#[derive(Debug)]
struct AuthClassifying<T> {
    inner: Arc<dyn CredentialProvider<Credential = T>>,
    transient: TransientCheck,
}

#[async_trait]
impl<T: std::fmt::Debug + Send + Sync + 'static> CredentialProvider for AuthClassifying<T> {
    type Credential = T;

    async fn get_credential(&self) -> object_store::Result<Arc<T>> {
        self.inner
            .get_credential()
            .await
            .map_err(|e| classify_credential_error(e, self.transient))
    }
}

/// Wrap `provider` in [`AuthClassifying`]. `transient` is asked about each link
/// of a failure's chain the store's own types do not settle; see
/// [`TransientCheck`].
pub fn auth_classifying<T: std::fmt::Debug + Send + Sync + 'static>(
    provider: &Arc<dyn CredentialProvider<Credential = T>>,
    transient: TransientCheck,
) -> Arc<dyn CredentialProvider<Credential = T>> {
    Arc::new(AuthClassifying {
        inner: Arc::clone(provider),
        transient,
    })
}

/// A backend's own verdict on one link of a credential failure's chain:
/// `Some(true)` transient, `Some(false)` a refusal, `None` not its error. For a
/// credential source with an error type of its own that says whether it may
/// heal (`google-cloud-auth`'s `CredentialsError::is_transient`).
pub type TransientCheck = fn(&(dyn std::error::Error + 'static)) -> Option<bool>;

/// The [`TransientCheck`] of a backend whose credentials come only from the
/// store itself: it has no verdict of its own on any link.
pub fn no_transient_source(_: &(dyn std::error::Error + 'static)) -> Option<bool> {
    None
}

/// Mark a credential failure as an [`AuthError`] unless it is transient. Keeps
/// a `Generic` error's store name so the message reads as it did.
pub fn classify_credential_error(
    e: object_store::Error,
    transient: TransientCheck,
) -> object_store::Error {
    // The host's skip is its own verdict, not a refusal: left as it came.
    if is_host_skip(&e) || credential_error_is_transient(&e, transient) {
        return e;
    }
    match e {
        object_store::Error::Generic { store, source } => object_store::Error::Generic {
            store,
            source: Box::new(AuthError(source)),
        },
        e => object_store::Error::Generic {
            store: "remote-cache",
            source: Box::new(AuthError(Box::new(e))),
        },
    }
}

/// Whether a credential failure may heal on its own: the token endpoint was
/// unreachable (object_store's `HttpError` — connect, timeout, reset), or
/// `transient` says so. Anything else is the endpoint *answering* with a
/// refusal, or a credential that cannot be read or parsed — neither heals
/// within a run.
fn credential_error_is_transient(e: &object_store::Error, transient: TransientCheck) -> bool {
    let mut link: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(err) = link {
        if err.is::<object_store::client::HttpError>() {
            return true;
        }
        if let Some(verdict) = transient(err) {
            return verdict;
        }
        link = err.source();
    }
    false
}
