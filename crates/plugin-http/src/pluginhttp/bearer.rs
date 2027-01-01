//! `heph.http_fetch.bearer(hosts)` and its presenter, which authenticates a
//! request of an HTTP client with `Authorization: Bearer <token>`.
//!
//! The client asks the presenter for the headers of each request
//! ([`HttpHelperRequest`]). So the token is read only when it is needed, and is
//! never in a file or a variable.
//!
//! The presenter decides which URLs get the token. The host must be one that
//! the credential names, and the scheme must be `https`. Only a loopback host
//! may use `http`.

use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::htvalue::signature::Param;
use hplugin::credential::declare::{
    positional_strings, presentation_ty_with, pure_fn_positional, strs,
};
use hplugin::credential::kit::{
    HttpHelperRequest, accepts, decode_config, helper_fields, http_helper_answer,
    http_helper_refusal, no_deferred, require,
};
use hplugin::credential::{
    CheckRequest, Claim, CredentialPresenter, HelperField, HelperFieldType, PresentRequest,
    PresenterDecl, Rendered, RespondRequest, helper_dict_ty,
};
use hplugin::function::{FnArgs, PluginFnDef};
use std::collections::HashMap;
use std::sync::Arc;

/// The full name of the presenter: the plugin
/// ([`DRIVER_NAME`](super::DRIVER_NAME)) and its local name.
const COMPONENT: &str = "http_fetch.bearer";

/// The material field that holds the bearer token.
const TOKEN: &str = "token";

/// Every presenter that this plugin provides.
pub fn presenters() -> Vec<Arc<dyn CredentialPresenter>> {
    vec![Arc::new(Bearer)]
}

/// The BUILD functions of the plugin. `plugin` is its configured name.
pub fn functions(plugin: &str) -> Vec<PluginFnDef> {
    vec![pure_fn_positional(
        plugin,
        "bearer",
        vec![Param::required("hosts", strs())],
        vec![],
        presentation_ty_with(helper_dict_ty(COMPONENT, &bearer_helper_fields())),
        "Present the credential's `token` as `Authorization: Bearer <token>` on the requests \
         that heph's own drivers send (`http_fetch`) to `hosts`, one host or a list. A host \
         matches exactly: no wildcard, and a port only when the entry names it \
         (`git.corp.example:8443`). The token goes over https only, except to a loopback host. \
         A URL on any other host fails instead of being fetched without the credential. A fetch \
         with a `sha256` goes to the remote cache like any other, and whoever can read that \
         cache can read the file. To keep a private file out of it, set \
         `cache = {\"remote\": False}` on the fetch.",
        bearer,
    )]
}

fn bearer(plugin: &str, args: &FnArgs) -> anyhow::Result<Value> {
    let func = format!("heph.{plugin}.bearer");
    let hosts = positional_strings(args, &func, "`hosts`")?;
    parse_hosts(&hosts).with_context(|| func)?;
    Ok(Value::Map(HashMap::from([(
        "helper".to_string(),
        Value::Map(HashMap::from([
            (
                "presenter".to_string(),
                Value::String(COMPONENT.to_string()),
            ),
            (
                "hosts".to_string(),
                Value::List(hosts.into_iter().map(Value::String).collect()),
            ),
        ])),
    )])))
}

/// The fields of [`BearerConfig`], as the presenter declares them.
fn bearer_helper_fields() -> Vec<HelperField> {
    helper_fields(&[("hosts", HelperFieldType::Strings)])
}

/// The settings of `helper`, without its `presenter`.
#[derive(Default, serde::Deserialize)]
#[cfg_attr(test, derive(serde::Serialize))]
#[serde(default, deny_unknown_fields)]
struct BearerConfig {
    hosts: Vec<String>,
}

/// One entry of `hosts`.
#[derive(Debug, PartialEq, Eq)]
struct HostEntry {
    host: url::Host<String>,
    port: Option<u16>,
}

impl HostEntry {
    /// Parses `entry`, a host as a URL writes it, with or without a port.
    ///
    /// This code splits off the port itself, because the URL parser drops a
    /// default port: `h:443` would mean the same as `h`. The URL parser does
    /// parse the host, so the host has the same form as in a request's URL.
    fn parse(entry: &str) -> anyhow::Result<Self> {
        // This check must be first. Such an entry may hold a password, and the
        // later messages quote the entry.
        anyhow::ensure!(
            !entry.contains(['/', '@', '?', '#', '\\', '%']),
            "it is more than a host: write the host alone, as `git.corp.example`"
        );
        anyhow::ensure!(!entry.trim().is_empty(), "it is empty");
        anyhow::ensure!(
            !entry.contains('*'),
            "{entry:?} has a wildcard, and a host is matched exactly: name each host"
        );
        // The colons inside the brackets of an IPv6 address start no port.
        let after_address = entry.rfind(']').map_or(0, |i| i + 1);
        let (address, rest) = entry.split_at(after_address);
        let (name, port) = match rest.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (rest, None),
        };
        let host = match (address, name) {
            ("", name) => name,
            (address, "") => address,
            _ => anyhow::bail!("{entry:?} is not a host"),
        };
        let port = match port {
            None => None,
            Some(p) if p.contains(':') => anyhow::bail!(
                "{entry:?} is not a host with a port: an IPv6 address goes in brackets, as `[::1]`"
            ),
            Some(p) => Some(
                p.parse::<u16>()
                    .ok()
                    // `parse` accepts a `+` sign, which a port cannot have.
                    .filter(|n| *n != 0 && p.bytes().all(|b| b.is_ascii_digit()))
                    .with_context(|| format!("{entry:?} has no valid port after its `:`"))?,
            ),
        };
        let host = url::Host::parse(host).with_context(|| format!("{entry:?} is not a host"))?;
        Ok(Self { host, port })
    }

    /// Whether this entry covers `url`. The host must match exactly. An entry
    /// without a port covers only the default port of the URL's scheme.
    fn covers(&self, url: &url::Url) -> bool {
        let port = match self.port {
            // `Url` drops the default port of its scheme.
            None => url.port().is_none(),
            Some(port) => url.port_or_known_default() == Some(port),
        };
        port && url.host().is_some_and(|h| h.to_owned() == self.host)
    }
}

fn parse_hosts(hosts: &[String]) -> anyhow::Result<Vec<HostEntry>> {
    anyhow::ensure!(
        !hosts.is_empty(),
        "`hosts` needs at least one host, or the credential covers nothing"
    );
    hosts
        .iter()
        .enumerate()
        .map(|(i, h)| HostEntry::parse(h).with_context(|| format!("`hosts` entry {}", i + 1)))
        .collect()
}

/// The `hosts` entry that covers `url`.
pub(super) fn shown_host(url: &url::Url) -> String {
    let host = url.host_str().unwrap_or_default();
    match url.port() {
        Some(port) => format!("{host}:{port}"),
        None => host.to_string(),
    }
}

/// Whether a bearer header can hold `token`. It must be visible ASCII without
/// blanks.
fn is_header_token(token: &str) -> bool {
    !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic())
}

/// Gives an HTTP client the bearer header for a request to one of the
/// credential's `hosts`.
#[derive(Debug)]
pub struct Bearer;

#[async_trait::async_trait]
impl CredentialPresenter for Bearer {
    fn name(&self) -> &str {
        "bearer"
    }

    fn declaration(&self) -> PresenterDecl {
        PresenterDecl {
            accepts: vec![accepts(TOKEN, &[TOKEN], true)],
            responds: true,
            reads_request: true,
            helper_fields: bearer_helper_fields(),
            ..PresenterDecl::default()
        }
    }

    async fn check(&self, req: &CheckRequest) -> anyhow::Result<Vec<Claim>> {
        no_deferred(COMPONENT, &req.config, &[])?;
        let cfg: BearerConfig = decode_config(COMPONENT, &req.config)?;
        parse_hosts(&cfg.hosts).with_context(|| format!("presenter `{COMPONENT}`"))?;
        Ok(Vec::new())
    }

    /// Renders nothing, because the host itself lets the driver ask.
    async fn present(&self, _req: &PresentRequest) -> anyhow::Result<Rendered> {
        Ok(Rendered::default())
    }

    async fn respond(&self, req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
        // This presenter is for HTTP requests only, so each error of `answer`
        // is a refusal. None quotes the token or a query.
        answer(req).or_else(|why| http_helper_refusal(format!("{why:#}")))
    }
}

fn answer(req: &RespondRequest) -> anyhow::Result<Vec<u8>> {
    // Without the config, nothing says which hosts may get the token, so no
    // host gets it.
    let config = req.config.as_ref().with_context(|| {
        format!("presenter `{COMPONENT}` was asked without the credential's hosts")
    })?;
    let cfg: BearerConfig = decode_config(COMPONENT, config)?;
    let entries = parse_hosts(&cfg.hosts).with_context(|| format!("presenter `{COMPONENT}`"))?;
    let uri = HttpHelperRequest::parse(&req.stdin)?.uri;
    super::auth::check_url(&uri)?;
    let url = url::Url::parse(&uri)
        .with_context(|| format!("parse url {:?}", hfetch::redact_url(&uri)))?;
    anyhow::ensure!(
        entries.iter().any(|e| e.covers(&url)),
        "the credential covers {}, not {}: add it to the `hosts` of `heph.http_fetch.bearer` \
             if the token is meant for it",
        cfg.hosts.join(", "),
        shown_host(&url)
    );
    let token = require(&req.material, &[TOKEN], "bearer token")?;
    anyhow::ensure!(
        is_header_token(token),
        "the credential's `{TOKEN}` cannot be sent in a header: it is empty, or has a blank, \
             a line end or another character that is not visible ASCII"
    );
    http_helper_answer([("Authorization", format!("Bearer {token}"))])
}

#[cfg(test)]
#[path = "bearer_tests.rs"]
mod tests;
