//! Builds the `cache-objstore` kit's [`ObjStoreBackend`] for a cache URI on
//! one of core's own schemes: `http(s)://`, `memory://`, `file://`. Every
//! other scheme is a plugin backend's (D16), and core holds no cloud store's
//! code.
//!
//! `http(s)://` goes through object_store's HTTP builder, so it carries
//! [`retry_config()`] directly; `file`/`memory` go through
//! `object_store::parse_url_opts`, which dispatches on the scheme. The HTTP
//! client's settings are read from the process environment, or, when heph's
//! own `HEPH_CACHE_<NAME>_*` / `HEPH_HTTP_*` namespace holds any, from that
//! alone; see [`SchemeEnv`].
//!
//! The transfers, their stall bounds and the typing of a refused credential are
//! the kit's; see `cache_objstore`.

use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::remote_cache_credential::CellHttpConnector;
use anyhow::Context;
use cache_objstore::{ObjStoreBackend, SchemeEnv, retry_config};
use object_store::http::HttpBuilder;
use object_store::{
    ClientConfigKey, ClientOptions, ObjectStore, ObjectStoreScheme, RetryConfig, parse_url_opts,
};
use std::sync::Arc;
use url::Url;

/// Env-var prefix that scopes an `http(s)://` cache's client settings to heph.
///
/// The ambient environment is not heph's to claim: it is shared with every
/// other tool on the machine *and* with the targets heph builds. The suffix is
/// the client's own setting name (`HEPH_HTTP_PROXY_URL` for `PROXY_URL`). A
/// plugin backend reads a namespace of its own, which it declares.
///
/// A kind is not always specific enough, so each cache also has a namespace of
/// its own, [`cache_env_prefix`], which outranks this one.
const HTTP_ENV_PREFIX: &str = "HEPH_HTTP_";
/// Namespace under which each individual cache gets its own prefix.
const CACHE_ENV_PREFIX: &str = "HEPH_CACHE_";

/// The env-var prefix carrying one named cache's settings:
/// `HEPH_CACHE_<NAME>_`, the cache's own name from `caches:` uppercased with
/// every character outside `[A-Za-z0-9]` replaced by `_` — a shell variable
/// cannot spell the rest, and a cache named `build-cache` should not be
/// unreachable for it.
///
/// This is what lets two caches of the same kind hold different credentials:
/// `caches: { r2: …, corp: … }` reads `HEPH_CACHE_R2_ACCESS_KEY_ID` and
/// `HEPH_CACHE_CORP_ACCESS_KEY_ID`. No config field selects it — the name in
/// `caches:` already identifies the cache, and a second place to write it down
/// is a second place for it to be wrong. A plugin backend gets it in its
/// `OpenRequest`.
///
/// Because the mapping is not injective (`a-b` and `a_b` collide),
/// [`RemoteCacheSet::new`](crate::engine::RemoteCacheSet::new) rejects a config
/// whose caches share a prefix rather than letting one silently answer for the
/// other.
pub fn cache_env_prefix(name: &str) -> String {
    let mut prefix = String::with_capacity(CACHE_ENV_PREFIX.len() + name.len() + 1);
    prefix.push_str(CACHE_ENV_PREFIX);
    prefix.extend(name.chars().map(|c| {
        if c.is_ascii_alphanumeric() {
            c.to_ascii_uppercase()
        } else {
            '_'
        }
    }));
    prefix.push('_');
    prefix
}

/// Per-cache settings that have no place in the cache URI.
#[derive(Debug, Clone, Copy, Default)]
pub struct StoreOptions<'a> {
    /// `caches.<name>.endpoint`: a plugin backend's setting. Core's own
    /// schemes take none, and refuse it rather than ignore it.
    pub endpoint: Option<&'a str>,
    /// `caches.<name>.region`: as `endpoint`.
    pub region: Option<&'a str>,
    /// This cache's own env-var namespace, `HEPH_CACHE_<NAME>_` — see
    /// [`cache_env_prefix`], which builds it, and [`SchemeEnv`], which ranks it
    /// above the per-kind namespace and the ambient environment.
    pub cache_env_prefix: Option<&'a str>,
    /// The cache's credential (`caches.<name>.credential`). When set, it is the
    /// only identity the store signs with: http(s) sets `Authorization` from
    /// it on every request, and no `HEPH_*` or ambient variable supplies a
    /// credential.
    pub credential: Option<&'a Arc<CacheCredentialCell>>,
    /// Lift object_store's plaintext-HTTP block on an `http://` cache, as
    /// `HEPH_HTTP_ALLOW_HTTP=true` does. Only an engine built for tests sets
    /// it, so a test's local server needs no process-wide variable.
    pub allow_http: bool,
}

impl StoreOptions<'_> {
    /// Reject endpoint/region on a store that has no notion of them. Silently
    /// dropping them would leave a cache pointed at the wrong host with nothing
    /// in the output saying so; failing at startup names the field and the URI.
    fn reject_endpoint(&self, uri: &str) -> anyhow::Result<()> {
        let field = match (self.endpoint, self.region) {
            (Some(_), _) => "endpoint",
            (_, Some(_)) => "region",
            _ => return Ok(()),
        };
        anyhow::bail!(
            "`{field}` is a setting of a plugin's cache backend; core's remote cache {uri} \
             takes none"
        )
    }

    /// The namespaces this store reads, most specific first: this one cache,
    /// then every cache of this kind. See [`SchemeEnv`] for what "most specific
    /// first" buys.
    fn prefixes<'p>(&'p self, scheme_prefix: &'p str) -> Vec<&'p str> {
        self.cache_env_prefix
            .into_iter()
            .chain(std::iter::once(scheme_prefix))
            .collect()
    }
}

/// Build a backend from a cache URI. Pure/synchronous — constructs the
/// client only; no network or credential validation happens here (the first
/// real request surfaces auth errors).
///
/// `max_concurrency` caps in-flight requests to this store via
/// [`ObjStoreBackend::new`]'s request bound, so a wide build fan-out can't
/// open thousands of simultaneous connections.
pub fn from_uri(
    uri: &str,
    max_concurrency: usize,
    opts_override: &StoreOptions<'_>,
) -> anyhow::Result<ObjStoreBackend> {
    from_uri_with_env(
        uri,
        max_concurrency,
        opts_override,
        utf8_env(std::env::vars_os()),
    )
}

/// The pairs of `vars` that are UTF-8, the rest dropped: no setting a store
/// reads is spelled outside UTF-8, and `std::env::vars` would panic on one.
pub(crate) fn utf8_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> impl Iterator<Item = (String, String)> {
    vars.into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// [`from_uri`] with the environment passed in, so the namespace rules of
/// [`SchemeEnv`] are testable without mutating — and racing on — the process
/// environment.
pub(super) fn from_uri_with_env(
    uri: &str,
    max_concurrency: usize,
    opts_override: &StoreOptions<'_>,
    env: impl IntoIterator<Item = (String, String)>,
) -> anyhow::Result<ObjStoreBackend> {
    let url = Url::parse(uri).with_context(|| format!("parse remote cache uri {uri}"))?;
    opts_override.reject_endpoint(uri)?;
    // `ObjectStoreScheme::parse` recognizes a cloud store's own host behind
    // `https://` too, which core does not serve.
    let (scheme, path) = ObjectStoreScheme::parse(&url)
        .with_context(|| format!("recognize remote cache uri scheme {uri}"))?;
    let store: Box<dyn ObjectStore> = match scheme {
        ObjectStoreScheme::Http => {
            let HttpPlan {
                base,
                client,
                retry,
            } = HttpPlan::of(&url, opts_override, env)?;
            let builder = HttpBuilder::new()
                .with_url(base)
                .with_client_options(client)
                .with_retry(retry);
            // object_store's HTTP store signs nothing: with a credential
            // the client sets `Authorization` on each request itself.
            let builder = match opts_override.credential {
                Some(cell) => builder.with_http_connector(CellHttpConnector {
                    inner: object_store::client::ReqwestConnector::default(),
                    cell: Arc::clone(cell),
                }),
                None => builder,
            };
            Box::new(
                builder
                    .build()
                    .with_context(|| format!("build HTTP store for {uri}"))?,
            )
        }
        // `file`/`memory`: no network client, no retry semantics — and no
        // credentials, so no `HEPH_*` namespace to carve out either.
        ObjectStoreScheme::Local | ObjectStoreScheme::Memory => {
            parse_url_opts(&url, env)
                .with_context(|| format!("open remote cache store for {uri}"))?
                .0
        }
        scheme if url.scheme() == "https" => {
            return Err(CloudHostUri::new(uri, &url, &scheme).into());
        }
        _ => anyhow::bail!(
            "remote cache uri {uri} uses a scheme a plugin serves; add the plugin that provides \
             it to `plugins:` in `.hephconfig`"
        ),
    };
    // Read bytes are counted by the host for every backend (`watch_growth`),
    // so this one counts none of its own.
    Ok(ObjStoreBackend::new(store, path, None, max_concurrency))
}

/// What an `http(s)://` cache's store is built from, typed so a test reads
/// what reaches the builder.
#[derive(Debug)]
struct HttpPlan {
    /// The URI up to its path.
    base: String,
    /// The kit's transfer settings, and the scoped namespace over the ambient
    /// environment ([`SchemeEnv::opts`]), folded as the builder folds them.
    client: ClientOptions,
    retry: RetryConfig,
}

impl HttpPlan {
    fn of(
        url: &Url,
        opts_override: &StoreOptions<'_>,
        env: impl IntoIterator<Item = (String, String)>,
    ) -> anyhow::Result<Self> {
        let mut opts =
            SchemeEnv::split::<ClientConfigKey>(&opts_override.prefixes(HTTP_ENV_PREFIX), env)?
                .opts(url.scheme());
        if opts_override.allow_http {
            opts.push(("allow_http".to_owned(), "true".to_owned()));
        }
        // Order is precedence: a later key overwrites an earlier one. A key
        // the client does not know was already refused, or is ambient noise.
        let client = opts
            .into_iter()
            .fold(ClientOptions::new(), |client, (key, value)| {
                match key.to_ascii_lowercase().parse() {
                    Ok(k) => client.with_config(k, value),
                    Err(_) => client,
                }
            });
        Ok(Self {
            base: url[..url::Position::BeforePath].to_owned(),
            client,
            retry: retry_config(),
        })
    }
}

/// A cache URI that reaches a cloud object store's own host over `https://`
/// (`*.amazonaws.com`, `*.r2.cloudflarestorage.com`, `*.blob.core.windows.net`,
/// `*.dfs.core.windows.net`, the Fabric hosts: whatever object_store's
/// `ObjectStoreScheme::parse` recognizes). Read as a plain HTTP cache it would
/// stop signing, so it is refused, with the URI rewritten onto the store's own
/// scheme, which a plugin serves. Typed so a caller can tell it from a URI
/// that does not parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudHostUri {
    /// The cache URI as written.
    pub uri: String,
    /// The store's own scheme, without `://`: `s3` or `az`.
    pub scheme: &'static str,
    /// The cache URI on [`scheme`](Self::scheme), when the URI says enough to
    /// write it (a bucket or container).
    pub rewrite: Option<String>,
    /// The `endpoint:` the rewrite needs: an S3-compatible store not on AWS.
    pub endpoint: Option<String>,
}

impl CloudHostUri {
    fn new(uri: &str, url: &Url, scheme: &ObjectStoreScheme) -> Self {
        let host = url.host_str().unwrap_or_default();
        // The first path segment (a bucket or container) and the rest.
        let path = url.path().trim_start_matches('/');
        let (first, rest) = path.split_once('/').unwrap_or((path, ""));
        let on = |scheme: &str, root: &str, rest: &str| {
            let rest = rest.trim_matches('/');
            if rest.is_empty() {
                format!("{scheme}://{root}")
            } else {
                format!("{scheme}://{root}/{rest}")
            }
        };
        let (scheme, rewrite, endpoint) = match scheme {
            ObjectStoreScheme::AmazonS3 if host.ends_with("r2.cloudflarestorage.com") => {
                let rewrite = (!first.is_empty()).then(|| on("s3", first, rest));
                ("s3", rewrite, Some(format!("https://{host}")))
            }
            // Path style: `s3.<region>.amazonaws.com/<bucket>/…`.
            ObjectStoreScheme::AmazonS3 if host.starts_with("s3") => {
                let rewrite = (!first.is_empty()).then(|| on("s3", first, rest));
                ("s3", rewrite, None)
            }
            // Virtual-hosted style: `<bucket>.s3[.-]<region>.amazonaws.com/…`.
            ObjectStoreScheme::AmazonS3 => {
                let bucket = host
                    .rmatch_indices(".s3")
                    .map(|(i, _)| i)
                    .find(|&i| matches!(host.as_bytes().get(i + 3), Some(b'.' | b'-')))
                    .and_then(|i| host.get(..i))
                    .filter(|b| !b.is_empty());
                ("s3", bucket.map(|b| on("s3", b, path)), None)
            }
            // The other store object_store recognizes behind `https://`: the
            // Azure blob, dfs and Fabric hosts. `az://<container>@<account
            // host>/…` keeps the account, which object_store reads from the
            // user part's host.
            _ => {
                let rewrite =
                    (!first.is_empty()).then(|| on("az", &format!("{first}@{host}"), rest));
                ("az", rewrite, None)
            }
        };
        Self {
            uri: uri.to_owned(),
            scheme,
            rewrite,
            endpoint,
        }
    }
}

impl std::fmt::Display for CloudHostUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache uri {} is a cloud object store's own host over https://, which a \
             plain HTTP cache would reach without signing: write it as ",
            self.uri
        )?;
        match &self.rewrite {
            Some(rewrite) => write!(f, "`{rewrite}`")?,
            None => write!(f, "`{}://<bucket>/<path>`", self.scheme)?,
        }
        if let Some(endpoint) = &self.endpoint {
            write!(f, " with `endpoint: {endpoint}`")?;
        }
        write!(
            f,
            " and add the plugin that provides `{}://` to `plugins:` in `.hephconfig` (`heph \
             tool plugins` lists the schemes each configured plugin serves)",
            self.scheme
        )
    }
}

impl std::error::Error for CloudHostUri {}

#[cfg(test)]
mod tests {
    use super::*;
    use hplugin::cache_backend::CacheBackend;

    async fn put(backend: &ObjStoreBackend, key: &str, data: &[u8]) {
        backend.write_small(key, data).await.expect("write_small");
    }

    async fn get(backend: &ObjStoreBackend, key: &str) -> Option<Vec<u8>> {
        backend.read_small(key).await.expect("read_small")
    }

    /// Env pairs, spelled the way a shell would.
    fn env(vars: &[(&str, &str)]) -> Vec<(String, String)> {
        vars.iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect()
    }

    #[tokio::test]
    async fn memory_backend_streams_under_prefix() {
        let backend = from_uri("memory:///repo-a", 10, &StoreOptions::default()).expect("backend");
        assert!(!backend.exists("k/v").await.expect("exists"));
        assert!(get(&backend, "k/v").await.is_none());

        put(&backend, "k/v", b"hello").await;
        assert!(backend.exists("k/v").await.expect("exists"));
        assert_eq!(get(&backend, "k/v").await.expect("present"), b"hello");
    }

    #[tokio::test]
    async fn file_backend_streams() {
        let dir = tempfile::tempdir().expect("tempdir");
        let uri = format!("file://{}", dir.path().display());
        let backend = from_uri(&uri, 10, &StoreOptions::default()).expect("backend");
        put(&backend, "a/b/c", b"payload").await;
        assert_eq!(get(&backend, "a/b/c").await.expect("present"), b"payload");
    }

    /// The plan an `http(s)://` store is built from, over `env` alone.
    fn http_plan(uri: &str, opts: &StoreOptions<'_>, vars: &[(&str, &str)]) -> HttpPlan {
        HttpPlan::of(&Url::parse(uri).expect("url"), opts, env(vars)).expect("plan")
    }

    /// What `key` is set to once the plan's settings are folded.
    fn setting(plan: &HttpPlan, key: ClientConfigKey) -> Option<String> {
        plan.client.get_config_value(&key)
    }

    #[test]
    fn http_scheme_wires_retry_config_not_object_store_default() {
        let plan = http_plan("http://example.com/prefix", &StoreOptions::default(), &[]);
        let want = retry_config();
        assert_eq!(plan.retry.max_retries, want.max_retries);
        assert_eq!(plan.retry.retry_timeout, want.retry_timeout);
        assert_ne!(
            plan.retry.max_retries,
            RetryConfig::default().max_retries,
            "object_store's default retry policy"
        );
        assert_eq!(plan.base, "http://example.com");
    }

    /// endpoint/region on a scheme with no notion of them — silently pointing
    /// somewhere the config does not say — fail at startup, naming the field.
    #[test]
    fn endpoint_or_region_on_a_core_scheme_is_rejected() {
        for uri in ["https://example.com/prefix", "memory:///repo-a"] {
            let err = from_uri(
                uri,
                10,
                &StoreOptions {
                    endpoint: Some("https://example.invalid"),
                    ..Default::default()
                },
            )
            .err()
            .expect("endpoint on a core scheme must not be accepted");
            let msg = format!("{err:#}");
            assert!(msg.contains("endpoint") && msg.contains(uri), "{msg}");

            let err = from_uri(
                uri,
                10,
                &StoreOptions {
                    region: Some("auto"),
                    ..Default::default()
                },
            )
            .err()
            .expect("region on a core scheme must not be accepted");
            assert!(format!("{err:#}").contains("region"), "{err:#}");
        }
    }

    /// A cloud store's host behind `https://` is not an HTTP cache: core no
    /// longer holds that store's client, and building a plain HTTP store over
    /// it would quietly stop signing. Refused, pointing at the plugins.
    #[test]
    fn a_cloud_store_host_behind_https_is_refused() {
        // (uri, scheme, rewrite, endpoint)
        let cases: &[(&str, &str, Option<&str>, Option<&str>)] = &[
            (
                "https://some-bucket.s3.us-east-1.amazonaws.com/prefix",
                "s3",
                Some("s3://some-bucket/prefix"),
                None,
            ),
            (
                "https://my.dotted.bucket.s3-eu-west-1.amazonaws.com/a/b",
                "s3",
                Some("s3://my.dotted.bucket/a/b"),
                None,
            ),
            (
                "https://s3.eu-west-1.amazonaws.com/bucket/prefix/",
                "s3",
                Some("s3://bucket/prefix"),
                None,
            ),
            // Not a bucket host: nothing to rewrite onto, still refused.
            ("https://api.execute-api.amazonaws.com/p", "s3", None, None),
            (
                "https://acct.r2.cloudflarestorage.com/bucket/repo",
                "s3",
                Some("s3://bucket/repo"),
                Some("https://acct.r2.cloudflarestorage.com"),
            ),
            (
                "https://acct.blob.core.windows.net/container/repo",
                "az",
                Some("az://container@acct.blob.core.windows.net/repo"),
                None,
            ),
            (
                "https://acct.dfs.core.windows.net/fs",
                "az",
                Some("az://fs@acct.dfs.core.windows.net"),
                None,
            ),
            (
                "https://acct.dfs.fabric.microsoft.com/ws/repo",
                "az",
                Some("az://ws@acct.dfs.fabric.microsoft.com/repo"),
                None,
            ),
        ];
        for (uri, scheme, rewrite, endpoint) in cases {
            let err = from_uri(uri, 10, &StoreOptions::default())
                .err()
                .unwrap_or_else(|| panic!("{uri}: a cloud store's host is not core's"));
            let typed = err
                .downcast_ref::<CloudHostUri>()
                .unwrap_or_else(|| panic!("{uri}: typed: {err:#}"));
            assert_eq!(typed.scheme, *scheme, "{uri}");
            assert_eq!(typed.rewrite.as_deref(), *rewrite, "{uri}");
            assert_eq!(typed.endpoint.as_deref(), *endpoint, "{uri}");
            let msg = err.to_string();
            assert!(msg.contains("`plugins:`"), "{msg}");
            if let Some(rewrite) = rewrite {
                assert!(msg.contains(&format!("`{rewrite}`")), "{msg}");
            }
        }
    }

    /// GCS's own host is not one object_store recognizes behind `https://`,
    /// and it was a plain HTTP cache in N-1 too: still served, not refused.
    #[test]
    fn the_gcs_host_behind_https_stays_an_http_cache() {
        from_uri(
            "https://storage.googleapis.com/bucket/repo",
            10,
            &StoreOptions::default(),
        )
        .expect("an HTTP cache, as before");
    }

    #[test]
    fn http_scoped_env_reaches_the_built_store() {
        let plan = http_plan(
            "https://example.com/prefix",
            &StoreOptions::default(),
            &[
                ("PROXY_URL", "http://ambient.invalid:3128"),
                ("HEPH_HTTP_PROXY_URL", "http://scoped.invalid:3128"),
            ],
        );
        assert_eq!(
            setting(&plan, ClientConfigKey::ProxyUrl).as_deref(),
            Some("http://scoped.invalid:3128"),
            "the HEPH_HTTP_ proxy, over the ambient one"
        );
    }

    /// The process environment reaches a store with its non-UTF-8 pairs
    /// dropped, where `std::env::vars` would have panicked.
    #[cfg(unix)]
    #[test]
    fn a_non_utf8_variable_is_dropped_not_a_panic() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;
        let vars = [
            (
                OsString::from("HEPH_HTTP_PROXY_URL"),
                OsString::from("http://kept.invalid:3128"),
            ),
            (OsString::from_vec(b"BAD\xff".to_vec()), OsString::from("x")),
            (OsString::from("ALSO_BAD"), OsString::from_vec(vec![0xfe])),
        ];
        let kept: Vec<(String, String)> = utf8_env(vars).collect();
        assert_eq!(
            kept,
            [(
                "HEPH_HTTP_PROXY_URL".to_owned(),
                "http://kept.invalid:3128".to_owned()
            )]
        );
    }

    /// `HEPH_HTTP_` is heph's own namespace, so a name the client does not
    /// know is a typo, not an unrelated variable.
    #[test]
    fn an_unknown_scoped_setting_is_rejected_by_name() {
        let err = from_uri_with_env(
            "https://example.com/prefix",
            10,
            &StoreOptions::default(),
            env(&[("HEPH_HTTP_NOPE", "x")]),
        )
        .err()
        .expect("an unknown scoped setting must not be ignored");
        assert!(format!("{err:#}").contains("HEPH_HTTP_NOPE"), "{err:#}");
    }

    /// A shell variable can only spell `[A-Za-z0-9_]`, so every other character
    /// in a cache name has to flatten to `_` — otherwise a cache named
    /// `build-cache` would have a namespace nobody can set.
    #[test]
    fn cache_env_prefix_flattens_a_name_to_something_a_shell_can_spell() {
        assert_eq!(cache_env_prefix("r2"), "HEPH_CACHE_R2_");
        assert_eq!(cache_env_prefix("build-cache"), "HEPH_CACHE_BUILD_CACHE_");
        assert_eq!(cache_env_prefix("eu.west"), "HEPH_CACHE_EU_WEST_");
        assert_eq!(cache_env_prefix("Café"), "HEPH_CACHE_CAF__");
        assert_eq!(cache_env_prefix(""), "HEPH_CACHE__");
    }

    /// The per-cache namespace outranks the kind's, and a typo in it is caught
    /// the same way.
    #[test]
    fn a_cache_namespace_outranks_the_kind_and_rejects_a_typo() {
        let prefix = cache_env_prefix("corp");
        let opts = StoreOptions {
            cache_env_prefix: Some(&prefix),
            ..Default::default()
        };
        let plan = http_plan(
            "https://example.com/prefix",
            &opts,
            &[
                ("HEPH_HTTP_PROXY_URL", "http://kind.invalid:3128"),
                ("HEPH_CACHE_CORP_PROXY_URL", "http://cache.invalid:3128"),
            ],
        );
        assert_eq!(
            setting(&plan, ClientConfigKey::ProxyUrl).as_deref(),
            Some("http://cache.invalid:3128"),
            "the cache's own proxy"
        );

        let err = from_uri_with_env(
            "https://example.com/prefix",
            10,
            &opts,
            env(&[("HEPH_CACHE_CORP_PROXY_ULR", "typo")]),
        )
        .err()
        .expect("a typo in the cache namespace must not be ignored");
        assert!(
            format!("{err:#}").contains("HEPH_CACHE_CORP_PROXY_ULR"),
            "{err:#}"
        );
    }
}
