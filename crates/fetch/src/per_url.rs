//! A GET whose credential is a set of headers made for one URL, such as a
//! signature. Each redirect needs new headers.
//!
//! The headers go only to the origin of the declared URL: its scheme, host and
//! effective port. This module follows the redirects itself, because reqwest
//! removes `Authorization` on a hop to another origin but forwards every other
//! header.

use anyhow::Context;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::{Response, StatusCode, Url};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use crate::{is_loopback, redact_url, scrub};

/// The same limit as the default of reqwest.
const MAX_REDIRECTS: usize = 10;

/// What [`HeaderSource::headers`] returns.
pub type HeadersFuture<'a> =
    Pin<Box<dyn Future<Output = anyhow::Result<CredentialHeaders>> + Send + 'a>>;

/// Gives the credential headers of one GET.
pub trait HeaderSource: Send + Sync {
    /// The headers for a GET of `url`, which is absolute and exactly as sent.
    /// It is called just before each request to the origin of the declared URL,
    /// and never for another origin.
    ///
    /// An error ends the fetch without added context, so the error must name
    /// the credential.
    fn headers<'a>(&'a self, url: &'a str) -> HeadersFuture<'a>;
}

/// Headers that carry a credential. [`checked`](Self::checked) accepted each
/// one. `Debug` prints only their names.
#[derive(Clone)]
pub struct CredentialHeaders(HeaderMap);

impl std::fmt::Debug for CredentialHeaders {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// Why a credential may not set the header `name` (lowercase), or `None` when it
/// may.
///
/// A presenter must send no header that selects content. This list is only a
/// safety net for that rule, and its names and patterns belong to no vendor.
/// The list must never grow: a presenter that is already built may send any
/// header that is accepted here.
///
/// `REFUSED_HEADERS` is a separate list for the headers that a target sets. A
/// target may set some of the headers that are refused here.
fn refused(name: &str) -> Option<&'static str> {
    match name {
        "host"
        | "content-length"
        | "transfer-encoding"
        | "connection"
        | "keep-alive"
        | "te"
        | "trailer"
        | "upgrade"
        | "expect"
        | "proxy-authorization"
        | "proxy-connection" => Some("heph sets it itself"),
        "range" | "user-agent" | "prefer" | "forwarded" | "x-original-url" | "x-rewrite-url"
        | "cache-control" | "pragma" => Some(SELECTS_CONTENT),
        _ if ["accept", "if-", "x-forwarded-", "x-http-method"]
            .iter()
            .any(|p| name.starts_with(p))
            || name.ends_with("-range")
            || name.ends_with("-version") =>
        {
            Some(SELECTS_CONTENT)
        }
        _ => None,
    }
}

const SELECTS_CONTENT: &str =
    "it can change which content the server sends, and no cache key would say so";

/// Whether a request may carry only one header `name` (lowercase). Two would be
/// two identities, and the server would choose between them.
fn is_single(name: &str) -> bool {
    matches!(name, "authorization" | "cookie")
}

impl CredentialHeaders {
    /// Check `answer`, which maps each header name to its values. The request
    /// also sends the target's `own` headers ([`RequestOptions::headers`]).
    ///
    /// An error names the header and never quotes a value.
    ///
    /// [`RequestOptions::headers`]: crate::RequestOptions::headers
    pub fn checked(
        answer: impl IntoIterator<Item = (String, Vec<String>)>,
        own: &[(String, String)],
    ) -> anyhow::Result<Self> {
        let mut map = HeaderMap::new();
        for (name, values) in answer {
            // The error does not quote an invalid name, because it may be a
            // secret value in the wrong place.
            let parsed = HeaderName::from_bytes(name.as_bytes())
                .map_err(|_e| anyhow::anyhow!("a header's name is not a valid HTTP header name"))?;
            let name = parsed.as_str();
            if let Some(why) = refused(name) {
                anyhow::bail!("a credential cannot set header `{name}`: {why}");
            }
            anyhow::ensure!(
                !own.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)),
                "header `{name}` is set by the credential and by the target's own `headers`; \
                 drop it from `headers`"
            );
            anyhow::ensure!(!values.is_empty(), "header `{name}` has no value");
            for value in values {
                let mut value = HeaderValue::from_str(&value)
                    .ok()
                    // `from_str` accepts non-ASCII characters, but servers
                    // disagree on how to read them.
                    .filter(|v| v.to_str().is_ok_and(|v| !v.is_empty()))
                    .with_context(|| {
                        format!(
                            "the value of header `{name}` is empty, or holds a line end or \
                             another character that is not visible ASCII"
                        )
                    })?;
                value.set_sensitive(true);
                let another = map.append(&parsed, value);
                anyhow::ensure!(
                    !(another && is_single(name)),
                    "header `{name}` has more than one value, and a request carries one"
                );
            }
        }
        anyhow::ensure!(!map.is_empty(), "it holds no header");
        Ok(Self(map))
    }

    /// Whether a header value contains `text`.
    fn hold(&self, text: &str) -> bool {
        self.0
            .values()
            .any(|v| v.to_str().is_ok_and(|v| v.contains(text)))
    }
}

/// The last response of a GET whose redirects were followed.
pub(crate) struct Followed {
    pub(crate) resp: Response,
    /// The credential that the last request carried. It is `None` after a
    /// redirect left the origin of the declared URL.
    pub(crate) sent: Option<CredentialHeaders>,
}

/// Whether a credential for `declared` may go to `next`. The scheme, host and
/// effective port must all be the same.
fn same_origin(declared: &Url, next: &Url) -> bool {
    declared.origin() == next.origin()
}

/// GET `declared` and follow its redirects.
///
/// `connect` makes each client, which must not follow redirects itself. Its
/// argument says whether the client must use no proxy. A credential may go to a
/// loopback host in clear text, because it does not leave the machine. A proxy
/// would send it off the machine.
///
/// Every hop gets the `own` headers. Only the origin of the declared URL gets
/// the headers of `source`, and only until a redirect leaves that origin. A
/// later redirect back does not restore them, because another server chose that
/// URL.
pub(crate) async fn follow(
    connect: impl Fn(bool) -> anyhow::Result<reqwest::Client>,
    declared: &str,
    own: &[(String, String)],
    source: &dyn HeaderSource,
) -> anyhow::Result<Followed> {
    let get = || format!("GET {}", redact_url(declared));
    let mut url = Url::parse(declared).with_context(get)?;
    let start = url.clone();
    let mut direct = is_loopback(&start);
    let mut client = connect(direct)?;
    let mut credentialed = true;
    let mut redirects = 0;
    loop {
        // A client never sends the fragment, so the URL that `source` gets must
        // not have one.
        url.set_fragment(None);
        let sent = if credentialed {
            Some(source.headers(url.as_str()).await?)
        } else {
            None
        };
        let mut req = client.get(url.clone());
        for (name, value) in own {
            req = req.header(name.as_str(), value.as_str());
        }
        if let Some(CredentialHeaders(headers)) = &sent {
            req = req.headers(headers.clone());
        }
        let resp = req.send().await.map_err(scrub).with_context(get)?;
        let Some(next) = next_hop(&resp, &url) else {
            return Ok(Followed { resp, sent });
        };
        anyhow::ensure!(
            redirects < MAX_REDIRECTS,
            "{}: more than {MAX_REDIRECTS} redirects",
            get()
        );
        redirects += 1;
        credentialed &= same_origin(&start, &next);
        if direct && !credentialed {
            direct = false;
            client = connect(direct)?;
        }
        url = next;
    }
}

/// The URL that `resp`, the answer to a GET of `from`, redirects to. `None` when
/// it is not a redirect, or has no usable `Location`.
fn next_hop(resp: &Response, from: &Url) -> Option<Url> {
    if !matches!(
        resp.status(),
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    ) {
        return None;
    }
    let location = std::str::from_utf8(resp.headers().get(LOCATION)?.as_bytes()).ok()?;
    let mut next = from.join(location).ok()?;
    // reqwest would send a username and password in the URL as basic auth, and
    // the server would choose that identity. These calls fail only for a URL
    // that cannot hold either.
    let (Ok(()) | Err(())) = next.set_password(None);
    let (Ok(()) | Err(())) = next.set_username("");
    Some(next)
}

/// The limits on reading the body of a refusal for its error code.
const CODE_BODY_MAX: usize = 16 * 1024;
pub(crate) const CODE_TIMEOUT: Duration = Duration::from_secs(5);

/// The error code in the body of a refusal. Object stores write it as
/// `<Code>AccessDenied</Code>`.
///
/// It reads at most [`CODE_BODY_MAX`] bytes, and only those that arrive `within`
/// the given time. The code must be a plain word.
///
/// Nothing else of the body is kept, because a server may repeat the request in
/// it. For the same reason, a word that is part of the credential in `sent` is
/// not a code.
pub(crate) async fn error_code(followed: &mut Followed, within: Duration) -> Option<String> {
    let mut body = Vec::new();
    let read = async {
        while body.len() < CODE_BODY_MAX
            && let Ok(Some(chunk)) = followed.resp.chunk().await
        {
            body.extend_from_slice(&chunk);
        }
    };
    // After a timeout, the bytes that arrived are still searched.
    let (Ok(()) | Err(_)) = tokio::time::timeout(within, read).await;
    // The last chunk may exceed the limit.
    body.truncate(CODE_BODY_MAX);
    let body = String::from_utf8_lossy(&body);
    let code = body.split_once("<Code>")?.1.split_once("</Code>")?.0;
    let plain = (1..=64).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphabetic());
    let echoed = followed.sent.as_ref().is_some_and(|sent| sent.hold(code));
    (plain && !echoed).then(|| code.to_string())
}

#[cfg(test)]
#[path = "per_url_tests.rs"]
mod tests;
