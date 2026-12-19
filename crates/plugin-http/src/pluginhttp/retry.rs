//! Which failed downloads make a run worth another attempt, and the retry
//! policy `http_fetch` advertises. The attempts are the engine's: a run whose
//! error carries the [`Retryable`] mark is run again, whole, with its
//! allotment released while it waits, under the target's `retry` policy over
//! the default here.
//!
//! What counts is [`hfetch::transient`]'s classification: a 429 or any 5xx
//! (`http_status`), or a request that failed before any answer, a refused
//! connect, a timeout or a body cut short (`transport`). A GET is idempotent,
//! and each attempt writes its file from the start, so a re-run relies on
//! nothing an earlier one did.

use hplugin::error::{Retryable, RetryableKind};
use hplugin::provider::{RetryBackoff, RetrySpec};
use std::sync::{Arc, LazyLock};

/// Five retries with waits of about 0.5, 1, 2, 4 and 8 seconds: some 15s
/// before giving up. The same as the registry drivers' (D1). One `Arc` for
/// every `http_fetch` target.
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

/// `err`, marked [`Retryable`] when `transient` (what [`hfetch::transient`]
/// read off the failed fetch) says the same request may work later. Any
/// other error comes back as it was.
pub(crate) fn mark(err: anyhow::Error, transient: Option<hfetch::Transient>) -> anyhow::Error {
    let r = match transient {
        Some(hfetch::Transient::Status(code)) => {
            Retryable::new(RetryableKind::HttpStatus, hfetch::status_line(code))
        }
        Some(hfetch::Transient::Transport(how)) => Retryable::new(RetryableKind::Transport, how),
        None => return err,
    };
    r.mark(err)
}
