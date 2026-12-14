//! Retrying a registry request the registry turned away *for now*.
//!
//! Two answers mean "the same request will work later": a rate limit (HTTP 429,
//! or an error envelope coded `TOOMANYREQUESTS`) and a proxy or gateway that
//! could not reach the registry (502, 503, 504). A 500 is not one of them: it
//! is the registry failing on this request, and asking again is a guess.
//!
//! Only idempotent requests go through here: reading a manifest, and writing
//! the same manifest bytes under the same tag. A retried write that had in fact
//! landed lands again, unchanged.
//!
//! `Retry-After` is not honored: [`oci_client`] drops the response's headers
//! when it types the error, and ECR, the registry whose limits prompted this,
//! does not send one.

use hcore::hasync::Cancellable;
use oci_client::errors::{OciDistributionError, OciErrorCode};
use std::future::Future;
use std::time::{Duration, Instant};

/// How a request the registry turned away for now is retried.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Retry {
    /// Requests sent in all, the first included.
    pub attempts: u32,
    /// The wait before the first retry; each later one doubles, up to `max`.
    pub first: Duration,
    pub max: Duration,
}

impl Retry {
    /// Six attempts with waits of about 0.5, 1, 2, 4 and 8 seconds: some 15s
    /// before giving up. ECR allows about 10 manifest writes (`PutImage`) a
    /// second per account and region, so a burst of tag targets spreads out
    /// over that.
    pub(crate) const REGISTRY: Retry = Retry {
        attempts: 6,
        first: Duration::from_millis(500),
        max: Duration::from_secs(8),
    };

    /// The wait before retry `n` (0 for the first): the doubled delay, capped,
    /// of which the upper half is random so that targets turned away together
    /// do not come back together.
    fn delay(self, n: u32) -> Duration {
        let full = self
            .first
            .saturating_mul(2u32.saturating_pow(n))
            .min(self.max);
        let half = full / 2;
        half + half.mul_f64(fastrand::f64())
    }
}

impl Default for Retry {
    fn default() -> Self {
        Retry::REGISTRY
    }
}

/// Why the registry turned a request away for now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transient {
    /// HTTP 429, or an envelope coded `TOOMANYREQUESTS`.
    RateLimited,
    /// HTTP 502, 503 or 504: the status.
    Unavailable(u16),
}

/// Whether `e` is an answer that the same request may not get later, read off
/// the status and envelope codes the client typed, never off its text.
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

/// Every attempt was turned away. Its source is the last answer.
#[derive(Debug)]
pub(crate) struct GaveUp {
    kind: Transient,
    attempts: u32,
    waited: Duration,
    last: OciDistributionError,
}

impl std::fmt::Display for GaveUp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (attempts, waited) = (self.attempts, self.waited.as_secs_f64());
        match self.kind {
            Transient::RateLimited => write!(
                f,
                "the registry rate-limited all {attempts} attempts over {waited:.1}s (HTTP 429): \
                 too many requests to it at once; cap how many such targets run together \
                 with a `resources` pool"
            ),
            Transient::Unavailable(code) => write!(
                f,
                "the registry was unavailable for all {attempts} attempts over {waited:.1}s \
                 (HTTP {code})"
            ),
        }
    }
}

impl std::error::Error for GaveUp {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.last)
    }
}

/// Run `op` until it succeeds, fails for good, or has been turned away
/// `policy.attempts` times ([`GaveUp`]). A cancelled run stops waiting at once
/// and fails with the last answer.
///
/// The error is the client's own when it is not transient, so a caller can
/// still `downcast_ref::<OciDistributionError>()` it (a 404, a refusal).
pub(crate) async fn with_retry<T, F, Fut>(
    policy: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
    what: &str,
    mut op: F,
) -> anyhow::Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, OciDistributionError>>,
{
    let start = Instant::now();
    let mut attempt = 1;
    loop {
        let e = match op().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let Some(kind) = transient(&e) else {
            return Err(e.into());
        };
        if attempt >= policy.attempts {
            return Err(GaveUp {
                kind,
                attempts: attempt,
                waited: start.elapsed(),
                last: e,
            }
            .into());
        }
        let wait = policy.delay(attempt - 1);
        tracing::info!(
            what,
            ?kind,
            attempt,
            wait_ms = wait.as_millis() as u64,
            "registry turned the request away for now; retrying"
        );
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = ctoken.cancelled() => {
                return Err(anyhow::Error::from(e).context("cancelled while waiting to retry"));
            }
        }
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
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

    const FAST: Retry = Retry {
        attempts: 3,
        first: Duration::from_millis(1),
        max: Duration::from_millis(2),
    };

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

    /// Each wait doubles up to the cap, and is never under half of it.
    #[test]
    fn delays_double_up_to_the_cap_with_jitter_in_the_upper_half() {
        let r = Retry::REGISTRY;
        for (n, full_ms) in [
            (0, 500),
            (1, 1000),
            (2, 2000),
            (3, 4000),
            (4, 8000),
            (9, 8000),
        ] {
            let full = Duration::from_millis(full_ms);
            for _ in 0..50 {
                let d = r.delay(n);
                assert!(d >= full / 2 && d <= full, "retry {n}: {d:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_transient_answer_is_retried_until_it_passes() {
        let mut calls = 0;
        let ct = StdCancellationToken::new();
        let got = with_retry(&FAST, &ct, "t", || {
            calls += 1;
            let n = calls;
            async move { if n < 3 { Err(server(429)) } else { Ok(n) } }
        })
        .await
        .expect("third attempt passes");
        assert_eq!(got, 3);
    }

    /// Out of attempts: the error says what kept happening and how often, and
    /// the registry's own answer is still in the chain, typed.
    #[tokio::test]
    async fn out_of_attempts_names_the_limit_and_keeps_the_answer() {
        let mut calls = 0;
        let ct = StdCancellationToken::new();
        let err = with_retry(&FAST, &ct, "t", || {
            calls += 1;
            async { Err::<(), _>(server(429)) }
        })
        .await
        .expect_err("never passes");
        assert_eq!(calls, 3);
        let shown = format!("{err:#}");
        assert!(
            shown.starts_with("the registry rate-limited all 3 attempts"),
            "{shown}"
        );
        assert!(err.chain().any(|e| matches!(
            e.downcast_ref::<OciDistributionError>(),
            Some(OciDistributionError::ServerError { code: 429, .. })
        )));
    }

    /// A final answer is returned at once, as the client's own error.
    #[tokio::test]
    async fn a_final_answer_is_not_retried() {
        let mut calls = 0;
        let ct = StdCancellationToken::new();
        let err = with_retry(&FAST, &ct, "t", || {
            calls += 1;
            async { Err::<(), _>(server(500)) }
        })
        .await
        .expect_err("500 fails");
        assert_eq!(calls, 1);
        assert!(matches!(
            err.downcast_ref::<OciDistributionError>(),
            Some(OciDistributionError::ServerError { code: 500, .. })
        ));
    }

    /// A cancelled run does not sit out the wait.
    #[tokio::test]
    async fn cancellation_ends_the_wait() {
        let slow = Retry {
            attempts: 2,
            first: Duration::from_secs(600),
            max: Duration::from_secs(600),
        };
        let ct = StdCancellationToken::new();
        ct.cancel();
        let err = tokio::time::timeout(
            Duration::from_secs(10),
            with_retry(&slow, &ct, "t", || async { Err::<(), _>(server(503)) }),
        )
        .await
        .expect("does not wait out the delay")
        .expect_err("cancelled");
        assert!(
            format!("{err:#}").contains("cancelled while waiting to retry"),
            "{err:#}"
        );
    }
}
