//! Builds the `cache-objstore` kit's [`ObjStoreBackend`] for a cache URI on
//! one of core's own schemes: `http(s)://`, `memory://`, `file://`. A plugin
//! backend serves every other scheme, and core holds no code for a cloud store.
//!
//! `http(s)://` goes through object_store's HTTP builder, so it carries
//! [`retry_config()`] directly. `file` and `memory` go through
//! `object_store::parse_url_opts`, which dispatches on the scheme. The HTTP
//! client's settings are read from the process environment. When heph's own
//! `HEPH_CACHE_<NAME>_*` / `HEPH_HTTP_*` namespace holds any, they are read from
//! that alone (see [`SchemeEnv`]).
//!
//! The kit owns the transfers, their stall bounds and the typed error of a
//! refused credential (see `cache_objstore`).

use crate::engine::cache_backend_registry::CORE_SCHEMES;
use crate::engine::cache_credential::CacheCredentialCell;
use crate::engine::remote_cache_credential::CellHttpConnector;
use anyhow::Context;
use cache_objstore::{ObjStoreBackend, SchemeEnv, retry_config};
use hconfig::shown_cache_uri;
use hcore::redact::strip_secrets;
use object_store::http::HttpBuilder;
use object_store::path::Path as ObjPath;
use object_store::{ClientConfigKey, ClientOptions, ObjectStore, RetryConfig, parse_url_opts};
use std::sync::Arc;
use url::Url;

/// Env-var prefix that scopes an `http(s)://` cache's client settings to heph.
///
/// The prefix is needed because heph shares the ambient environment with every
/// other tool on the machine, and with the targets that it builds. The suffix is
/// the client's own setting name (`HEPH_HTTP_PROXY_URL` for `PROXY_URL`). A
/// plugin backend reads a namespace of its own, which it declares.
///
/// Two caches of one kind can need different settings. So each cache also has a
/// namespace of its own, [`cache_env_prefix`], which outranks this one.
const HTTP_ENV_PREFIX: &str = "HEPH_HTTP_";
/// Namespace under which each individual cache gets its own prefix.
const CACHE_ENV_PREFIX: &str = "HEPH_CACHE_";

/// The env-var prefix of one named cache's settings: `HEPH_CACHE_<NAME>_`.
/// `<NAME>` is the cache's own name from `caches:`, uppercased, with every
/// character outside `[A-Za-z0-9]` replaced by `_`. A shell variable cannot
/// spell the other characters, so without this nobody could set a variable for
/// a cache named `build-cache`.
///
/// With it, two caches of the same kind can hold different credentials:
/// `caches: { edge: …, corp: … }` reads `HEPH_CACHE_EDGE_ACCESS_KEY_ID` and
/// `HEPH_CACHE_CORP_ACCESS_KEY_ID`. No config field selects the prefix, because
/// the name in `caches:` already identifies the cache. A plugin backend gets the
/// prefix in its `OpenRequest`.
///
/// Two names can give one prefix (`a-b` and `a_b`). So
/// [`RemoteCacheSet::new`](crate::engine::RemoteCacheSet::new) rejects a config
/// whose caches share a prefix. Otherwise one cache would silently use the
/// settings of the other.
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
    /// `caches.<name>.region`: the same rule as `endpoint`.
    pub region: Option<&'a str>,
    /// This cache's own env-var namespace, `HEPH_CACHE_<NAME>_`.
    /// [`cache_env_prefix`] builds it, and [`SchemeEnv`] ranks it above the
    /// per-kind namespace and the ambient environment.
    pub cache_env_prefix: Option<&'a str>,
    /// The cache's credential (`caches.<name>.credential`). When set, it is the
    /// only identity the store signs with. An `http(s)` store sets
    /// `Authorization` from it on every request, and no `HEPH_*` or ambient
    /// variable supplies a credential.
    pub credential: Option<&'a Arc<CacheCredentialCell>>,
    /// Lift object_store's plaintext-HTTP block on an `http://` cache, as
    /// `HEPH_HTTP_ALLOW_HTTP=true` does. Only an engine built for tests sets
    /// it, so a test's local server needs no process-wide variable.
    pub allow_http: bool,
}

impl StoreOptions<'_> {
    /// Reject `endpoint` and `region` on a store that takes neither. If they were
    /// silently dropped, a cache would point at the wrong host and no output
    /// would say so. The error at startup names the field and the URI. `uri` is
    /// the cache's URI in the form an error may quote.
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
    /// then every cache of this kind. [`SchemeEnv`] says what the order does.
    fn prefixes<'p>(&'p self, scheme_prefix: &'p str) -> Vec<&'p str> {
        self.cache_env_prefix
            .into_iter()
            .chain(std::iter::once(scheme_prefix))
            .collect()
    }
}

/// Build a backend from a cache URI. This only constructs the client: it uses no
/// network and does not validate credentials. The first real request reports an
/// auth error.
///
/// `max_concurrency` limits the requests in flight to this store, through the
/// request bound of [`ObjStoreBackend::new`]. Without it, a wide build could open
/// thousands of connections at once.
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

/// The pairs of `vars` that are UTF-8. The others are dropped: no setting that a
/// store reads needs one, and `std::env::vars` would panic on one.
pub(crate) fn utf8_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> impl Iterator<Item = (String, String)> {
    vars.into_iter()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
}

/// [`from_uri`] with the environment passed in. So a test of the namespace rules
/// of [`SchemeEnv`] does not change the process environment, which other tests
/// read at the same time.
pub(super) fn from_uri_with_env(
    uri: &str,
    max_concurrency: usize,
    opts_override: &StoreOptions<'_>,
    env: impl IntoIterator<Item = (String, String)>,
) -> anyhow::Result<ObjStoreBackend> {
    // The URI may hold a password, so no error quotes the whole of it. The
    // client library quotes the URL it is given in its own errors, and in those
    // of each request. So it gets a URL without the user part and the query.
    // Nothing is lost: it reads no query, and sends no user part as a login.
    let mut url = Url::parse(uri)
        .context("parse the remote cache's uri (not shown: it may hold a password)")?;
    let shown = shown_cache_uri(uri);
    strip_secrets(&mut url);
    opts_override.reject_endpoint(&shown)?;
    // Without a host, what precedes the first `:` may be a user, not a scheme.
    anyhow::ensure!(
        url.has_host() || matches!(url.scheme(), "file" | "memory"),
        "the remote cache's uri has no host: write it as `<scheme>://<host>/<path>`"
    );
    anyhow::ensure!(
        CORE_SCHEMES.contains(&url.scheme()),
        "remote cache uri {shown} uses a scheme a plugin serves; add the plugin that provides \
         it to `plugins:` in `.hephconfig`"
    );
    let path = ObjPath::from_url_path(url.path()).map_err(|_quotes_the_path| {
        anyhow::anyhow!(
            "the path of remote cache uri {shown} is no object prefix: a part of it is empty, \
             `.` or `..`, or has a character that an object's name cannot have"
        )
    })?;
    // Dispatch on the URI's own scheme, not on `ObjectStoreScheme::parse`, which
    // also classifies a cloud store's host behind `https://`. The backend that
    // claims such a host decides whether it is a plain HTTP cache, and the
    // registry refuses it before this is called. A host no backend claims is
    // plain HTTP.
    let (store, path): (Box<dyn ObjectStore>, ObjPath) = match url.scheme() {
        "http" | "https" => {
            let HttpPlan {
                base,
                client,
                retry,
            } = HttpPlan::of(&url, opts_override, env)?;
            let builder = HttpBuilder::new()
                .with_url(base)
                .with_client_options(client)
                .with_retry(retry);
            // object_store's HTTP store signs nothing. So with a credential,
            // the client sets `Authorization` on each request.
            let builder = match opts_override.credential {
                Some(cell) => builder.with_http_connector(CellHttpConnector {
                    inner: object_store::client::ReqwestConnector::default(),
                    cell: Arc::clone(cell),
                }),
                None => builder,
            };
            let store = builder
                .build()
                .with_context(|| format!("build HTTP store for {shown}"))?;
            (Box::new(store), path)
        }
        // `file` and `memory` have no network client, no retries and no
        // credentials, so they have no `HEPH_*` namespace either.
        scheme => {
            anyhow::ensure!(
                !url.has_host(),
                "remote cache uri {shown} names a host, and a {scheme} cache has none: write \
                 it as `{scheme}:///<path>`"
            );
            parse_url_opts(&url, env)
                .with_context(|| format!("open remote cache store for {shown}"))?
        }
    };
    // The host counts the bytes read for every backend (`watch_growth`), so this
    // one does not count them.
    Ok(ObjStoreBackend::new(store, path, max_concurrency))
}

/// What an `http(s)://` cache's store is built from. It is a type so that a test
/// can read what reaches the builder.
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
        // Order is precedence: a later key overwrites an earlier one. A scoped
        // key the client does not know was already refused, so one found here
        // comes from the ambient environment and is ignored.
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

    /// Nothing marked `SECRET` is in `e`, however it is written.
    #[track_caller]
    fn tells_no_secret(e: &anyhow::Error, says: &str) {
        for text in [format!("{e:#}"), format!("{e:?}")] {
            assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
            assert!(text.contains(says), "no `{says}`: {text}");
        }
    }

    /// A cache's URI may hold a password: an error says its scheme, host,
    /// port and path, and nothing else of it.
    #[test]
    fn no_error_of_an_open_holds_the_uris_user_password_or_query() {
        let endpoint = StoreOptions {
            endpoint: Some("https://SECRETu:SECRETp@e.example"),
            ..Default::default()
        };
        let none = StoreOptions::default();
        for (uri, opts, says) in [
            // Not a URI: no part of it is known to be the host.
            ("https://SECRETu:SECRETp@h:port/p?k=SECRETq", none, "port"),
            ("https://SECRETu:SECRETp@", none, "empty host"),
            ("//SECRETu:SECRETp@h/p", none, "relative URL"),
            ("file://SECRETu:SECRETp@h/p?k=SECRETq", none, "invalid"),
            // No scheme core serves.
            ("SECRETu:SECRETp@h/p?k=SECRETq", none, "no host"),
            ("SECRETu:/SECRETp@h/p?k=SECRETq", none, "no host"),
            ("st://SECRETu:SECRETp@h/p?k=SECRETq", none, "st://h/p "),
            // A path that is no object prefix.
            (
                "https://SECRETu:SECRETp@h:8443/a//b?k=SECRETq#SECRETf",
                none,
                "https://h:8443/a//b ",
            ),
            // A password that starts with a slash is read as the path.
            ("https://id:/SECRET//p@h/p", none, "https://id "),
            ("memory://id:/SECRET//p@h/p", none, "memory://id "),
            // The client library's own.
            (
                "memory://SECRETu:SECRETp@h/p?k=SECRETq",
                none,
                "memory://h/p ",
            ),
            ("file://h/a/p?k=SECRETq", none, "file://h/a/p "),
            (
                "https://SECRETu:SECRETp@h/p?k=SECRETq",
                endpoint,
                "https://h/p ",
            ),
            ("file:///a/p?k=SECRETq", endpoint, "file:///a/p "),
        ] {
            let e = from_uri_with_env(uri, 10, &opts, env(&[]))
                .err()
                .unwrap_or_else(|| panic!("{uri}: opened"));
            tells_no_secret(&e, says);
        }
    }

    /// The same rule once the cache is open. The client library quotes each
    /// request's URL in its errors, so the store must not hold the user part,
    /// the password or the query. The client sends no login for the user part.
    #[tokio::test]
    async fn no_error_of_a_request_holds_the_uris_user_password_or_query() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let heads = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let seen = Arc::clone(&heads);
        let server = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let (mut head, mut buf) = (Vec::new(), [0u8; 1024]);
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => head.extend_from_slice(&buf[..n]),
                    }
                }
                seen.lock()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let refusal = "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\n\
                               connection: close\r\n\r\n";
                drop(sock.write_all(refusal.as_bytes()).await);
            }
        });

        let uri = format!("http://SECRETu:SECRETp@{addr}/prefix?key=SECRETq#SECRETf");
        let opts = StoreOptions {
            allow_http: true,
            ..Default::default()
        };
        let backend = from_uri_with_env(&uri, 10, &opts, env(&[])).expect("open");
        assert_eq!(backend.prefix().as_ref(), "prefix");
        let store = format!("{:?}", backend.store());
        let holds = store.contains("SECRET") || !store.contains("127.0.0.1");
        let at = format!("http://{addr}/prefix");
        let read = backend.read_small("k").await.expect_err("403");
        let write = backend.write_small("k", b"v").await.expect_err("403");
        let head = backend.exists("k").await.expect_err("403");
        let list = backend.list_names("k").await.expect_err("403");
        server.abort();
        for head in heads.lock().iter() {
            let head = head.to_ascii_lowercase();
            assert!(!head.contains("authorization"), "{head}");
            assert!(!head.contains("secret"), "{head}");
        }
        for e in [read, write, head, list] {
            tells_no_secret(&e, &at);
        }
        assert!(!holds, "the store's debug output");
    }

    /// `endpoint` or `region` on a scheme that takes neither fails at startup,
    /// and the error names the field. Otherwise the cache would silently point
    /// somewhere the config does not say.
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

    /// Core classifies no host. The backend that claims a cloud store's host
    /// decides whether it is refused behind `https://`, and the registry asks it
    /// before this is called. Here, any host is plain HTTP.
    #[test]
    fn a_host_no_backend_claims_is_plain_http() {
        for uri in [
            "https://some-bucket.s3.us-east-1.amazonaws.com/prefix",
            "https://acct.blob.core.windows.net/container/repo",
        ] {
            from_uri(uri, 10, &StoreOptions::default())
                .unwrap_or_else(|e| panic!("{uri}: an HTTP cache: {e:#}"));
        }
    }

    /// For a scheme core does not serve, the error says that a plugin serves it.
    #[test]
    fn a_plugin_scheme_points_at_the_plugins() {
        let err = from_uri("blob://bucket/repo", 10, &StoreOptions::default())
            .err()
            .expect("not a core scheme");
        assert!(format!("{err:#}").contains("`plugins:`"), "{err:#}");
    }

    /// An error names an address that does not open without its password or
    /// query. It does not name an address that does not parse: with a `#` in the
    /// password, nothing tells where the password ends.
    #[test]
    fn a_refused_address_hides_its_secrets() {
        for (uri, region, says) in [
            ("blob://user:s3cr3t@bucket/repo?sig=s3cr3t", None, "/repo"),
            (
                "https://user:s3cr3t@h.example/repo",
                Some("eu-west-3"),
                "/repo",
            ),
            ("https://user:s3cr3t@h.example:bad/repo", None, "not shown"),
            ("https://user:s3cr3t#x@h.example/repo", None, "not shown"),
        ] {
            let opts = StoreOptions {
                region,
                ..StoreOptions::default()
            };
            let err = from_uri(uri, 10, &opts).err().expect("refused");
            let text = format!("{err:#}");
            assert!(!text.contains("s3cr3t"), "{text}");
            assert!(text.contains(says), "{text}");
        }
    }

    /// Older hephs serve a cloud store's own host behind `https://` as a plain
    /// HTTP cache when object_store does not recognize it. So a config may use
    /// one, and it is served, not refused.
    #[test]
    fn an_unrecognized_cloud_store_host_behind_https_stays_an_http_cache() {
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

    /// The process environment reaches a store without its non-UTF-8 pairs.
    /// `std::env::vars` would panic on them.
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

    /// The name of a shell variable only holds `[A-Za-z0-9_]`, so every other
    /// character of a cache name becomes `_`. Otherwise nobody could set a
    /// variable for a cache named `build-cache`.
    #[test]
    fn cache_env_prefix_flattens_a_name_to_something_a_shell_can_spell() {
        assert_eq!(cache_env_prefix("eu2"), "HEPH_CACHE_EU2_");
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
