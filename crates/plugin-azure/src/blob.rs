//! `heph.azure.blob(...)` declares the download of one blob of Azure Blob
//! Storage. `heph.azure.blob_auth(...)` presents the credential for a private
//! blob.
//!
//! `blob` sends no request. It declares an `http_fetch` of the blob's URL, and
//! with `extract = True` an `archive.extract` ([`fetch_declare`]). The URL is
//! hashed, so another endpoint or version gives another key.
//!
//! `blob_auth` has no presenter of its own, because an access token is a bearer
//! token. It returns what `heph.http_fetch.bearer` returns for the account's
//! host.
//!
//! Both functions are pure.

use anyhow::{Context as _, bail, ensure};
use async_trait::async_trait;
use fetch_declare::bearer::{bearer_for, bearer_ty};
use fetch_declare::object::{Endpoint, ObjectKey};
use fetch_declare::{Fetch, FetchArgs, NonEmpty};
use hcore::htvalue::Value;
use hcore::htvalue::signature::{Param, ParamType};
use hplugin::credential::declare::{opt_string, pure_fn_positional};
use hplugin::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use hplugin::htspec::Spec;
use percent_encoding::percent_decode_str;
use std::sync::Arc;

/// What follows the account's name in the host of its blobs.
const HOST_SUFFIX: &str = ".blob.core.windows.net";

const EXAMPLE: &str = "az://container@account.blob.core.windows.net/blob";

/// Azure takes a bearer token or a `versionid` only in a request with a recent
/// `x-ms-version`. The credential does not add the header, because it can
/// change the answer and so must be hashed. An anonymous request has it too, so
/// that `credentials` moves no key. Another value here moves the key of every
/// blob.
const HEADERS: &[(&str, &str)] = &[
    ("Accept-Encoding", "identity"),
    ("x-ms-version", "2023-11-03"),
];

/// The arguments of `blob` that name the blob; the others are [`FetchArgs`].
#[derive(Spec)]
struct BlobArgs {
    /// The blob, `az://container@account.blob.core.windows.net/blob`. Write the
    /// name as Azure lists it, and do not percent-encode it. The blob's https
    /// URL works too, percent-encoded as Azure shows it, without a SAS.
    #[spec(required)]
    uri: NonEmpty,
    /// One version of the blob: the `versionId` that `az storage blob list
    /// --include v` prints, as `2024-05-01T10:20:30.1234567Z`. It selects the
    /// bytes, but only `sha256` checks them.
    #[spec(ty = ParamType::String)]
    version_id: Option<String>,
    /// Another address of the account: one in a sovereign cloud
    /// (`https://acmetools.blob.core.chinacloudapi.cn`), a private one, or an
    /// emulator (`http://127.0.0.1:10000/devstoreaccount1`). It replaces the
    /// host in `uri`, and may hold a port and a path.
    #[spec(ty = ParamType::String)]
    endpoint: Option<String>,
    /// Set it when you cannot pin the content with `sha256`. It silences the
    /// warning about a missing `sha256` (default `False`).
    unpinned: bool,
}

/// The blob that a `uri` names.
#[derive(Debug)]
struct BlobUri<'a> {
    account: &'a str,
    /// Safe in a URL's path as it is.
    container: String,
    /// The blob's name, not percent-encoded.
    name: String,
}

impl<'a> BlobUri<'a> {
    /// No error quotes `uri`, which may hold a SAS or a password.
    fn parse(uri: &'a str) -> anyhow::Result<Self> {
        let form = || format!("`uri` must be `{EXAMPLE}`, or that blob's https URL");
        let az = uri.strip_prefix("az://");
        let rest = az
            .or_else(|| uri.strip_prefix("https://"))
            .with_context(form)?;
        ensure!(
            !rest.contains('?'),
            "`uri` has a `?`: it takes no query, so no SAS. One version is named with \
             `version_id`, and a private blob is fetched with `credentials`"
        );
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let (host, container, name) = if az.is_some() {
            let (container, host) = authority
                .split_once('@')
                .with_context(|| format!("`uri` names no account: write `{EXAMPLE}`"))?;
            (host, container.to_string(), path.to_string())
        } else {
            ensure!(
                !path.contains('#'),
                "`uri` has a `#`, which starts a URL's fragment: write `%23` for one in the \
                 blob's name"
            );
            let (container, name) = path.split_once('/').unwrap_or((path, ""));
            (authority, decoded(container)?, decoded(name)?)
        };
        let account = host
            .strip_suffix(HOST_SUFFIX)
            .filter(|account| is_account(account))
            .with_context(|| {
                format!(
                    "the host in `uri` is not `<account>{HOST_SUFFIX}`, where the account is 3 \
                     to 24 lowercase letters and digits. For an account in another cloud, keep \
                     `<account>{HOST_SUFFIX}` in `uri`, and give the other cloud's address in \
                     `endpoint`"
                )
            })?;
        ensure!(
            !name.is_empty(),
            "`uri` names no blob: write `{EXAMPLE}`. The container of a blob directly under the \
             host is `$root`"
        );
        ensure!(
            is_container(&container),
            "the container in `uri` is not a container name: it is 3 to 63 lowercase letters, \
             digits and single `-`s between them, or a system container such as `$web`"
        );
        Ok(Self {
            account,
            container,
            name,
        })
    }
}

/// A part of an https URL's path, percent-decoded once.
fn decoded(part: &str) -> anyhow::Result<String> {
    let decoded = percent_decode_str(part)
        .decode_utf8()
        .context("the percent-encoding in `uri` is not UTF-8")?;
    Ok(decoded.into_owned())
}

/// Whether `name` can be a storage account's name. Such a name is safe in a
/// URL's host.
fn is_account(name: &str) -> bool {
    (3..=24).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Checks an `endpoint`, for both functions. `account` is the account that the
/// argument `named_by` names. An endpoint of another account would fetch
/// another blob than `uri` says.
fn checked_endpoint(endpoint: &str, account: &str, named_by: &str) -> anyhow::Result<Endpoint> {
    let endpoint = Endpoint::parse(endpoint)?;
    let host = endpoint.host();
    let other = host
        .trim_end_matches('.')
        .strip_suffix(HOST_SUFFIX)
        // The read-only copy of an account in its second region.
        .map(|name| name.strip_suffix("-secondary").unwrap_or(name))
        .filter(|name| is_account(name) && *name != account);
    if let Some(other) = other {
        bail!(
            "`endpoint` is {host}, the address of the account {other}, but {named_by} names the \
             account {account}: name the same account in both, or leave `endpoint` out"
        );
    }
    Ok(endpoint)
}

/// Whether `name` can be a container's name, `$root` and `$web` included. Such
/// a name is safe in a URL's path.
fn is_container(name: &str) -> bool {
    match name.strip_prefix('$') {
        Some(system) => !system.is_empty() && system.bytes().all(|b| b.is_ascii_lowercase()),
        None => {
            (3..=63).contains(&name.len())
                && name.split('-').all(|part| {
                    !part.is_empty()
                        && part
                            .bytes()
                            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
                })
        }
    }
}

/// Whether `id` is written as Azure writes a blob's version: a time in UTC,
/// with seven decimals.
fn is_version_id(id: &str) -> bool {
    const FORM: &[u8] = b"0000-00-00T00:00:00.0000000Z";
    id.len() == FORM.len()
        && id.bytes().zip(FORM).all(|(b, form)| match form {
            b'0' => b.is_ascii_digit(),
            other => b == *other,
        })
}

/// The `blob` function of the plugin named `plugin`.
pub(crate) fn blob_def(plugin: &str) -> PluginFnDef {
    let func = Arc::new(Blob {
        plugin: plugin.to_string(),
    });
    PluginFnDef {
        name: "blob".to_string(),
        signature: fetch_declare::signature::<BlobArgs>(),
        doc: format!(
            "Declare a target that fetches one blob of Azure Blob Storage (`http_fetch`). With \
             `extract = True`, declare a second one that unpacks it. Return the main target's \
             address.\n\n\
             Without `credentials` the request is anonymous: heph uses no identity of the \
             machine. A private blob takes one credential, with `present = \
             heph.{plugin}.blob_auth(\"<account>\")`. Its token must be for the audience \
             `https://storage.azure.com/`. A SAS or an account key does not work here.\n\n\
             Pin a private blob with `sha256`. Without it, the bytes that one identity gets are \
             cached for every identity. `version_id` alone does not pin. A pinned private blob \
             is stored in the remote cache, for everyone who can read that cache. To prevent \
             that, set `cache = {{\"remote\": False}}`.\n\n{}",
            fetch_declare::args_doc::<BlobArgs>()
        ),
        func,
    }
}

struct Blob {
    plugin: String,
}

#[async_trait]
impl PluginFn for Blob {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        blob(ctx.pkg, &args).with_context(|| format!("heph.{}.blob", self.plugin))
    }
}

fn blob(pkg: &str, args: &FnArgs) -> anyhow::Result<FnOutcome> {
    let (fetch_args, own) = FetchArgs::parse(&args.named)?;
    let own = BlobArgs::from(&own)?;
    let uri = BlobUri::parse(&own.uri.0)?;
    let key = ObjectKey::parse(&own.uri.0, &uri.name)?;
    let server = match &own.endpoint {
        // `blob_auth` makes the same check, so both take the same endpoints.
        Some(endpoint) => checked_endpoint(endpoint, uri.account, "`uri`")?
            .base()
            .to_string(),
        None => format!("https://{}{HOST_SUFFIX}", uri.account),
    };
    let mut url = format!("{server}/{}/{}", uri.container, key.encoded);
    if let Some(version) = &own.version_id {
        ensure!(
            is_version_id(version),
            "`version_id` must be a blob's version, as `2024-05-01T10:20:30.1234567Z`, got \
             {version:?}"
        );
        // The `:`s are all that such a time needs encoded.
        url.push_str(&format!("?versionid={}", version.replace(':', "%3A")));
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

/// The `blob_auth` function of the plugin named `plugin`.
pub(crate) fn auth_def(plugin: &str) -> PluginFnDef {
    pure_fn_positional(
        plugin,
        "blob_auth",
        vec![Param::required("account", ParamType::String)],
        vec![Param::optional(
            "endpoint",
            ParamType::String,
            Value::Null(),
        )],
        bearer_ty(),
        "Send a Microsoft Entra access token with the Azure Blob Storage downloads of heph's own \
         `http_fetch` driver, which `heph.azure.blob` declares. The token must be for the \
         audience `https://storage.azure.com/`, as `az account get-access-token --resource \
         https://storage.azure.com/` prints it. `blob_auth(\"acmetools\")` is short for \
         `heph.http_fetch.bearer([\"acmetools.blob.core.windows.net\"])`. With `endpoint`, it \
         covers the host and port of that server instead: give it the `endpoint` of the `blob`. \
         A URL on any other host fails. heph never fetches it without the credential. Azure \
         takes the token only with an `x-ms-version` header: `heph.azure.blob` sets it, and a \
         hand-written `http_fetch` names it in `headers`.",
        blob_auth,
    )
}

/// `heph.azure.blob_auth(account, endpoint)`: the `http_fetch.bearer` helper for
/// the account's host.
fn blob_auth(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.blob_auth");
    let account = match args.positional.first() {
        Some(Value::String(account)) if is_account(account) => account,
        _ => bail!(
            "{func}: `account` must be a storage account's name alone, 3 to 24 lowercase letters \
             and digits, as `acmetools`"
        ),
    };
    let host = match opt_string(args, &func, "endpoint")? {
        Some(endpoint) => checked_endpoint(&endpoint, account, "`account`")
            .context(func)?
            .host_and_port(),
        None => format!("{account}{HOST_SUFFIX}"),
    };
    Ok(bearer_for(host))
}

#[cfg(test)]
#[path = "blob_tests.rs"]
mod tests;
