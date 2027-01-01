//! `heph.gcp.gcs_object(...)` declares the download of one Google Cloud
//! Storage object. `heph.gcp.gcs_auth(...)` presents the credential for a
//! private object.
//!
//! `gcs_object` sends no request. It declares an `http_fetch` of the object's
//! URL, and with `extract = True` an `archive.extract` ([`fetch_declare`]).
//! The URL is hashed, so another endpoint or generation gives another key.
//!
//! `gcs_auth` has no presenter of its own, because an access token is a bearer
//! token. It returns what `heph.http_fetch.bearer` returns for the store's
//! host.
//!
//! Both functions are pure.

use anyhow::{Context as _, ensure};
use async_trait::async_trait;
use fetch_declare::bearer::{bearer_for, bearer_ty};
use fetch_declare::object::{BucketObject, Endpoint, UriForm};
use fetch_declare::{Fetch, FetchArgs, NonEmpty};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{opt_string, pure_fn};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::htspec::{FromSpecValue, Spec};
use std::sync::Arc;

/// The host of Google's XML API. A URL's path is the bucket, then the object.
const HOST: &str = "storage.googleapis.com";

/// The host for downloads in a browser. It answers a request without a browser
/// session with a sign-in page, which heph would store as the object.
const BROWSER_HOST: &str = "storage.cloud.google.com";

const URI: UriForm = UriForm {
    scheme: "gs://",
    example: "gs://bucket/object",
    version_arg: "generation",
};

/// Without this header, GCS unpacks an object stored with
/// `Content-Encoding: gzip`. The bytes then do not match the object's checksum.
const HEADERS: &[(&str, &str)] = &[("Accept-Encoding", "gzip")];

/// The arguments of `gcs_object` that name the object; the others are
/// [`FetchArgs`].
#[derive(Spec)]
struct GcsObjectArgs {
    /// The object, `gs://bucket/object`. Write the name as GCS lists it, and do
    /// not percent-encode it. A `#` is part of the name and does not start a
    /// generation.
    #[spec(required)]
    uri: NonEmpty,
    /// One generation of the object: the number that `gcloud storage ls -a`
    /// prints after the `#`. It selects the bytes, but only `sha256` checks
    /// them.
    #[spec(ty = Generation::spec_param_type())]
    generation: Option<Generation>,
    /// Another address of the store: a regional endpoint
    /// (`https://storage.europe-west3.rep.googleapis.com`), a private one, or
    /// an emulator. It may hold a port and a path.
    #[spec(ty = ParamType::String)]
    endpoint: Option<String>,
    /// Set it when you cannot pin the content with `sha256`. It silences the
    /// warning about a missing `sha256` (default `False`).
    unpinned: bool,
}

/// A generation number, written as a number or as its digits.
#[derive(Debug)]
struct Generation(u64);

impl FromSpecValue for Generation {
    fn from_spec_value(v: &Value) -> anyhow::Result<Self> {
        let written = match v {
            Value::Int(n) => n.to_string(),
            Value::Uint(n) => n.to_string(),
            other => String::from_spec_value(other)?,
        };
        written
            .parse::<u64>()
            .ok()
            // Each generation has one spelling, because the URL is hashed.
            // In GCS, 0 means that the object does not exist.
            .filter(|n| *n != 0 && n.to_string() == written)
            .map(Self)
            .with_context(|| {
                format!("must be an object's generation number, as `1712345678901234`, got {v:?}")
            })
    }

    fn spec_param_type() -> ParamType {
        ParamType::union(vec![ParamType::String, ParamType::Int])
    }
}

/// The `gcs_object` function of the plugin named `plugin`.
pub(crate) fn object_def(plugin: &str) -> PluginFnDef {
    let func = Arc::new(GcsObject {
        plugin: plugin.to_string(),
    });
    PluginFnDef {
        name: "gcs_object".to_string(),
        signature: fetch_declare::signature::<GcsObjectArgs>(),
        doc: format!(
            "Declare a target that fetches one Google Cloud Storage object (`http_fetch`). With \
             `extract = True`, declare a second one that unpacks it. Return the main target's \
             address.\n\n\
             Without `credentials` the request is anonymous: heph uses no identity of the \
             machine. A private object takes one credential, with `present = \
             heph.{plugin}.gcs_auth()`. A credential presented for gcloud or a client library \
             (`heph.{plugin}.token_env`) does not work here. Write a second credential target \
             with the same `sources`.\n\n\
             Pin a private object with `sha256`. Without it, the bytes that one identity gets \
             are cached for every identity. `generation` alone does not pin. A pinned private \
             object is stored in the remote cache, for everyone who can read that cache. To \
             prevent that, set `cache = {{\"remote\": False}}`.\n\n{}",
            fetch_declare::args_doc::<GcsObjectArgs>()
        ),
        func,
    }
}

struct GcsObject {
    plugin: String,
}

#[async_trait]
impl PluginFn for GcsObject {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        gcs_object(ctx.pkg, &args).with_context(|| format!("heph.{}.gcs_object", self.plugin))
    }
}

/// Checks an `endpoint`, for both functions.
fn checked_endpoint(endpoint: &str) -> anyhow::Result<Endpoint> {
    let endpoint = Endpoint::parse(endpoint)?;
    ensure!(
        endpoint.host().trim_end_matches('.') != BROWSER_HOST,
        "`endpoint` is {BROWSER_HOST}, which serves browsers only: leave `endpoint` out to \
         download from `https://{HOST}`"
    );
    Ok(endpoint)
}

fn gcs_object(pkg: &str, args: &FnArgs) -> anyhow::Result<FnOutcome> {
    let (fetch_args, own) = FetchArgs::parse(&args.named)?;
    let own = GcsObjectArgs::from(&own)?;
    let BucketObject { bucket, key } = BucketObject::parse(&own.uri.0, URI)?;
    let server = match &own.endpoint {
        // `gcs_auth` makes the same check, so both take the same endpoints.
        Some(endpoint) => checked_endpoint(endpoint)?.base().to_string(),
        None => format!("https://{HOST}"),
    };
    let mut url = format!("{server}/{bucket}/{}", key.encoded);
    if let Some(Generation(generation)) = own.generation {
        url.push_str(&format!("?generation={generation}"));
    }
    fetch_args.declare(
        pkg,
        Fetch {
            url,
            file_name: key.file_name,
            headers: HEADERS,
            unpinned: own.unpinned,
            ..Fetch::default()
        },
    )
}

/// The `gcs_auth` function of the plugin named `plugin`.
pub(crate) fn auth_def(plugin: &str) -> PluginFnDef {
    pure_fn(
        plugin,
        "gcs_auth",
        vec![Param::optional(
            "endpoint",
            ParamType::String,
            Value::Null(),
        )],
        bearer_ty(),
        "Send an OAuth access token with the Google Cloud Storage downloads of heph's own \
         `http_fetch` driver. `heph.gcp.access_token` yields such a token, and \
         `heph.gcp.gcs_object` declares such a download. This function is short for \
         `heph.http_fetch.bearer([\"storage.googleapis.com\"])`. With `endpoint`, it covers the \
         host and port of that server instead: give it the `endpoint` of the `gcs_object`. A URL \
         on any other host fails. heph never fetches it without the credential. For a target that \
         runs gcloud or a client library, use `heph.gcp.token_env`.",
        gcs_auth,
    )
}

/// `heph.gcp.gcs_auth(endpoint)`: the `http_fetch.bearer` helper for the
/// store's host.
fn gcs_auth(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.gcs_auth");
    let host = match opt_string(args, &func, "endpoint")? {
        Some(endpoint) => checked_endpoint(&endpoint).context(func)?.host_and_port(),
        None => HOST.to_string(),
    };
    Ok(bearer_for(host))
}

#[cfg(test)]
#[path = "gcs_object_tests.rs"]
mod tests;
