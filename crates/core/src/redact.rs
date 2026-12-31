//! Removes the secrets from a URL, so that a message can quote it.
//!
//! This is not in `hfetch`, because `hconfig` also needs it for the errors of
//! `plugins:` entries, and it must not depend on an HTTP client.

use std::borrow::Cow;

/// `url` as a message may quote it: scheme, host, port and path, without the
/// userinfo, the query or the fragment.
///
/// Every error and log that quotes a URL must use this. The userinfo is
/// credential material. A presigned URL has its credential in the query, for
/// example the signature of an object store, the token of a CDN, or the URL
/// that a release asset redirects to.
///
/// Text that is not a URL with a host becomes `<redacted>`, because nothing
/// says which part of it is the secret. The exception is text with no scheme
/// and none of `@`, `?` and `#`, such as a relative path or a `${read://…}`
/// reference. It is shown as written.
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

/// Removes the userinfo, the query and the fragment from `url`, in place.
pub fn strip_secrets(url: &mut url::Url) {
    url.set_query(None);
    url.set_fragment(None);
    // Both calls fail only for a URL that has no host or cannot be a base, and
    // `set_username` also for a `file:` URL. None of these can have userinfo, so
    // an error is safe to ignore.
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
            // An `@` in the path is not userinfo.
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
