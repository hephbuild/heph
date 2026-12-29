//! The HTTP client and transfer settings every networked store shares.

use async_trait::async_trait;
use hyper_util::client::legacy::connect::HttpInfo;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
    ReqwestConnector,
};
use object_store::{ClientOptions, RetryConfig};
use std::cell::Cell;
use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

// Liveness for a cache transfer.
//
// object_store's cloud store clients are HTTP/1.1 (its `ClientOptions` default is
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
///
/// "A handful" is [`HTTP2_CONNECTIONS`], not one: see there.
#[derive(Debug)]
pub struct NegotiatingConnector {
    cache: String,
}

impl NegotiatingConnector {
    /// The connector of the cache at `cache`, the name its connections are
    /// logged under: a [`bucket_uri`](crate::bucket_uri), never the whole URI,
    /// which may hold a password.
    pub fn new(cache: impl Into<String>) -> Self {
        Self {
            cache: cache.into(),
        }
    }
}

/// HTTP/2 connections one store spreads its requests over.
///
/// A reqwest client keeps a single HTTP/2 connection per host, and a server
/// bounds the requests in flight on a connection (`SETTINGS_MAX_CONCURRENT_STREAMS`,
/// 100 on the large object stores). So one client caps a cache at 100 requests in
/// flight whatever its `concurrency` says (256 by default): the rest hold a
/// request slot while they queue inside the client.
///
/// Three connections would hold 256 requests only if they were spread
/// perfectly, and a large blob stays on its connection far longer than a
/// manifest does. Ten leave about four times the room at 256. A `concurrency`
/// near 1,000 uses them up, and the rest queue in the client again.
///
/// Each connection's receive window may grow to 16 MiB, so the most a store
/// buffers when the disk falls behind the network is ten times that.
pub(crate) const HTTP2_CONNECTIONS: usize = 10;

impl HttpConnector for NegotiatingConnector {
    fn connect(&self, _options: &ClientOptions) -> object_store::Result<HttpClient> {
        spread_client(&self.cache, reqwest::Client::builder)
    }
}

/// The client of the store at `cache`: [`HTTP2_CONNECTIONS`] clients, each
/// over a `builder` of its own.
///
/// The first is built here, so a TLS setup that cannot work fails the store's
/// build. The others are built at their first request: on Linux each one loads
/// the system's root certificates, and a store's builder may ask for a second
/// client (to sign URLs, say) that heph never sends a request on.
pub(crate) fn spread_client(
    cache: &str,
    builder: fn() -> reqwest::ClientBuilder,
) -> object_store::Result<HttpClient> {
    let clients: [OnceLock<HttpClient>; HTTP2_CONNECTIONS] = Default::default();
    if let Some(first) = clients.first() {
        let client = negotiating_client(builder())?;
        first.get_or_init(|| client);
    }
    Ok(HttpClient::new(SpreadClient {
        cache: cache.to_owned(),
        builder,
        clients,
        next: AtomicUsize::new(0),
        seen: Mutex::default(),
    }))
}

/// A client over `builder` that offers HTTP/2 and falls back to HTTP/1.1. It
/// connects on its first request, not here.
fn negotiating_client(builder: reqwest::ClientBuilder) -> object_store::Result<HttpClient> {
    // reqwest's rustls backend uses the process-default crypto provider.
    ensure_rustls_provider_installed();
    // Default builder = ALPN offering h2 + http/1.1 (server picks), env
    // proxies honored, no gzip/brotli features so blobs aren't decompressed.
    //
    // `http2_adaptive_window` grows the HTTP/2 flow-control window under load
    // (like Go's client). Without it, multiplexing many transfers over one
    // connection would throttle aggregate throughput on a fixed 64 KiB
    // window — the very reason object_store defaults to HTTP/1.1. With it, we
    // get h2's few-connections benefit *and* full throughput.
    let client = builder
        .timeout(REQUEST_TIMEOUT)
        .http2_adaptive_window(true)
        .build()
        .map_err(|e| object_store::Error::Generic {
            store: "remote-cache",
            source: Box::new(e),
        })?;
    Ok(HttpClient::new(client))
}

/// Deals requests round robin over clients that each keep their own
/// connections; see [`HTTP2_CONNECTIONS`]. A retried request usually goes to
/// another client than the one that just failed it.
#[derive(Debug)]
struct SpreadClient {
    cache: String,
    builder: fn() -> reqwest::ClientBuilder,
    clients: [OnceLock<HttpClient>; HTTP2_CONNECTIONS],
    next: AtomicUsize,
    /// The local address of every connection that answered, kept only while
    /// debug logging is on.
    seen: Mutex<HashSet<SocketAddr>>,
}

impl SpreadClient {
    /// The client whose turn it is, built if this is its first request.
    fn next_client(&self) -> Result<HttpClient, HttpError> {
        // Relaxed: only the spread matters, not which request goes where.
        let turn = self.next.fetch_add(1, Ordering::Relaxed);
        let slot = self
            .clients
            .get(turn % HTTP2_CONNECTIONS)
            .ok_or_else(|| build_error(std::io::Error::other("the store has no HTTP client")))?;
        if let Some(client) = slot.get() {
            return Ok(client.clone());
        }
        // Two first requests may both build one; one is kept, the other was
        // never connected.
        let client = negotiating_client((self.builder)()).map_err(build_error)?;
        Ok(slot.get_or_init(|| client).clone())
    }

    /// Log the first answer on each connection: the HTTP version the server
    /// picked, and how many connections have answered so far. A connection
    /// dialed but never used is not counted: requests that start together each
    /// dial until the first HTTP/2 handshake ends, and share that one after.
    fn log_connection(&self, res: &HttpResponse) {
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let Some(local) = res.extensions().get::<HttpInfo>().map(HttpInfo::local_addr) else {
            return;
        };
        let connections_used = {
            let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
            if !seen.insert(local) {
                return;
            }
            seen.len()
        };
        tracing::debug!(
            cache = %self.cache,
            version = ?res.version(),
            connections_used,
            "remote cache: first answer on a connection"
        );
    }
}

/// A client that could not be built, as a request's error: not retried.
fn build_error(e: impl std::error::Error + Send + Sync + 'static) -> HttpError {
    HttpError::new(HttpErrorKind::Unknown, e)
}

#[async_trait]
impl HttpService for SpreadClient {
    async fn call(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let res = self.next_client()?.execute(req).await?;
        self.log_connection(&res);
        Ok(res)
    }
}

tokio::task_local! {
    /// The HTTP status of the last response in this [`last_status`] scope.
    static LAST_STATUS: Cell<Option<u16>>;
}

/// Runs `fut`, a store operation, and says which HTTP status answered its last
/// request; `None` when nothing was answered, or when the store's client is not
/// under a [`StatusConnector`].
///
/// For the operations whose failure object_store reports without the status (a
/// listing): the status is otherwise in the message only.
pub(crate) async fn last_status<F: Future>(fut: F) -> (F::Output, Option<u16>) {
    LAST_STATUS
        .scope(Cell::new(None), async {
            let out = fut.await;
            (out, LAST_STATUS.with(Cell::get))
        })
        .await
}

/// `C`'s client (object_store's own by default), telling [`last_status`] what
/// each response's status was. Every networked store is built with it.
#[derive(Debug, Default)]
pub struct StatusConnector<C = ReqwestConnector>(pub C);

impl<C: HttpConnector> HttpConnector for StatusConnector<C> {
    fn connect(&self, options: &ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(StatusClient(self.0.connect(options)?)))
    }
}

#[derive(Debug)]
struct StatusClient(HttpClient);

#[async_trait]
impl HttpService for StatusClient {
    async fn call(&self, req: HttpRequest) -> Result<HttpResponse, HttpError> {
        let res = self.0.execute(req).await;
        let status = res.as_ref().ok().map(|r| r.status().as_u16());
        // An error here is a request outside any `last_status`: nobody asks.
        let _unobserved = LAST_STATUS.try_with(|last| last.set(status));
        res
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
/// (a guard test enforces the margin) — still comfortably under the ~1h
/// lifetime of a cloud bearer token.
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
/// silently skipped. `$url` is what the builder reads of the cache's URI (a
/// [`bucket_uri`](crate::bucket_uri)) and never the whole: the builder's errors
/// quote it. A macro rather than a generic fn because object_store's
/// builders (`HttpBuilder` and each cloud store's) share no common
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

/// Extra options fed to [`parse_url_opts`] for networked schemes (`http` and
/// the cloud stores'): a finite request timeout above object_store's 30s
/// default. A store built over [`NegotiatingConnector`] does not use this path. Local schemes (`file`,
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

/// Install the ring rustls crypto provider as the process-wide default, once.
/// A reqwest built with `rustls-no-provider` (a cloud auth library's may be) panics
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
