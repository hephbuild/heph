//! What a backend may say of its cache's URI, in an error or a log: the scheme
//! and the bucket, never the whole. A URI can hold a password
//! (`user:password@`) or a key in its query.
//!
//! object_store and its path type quote what they were given in their errors.
//! So a builder gets only what it reads of the URI ([`bucket_uri`]), and an
//! error about the path is written here ([`object_prefix`]).

use anyhow::Context as _;
use object_store::path::Path as ObjPath;
use url::Url;

/// A cache's URI, parsed. When it does not parse, no part of it is known to be
/// the bucket, so the error says only why.
pub fn parse_uri(uri: &str) -> anyhow::Result<Url> {
    Url::parse(uri).context("parse the remote cache's uri (not shown: it may hold a password)")
}

/// `<scheme>://<bucket>` of `url`. Without a bucket, not even the scheme is
/// shown: in `user:password@bucket`, the user is parsed as the scheme.
pub fn bucket_uri(url: &Url) -> String {
    match url.host_str() {
        Some(bucket) => format!("{}://{bucket}", url.scheme()),
        None => "a uri with no bucket".to_owned(),
    }
}

/// The prefix of a cache's objects: the path of `url`. The error does not
/// quote it, since a password that starts with a slash is read as the path.
pub fn object_prefix(url: &Url) -> anyhow::Result<ObjPath> {
    ObjPath::from_url_path(url.path()).map_err(|_quotes_it| {
        anyhow::anyhow!(
            "the path of {} is no object prefix: a part of it is empty, `.` or `..`, or has a \
             character that an object's name cannot have",
            bucket_uri(url)
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uri_is_named_by_its_scheme_and_bucket() {
        for (uri, named) in [
            ("st://bucket", "st://bucket"),
            ("st://user:hunter2@my.bucket:80/p/q?k=v#f", "st://my.bucket"),
            ("user:hunter2@bucket/p", "a uri with no bucket"),
            ("st:///p", "a uri with no bucket"),
        ] {
            assert_eq!(bucket_uri(&parse_uri(uri).expect("a uri")), named);
        }
    }

    #[test]
    fn neither_a_uri_nor_a_path_that_is_refused_is_quoted() {
        let e = parse_uri("st://user:hunter2@bucket:port").expect_err("no port");
        assert!(!format!("{e:?}").contains("hunter2"), "{e:?}");
        assert!(format!("{e:#}").ends_with("invalid port number"), "{e:#}");

        let prefix = |uri| object_prefix(&parse_uri(uri).expect("a uri"));
        assert_eq!(prefix("st://b/p%20q/r/").expect("one").as_ref(), "p q/r");
        assert_eq!(prefix("st://b").expect("none").as_ref(), "");
        for uri in ["st://b/hunter2//p", "st://b/hunter2/%FF"] {
            let e = prefix(uri).expect_err("refused");
            assert!(!format!("{e:?}").contains("hunter2"), "{e:?}");
            assert!(e.to_string().starts_with("the path of st://b "), "{e}");
        }
    }
}
