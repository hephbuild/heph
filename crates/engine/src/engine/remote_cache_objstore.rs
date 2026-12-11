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
use cache_objstore::{ObjStoreBackend, SchemeEnv, build_with_opts, retry_config};
use object_store::http::HttpBuilder;
use object_store::{
    ClientConfigKey, ObjectStore, ObjectStoreScheme, parse_url_opts, path::Path as ObjPath,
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
    from_uri_with_env(uri, max_concurrency, opts_override, std::env::vars())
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
            // The kit's transfer settings, and the scoped namespace over the
            // ambient environment ([`SchemeEnv::opts`]).
            let mut opts =
                SchemeEnv::split::<ClientConfigKey>(&opts_override.prefixes(HTTP_ENV_PREFIX), env)?
                    .opts(url.scheme());
            if opts_override.allow_http {
                opts.push(("allow_http".to_owned(), "true".to_owned()));
            }
            let base = &url[..url::Position::BeforePath];
            let builder = build_with_opts!(HttpBuilder, base, opts).with_retry(retry_config());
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
        _ => anyhow::bail!(
            "remote cache uri {uri} names a cloud object store's host, which heph's core \
             does not serve: write the cache with that store's own scheme and add the plugin \
             that provides it to `plugins:` in `.hephconfig`"
        ),
    };
    Ok(assemble(store, path, max_concurrency))
}

/// The kit's backend over `store`, with what this engine adds to it: read
/// bytes counted in the diag table.
fn assemble(
    store: Box<dyn ObjectStore>,
    prefix: ObjPath,
    max_concurrency: usize,
) -> ObjStoreBackend {
    ObjStoreBackend::new(store, prefix, None, max_concurrency).with_read_counter(Arc::new(
        |bytes| {
            crate::engine::diag::global()
                .add_bytes(crate::engine::diag::Op::RemoteCacheRead, bytes);
        },
    ))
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

    /// Wiring check via `Debug`, which prints the full `RetryConfig`. Only the
    /// expected-number substring is asserted on, never the whole string: the
    /// store carries the live process environment's settings.
    #[test]
    fn http_scheme_wires_retry_config_not_object_store_default() {
        let backend =
            from_uri("http://example.com/prefix", 10, &StoreOptions::default()).expect("backend");
        let debug = format!("{:?}", backend.store());
        let want = retry_config();
        assert!(
            debug.contains(&format!("max_retries: {}", want.max_retries)),
            "HTTP store missing retry_config()'s max_retries wiring"
        );
        assert!(
            !debug.contains("max_retries: 10"),
            "HTTP store still carries object_store's RetryConfig::default() (max_retries: 10)"
        );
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
        let err = from_uri(
            "https://some-bucket.s3.us-east-1.amazonaws.com/prefix",
            10,
            &StoreOptions::default(),
        )
        .err()
        .expect("a cloud store's host is not core's");
        assert!(format!("{err:#}").contains("`plugins:`"), "{err:#}");
    }

    #[test]
    fn http_scoped_env_reaches_the_built_store() {
        let backend = from_uri_with_env(
            "https://example.com/prefix",
            10,
            &StoreOptions::default(),
            env(&[
                ("PROXY_URL", "http://ambient.invalid:3128"),
                ("HEPH_HTTP_PROXY_URL", "http://scoped.invalid:3128"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("scoped.invalid:3128"),
            "the HEPH_HTTP_ proxy never reached the HTTP client"
        );
        assert!(!debug.contains("ambient.invalid"));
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
        let backend = from_uri_with_env(
            "https://example.com/prefix",
            10,
            &opts,
            env(&[
                ("HEPH_HTTP_PROXY_URL", "http://kind.invalid:3128"),
                ("HEPH_CACHE_CORP_PROXY_URL", "http://cache.invalid:3128"),
            ]),
        )
        .expect("backend");
        let debug = format!("{:?}", backend.store());
        assert!(
            debug.contains("cache.invalid:3128"),
            "the cache's own proxy"
        );
        assert!(!debug.contains("kind.invalid"));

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
