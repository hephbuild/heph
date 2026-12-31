//! Which registry answers are worth another try, and how many tries a registry
//! request gets. The loop itself is [`hcore::hasync::retry`].
//!
//! Two answers mean "the same request will work later": a rate limit (HTTP 429,
//! or an error envelope coded `TOOMANYREQUESTS`) and a proxy or gateway that
//! could not reach the registry (502, 503, 504). A 500 is not one of them: the
//! registry failed on this request, and nothing says that a retry would work.
//!
//! Every request sent through here is idempotent: reading a manifest or a
//! blob's presence, uploading a blob (stored under its digest), and writing the
//! same manifest bytes under the same tag. A retried blob upload starts over
//! with a new upload session. The registry cleans up the abandoned one.
//!
//! `Retry-After` is not honored. [`oci_client`] drops the response's headers
//! when it types the error, and ECR, whose limits are the main reason for these
//! retries, does not send one.

use hcore::hasync::Cancellable;
use hcore::hasync::retry::{self, Retry};
use oci_client::errors::{OciDistributionError, OciErrorCode};
use std::future::Future;
use std::time::Duration;

/// Six attempts with waits of about 0.5, 1, 2, 4 and 8 seconds: about 15s
/// before giving up. ECR allows about 10 manifest writes (`PutImage`) a second
/// per account and region, so a burst of pushes and tags spreads over that time.
pub(crate) const REGISTRY: Retry = Retry {
    attempts: 6,
    first: Duration::from_millis(500),
    max: Duration::from_secs(8),
};

/// Why the registry turned a request away for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transient {
    /// HTTP 429, or an envelope coded `TOOMANYREQUESTS`.
    RateLimited,
    /// HTTP 502, 503 or 504: the status.
    Unavailable(u16),
}

impl std::fmt::Display for Transient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Transient::RateLimited => f.write_str(
                "the registry rate-limited every attempt (HTTP 429): too many requests to it \
                 at once; cap how many such targets run together with a `resources` pool",
            ),
            Transient::Unavailable(code) => {
                write!(
                    f,
                    "the registry was unavailable on every attempt (HTTP {code})"
                )
            }
        }
    }
}

/// The error [`with_retry`] returns when every attempt was turned away.
pub(crate) type GaveUp = retry::GaveUp<Transient, OciDistributionError>;

/// Whether `e` is an answer the same request may not get later. It reads the
/// status and the envelope codes the client typed, never the error's text.
pub(crate) fn transient(e: &OciDistributionError) -> Option<Transient> {
    let status = |code: u16| match code {
        429 => Some(Transient::RateLimited),
        502..=504 => Some(Transient::Unavailable(code)),
        _ => None,
    };
    match e {
        OciDistributionError::ServerError { code, .. } => status(*code),
        OciDistributionError::RegistryError { envelope, .. } => envelope
            .errors
            .iter()
            .any(|err| err.code == OciErrorCode::Toomanyrequests)
            .then_some(Transient::RateLimited),
        OciDistributionError::RequestError(r) => r.status().and_then(|s| status(s.as_u16())),
        _ => None,
    }
}

/// [`retry::with_retry`] with the registry's classifier: a non-transient
/// error comes back as the client's own, so a caller can still
/// `downcast_ref::<OciDistributionError>()` it (a 404, a refusal).
pub(crate) async fn with_retry<T, F, Fut>(
    policy: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
    what: &str,
    op: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, OciDistributionError>>,
{
    retry::with_retry(policy, ctoken, what, transient, op).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use oci_client::errors::{OciEnvelope, OciError};

    fn server(code: u16) -> OciDistributionError {
        OciDistributionError::ServerError {
            code,
            url: "https://reg.io/v2/a/manifests/1".to_owned(),
            message: String::new(),
        }
    }

    fn envelope(code: OciErrorCode) -> OciDistributionError {
        OciDistributionError::RegistryError {
            envelope: OciEnvelope {
                errors: vec![OciError {
                    code,
                    message: String::new(),
                    detail: serde_json::Value::Null,
                }],
            },
            url: "https://reg.io/v2/a/manifests/1".to_owned(),
        }
    }

    /// 429 and the gateway statuses are worth another try; a 500, a 404, a
    /// refusal and an envelope with any other code are not.
    #[test]
    fn what_counts_as_transient() {
        assert_eq!(transient(&server(429)), Some(Transient::RateLimited));
        for code in [502, 503, 504] {
            assert_eq!(transient(&server(code)), Some(Transient::Unavailable(code)));
        }
        for code in [400, 401, 403, 404, 500, 501, 505] {
            assert_eq!(transient(&server(code)), None, "{code}");
        }
        assert_eq!(
            transient(&envelope(OciErrorCode::Toomanyrequests)),
            Some(Transient::RateLimited)
        );
        assert_eq!(transient(&envelope(OciErrorCode::Denied)), None);
        assert_eq!(
            transient(&OciDistributionError::UnauthorizedError { url: String::new() }),
            None
        );
    }
}
