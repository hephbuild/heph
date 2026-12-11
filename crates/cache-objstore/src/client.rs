//! The HTTP client and transfer settings every networked store shares.

use object_store::client::{HttpClient, HttpConnector};
use object_store::{ClientOptions, RetryConfig};
use std::time::Duration;

// Liveness for a cache transfer.
//
// object_store's GCS/S3 client is HTTP/1.1 (its `ClientOptions` default is
// `http1_only`), so there is no HTTP/2 keep-alive ping to detect a dead or
// trickling peer — the only liveness knob that actually applies is the
// per-request timeout. A *disabled* timeout (a previous attempt at supporting
// multi-GiB blobs) is therefore unsafe: a stalled or pathologically slow
// connection is never reset and the transfer hangs indefinitely.
//
// So we keep the timeout FINITE but generous — enough for a large blob on a
// healthy link, while a genuinely stuck attempt is aborted and object_store
// resumes from the current offset via a `Range` request on a fresh connection
// (usually fast). During a transfer, [`InactivityReader`] adds a tighter bound:
// if no bytes arrive for `INACTIVITY_TIMEOUT`, the read fails fast rather than
// waiting out the whole request timeout.

/// Per-request (per-attempt) timeout. Lifted well above object_store's 30s
/// default so a large blob isn't chopped mid-body, but finite so a stalled or
/// trickling connection is eventually reset and resumed.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Abort a transfer that delivers no bytes for this long — catches a stall
/// without waiting out the full [`REQUEST_TIMEOUT`].
pub const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(60);

/// HTTP connector that replaces object_store's HTTP/1.1-only client with a
/// reqwest client that negotiates HTTP/2 via ALPN and gracefully falls back to
/// HTTP/1.1 — matching the Go client, and honoring `HTTP(S)_PROXY`/`NO_PROXY`
/// from the environment.
///
/// Why: object_store's `ClientOptions` defaults to `http1_only` and offers no
/// ALPN-negotiate mode (only force-h1 or force-h2-prior-knowledge). Under a wide
/// `//...` fan-out that opens a request per cache artifact, HTTP/1.1 needs a
/// fresh TCP+TLS connection per concurrent request; they pile up (TIME_WAIT /
/// ephemeral-port / conntrack exhaustion) until new connects time out ("error
/// sending request"). HTTP/2 multiplexes every request onto a handful of
/// connections. object_store lets us swap the client via `with_http_connector`.
#[derive(Debug)]
pub struct NegotiatingConnector;

impl HttpConnector for NegotiatingConnector {
    fn connect(&self, _options: &ClientOptions) -> object_store::Result<HttpClient> {
        // reqwest's rustls backend uses the process-default crypto provider.
        ensure_rustls_provider_installed();
        // Default builder = ALPN offering h2 + http/1.1 (server picks), env
        // proxies honored, no gzip/brotli features so blobs aren't decompressed.
        //
        // `http2_adaptive_window` grows the HTTP/2 flow-control window under load
        // (like Go's client). Without it, multiplexing every transfer over one
        // connection would throttle aggregate throughput on a fixed 64 KiB
        // window — the very reason object_store defaults to HTTP/1.1. With it, we
        // get h2's few-connections benefit *and* full throughput.
        let client = reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .http2_adaptive_window(true)
            .build()
            .map_err(|e| object_store::Error::Generic {
                store: "remote-cache",
                source: Box::new(e),
            })?;
        Ok(HttpClient::new(client))
    }
}

/// Retry budget for the explicit store builders. The default (10 retries /
/// 180s elapsed) is sized for small objects; a genuine reset deep into a
/// multi-GiB transfer would hit the 180s elapsed cap and fail despite using a
/// single retry. Widen it so resume-via-`Range` has room.
///
/// object_store's retry clock (`retry.rs`) starts once per logical GET and
/// keeps running across every mid-stream `Range`-resume attempt — it is not
/// reset per attempt. `retry_timeout` therefore has to cover a *whole*
/// transfer's retry chain, not one [`REQUEST_TIMEOUT`] attempt: setting it
/// equal to (or below) `REQUEST_TIMEOUT` means the very first attempt on a
/// large/slow blob exhausts the retry clock at the same moment it hits the
/// per-request timeout, leaving zero budget for the resume retries
/// `max_retries` promises. Keep this several multiples of `REQUEST_TIMEOUT`
/// (a guard test enforces the margin) — still comfortably under GCS's ~1h
/// token lifetime.
pub fn retry_config() -> RetryConfig {
    RetryConfig {
        max_retries: 20,
        retry_timeout: Duration::from_secs(30 * 60),
        ..Default::default()
    }
}

/// Fold `opts` onto `$builder::new().with_url($url)` exactly as
/// `object_store::parse_url_opts`'s internal `builder_opts!` macro does: each
/// `(key, value)` that parses as the builder's own `ConfigKey` is applied via
/// `with_config`, everything else (most of the process environment) is
/// silently skipped. A macro rather than a generic fn because
/// `AmazonS3Builder`/`MicrosoftAzureBuilder`/`HttpBuilder` share no common
/// trait for `with_config`/`ConfigKey` — `parse_url_opts` hits the same wall
/// and works around it the same way.
#[macro_export]
macro_rules! build_with_opts {
    ($builder:ty, $url:expr, $opts:expr) => {
        $opts.into_iter().fold(
            <$builder>::new().with_url($url.to_string()),
            |builder, (key, value): (String, String)| match key.to_ascii_lowercase().parse() {
                Ok(k) => builder.with_config(k, value),
                Err(_) => builder,
            },
        )
    };
}

/// Extra options fed to [`parse_url_opts`] for networked schemes (s3/azure/http):
/// a finite request timeout above object_store's 30s default. GCS does not use
/// this path — it goes through [`NegotiatingConnector`]. Local schemes (`file`,
/// `memory`) have no HTTP client and reject client config keys, so they get
/// nothing.
pub fn transfer_opts(scheme: &str) -> Vec<(String, String)> {
    match scheme {
        "file" | "memory" => Vec::new(),
        _ => vec![(
            "timeout".to_string(),
            format!("{}s", REQUEST_TIMEOUT.as_secs()),
        )],
    }
}

/// Whether a boolean option held as written reads as true. A flag set from the
/// environment keeps its spelling; these are the ones object_store's own
/// parser (`config.rs`) accepts as true.
pub fn config_on(value: Option<String>) -> bool {
    value.is_some_and(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "on" | "yes" | "y"
        )
    })
}

/// Install the ring rustls crypto provider as the process-wide default, once.
/// A reqwest built with `rustls-no-provider` (`google-cloud-auth`'s is) panics
/// on its first TLS handshake unless a default provider is installed. "Process"
/// is a binary's own statics: a cache backend cdylib installs its own.
/// Idempotent: `install_default` errors if one is already set, which we ignore.
pub fn ensure_rustls_provider_installed() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Err means another provider was already installed — equally fine.
        let _already_installed = rustls::crypto::ring::default_provider().install_default();
    });
}
