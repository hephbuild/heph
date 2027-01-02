//! The `http` and `socket` source kinds (`auth.http`, `auth.socket`): one
//! HTTP request whose response is the credential, read as an `exec` source
//! reads its stdout.
//!
//! `$NAME` in a request template (an http `url`, a header value, a socket
//! request's path and body) is a host variable, read through the context at
//! acquire. The HTTP client never reads the environment on its own, because
//! proxies are off. `$$` is a literal `$`, and any other `$` is refused when the
//! declaration is parsed. Material fetched with a `$NAME` carries a digest of
//! the expanded request ([`Material::env_digest`]), and the host never persists
//! such material.
//!
//! Redirects are not followed: a credential request goes only to the host the
//! declaration names. [`MAX_BODY`] bounds the body, and the source's `timeout`
//! bounds the request. Errors name the declared template. No error quotes a
//! header value, the expanded URL or the body.

use super::source::{Declared, Expires, SUN_PATH_MAX, SocketRequest, SourceDecl, SourceKind};
use super::sources::{ExpiryAt, TextShape, expand_home, fill_in_ttl, material_from_text};
use anyhow::Context as _;
use hplugin::credential::Material;
use hplugin::credential::source::{
    Acquired, CredentialSource, FieldMap, MaterialKindDecl, ProbeOutcome, SourceContext, Yield,
};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

/// The largest response body a source reads, in bytes. A token response is a few
/// kilobytes, so a larger body is not one.
pub const MAX_BODY: u64 = 256 * 1024;

/// How long `probe = "connect"` waits for a connection. It must stay well under
/// the host's bound on any probe.
pub const CONNECT_PROBE_BOUND: Duration = Duration::from_secs(5);

/// Render `template`, calling `var` for each `$NAME`.
fn render(
    template: &str,
    mut var: impl FnMut(&str) -> anyhow::Result<String>,
) -> anyhow::Result<String> {
    let mut out = String::with_capacity(template.len());
    let mut chars = template.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') => {
                chars.next();
                out.push('$');
            }
            Some(&n) if n == '_' || n.is_ascii_alphabetic() => {
                let mut name = String::new();
                while let Some(&n) = chars.peek() {
                    if n != '_' && !n.is_ascii_alphanumeric() {
                        break;
                    }
                    name.push(n);
                    chars.next();
                }
                out.push_str(&var(&name)?);
            }
            _ => anyhow::bail!(
                "a `$` starts a host variable (`$NAME`) or is doubled (`$$`) for a literal one; \
                 `${{…}}` is not a template here"
            ),
        }
    }
    Ok(out)
}

/// The `$NAME`s `template` reads, refusing a malformed one.
fn vars_of(template: &str, into: &mut BTreeSet<String>) -> anyhow::Result<()> {
    render(template, |name| {
        into.insert(name.to_string());
        Ok(String::new())
    })
    .map(drop)
}

/// The templates of a request: URL or path, header values, body.
fn templates<'a>(
    first: &'a str,
    headers: &'a BTreeMap<String, String>,
    body: Option<&'a str>,
) -> impl Iterator<Item = &'a str> {
    std::iter::once(first)
        .chain(headers.values().map(String::as_str))
        .chain(body)
}

/// Every `$NAME` an http or socket source reads, for its probe and hint.
pub(crate) fn template_vars(decl: &SourceDecl) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    let each: Vec<&str> = match &decl.kind {
        SourceKind::Http { url, headers, .. } => templates(url, headers, None).collect(),
        SourceKind::Socket { request, .. } => {
            templates(&request.path, &request.headers, request.body.as_deref()).collect()
        }
        _ => Vec::new(),
    };
    for t in each {
        // No error here: parse refuses a declaration with a malformed template.
        drop(vars_of(t, &mut out));
    }
    out
}

/// A header name, as the request will send it.
fn check_header_names(headers: &BTreeMap<String, String>, kind: &str) -> anyhow::Result<()> {
    for name in headers.keys() {
        reqwest::header::HeaderName::from_bytes(name.as_bytes())
            .with_context(|| format!("a `{kind}` source's header {name:?} is not a header name"))?;
    }
    Ok(())
}

/// Parse-time checks on an `http` source: the templates are well formed, the
/// header names are valid, and a URL that starts with a literal is http or
/// https. A URL that starts with a `$NAME` is checked at acquire, once expanded
/// (`Http::url`): the whole endpoint can come from the host, as a CI provider's
/// token URL does.
pub(crate) fn check_http(url: &str, headers: &BTreeMap<String, String>) -> anyhow::Result<()> {
    let mut vars = BTreeSet::new();
    for t in templates(url, headers, None) {
        vars_of(t, &mut vars).context("an `http` source's request")?;
    }
    check_header_names(headers, "http")?;
    let from_host = url.starts_with('$') && !url.starts_with("$$");
    if !from_host && !(url.starts_with("http://") || url.starts_with("https://")) {
        anyhow::bail!("an `http` source's `url` must start with http:// or https://, got {url:?}");
    }
    Ok(())
}

/// Parse-time checks on a `socket` source.
pub(crate) fn check_socket(path: &str, request: &SocketRequest) -> anyhow::Result<()> {
    if path.len() >= SUN_PATH_MAX {
        anyhow::bail!(
            "a `socket` source's `path` is {} bytes; a Unix socket path must be shorter than \
             {SUN_PATH_MAX} bytes on every supported platform",
            path.len()
        );
    }
    if !super::source::SOCKET_METHODS.contains(&request.method.as_str()) {
        anyhow::bail!(
            "a `socket` source's request method is GET or POST, not {:?}",
            request.method
        );
    }
    if request.body.is_some() && request.method == "GET" {
        anyhow::bail!("a `socket` source's request has a `body`, so its `method` is POST");
    }
    if !request.path.starts_with('/') {
        anyhow::bail!(
            "a `socket` source's request path starts with `/`, got {:?}",
            request.path
        );
    }
    let mut vars = BTreeSet::new();
    for t in templates(&request.path, &request.headers, request.body.as_deref()) {
        vars_of(t, &mut vars).context("a `socket` source's request")?;
    }
    check_header_names(&request.headers, "socket")
}

/// A request with every `$NAME` expanded. `env_digest` is the digest of the
/// request, set only when it read at least one variable.
struct Expanded {
    first: String,
    headers: Vec<(String, String)>,
    body: Option<String>,
    env_digest: Option<String>,
}

/// Expand a request's templates from the host environment. An unset variable is
/// an error that names it and never quotes the value of another variable.
fn expand(
    ctx: &dyn SourceContext,
    target: &str,
    first: &str,
    headers: &BTreeMap<String, String>,
    body: Option<&str>,
) -> anyhow::Result<Expanded> {
    let mut read = false;
    let mut get = |name: &str| {
        read = true;
        ctx.env(name)
            .ok_or_else(|| anyhow::anyhow!("${name} is unset"))
    };
    let first = render(first, &mut get)?;
    let headers = headers
        .iter()
        .map(|(k, v)| Ok((k.clone(), render(v, &mut get)?)))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let body = body.map(|b| render(b, &mut get)).transpose()?;
    let env_digest = read.then(|| {
        let canonical = serde_json::json!([target, &first, &headers, &body]).to_string();
        format!("{:032x}", xxhash_rust::xxh3::xxh3_128(canonical.as_bytes()))
    });
    Ok(Expanded {
        first,
        headers,
        body,
        env_digest,
    })
}

/// Probe skip for a template variable that is unset, if any.
fn unset_var(ctx: &dyn SourceContext, decl_vars: &BTreeSet<String>) -> Option<ProbeOutcome> {
    let unset: Vec<&str> = decl_vars
        .iter()
        .map(String::as_str)
        .filter(|n| ctx.env(n).is_none())
        .collect();
    (!unset.is_empty()).then(|| ProbeOutcome::skip(format!("{} unset", unset.join(", "))))
}

/// The error for a failed send. It never quotes a header or the URL, which may
/// hold an expanded variable.
fn send_error(e: reqwest::Error, what: &str, timeout: Duration) -> anyhow::Error {
    if e.is_timeout() {
        return anyhow::anyhow!(
            "{what} did not answer within {}",
            hcore::units::format_duration(timeout)
        );
    }
    anyhow::Error::new(e.without_url()).context(format!("{what} failed"))
}

/// Send one request and read its body, up to the bound. This blocks, so do not
/// run it on an async worker.
fn send(
    client: reqwest::blocking::ClientBuilder,
    method: reqwest::Method,
    url: reqwest::Url,
    exp: &Expanded,
    what: &str,
    timeout: Duration,
) -> anyhow::Result<Vec<u8>> {
    use std::io::Read as _;
    let client = client
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .timeout(timeout)
        .build()
        .context("build the HTTP client")?;
    let mut req = client.request(method, url);
    for (name, value) in &exp.headers {
        // The parse error names no byte of the value.
        let mut v = reqwest::header::HeaderValue::from_str(value).with_context(|| {
            format!("{what}: header `{name}` is not a valid header value once expanded")
        })?;
        v.set_sensitive(true);
        req = req.header(name.as_str(), v);
    }
    if let Some(body) = &exp.body {
        req = req.body(body.clone());
    }
    let resp = req.send().map_err(|e| send_error(e, what, timeout))?;
    let status = resp.status();
    if status.is_redirection() {
        anyhow::bail!(
            "{what} answered {status}: redirects are not followed, so a credential request \
             never reaches a host the declaration does not name"
        );
    }
    if !status.is_success() {
        anyhow::bail!("{what} answered {status}");
    }
    let mut body = Vec::new();
    resp.take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|e| {
            if e.get_ref()
                .and_then(|i| i.downcast_ref::<reqwest::Error>())
                .is_some_and(reqwest::Error::is_timeout)
            {
                anyhow::anyhow!(
                    "{what} did not answer within {}",
                    hcore::units::format_duration(timeout)
                )
            } else {
                anyhow::anyhow!("{what}: reading the response failed ({})", e.kind())
            }
        })?;
    if u64::try_from(body.len()).unwrap_or(u64::MAX) > MAX_BODY {
        anyhow::bail!("{what} answered with more than {MAX_BODY} bytes, which is no token");
    }
    Ok(body)
}

/// Material from a response body. No error quotes the body, which holds the
/// secret.
fn material_from_body(
    what: &str,
    body: Vec<u8>,
    shape: TextShape<'_>,
    env_digest: Option<String>,
    ttl: Option<u64>,
) -> anyhow::Result<Material> {
    let text = String::from_utf8(body).map_err(|e| {
        anyhow::anyhow!(
            "{what} answered with something that is not UTF-8 (from byte {})",
            e.utf8_error().valid_up_to()
        )
    })?;
    if text.trim().is_empty() {
        anyhow::bail!("{what} answered with an empty body");
    }
    let mut material = material_from_text(&text, shape).with_context(|| what.to_string())?;
    material.env_digest = env_digest;
    Ok(fill_in_ttl(material, ttl))
}

fn config<T: for<'de> Deserialize<'de>>(kind: &str, v: &serde_json::Value) -> anyhow::Result<T> {
    serde_json::from_value(v.clone()).with_context(|| format!("read the `{kind}` source"))
}

/// A TCP connect to `url`'s host and port within `bound`: `None` when one is
/// accepted, else the reason. The reason names the declared template, never the
/// expanded URL.
pub async fn connect_probe(url: &reqwest::Url, declared: &str, bound: Duration) -> Option<String> {
    use std::net::ToSocketAddrs as _;
    let Some(port) = url.port_or_known_default() else {
        return Some(format!("{declared} names no port"));
    };
    // An IPv6 host has brackets in a URL, and the resolver takes it without.
    let Some(host) = url
        .host_str()
        .map(|h| h.trim_start_matches('[').trim_end_matches(']').to_string())
    else {
        return Some(format!("{declared} names no host"));
    };
    let declared = declared.to_string();
    hcore::blocking::run(move || {
        let deadline = std::time::Instant::now() + bound;
        let addrs = match (host.as_str(), port).to_socket_addrs() {
            Ok(a) => a,
            Err(e) => {
                return Some(format!(
                    "{declared}: its host does not resolve ({})",
                    e.kind()
                ));
            }
        };
        let mut last = None;
        for addr in addrs {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                break;
            }
            match std::net::TcpStream::connect_timeout(&addr, left) {
                Ok(_) => return None,
                Err(e) => last = Some(e.kind()),
            }
        }
        Some(format!(
            "nothing accepted a connection for {declared} within {} ({})",
            hcore::units::format_duration(bound),
            last.map_or_else(|| "no address".to_string(), |k| k.to_string())
        ))
    })
    .await
}

/// `auth.http`.
pub(super) struct Http;

#[derive(Deserialize)]
struct HttpConfig {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    fields: FieldMap,
    /// A path, or a JWT's `exp`. No other source kind reads a JWT.
    expires: Option<Expires>,
    #[serde(default)]
    probe: super::source::HttpProbe,
    timeout_ms: u64,
    yields: Option<String>,
    ttl: Option<u64>,
}

impl HttpConfig {
    fn shape<'a>(&'a self, kinds: &'a [MaterialKindDecl]) -> anyhow::Result<TextShape<'a>> {
        Ok(TextShape {
            fields: &self.fields,
            expires: self.expires.as_ref().map(Expires::at),
            declared: Declared::find(self.yields.as_deref(), kinds)?,
        })
    }

    fn vars(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for t in templates(&self.url, &self.headers, None) {
            drop(vars_of(t, &mut out));
        }
        out
    }

    fn what(&self) -> String {
        let shown = self
            .url
            .split_once('?')
            .map_or(self.url.as_str(), |(u, _)| u);
        format!("the GET of {shown}")
    }

    fn url(&self, expanded: &str) -> anyhow::Result<reqwest::Url> {
        let url = reqwest::Url::parse(expanded)
            .map_err(|e| anyhow::anyhow!("{} is not a URL once expanded ({e})", self.what()))?;
        if !matches!(url.scheme(), "http" | "https") {
            anyhow::bail!("{} is not http or https once expanded", self.what());
        }
        Ok(url)
    }
}

#[async_trait::async_trait]
impl CredentialSource for Http {
    fn name(&self) -> &str {
        "http"
    }

    async fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let cfg: HttpConfig = self::config("http", config)?;
        cfg.shape(kinds)?.yields()
    }

    /// The probe never sends a request. The source applies when its `when` holds
    /// and its variables are set. `probe = "connect"` adds a bounded TCP
    /// connect.
    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        let cfg: HttpConfig = self::config("http", config)?;
        if let Some(skip) = unset_var(ctx, &cfg.vars()) {
            return Ok(skip);
        }
        if cfg.probe == super::source::HttpProbe::Connect {
            let exp = expand(ctx, "http", &cfg.url, &BTreeMap::new(), None)?;
            let url = cfg.url(&exp.first)?;
            if let Some(reason) = connect_probe(&url, &cfg.what(), CONNECT_PROBE_BOUND).await {
                return Ok(ProbeOutcome::skip(reason));
            }
        }
        Ok(ProbeOutcome::Applies)
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: HttpConfig = self::config("http", config)?;
        let what = cfg.what();
        let exp =
            expand(ctx, "http", &cfg.url, &cfg.headers, None).with_context(|| what.clone())?;
        let url = cfg.url(&exp.first)?;
        let timeout = Duration::from_millis(cfg.timeout_ms);
        let (body, exp) = {
            let what = what.clone();
            hcore::blocking::run(move || {
                let body = send(
                    reqwest::blocking::Client::builder()
                        .tls_certs_merge(ca_roots::client::certificates()),
                    reqwest::Method::GET,
                    url,
                    &exp,
                    &what,
                    timeout,
                )?;
                anyhow::Ok((body, exp))
            })
            .await?
        };
        let material = material_from_body(
            &what,
            body,
            cfg.shape(ctx.kinds())?,
            exp.env_digest,
            cfg.ttl,
        )?;
        Ok(Acquired::Material(material))
    }
}

/// `auth.socket`.
pub(super) struct Socket;

#[derive(Deserialize)]
struct SocketConfig {
    path: String,
    request: SocketRequest,
    #[serde(default)]
    fields: FieldMap,
    expires: Option<String>,
    timeout_ms: u64,
    yields: Option<String>,
    ttl: Option<u64>,
}

impl SocketConfig {
    fn shape<'a>(&'a self, kinds: &'a [MaterialKindDecl]) -> anyhow::Result<TextShape<'a>> {
        Ok(TextShape {
            fields: &self.fields,
            expires: self.expires.as_deref().map(ExpiryAt::Path),
            declared: Declared::find(self.yields.as_deref(), kinds)?,
        })
    }

    fn vars(&self) -> BTreeSet<String> {
        let r = &self.request;
        let mut out = BTreeSet::new();
        for t in templates(&r.path, &r.headers, r.body.as_deref()) {
            drop(vars_of(t, &mut out));
        }
        out
    }

    /// The socket file: `~/` from `HOME`, relative from the workspace root.
    fn socket_path(&self, ctx: &dyn SourceContext) -> PathBuf {
        let p = expand_home(ctx, &self.path);
        if p.is_relative() {
            ctx.root().join(p)
        } else {
            p
        }
    }

    fn what(&self) -> String {
        format!(
            "the {} of {} over {}",
            self.request.method, self.request.path, self.path
        )
    }
}

#[async_trait::async_trait]
impl CredentialSource for Socket {
    fn name(&self) -> &str {
        "socket"
    }

    async fn yields(
        &self,
        config: &serde_json::Value,
        kinds: &[MaterialKindDecl],
    ) -> anyhow::Result<Yield> {
        let cfg: SocketConfig = self::config("socket", config)?;
        cfg.shape(kinds)?.yields()
    }

    /// Applies when the socket exists and each variable the request reads is
    /// set. It opens no connection.
    async fn probe(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<ProbeOutcome> {
        use std::os::unix::fs::FileTypeExt as _;
        let cfg: SocketConfig = self::config("socket", config)?;
        if let Some(skip) = unset_var(ctx, &cfg.vars()) {
            return Ok(skip);
        }
        let path = cfg.socket_path(ctx);
        Ok(match std::fs::metadata(&path) {
            Ok(m) if m.file_type().is_socket() => ProbeOutcome::Applies,
            Ok(_) => ProbeOutcome::skip(format!("{} is not a socket", path.display())),
            Err(_) => ProbeOutcome::skip(format!("{} does not exist", path.display())),
        })
    }

    async fn acquire(
        &self,
        ctx: &dyn SourceContext,
        config: &serde_json::Value,
    ) -> anyhow::Result<Acquired> {
        let cfg: SocketConfig = self::config("socket", config)?;
        let what = cfg.what();
        let path = cfg.socket_path(ctx);
        let len = path.as_os_str().len();
        if len >= SUN_PATH_MAX {
            anyhow::bail!(
                "{what}: the socket path is {len} bytes once expanded; a Unix socket path must be \
                 shorter than {SUN_PATH_MAX} bytes"
            );
        }
        let r = &cfg.request;
        let target = path.to_string_lossy().into_owned();
        let exp = expand(ctx, &target, &r.path, &r.headers, r.body.as_deref())
            .with_context(|| what.clone())?;
        let url = reqwest::Url::parse("http://localhost/")
            .and_then(|base| base.join(&exp.first))
            .map_err(|e| anyhow::anyhow!("{what}: not a request path once expanded ({e})"))?;
        let method = reqwest::Method::from_bytes(r.method.as_bytes())
            .with_context(|| format!("{what}: method"))?;
        let timeout = Duration::from_millis(cfg.timeout_ms);
        let (body, exp) = {
            let what = what.clone();
            hcore::blocking::run(move || {
                let body = send(
                    reqwest::blocking::Client::builder().unix_socket(path),
                    method,
                    url,
                    &exp,
                    &what,
                    timeout,
                )?;
                anyhow::Ok((body, exp))
            })
            .await?
        };
        let material = material_from_body(
            &what,
            body,
            cfg.shape(ctx.kinds())?,
            exp.env_digest,
            cfg.ttl,
        )?;
        Ok(Acquired::Material(material))
    }
}

#[cfg(test)]
mod tests;
