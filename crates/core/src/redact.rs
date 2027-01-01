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

/// `text` with each URL in it as [`redact_url`] shows it. For a message of code
/// that may quote a URL whole.
///
/// A URL goes from its scheme to the next whitespace or `"`. What follows it
/// without either, such as a closing bracket, can go with its query.
pub fn redact_urls(text: &str) -> Cow<'_, str> {
    let in_scheme = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let mut out = String::new();
    let mut rest = text;
    while let Some((before, after)) = rest.split_once("://") {
        let lead = before.trim_end_matches(in_scheme);
        let next = after.trim_start_matches(|c: char| !c.is_whitespace() && c != '"');
        let url = rest
            .strip_prefix(lead)
            .and_then(|from_scheme| from_scheme.strip_suffix(next))
            .unwrap_or(rest);
        out.push_str(lead);
        out.push_str(&redact_quoted(url));
        rest = next;
    }
    out.push_str(rest);
    if out == text {
        Cow::Borrowed(text)
    } else {
        Cow::Owned(out)
    }
}

/// One URL of a text, with what stands directly after it.
fn redact_quoted(url: &str) -> Cow<'_, str> {
    // This holds no userinfo, query or fragment, and may be no whole URL, such
    // as the `https://` of "must start with https://".
    if !url.contains(['@', '?', '#']) {
        return Cow::Borrowed(url);
    }
    // Two URLs with no space between them parse as one, whose path can hold the
    // userinfo of the second.
    let shown = redact_url(url);
    if shown.matches("://").count() > 1 && shown.contains('@') {
        return Cow::Borrowed("<redacted>");
    }
    shown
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
    use super::{redact_url, redact_urls};

    #[test]
    fn redact_urls_cuts_each_url_of_a_text() {
        for (text, want) in [
            (
                "GET https://h.example/a?sig=s3cr3t: 403",
                "GET https://h.example/a 403",
            ),
            (
                "https://h.example/a#s3cr3t\nand st://u:s3cr3t@bucket/b, twice",
                "https://h.example/a\nand st://bucket/b, twice",
            ),
            (
                r#"the request "{\"uri\":\"https://h.example/a?sig=s3cr3t\"}" is bad"#,
                r#"the request "{\"uri\":\"https://h.example/a"}" is bad"#,
            ),
            ("url=https://s3cr3t@h.example/a", "url=https://h.example/a"),
            (
                "é→https://h.example/a?q=s3cr3té é",
                "é→https://h.example/a é",
            ),
            ("(HTTPS://u:s3cr3t@h.example)", "(https://h.example)/"),
            // A secret in the query can hold a URL.
            (
                "https://h.example/a?to=https://u:s3cr3t@i.example/",
                "https://h.example/a",
            ),
            // Nothing says which part of these is the secret.
            ("at https://u:s3cr3t/w@h.example/a now", "at <redacted> now"),
            (
                "https://h.example/a,https://u:s3cr3t@i.example/b",
                "<redacted>",
            ),
            ("at ://s3cr3t@h", "at <redacted>"),
        ] {
            assert_eq!(redact_urls(text), want, "{text}");
        }
    }

    #[test]
    fn redact_urls_leaves_a_text_with_no_secret_part() {
        for text in [
            "",
            "why? mail a@b.example #1",
            "a url must start with https://, not \"http://\"",
            "GET https://h.example/a: 403, see (https://h.example/b).",
            "${read://tools:tool_url} of //auth:t",
            "://",
        ] {
            let shown = redact_urls(text);
            assert_eq!(shown, text);
            assert!(matches!(shown, std::borrow::Cow::Borrowed(_)), "{text}");
        }
    }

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
