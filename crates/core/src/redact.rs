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
/// other way (I7). Text that does not parse as a
/// URL with a host (`u:p@h/x` parses as scheme `u`) is cut at its first `?` or
/// `#`, and to what follows its last `@`.
pub fn redact_url(url: &str) -> Cow<'_, str> {
    let mut parsed = match url::Url::parse(url) {
        Ok(parsed) if parsed.has_host() => parsed,
        _ => {
            let cut = url.split(['?', '#']).next().unwrap_or(url);
            return Cow::Borrowed(cut.rsplit('@').next().unwrap_or(cut));
        }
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
            ("not a url?sig=s3cr3t", "not a url"),
            ("u:s3cr3t@h.example/a", "h.example/a"),
            ("//u:s3cr3t@h.example/a?q=1", "h.example/a"),
            ("${read://tools:tool_url}", "${read://tools:tool_url}"),
            ("", ""),
        ] {
            assert_eq!(redact_url(url), want, "{url}");
        }
        assert!(matches!(
            redact_url("https://h.example/a"),
            std::borrow::Cow::Borrowed(_)
        ));
    }
}
