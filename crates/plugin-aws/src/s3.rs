//! The `aws.s3` presenter, behind `heph.aws.s3_auth(endpoint, region)`. It
//! signs an HTTP client's GET of one S3 object (AWS Signature Version 4).
//!
//! The client asks the presenter for the headers of each request
//! ([`HttpHelperRequest`]). So nothing is signed before it is needed, and no
//! file or variable holds a key. The presenter signs only for AWS's own S3
//! hosts, or for the one `endpoint` that the credential names.
//!
//! S3 computes the signature again from the URL it received, with its own
//! encoding of the key. It answers a URL whose path is encoded in another way
//! with a 403 that gives no reason. So the presenter refuses such a URL and
//! names the character.

use crate::{AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY, AWS_SESSION_TOKEN, aws_accepts};
use anyhow::Context as _;
use hplugin::credential::kit::{
    HttpHelperRequest, decode_config, helper_fields, http_helper_answer, http_helper_refusal,
    no_deferred, require,
};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, HelperField, HelperFieldType, PresentRequest,
    PresenterDecl, Rendered, RespondRequest,
};
use object_store::aws::{AwsAuthorizer, AwsCredential};
use object_store::client::{HttpRequest, HttpRequestBody};
use url::Url;

/// The presenter's name in messages and in a `helper` dict.
pub(crate) const COMPONENT: &str = "aws.s3";

/// The domain of AWS's S3 hosts. China, the European Sovereign Cloud and the
/// isolated partitions have other domains: a credential reaches those with
/// `endpoint`.
const AWS_DOMAIN: &str = "amazonaws.com";

/// What a message says about a host under [`AWS_DOMAIN`] that [`aws_s3_host`]
/// does not accept. Such a host is refused with and without `endpoint`.
const OTHER_AWS_HOSTS: &str = "AWS's other hosts (a VPC endpoint, Transfer Acceleration, an \
                               access point) are not supported";

/// The region to sign for when neither the URL nor the credential names one.
const DEFAULT_REGION: &str = "us-east-1";

/// The settings that `helper` takes beside `presenter`. An unknown key is
/// refused.
///
/// No cache key holds these settings. That is safe because they only limit
/// what the signature is valid for, and a wrong one gets the request refused.
/// The URL selects the content, and it is hashed.
#[derive(Debug, Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
pub(crate) struct S3Config {
    pub(crate) endpoint: Option<String>,
    pub(crate) region: Option<String>,
}

/// The fields of [`S3Config`] with their types in a BUILD file.
pub(crate) fn s3_helper_fields() -> Vec<HelperField> {
    helper_fields(&[
        ("endpoint", HelperFieldType::String),
        ("region", HelperFieldType::String),
    ])
}

/// Which URLs a credential signs, and for which region.
#[derive(Debug)]
pub(crate) enum Scope {
    /// AWS's own S3 hosts. `region` is the credential's setting, if it has one.
    Aws { region: Option<String> },
    /// The origin of `endpoint`, and the hosts one label (the bucket) under it.
    Endpoint { endpoint: Url, region: String },
}

impl S3Config {
    /// Checks the settings.
    pub(crate) fn scope(&self) -> anyhow::Result<Scope> {
        if let Some(region) = &self.region {
            // The region goes into a header, in a list whose separator is `/`.
            anyhow::ensure!(
                !region.is_empty()
                    && region
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.')),
                "`region` is not a region name: it holds letters, digits, `-`, `_` and `.` only, \
                 as `eu-west-1`"
            );
        }
        let Some(endpoint) = &self.endpoint else {
            return Ok(Scope::Aws {
                region: self.region.clone(),
            });
        };
        Ok(Scope::Endpoint {
            endpoint: checked_endpoint(endpoint)?,
            region: self
                .region
                .clone()
                .unwrap_or_else(|| DEFAULT_REGION.to_string()),
        })
    }
}

/// Checks the address of an S3-compatible store, for both `s3_auth` and
/// `s3_object`. No error quotes the whole address, because it may hold a
/// password.
pub(crate) fn checked_endpoint(endpoint: &str) -> anyhow::Result<Url> {
    let endpoint = Url::parse(endpoint)
        .context("`endpoint` is not a URL: write it as `https://objects.acme.dev`")?;
    anyhow::ensure!(
        !has_userinfo(&endpoint),
        "`endpoint` carries a username or password: the credential's sources yield the keys"
    );
    anyhow::ensure!(
        endpoint.query().is_none() && endpoint.fragment().is_none(),
        "`endpoint` has a query or a fragment: write the server's address alone, as \
         `https://objects.acme.dev`"
    );
    let host = endpoint
        .host_str()
        .context("`endpoint` has no host: write it as `https://objects.acme.dev`")?;
    anyhow::ensure!(
        is_private_transport(&endpoint),
        "`endpoint` is {}://{host}: use https (only a loopback host may use http)",
        endpoint.scheme()
    );
    if is_aws(host) {
        let bare = host.trim_end_matches('.');
        anyhow::ensure!(
            aws_s3_host(bare).is_none(),
            "`endpoint` names an AWS host ({host}): leave `endpoint` out, without it the server \
             is AWS's"
        );
        anyhow::bail!("`endpoint` names an AWS host ({host}): {OTHER_AWS_HOSTS}");
    }
    Ok(endpoint)
}

impl Scope {
    /// Parses `uri` and returns it with the region to sign it for. The error
    /// says why the credential does not sign it. The user reads that error, so
    /// it quotes no query and no secret.
    fn covers(&self, uri: &str) -> anyhow::Result<(Url, String)> {
        let url = Url::parse(uri).context("the request's url is not a URL")?;
        anyhow::ensure!(
            !has_userinfo(&url),
            "the url carries a username or password beside the credential; drop the one from the \
             url"
        );
        let region = self.region_for(&url)?;
        check_path(url.path())?;
        check_query(&url)?;
        Ok((url, region))
    }

    /// The region to sign a request for `url` with. An error if the credential
    /// does not cover `url`.
    fn region_for(&self, url: &Url) -> anyhow::Result<String> {
        match self {
            Self::Aws { region } => {
                let host = (url.scheme() == "https" && url.port().is_none())
                    .then(|| url.host_str().and_then(aws_s3_host))
                    .flatten()
                    .with_context(|| {
                        let instead = if url.host_str().is_some_and(is_aws) {
                            OTHER_AWS_HOSTS
                        } else {
                            "another S3-compatible store needs a credential presented with \
                             `heph.aws.s3_auth(endpoint = ...)`"
                        };
                        format!(
                            "the credential signs for AWS's S3 hosts over https \
                             (`https://<bucket>.s3.<region>.amazonaws.com`), not for {}: {instead}",
                            shown_origin(url)
                        )
                    })?;
                match (host.region, region.as_deref()) {
                    (Some(in_host), Some(set)) => {
                        anyhow::ensure!(
                            in_host == set,
                            "the credential's `region` is {set}, but the url's host {} is in \
                             {in_host}: drop `region` from `heph.aws.s3_auth`, since the host \
                             names it, or fix the url",
                            shown_origin(url)
                        );
                        Ok(set.to_string())
                    }
                    (Some(region), None) | (None, Some(region)) => Ok(region.to_string()),
                    (None, None) => Ok(DEFAULT_REGION.to_string()),
                }
            }
            Self::Endpoint { endpoint, region } => {
                anyhow::ensure!(
                    endpoint_covers(endpoint, url),
                    "the credential signs for {} and a bucket name directly under its host, not \
                     for {}: that is the `endpoint` of its `heph.aws.s3_auth`",
                    shown_origin(endpoint),
                    shown_origin(url)
                );
                Ok(region.clone())
            }
        }
    }
}

/// Whether `url` has the scheme and port of `endpoint`, and its host or a host
/// one label under it. With virtual addressing, that label is the bucket.
fn endpoint_covers(endpoint: &Url, url: &Url) -> bool {
    if url.scheme() != endpoint.scheme()
        || url.port() != endpoint.port()
        || !is_private_transport(url)
    {
        return false;
    }
    match (endpoint.host(), url.host()) {
        (Some(url::Host::Domain(base)), Some(url::Host::Domain(host))) => {
            host == base
                || under(host, base)
                    .is_some_and(|bucket| !bucket.is_empty() && !bucket.contains('.'))
        }
        (base, host) => base.is_some() && base == host,
    }
}

/// Whether `host` is [`AWS_DOMAIN`] or under it, for S3 or another service.
fn is_aws(host: &str) -> bool {
    let host = host.trim_end_matches('.');
    host == AWS_DOMAIN || under(host, AWS_DOMAIN).is_some()
}

/// What comes before `.<domain>` in `host`.
fn under<'a>(host: &'a str, domain: &str) -> Option<&'a str> {
    host.strip_suffix(domain)?.strip_suffix('.')
}

/// An AWS S3 host.
#[derive(Debug, PartialEq, Eq)]
struct AwsS3Host<'a> {
    /// The region the host names. `s3.amazonaws.com` names none.
    region: Option<&'a str>,
}

/// Parses `host` as one of AWS's S3 hosts, with or without a bucket before it.
/// Under [`AWS_DOMAIN`], these are:
///
/// - `s3.<region>` and `s3-fips.<region>`, also with `dualstack.` before the
///   region
/// - `s3-<region>`, the older form
/// - `s3`
///
/// The labels are read from the right, because a bucket name may hold dots and
/// look like any of these. Every name under such a host belongs to S3.
///
/// Any other host of the domain is refused. It is not known to be S3, and an
/// AWS customer chooses the name of some of them, such as a load balancer.
fn aws_s3_host(host: &str) -> Option<AwsS3Host<'_>> {
    let labels: Vec<&str> = under(host, AWS_DOMAIN)?.split('.').collect();
    if labels.iter().any(|l| l.is_empty()) {
        return None;
    }
    let region = match labels.as_slice() {
        [.., "s3"] => None,
        [.., "s3" | "s3-fips", region] | [.., "s3" | "s3-fips", "dualstack", region]
            if is_aws_region(region) =>
        {
            Some(*region)
        }
        [.., last] => Some(last.strip_prefix("s3-").filter(|r| is_aws_region(r))?),
        [] => return None,
    };
    Some(AwsS3Host { region })
}

/// Whether `s` has the form of an AWS region (`eu-west-1`, `us-gov-west-1`):
/// two letters, one or more words, a number. The two letters tell
/// `s3-<region>` from S3's other `s3-…` hosts, such as `s3-website-us-east-1`.
pub(crate) fn is_aws_region(s: &str) -> bool {
    let parts: Vec<&str> = s.split('-').collect();
    let word = |p: &&str| !p.is_empty() && p.bytes().all(|b| b.is_ascii_lowercase());
    match parts.as_slice() {
        [area, words @ .., number] => {
            area.len() == 2
                && word(area)
                && !words.is_empty()
                && words.iter().all(word)
                && matches!(number.len(), 1 | 2)
                && number.bytes().all(|b| b.is_ascii_digit())
        }
        _ => false,
    }
}

fn has_userinfo(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Whether a request to `url` stays private: over https, or on this machine.
fn is_private_transport(url: &Url) -> bool {
    let loopback = match url.host() {
        Some(url::Host::Domain(d)) => d == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    };
    url.scheme() == "https" || (url.scheme() == "http" && loopback)
}

/// The part of `url` that a message may quote: scheme, host and port. The path
/// and the query may be private.
fn shown_origin(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

/// Refuses a path that is not written as S3 signs it, because the signature
/// would not match. S3 percent-encodes, in upper case, every byte except `/`
/// and the unreserved characters of RFC 3986.
pub(crate) fn check_path(path: &str) -> anyhow::Result<()> {
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~' | b'/');
    let refuse = |has: String, signs: String| {
        anyhow::anyhow!(
            "the url's path has `{has}`, which S3 signs as `{signs}`, so the signature would not \
             match: write it as `{signs}`"
        )
    };
    let mut rest = path.as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        if b == b'%' {
            let Some((hi, lo, byte, after)) = escape(tail) else {
                return Err(refuse("%".to_string(), "%25".to_string()));
            };
            rest = after;
            let has = format!("%{hi}{lo}");
            let signs = if plain(byte) {
                char::from(byte).to_string()
            } else {
                format!("%{byte:02X}")
            };
            if has != signs {
                return Err(refuse(has, signs));
            }
        } else if !plain(b) {
            return Err(refuse(char::from(b).to_string(), format!("%{b:02X}")));
        }
    }
    Ok(())
}

/// The two hex digits at the start of `tail`, the byte they encode, and the
/// rest.
fn escape(tail: &[u8]) -> Option<(char, char, u8, &[u8])> {
    let [hi, lo, after @ ..] = tail else {
        return None;
    };
    let (hi, lo) = (char::from(*hi), char::from(*lo));
    let byte = u8::try_from(hi.to_digit(16)? * 16 + lo.to_digit(16)?).ok()?;
    Some((hi, lo, byte, after))
}

/// Refuses a query that servers read in more than one way. Any other spelling
/// is fine, because S3 decodes each name and value and encodes it again before
/// it signs.
fn check_query(url: &Url) -> anyhow::Result<()> {
    let mut rest = url.query().unwrap_or_default().as_bytes();
    while let Some((&b, tail)) = rest.split_first() {
        rest = tail;
        anyhow::ensure!(
            b != b'+',
            "the url's query has `+`, which is a space to some servers and a plus to others, so \
             the signature may not match: write `%20` or `%2B`"
        );
        anyhow::ensure!(
            b != b'%' || escape(tail).is_some(),
            "the url's query has a `%` that starts no escape: write it as `%25`"
        );
    }
    anyhow::ensure!(
        !url.query_pairs()
            .any(|(k, v)| k.contains('\u{FFFD}') || v.contains('\u{FFFD}')),
        "the url's query has an escape that is not UTF-8, which cannot be signed"
    );
    Ok(())
}

/// Refuses a `value` that cannot be part of a header, because `object_store`
/// panics on it. `what` names the value in the error, which never quotes it.
fn check_header_value(value: &str, what: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic()),
        "the credential's {what} cannot be sent in a header: it is empty, or has a blank, a line \
         end or another character that is not visible ASCII"
    );
    Ok(())
}

/// The headers that sign a GET of `url`. The caller checks first that
/// `credential` and `region` fit in a header: `object_store` panics if not.
fn sign(
    credential: &AwsCredential,
    region: &str,
    url: &Url,
) -> anyhow::Result<Vec<(String, String)>> {
    let mut request = HttpRequest::new(HttpRequestBody::empty());
    *request.uri_mut() = url
        .as_str()
        .parse()
        .context("the url cannot be the target of a request")?;
    AwsAuthorizer::new(credential, "s3", region)
        .with_sign_payload(false)
        .try_authorize(&mut request, None)
        .context("sign the request for S3")?;
    request
        .headers()
        .iter()
        .map(|(name, value)| {
            let value = value
                .to_str()
                .with_context(|| format!("the signed request's `{name}` is not text"))?;
            Ok((name.as_str().to_string(), value.to_string()))
        })
        .collect()
}

/// The `aws.s3` presenter: signs an HTTP client's GET of an S3 object.
#[derive(Debug)]
pub struct S3Auth;

#[async_trait::async_trait]
impl CredentialPresenter for S3Auth {
    fn name(&self) -> &str {
        "s3"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: aws_accepts(),
            responds: true,
            reads_request: true,
            helper_fields: s3_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        no_deferred(COMPONENT, &req.config, &[])?;
        let cfg: S3Config = decode_config(COMPONENT, &req.config)?;
        cfg.scope()
            .with_context(|| format!("presenter `{COMPONENT}`"))?;
        Ok(Vec::new())
    }

    /// Renders nothing, because the host itself lets the driver ask.
    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        // This presenter is for HTTP requests only, so each error of
        // `signed_answer` is a refusal. None quotes a key, a token or a query.
        signed_answer(req).or_else(|why| http_helper_refusal(format!("{why:#}")))
    }
}

/// The headers that sign the request. The error says why the credential does
/// not sign it, and the user reads that error.
fn signed_answer(req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
    // The settings say which hosts the credential signs for.
    let config = req.config.as_ref().with_context(|| {
        format!("presenter `{COMPONENT}` was asked without the credential's settings")
    })?;
    let cfg: S3Config = decode_config(COMPONENT, config)?;
    let scope = cfg
        .scope()
        .with_context(|| format!("presenter `{COMPONENT}`"))?;
    let uri = HttpHelperRequest::parse(&req.stdin)?.uri;
    let (url, region) = scope.covers(&uri)?;

    let m = &req.material;
    let key_id = require(m, AWS_ACCESS_KEY_ID, "access key id")?;
    check_header_value(key_id, "access key id")?;
    // A variable that is set but empty means that there is no session token.
    let token = m.field(AWS_SESSION_TOKEN).filter(|t| !t.is_empty());
    if let Some(token) = token {
        check_header_value(token, "session token")?;
    }
    let credential = AwsCredential {
        key_id: key_id.to_string(),
        secret_key: require(m, AWS_SECRET_ACCESS_KEY, "secret access key")?.to_string(),
        token: token.map(str::to_string),
    };
    http_helper_answer(sign(&credential, &region, &url)?)
}

#[cfg(test)]
#[path = "s3_tests.rs"]
pub(crate) mod tests;
