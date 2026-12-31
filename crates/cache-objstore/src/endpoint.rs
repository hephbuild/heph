//! A store's endpoint, and how its secret parts are kept out of every error.
//!
//! An endpoint's query is sent with the requests of a cache, and a signature in
//! it may be what signs them. object_store quotes the URL of each request in its
//! errors, and prints the endpoint in its `Debug`.

use anyhow::Context as _;
use hplugin::cache_backend::{BackendFailure, FailureKind};
use std::fmt;
use url::{Position, Url, form_urlencoded};

/// Shown in place of what is hidden.
const HIDDEN: &str = "…";

/// The shortest value, in characters, that is hidden everywhere and not only
/// after its name. A shorter one is no secret, and hiding it would remove
/// ordinary words and numbers from an error (`comp=list`, `v=1`).
const BARE_VALUE_MIN: usize = 8;

/// A store's endpoint, as its builder takes it and as an error may show it.
///
/// Its query is kept, since it is sent. Its user part and its fragment are
/// removed, since neither is ever sent.
pub struct Endpoint {
    url: String,
    hidden: Hidden,
}

impl Endpoint {
    /// Refuses a text that is no URL or names no host. The error does not quote
    /// it.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let url = Url::parse(text)
            .context("parse the remote cache's endpoint (not shown: it may hold a password)")?;
        anyhow::ensure!(
            url.has_host(),
            "the remote cache's endpoint names no host: write it as `https://<host>`"
        );
        let text = text.split('#').next().unwrap_or(text);
        let (location, query) = text.split_once('?').unwrap_or((text, ""));
        let hidden = Hidden::query(query, url.query().unwrap_or_default());
        // A store may append to the text, so it stays as written where it can.
        let url = if url.username().is_empty() && url.password().is_none() {
            text.to_owned()
        } else {
            let host = &url[Position::BeforeHost..Position::AfterPort];
            // `Url` writes the root path that the text may have left out.
            let path = match url.path() {
                "/" if !location.ends_with('/') => "",
                path => path,
            };
            let query = &url[Position::AfterPath..Position::AfterQuery];
            format!("{}://{host}{path}{query}", url.scheme())
        };
        Ok(Self { url, hidden })
    }

    /// The endpoint, for the store's builder only: its query may be a secret.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn into_hidden(self) -> Hidden {
        self.hidden
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Endpoint")
            .field(&self.hidden.text(self.url.clone()))
            .finish()
    }
}

/// The texts that no error may hold, each with what is shown instead. The longest
/// is first. Empty for nearly every cache.
#[derive(Default)]
pub(crate) struct Hidden(Vec<(String, String)>);

impl Hidden {
    /// What hides a query, both as `written` in the config and as `parsed` by
    /// [`Url`], which escapes some characters.
    ///
    /// The whole query is hidden, and each value on its own. A store may quote a
    /// value in its answer, or in the text it checked a signature against, in
    /// another order and with other escapes.
    fn query(written: &str, parsed: &str) -> Self {
        let mut texts = Vec::new();
        for query in [written, parsed] {
            if query.is_empty() {
                continue;
            }
            texts.push((format!("?{query}"), format!("?{HIDDEN}")));
            for pair in query.split('&') {
                // A query may be a bare token, with no name.
                let (name, value) = pair.split_once('=').unwrap_or(("", pair));
                // Decoding must not turn a `+` into a space: a base64 signature
                // is often not escaped.
                let plain: String = form_urlencoded::parse(value.replace('+', "%2B").as_bytes())
                    .map(|(k, v)| if v.is_empty() { k } else { v })
                    .collect();
                let escaped = form_urlencoded::byte_serialize(plain.as_bytes()).collect();
                let in_debug = plain.escape_debug().to_string();
                for value in [value.to_owned(), plain, escaped, in_debug] {
                    if !name.is_empty() && !value.is_empty() {
                        texts.push((format!("{name}={value}"), format!("{name}={HIDDEN}")));
                    }
                    if value.chars().count() >= BARE_VALUE_MIN {
                        texts.push((value, HIDDEN.to_owned()));
                    }
                }
            }
        }
        texts.sort_by(|(a, _), (b, _)| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        texts.dedup();
        Self(texts)
    }

    pub(crate) fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
        self.0
            .sort_by_key(|(text, _)| std::cmp::Reverse(text.len()));
    }

    /// `text`, with what is shown in place of each hidden text.
    pub(crate) fn text(&self, text: String) -> String {
        self.0.iter().fold(text, |text, (hidden, shown)| {
            if text.contains(hidden) {
                text.replace(hidden, shown)
            } else {
                text
            }
        })
    }

    /// `e` with each link passed through [`text`](Self::text). Of its types only
    /// the failure kind is kept, which is all the host reads.
    pub(crate) fn error(&self, e: anyhow::Error) -> anyhow::Error {
        let kind = BackendFailure::kind_of(&e);
        // A skip is the host's own error, from before any request.
        if self.0.is_empty() || kind == FailureKind::Skip {
            return e;
        }
        let shown = e
            .chain()
            .filter(|link| !link.is::<BackendFailure>())
            .map(|link| self.text(link.to_string()))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .fold(None, |inner: Option<anyhow::Error>, link| {
                Some(match inner {
                    Some(inner) => inner.context(link),
                    None => anyhow::Error::msg(link),
                })
            })
            .unwrap_or_else(|| anyhow::Error::msg("a request of the remote cache failed"));
        match kind {
            FailureKind::Auth => BackendFailure::auth(shown),
            FailureKind::Other | FailureKind::Skip => shown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_endpoint_loses_its_login_and_fragment_and_nothing_else() {
        for (given, taken) in [
            ("http://localhost:9000", "http://localhost:9000"),
            ("https://Acct.example/sub/", "https://Acct.example/sub/"),
            ("https://u:p@h.example:8443", "https://h.example:8443"),
            ("https://u:p@h.example/", "https://h.example/"),
            ("https://u@h.example/sub", "https://h.example/sub"),
            ("https://h/?sig=a%2Bb", "https://h/?sig=a%2Bb"),
            ("https://u:p@h?sig=a/&to=/", "https://h?sig=a/&to=/"),
            ("https://u:p@h/s/?sig=a#f", "https://h/s/?sig=a"),
            ("https://h/#f", "https://h/"),
        ] {
            assert_eq!(Endpoint::parse(given).expect("an endpoint").url(), taken);
        }
        for refused in [
            "",
            "localhost:9000",
            "hunter2:p@h",
            "https://u:hunter2@h:port",
        ] {
            let e = Endpoint::parse(refused).expect_err(refused);
            assert!(!format!("{e:?}").contains("hunter2"), "{e:?}");
        }
    }

    /// The whole query, a value after its name and a value alone are hidden,
    /// however a store or a debug output writes them. The rest of the error
    /// stays.
    #[test]
    fn a_query_is_hidden_wherever_it_is_quoted() {
        let at = "https://h/?v=1&sig=hunt/er2+%3D&name=a b\"cdefgh";
        let endpoint = Endpoint::parse(at).expect("an endpoint");
        for (text, shown) in [
            (format!("GET {at} in 1ms"), "GET https://h/?… in 1ms"),
            (format!("GET {at}/b/k"), "GET https://h/?…/b/k"),
            (
                "GET https://h/b/k?v=1&sig=hunt/er2+%3D&name=a%20b%22cdefgh".to_owned(),
                "GET https://h/b/k?…",
            ),
            ("sig=hunt%2Fer2%2B%3D\nv=1".to_owned(), "sig=…\nv=…"),
            ("<Sig>hunt/er2+=</Sig>".to_owned(), "<Sig>…</Sig>"),
            (r#"Some("a b\"cdefgh")"#.to_owned(), r#"Some("…")"#),
            ("1 of 10 retries, v=2".to_owned(), "1 of 10 retries, v=2"),
        ] {
            assert_eq!(endpoint.hidden.text(text), shown);
        }
        assert_eq!(format!("{endpoint:?}"), r#"Endpoint("https://h/?…")"#);

        let token = Endpoint::parse("https://h/?hunter22").expect("an endpoint");
        assert_eq!(token.hidden.text("no hunter22".to_owned()), "no …");
        let none = Endpoint::parse("https://h/?").expect("an endpoint");
        assert_eq!(none.hidden.text("a? b".to_owned()), "a? b");
    }

    /// Each link of an error stays, and so does its kind.
    #[test]
    fn an_error_keeps_its_links_and_its_kind() {
        let endpoint = Endpoint::parse("https://h/?sig=hunter22").expect("an endpoint");
        let e = || anyhow::anyhow!("403 at https://h/?sig=hunter22").context("read k");
        let hide = |e| endpoint.hidden.error(e);

        let refused = hide(BackendFailure::auth(e()));
        assert_eq!(BackendFailure::kind_of(&refused), FailureKind::Auth);
        assert_eq!(
            format!("{refused:#}"),
            "authentication failed: read k: 403 at https://h/?…"
        );
        let other = hide(e());
        assert_eq!(BackendFailure::kind_of(&other), FailureKind::Other);
        assert!(!format!("{other:?} {other:#?}").contains("hunter22"));
        let skipped = hide(BackendFailure::skip(anyhow::anyhow!("lapsed")).context("read k"));
        assert_eq!(BackendFailure::kind_of(&skipped), FailureKind::Skip);
    }
}
