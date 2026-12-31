//! What may be shown of a remote cache's URI, in an error, a log, a debug
//! output or the output of a command.

use hcore::redact::redact_url;
use std::borrow::Cow;
use url::Url;

/// A cache's `uri` as a message may quote it. As with [`redact_url`], that is its
/// scheme, host, port and path, and never its user part, query or fragment. A
/// `uri` with nothing to hide is shown as it was written.
///
/// The path stays: it tells two caches on one host apart, and the errors of
/// each request name the object by its whole path anyway. Two cases differ
/// from [`redact_url`]:
/// - `file:///p` and `memory:///p` have no host, so an `@` in one is part of
///   the path and not the end of a login;
/// - elsewhere a path with an `@` is left out, since a password that starts
///   with a slash (`https://user:/word@host`) is read as a path.
pub fn shown_cache_uri(uri: &str) -> Cow<'_, str> {
    let Ok(mut url) = Url::parse(uri) else {
        return redact_url(uri);
    };
    let local = matches!(url.scheme(), "file" | "memory");
    if local && !url.has_host() && !url.cannot_be_a_base() {
        return Cow::Borrowed(uri.split(['?', '#']).next().unwrap_or(uri));
    }
    if url.scheme() != "file" && url.has_host() && url.path().contains('@') {
        hcore::redact::strip_secrets(&mut url);
        return Cow::Owned(url[..url::Position::BeforePath].to_owned());
    }
    redact_url(uri)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cache_uri_is_told_without_what_may_be_a_secret() {
        for (uri, shown) in [
            // As written: nothing to hide.
            ("https://h.example/p", "https://h.example/p"),
            ("HTTPS://h.example", "HTTPS://h.example"),
            ("file:///a/store@1", "file:///a/store@1"),
            ("memory:///r", "memory:///r"),
            ("st://bucket/p/", "st://bucket/p/"),
            // A login, a query, a fragment.
            (
                "https://u:p@h.example:8443/a?k=v#f",
                "https://h.example:8443/a",
            ),
            ("https://token@[::1]:80/a", "https://[::1]:80/a"),
            ("file:///a/store@1?k=v", "file:///a/store@1"),
            ("memory:///r#f", "memory:///r"),
            ("st://u:p@bucket/p?k=v", "st://bucket/p"),
            // A password read as a path, or a login as a scheme.
            ("https://u:/p@h.example/a", "https://u"),
            ("memory://u:/p@h.example/a", "memory://u"),
            ("memory:p@h/a", "<redacted>"),
            ("u:p@h.example/a?next=a://b", "<redacted>"),
            // Not a URI.
            ("https://u:p@h:port/a?k=v", "<redacted>"),
            ("", ""),
        ] {
            assert_eq!(shown_cache_uri(uri), shown, "{uri}");
        }
    }
}
