//! A URL as a message may quote it.
//!
//! Here rather than in `hfetch` so a crate that only parses configuration
//! (`hconfig`'s `plugins:` entries) words its errors the same way the
//! fetching code does, without depending on an HTTP client.

use std::borrow::Cow;

/// `url` as a message may quote it: scheme, host, port and path, without the
/// userinfo, the query or the fragment.
///
/// The userinfo is credential material, and a presigned URL (an object
/// store's signature, a CDN token, the URL a release asset redirects to)
/// carries its credential in the query, so no error or log quotes a URL any
/// other way (I7).
///
/// What is not a URL with a host is `<redacted>`: nothing says which part of
/// it is the secret. Only text with no scheme that holds none of `@`, `?` and
/// `#` (a relative path, a `${read://…}` reference) is shown as written.
pub fn redact_url(url: &str) -> Cow<'_, str> {
    use url::{ParseError, Position, Url};
    let mut parsed = match Url::parse(url) {
        // In `https://tok?x@h/a` the host is `tok`, the start of a password.
        Ok(parsed)
            if parsed.has_host()
                && !(matches!(parsed.path(), "" | "/")
                    && parsed[Position::AfterPath..].contains('@')) =>
        {
            parsed
        }
        Err(ParseError::RelativeUrlWithoutBase) if !url.contains(['@', '?', '#']) => {
            return Cow::Borrowed(url);
        }
        _ => return Cow::Borrowed("<redacted>"),
    };
    if parsed.query().is_none()
        && parsed.fragment().is_none()
        && parsed.username().is_empty()
        && parsed.password().is_none()
    {
        return Cow::Borrowed(url);
    }
    strip_secrets(&mut parsed);
    Cow::Owned(parsed.into())
}

/// Drop what [`redact_url`] drops, in place.
pub fn strip_secrets(url: &mut url::Url) {
    url.set_query(None);
    url.set_fragment(None);
    // Both refuse only a URL that has no host or cannot be a base (and
    // `set_username` a `file:` one), none of which can carry userinfo: either
    // outcome leaves none.
    let (Ok(()) | Err(())) = url.set_password(None);
    let (Ok(()) | Err(())) = url.set_username("");
}

#[cfg(test)]
mod tests {
    use super::redact_url;

    #[test]
    fn redact_url_keeps_scheme_host_and_path() {
        for (url, want) in [
            ("https://h.example/a/b", "https://h.example/a/b"),
            (
                "https://h.example:8443/a?X-Amz-Signature=s3cr3t&b=1",
                "https://h.example:8443/a",
            ),
            ("https://h.example/a#tok=s3cr3t", "https://h.example/a"),
            ("https://u:s3cr3t@h.example/a", "https://h.example/a"),
            ("https://s3cr3t@h.example/a", "https://h.example/a"),
            // An `@` in the path is no userinfo.
            ("https://h.example/@s/a?q=1", "https://h.example/@s/a"),
            ("https:/u:s3cr3t@h.example/a", "https://h.example/a"),
            ("st://u:s3cr3t@bucket/a?q=1", "st://bucket/a"),
        ] {
            assert_eq!(redact_url(url), want, "{url}");
        }
        assert!(matches!(
            redact_url("https://h.example/a"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    /// Nothing says which part of these is the secret, so none is shown.
    #[test]
    fn a_malformed_url_is_not_shown() {
        for url in [
            // A `?`, `#` or `/` in the password ends the host early.
            "https://u:s3cr3t?w@h.example/a",
            "https://u:s3cr3t#w@h.example/a",
            "https://u:s3cr3t/w@h.example/a",
            "https://s3cr3t?w@h.example/a",
            "https://u:123#s3cr3t@h.example/a",
            "https://u:s3cr3t",
            "https://u:s3cr3t@",
            "https://u:s3cr3t@h.example:port/a",
            "https://u:s3cr3t@h ex/a",
            "u:s3cr3t@h.example/a",
            "u_n:s3cr3t@h.example/a",
            "u:s3cr3t",
            "//u:s3cr3t@h.example/a?q=1",
            "not a url?sig=s3cr3t",
            "a#s3cr3t",
            "${read://tools:tool_url}?sig=s3cr3t",
        ] {
            assert_eq!(redact_url(url), "<redacted>", "{url}");
        }
    }

    /// Text with no scheme and none of `@`, `?` and `#` holds no userinfo,
    /// query or fragment.
    #[test]
    fn text_that_is_no_url_is_shown() {
        for text in ["", "a/b", "not a url", "${read://tools:tool_url}"] {
            assert_eq!(redact_url(text), text);
        }
    }
}
