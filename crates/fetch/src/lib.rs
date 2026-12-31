//! Downloading a URL whose body may be large.
//!
//! reqwest's default client bounds the **whole** request, body included, by
//! 30s, so a tens-of-MB artifact on a slow-but-healthy link fails on every
//! attempt. [`Fetcher`] bounds the connect and each read instead: a transfer
//! that keeps making progress finishes however long it takes, and a stalled one
//! still fails.
//!
//! [`Fetcher::get_async`] runs on the caller's tokio runtime, and dropping its
//! future stops the transfer and closes the connection. The blocking client
//! offers only the total bound, so the blocking entry points ([`Fetcher::get`],
//! [`get`], [`get_sha256`]) run that same future on a runtime of their own.

#[cfg(any(feature = "zstd", feature = "gzip"))]
pub mod decompress;
mod per_url;
pub mod progress;

pub use per_url::{CredentialHeaders, HeaderSource, HeadersFuture};

use std::future::Future;
use std::io::{Read, Write};
use std::time::Duration;

use anyhow::Context;
use reqwest::StatusCode;
use sha2::{Digest, Sha256};

/// Timeouts for a download. See the crate docs for why there is no total one.
#[derive(Debug, Clone, Copy)]
pub struct Fetcher {
    /// Bound on establishing the connection.
    pub connect_timeout: Duration,
    /// Bound on a single read making no progress.
    pub read_timeout: Duration,
}

impl Default for Fetcher {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(30),
            read_timeout: Duration::from_secs(60),
        }
    }
}

impl Fetcher {
    /// GET `url` and stream its body into `w`, returning the number of bytes
    /// written. `on_content_length` is called once with the announced body size,
    /// when the server sends one, before any byte reaches `w`.
    ///
    /// Blocks the calling thread. The request runs on a dedicated thread with its
    /// own runtime, so this is safe to call from within an async runtime, where a
    /// nested `block_on` would panic. It also needs no reactor from the caller,
    /// which a plugin cdylib does not have.
    pub fn get(
        &self,
        url: &str,
        w: &mut (impl Write + Send),
        on_content_length: impl FnOnce(u64) + Send,
    ) -> anyhow::Result<u64> {
        block_on_own_runtime(url, self.get_async(url, w, on_content_length))
    }

    /// [`get`](Self::get) on the caller's tokio runtime, which must have IO
    /// and time enabled. Dropping the future abandons the transfer and closes
    /// its connection.
    ///
    /// `w` is written synchronously, one received chunk at a time, on whichever
    /// worker polls the future.
    pub async fn get_async(
        &self,
        url: &str,
        w: &mut (impl Write + Send),
        on_content_length: impl FnOnce(u64) + Send,
    ) -> anyhow::Result<u64> {
        let mut body = self.open(url).await?;
        if let Some(len) = body.content_length() {
            on_content_length(len);
        }
        let mut written = 0u64;
        while let Some(chunk) = body.chunk().await? {
            w.write_all(&chunk)
                .with_context(|| format!("write body of {}", redact_url(url)))?;
            written += chunk.len() as u64;
        }
        w.flush()
            .with_context(|| format!("write body of {}", redact_url(url)))?;
        Ok(written)
    }

    /// GET `url` and return its body, which the caller must still read. It runs
    /// on the caller's tokio runtime, which must have IO and time enabled.
    ///
    /// The answer must be the file: a 200, or a 206 when
    /// [`RequestOptions::headers`] sets a `Range`. Any other answer is an error,
    /// and so is a redirect that cannot be followed. [`http_status`] reads the
    /// status from the error.
    ///
    /// Dropping the [`Body`] stops the transfer and closes its connection.
    ///
    /// Use this to write the body somewhere other than on the polling worker.
    /// [`get_async`](Self::get_async) writes each chunk on that worker.
    pub async fn open<'u>(&self, url: &'u str) -> anyhow::Result<Body<'u>> {
        self.open_with(url, RequestOptions::default()).await
    }

    /// [`open`](Self::open), sending what `opts` adds to the request.
    ///
    /// Only the origin of `url` gets `opts.auth`. A redirect to another host,
    /// port or scheme drops it. For example, a release asset may redirect to
    /// the signed URL of a CDN, and that CDN must not get the credential. For
    /// [`Auth::Basic`], reqwest itself removes `Authorization` on such a hop.
    ///
    /// Every hop gets `opts.headers`. They hold no secret, because
    /// [`check_header`] refuses the headers that carry one.
    pub async fn open_with<'u>(
        &self,
        url: &'u str,
        opts: RequestOptions<'_>,
    ) -> anyhow::Result<Body<'u>> {
        self.open_from(&reqwest::Client::builder, url, opts).await
    }

    /// [`open_with`](Self::open_with), with each client built from `base`. A
    /// test sets a proxy there, because all tests of a process share its
    /// environment.
    async fn open_from<'u>(
        &self,
        base: &(dyn Fn() -> reqwest::ClientBuilder + Sync),
        url: &'u str,
        opts: RequestOptions<'_>,
    ) -> anyhow::Result<Body<'u>> {
        let ranged = opts
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("range"));
        let get = || format!("GET {}", redact_url(url));
        let basic = match opts.auth {
            None => None,
            Some(Auth::Basic(basic)) => Some(basic),
            Some(Auth::PerUrl(source)) => {
                let connect =
                    |direct| self.client(base(), reqwest::redirect::Policy::none(), direct);
                let mut got = per_url::follow(connect, url, opts.headers, source).await?;
                if let Err(mut err) = check_status(&got.resp, ranged) {
                    if got.sent.is_none() {
                        let mut answered_by = got.resp.url().clone();
                        strip_secrets(&mut answered_by);
                        err.answered_by = Some(answered_by.into());
                    }
                    err.code = per_url::error_code(&mut got, per_url::CODE_TIMEOUT).await;
                    return Err(err).with_context(get);
                }
                return Ok(Body {
                    url,
                    resp: got.resp,
                });
            }
        };
        // Basic auth to a loopback host may be in clear text, so it must not go
        // through a proxy, which would send it off the machine.
        //
        // reqwest sets the proxy for a whole client and follows the redirects
        // itself. So a redirect to another host uses no proxy either, but that
        // request carries no credential.
        let direct = basic.is_some() && reqwest::Url::parse(url).is_ok_and(|u| is_loopback(&u));
        let client = self.client(base(), reqwest::redirect::Policy::default(), direct)?;
        let mut req = client.get(url);
        for (name, value) in opts.headers {
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some(auth) = basic {
            req = req.basic_auth(&auth.username, Some(&auth.password));
        }
        let resp = req.send().await.map_err(scrub).with_context(get)?;
        if let Err(mut err) = check_status(&resp, ranged) {
            // With basic auth, the server may repeat the password in the body.
            if opts.refusal_code && basic.is_none() && matches!(err.status(), 401 | 403) {
                let mut got = per_url::Followed { resp, sent: None };
                err.code = per_url::error_code(&mut got, per_url::CODE_TIMEOUT).await;
            }
            return Err(err).with_context(get);
        }
        Ok(Body { url, resp })
    }

    /// A client built from `base`. With `direct`, it uses no proxy.
    fn client(
        &self,
        base: reqwest::ClientBuilder,
        redirects: reqwest::redirect::Policy,
        direct: bool,
    ) -> anyhow::Result<reqwest::Client> {
        let base = if direct { base.no_proxy() } else { base };
        base.connect_timeout(self.connect_timeout)
            .read_timeout(self.read_timeout)
            .user_agent(user_agent())
            .redirect(redirects)
            // The caller must get the body as the server sent it. reqwest
            // decodes an encoding by default as soon as any crate in the build
            // enables its feature, so turn off every one.
            .no_gzip()
            .no_brotli()
            .no_deflate()
            .no_zstd()
            .build()
            .context("build download client")
    }
}

/// What a GET sends beyond its URL. See [`Fetcher::open_with`].
#[derive(Debug, Default, Clone, Copy)]
pub struct RequestOptions<'a> {
    /// The identity of the request. Only the origin of the URL gets it.
    pub auth: Option<Auth<'a>>,
    /// Extra request headers, each already accepted by [`check_header`]. One
    /// named `User-Agent` replaces [`user_agent`].
    pub headers: &'a [(String, String)],
    /// Whether to read [`StatusError::code`] from the body of a 401 or 403, when
    /// the request has no `auth`. It is off by default, because the caller then
    /// waits for that body.
    pub refusal_code: bool,
}

/// How a request authenticates. See [`RequestOptions::auth`].
#[derive(Clone, Copy)]
pub enum Auth<'a> {
    /// HTTP basic auth.
    Basic(&'a BasicAuth),
    /// Headers that the source makes for the URL of each request.
    PerUrl(&'a dyn HeaderSource),
}

impl std::fmt::Debug for Auth<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Basic(auth) => f.debug_tuple("Basic").field(auth).finish(),
            Self::PerUrl(_) => f.write_str("PerUrl(..)"),
        }
    }
}

/// Whether the host of `url` is `localhost` or a loopback address. A credential
/// for such a host may go without TLS, but never through a proxy.
pub fn is_loopback(url: &reqwest::Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || address
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The `User-Agent` every download sends: `heph/<version>`. Some servers
/// refuse a request with none (GitHub's API answers 403), and reqwest sets
/// none of its own.
pub fn user_agent() -> String {
    format!("heph/{}", hcore::version::current())
}

/// Headers a caller may not set through [`RequestOptions::headers`], and why.
/// The first ones carry secrets. A header set there is ordinary configuration:
/// a credential in it would be written in a BUILD file and hashed into a key.
/// The rest frame the request, which is the client's job.
const REFUSED_HEADERS: &[(&str, &str)] = &[
    (
        "authorization",
        "it carries a credential; declare `credentials` instead",
    ),
    (
        "proxy-authorization",
        "it carries a credential; declare `credentials` instead",
    ),
    (
        "cookie",
        "it carries a credential; declare `credentials` instead",
    ),
    ("host", "the client derives it from the url"),
    ("content-length", "the client sets it"),
    ("transfer-encoding", "the client sets it"),
    ("connection", "the client manages the connection"),
];

/// Accept `name: value` as an extra request header, or say why not: a name or
/// value HTTP cannot carry, or a header in the refused set. Returns the name
/// lowercased, the one spelling two declarations of the same header share.
///
/// Never quotes `value`: an author who put a token in one anyway should not
/// find it copied into an error.
pub fn check_header(name: &str, value: &str) -> anyhow::Result<String> {
    let parsed = reqwest::header::HeaderName::from_bytes(name.as_bytes())
        .map_err(|_e| anyhow::anyhow!("{name:?} is not a valid HTTP header name"))?;
    let lower = parsed.as_str();
    if let Some((_, why)) = REFUSED_HEADERS.iter().find(|(n, _)| *n == lower) {
        anyhow::bail!("header {name:?} cannot be set here: {why}");
    }
    reqwest::header::HeaderValue::from_str(value).map_err(|_e| {
        anyhow::anyhow!("the value of header {name:?} holds bytes an HTTP header cannot carry")
    })?;
    Ok(lower.to_string())
}

use hcore::redact::strip_secrets;
pub use hcore::redact::{redact_url, redact_urls};

/// A reqwest error with its URL redacted: reqwest prints the URL it failed on,
/// which after a redirect is the target's (a release asset's CDN URL, signed in
/// its query), not the one the caller asked for.
fn scrub(mut err: reqwest::Error) -> reqwest::Error {
    if let Some(url) = err.url_mut() {
        strip_secrets(url);
    }
    err
}

/// The server answered with something other than the file.
/// [`status_error`] finds this error in a chain.
///
/// Every failure that comes from a status is a `StatusError`. So a
/// [`reqwest::Error`] in a chain is always a transport error.
#[derive(Debug)]
pub struct StatusError {
    status: StatusCode,
    /// The text to print. Its URL is redacted.
    message: String,
    reason: Option<&'static str>,
    code: Option<String>,
    answered_by: Option<String>,
}

impl StatusError {
    pub fn status(&self) -> u16 {
        self.status.as_u16()
    }

    /// Why the answer is not the file. `None` for a 4xx or 5xx, whose status
    /// says it.
    pub fn reason(&self) -> Option<&'static str> {
        self.reason
    }

    /// The error code from the server's answer, if it is a plain word. A request
    /// with [`Auth::PerUrl`] reads it from any answer. For a request with no
    /// auth, [`RequestOptions::refusal_code`] reads it from a 401 or 403.
    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }

    /// The redacted URL that answered, when that request did not carry the
    /// credential. This happens when an [`Auth::PerUrl`] request is redirected
    /// to another origin.
    pub fn answered_by(&self) -> Option<&str> {
        self.answered_by.as_deref()
    }
}

impl std::fmt::Display for StatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StatusError {}

/// Whether `resp` holds the file, as [`Fetcher::open`] defines it. `ranged` says
/// that the request asked for a range, which a server may ignore and answer
/// with a 200.
fn check_status(resp: &reqwest::Response, ranged: bool) -> Result<(), StatusError> {
    let status = resp.status();
    if status == StatusCode::OK || (ranged && status == StatusCode::PARTIAL_CONTENT) {
        return Ok(());
    }
    let (message, reason) = match resp.error_for_status_ref() {
        // A 4xx or 5xx. The message of reqwest quotes the server's reason.
        Err(err) => (scrub(err).to_string(), None),
        Ok(_) => {
            let why = match status {
                StatusCode::PARTIAL_CONTENT => {
                    "a part of the file, though the request set no `Range`"
                }
                StatusCode::NOT_MODIFIED => "not the file",
                s if s.is_redirection() => {
                    "a redirect with no usable `Location`, not the file; check the url's host"
                }
                _ => "not the file",
            };
            let mut url = resp.url().clone();
            strip_secrets(&mut url);
            let message = format!("the server answered HTTP {status} for url ({url}): {why}");
            (message, Some(why))
        }
    };
    Err(StatusError {
        status,
        message,
        reason,
        code: None,
        answered_by: None,
    })
}

/// Find the [`StatusError`] in the error chain that [`Fetcher::open`] returns.
/// `None` when the download failed in another way.
pub fn status_error(err: &anyhow::Error) -> Option<&StatusError> {
    err.chain().find_map(|e| e.downcast_ref::<StatusError>())
}

fn status_of(err: &anyhow::Error) -> Option<StatusCode> {
    status_error(err).map(|e| e.status)
}

/// The HTTP status a failed download was answered with, if the failure was a
/// status at all (rather than a connection, timeout or write error): read off
/// the error chain [`Fetcher::open`] returns.
pub fn http_status(err: &anyhow::Error) -> Option<u16> {
    status_of(err).map(|s| s.as_u16())
}

/// Why a request failed, in a few words that name no url: `HTTP 503`,
/// `timed out`. `None` when the failure is not the request's (writing the
/// body, for one).
pub fn failure_words(err: &anyhow::Error) -> Option<String> {
    if let Some(status) = http_status(err) {
        return Some(format!("HTTP {status}"));
    }
    let e = err
        .chain()
        .find_map(|e| e.downcast_ref::<reqwest::Error>())?;
    let words = if e.is_timeout() {
        "timed out"
    } else if e.is_connect() {
        "could not connect"
    } else if e.is_body() || e.is_decode() {
        "the connection was cut off"
    } else {
        "the request failed"
    };
    Some(words.to_owned())
}

/// Whether a failed download is worth trying again: the server answered 5xx or
/// 429, or the request failed before an answer (connect, timeout, a body cut
/// short). Any other status is the server's answer and stays an error, and so
/// does a failure on our side (writing the body, building the client), which
/// carries no transport error.
pub fn is_transient(err: &anyhow::Error) -> bool {
    if let Some(s) = status_of(err) {
        return s.is_server_error() || s == StatusCode::TOO_MANY_REQUESTS;
    }
    err.chain()
        .filter_map(|e| e.downcast_ref::<reqwest::Error>())
        .any(|e| e.is_connect() || e.is_timeout() || e.is_request() || e.is_body())
}

/// A username and password sent as HTTP basic auth. See [`Fetcher::open_with`].
pub struct BasicAuth {
    pub username: String,
    pub password: String,
}

/// Prints neither field: an auth value that reaches a log or an error chain
/// through `{:?}` would put the secret there, and a username is material too
/// (GitHub takes a token as one).
impl std::fmt::Debug for BasicAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BasicAuth(<redacted>)")
    }
}

/// The body of a successful GET, read one received chunk at a time. See
/// [`Fetcher::open`].
#[derive(Debug)]
pub struct Body<'u> {
    url: &'u str,
    resp: reqwest::Response,
}

impl Body<'_> {
    /// The body size the server announced, if it sent one.
    pub fn content_length(&self) -> Option<u64> {
        self.resp.content_length()
    }

    /// The `Content-Encoding` that the server declares, unless it is `identity`.
    /// The body is not decoded.
    pub fn content_encoding(&self) -> Option<&str> {
        let value = self.resp.headers().get(reqwest::header::CONTENT_ENCODING)?;
        let value = value.to_str().ok()?.trim();
        // Messages quote the value, so a very long one counts as none.
        let named = (1..=64).contains(&value.len()) && !value.eq_ignore_ascii_case("identity");
        named.then_some(value)
    }

    /// The next chunk of the body, or `None` once it has ended. Each read is
    /// bounded by the [`Fetcher`]'s `read_timeout`.
    ///
    /// Cancel-safe: dropping the future before it resolves loses no bytes;
    /// `plugin-http`'s download `select!`s on it.
    pub async fn chunk(&mut self) -> anyhow::Result<Option<bytes::Bytes>> {
        let url = self.url;
        self.resp
            .chunk()
            .await
            .map_err(scrub)
            .with_context(|| format!("download {}", redact_url(url)))
    }
}

/// Run a download future to completion from blocking code.
///
/// The future runs on a dedicated thread with its own runtime, so this is safe
/// to call from within an async runtime, where a nested `block_on` would panic.
/// It also needs no reactor from the caller, which a plugin cdylib does not have.
fn block_on_own_runtime<T: Send>(
    url: &str,
    fut: impl Future<Output = anyhow::Result<T>> + Send,
) -> anyhow::Result<T> {
    std::thread::scope(|s| {
        s.spawn(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build download runtime")?
                .block_on(fut)
        })
        .join()
        .map_err(|_e| anyhow::anyhow!("download thread for {} panicked", redact_url(url)))?
    })
}

/// [`Fetcher::get`] with the default timeouts, ignoring the content length.
pub fn get(url: &str, w: &mut (impl Write + Send)) -> anyhow::Result<u64> {
    Fetcher::default().get(url, w, |_| {})
}

/// [`get`], also returning the lowercase hex SHA-256 of the body. The hash is
/// computed as the body streams into `w`, so a large artifact can be checked
/// against a pinned checksum without holding it in memory or reading it back.
pub fn get_sha256(url: &str, w: &mut (impl Write + Send)) -> anyhow::Result<String> {
    block_on_own_runtime(url, get_sha256_async(url, w))
}

/// [`get_sha256`] on the caller's tokio runtime; see [`Fetcher::get_async`].
pub async fn get_sha256_async(url: &str, w: &mut (impl Write + Send)) -> anyhow::Result<String> {
    let mut hw = HashingWriter {
        inner: w,
        hasher: Sha256::new(),
    };
    Fetcher::default().get_async(url, &mut hw, |_| {}).await?;
    Ok(hex::encode(hw.hasher.finalize()))
}

/// The lowercase hex SHA-256 of everything left to read from `reader`, and how
/// many bytes that was. Streams in 256 KiB reads, so a large file is hashed
/// without being held in memory.
pub fn sha256_hex_of(reader: impl Read) -> std::io::Result<(String, u64)> {
    let mut hw = HashingWriter {
        inner: std::io::sink(),
        hasher: Sha256::new(),
    };
    let n = std::io::copy(
        &mut std::io::BufReader::with_capacity(256 * 1024, reader),
        &mut hw,
    )?;
    Ok((hex::encode(hw.hasher.finalize()), n))
}

/// Writes through to `inner`, hashing every byte that lands.
struct HashingWriter<W> {
    inner: W,
    hasher: Sha256,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(data)?;
        self.hasher.update(data.get(..n).unwrap_or(data));
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// A body being written into `W` and hashed as it lands: [`get_sha256`]'s
/// writing half, for a caller that receives the body ([`Fetcher::open`]) on
/// one thread and writes it on another.
///
/// It owns all of its state, so it can move into a short blocking job for each
/// batch of chunks and back out again, rather than one job holding a thread for
/// the whole transfer.
pub struct Sha256Writer<W> {
    hw: HashingWriter<W>,
}

impl<W> std::fmt::Debug for Sha256Writer<W> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sha256Writer").finish_non_exhaustive()
    }
}

impl<W: Write> Sha256Writer<W> {
    pub fn new(w: W) -> Self {
        Self {
            hw: HashingWriter {
                inner: w,
                hasher: Sha256::new(),
            },
        }
    }

    /// Write the next `chunks` of `url`'s body, in order, and flush them: when
    /// this returns they have reached `W`'s sink, not just its buffer, so a
    /// body that then stalls is on disk up to its last received byte.
    pub fn write_chunks(
        &mut self,
        url: &str,
        chunks: impl IntoIterator<Item = impl AsRef<[u8]>>,
    ) -> anyhow::Result<()> {
        for chunk in chunks {
            self.hw
                .write_all(chunk.as_ref())
                .with_context(|| format!("write body of {}", redact_url(url)))?;
        }
        self.hw
            .flush()
            .with_context(|| format!("write body of {}", redact_url(url)))
    }

    /// Flush what was written and return its lowercase hex SHA-256.
    pub fn finish(mut self, url: &str) -> anyhow::Result<String> {
        self.hw
            .flush()
            .with_context(|| format!("write body of {}", redact_url(url)))?;
        Ok(hex::encode(self.hw.hasher.finalize()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serve one HTTP response on a local port: headers announcing `len` body
    /// bytes, then `body` one byte every `gap`, then hold the connection open
    /// for `hold`. Returns the URL.
    fn serve_dribble(len: usize, body: &'static [u8], gap: Duration, hold: Duration) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "empty request");
            write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-length: {len}\r\nconnection: close\r\n\r\n"
            )
            .unwrap();
            for b in body {
                std::thread::sleep(gap);
                s.write_all(&[*b]).unwrap();
                s.flush().unwrap();
            }
            std::thread::sleep(hold);
        });
        format!("http://{addr}/plugin-go_linux_amd64.so")
    }

    fn fetcher(read_timeout: Duration) -> Fetcher {
        Fetcher {
            read_timeout,
            ..Fetcher::default()
        }
    }

    /// A transfer that takes far longer in total than the read timeout still
    /// completes, as long as every read makes progress. With a bound on the
    /// whole request, a large download fails on a slow link:
    /// https://github.com/hephbuild/heph/issues/463
    #[test]
    fn tolerates_slow_but_progressing_body() {
        let body: &[u8] = b"0123456789";
        let url = serve_dribble(body.len(), body, Duration::from_millis(100), Duration::ZERO);
        let mut out = Vec::new();
        let mut announced = None;
        // ~1s total, 400ms per read.
        let n = fetcher(Duration::from_millis(400))
            .get(&url, &mut out, |len| announced = Some(len))
            .unwrap();
        assert_eq!(out, body);
        assert_eq!(n, body.len() as u64);
        assert_eq!(announced, Some(body.len() as u64));
    }

    /// The streamed hash is the SHA-256 of exactly the bytes written.
    #[test]
    fn get_sha256_hashes_the_written_body() {
        let body: &[u8] = b"test";
        let url = serve_dribble(body.len(), body, Duration::ZERO, Duration::ZERO);
        let mut out = Vec::new();
        let got = get_sha256(&url, &mut out).unwrap();
        assert_eq!(out, body);
        // sha256("test")
        assert_eq!(
            got,
            "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08"
        );
    }

    /// FIPS 180-2 vectors: empty input, `abc`, and a million `a`s, which spans
    /// several 256 KiB reads and ends on a partial one.
    #[test]
    fn sha256_hex_of_matches_fixed_vectors() {
        assert_eq!(
            sha256_hex_of(&b""[..]).unwrap(),
            (
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".to_string(),
                0
            )
        );
        assert_eq!(
            sha256_hex_of(&b"abc"[..]).unwrap(),
            (
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".to_string(),
                3
            )
        );
        let million = vec![b'a'; 1_000_000];
        assert_eq!(
            sha256_hex_of(million.as_slice()).unwrap(),
            (
                "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0".to_string(),
                1_000_000
            )
        );
    }

    /// A body that stops arriving fails on the read timeout, and the error
    /// names the URL.
    #[test]
    fn fails_on_stalled_body_naming_the_url() {
        let url = serve_dribble(10, b"01", Duration::ZERO, Duration::from_secs(5));
        let mut out = Vec::new();
        let err = fetcher(Duration::from_millis(200))
            .get(&url, &mut out, |_| {})
            .expect_err("stalled body must time out");
        let msg = format!("{err:#}");
        assert!(msg.contains(&url), "{msg}");
    }

    /// reqwest prints the URL it failed on, which after a redirect is the
    /// redirect's target: a signed CDN URL, with its secret in the query. The
    /// error must show neither that query nor the query of the URL asked for.
    #[test]
    fn reqwest_error_url_query_stripped() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let answers: [&[u8]; 2] = [
                b"HTTP/1.1 302 Found\r\nlocation: /signed?X-Amz-Signature=s3cr3t-cdn\r\n\
                  content-length: 0\r\nconnection: close\r\n\r\n",
                b"HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            ];
            for answer in answers {
                let (mut s, _) = listener.accept().unwrap();
                let mut buf = [0u8; 4096];
                let _ = s.read(&mut buf).unwrap();
                s.write_all(answer).unwrap();
            }
        });
        let url = format!("http://{addr}/asset?token=s3cr3t-asked");
        let err = get(&url, &mut Vec::new()).expect_err("403 must fail");
        let msg = format!("{err:#}");
        assert!(!msg.contains("s3cr3t"), "a query reached the error: {msg}");
        assert!(
            msg.contains("/signed"),
            "keeps the path it failed on: {msg}"
        );
        assert!(msg.contains(&format!("http://{addr}/asset")), "{msg}");
        assert_eq!(http_status(&err), Some(403), "the status is still read");
    }

    /// An error status fails before any body is written.
    #[test]
    fn fails_on_error_status() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap();
            assert!(n > 0, "empty request");
            s.write_all(
                b"HTTP/1.1 404 Not Found\r\ncontent-length: 4\r\nconnection: close\r\n\r\nnope",
            )
            .unwrap();
        });
        let url = format!("http://{addr}/missing");
        let mut out = Vec::new();
        let err = get(&url, &mut out).expect_err("404 must fail");
        assert!(format!("{err:#}").contains("404"), "{err:#}");
        assert!(out.is_empty());
    }

    /// Serve `head` (status line and headers, no body) to one request.
    fn serve_status(head: String) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let _ = s.read(&mut buf).unwrap();
            write!(
                s,
                "{head}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            )
            .unwrap();
        });
        format!("http://{addr}/x")
    }

    /// Only a 5xx or a 429 is worth a retry. An unexpected success or redirect
    /// is an error too, but not a transient one.
    #[test]
    fn is_transient_by_status() {
        for (code, reason, want) in [
            (503, "Service Unavailable", true),
            (500, "Internal Server Error", true),
            (429, "Too Many Requests", true),
            (404, "Not Found", false),
            (403, "Forbidden", false),
            (202, "Accepted", false),
            (204, "No Content", false),
            (206, "Partial Content", false),
            (302, "Found", false),
            (304, "Not Modified", false),
        ] {
            let head = format!("HTTP/1.1 {code} {reason}");
            let err = get(&serve_status(head.clone()), &mut Vec::new()).expect_err(&head);
            assert_eq!(is_transient(&err), want, "{head}: {err:#}");
            assert_eq!(http_status(&err), Some(code), "{head}: {err:#}");
            assert_eq!(failure_words(&err), Some(format!("HTTP {code}")), "{head}");
        }
    }

    /// A refused connection retries; a failure writing the body does not.
    #[test]
    fn is_transient_by_failure_kind() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let err = get(&format!("http://{addr}/x"), &mut Vec::new()).expect_err("refused");
        assert!(is_transient(&err), "{err:#}");

        struct Full;
        impl Write for Full {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("disk full"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let url = serve_dribble(4, b"body", Duration::ZERO, Duration::ZERO);
        let err = get(&url, &mut Full).expect_err("write fails");
        assert!(!is_transient(&err), "{err:#}");
    }

    /// Batches written one after another hash as the whole body, and land in
    /// order.
    #[test]
    fn sha256_writer_hashes_across_batches() {
        let mut w = Sha256Writer::new(Vec::new());
        w.write_chunks("u", [&b"a"[..]]).unwrap();
        w.write_chunks("u", [&b"b"[..], &b"c"[..]]).unwrap();
        assert_eq!(w.hw.inner, b"abc");
        assert_eq!(
            w.finish("u").unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    /// `{:?}` of a credential prints neither half: `Selected` in plugin-http
    /// derives `Debug` around one.
    #[test]
    fn basic_auth_debug_prints_no_material() {
        let shown = format!(
            "{:?}",
            BasicAuth {
                username: "user-material".to_string(),
                password: "password-material".to_string(),
            }
        );
        assert!(!shown.contains("material"), "{shown}");
    }
}
