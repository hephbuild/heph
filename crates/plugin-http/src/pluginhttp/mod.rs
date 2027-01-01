//! The `http_fetch` driver: downloads a URL into a cacheable file output.
//!
//! One target fetches one file. A part of the URL that varies per address is a
//! declared param. The host substitutes it before this driver parses the url
//! (`docs/ATTACH.md`). So one target definition serves every platform, version
//! or other axis that a caller asks for:
//!
//! ```text
//! //tools:protolint@goos=darwin,goarch=arm64
//!   url = "https://…/v1.2.3/protolint_${param:goos}_${param:goarch}"
//!       → https://…/v1.2.3/protolint_darwin_arm64
//! ```
//!
//! The target hashes the substituted URL, so each combination of params has its
//! own cache entry. The driver itself renders nothing: a `{…}` in a url is text.
//!
//! Another target may compute the URL, with `url = "${read://pkg:name}"` (a
//! deferred value, `docs/DEFERRED_VALUES.md`). The def then holds the reference,
//! and the producer's content reaches the key through an edge that the host
//! appends. The driver checks the resolved URL at run, as it checks a literal
//! one at parse. `heph.gh.release_asset` uses this to fetch a private asset by
//! the API URL in its release JSON.
//!
//! A fetch has no side effects and is content-addressed, as any other target.
//! When `sha256` is set, a file that does not match is removed and the target
//! fails. So a changed remote file never gets into the cache.
//!
//! The answer must be a 200, or a 206 when `headers` sets a `Range`. Any other
//! answer fails. The body is stored as sent, whatever its `Content-Encoding`.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hdriver_support::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{Output, TargetDef};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Deferred,
    ParseRequest, ParseResponse, TargetAddr,
};
use hplugin::htspec::{Spec, TargetSpecCache};
use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use xxhash_rust::xxh3::Xxh3Default;

mod auth;
pub mod bearer;
mod helper;

pub const DRIVER_NAME: &str = "http_fetch";

/// Config for an `http_fetch` target.
#[derive(Spec)]
struct HttpFetchSpec {
    /// URL to download. A part that varies per address is a declared param,
    /// `url = "…/tool_${param:goos}"` with a `goos` entry in the target's
    /// `params`, which the host substitutes before this driver parses the
    /// url (`docs/ATTACH.md`): `:tool@goos=linux` fetches `…/tool_linux`.
    /// The driver renders nothing itself: a `{goos}` in a url is text.
    ///
    /// Or a URL computed by another target: `${read://pkg:name}` is that
    /// target's single output, substituted at run (`docs/DEFERRED_VALUES.md`).
    /// Such a url takes no other `${…}` reference, needs `out` (there is no
    /// URL to name the file after at parse), and is checked at run as a
    /// literal one is at parse. The def hash covers the reference as written;
    /// the producer's content reaches the key through its edge.
    #[spec(required)]
    url: Deferred<String>,
    /// Expected SHA-256 of the downloaded bytes (hex). Omitted → the file is
    /// fetched **unverified**: the target is then only as reproducible as the
    /// remote server. The driver warns unless `cache = False` (the content is
    /// re-fetched every run) or `unpinned = True`.
    #[spec(ty = ParamType::String)]
    sha256: Option<String>,
    /// The content is deliberately not pinned: it changes on the server while
    /// still meaning the same thing (an API response carrying a counter), so
    /// no `sha256` can be written for it. Silences the unverified-download
    /// warning and the credentials-without-`sha256` one. Refused together
    /// with `sha256`. Never hashed: it changes no byte the target produces.
    ///
    /// Setting it, the author asserts the content is semantically stable and,
    /// with `credentials`, the same bytes for every identity that can read the
    /// URL; heph does not check either. The cache key is the URL and headers,
    /// not the bytes, so a cached entry that has gone stale is refreshed with
    /// `heph run --force <this target>`.
    unpinned: bool,
    /// Targets to refresh when the fetched url turns out stale, as addresses
    /// relative to the package (`[":tool_release"]`). Only with a computed
    /// `url` (`${read://…}`): when the server answers 404, the error says
    /// `heph run --force <addr>` for each, naming the cached lookup the url was
    /// derived from rather than the producer of the url. Never hashed: it only
    /// words an error.
    refresh: Vec<String>,
    /// Output filename, relative to the target's package. Defaults to the URL's
    /// last path segment (`…/heph-govet_linux_amd64` → `heph-govet_linux_amd64`),
    /// which is what the server is serving; set it to rename the fetched file.
    #[spec(ty = ParamType::String)]
    out: Option<String>,
    /// Mark the fetched file executable (a downloaded tool binary).
    executable: bool,
    /// Extra request headers, e.g. `{"Accept": "application/octet-stream"}`
    /// for a GitHub release asset through the API. Hashed: a header can change
    /// what the server answers, so it is part of the target's identity. Names
    /// are case-insensitive (two spellings of one name are refused). Secrets
    /// are refused here (`Authorization`, `Proxy-Authorization`, `Cookie`; use
    /// `credentials`), and so are the headers the client owns (`Host`,
    /// `Content-Length`, `Transfer-Encoding`, `Connection`). A `User-Agent`
    /// replaces the default `heph/<version>`.
    headers: BTreeMap<String, String>,
    /// Credentials to fetch with, as addresses of `credential` targets. Name
    /// one of these:
    ///
    /// - One credential presented for HTTP requests, such as with
    ///   `heph.http_fetch.bearer([...])`.
    /// - Any number presented with `heph.auth.netrc([...])`. The URL's host gets
    ///   the basic auth of the netrc entry that names it.
    ///
    /// A URL that they do not cover is an error, never an anonymous request. A
    /// redirect to another server is followed without the credential. When this
    /// is empty, the fetch is anonymous, and your own `~/.netrc` is not read.
    ///
    /// A credential is not an input, and nothing about it reaches the cache
    /// key. If a server gives two identities different bytes, both would share
    /// one cache entry. So set `sha256`, `cache = False` or `unpinned = True`
    /// (see `unpinned`).
    credentials: Vec<String>,
    /// Caching for the fetched file. Defaults to on for both the local and
    /// remote cache: a fetch is content-addressed (pinned by `sha256`), so it
    /// is safe to share. `cache = False` disables both tiers; the dict form
    /// `{enabled, remote, history}` toggles them independently (e.g.
    /// `cache = {"remote": False}` keeps the fetch local-only).
    cache: TargetSpecCache,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. A fetch waits on the network, so the driver advertises
    /// `cpu` 0.1 ([`Resources::IO_CPU`](hplugin::driver::Resources::IO_CPU))
    /// when the target declares none. Never hashed.
    resources: hplugin::driver::Resources,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct HttpFetchDef {
    /// The URL as written (any `${param:…}` already substituted by the host),
    /// or the unresolved `${read:…}` text of a deferred one. Serialized as the
    /// plain string either way (`Deferred` is transparent), and hashed without
    /// the address of a `${read:…}`.
    url: Deferred<String>,
    sha256: String,
    /// Package-relative output path.
    out: String,
    executable: bool,
    /// Extra request headers, names lowercased, sorted by name.
    #[serde(default)]
    headers: Vec<(String, String)>,
    /// The spec's `unpinned`. Only silences warnings, so it is not hashed.
    #[serde(default)]
    unpinned: bool,
    /// The spec's `refresh`, each a full `//pkg:name`. Only words the error
    /// of a stale computed url, so it is not hashed.
    #[serde(default)]
    refresh: Vec<String>,
}

/// Bump to invalidate cached fetches when the output layout changes.
const HTTP_FETCH_FORMAT_VERSION: u32 = 1;

/// Increase this when the driver accepts other answers as the file. It
/// invalidates the cached fetches that have no `sha256`.
///
/// Entries from before version 1 may hold an error page or an unpacked gzip
/// body. Version 1 accepts only a 200, or a requested 206, and stores the body
/// as sent.
const UNPINNED_CONTENT_VERSION: u32 = 1;

impl Hash for HttpFetchDef {
    fn hash<H: Hasher>(&self, state: &mut H) {
        HTTP_FETCH_FORMAT_VERSION.hash(state);
        self.url.hash(state);
        self.sha256.hash(state);
        self.out.hash(state);
        self.executable.hash(state);
        // Only when set, so a target without headers keeps the key that an older
        // heph, which has no `headers`, gives it.
        if !self.headers.is_empty() {
            self.headers.hash(state);
        }
        // A pinned fetch does not need this, because its bytes were checked.
        if self.sha256.is_empty() {
            UNPINNED_CONTENT_VERSION.hash(state);
        }
    }
}

pub struct Driver;

#[async_trait]
impl ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        HttpFetchSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec =
            HttpFetchSpec::from(&req.target_spec.config).context("parse http_fetch config")?;

        let deferred = hcore::template::has_deferred_ref(spec.url.raw());
        let (url, out_rel) = if deferred {
            // Held unresolved: the host substitutes the producer's bytes at
            // run, and its content reaches `hashin` through the edge it
            // appends. Nothing to render and nothing to name the file after.
            check_deferred_url(spec.url.raw()).with_context(|| addr.format())?;
            let out = spec.out.with_context(|| {
                format!(
                    "{}: the url {:?} is computed at run, so there is no URL to name the file \
                     after at parse; set `out`",
                    addr.format(),
                    spec.url.raw()
                )
            })?;
            (spec.url, out)
        } else {
            // Held as written: the host has already substituted any
            // `${param:…}`, and a brace left in it is text.
            let out = match spec.out {
                Some(out) => out,
                None => file_name_of(spec.url.raw()).with_context(|| {
                    format!(
                        "{:?} has no file name — set `out` explicitly",
                        hfetch::redact_url(spec.url.raw())
                    )
                })?,
            };
            (spec.url, out)
        };
        let pkg = addr.package.as_str();
        let out = if pkg.is_empty() {
            out_rel
        } else {
            format!("{pkg}/{out_rel}")
        };

        let credential_inputs =
            hdriver_support::credential::inputs(&spec.credentials, &addr.package)?;
        let cache: hplugin::driver::targetdef::CacheConfig = spec.cache.into();
        let sha256 = spec.sha256.unwrap_or_default();
        // A computed url is checked at run, once it exists (`run` repeats the
        // check for every url, so neither path can skip it).
        // The literal url is quoted without its userinfo or query: the check
        // refuses a url that carries a password, which must not be printed.
        if !credential_inputs.is_empty() && !deferred {
            auth::check_url(url.raw()).with_context(|| {
                format!(
                    "{}: `url` {:?}",
                    addr.format(),
                    hfetch::redact_url(url.raw())
                )
            })?;
        }
        if spec.unpinned && !sha256.is_empty() {
            anyhow::bail!(
                "{}: `unpinned = True` and `sha256` contradict each other; drop one",
                addr.format()
            );
        }
        if gated_and_unpinned(
            !credential_inputs.is_empty(),
            &sha256,
            &cache,
            spec.unpinned,
        ) {
            tracing::warn!(
                url = url.raw(),
                "http_fetch: fetched with credentials and no `sha256`, so what the server \
                 serves can depend on whichever identity ran it, and the cache entry is shared \
                 across identities (and with the anonymous run before credentials were added). \
                 Set `sha256 = \"…\"`, or `cache = False`"
            );
        }

        let headers = normalize_headers(&spec.headers).with_context(|| addr.format())?;
        let refresh = refresh_addrs(&spec.refresh, deferred, &addr.package)
            .with_context(|| format!("{}: `refresh`", addr.format()))?;

        let def = HttpFetchDef {
            url,
            sha256,
            out: out.clone(),
            executable: spec.executable,
            headers,
            unpinned: spec.unpinned,
            refresh,
        };

        let hash = {
            let mut h = DebugHasher::new(Xxh3Default::new(), || {
                format!("http_fetch_{}", addr.format())
            });
            def.hash(&mut h);
            format!("{:x}", h.finish()).into_bytes()
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                // The bytes come from the network, not from other targets or
                // the host filesystem. The only edges are credentials, which
                // materialize nothing and never reach the cache key.
                inputs: credential_inputs,
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![Path {
                        content: Content::FilePath(out),
                        codegen_tree: CodegenMode::None,
                        collect: true,
                    }],
                }],
                cache,
                hash,
                // Not in `hash` above: a declaration moves no key.
                resources: spec
                    .resources
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::IO_CPU,
                    )
                    .context("http resources")?,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let def = req.request.target.def_de::<HttpFetchDef>();
        // `out` is package-relative; the sandbox dir is the package's.
        let name = std::path::Path::new(&def.out)
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
            .ok_or_else(|| anyhow::anyhow!("http_fetch: out {:?} has no file name", def.out))?;
        let dest = req.sandbox_pkg_dir.join(name);
        let addr = req.request.target.addr.format();

        // A literal url resolves to its own text; a `${read:…}` one to the
        // producer's bytes, which parse never saw, so they get parse's checks
        // here.
        let url = req
            .request
            .resolve(&def.url)
            .with_context(|| format!("{addr}: resolving `url`"))?
            .into_owned();
        if hcore::template::has_deferred_ref(def.url.raw()) {
            check_resolved_url(&url)
                .with_context(|| format!("{addr}: `url` {:?}", def.url.raw()))?;
        }

        let identity = if hdriver_support::credential::check_presented(
            req.request.target,
            &req.request.credentials,
        )? {
            // Each names the url as written, and the checks quote the
            // resolved one, both without userinfo or query.
            let shown = || format!("{addr}: `url` {:?}", hfetch::redact_url(def.url.raw()));
            auth::check_url(&url).with_context(shown)?;
            let helper = helper::Helper::among(&req.request.credentials, &def.headers)
                .with_context(|| addr.clone())?;
            Some(match helper {
                Some(helper) => Identity::Helper(helper),
                // This reads the netrc files, so it must not run on an async
                // worker.
                None => Identity::Netrc(
                    hcore::blocking::run(enclose::enclose!(
                        (req.request.credentials => mounts, url)
                        move || auth::select_for(&mounts, &url)
                    ))
                    .await
                    .with_context(shown)?,
                ),
            })
        } else {
            None
        };

        let fetched = fetch_until_cancelled(
            &url,
            hfetch::RequestOptions {
                auth: identity.as_ref().map(Identity::auth),
                headers: &def.headers,
                refusal_code: true,
            },
            &def.sha256,
            def.executable,
            &dest,
            ctoken,
        )
        .await;
        let checked = fetched.map_err(|err| {
            // Read off the library's error before a refusal replaces it.
            let stale = stale_url_hint(&err, def.url.raw(), &def.refresh);
            let refused = match &identity {
                Some(Identity::Helper(helper)) => {
                    helper.refused(&err, &url).map(anyhow::Error::new)
                }
                Some(Identity::Netrc(s)) => {
                    Refused::of(&err, Some(s), &url).map(anyhow::Error::new)
                }
                None => Refused::of(&err, None, &url).map(anyhow::Error::new),
            };
            let err = refused.unwrap_or(err);
            match stale {
                Some(hint) => err.context(hint),
                None => err,
            }
        })?;
        let cached = req.request.target.whole()?.cache.enabled;
        if let Some(got) = unverified_warning(&checked, cached, def.unpinned) {
            let url = hfetch::redact_url(&url);
            tracing::warn!(
                url = &*url,
                got,
                "http_fetch: downloading {url} without checksum verification — set `sha256` on \
                 the target to pin its content (the fetched bytes hash to {got})"
            );
        }

        Ok(ManagedRunResponse::default())
    }
}

/// How a run with `credentials` authenticates.
#[derive(Debug)]
enum Identity<'a> {
    /// Basic auth from the netrc entry for the url's host.
    Netrc(auth::Selected),
    /// The headers that the credential's helper gives for each request.
    Helper(helper::Helper<'a>),
}

impl Identity<'_> {
    fn auth(&self) -> hfetch::Auth<'_> {
        match self {
            Self::Netrc(selected) => hfetch::Auth::Basic(&selected.auth),
            Self::Helper(helper) => hfetch::Auth::PerUrl(helper),
        }
    }
}

/// The `headers` attribute as the def holds it: each accepted by
/// [`hfetch::check_header`], names lowercased so `Accept` and `accept` are one
/// header with one hash, sorted by name so the map's order never reaches it.
fn normalize_headers(headers: &BTreeMap<String, String>) -> anyhow::Result<Vec<(String, String)>> {
    let mut out: BTreeMap<String, (&str, String)> = BTreeMap::new();
    for (name, value) in headers {
        let lower = hfetch::check_header(name, value)?;
        if let Some((first, _)) = out.insert(lower, (name.as_str(), value.clone())) {
            anyhow::bail!(
                "headers {first:?} and {name:?} are one header (names are case-insensitive); \
                 keep one"
            );
        }
    }
    Ok(out.into_iter().map(|(n, (_, v))| (n, v)).collect())
}

/// Whether a target's parse warns: it fetches with credentials, nothing pins
/// the bytes, and they are cached, so the one entry its rendered URL keys is
/// shared by every identity that runs it (see `docs/CREDENTIALS.md`). Not when
/// the target says `unpinned = True` (`declared_unpinned`): its author has
/// asserted the bytes are the same for every identity that can read the URL.
fn gated_and_unpinned(
    gated: bool,
    sha256: &str,
    cache: &hplugin::driver::targetdef::CacheConfig,
    declared_unpinned: bool,
) -> bool {
    gated && sha256.is_empty() && cache.enabled && !declared_unpinned
}

/// A fetch the server refused (401 or 403), or answered 404 after a
/// credential was sent, reported in place of the HTTP library's error: the
/// status first, then the url once, and how the request was authenticated.
/// The library's text and the path the download was going to say nothing a
/// reader can act on, so neither is kept.
///
/// A 404 counts only with a credential: GitHub, among others, answers 404 for
/// a repository the token cannot see, so "not found" may be the identity's
/// scope. An anonymous 404 says nothing about identity.
#[derive(Debug)]
struct Refused {
    /// The response's status, read typed off the error, never off its text.
    status: u16,
    /// The url requested, without userinfo or query.
    url: String,
    /// The server's own error code. Only an anonymous request has one.
    code: Option<String>,
    /// The credential the request carried, `None` when it was anonymous.
    sent: Option<Sent>,
}

/// The credential a refused request carried.
#[derive(Debug)]
struct Sent {
    credential: String,
    host: String,
}

impl Refused {
    /// `err` as a refusal of the request to `url`, `selected` the credential
    /// it carried. `None` for any other failure: a checksum mismatch, a
    /// connection error or a cancel says nothing about identity.
    fn of(err: &anyhow::Error, selected: Option<&auth::Selected>, url: &str) -> Option<Self> {
        let answer = hfetch::status_error(err)?;
        let status = Some(answer.status())
            .filter(|s| matches!(s, 401 | 403) || (*s == 404 && selected.is_some()))?;
        Some(Self {
            status,
            url: hfetch::redact_url(url).into_owned(),
            code: answer.code().map(str::to_string),
            sent: selected.map(|s| Sent {
                credential: s.credential.clone(),
                host: s.host.clone(),
            }),
        })
    }
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            status,
            url,
            code,
            sent,
        } = self;
        match sent {
            Some(Sent { credential, .. }) if *status == 404 => write!(
                f,
                "sent credential {credential}; the server answered 404 for GET {url}: a server \
                 may answer 404 for what an identity cannot see (GitHub does, for a repository \
                 the token cannot read), so check that credential's scope on this server, then \
                 the url"
            ),
            Some(Sent { credential, host }) => write!(
                f,
                "server refused credential {credential} (HTTP {status}) for GET {url}: it was \
                 sent as basic auth from its netrc `machine {host}` entry; check that \
                 credential's material and its scope on this server. If the server takes a \
                 bearer token, present the credential with `heph.http_fetch.bearer` instead."
            ),
            None => {
                // A bearer entry must name a port that is not the default one.
                // A netrc machine is only the host.
                let parsed = url::Url::parse(url).ok();
                let host = parsed.as_ref().map(bearer::shown_host).unwrap_or_default();
                let machine = parsed
                    .as_ref()
                    .and_then(|u| u.host_str())
                    .unwrap_or_default();
                let code = code.as_ref().map(|c| format!(" {c}")).unwrap_or_default();
                write!(
                    f,
                    "the server answered HTTP {status}{code} for GET {url}, and the target names \
                     no `credentials`. Declare an `auth.credential` target and add it to this \
                     target's `credentials`. Its `present` is the one that the server's own \
                     plugin has for downloads (`heph inspect functions` lists them), or \
                     `heph.http_fetch.bearer([\"{host}\"])` (bearer token), or \
                     `heph.auth.netrc([\"{machine}\"])` (username and password)."
                )
            }
        }
    }
}

impl std::error::Error for Refused {}

/// The `refresh` attribute as the def holds it: each address resolved against
/// the target's package and written in full (`//pkg:name`), the form
/// `heph run --force` takes. Refused on a literal url, where no stale lookup
/// can be behind a 404, and on an address that picks part of a target's
/// output (`|group`, `[filters]`), which `heph run --force` does not take.
fn refresh_addrs(
    refresh: &[String],
    deferred: bool,
    package: &hmodel::htpkg::PkgBuf,
) -> anyhow::Result<Vec<String>> {
    if !refresh.is_empty() && !deferred {
        anyhow::bail!(
            "applies only to a url computed by another target (`${{read://…}}`); this url is \
             literal"
        );
    }
    refresh
        .iter()
        .map(|s| {
            let a = TargetAddr::parse(s, package)
                .with_context(|| format!("parsing target address {s:?}"))?;
            anyhow::ensure!(
                a.output.is_none() && a.filters.is_empty(),
                "{s:?} names part of a target's output; name the target itself"
            );
            Ok(a.r#ref.format())
        })
        .collect()
}

/// What to add to a 404 on a url read from another target (`raw` is the url as
/// written, `${read://…}`), so the error names the target the url came from: a
/// value derived from a cached lookup can name something the server no longer
/// has. With `refresh` (full addresses, see [`refresh_addrs`]), it says the
/// exact command for each; without, how to find it. `None` for a literal url or
/// any other failure.
fn stale_url_hint(err: &anyhow::Error, raw: &str, refresh: &[String]) -> Option<String> {
    if hfetch::http_status(err) != Some(404) {
        return None;
    }
    let r = hcore::template::first_ref_of(raw, &[hcore::template::READ_KIND])?;
    let producer =
        hmodel::htaddr::parse_addr(r.arg).map_or_else(|_| r.arg.to_string(), |a| a.format());
    let head = format!(
        "the url is the output of {producer}, and the server has nothing there, or nothing \
         this identity may read"
    );
    Some(if refresh.is_empty() {
        format!(
            "{head}. If {producer} computed it from a cached lookup, that lookup may be stale: \
             refresh it with `heph run --force <the lookup's address>` and build again"
        )
    } else {
        let commands = refresh
            .iter()
            .map(|a| format!("`heph run --force {a}`"))
            .collect::<Vec<_>>()
            .join(", then ");
        format!(
            "{head}. {producer} computed it from a cached lookup, which may be stale: refresh it \
             with {commands} and build again"
        )
    })
}

/// [`fetch`], abandoned the moment `ctoken` fires.
///
/// The transfer runs on the host's runtime (this driver is built into the
/// binary, never a cdylib), so cancelling drops it: the transfer stops, the
/// connection closes, and the partial file is removed before this returns.
async fn fetch_until_cancelled(
    url: &str,
    opts: hfetch::RequestOptions<'_>,
    expected_sha256: &str,
    executable: bool,
    dest: &std::path::Path,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Checked> {
    match fetch(
        url,
        opts,
        expected_sha256,
        executable,
        dest,
        ctoken.cancelled(),
    )
    .await
    {
        Ok(Fetched::Done(checked)) => Ok(checked),
        Ok(Fetched::Cancelled) => {
            anyhow::bail!("http_fetch: {} cancelled", hfetch::redact_url(url))
        }
        Err(err) => Err(err).with_context(|| format!("fetch {}", hfetch::redact_url(url))),
    }
}

/// How [`fetch`] ended, when it did not fail.
#[derive(Debug, PartialEq, Eq)]
enum Fetched {
    /// The bytes landed at `dest`.
    Done(Checked),
    /// The cancel signal fired first. Nothing is left at `dest`.
    Cancelled,
}

/// What [`verify_checksum`] found about bytes that landed.
#[derive(Debug, PartialEq, Eq)]
enum Checked {
    /// They matched the expected `sha256`.
    Pinned,
    /// No `sha256` was expected: they landed unverified, and hash to `got`.
    Unpinned { got: String },
}

/// Remove what an abandoned or failed download left at `dest`, if anything.
fn remove_partial(dest: &std::path::Path) {
    if let Err(rm_err) = std::fs::remove_file(dest)
        && rm_err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::debug!(path = ?dest, error = %rm_err, "remove failed download");
    }
}

/// The file name a URL fetches to: its last path segment, minus any `?query` /
/// `#fragment`. `None` when that segment is empty (`https://x/`, a bare host, a
/// path ending in `/`): there is nothing to name the output after, so the target
/// must say `out` itself.
fn file_name_of(url: &str) -> Option<String> {
    // Drop the scheme so `https://host` (authority only, no path) has no segment
    // to mistake the host for.
    let authority_and_path = url.split_once("://").map_or(url, |(_scheme, rest)| rest);
    let path = authority_and_path.split(['?', '#']).next()?;
    let (_authority, path) = path.split_once('/')?;
    let name = path.rsplit('/').next()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// A url holding a deferred reference: only `${read://…}` references and text
/// (a brace in the text is text, as in a literal url).
///
/// - `${src:}` is a sandbox path, which no URL names.
/// - `${runtime_read:}` is kept out of the cache key, and a url selects what
///   is fetched: a key that does not move with it would serve one url's
///   download for another.
/// - `${resource:}` is this run's allotment, and an output must not depend on
///   it (`docs/RESOURCES.md`).
fn check_deferred_url(raw: &str) -> anyhow::Result<()> {
    use hcore::template::{Piece, READ_KIND, RESOURCE_KIND, RUNTIME_READ_KIND, SRC_KIND, claims};
    for piece in hcore::template::parse(raw).context("parse url")? {
        match piece {
            Piece::Ref(r) if claims(r.kind, r.arg, &[READ_KIND]) => {}
            Piece::Ref(r) if claims(r.kind, r.arg, &[RUNTIME_READ_KIND]) => anyhow::bail!(
                "`{}` in `url`: `${{runtime_read://…}}` is kept out of the cache key, and a url \
                 selects what is fetched, so a cached download would be served for another url. \
                 A runtime read is a label, never a selector: use `${{read://…}}`",
                r.raw
            ),
            Piece::Ref(r) if claims(r.kind, r.arg, &[SRC_KIND]) => anyhow::bail!(
                "`{}` in `url`: a url names no sandbox path; use `${{read://…}}` for a \
                 producer's contents",
                r.raw
            ),
            Piece::Ref(r) if claims(r.kind, r.arg, &[RESOURCE_KIND]) => anyhow::bail!(
                "`{}` in `url`: what is fetched must not depend on the run's allotment",
                r.raw
            ),
            Piece::Ref(r) => anyhow::bail!(
                "`{}` in `url`, beside a `${{read://…}}` reference: only `${{read://…}}` is \
                 accepted in a computed url; compute the whole url in the producer",
                r.raw
            ),
            Piece::Text(_) | Piece::Escape => {}
        }
    }
    Ok(())
}

/// A url a deferred reference resolved to: what a literal url is held to,
/// checked once it exists. An absolute `http`/`https` URL, without whitespace
/// or control characters (a producer writing two lines must not have them
/// joined into one request).
fn check_resolved_url(url: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        !url.is_empty(),
        "resolved to an empty value: the producer's output file is empty"
    );
    // The value is quoted as a url is everywhere, without its userinfo, query
    // or fragment (`hfetch::redact_url`). The rest of a resolved value is not a
    // secret.
    let shown = hfetch::redact_url(url);
    anyhow::ensure!(
        !url.chars().any(|c| c.is_whitespace() || c.is_control()),
        "resolved to {shown:?}, which contains whitespace or a control character"
    );
    let parsed = url::Url::parse(url).with_context(|| format!("resolved to {shown:?}"))?;
    anyhow::ensure!(
        matches!(parsed.scheme(), "https" | "http"),
        "resolved to {shown:?}; only http and https are fetched"
    );
    Ok(())
}

/// Download `url`, verify it against `expected_sha256` (when non-empty), and
/// write it to `dest`. The body is streamed to `dest` and hashed on the way; a
/// failed download, a mismatch or `cancelled` firing removes it again.
async fn fetch(
    url: &str,
    opts: hfetch::RequestOptions<'_>,
    expected_sha256: &str,
    executable: bool,
    dest: &std::path::Path,
    cancelled: impl Future<Output = ()>,
) -> anyhow::Result<Fetched> {
    let verified = match download(url, opts, dest, cancelled).await {
        Ok(Some(got)) => verify_checksum(expected_sha256, got, url),
        Ok(None) => {
            remove_partial(dest);
            return Ok(Fetched::Cancelled);
        }
        Err(err) => Err(err),
    };
    let checked = match verified {
        Ok(checked) => checked,
        Err(err) => {
            remove_partial(dest);
            return Err(err);
        }
    };

    if executable {
        set_executable(dest).with_context(|| format!("chmod +x {dest:?}"))?;
    }
    Ok(Fetched::Done(checked))
}

/// How many batches of the body may wait for the file writer, on top of the
/// one it is writing.
const WRITE_QUEUE: usize = 1;

/// Received bytes the transfer gathers, while the writer is busy, before it
/// waits for the writer.
const WRITE_BATCH: usize = 1024 * 1024;

/// The file a body is written into, and the hash of what has landed in it.
type BodyFile = hfetch::Sha256Writer<std::io::BufWriter<std::fs::File>>;

/// The transfer's end of the channel to the writer. Unless the transfer marked
/// the body `whole`, dropping it sets `abandoned` before the sender goes, so a
/// writer woken by the channel closing already sees the flag.
struct Feed<'a, T> {
    tx: tokio::sync::mpsc::Sender<T>,
    abandoned: &'a AtomicBool,
    whole: bool,
}

impl<T> Feed<'_, T> {
    /// The whole body has been handed to the writer: dropping this no longer
    /// abandons the download.
    fn received_whole(&mut self) {
        self.whole = true;
    }
}

impl<T> Drop for Feed<'_, T> {
    fn drop(&mut self) {
        // `drop` runs before the fields are dropped, so this happens before
        // the sender closes the channel.
        if !self.whole {
            self.abandoned.store(true, Ordering::Release);
        }
    }
}

/// A body that was received and stored completely.
struct Downloaded {
    sha256: String,
    /// The `Content-Encoding` in which it was sent and is stored, if any.
    encoding: Option<String>,
}

/// Stream `url` into a new file at `dest`. Returns `None` when `cancelled`
/// completes first.
///
/// The transfer runs on the caller's runtime, so `cancelled` drops it and
/// closes the connection. It sends the body to the writer in batches over a
/// bounded channel, as soon as the writer can take one. While the writer is
/// busy, it gathers at most [`WRITE_BATCH`] bytes. So a slow disk slows the
/// transfer and does not fill the memory.
///
/// Creating the file, writing a batch and finishing the hash are each one short
/// job on the blocking pool, so a runtime worker never waits for the disk. The
/// writer keeps the file and its hasher between jobs. So a download that waits
/// for the network holds no blocking slot. Cache IO, sqlite reads and Starlark
/// evaluation need those slots too.
///
/// The end of the body, a failure and a cancel all drop the sender, which ends
/// the writer after its last job. This function returns only after the writer
/// has ended, so the caller can safely remove the file.
///
/// A transfer that did not receive the whole body first marks itself abandoned.
/// The writer then starts no more jobs. The file is about to be removed, so
/// more writing or hashing would only take a blocking slot.
async fn download(
    url: &str,
    opts: hfetch::RequestOptions<'_>,
    dest: &std::path::Path,
    cancelled: impl Future<Output = ()>,
) -> anyhow::Result<Option<Downloaded>> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(WRITE_QUEUE);
    let abandoned = AtomicBool::new(false);
    let abandoned = &abandoned;
    let writer = async move {
        let gone = || anyhow::anyhow!("download to {dest:?} abandoned");
        if abandoned.load(Ordering::Acquire) {
            return Err(gone());
        }
        let mut file = hcore::blocking::run({
            let dest = dest.to_owned();
            move || -> anyhow::Result<BodyFile> {
                let f = std::fs::File::create(&dest).with_context(|| format!("create {dest:?}"))?;
                Ok(hfetch::Sha256Writer::new(std::io::BufWriter::new(f)))
            }
        })
        .await?;
        let job_url: std::sync::Arc<str> = url.into();
        while let Some(batch) = rx.recv().await {
            if abandoned.load(Ordering::Acquire) {
                return Err(gone());
            }
            let url = job_url.clone();
            file = hcore::blocking::run(move || {
                file.write_chunks(&url, batch)?;
                anyhow::Ok(file)
            })
            .await
            .with_context(|| format!("download to {dest:?}"))?;
        }
        // The channel closed: the sender was dropped, after any abandon.
        if abandoned.load(Ordering::Acquire) {
            return Err(gone());
        }
        hcore::blocking::run(move || file.finish(&job_url))
            .await
            .with_context(|| format!("download to {dest:?}"))
    };
    // Built here, not inside `send_body`, so a transfer dropped before its
    // first poll still marks itself abandoned.
    let mut feed = Feed {
        tx,
        abandoned,
        whole: false,
    };
    // Owns `feed`, so the sender is dropped the moment the transfer ends or
    // is dropped.
    let send_body = async move {
        let tx = &feed.tx;
        let mut body = hfetch::Fetcher::default().open_with(url, opts).await?;
        let encoding = body.content_encoding().map(str::to_owned);
        let mut batch = Vec::new();
        let mut batched = 0;
        loop {
            // Hand the batch over the moment the writer can take it, and
            // keep receiving meanwhile up to `WRITE_BATCH`. `Body::chunk` is
            // cancel-safe, so losing the race to `reserve` drops no bytes.
            tokio::select! {
                biased;
                permit = tx.reserve(), if !batch.is_empty() => {
                    // The writer has gone: it failed, and its error is the
                    // one to report.
                    let Ok(permit) = permit else {
                        return anyhow::Ok(encoding);
                    };
                    permit.send(std::mem::take(&mut batch));
                    batched = 0;
                }
                // Never both disabled: a full batch is not empty.
                chunk = body.chunk(), if batched < WRITE_BATCH => {
                    let Some(chunk) = chunk? else { break };
                    batched += chunk.len();
                    batch.push(chunk);
                }
            }
        }
        // As above, a writer that has gone has its own error to report.
        if !batch.is_empty() && tx.send(batch).await.is_err() {
            return anyhow::Ok(encoding);
        }
        feed.received_whole();
        anyhow::Ok(encoding)
    };
    let transfer = async {
        tokio::select! {
            r = send_body => Some(r.with_context(|| format!("download to {dest:?}"))),
            () = cancelled => None,
        }
    };
    let (sent, written) = tokio::join!(transfer, writer);
    match sent {
        None => Ok(None),
        // A transfer that failed fails the download, whatever the writer did
        // with the part it got.
        Some(Err(err)) => Err(err),
        Some(Ok(encoding)) => written.map(|sha256| Some(Downloaded { sha256, encoding })),
    }
}

#[cfg(unix)]
fn set_executable(dest: &std::path::Path) -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dest, std::fs::Permissions::from_mode(0o755))?;
    Ok(())
}

#[cfg(not(unix))]
fn set_executable(_dest: &std::path::Path) -> anyhow::Result<()> {
    Ok(())
}

/// Compare the SHA-256 of the stored body with the `expected` one. A mismatch
/// is an error.
///
/// `expected` is empty when the target has no `sha256`. The result is then
/// [`Checked::Unpinned`], and `run` may warn about it (see
/// [`unverified_warning`]).
fn verify_checksum(expected: &str, landed: Downloaded, url: &str) -> anyhow::Result<Checked> {
    let Downloaded {
        sha256: got,
        encoding,
    } = landed;
    if expected.is_empty() {
        return Ok(Checked::Unpinned { got });
    }
    if got != expected {
        let encoded = encoding.map_or_else(String::new, |encoding| {
            format!(
                ". The server sent this file {encoding}-encoded, and heph stores it as sent \
                 (earlier versions unpacked gzip). If `sha256` is of the unpacked file, set it \
                 to `{got}` and unpack it in a target that depends on this one."
            )
        });
        anyhow::bail!(
            "http_fetch: checksum mismatch for {}: expected {expected}, got {got}{encoded}",
            hfetch::redact_url(url)
        );
    }
    Ok(Checked::Pinned)
}

/// Whether `run` warns that a fetch landed unverified, and if so the bytes'
/// hash to suggest as `sha256`. It warns only when all three hold:
///
/// - the bytes were not checked against a `sha256` ([`Checked::Unpinned`]);
/// - the target is cached (`cached`): a cached unverified fetch stores
///   whatever the server sent at that time as the target's content. An uncached
///   one (`cache = False`) is fetched again on every run, and a warning there
///   would fire on every run;
/// - the target does not say `unpinned = True` (`declared_unpinned`): its
///   author has stated the bytes cannot be pinned (an API response carrying a
///   counter), so suggesting a pin would break the next fetch.
fn unverified_warning(checked: &Checked, cached: bool, declared_unpinned: bool) -> Option<&str> {
    match checked {
        Checked::Unpinned { got } if cached && !declared_unpinned => Some(got),
        Checked::Unpinned { .. } | Checked::Pinned => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    #[test]
    fn warns_about_an_unverified_fetch_only_when_cached_and_not_declared_unpinned() {
        let unpinned = Checked::Unpinned {
            got: "abc".to_string(),
        };
        // (checked, cached, declared unpinned, warns)
        let cases = [
            (&unpinned, true, false, true),
            (&unpinned, false, false, false),
            (&unpinned, true, true, false),
            (&unpinned, false, true, false),
            (&Checked::Pinned, true, false, false),
            (&Checked::Pinned, false, false, false),
        ];
        for (checked, cached, declared, want) in cases {
            let got = unverified_warning(checked, cached, declared);
            assert_eq!(
                got.is_some(),
                want,
                "{checked:?} cached={cached} unpinned={declared}"
            );
            if want {
                assert_eq!(got, Some("abc"), "the warning suggests the bytes' hash");
            }
        }
    }

    /// Serve `body` (with `status`) to the next `n` requests on an ephemeral
    /// loopback port; returns the base URL. Exercises the real fetch path
    /// (reqwest, status, checksum, write) with no outbound network.
    fn serve(status: &'static str, body: &'static [u8], n: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            for _ in 0..n {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 1024];
                let _ = std::io::Read::read(&mut sock, &mut buf);
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = std::io::Write::write_all(&mut sock, head.as_bytes());
                let _ = std::io::Write::write_all(&mut sock, body);
            }
        });
        url
    }

    const BODY: &[u8] = b"\x7fELF-pretend-this-is-a-tool";
    /// sha256 of `BODY`.
    const BODY_SHA: &str = "a2e1a3b0f1b0d0e08b6ad0aad9f0f7cbb90b9f19e5e0ff5a1a5d0ba9e4a9e0f7";

    #[tokio::test]
    async fn fetch_writes_executable_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let url = serve("200 OK", BODY, 1);

        // Checksum unset → fetched unverified, reporting the bytes' hash; the
        // bytes still land.
        let fetched = fetch(
            &url,
            Default::default(),
            "",
            true,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        let (sha, _len) = hfetch::sha256_hex_of(BODY).expect("hash");
        assert_eq!(fetched, Fetched::Done(Checked::Unpinned { got: sha }));

        assert_eq!(std::fs::read(&dest).expect("read"), BODY);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&dest).expect("stat").permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "must be executable");
        }
    }

    /// A body several write batches long lands whole, in order, and verifies
    /// against its checksum.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetch_writes_a_body_larger_than_a_batch() {
        let body: &'static [u8] = (0..3 * WRITE_BATCH + 17)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<_>>()
            .leak();
        let (sha, _len) = hfetch::sha256_hex_of(body).expect("hash");
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let url = serve("200 OK", body, 1);

        let fetched = fetch(
            &url,
            Default::default(),
            &sha,
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert_eq!(fetched, Fetched::Done(Checked::Pinned));
        assert!(std::fs::read(&dest).expect("read") == body, "body differs");
    }

    #[tokio::test]
    async fn fetch_rejects_checksum_mismatch_without_writing() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let url = serve("200 OK", b"tampered", 1);

        let err = fetch(
            &url,
            Default::default(),
            BODY_SHA,
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect_err("mismatch must fail");
        let msg = format!("{err:#}");
        assert!(msg.contains("checksum mismatch"), "got: {msg}");
        assert!(
            !msg.contains("-encoded"),
            "the error calls a plain body encoded: {msg}"
        );
        assert!(!dest.exists(), "a mismatched download must not be written");

        // When `sha256` is of the unpacked file, the error must name the
        // encoding and the hash of the bytes as sent.
        let (listener, url) = bind();
        let encoded = "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 8\r\n\
                       Connection: close\r\n\r\ntampered";
        let _seen = answer(listener, vec![encoded.into()]);
        let never = std::future::pending();
        let err = fetch(&url, Default::default(), BODY_SHA, false, &dest, never)
            .await
            .expect_err("mismatch must fail");
        let (sent, _) = hfetch::sha256_hex_of(&b"tampered"[..]).expect("hash");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("sent this file gzip-encoded")
                && msg.contains(&format!("set it to `{sent}`")),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn fetch_fails_on_http_error_status() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let url = serve("404 Not Found", b"", 1);

        let err = fetch(
            &url,
            Default::default(),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect_err("404 must fail");
        assert!(format!("{err:#}").contains("GET"), "got: {err:#}");
    }

    /// Cancelling mid-transfer stops the download: the run returns at once,
    /// the server sees its connection closed, and no partial file is left. A
    /// download on a blocking thread, which the token cannot reach, would hold
    /// the connection until the body ended or timed out.
    #[tokio::test]
    async fn cancel_mid_transfer_closes_the_connection_and_removes_the_file() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/tool", listener.local_addr().expect("addr"));
        let (sent_tx, sent_rx) = tokio::sync::oneshot::channel();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut sock, &mut buf);
            // Announce far more than is ever sent, so the body never ends.
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n";
            let _ = std::io::Write::write_all(&mut sock, head.as_bytes());
            let _ = std::io::Write::write_all(&mut sock, &[0u8; 64 * 1024]);
            let _ = sent_tx.send(());
            // Blocks until the client closes its end (EOF), or forever.
            let closed = matches!(std::io::Read::read(&mut sock, &mut buf), Ok(0) | Err(_));
            let _ = closed_tx.send(closed);
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let cancel = ctoken.clone();
        tokio::spawn(async move {
            let _ = sent_rx.await;
            cancel.cancel();
        });

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken),
        )
        .await
        .expect("a cancelled fetch returns at once")
        .expect_err("a cancelled fetch fails");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert!(!dest.exists(), "a cancelled download must not leave a file");
        let closed = tokio::task::spawn_blocking(move || {
            closed_rx.recv_timeout(std::time::Duration::from_secs(10))
        })
        .await
        .expect("join");
        assert_eq!(closed, Ok(true), "cancel must close the connection");
    }

    /// Serve a body that never ends: `sent` bytes, then hold the connection
    /// until the client closes it. Returns the URL.
    fn serve_endless(sent: usize) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/tool", listener.local_addr().expect("addr"));
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = std::io::Read::read(&mut sock, &mut buf);
            let head = "HTTP/1.1 200 OK\r\nContent-Length: 100000000\r\n\r\n";
            let _ = std::io::Write::write_all(&mut sock, head.as_bytes());
            let _ = std::io::Write::write_all(&mut sock, &vec![0u8; sent]);
            let _ = std::io::Read::read(&mut sock, &mut buf);
        });
        url
    }

    /// Cancelling once the writer has put bytes on disk: the run returns, and
    /// the partial file is gone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_mid_write_removes_the_partial_file() {
        let url = serve_endless(256 * 1024);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ctoken = hcore::hasync::StdCancellationToken::new();
        let cancel = ctoken.clone();
        let watched = dest.clone();
        tokio::spawn(async move {
            while std::fs::metadata(&watched).map_or(0, |m| m.len()) == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            cancel.cancel();
        });

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken),
        )
        .await
        .expect("a cancelled fetch returns at once")
        .expect_err("a cancelled fetch fails");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert!(!dest.exists(), "a cancelled download must not leave a file");
    }

    /// Every byte received reaches the disk while the network stalls. Bytes
    /// that arrive while the writer is busy must not wait in the transfer for
    /// the next chunk, which a stalled network never sends.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_body_reaches_the_disk_in_full() {
        const SENT: usize = 256 * 1024;
        let url = serve_endless(SENT);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ctoken = StdCancellationToken::new();
        let download = tokio::spawn({
            let (dest, ctoken) = (dest.clone(), ctoken.clone());
            async move {
                fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken).await
            }
        });
        let on_disk = || std::fs::metadata(&dest).map_or(0, |m| m.len());
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while on_disk() < SENT as u64 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let landed = on_disk();

        ctoken.cancel();
        let err = download
            .await
            .expect("join")
            .expect_err("a cancelled fetch fails");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert_eq!(
            landed, SENT as u64,
            "every byte received must reach the disk while the network stalls"
        );
        assert!(!dest.exists(), "a cancelled download must not leave a file");
    }

    /// A cancelled download starts no further blocking job: its file is about
    /// to be removed, so flushing and hashing it would only take a slot. With
    /// every slot held, the cancel still returns at once. If the writer queued
    /// `finish` for a slot, the fetch would wait for it before removing the
    /// file.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancelled_download_starts_no_blocking_job() {
        let url = serve_endless(0);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ctoken = StdCancellationToken::new();
        let download = tokio::spawn({
            let (dest, ctoken) = (dest.clone(), ctoken.clone());
            async move {
                fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken).await
            }
        });
        // The writer has created the file and waits on a body that never
        // starts.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !dest.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the download creates its file");

        // Hold every blocking slot until `releases` is dropped.
        let n = hcore::blocking::concurrency_limit();
        let started = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut releases = Vec::with_capacity(n);
        let mut holders = tokio::task::JoinSet::new();
        for _ in 0..n {
            let (release, held) = std::sync::mpsc::channel::<()>();
            releases.push(release);
            let started = started.clone();
            holders.spawn(hcore::blocking::run(move || {
                started.fetch_add(1, Ordering::SeqCst);
                while held.recv().is_ok() {}
            }));
        }
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while started.load(Ordering::SeqCst) < n {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("every blocking slot is held");

        ctoken.cancel();
        let returned = tokio::time::timeout(std::time::Duration::from_secs(5), download).await;
        drop(releases);
        while let Some(joined) = holders.join_next().await {
            joined.expect("join");
        }
        let err = returned
            .expect("a cancelled download needs no blocking slot to return")
            .expect("join")
            .expect_err("a cancelled fetch fails");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        assert!(!dest.exists(), "a cancelled download must not leave a file");
    }

    /// Cancelled before the writer job has run: the file the job then creates
    /// is still removed, because the fetch waits for the job before removing.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_before_the_writer_runs_leaves_no_file_behind() {
        let url = serve_endless(0);
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ctoken = hcore::hasync::StdCancellationToken::new();
        ctoken.cancel();

        let err = fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken)
            .await
            .expect_err("a cancelled fetch fails");
        assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        // Give a job that still runs after the fetch returned the time to
        // create the file.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!dest.exists(), "a cancelled download must not leave a file");
    }

    /// A download waiting on the network holds no blocking slot. With as many
    /// stalled downloads in flight as there are slots, another blocking job
    /// still runs at once. If the writer kept its slot for the whole transfer,
    /// a few slow downloads would leave no slot for cache IO, sqlite reads and
    /// Starlark evaluation.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stalled_downloads_hold_no_blocking_slot() {
        let n = hcore::blocking::concurrency_limit();
        let dir = tempfile::tempdir().expect("tempdir");
        let ctoken = StdCancellationToken::new();
        let mut downloads = tokio::task::JoinSet::new();
        let mut dests = Vec::with_capacity(n);
        for i in 0..n {
            let url = serve_endless(64 * 1024);
            let dest = dir.path().join(format!("tool-{i}"));
            dests.push(dest.clone());
            let ctoken = ctoken.clone();
            downloads.spawn(async move {
                fetch_until_cancelled(&url, Default::default(), "", false, &dest, &ctoken).await
            });
        }
        // Every download creates its file, then waits on a body that never
        // ends. This waits for the file, not for bytes in it: a writer that
        // keeps its slot for the whole transfer creates the file inside that
        // slot too, so it fails the assertion below rather than this wait.
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            for dest in &dests {
                while !dest.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            }
        })
        .await
        .expect("every download creates its file");

        let other = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            hcore::blocking::run(|| 42),
        )
        .await;

        ctoken.cancel();
        while let Some(joined) = downloads.join_next().await {
            let err = joined.expect("join").expect_err("a cancelled fetch fails");
            assert!(format!("{err:#}").contains("cancelled"), "got: {err:#}");
        }
        assert_eq!(
            other,
            Ok(42),
            "a blocking job must not wait for {n} stalled downloads"
        );
        for dest in &dests {
            assert!(!dest.exists(), "a cancelled download must not leave a file");
        }
    }

    fn parse_req(addr: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr(addr).expect("addr"),
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn file_name_of_takes_the_urls_last_segment() {
        assert_eq!(
            file_name_of("https://x/y/heph-govet_linux_amd64").as_deref(),
            Some("heph-govet_linux_amd64")
        );
        // Query/fragment are not part of the name.
        assert_eq!(
            file_name_of("https://x/y/tool.tar.gz?token=abc#frag").as_deref(),
            Some("tool.tar.gz")
        );
        // Nothing to name the file after → the target must say `out`.
        assert_eq!(file_name_of("https://x/y/"), None);
        assert_eq!(file_name_of("https://x"), None);
    }

    /// A fetch that declares no `cpu` advertises 0.1; a declared `cpu` replaces it, and
    /// neither moves the def hash.
    #[tokio::test]
    async fn resources_default_to_a_tenth_of_a_cpu_and_are_unhashed() {
        let parse = |resources: Option<Value>| async move {
            let mut config = HashMap::from([(
                "url".to_string(),
                Value::String("https://x/tool.bin".to_string()),
            )]);
            if let Some(r) = resources {
                config.insert("resources".to_string(), r);
            }
            Driver
                .parse(parse_req("//t:fetch", config), &StdCancellationToken::new())
                .await
                .expect("parse")
                .target_def
        };
        let plain = parse(None).await;
        assert_eq!(plain.resources.declared("cpu"), Some("0.1"));
        let heavy = parse(Some(Value::Map(
            [("cpu".to_string(), Value::Int(2))].into(),
        )))
        .await;
        assert_eq!(heavy.resources.declared("cpu"), Some("2"));
        assert_eq!(heavy.hash, plain.hash);
    }

    /// `out` defaults to the URL's last segment, the name the server serves the
    /// file under, and is written under the target's package.
    #[tokio::test]
    async fn parse_defaults_out_to_the_urls_last_segment() {
        let config = HashMap::from([(
            "url".to_string(),
            Value::String("https://x/rel/tool_linux.bin".to_string()),
        )]);
        let resp = Driver
            .parse(
                parse_req("//tools/dl:fetch", config),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse");

        let def = resp.target_def.def::<HttpFetchDef>();
        assert_eq!(def.url.raw(), "https://x/rel/tool_linux.bin");
        // Named after the URL, not after the target (`fetch`).
        assert_eq!(def.out, "tools/dl/tool_linux.bin");
        assert!(matches!(
            &resp.target_def.outputs[0].paths[0].content,
            Content::FilePath(p) if p == "tools/dl/tool_linux.bin"
        ));
    }

    #[tokio::test]
    async fn parse_honors_an_explicit_out() {
        let config = HashMap::from([
            (
                "url".to_string(),
                Value::String("https://x/linux/tool_linux".to_string()),
            ),
            ("out".to_string(), Value::String("tool".to_string())),
            ("executable".to_string(), Value::Bool(true)),
        ]);
        let req = parse_req("//tools/dl:tool", config);
        let resp = Driver
            .parse(req, &StdCancellationToken::new())
            .await
            .expect("parse");

        let def = resp.target_def.def::<HttpFetchDef>();
        assert_eq!(def.url.raw(), "https://x/linux/tool_linux");
        assert_eq!(def.out, "tools/dl/tool");
        assert!(def.executable);
    }

    /// A url is not a template of its own: a part that varies per address is a
    /// declared param (`${param:goos}`, substituted by the host before parse).
    /// A `{goos}` left in a url is text, fetched as written even when the addr
    /// sets `goos`, and an unbalanced brace is text too.
    #[tokio::test]
    async fn a_brace_in_a_url_is_literal_text() {
        let ctoken = StdCancellationToken::new();
        for (url, want_out) in [
            ("https://x/{goos}/tool_{goos}", "tools/dl/tool_{goos}"),
            ("https://x/{{v}}/tool_}", "tools/dl/tool_}"),
            ("https://x/tool_{goos", "tools/dl/tool_{goos"),
        ] {
            let config = HashMap::from([("url".to_string(), Value::String(url.to_string()))]);
            let resp = Driver
                .parse(parse_req("//tools/dl:tool@goos=linux", config), &ctoken)
                .await
                .unwrap_or_else(|e| panic!("{url}: {e:#}"));
            let def = resp.target_def.def::<HttpFetchDef>();
            assert_eq!(def.url.raw(), url);
            assert_eq!(def.out, want_out, "{url}");
        }
    }

    #[tokio::test]
    async fn parse_fails_when_the_url_names_no_file_and_out_is_absent() {
        let config = HashMap::from([(
            "url".to_string(),
            Value::String("https://x/dir/".to_string()),
        )]);
        let err = Driver
            .parse(
                parse_req("//tools/dl:tool", config),
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .expect("no file name to default to");
        assert!(format!("{err:#}").contains("set `out`"), "got: {err:#}");
    }

    /// The def hash of a literal url, pinned as a literal: every target that has
    /// one must keep its key (and its remote-cache entries).
    ///
    /// An older heph rendered `{goos}`/`{{v}}` templates in a url. This url is
    /// what such a template gave on `@goos=linux`, so the pin also shows that a
    /// target moved from it to `${param:goos}` keeps its key.
    #[tokio::test]
    async fn a_literal_url_keeps_its_def_hash() {
        let config = HashMap::from([
            (
                "url".to_string(),
                Value::String("https://x/linux/tool_{v}".to_string()),
            ),
            ("sha256".to_string(), Value::String(BODY_SHA.to_string())),
            ("executable".to_string(), Value::Bool(true)),
        ]);
        let def = Driver
            .parse(
                parse_req("//tools/dl:tool@goos=linux", config),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse")
            .target_def;
        assert_eq!(String::from_utf8_lossy(&def.hash), "af581a186a8f4b6d");
        assert_eq!(
            def.def::<HttpFetchDef>().url.raw(),
            "https://x/linux/tool_{v}"
        );

        // A def serialized by an older heph, whose `url` is not deferrable (a
        // cdylib host's `raw_def` bytes, a cached def), still reads: `Deferred`
        // is `serde(transparent)`, so the url is the same plain string.
        let old = TargetDef {
            raw_def: Arc::new(
                hplugin::driver::targetdef::RawDefBytes::from_json_slice(
                    br#"{"url":"https://x/tool","sha256":"","out":"dl/tool","executable":false}"#,
                )
                .expect("wrap"),
            ),
            ..Default::default()
        };
        assert_eq!(old.def_de::<HttpFetchDef>().url.raw(), "https://x/tool");
    }

    /// A fetch defaults to caching in both the local and remote tiers: the
    /// bytes are content-addressed, so they are safe to share.
    #[tokio::test]
    async fn parse_defaults_to_local_and_remote_cache() {
        let config = HashMap::from([(
            "url".to_string(),
            Value::String("https://x/tool".to_string()),
        )]);
        let resp = Driver
            .parse(
                parse_req("//tools/dl:tool", config),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse");

        let cache = resp.target_def.cache;
        assert!(cache.enabled, "local cache on by default");
        assert!(cache.remote_enabled, "remote cache on by default");
    }

    /// `unpinned` reaches the def and moves no key, and contradicts a `sha256`.
    #[tokio::test]
    async fn parse_unpinned_reaches_the_def_but_not_the_hash() {
        let parse = |extra: &[(&str, Value)]| {
            let mut config = HashMap::from([(
                "url".to_string(),
                Value::String("https://x/tool".to_string()),
            )]);
            config.extend(extra.iter().map(|(k, v)| ((*k).to_string(), v.clone())));
            async move {
                Driver
                    .parse(parse_req("//t:fetch", config), &StdCancellationToken::new())
                    .await
            }
        };
        let plain = parse(&[]).await.expect("parse").target_def;
        let unpinned = parse(&[("unpinned", Value::Bool(true))])
            .await
            .expect("parse")
            .target_def;
        assert!(unpinned.def_de::<HttpFetchDef>().unpinned);
        assert!(!plain.def_de::<HttpFetchDef>().unpinned);
        assert_eq!(unpinned.hash, plain.hash, "`unpinned` moves no key");
        assert!(unpinned.cache.enabled, "an unpinned fetch is still cached");

        let Err(err) = parse(&[
            ("unpinned", Value::Bool(true)),
            ("sha256", Value::String(BODY_SHA.to_string())),
        ])
        .await
        else {
            panic!("unpinned and sha256 contradict");
        };
        assert!(format!("{err:#}").contains("contradict"), "{err:#}");
    }

    /// `refresh` resolves against the package into full addresses, moves no
    /// key, and is refused on a literal url and on a partial address.
    #[tokio::test]
    async fn parse_refresh_resolves_addresses_but_moves_no_key() {
        let parse = |url: &str, extra: &[(&str, Value)]| {
            let mut config = HashMap::from([
                ("url".to_string(), Value::String(url.to_string())),
                ("out".to_string(), Value::String("tool".to_string())),
            ]);
            config.extend(extra.iter().map(|(k, v)| ((*k).to_string(), v.clone())));
            async move {
                Driver
                    .parse(parse_req("//p:fetch", config), &StdCancellationToken::new())
                    .await
            }
        };
        let list = |addrs: &[&str]| {
            Value::List(
                addrs
                    .iter()
                    .map(|a| Value::String((*a).to_string()))
                    .collect(),
            )
        };
        let read = "${read://p:tool_url}";
        let plain = parse(read, &[]).await.expect("parse").target_def;
        let with = parse(read, &[("refresh", list(&[":tool_release", "//q:other"]))])
            .await
            .expect("parse")
            .target_def;
        assert_eq!(
            with.def_de::<HttpFetchDef>().refresh,
            ["//p:tool_release", "//q:other"]
        );
        assert!(plain.def_de::<HttpFetchDef>().refresh.is_empty());
        assert_eq!(with.hash, plain.hash, "`refresh` moves no key");

        for (url, refresh, why) in [
            (
                "https://x/tool",
                ":tool_release",
                "applies only to a url computed",
            ),
            (read, ":tool_release|out", "names part of a target's output"),
            (
                read,
                ":tool_release[x.json]",
                "names part of a target's output",
            ),
        ] {
            let Err(err) = parse(url, &[("refresh", list(&[refresh]))]).await else {
                panic!("{url} {refresh}: refused");
            };
            let err = format!("{err:#}");
            assert!(err.contains("`refresh`") && err.contains(why), "{err}");
        }
    }

    /// `cache = False` turns off both tiers.
    #[tokio::test]
    async fn parse_cache_false_disables_both_tiers() {
        let config = HashMap::from([
            (
                "url".to_string(),
                Value::String("https://x/tool".to_string()),
            ),
            ("cache".to_string(), Value::Bool(false)),
        ]);
        let resp = Driver
            .parse(
                parse_req("//tools/dl:tool", config),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse");

        let cache = resp.target_def.cache;
        assert!(!cache.enabled);
        assert!(!cache.remote_enabled);
    }

    /// The dict form toggles the tiers independently: keep the fetch local but
    /// off the remote cache.
    #[tokio::test]
    async fn parse_cache_dict_can_disable_remote_only() {
        let config = HashMap::from([
            (
                "url".to_string(),
                Value::String("https://x/tool".to_string()),
            ),
            (
                "cache".to_string(),
                Value::Map(HashMap::from([("remote".to_string(), Value::Bool(false))])),
            ),
        ]);
        let resp = Driver
            .parse(
                parse_req("//tools/dl:tool", config),
                &StdCancellationToken::new(),
            )
            .await
            .expect("parse");

        let cache = resp.target_def.cache;
        assert!(cache.enabled, "local stays on");
        assert!(!cache.remote_enabled, "remote disabled");
    }

    pub(super) async fn parse_with_credentials(
        url: &str,
        credentials: &[&str],
    ) -> anyhow::Result<TargetDef> {
        let mut config = HashMap::from([
            ("url".to_string(), Value::String(url.to_string())),
            ("sha256".to_string(), Value::String(BODY_SHA.to_string())),
        ]);
        if !credentials.is_empty() {
            config.insert(
                "credentials".to_string(),
                Value::List(
                    credentials
                        .iter()
                        .map(|c| Value::String((*c).to_string()))
                        .collect(),
                ),
            );
        }
        Ok(Driver
            .parse(parse_req("//dl:tool", config), &StdCancellationToken::new())
            .await?
            .target_def)
    }

    /// A credential is an edge the cache key cannot see: annotated, neither
    /// hashed nor materialized at runtime, resolved against the package, and
    /// adding one leaves the def hash where it was.
    #[tokio::test]
    async fn credentials_are_unhashed_edges() {
        let plain = parse_with_credentials("https://x/tool", &[])
            .await
            .expect("parse");
        assert!(plain.inputs.is_empty());
        let gated = parse_with_credentials("https://x/tool", &[":netrc"])
            .await
            .expect("parse");
        let [edge] = gated.inputs.as_slice() else {
            panic!("one credential edge, got {}", gated.inputs.len());
        };
        assert!(hdriver_support::credential::is_credential(
            &edge.annotations
        ));
        assert!(!edge.hashed && !edge.runtime);
        assert_eq!(edge.r#ref.to_string(), "//dl:netrc");
        assert_eq!(gated.hash, plain.hash, "a credential must not move the key");
    }

    /// Parse refuses a URL credentials cannot be sent to safely: one naming
    /// its own user (two identities, the client picking), or plain http to a
    /// host off this machine. Without `credentials`, both are accepted.
    #[tokio::test]
    async fn credentials_refuse_userinfo_and_cleartext() {
        for (url, wants) in [
            ("https://u:p@x/tool", "url carries a username or password"),
            ("http://x/tool", "clear text"),
        ] {
            let Err(err) = parse_with_credentials(url, &["//auth:netrc"]).await else {
                panic!("{url} with credentials must fail parse");
            };
            let msg = format!("{err:#}");
            assert!(msg.contains(wants), "{msg}");
            assert!(
                msg.contains("//dl:tool"),
                "the error names the target: {msg}"
            );
            parse_with_credentials(url, &[])
                .await
                .expect("without credentials, the url is the author's own business");
        }
        parse_with_credentials("http://127.0.0.1:8080/tool", &["//auth:netrc"])
            .await
            .expect("loopback is exempt");
    }

    pub(super) const REF: &str = "${read://gh:tool_url}";

    pub(super) async fn parse_deferred(
        url: &str,
        extra: &[(&str, Value)],
    ) -> anyhow::Result<TargetDef> {
        let mut config = HashMap::from([("url".to_string(), Value::String(url.to_string()))]);
        config.extend(extra.iter().map(|(k, v)| ((*k).to_string(), v.clone())));
        Ok(Driver
            .parse(
                parse_req("//dl:tool@goos=linux", config),
                &StdCancellationToken::new(),
            )
            .await?
            .target_def)
    }

    fn out(name: &str) -> (&'static str, Value) {
        ("out", Value::String(name.to_string()))
    }

    /// A computed url is held as written, hashed without the address it reads,
    /// and needs `out`.
    #[tokio::test]
    async fn a_deferred_url_is_held_unresolved_and_needs_out() {
        let def = parse_deferred(REF, &[out("tool.tgz")])
            .await
            .expect("parse");
        assert_eq!(def.def::<HttpFetchDef>().url.raw(), REF);
        assert_eq!(def.def::<HttpFetchDef>().out, "dl/tool.tgz");
        let other = parse_deferred("${read://gh:other_url}", &[out("tool.tgz")])
            .await
            .expect("parse");
        assert_eq!(def.hash, other.hash, "the key binds what is read");
        // Text around the reference is fine, braces included; `$$` is
        // reproduced.
        for url in [
            format!("{REF}?x=$$1"),
            format!("https://x/{{goos}}/{REF}"),
            format!("{REF}/{{{{v}}}}"),
        ] {
            let def = parse_deferred(&url, &[out("t")])
                .await
                .unwrap_or_else(|e| panic!("{url}: text beside a reference: {e:#}"));
            assert_eq!(def.def::<HttpFetchDef>().url.raw(), url);
        }

        let Err(err) = parse_deferred(REF, &[]).await else {
            panic!("no file name to default to at parse");
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("set `out`") && msg.contains("//dl:tool"),
            "{msg}"
        );
    }

    /// Only `${read:}` makes sense in a reference url: each other `${…}` is
    /// refused, naming the reason.
    #[tokio::test]
    async fn a_deferred_url_refuses_other_kinds() {
        for (url, wants) in [
            (format!("{REF}${{FOO}}"), "only `${read://…}` is accepted"),
            (
                format!("{REF}/${{src://dl:other}}"),
                "names no sandbox path",
            ),
            ("${src://dl:other}".to_string(), "names no sandbox path"),
            ("${resource:cpu}".to_string(), "allotment"),
            (
                "${runtime_read://dl:other}".to_string(),
                "`${runtime_read://…}` is kept out of the cache key",
            ),
            (
                format!("{REF}/${{runtime_read://dl:other}}"),
                "a label, never a selector",
            ),
        ] {
            let Err(err) = parse_deferred(&url, &[out("t")]).await else {
                panic!("{url} must be refused");
            };
            let msg = format!("{err:#}");
            assert!(msg.contains(wants), "{url}: {msg}");
            assert!(msg.contains("//dl:tool"), "names the target: {msg}");
        }
    }

    /// Run a parsed def with `deferred` resolved as the host would, and one
    /// credential mount when the def declares one.
    async fn run_resolved(def: &TargetDef, resolved: &str) -> anyhow::Result<()> {
        let mounts = if def.inputs.is_empty() {
            vec![]
        } else {
            vec![hplugin::driver::CredentialMount::default()]
        };
        run_with(def, resolved, mounts, &StdCancellationToken::new()).await
    }

    /// Does what [`run_resolved`] does, with the given `mounts` and `ctoken`.
    pub(super) async fn run_with(
        def: &TargetDef,
        resolved: &str,
        mounts: Vec<hplugin::driver::CredentialMount>,
        ctoken: &StdCancellationToken,
    ) -> anyhow::Result<()> {
        let dir = tempfile::tempdir().expect("tempdir");
        let id = "test".to_string();
        let mut request = hplugin::driver::RunRequest::new(&id, def, dir.path());
        request.deferred = [(
            REF.to_string(),
            hplugin::driver::DeferredValue::ready(resolved),
        )]
        .into();
        request.credentials = mounts;
        Driver
            .run(
                ManagedRunRequest {
                    request,
                    sandbox_dir: dir.path().to_path_buf(),
                    sandbox_ws_dir: dir.path().to_path_buf(),
                    sandbox_pkg_dir: dir.path().to_path_buf(),
                    inputs: vec![],
                },
                ctoken,
            )
            .await
            .map(|_| ())
    }

    /// What parse checks on a literal url is checked at run on a resolved one:
    /// with credentials, plain http off this machine and userinfo are refused
    /// before any request; and a value that is no http(s) URL at all is
    /// refused with or without them.
    #[tokio::test]
    async fn a_resolved_url_gets_the_literal_urls_checks() {
        let gated = parse_deferred(
            REF,
            &[
                out("t"),
                (
                    "credentials",
                    Value::List(vec![Value::String("//auth:netrc".to_string())]),
                ),
            ],
        )
        .await
        .expect("a computed url with credentials parses: it is checked at run");
        for (resolved, wants) in [
            ("http://x.example/asset", "clear text"),
            ("https://u:p@x.example/asset", "username or password"),
        ] {
            let msg = format!("{:#}", run_resolved(&gated, resolved).await.unwrap_err());
            assert!(msg.contains(wants), "{resolved}: {msg}");
            assert!(msg.contains("//dl:tool"), "names the target: {msg}");
        }

        let anonymous = parse_deferred(REF, &[out("t")]).await.expect("parse");
        for (resolved, wants) in [
            ("file:///etc/passwd", "only http and https"),
            ("not a url", "whitespace"),
            ("https://x/a\nhttps://y/b", "whitespace"),
            ("relative/path", "resolved to"),
            ("", "resolved to an empty value"),
        ] {
            let msg = format!(
                "{:#}",
                run_resolved(&anonymous, resolved).await.unwrap_err()
            );
            assert!(msg.contains(wants), "{resolved:?}: {msg}");
            assert!(msg.contains(REF), "names the reference: {msg}");
        }
    }

    /// Every refusal of a resolved url, with or without credentials, names the
    /// reference as written and the value it resolved to, which is not a
    /// secret. It never shows a url's password or query, which are credential
    /// material.
    #[tokio::test]
    async fn http_url_error_quotes_value_without_password() {
        let gated = parse_deferred(
            REF,
            &[
                out("t"),
                (
                    "credentials",
                    Value::List(vec![Value::String("//auth:netrc".to_string())]),
                ),
            ],
        )
        .await
        .expect("parse");
        let anonymous = parse_deferred(REF, &[out("t")]).await.expect("parse");
        // (the resolved value, the part of it the message shows)
        for (def, resolved, shown) in [
            (
                &gated,
                "https://u:S3CRET@x.example/asset",
                "carries a username",
            ),
            (&gated, "https://x.example/a?sig=S3CRET", "\"x.example\""),
            (&gated, "https://x/a VALUE", "VALUE"),
            (&anonymous, "ftp://x.example/VALUE", "ftp://x.example/VALUE"),
            (&anonymous, "VALUE-relative", "VALUE-relative"),
            (&anonymous, "https://x/a\nVALUE", r"\nVALUE"),
        ] {
            let msg = format!("{:#}", run_resolved(def, resolved).await.unwrap_err());
            assert!(msg.contains(REF), "names the reference: {msg}");
            assert!(msg.contains(shown), "{resolved:?}: shows {shown}: {msg}");
            assert!(
                !msg.contains("S3CRET"),
                "{resolved:?}: quoted the password or query: {msg}"
            );
        }
        // And the check itself, which parse runs on a literal url and run on a
        // resolved one, quotes the url without its password.
        for bad in ["https://u:S3CRET@/x", "not a url?sig=S3CRET"] {
            let msg = format!("{:#}", auth::check_url(bad).expect_err(bad));
            assert!(!msg.contains("S3CRET"), "{bad:?}: {msg}");
        }
        // A literal url refused at parse for the password it carries is quoted
        // without it (and without its query).
        let err = parse_deferred(
            "https://u:S3CRET@x.example/asset?sig=S3CRET",
            &[
                out("t"),
                (
                    "credentials",
                    Value::List(vec![Value::String("//auth:netrc".to_string())]),
                ),
            ],
        )
        .await
        .err()
        .expect("a url with a password and credentials is refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("https://x.example/asset"), "{msg}");
        assert!(!msg.contains("S3CRET"), "quoted the password: {msg}");
    }

    /// A resolved url is the producer's bytes, not a template: a `{` in it is
    /// sent as a literal (percent-encoded) character.
    #[tokio::test]
    async fn a_resolved_url_is_not_a_template() {
        let (listener, base) = bind();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let n = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
            let _ = tx.send(head.lines().next().unwrap_or_default().to_string());
            let _ = std::io::Write::write_all(&mut sock, ok(BODY).as_bytes());
        });
        let def = parse_deferred(REF, &[out("t")]).await.expect("parse");
        run_resolved(&def, &format!("{base}/tool-{{os}}}}.bin"))
            .await
            .expect("a brace in a resolved url is fetched as written");
        assert_eq!(
            rx.recv().expect("one request"),
            "GET /tool-%7Bos%7D%7D.bin HTTP/1.1"
        );
    }

    /// The parse warning fires exactly when the target is gated, has no
    /// `sha256`, is cached, and does not say `unpinned = True`.
    #[test]
    fn only_a_gated_unpinned_cached_fetch_warns() {
        let on = hplugin::driver::targetdef::CacheConfig::on(false);
        let off = hplugin::driver::targetdef::CacheConfig::off();
        // (gated, sha256, cache, declared unpinned, warns, why)
        let cases = [
            (true, "", &on, false, true, "gated, no sha256, cached"),
            (true, BODY_SHA, &on, false, false, "pinned"),
            (true, "", &off, false, false, "uncached"),
            (false, "", &on, false, false, "anonymous"),
            (true, "", &on, true, false, "declared unpinned"),
            (
                false,
                "",
                &on,
                true,
                false,
                "anonymous and declared unpinned",
            ),
        ];
        for (gated, sha, cache, declared, want, why) in cases {
            assert_eq!(
                gated_and_unpinned(gated, sha, cache, declared),
                want,
                "{why}"
            );
        }
    }

    /// Answer the requests on `listener` with `responses`, in order, and report
    /// the `Authorization` header each arrived with (empty when none).
    fn answer(
        listener: std::net::TcpListener,
        responses: Vec<String>,
    ) -> std::sync::mpsc::Receiver<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for resp in responses {
                let Ok((mut sock, _)) = listener.accept() else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let n = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
                let head = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
                let auth = head
                    .lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case("authorization"))
                            .map(|(_, v)| v.trim().to_string())
                    })
                    .unwrap_or_default();
                let _ = tx.send(auth);
                let _ = std::io::Write::write_all(&mut sock, resp.as_bytes());
            }
        });
        rx
    }

    fn bind() -> (std::net::TcpListener, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}", listener.local_addr().expect("addr"));
        (listener, url)
    }

    fn ok(body: &[u8]) -> String {
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body.len(),
            String::from_utf8_lossy(body)
        )
    }

    fn status(line: &str) -> String {
        format!("HTTP/1.1 {line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
    }

    fn redirect(to: &str) -> String {
        format!(
            "HTTP/1.1 302 Found\r\nLocation: {to}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
    }

    fn creds() -> hfetch::BasicAuth {
        hfetch::BasicAuth {
            username: "u".to_string(),
            password: "p".to_string(),
        }
    }

    fn authed(auth: &hfetch::BasicAuth) -> hfetch::RequestOptions<'_> {
        hfetch::RequestOptions {
            auth: Some(hfetch::Auth::Basic(auth)),
            ..Default::default()
        }
    }

    /// base64("u:p")
    const BASIC_U_P: &str = "Basic dTpw";

    /// Serve one request on `listener` and report its whole head, lowercased.
    fn answer_head(listener: std::net::TcpListener) -> std::sync::mpsc::Receiver<String> {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let n = std::io::Read::read(&mut sock, &mut buf).unwrap_or(0);
            let _ =
                tx.send(String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).to_lowercase());
            let _ = std::io::Write::write_all(&mut sock, ok(b"x").as_bytes());
        });
        rx
    }

    /// Every request says who it is (`heph/<version>`; GitHub's API refuses one
    /// that does not), and carries the target's headers.
    #[tokio::test]
    async fn fetch_sends_the_user_agent_and_the_targets_headers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let ua = format!("user-agent: {}", hfetch::user_agent().to_lowercase());
        assert!(ua.starts_with("user-agent: heph/"), "{ua}");

        let (listener, url) = bind();
        let head = answer_head(listener);
        fetch(
            &url,
            Default::default(),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert!(
            head.recv().expect("request").contains(&ua),
            "default user agent"
        );

        let (listener, url) = bind();
        let head = answer_head(listener);
        let headers = vec![
            ("accept".to_string(), "application/octet-stream".to_string()),
            ("user-agent".to_string(), "custom/1".to_string()),
        ];
        let opts = hfetch::RequestOptions {
            headers: &headers,
            ..Default::default()
        };
        fetch(&url, opts, "", false, &dest, std::future::pending())
            .await
            .expect("fetch");
        let got = head.recv().expect("request");
        assert!(got.contains("accept: application/octet-stream"), "{got}");
        assert!(got.contains("user-agent: custom/1"), "{got}");
        assert!(
            !got.contains("heph/"),
            "the target's user agent replaces the default: {got}"
        );
    }

    async fn parse_with_headers(headers: &[(&str, &str)]) -> anyhow::Result<TargetDef> {
        let mut config = HashMap::from([(
            "url".to_string(),
            Value::String("https://x/tool".to_string()),
        )]);
        if !headers.is_empty() {
            config.insert(
                "headers".to_string(),
                Value::Map(
                    headers
                        .iter()
                        .map(|(k, v)| ((*k).to_string(), Value::String((*v).to_string())))
                        .collect(),
                ),
            );
        }
        Ok(Driver
            .parse(parse_req("//dl:tool", config), &StdCancellationToken::new())
            .await?
            .target_def)
    }

    /// Headers are part of the target's identity, spelled any case. A target
    /// without them keeps the key that an older heph, which has no `headers`,
    /// gives it.
    #[tokio::test]
    async fn headers_are_hashed_case_insensitively() {
        let plain = parse_with_headers(&[]).await.expect("parse");
        let a = parse_with_headers(&[("Accept", "application/octet-stream")])
            .await
            .expect("parse");
        let b = parse_with_headers(&[("accept", "application/octet-stream")])
            .await
            .expect("parse");
        let c = parse_with_headers(&[("Accept", "application/json")])
            .await
            .expect("parse");
        assert_ne!(a.hash, plain.hash, "a header moves the key");
        assert_eq!(a.hash, b.hash, "header names are case-insensitive");
        assert_ne!(a.hash, c.hash, "a header value moves the key");

        // The pin comes from a heph without `headers`: the
        // url/sha256/out/executable hash of this target must not move.
        // `unpinned` only silences warnings, and `refresh` only words an error,
        // so they move no key either.
        let mut h = DebugHasher::new(Xxh3Default::new(), || "pin".to_string());
        HttpFetchDef {
            url: Deferred::new("https://x/tool"),
            sha256: BODY_SHA.to_string(),
            out: "dl/tool".to_string(),
            executable: false,
            headers: vec![],
            unpinned: true,
            refresh: vec!["//p:tool_release".to_string()],
        }
        .hash(&mut h);
        let mut old = DebugHasher::new(Xxh3Default::new(), || "pin".to_string());
        HTTP_FETCH_FORMAT_VERSION.hash(&mut old);
        Deferred::<String>::new("https://x/tool").hash(&mut old);
        BODY_SHA.hash(&mut old);
        "dl/tool".hash(&mut old);
        false.hash(&mut old);
        assert_eq!(h.finish(), old.finish(), "no headers hashes as before");
    }

    /// An older cache may hold an error page as the content of a fetch with no
    /// `sha256`, because old versions stored any answer below 400. The key of
    /// such a fetch must differ from the old one, or that page is served again.
    /// A pinned fetch keeps its key, because its bytes were always checked.
    #[tokio::test]
    async fn only_unpinned_fetches_move_their_key() {
        let sha = || ("sha256", Value::String(BODY_SHA.to_string()));
        let headers = || {
            let accept = Value::String("application/octet-stream".to_string());
            (
                "headers",
                Value::Map([("Accept".to_string(), accept)].into()),
            )
        };
        let unpinned = ("unpinned", Value::Bool(true));
        // (config other than the url, the old key, whether the key is kept)
        for (extra, had, keeps) in [
            (vec![sha()], "178bdb144e3b1cf5", true),
            (vec![sha(), headers()], "d0e122e307d64393", true),
            (vec![], "e16bff7f252df0e3", false),
            (vec![headers()], "24a13b72a588e9dc", false),
            (vec![unpinned], "e16bff7f252df0e3", false),
        ] {
            let case = format!("{:?}", extra.iter().map(|(k, _)| *k).collect::<Vec<_>>());
            let mut config = HashMap::from([(
                "url".to_string(),
                Value::String("https://x/tool".to_string()),
            )]);
            config.extend(extra.into_iter().map(|(k, v)| (k.to_string(), v)));
            let def = Driver
                .parse(parse_req("//dl:tool", config), &StdCancellationToken::new())
                .await
                .expect("parse")
                .target_def;
            let got = String::from_utf8_lossy(&def.hash).into_owned();
            assert_eq!(got == had, keeps, "{case}: the hash was {had} and is {got}");
        }
    }

    /// The file is the body of a 200, or of a 206 when the target asked for a
    /// `Range`. Any other answer must fail and leave nothing at the output path.
    #[tokio::test]
    async fn only_the_requested_status_is_content() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let range = [("range".to_string(), "bytes=0-3".to_string())];
        let fetched = |line: &'static str, headers: &'static str, ranged: bool| {
            let (dest, range) = (&dest, &range);
            async move {
                let (listener, url) = bind();
                let _seen = answer(
                    listener,
                    vec![format!(
                        "HTTP/1.1 {line}\r\n{headers}Connection: close\r\n\r\n"
                    )],
                );
                let opts = hfetch::RequestOptions {
                    headers: if ranged { range } else { &[] },
                    ..Default::default()
                };
                fetch(&url, opts, "", false, dest, std::future::pending()).await
            }
        };
        const EMPTY: &str = "Content-Length: 0\r\n";

        for (line, ranged) in [
            ("200 OK", false),
            // A server may ignore `Range` and send the whole file.
            ("200 OK", true),
            ("206 Partial Content", true),
        ] {
            fetched(line, EMPTY, ranged)
                .await
                .unwrap_or_else(|e| panic!("{line}: {e:#}"));
            std::fs::remove_file(&dest).expect("the file is there");
        }

        let mut stored = vec![];
        for (line, headers, ranged, status, why) in [
            ("202 Accepted", EMPTY, false, 202, "not the file"),
            ("203 Non-Authoritative", EMPTY, false, 203, "not the file"),
            ("204 No Content", "", false, 204, "not the file"),
            ("206 Partial Content", EMPTY, false, 206, "no `Range`"),
            ("204 No Content", "", true, 204, "not the file"),
            ("301 Moved Permanently", EMPTY, false, 301, "`Location`"),
            ("307 Temporary Redirect", EMPTY, true, 307, "`Location`"),
            ("304 Not Modified", "", false, 304, "not the file"),
            ("404 Not Found", EMPTY, true, 404, "404 Not Found"),
        ] {
            let Err(err) = fetched(line, headers, ranged).await else {
                stored.push((line, ranged));
                std::fs::remove_file(&dest).expect("the file is there");
                continue;
            };
            assert_eq!(hfetch::http_status(&err), Some(status), "{line}: {err:#}");
            assert!(format!("{err:#}").contains(why), "{line}: {err:#}");
            assert!(!dest.exists(), "{line}: the failed fetch left a file");
        }
        assert_eq!(
            stored,
            [],
            "these answers were stored as the file (status line, `Range` asked for)"
        );
    }

    /// Secrets, client-owned headers, two spellings of one name, and bytes a
    /// header cannot carry are refused at parse, without quoting the value.
    #[tokio::test]
    async fn headers_that_cannot_be_set_are_refused() {
        for (headers, wants) in [
            (
                vec![("Authorization", "Bearer s3cr3t")],
                "declare `credentials`",
            ),
            (vec![("cookie", "s=s3cr3t")], "declare `credentials`"),
            (
                vec![("Proxy-Authorization", "s3cr3t")],
                "declare `credentials`",
            ),
            (vec![("Host", "evil.example")], "derives it from the url"),
            (vec![("Content-Length", "1")], "the client sets it"),
            (vec![("Accept", "a"), ("accept", "b")], "are one header"),
            (vec![("bad name", "v")], "not a valid HTTP header name"),
            (vec![("X-Token", "s3cr3t\nInjected: 1")], "cannot carry"),
        ] {
            let Err(err) = parse_with_headers(&headers).await else {
                panic!("{headers:?} must fail parse");
            };
            let msg = format!("{err:#}");
            assert!(msg.contains(wants), "{headers:?}: {msg}");
            assert!(msg.contains("//dl:tool"), "names the target: {msg}");
            assert!(!msg.contains("s3cr3t"), "quoted a value: {msg}");
        }
    }

    /// The selected entry goes out as basic auth, and nothing goes out without
    /// one.
    #[tokio::test]
    async fn fetch_sends_basic_auth_only_when_given() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");

        let (listener, url) = bind();
        let auth = answer(listener, vec![ok(b"x")]);
        fetch(
            &url,
            authed(&creds()),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert_eq!(auth.recv().expect("request"), BASIC_U_P);

        let (listener, url) = bind();
        let auth = answer(listener, vec![ok(b"x")]);
        fetch(
            &url,
            Default::default(),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert_eq!(auth.recv().expect("request"), "");
    }

    /// A redirect to another origin (here another port) does not carry the
    /// credential, so a CDN a release asset redirects to never sees it; a
    /// redirect within the origin does. reqwest does this by default, but a
    /// redirect policy set on the client would silently change it.
    #[tokio::test]
    async fn a_cross_origin_redirect_drops_the_credential() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");

        let (cdn_listener, cdn) = bind();
        let (origin_listener, origin) = bind();
        let at_cdn = answer(cdn_listener, vec![ok(b"x")]);
        let at_origin = answer(origin_listener, vec![redirect(&format!("{cdn}/signed"))]);
        fetch(
            &origin,
            authed(&creds()),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert_eq!(at_origin.recv().expect("origin request"), BASIC_U_P);
        assert_eq!(at_cdn.recv().expect("cdn request"), "", "leaked to the CDN");

        let (listener, url) = bind();
        let seen = answer(listener, vec![redirect(&format!("{url}/next")), ok(b"x")]);
        fetch(
            &url,
            authed(&creds()),
            "",
            false,
            &dest,
            std::future::pending(),
        )
        .await
        .expect("fetch");
        assert_eq!(seen.recv().expect("first"), BASIC_U_P);
        assert_eq!(seen.recv().expect("same-origin hop"), BASIC_U_P);
    }

    /// A 401 or 403 leads with its status, then says how the request was
    /// authenticated and what to check; any other failure is no refusal.
    #[tokio::test]
    async fn a_refused_fetch_says_how_it_was_authenticated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dest = dir.path().join("tool");
        let failed = |line: &'static str| {
            let dest = dest.clone();
            async move {
                let (listener, url) = bind();
                let _seen = answer(listener, vec![status(line)]);
                fetch(
                    &url,
                    Default::default(),
                    "",
                    false,
                    &dest,
                    std::future::pending(),
                )
                .await
                .expect_err(line)
            }
        };
        let selected = auth::Selected {
            auth: creds(),
            credential: "//auth:files".to_string(),
            host: "files.example".to_string(),
        };

        let url = "https://files.example/tool?sig=s3cr3t";
        let refused = |err: &anyhow::Error, selected: Option<&auth::Selected>| {
            Refused::of(err, selected, url).map(|r| r.to_string())
        };
        let unauthorized = failed("401 Unauthorized").await;
        let anonymous = refused(&unauthorized, None).expect("refused");
        assert!(
            anonymous.starts_with(
                "the server answered HTTP 401 for GET https://files.example/tool, and the target \
                 names no `credentials`."
            ) && anonymous.contains("heph.http_fetch.bearer([\"files.example\"])")
                && anonymous.contains("heph.auth.netrc([\"files.example\"])")
                && anonymous.contains("plugin has for downloads (`heph inspect functions`"),
            "{anonymous}"
        );
        let declared = refused(&unauthorized, Some(&selected)).expect("refused");
        assert!(
            declared.starts_with("server refused credential //auth:files (HTTP 401)")
                && declared.contains("netrc `machine files.example` entry")
                && declared.contains("with `heph.http_fetch.bearer` instead"),
            "{declared}"
        );

        let forbidden = failed("403 Forbidden").await;
        let declared = refused(&forbidden, Some(&selected)).expect("refused");
        assert!(declared.contains("(HTTP 403)"), "{declared}");
        assert!(
            !declared.contains("s3cr3t"),
            "the query is redacted: {declared}"
        );

        let missing = failed("404 Not Found").await;
        assert_eq!(
            refused(&missing, None),
            None,
            "an anonymous 404 is no refusal"
        );
        let hidden = refused(&missing, Some(&selected)).expect("a 404 with a credential");
        assert!(
            hidden.starts_with("sent credential //auth:files; the server answered 404 for GET"),
            "{hidden}"
        );

        // A 404 on a url read from another target names that target, as an
        // address, and how to refresh a stale lookup; a literal url, or any
        // other status, gets no such hint.
        let read = "${read://tools:gh_url}";
        let stale = stale_url_hint(&missing, read, &[]).expect("hint");
        assert!(
            stale.contains("//tools:gh_url")
                && !stale.contains("${read")
                && stale.contains("`heph run --force <the lookup's address>`"),
            "{stale}"
        );
        // With `refresh`, the exact command for each lookup, never the
        // producer of the url (it is uncached: forcing it recovers nothing).
        let refresh = ["//tools:gh_release".to_string(), "//t:b".to_string()];
        let exact = stale_url_hint(&missing, read, &refresh).expect("hint");
        assert!(
            exact.contains("`heph run --force //tools:gh_release`, then `heph run --force //t:b`")
                && !exact.contains("--force //tools:gh_url")
                && !exact.contains("<the lookup's address>"),
            "{exact}"
        );
        assert_eq!(stale_url_hint(&missing, "https://x/tool", &refresh), None);
        assert_eq!(stale_url_hint(&forbidden, read, &refresh), None);
    }
}
