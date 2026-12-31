//! Which failures are a refused credential, typed for the host.

use hplugin::cache_backend::{BackendFailure, FailureKind};

/// A remote cache refused who we are, or we could not establish who we are: a
/// 401/403 from the store, or a credential that could not be obtained for a
/// reason other than the network (an expired login, a revoked key, an
/// unreadable credential file).
///
/// Failures only this backend can classify carry it in their chain. For example,
/// a token-endpoint rejection arrives as an opaque store error.
/// [`is_auth_chain`] recognizes it, and the store's own 401/403 variants.
/// [`mark`] turns either into the [`BackendFailure`] the host acts on.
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
