//! A credential presenter's HTTP listener ([`PresenterDecl::listener`]).
//!
//! Some tools take a credential only from an HTTP endpoint. A presenter that
//! declares a listener gets one for each credential it presents:
//!
//! - The host binds it and gives its address to the presenter's `present`,
//!   which renders the variables that point the tool at it.
//! - The host gives each request to the presenter's `admit`, without the
//!   material.
//! - The host gives an admitted request to its `serve`, with the current
//!   material.
//!
//! The presenter owns the protocol; the host knows nothing of it.
//!
//! # Lifetime
//!
//! Each consumer run has one listener per credential presented through one.
//! The run's [`CredentialTeardown`] owns it, beside the helper socket. The
//! run's frame ends when the run exits, is cancelled, or is abandoned on a
//! timeout. The listener is then marked closed at once: no request is answered
//! after that, except one whose answer is already being written. The runtime
//! aborts the accept task and every connection, idle or mid-request, at its
//! next poll of them, which releases the port. Nothing is written to disk.
//!
//! # Who may ask
//!
//! Anyone on this machine who can reach `127.0.0.1`, while the run lasts.
//! Unlike the helper socket, a TCP port carries no peer uid to check, and the
//! tools this serves send no token the host could hand them. The kernel picks
//! the port for each run.
//!
//! Each presenter decides what it requires of a request, for example the
//! listener's secret in a header or a form. It decides in `admit`, before the
//! host fetches anything. A refused request is answered at once and starts no
//! refresh of the credential, so it holds a connection slot only as long as
//! reading it took. An `admit` that fails is a 500, with nothing fetched
//! either.
//!
//! The host requires one thing of every request, for every presenter: its
//! `Host` is exactly the bound `127.0.0.1:<port>`. A web page that rebinds its
//! own name to 127.0.0.1 is same-origin with itself, so a header a presenter
//! requires does not stop it; the `Host` it must send does. It is refused
//! before any material is fetched.
//!
//! # Limits
//!
//! At most [`MAX_CONNECTIONS`] connections are served at once. A connection
//! beyond them waits in the kernel's backlog until one ends. A connection must
//! send its request's headers within [`HEADER_TIMEOUT`]. If the presenter
//! reads bodies, the body must follow within [`BODY_TIMEOUT`]. The connection
//! is closed after one answer (no keep-alive).
//!
//! So a client holds a slot for at most the two timeouts together, plus the
//! time its answer takes. For a request that `admit` refused, that time
//! includes no fetch of the material. A local process can still deny the run
//! its token by holding every slot.
//!
//! A body is at most [`LISTENER_BODY_MAX_BYTES`]. One announced larger is
//! refused before any of it is read. One that turns out larger is refused as
//! soon as it passes the cap.
//!
//! # What it answers with
//!
//! For an admitted request, the material is the run's live hold on the
//! credential, exactly as the helper socket reads it. Valid material is served
//! as held. Lapsed material is refreshed from the source the host chose, one
//! refresh at a time per credential. A failed refresh reaches the presenter as
//! `material_error`, so its answer can say why.
//!
//! A client that closes its side while a refresh runs does not cancel it
//! (`half_close`). Its answer is computed, the refreshed material is adopted,
//! and only the write to the closed client fails.
//!
//! [`PresenterDecl::listener`]: hplugin::credential::PresenterDecl::listener
//! [`CredentialTeardown`]: crate::engine::credential::CredentialTeardown

use crate::engine::live_credential::LiveCredential;
use anyhow::Context as _;
use hmodel::htaddr::Addr;
use hplugin::credential::{
    Admission, LISTENER_BODY_MAX_BYTES, ListenerHandle, RENDERED_MAX_BYTES, ServeRequest,
    ServeResponse,
};
use http_body_util::BodyExt as _;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use std::collections::BTreeMap;
use std::convert::Infallible;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Connections served at once per listener, which bounds the descriptors a
/// local process can make this one hold.
pub(crate) const MAX_CONNECTIONS: usize = 32;
/// How long a connection may take to send a request's headers.
pub(crate) const HEADER_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a request may take to send its body once its headers are in,
/// for a presenter that reads one.
pub(crate) const BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// What one listener holds to; [`Limits::DEFAULT`] but in its tests.
#[derive(Debug, Clone, Copy)]
struct Limits {
    connections: usize,
    header_timeout: Duration,
    body_timeout: Duration,
}

impl Limits {
    const DEFAULT: Self = Self {
        connections: MAX_CONNECTIONS,
        header_timeout: HEADER_TIMEOUT,
        body_timeout: BODY_TIMEOUT,
    };
}

/// One credential's presentation names two presenters that each serve a
/// listener. A presentation has at most one, so the second is refused:
/// otherwise it would silently replace the first.
#[derive(Debug, thiserror::Error)]
#[error(
    "credential {addr} is presented through two presenters that each serve a listener \
     (`{first}` and `{second}`); a presentation may name at most one"
)]
pub(crate) struct TwoListeners {
    pub(crate) addr: Addr,
    pub(crate) first: String,
    pub(crate) second: String,
}

/// The one presenter among `owners` (those of a presentation's calls that
/// serve a listener) that gets one, refused when there are two.
pub(crate) fn listener_owner<'a>(
    addr: &Addr,
    mut owners: impl Iterator<Item = &'a str>,
) -> Result<Option<&'a str>, TwoListeners> {
    let Some(first) = owners.next() else {
        return Ok(None);
    };
    match owners.next() {
        None => Ok(Some(first)),
        Some(second) => Err(TwoListeners {
            addr: addr.clone(),
            first: first.to_string(),
            second: second.to_string(),
        }),
    }
}

/// What the listener needs from the engine. A trait so it can be driven in a
/// unit test without one.
///
/// A presenter that never answers holds its connection, and so one slot,
/// until the connection or the run ends: either drops the call.
#[async_trait::async_trait]
pub(crate) trait ListenerHost: Send + Sync + 'static {
    /// Judge one request, with no material, through the presenter registered
    /// as `component`.
    async fn admit(&self, component: &str, req: &ServeRequest) -> anyhow::Result<Admission>;
    /// Answer one admitted request, through the presenter registered as
    /// `component`.
    async fn serve(&self, component: &str, req: &ServeRequest) -> anyhow::Result<ServeResponse>;
}

/// What one listener answers for.
pub(crate) struct NewListener {
    pub(crate) addr: Addr,
    /// The presenter that answers it.
    pub(crate) component: String,
    /// Its slice of the declaration.
    pub(crate) config: serde_json::Value,
    /// The request headers it is handed, by name.
    pub(crate) headers: Vec<String>,
    /// Whether it is handed the request body.
    pub(crate) body: bool,
    /// The presenter's remedy for a consumer that cannot reach it
    /// ([`ListenerDecl::unreachable_hint`](hplugin::credential::ListenerDecl::unreachable_hint)).
    pub(crate) unreachable_hint: String,
    /// The run's hold on the material, shared with the run's timer.
    pub(crate) live: Arc<LiveCredential>,
}

struct Entry {
    addr: Addr,
    component: String,
    config: serde_json::Value,
    /// Lowercased.
    headers: Vec<String>,
    body: bool,
    live: Arc<LiveCredential>,
    /// Minted at bind, handed to `present` and to every `serve`.
    secret: String,
    /// `127.0.0.1:<port>`: the one `Host` a request may name.
    authority: String,
    /// Set when the run's teardown begins: nothing is answered after it.
    closed: AtomicBool,
}

impl Entry {
    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

/// One credential's listener. Dropping it stops it answering at once, aborts
/// the accept task and every connection, and releases the port.
pub(crate) struct CredentialListener {
    local: SocketAddr,
    /// Read only by the warning a runner draws, so not in the shared entry.
    unreachable_hint: String,
    entry: Arc<Entry>,
    task: tokio::task::JoinHandle<()>,
}

impl std::fmt::Debug for CredentialListener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialListener")
            .field("local", &self.local)
            .finish_non_exhaustive()
    }
}

impl CredentialListener {
    /// Bind `127.0.0.1` on a port the kernel picks and start answering.
    pub(crate) fn bind(new: NewListener, host: Arc<dyn ListenerHost>) -> anyhow::Result<Self> {
        Self::bind_limited(new, host, Limits::DEFAULT)
    }

    /// [`bind`](Self::bind), held to `limits`.
    fn bind_limited(
        new: NewListener,
        host: Arc<dyn ListenerHost>,
        limits: Limits,
    ) -> anyhow::Result<Self> {
        let std = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).with_context(|| {
            format!(
                "bind a listener on 127.0.0.1 for credential {} (presenter `{}`)",
                new.addr, new.component
            )
        })?;
        std.set_nonblocking(true)
            .context("make the credential listener non-blocking")?;
        let listener = tokio::net::TcpListener::from_std(std)
            .context("register the credential listener with the runtime")?;
        let local = listener
            .local_addr()
            .context("read the credential listener's address")?;
        let entry = Arc::new(Entry {
            addr: new.addr,
            component: new.component,
            config: new.config,
            headers: new.headers.iter().map(|h| h.to_ascii_lowercase()).collect(),
            body: new.body,
            live: new.live,
            // 244 random bits: two v4 UUIDs, from the OS's generator.
            secret: format!(
                "{}{}",
                uuid::Uuid::new_v4().simple(),
                uuid::Uuid::new_v4().simple()
            ),
            authority: local.to_string(),
            closed: AtomicBool::new(false),
        });
        let task = tokio::spawn(accept(listener, Arc::clone(&entry), host, limits));
        Ok(Self {
            local,
            unreachable_hint: new.unreachable_hint,
            entry,
            task,
        })
    }

    /// `127.0.0.1:<port>`.
    pub(crate) fn address(&self) -> String {
        self.local.to_string()
    }

    /// What the presenter is handed: the address and the secret.
    pub(crate) fn handle(&self) -> ListenerHandle {
        ListenerHandle {
            address: self.address(),
            secret: self.entry.secret.clone(),
        }
    }

    /// The credential it answers for.
    pub(crate) fn credential(&self) -> &Addr {
        &self.entry.addr
    }

    /// The presenter component that answers it.
    pub(crate) fn component(&self) -> &str {
        &self.entry.component
    }

    /// The address it is bound to: `127.0.0.1:<port>`.
    pub(crate) fn local(&self) -> SocketAddr {
        self.local
    }

    /// The presenter's remedy for a consumer that cannot reach it; empty
    /// when it declared none.
    pub(crate) fn unreachable_hint(&self) -> &str {
        &self.unreachable_hint
    }
}

impl Drop for CredentialListener {
    fn drop(&mut self) {
        // At once, before the abort lands at the task's next poll: a request
        // already accepted is refused from here on, and starts no refresh.
        self.entry.closed.store(true, Ordering::Release);
        self.task.abort();
    }
}

async fn accept(
    listener: tokio::net::TcpListener,
    entry: Arc<Entry>,
    host: Arc<dyn ListenerHost>,
    limits: Limits,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(limits.connections));
    // Owned here, so aborting this task aborts every connection with it.
    let mut conns = tokio::task::JoinSet::new();
    loop {
        let Ok(slot) = Arc::clone(&slots).acquire_owned().await else {
            return;
        };
        while conns.try_join_next().is_some() {}
        let stream = match listener.accept().await {
            Ok((stream, _)) => stream,
            Err(e) => {
                // Most likely out of descriptors. Without the sleep, this loop
                // would spin.
                tracing::debug!(error = %e, "credential listener: accept failed");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let (entry, host) = (Arc::clone(&entry), Arc::clone(&host));
        conns.spawn(async move {
            let service = hyper::service::service_fn(move |req| {
                let (entry, host) = (Arc::clone(&entry), Arc::clone(&host));
                async move {
                    Ok::<_, Infallible>(
                        answer(req, &entry, host.as_ref(), limits.body_timeout).await,
                    )
                }
            });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(hyper_util::rt::TokioTimer::new())
                .header_read_timeout(limits.header_timeout)
                // A client that closes while its answer waits on a refresh must
                // not cancel the refresh. Otherwise the next client would start
                // it again and close again, and no refresh would ever finish.
                .half_close(true)
                // One answer per connection: an idle client holds no slot.
                .keep_alive(false)
                .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "credential listener: connection");
            }
            drop(slot);
        });
    }
}

async fn answer(
    req: hyper::Request<Incoming>,
    entry: &Entry,
    host: &dyn ListenerHost,
    body_timeout: Duration,
) -> hyper::Response<Full<Bytes>> {
    let (parts, body) = req.into_parts();
    let response = answer_inner(&parts, body, entry, host, body_timeout).await;
    tracing::debug!(
        credential = %entry.addr,
        presenter = %entry.component,
        method = %parts.method,
        path = parts.uri.path(),
        status = response.status().as_u16(),
        "credential listener: answered"
    );
    response
}

async fn answer_inner(
    req: &hyper::http::request::Parts,
    body: Incoming,
    entry: &Entry,
    host: &dyn ListenerHost,
    body_timeout: Duration,
) -> hyper::Response<Full<Bytes>> {
    if entry.is_closed() {
        return ended(entry);
    }
    if let Some(named) = foreign_host(req, entry) {
        tracing::warn!(
            credential = %entry.addr,
            presenter = %entry.component,
            host = %named,
            "credential listener: refused a request naming another host (a web page rebinding \
             its name to 127.0.0.1, or a misdirected client)"
        );
        return plain(
            hyper::StatusCode::FORBIDDEN,
            &format!(
                "heph: credential {}: this listener answers only requests to Host {}, and this \
                 one named {named}: a request through another name (a web page that rebound \
                 its name to 127.0.0.1) is refused",
                entry.addr, entry.authority
            ),
        );
    }
    let body = if entry.body {
        match read_body(body, body_timeout).await {
            Ok(b) => b,
            Err((status, why)) => return plain(status, &why),
        }
    } else {
        Vec::new()
    };
    let request = ServeRequest {
        body,
        ..forwarded(req, entry)
    };
    // The presenter judges the request before any material is fetched for
    // it: a refused one starts no refresh, and gives its slot back at once.
    let admission = host.admit(&entry.component, &request).await;
    // The run may have ended while the presenter judged: no refresh starts
    // for it.
    if entry.is_closed() {
        return ended(entry);
    }
    let refused = match admission {
        Ok(Admission::Admit) => None,
        Ok(Admission::Refuse(r)) => Some(response(r, &entry.component)),
        Err(e) => Some(Err(e)),
    };
    if let Some(refused) = refused {
        return refused.unwrap_or_else(|e| presenter_failed(entry, &e));
    }
    let (material, material_error) = match entry.live.current().await {
        Ok(m) => (Some(m), None),
        Err(e) => (None, Some(format!("{e:#}"))),
    };
    // The run may have ended while the material was fetched.
    if entry.is_closed() {
        return ended(entry);
    }
    let served = host
        .serve(
            &entry.component,
            &ServeRequest {
                material,
                material_error,
                ..request
            },
        )
        .await;
    // The answer holds the material, so it is not sent once the run ended.
    if entry.is_closed() {
        return ended(entry);
    }
    served
        .and_then(|r| response(r, &entry.component))
        .unwrap_or_else(|e| presenter_failed(entry, &e))
}

/// The 500 for a presenter that failed to judge or to answer, or answered
/// what is no HTTP response.
fn presenter_failed(entry: &Entry, e: &anyhow::Error) -> hyper::Response<Full<Bytes>> {
    failure(&format!(
        "heph: credential {} (presenter `{}`): {e:#}",
        entry.addr, entry.component
    ))
}

/// The host a request names, when it is not the listener's own address. The
/// name comes from the `Host` header or from the authority of an absolute
/// request target. A request without a `Host` also counts as foreign.
fn foreign_host(req: &hyper::http::request::Parts, entry: &Entry) -> Option<String> {
    let header = req.headers.get(hyper::header::HOST);
    let named = match header {
        Some(h) if h.as_bytes() == entry.authority.as_bytes() => None,
        Some(h) => Some(String::from_utf8_lossy(h.as_bytes()).into_owned()),
        None => Some("no host".to_string()),
    };
    named.or_else(|| {
        req.uri
            .authority()
            .filter(|a| a.as_str() != entry.authority)
            .map(|a| a.as_str().to_string())
    })
}

/// The request body, at most [`LISTENER_BODY_MAX_BYTES`] and within
/// `timeout`; the host's refusal otherwise (413, 408, 400). A body whose
/// announced length is over the cap is refused before any of it is read.
async fn read_body(
    body: Incoming,
    timeout: Duration,
) -> Result<Vec<u8>, (hyper::StatusCode, String)> {
    use hyper::body::Body as _;
    let too_large = || {
        (
            hyper::StatusCode::PAYLOAD_TOO_LARGE,
            format!("heph: a request body is at most {LISTENER_BODY_MAX_BYTES} bytes"),
        )
    };
    // `Content-Length`, as hyper parsed it.
    if usize::try_from(body.size_hint().lower()).map_or(true, |n| n > LISTENER_BODY_MAX_BYTES) {
        return Err(too_large());
    }
    let limited = http_body_util::Limited::new(body, LISTENER_BODY_MAX_BYTES);
    match tokio::time::timeout(timeout, limited.collect()).await {
        Ok(Ok(collected)) => Ok(collected.to_bytes().to_vec()),
        Ok(Err(e)) if e.is::<http_body_util::LengthLimitError>() => Err(too_large()),
        Ok(Err(e)) => Err((
            hyper::StatusCode::BAD_REQUEST,
            format!("heph: reading the request body: {e}"),
        )),
        Err(_) => Err((
            hyper::StatusCode::REQUEST_TIMEOUT,
            format!(
                "heph: the request body did not arrive within {}ms",
                timeout.as_millis()
            ),
        )),
    }
}

/// The answer once the run's teardown began.
fn ended(entry: &Entry) -> hyper::Response<Full<Bytes>> {
    plain(
        hyper::StatusCode::SERVICE_UNAVAILABLE,
        &format!(
            "heph: credential {}: the run it was presented to has ended",
            entry.addr
        ),
    )
}

/// What the request carries that the presenter is handed: no material yet.
fn forwarded(req: &hyper::http::request::Parts, entry: &Entry) -> ServeRequest {
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    for name in &entry.headers {
        let values: Vec<String> = req
            .headers
            .get_all(name.as_str())
            .iter()
            .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
            .collect();
        if !values.is_empty() {
            headers.insert(name.clone(), values.join(", "));
        }
    }
    ServeRequest {
        method: req.method.as_str().to_string(),
        path: req.uri.path().to_string(),
        query: req.uri.query().map(str::to_string),
        headers,
        body: Vec::new(),
        secret: entry.secret.clone(),
        material: None,
        material_error: None,
        config: entry.config.clone(),
    }
}

/// The presenter's answer as an HTTP response, refused when it is not one.
fn response(r: ServeResponse, component: &str) -> anyhow::Result<hyper::Response<Full<Bytes>>> {
    if r.body.len() > RENDERED_MAX_BYTES {
        anyhow::bail!(
            "presenter `{component}` answered {} bytes, over the {RENDERED_MAX_BYTES}-byte bound",
            r.body.len()
        );
    }
    let mut builder = hyper::Response::builder().status(r.status);
    for (name, value) in &r.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
        .body(Full::new(Bytes::from(r.body)))
        .with_context(|| format!("presenter `{component}` answered an invalid HTTP response"))
}

fn failure(message: &str) -> hyper::Response<Full<Bytes>> {
    plain(hyper::StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// The host's own answer: `message` as text.
fn plain(status: hyper::StatusCode, message: &str) -> hyper::Response<Full<Bytes>> {
    let mut r = hyper::Response::new(Full::new(Bytes::from(format!("{message}\n"))));
    *r.status_mut() = status;
    r
}

#[cfg(test)]
#[path = "credential_listener_tests.rs"]
mod tests;
