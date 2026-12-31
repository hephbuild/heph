//! The checks that every function that downloads one bucket object shares. They
//! are about the object's name and the store's address.

use crate::SEGMENT;
use anyhow::{Context as _, ensure};
use percent_encoding::{AsciiSet, utf8_percent_encode};
use url::Url;

/// What is percent-encoded in a key: all that [`SEGMENT`] encodes, except `/`.
const KEY: &AsciiSet = &SEGMENT.remove(b'/');

/// How a store's `uri` argument is written.
#[derive(Debug, Clone, Copy)]
pub struct UriForm {
    /// What it starts with, `://` included.
    pub scheme: &'static str,
    /// An example, for the messages.
    pub example: &'static str,
    /// The argument that names one version of the object.
    pub version_arg: &'static str,
}

/// The object that a `<scheme>://bucket/key` names.
#[derive(Debug)]
pub struct BucketObject<'a> {
    /// It needs no encoding in a URL's host or path.
    pub bucket: &'a str,
    pub key: ObjectKey<'a>,
}

impl<'a> BucketObject<'a> {
    /// Parses `uri`. An error quotes `uri` only after the checks that it holds
    /// no password and no query. A query may hold a signature.
    pub fn parse(uri: &'a str, form: UriForm) -> anyhow::Result<Self> {
        let UriForm {
            scheme,
            example,
            version_arg,
        } = form;
        let rest = uri
            .strip_prefix(scheme)
            .with_context(|| format!("`uri` must be `{example}`"))?;
        ensure!(
            !rest.contains('?'),
            "`uri` has a `?`: it takes no query, and no object with a `?` in its name. One version \
             is named with `{version_arg}`, and a private object is fetched with `credentials`"
        );
        let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
        ensure!(
            !bucket.is_empty(),
            "`uri` names no bucket: write `{example}`"
        );
        // The bucket goes into the URL's host or path without encoding, so it
        // may hold no character that ends either.
        ensure!(
            bucket != "."
                && bucket != ".."
                && bucket
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
            "the bucket in `uri` is not a bucket name: it holds letters, digits, `-`, `_` and `.` \
             only"
        );
        ensure!(
            !key.is_empty(),
            "`uri` {uri:?} names a bucket and no object: write `{example}`"
        );
        Ok(Self {
            bucket,
            key: ObjectKey::parse(uri, key)?,
        })
    }
}

/// An object's key, which is its name in the bucket.
#[derive(Debug)]
pub struct ObjectKey<'a> {
    /// Percent-encoded, except `/` and the unreserved characters of RFC 3986.
    pub encoded: String,
    /// The key's last segment, not percent-encoded.
    pub file_name: &'a str,
}

impl<'a> ObjectKey<'a> {
    /// Checks and encodes `key`, which is written as the store lists it: a `%`
    /// stands for itself. The errors quote `uri`, the argument that holds the
    /// key. The caller checks first that `uri` holds no secret.
    pub fn parse(uri: &str, key: &'a str) -> anyhow::Result<Self> {
        ensure!(
            !key.split('/').any(|s| matches!(s, "." | "..")),
            "`uri` {uri:?} has a `.` or `..` segment, which an HTTP client resolves away: it \
             would fetch another object"
        );
        let file_name = key.rsplit('/').next().unwrap_or(key);
        ensure!(
            !file_name.is_empty(),
            "`uri` {uri:?} ends with `/`: it names a directory, not an object with a file's name"
        );
        Ok(Self {
            encoded: utf8_percent_encode(key, KEY).to_string(),
            file_name,
        })
    }
}

/// The address of a store, from an `endpoint` argument that passed the checks of
/// [`Endpoint::parse`].
#[derive(Debug)]
pub struct Endpoint {
    url: Url,
    host: String,
}

impl Endpoint {
    /// Checks `endpoint`. The function that declares the download and the one
    /// that presents its credential both call this, so they accept the same
    /// endpoints. No error quotes the whole address, because it may hold a
    /// password.
    pub fn parse(endpoint: &str) -> anyhow::Result<Self> {
        let url = Url::parse(endpoint)
            .context("`endpoint` is not a URL: write it as `https://objects.acme.dev`")?;
        ensure!(
            !has_userinfo(&url),
            "`endpoint` carries a username or password: only the credential's sources yield a \
             secret"
        );
        ensure!(
            url.query().is_none() && url.fragment().is_none(),
            "`endpoint` has a query or a fragment: write the server's address alone, as \
             `https://objects.acme.dev`"
        );
        let host = url
            .host_str()
            .context("`endpoint` has no host: write it as `https://objects.acme.dev`")?
            .to_string();
        ensure!(
            is_private_transport(&url),
            "`endpoint` is {}://{host}: use https (only a loopback host may use http)",
            url.scheme()
        );
        Ok(Self { url, host })
    }

    /// The host as a URL has it: in lower case, an IPv6 address in brackets.
    pub fn host(&self) -> &str {
        &self.host
    }

    /// The host, with the port if it is not the scheme's default one.
    pub fn host_and_port(&self) -> String {
        match self.url.port() {
            Some(port) => format!("{}:{port}", self.host),
            None => self.host.clone(),
        }
    }

    /// The whole address, without a `/` at its end.
    pub fn base(&self) -> &str {
        self.url.as_str().trim_end_matches('/')
    }

    pub fn into_url(self) -> Url {
        self.url
    }
}

/// Whether `url` holds a username or a password.
pub fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Whether a request to `url` stays private: over https, or on this machine.
pub fn is_private_transport(url: &Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}
