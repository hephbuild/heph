//! Which registry answers make a run worth another attempt, and the retry
//! policy the registry drivers (`oci.push`, `oci.tag`, `oci.exists`,
//! `oci.pull`) advertise. The attempts are the engine's: a run whose error
//! carries the [`Retryable`] mark is run again, whole, with its allotment
//! released while it waits, under the target's `retry` policy over the
//! default here.
//!
//! Two kinds of answer mean "the same request may work later": a rate limit
//! (HTTP 429, or an error envelope coded `TOOMANYREQUESTS`) and any 5xx, the
//! registry or a gateway in front of it failing for now.
//!
//! The engine re-runs the whole run, so every request one sends must be
//! idempotent, and none may rely on what an earlier attempt did: reading a
//! manifest or a blob's presence, uploading a blob (filed under its digest,
//! and checked for first), and writing the same manifest bytes under the same
//! tag (checked for first, so a tag an earlier attempt moved is not written
//! again). A blob upload starts over with a new upload session; one the
//! registry abandoned is its to collect. The client, its tokens and every
//! upload session are built per run, and nothing is kept between runs.
//!
//! `Retry-After` is not honored: [`oci_client`] drops the response's headers
//! when it types the error, and ECR, the registry whose limits prompted this,
//! does not send one.

use hplugin::error::{Retryable, RetryableKind};
use hplugin::provider::{RetryBackoff, RetrySpec};
use oci_client::errors::{OciDistributionError, OciErrorCode};
use std::sync::{Arc, LazyLock};

/// Five retries with waits of about 0.5, 1, 2, 4 and 8 seconds: some 15s
/// before giving up. ECR allows about 10 manifest writes (`PutImage`) a second
/// per account and region, so a burst of pushes and tags spreads out over that.
/// One `Arc` for every target of every registry driver (D1).
pub(crate) static DEFAULT: LazyLock<Arc<RetrySpec>> = LazyLock::new(|| {
    Arc::new(RetrySpec {
        enabled: None,
        max_retries: Some(5),
        backoff: RetryBackoff {
            initial_ms: Some(500),
            max_ms: Some(8_000),
            multiplier: None,
        },
    })
});

/// What a rate-limited run's error says to do about it, ahead of the
/// registry's own answer.
pub(crate) const RATE_LIMITED: &str = "the registry rate-limited the request (HTTP 429): too \
     many requests to it at once; cap how many such targets run together with a `resources` pool";

/// Why the registry turned a request away for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transient {
    /// HTTP 429.
    RateLimited,
    /// An error envelope coded `TOOMANYREQUESTS`: the client keeps no status
    /// beside an envelope.
    RateLimitedEnvelope,
    /// An HTTP 5xx: the status.
    ServerError(u16),
}

impl Transient {
    /// What the mark's detail, and so the engine's attempt header, says.
    fn detail(self) -> String {
        match self {
            Transient::RateLimited => hfetch::status_line(429),
            Transient::RateLimitedEnvelope => "TOOMANYREQUESTS".to_owned(),
            Transient::ServerError(code) => hfetch::status_line(code),
        }
    }

    /// A rate limit: an answer the same request gets again until the window
    /// passes, unlike a 5xx, which the next request may not.
    pub(crate) fn is_rate_limit(self) -> bool {
        matches!(
            self,
            Transient::RateLimited | Transient::RateLimitedEnvelope
        )
    }
}

/// Whether `e` is an answer the same request may not get later, read off the
/// status and envelope codes the client typed, never off its text.
pub(crate) fn transient(e: &OciDistributionError) -> Option<Transient> {
    let status = |code: u16| match code {
        429 => Some(Transient::RateLimited),
        500..=599 => Some(Transient::ServerError(code)),
        _ => None,
    };
    match e {
        OciDistributionError::ServerError { code, .. } => status(*code),
        OciDistributionError::RegistryError { envelope, .. } => envelope
            .errors
            .iter()
            .any(|err| err.code == OciErrorCode::Toomanyrequests)
            .then_some(Transient::RateLimitedEnvelope),
        OciDistributionError::RequestError(r) => r.status().and_then(|s| status(s.as_u16())),
        _ => None,
    }
}

/// The first registry answer in `err`'s chain that [`transient`] accepts.
pub(crate) fn transient_in(err: &anyhow::Error) -> Option<Transient> {
    err.chain()
        .filter_map(|e| e.downcast_ref::<OciDistributionError>())
        .find_map(transient)
}

/// `err`, marked [`Retryable`] when a registry answer in its chain is
/// [`transient`], and a rate limit led by what to do about it ([`RATE_LIMITED`]).
/// Any other error comes back as it was.
pub(crate) fn mark(err: anyhow::Error) -> anyhow::Error {
    let Some(t) = transient_in(&err) else {
        return err;
    };
    let err = if t.is_rate_limit() {
        err.context(RATE_LIMITED)
    } else {
        err
    };
    Retryable::new(RetryableKind::HttpStatus, t.detail()).mark(err)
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

    /// 429 and every 5xx are worth another attempt (D1); any other status, a
    /// refusal and an envelope with any other code are not.
    #[test]
    fn what_counts_as_transient() {
        assert_eq!(transient(&server(429)), Some(Transient::RateLimited));
        for code in [500, 501, 502, 503, 504, 505, 599] {
            assert_eq!(transient(&server(code)), Some(Transient::ServerError(code)));
        }
        for code in [400, 401, 403, 404, 409, 418] {
            assert_eq!(transient(&server(code)), None, "{code}");
        }
        assert_eq!(
            transient(&envelope(OciErrorCode::Toomanyrequests)),
            Some(Transient::RateLimitedEnvelope)
        );
        assert_eq!(transient(&envelope(OciErrorCode::Denied)), None);
        assert_eq!(
            transient(&OciDistributionError::UnauthorizedError { url: String::new() }),
            None
        );
    }

    /// The mark's kind is `http_status` and its detail the status line; a
    /// rate limit is led by its remedy, a 5xx is not; a 4xx other than 429
    /// stays unmarked. Found through the contexts a driver adds on the way.
    #[test]
    fn mark_reads_the_status_through_contexts() {
        let marked = |e: OciDistributionError| {
            mark(
                anyhow::Error::from(e)
                    .context("push manifest")
                    .context("push reg.io/a:1"),
            )
        };

        let e = marked(server(429));
        let r = hplugin::error::retryable(&e).expect("429 is marked");
        assert_eq!(r.kind, RetryableKind::HttpStatus);
        assert_eq!(r.detail, "429 Too Many Requests");
        // The mark itself renders nothing; the remedy leads what does.
        assert!(
            format!("{e:#}")
                .trim_start_matches(": ")
                .starts_with(RATE_LIMITED),
            "{e:#}"
        );

        let e = marked(server(500));
        let r = hplugin::error::retryable(&e).expect("500 is marked");
        assert_eq!(r.detail, "500 Internal Server Error");
        assert!(!format!("{e:#}").contains(RATE_LIMITED), "{e:#}");

        let e = marked(envelope(OciErrorCode::Toomanyrequests));
        let r = hplugin::error::retryable(&e).expect("TOOMANYREQUESTS is marked");
        assert_eq!(r.detail, "TOOMANYREQUESTS");

        for code in [400, 401, 403, 404] {
            let e = marked(server(code));
            assert!(hplugin::error::retryable(&e).is_none(), "{code}: {e:#}");
        }
        let e = mark(anyhow::anyhow!("read the layout").context("push"));
        assert!(hplugin::error::retryable(&e).is_none());
    }
}
