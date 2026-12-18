//! Retrying a request the other side turned away *for now*.
//!
//! The loop is generic: how many attempts, how long between them, stopping the
//! wait when the run is cancelled, and an error that says what kept happening.
//! What counts as "for now" is the caller's: each protocol types its answers
//! differently (an HTTP status, an error envelope's codes), and the caller
//! passes a classifier that reads them, never the error's text.
//!
//! Only an idempotent request belongs here: one that, sent twice, leaves the
//! other side as sending it once would.

use super::Cancellable;
use std::fmt;
use std::future::Future;
use std::time::{Duration, Instant};

/// How a request turned away for now is retried.
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    /// Requests sent in all, the first included.
    pub attempts: u32,
    /// The wait before the first retry; each later one doubles, up to `max`.
    pub first: Duration,
    pub max: Duration,
}

impl Retry {
    /// The wait before retry `n` (0 for the first): the doubled delay, capped,
    /// of which the upper half is random, so that callers turned away together
    /// do not all come back at the same moment.
    pub fn delay(self, n: u32) -> Duration {
        let full = self
            .first
            .saturating_mul(2u32.saturating_pow(n))
            .min(self.max);
        let half = full / 2;
        half + half.mul_f64(fastrand::f64())
    }
}

/// Every attempt was turned away, each time for a reason the classifier
/// called `kind`. Its source is the last answer, so a caller can still
/// `downcast_ref` the client's own error out of the chain.
#[derive(Debug)]
pub struct GaveUp<K, E> {
    pub kind: K,
    pub attempts: u32,
    pub waited: Duration,
    pub last: E,
}

impl<K: fmt::Display, E> fmt::Display for GaveUp<K, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({} attempts over {:.1}s)",
            self.kind,
            self.attempts,
            self.waited.as_secs_f64()
        )
    }
}

impl<K, E> std::error::Error for GaveUp<K, E>
where
    K: fmt::Display + fmt::Debug,
    E: std::error::Error + 'static,
{
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.last)
    }
}

/// Run `op` until it succeeds, fails for good, or has been turned away
/// `policy.attempts` times ([`GaveUp`]). `classify` says whether an error is
/// worth another try, and why (`Some(kind)`), or final (`None`, returned as
/// is). A cancelled run stops waiting at once and fails with the last answer.
/// `what` names the request in the log line each retry writes.
pub async fn with_retry<T, E, K, F, Fut>(
    policy: &Retry,
    ctoken: &(dyn Cancellable + Send + Sync),
    what: &str,
    classify: impl Fn(&E) -> Option<K>,
    mut op: F,
) -> anyhow::Result<T>
where
    E: std::error::Error + Send + Sync + 'static,
    K: fmt::Display + fmt::Debug + Send + Sync + 'static,
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, E>>,
{
    let start = Instant::now();
    let mut attempt = 1;
    loop {
        let e = match op().await {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let Some(kind) = classify(&e) else {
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
            %kind,
            attempt,
            wait_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
            "turned away for now; retrying"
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
    use crate::hasync::StdCancellationToken;

    #[derive(Debug)]
    struct Status(u16);

    impl fmt::Display for Status {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "status {}", self.0)
        }
    }

    impl std::error::Error for Status {}

    /// 503 is worth another try, anything else is final.
    fn classify(e: &Status) -> Option<&'static str> {
        (e.0 == 503).then_some("unavailable")
    }

    const FAST: Retry = Retry {
        attempts: 3,
        first: Duration::from_millis(1),
        max: Duration::from_millis(2),
    };

    /// Each wait doubles up to the cap, and is never under half of it.
    #[test]
    fn delays_double_up_to_the_cap_with_jitter_in_the_upper_half() {
        let r = Retry {
            attempts: 6,
            first: Duration::from_millis(500),
            max: Duration::from_secs(8),
        };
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
        let got = with_retry(&FAST, &ct, "t", classify, || {
            calls += 1;
            let n = calls;
            async move { if n < 3 { Err(Status(503)) } else { Ok(n) } }
        })
        .await
        .expect("third attempt passes");
        assert_eq!(got, 3);
    }

    /// Out of attempts: the error leads with the kind and the count, and the
    /// last answer is still in the chain, typed.
    #[tokio::test]
    async fn out_of_attempts_names_the_kind_and_keeps_the_answer() {
        let mut calls = 0;
        let ct = StdCancellationToken::new();
        let err = with_retry(&FAST, &ct, "t", classify, || {
            calls += 1;
            async { Err::<(), _>(Status(503)) }
        })
        .await
        .expect_err("never passes");
        assert_eq!(calls, 3);
        let shown = format!("{err:#}");
        assert!(
            shown.starts_with("unavailable (3 attempts over "),
            "{shown}"
        );
        assert!(shown.ends_with(": status 503"), "{shown}");
        assert!(
            err.chain()
                .any(|e| matches!(e.downcast_ref::<Status>(), Some(Status(503))))
        );
        assert!(err.is::<GaveUp<&'static str, Status>>());
    }

    /// A final answer is returned at once, as the caller's own error.
    #[tokio::test]
    async fn a_final_answer_is_not_retried() {
        let mut calls = 0;
        let ct = StdCancellationToken::new();
        let err = with_retry(&FAST, &ct, "t", classify, || {
            calls += 1;
            async { Err::<(), _>(Status(500)) }
        })
        .await
        .expect_err("500 fails");
        assert_eq!(calls, 1);
        assert!(matches!(err.downcast_ref::<Status>(), Some(Status(500))));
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
            with_retry(&slow, &ct, "t", classify, || async {
                Err::<(), _>(Status(503))
            }),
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
