//! `heph.aws.s3_object(...)`: declares a target that fetches one S3 object.
//!
//! The function sends nothing. It writes the object's URL and declares the
//! `http_fetch` of it. With `extract = True` it also declares the
//! `archive.extract` that unpacks it ([`fetch_declare`]). For a private object,
//! `heph.aws.s3_auth` ([`crate::s3`]) signs the request for the URL written
//! here.
//!
//! The function is pure: the outcome depends only on the arguments and the
//! package. The URL is hashed, so another region, endpoint or version gives
//! another key.

use crate::s3::{check_path, checked_endpoint, is_aws_region};
use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use fetch_declare::{Fetch, FetchArgs, NonEmpty, SEGMENT};
use hcore::htvalue::signature::ParamType;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::htspec::Spec;
use percent_encoding::{AsciiSet, utf8_percent_encode};
use std::sync::Arc;
use url::{Host, Url};

/// What is percent-encoded in a key: all that [`SEGMENT`] encodes, except `/`.
/// S3 encodes the key in the same way to check the signature. It encodes a
/// query value as [`SEGMENT`] does.
const KEY: &AsciiSet = &SEGMENT.remove(b'/');

/// Asks S3 for no content encoding, because the target stores the bytes as they
/// are served.
const HEADERS: &[(&str, &str)] = &[("Accept-Encoding", "identity")];

/// The arguments of `s3_object` that name the object; the others are
/// [`FetchArgs`].
#[derive(Spec)]
struct S3ObjectArgs {
    /// The object, `s3://bucket/key`. Write the key as S3 lists it, not
    /// percent-encoded: `%` stands for itself.
    #[spec(required)]
    uri: NonEmpty,
    /// The AWS region the bucket is in. Required without `endpoint`, and
    /// refused with it.
    #[spec(ty = ParamType::String)]
    region: Option<String>,
    /// The address of an S3-compatible store that is not AWS, for example
    /// `https://objects.acme.dev`. It may hold a port and a path.
    #[spec(ty = ParamType::String)]
    endpoint: Option<String>,
    /// With `endpoint` only: where the URL holds the bucket's name. `"path"`
    /// (the default) puts it in the path, `"virtual"` makes it the first label
    /// of the host.
    #[spec(ty = ParamType::one_of(["path", "virtual"]))]
    addressing: Option<String>,
    /// One version of the object, in a bucket that keeps versions. It selects
    /// the bytes to ask for, but only `sha256` checks them.
    #[spec(ty = ParamType::String)]
    version_id: Option<String>,
    /// Says that the content cannot be pinned with `sha256` (default `False`).
    /// This silences the warning about a missing `sha256`.
    unpinned: bool,
}

/// The `s3_object` function of the plugin named `plugin`.
pub(crate) fn function(plugin: &str) -> PluginFnDef {
    let func = Arc::new(S3Object {
        plugin: plugin.to_string(),
    });
    PluginFnDef {
        name: "s3_object".to_string(),
        signature: fetch_declare::signature::<S3ObjectArgs>(),
        doc: format!(
            "Declare a target fetching one S3 object (`http_fetch`), from AWS or, with \
             `endpoint`, from an S3-compatible store, and with `extract = True` one unpacking \
             it; returns the main target's address. Without `credentials` the request is \
             anonymous: no identity of the machine is used. A private object takes one \
             credential presented with `present = heph.{plugin}.s3_auth()`. A credential has one \
             presentation, so one presented for the aws CLI (`heph.{plugin}.process`) is not it: \
             write a second credential target with the same `sources`.\n\n\
             Pin a private object with `sha256`. Without it, what one identity was served is \
             cached for all of them, and `version_id` does not change that. A pinned private \
             object is stored in the remote cache, for everyone who reads that cache, unless \
             `cache = {{\"remote\": False}}`.\n\n{}",
            fetch_declare::args_doc::<S3ObjectArgs>()
        ),
        func,
    }
}

struct S3Object {
    plugin: String,
}

#[async_trait]
impl PluginFn for S3Object {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        s3_object(ctx.pkg, &args).with_context(|| format!("heph.{}.s3_object", self.plugin))
    }
}

fn s3_object(pkg: &str, args: &FnArgs) -> anyhow::Result<FnOutcome> {
    let (fetch_args, own) = FetchArgs::parse(&args.named)?;
    let own = S3ObjectArgs::from(&own)?;
    let object = Object::parse(&own.uri.0)?;
    let mut url = match (&own.endpoint, &own.region) {
        (Some(_), Some(_)) => bail!(
            "`region` does not go with `endpoint`: remove `region` here. If the store signs for a \
             named region, set it on the credential: `heph.aws.s3_auth(endpoint = ..., region = \
             ...)`"
        ),
        (Some(endpoint), None) => {
            object.url_at(endpoint, Addressing::parse(own.addressing.as_deref())?)?
        }
        (None, region) => {
            ensure!(
                own.addressing.is_none(),
                "`addressing` applies only with `endpoint`"
            );
            object.url_on_aws(region.as_deref())?
        }
    };
    if let Some(version) = &own.version_id {
        ensure!(!version.is_empty(), "`version_id` must not be empty");
        ensure!(
            version != "null",
            "`version_id` is \"null\", which S3 gives an object written without versioning: the \
             next such write replaces it. Drop `version_id`, and pin the content with `sha256`"
        );
        url.push_str("?versionId=");
        url.extend(utf8_percent_encode(version, SEGMENT));
    }
    fetch_args.declare(
        pkg,
        Fetch {
            url,
            file_name: object.file_name,
            headers: HEADERS,
            unpinned: own.unpinned,
            ..Fetch::default()
        },
    )
}

/// Where the URL holds the bucket's name.
#[derive(Debug, Clone, Copy)]
enum Addressing {
    Path,
    Virtual,
}

impl Addressing {
    fn parse(arg: Option<&str>) -> anyhow::Result<Self> {
        match arg {
            None | Some("path") => Ok(Self::Path),
            Some("virtual") => Ok(Self::Virtual),
            Some(other) => {
                bail!("`addressing` must be \"path\" or \"virtual\", got {other:?}")
            }
        }
    }
}

/// The object a `uri` names.
#[derive(Debug)]
struct Object<'a> {
    bucket: &'a str,
    /// Percent-encoded as in S3's signature.
    key: String,
    /// The key's last segment, not percent-encoded.
    file_name: &'a str,
}

impl<'a> Object<'a> {
    /// An error quotes `uri` only after the checks that it holds no password
    /// and no query. A query may hold a signature.
    fn parse(uri: &'a str) -> anyhow::Result<Self> {
        let rest = uri
            .strip_prefix("s3://")
            .context("`uri` must be `s3://bucket/key`")?;
        ensure!(
            !rest.contains('?'),
            "`uri` has a `?`: it takes no query. One version is named with `version_id`, and a \
             private object is fetched with `credentials`"
        );
        let (bucket, key) = rest.split_once('/').unwrap_or((rest, ""));
        ensure!(
            !bucket.is_empty(),
            "`uri` names no bucket: write `s3://bucket/key`"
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
            "`uri` {uri:?} names a bucket and no object: write `s3://bucket/key`"
        );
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
            bucket,
            key: utf8_percent_encode(key, KEY).to_string(),
            file_name,
        })
    }

    fn url_on_aws(&self, region: Option<&str>) -> anyhow::Result<String> {
        let region = region.context(
            "`region` is required: the bucket's AWS region, as `eu-west-1` (or `endpoint`, for an \
             S3-compatible store that is not AWS)",
        )?;
        ensure!(
            !on_an_unlisted_domain(region),
            "`region` {region:?} is not served from amazonaws.com: replace it with `endpoint`, \
             S3's address in that region as AWS documents it, here and on `s3_auth`, which also \
             takes the region"
        );
        ensure!(
            is_aws_region(region),
            "`region` {region:?} is not an AWS region, as `eu-west-1`"
        );
        ensure!(
            !region.starts_with("cn-"),
            "`region` {region:?} is served from another domain: replace it with `endpoint = \
             \"https://s3.{region}.amazonaws.com.cn\"`, here and on `s3_auth`, which also takes \
             the region"
        );
        let Self { bucket, key, .. } = self;
        ensure!(
            (3..=63).contains(&bucket.len())
                && !bucket.contains("..")
                && bucket.split('.').all(is_host_label),
            "{bucket:?} is not the name of an AWS bucket: 3 to 63 lower-case letters, digits, `-` \
             and `.`, starting and ending with a letter or a digit"
        );
        // AWS's certificate covers only one label before `s3`, so a bucket name
        // with a dot goes in the path.
        Ok(if bucket.contains('.') {
            format!("https://s3.{region}.amazonaws.com/{bucket}/{key}")
        } else {
            format!("https://{bucket}.s3.{region}.amazonaws.com/{key}")
        })
    }

    fn url_at(&self, endpoint: &str, addressing: Addressing) -> anyhow::Result<String> {
        // `s3_auth` applies the same rules, so it takes every endpoint that is
        // accepted here.
        let endpoint = checked_endpoint(endpoint)?;
        check_path(endpoint.path()).context("`endpoint`")?;
        let Self { bucket, key, .. } = self;
        let base = match addressing {
            Addressing::Path => {
                format!("{}/{bucket}", endpoint.as_str().trim_end_matches('/'))
            }
            Addressing::Virtual => virtual_base(&endpoint, bucket)?,
        };
        Ok(format!("{base}/{key}"))
    }
}

/// Whether `region` is in an AWS partition whose domain this function does not
/// know. These are the European Sovereign Cloud (`eusc-*`) and the isolated
/// partitions (`us-iso-*`, `us-isob-*`, `eu-isoe-*`).
fn on_an_unlisted_domain(region: &str) -> bool {
    let mut parts = region.split('-');
    parts.next() == Some("eusc") || parts.next().is_some_and(|p| p.starts_with("iso"))
}

/// `endpoint` with `bucket` as the first label of its host.
fn virtual_base(endpoint: &Url, bucket: &str) -> anyhow::Result<String> {
    // Only a loopback host may use http, and `<bucket>.localhost` does not
    // count as one.
    ensure!(
        endpoint.scheme() == "https",
        "`addressing = \"virtual\"` needs an https `endpoint`: no credential signs for a bucket's \
         host over http, so use `addressing = \"path\"`"
    );
    let Some(Host::Domain(host)) = endpoint.host() else {
        bail!(
            "`addressing = \"virtual\"` puts the bucket's name before the host, and `endpoint` is \
             an IP address: use `addressing = \"path\"`"
        );
    };
    ensure!(
        is_host_label(bucket),
        "the bucket {bucket:?} cannot be the first label of a host: use `addressing = \"path\"`"
    );
    let port = endpoint.port().map_or(String::new(), |p| format!(":{p}"));
    Ok(format!(
        "{}://{bucket}.{host}{port}{}",
        endpoint.scheme(),
        endpoint.path().trim_end_matches('/')
    ))
}

/// Whether `s` is one lower-case label of a host name.
fn is_host_label(s: &str) -> bool {
    (1..=63).contains(&s.len())
        && !s.starts_with('-')
        && !s.ends_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
#[path = "s3_object_tests.rs"]
mod tests;
