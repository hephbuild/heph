//! The HTTP client and transfer settings every networked store shares.

use async_trait::async_trait;
use hyper_util::client::legacy::connect::HttpInfo;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpService,
    ReqwestConnector,
};
use object_store::{Certificate, ClientOptions, RetryConfig};
use std::cell::Cell;
use std::collections::HashSet;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Duration;

// How a dead cache transfer is detected.
//
// Nothing sends a keep-alive ping: object_store's own clients are HTTP/1.1 (its
// `ClientOptions` default is `http1_only`), which has none, and the client built
// here does not turn on HTTP/2's. So the per-request timeout is what ends a
// request to a dead or very slow peer. It must never be disabled, not even for
// multi-GiB blobs: a stalled connection would then never be reset, and the
// transfer would hang forever.
//
// The timeout is long enough for a large blob on a healthy link. When it ends a
// stuck attempt, object_store resumes from the current offset with a `Range`
// request on a new connection. During a transfer, [`InactivityReader`] adds a
// tighter bound: the read fails when no bytes arrive for `INACTIVITY_TIMEOUT`.

/// Timeout of one attempt of a request. Well above object_store's 30s default,
/// so a large blob is not cut in the middle of its body. Finite, so a stalled or
/// very slow connection is reset in the end, and the transfer resumed.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// Abort a transfer that delivers no bytes for this long, without waiting for the
/// full [`REQUEST_TIMEOUT`].
pub const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(60);

/// HTTP connector that replaces object_store's HTTP/1.1-only client with a
/// reqwest client that negotiates HTTP/2 via ALPN and falls back to HTTP/1.1. It
/// reads `HTTP(S)_PROXY`/`NO_PROXY` from the environment. A store takes it with
/// `with_http_connector`.
///
/// object_store's `ClientOptions` can force HTTP/1.1 (its default) or force
/// HTTP/2, but it cannot negotiate. A wide `//...` build opens a request per
/// cache artifact, and HTTP/1.1 needs a new TCP and TLS connection for each
/// concurrent request. These exhaust the ephemeral ports or the conntrack table
/// (many stay in TIME_WAIT), until new connections time out with "error sending
/// request". HTTP/2 puts every request on [`HTTP2_CONNECTIONS`] connections.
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
/// flight, whatever its `concurrency` is (256 by default). The rest hold a
/// request slot while they queue inside the client.
///
/// Three connections would hold 256 requests only if they were spread
/// perfectly, and a large blob stays on its connection far longer than a
/// manifest does. Ten connections have about four times the room that 256
/// requests need. With a `concurrency` near 1,000 they are full, and the rest
/// queue in the client again.
///
/// Each connection's receive window may grow to 16 MiB, so the most a store
/// buffers when the disk falls behind the network is ten times that.
pub(crate) const HTTP2_CONNECTIONS: usize = 10;

impl HttpConnector for NegotiatingConnector {
    fn connect(&self, _options: &ClientOptions) -> object_store::Result<HttpClient> {
        spread_client(&self.cache, || {
            reqwest::Client::builder().tls_certs_merge(ca_roots::client::certificates())
        })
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
    // The default builder offers HTTP/2 and HTTP/1.1 via ALPN (the server
    // picks) and uses the environment's proxies. The gzip and brotli features
    // are off, so blobs are not decompressed.
    //
    // `http2_adaptive_window` grows the HTTP/2 flow-control window under load.
    // Without it, the many transfers on one connection share a fixed 64 KiB
    // window, which limits their total throughput. That limit is why
    // object_store defaults to HTTP/1.1.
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
    /// picked, and how many connections have answered so far.
    ///
    /// A connection that is opened but never used is not counted. Requests that
    /// start together each open one until the first HTTP/2 handshake ends, and
    /// then share that one.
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
/// It is for an operation whose failure object_store reports without a typed
/// status, such as a listing. There, only the message holds the status.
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
        let mut options = options.clone();
        for root in ca_roots::client::roots() {
            options = options.with_root_certificate(Certificate::from_der(root)?);
        }
        Ok(HttpClient::new(StatusClient(self.0.connect(&options)?)))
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

/// Retry budget for the explicit store builders. object_store's default (10
/// retries, 180s in all) is sized for small objects. A connection reset late in a
/// multi-GiB transfer would be past the 180s, and fail after a single attempt.
///
/// object_store's retry clock (`retry.rs`) starts once per GET. It keeps running
/// across every attempt that resumes the stream with a `Range` request.
/// `retry_timeout` therefore has to cover all the attempts of a transfer, not one
/// [`REQUEST_TIMEOUT`]. If the two were equal, the first attempt on a large or
/// slow blob would use up the retry clock when it hits its own timeout, and no
/// retry would be left.
///
/// Keep it several times `REQUEST_TIMEOUT` (a test holds the margin), and under
/// the ~1h lifetime of a cloud bearer token.
pub fn retry_config() -> RetryConfig {
    RetryConfig {
        max_retries: 20,
        retry_timeout: Duration::from_secs(30 * 60),
        ..Default::default()
    }
}

/// Fold `opts` onto `$builder::new().with_url($url)` exactly as
/// `object_store::parse_url_opts`'s internal `builder_opts!` macro does. Each
/// `(key, value)` that parses as the builder's own `ConfigKey` is applied via
/// `with_config`. Everything else (most of the process environment) is skipped
/// silently.
///
/// `$url` is only what the builder reads of the cache's URI (a
/// [`bucket_uri`](crate::bucket_uri)), never the whole: the builder's errors
/// quote it.
///
/// This is a macro and not a generic function because object_store's builders
/// (`HttpBuilder` and each cloud store's) share no trait for
/// `with_config`/`ConfigKey`.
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
/// default. A store built over [`NegotiatingConnector`] does not use this path.
/// Local schemes (`file`, `memory`) have no HTTP client and reject client config
/// keys, so they get nothing.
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
/// on its first TLS handshake unless a default provider is installed. The default
/// is a static of the binary, so a cache backend cdylib installs its own.
pub fn ensure_rustls_provider_installed() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // An error means that another provider is already installed, which is
        // fine too.
        let _already_installed = rustls::crypto::ring::default_provider().install_default();
    });
}
