//! Remote cache backends as a plugin component (D16): a plugin registers the
//! URI schemes it serves, the material kinds it accepts, its environment
//! namespace and how it classifies an authentication failure. Core keeps the
//! cache's keys, manifests, codec and breaker; a backend only moves objects.
//!
//! Two levels:
//! - [`CacheBackendFactory`], one per plugin component: a static
//!   [`BackendDecl`] read once at load, and [`open`](CacheBackendFactory::open),
//!   which builds one [`CacheBackend`] per configured cache.
//! - [`CacheBackend`], one per cache: the object operations. A blob crosses as
//!   a path the host owns (`get_to_file`, `put_from_file`); a small object as
//!   bytes, in one call.
//!
//! A failure the cache should treat as refused credentials carries a
//! [`BackendFailure`] marker of kind [`FailureKind::Auth`]; anything else is
//! [`FailureKind::Other`]. An operation the host's credential made skip
//! arrives at the backend as a [`FailureKind::Skip`] failure of
//! [`BackendContext::material`], and goes back on the op's failure unchanged.
//! The kind is typed end to end, never inferred from an error's text.

pub mod https_host;
pub mod wire;

pub use https_host::{HostClaim, HostRewrite, HttpsHost};

use crate::credential::Material;
#[cfg(doc)]
use crate::credential::source::MaterialKindDecl;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// What a backend serves, reported once at load. Static: the same answer on
/// every call. A field one end does not send reads as its default, so a field
/// added in a patch release reaches neither end as a decode failure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct BackendDecl {
    /// The URI schemes it serves (`objstore`, `objstores`), without `://`.
    pub schemes: Vec<String>,
    /// The material kinds a cache credential may have, by their registered
    /// names ([`MaterialKindDecl::name`]), in order of preference.
    pub accepts: Vec<String>,
    /// The prefix of the environment variables it reads (`HEPH_OBJSTORE_`).
    pub env_namespace: String,
    /// Its label in telemetry and diagnostics (`objstore`).
    pub kind_label: String,
    /// The `https://` hosts its store answers on. The host refuses an
    /// `https://` cache on one of them, which a plain HTTP cache would reach
    /// unsigned, and names the URI on this backend's scheme instead.
    pub https_hosts: Vec<HttpsHost>,
}

impl BackendDecl {
    pub fn new(schemes: Vec<String>, kind_label: impl Into<String>) -> Self {
        Self {
            schemes,
            kind_label: kind_label.into(),
            ..Self::default()
        }
    }

    pub fn with_accepts(mut self, accepts: Vec<String>) -> Self {
        self.accepts = accepts;
        self
    }

    pub fn with_env_namespace(mut self, env_namespace: impl Into<String>) -> Self {
        self.env_namespace = env_namespace.into();
        self
    }

    pub fn with_https_hosts(mut self, https_hosts: Vec<HttpsHost>) -> Self {
        self.https_hosts = https_hosts;
        self
    }
}

/// One configured cache, as the host opens it. A missing field reads as its
/// default, as [`BackendDecl`]'s do.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct OpenRequest {
    /// The cache's URI, scheme included.
    pub uri: String,
    /// The most requests in flight at once.
    pub concurrency: usize,
    /// The cache's backend settings, by key, as `.hephconfig` wrote them
    /// (`caches.<name>.endpoint` is the option `endpoint`). Opaque to the
    /// host: the backend parses them, and refuses a key it does not take
    /// ([`OpenRequest::take_only_options`]).
    pub options: BTreeMap<String, String>,
    /// This cache's own environment namespace (`HEPH_CACHE_<NAME>_`).
    pub cache_env_prefix: String,
    /// The environment the backend reads, handed by the host: a plugin reads
    /// no process environment of its own. The host's whole environment, its
    /// non-UTF-8 pairs left out, so it may hold secrets of anything.
    pub env: Vec<(String, String)>,
    /// Whether the cache names a credential. When it does, the backend gets
    /// its material from the context and nowhere else. When it does not, the
    /// backend sends the cache's requests unsigned: it resolves no identity
    /// of its own from `env`, a file or an endpoint. The host's warning on a
    /// refused unsigned cache says to name a credential.
    pub credentialed: bool,
}

/// The URI's scheme, and names only: the URI and an endpoint among the
/// options may have a password in them, and `env` may hold a secret
/// (`HEPH_OBJSTORE_SECRET_KEY`).
impl std::fmt::Debug for OpenRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            uri: _,
            concurrency,
            options,
            cache_env_prefix,
            env,
            credentialed,
        } = self;
        f.debug_struct("OpenRequest")
            .field("scheme", &self.scheme())
            .field("concurrency", concurrency)
            .field("options", &options.keys().collect::<Vec<_>>())
            .field("cache_env_prefix", cache_env_prefix)
            .field("env", &env.iter().map(|(k, _)| k).collect::<Vec<_>>())
            .field("credentialed", credentialed)
            .finish()
    }
}

impl OpenRequest {
    pub fn new(uri: impl Into<String>, concurrency: usize) -> Self {
        Self {
            uri: uri.into(),
            concurrency,
            ..Self::default()
        }
    }

    /// The scheme of [`uri`](Self::uri), without `://`: what may be shown of
    /// it. Empty when it has none, and when what precedes the `://` cannot be
    /// one: in `user:password@host/?to=a://b` that is a login.
    pub fn scheme(&self) -> &str {
        self.uri
            .split_once("://")
            .map(|(scheme, _)| scheme)
            .filter(|scheme| {
                scheme
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
            })
            .unwrap_or_default()
    }

    /// The option `key`, when the cache sets it.
    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    /// Refuse an option outside `known`, naming it. Silently dropping one
    /// would leave a cache pointed somewhere else than its config says, with
    /// nothing in the output saying so.
    pub fn take_only_options(&self, known: &[&str]) -> anyhow::Result<()> {
        let Some(key) = self.options.keys().find(|k| !known.contains(&k.as_str())) else {
            return Ok(());
        };
        if known.is_empty() {
            anyhow::bail!(
                "`{key}` is not a setting of the backend that serves `{}://`: it takes none",
                self.scheme()
            )
        }
        anyhow::bail!(
            "`{key}` is not a setting of the backend that serves `{}://`: it takes `{}`",
            self.scheme(),
            known.join("`, `")
        )
    }
}

/// An opened cache.
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct Opened {
    pub backend: Arc<dyn CacheBackend>,
    /// The command that renews the credential this cache uses (`cloud login`),
    /// shown when it is refused. Only for a credential with a known way to
    /// renew it; a remedy that is a guess sends the user the wrong way.
    ///
    /// Read for a cache without a credential only: a credentialed cache's
    /// remedy is its credential's. No backend in this tree sets it.
    pub remedy: Option<String>,
}

impl Opened {
    pub fn new(backend: Arc<dyn CacheBackend>) -> Self {
        Self {
            backend,
            remedy: None,
        }
    }

    pub fn with_remedy(mut self, remedy: impl Into<String>) -> Self {
        self.remedy = Some(remedy.into());
        self
    }
}

impl std::fmt::Debug for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Opened")
            .field("remedy", &self.remedy)
            .finish_non_exhaustive()
    }
}

/// What a backend asks of the host.
#[async_trait::async_trait]
pub trait BackendContext: Send + Sync {
    /// The cache credential's current material, acquired or refreshed by the
    /// host. Asked again whenever the backend needs it: the host decides
    /// whether a cached answer is still good.
    async fn material(&self) -> anyhow::Result<Material>;
}

/// A backend kind: one per plugin component.
#[async_trait::async_trait]
pub trait CacheBackendFactory: Send + Sync {
    /// The local name it is exported under (`<plugin>.<name>`).
    fn name(&self) -> &str;

    fn declaration(&self) -> BackendDecl;

    /// One cache. `ctx` is the backend's for the cache's life: it may keep it.
    async fn open(&self, ctx: Arc<dyn BackendContext>, req: OpenRequest) -> anyhow::Result<Opened>;
}

/// One opened cache's objects.
#[async_trait::async_trait]
pub trait CacheBackend: Send + Sync {
    /// Write the object at `key` to `dest`, which the host owns: the bytes
    /// written, or `None` when there is no such object.
    ///
    /// `dest` is absolute, and the host has created it empty: open it, never
    /// create it, so a call the host abandoned cannot recreate a file the
    /// host already removed. Write bytes to it as they arrive, not all at the
    /// end: the host fails a transfer whose file stops growing for a minute.
    /// The count returned must be `dest`'s length, or the host refuses it.
    async fn get_to_file(&self, key: &str, dest: &Path) -> anyhow::Result<Option<u64>>;
    /// Store the file at `src` as the object at `key`.
    async fn put_from_file(&self, key: &str, src: &Path) -> anyhow::Result<()>;
    /// The whole object at `key`, or `None` when there is none. For small
    /// objects (manifests): the bytes cross in one call.
    async fn read_small(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>>;
    async fn write_small(&self, key: &str, bytes: &[u8]) -> anyhow::Result<()>;
    /// Whether an object exists, without fetching it.
    async fn exists(&self, key: &str) -> anyhow::Result<bool>;
    /// The final key segment of every object under `prefix`.
    async fn list_names(&self, prefix: &str) -> anyhow::Result<Vec<String>>;
}

/// How a backend failure counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum FailureKind {
    /// Anything that is not a refused credential.
    #[default]
    Other,
    /// The store refused the credential: the cache is turned off with the
    /// remedy, not retried.
    Auth,
    /// The host's credential made this operation skip (it lapsed, or is
    /// still being worked out): the host's own verdict, sent to the backend
    /// as the context's `material()` failure and carried back on the op's
    /// failure untouched. Says nothing about the cache, so it never counts
    /// against its breaker.
    Skip,
}

/// A backend failure typed with its [`FailureKind`]: a wrapper around the
/// backend's own error ([`source`](std::error::Error::source) is that error),
/// so it is a link of its own in any chain and survives any wrapping;
/// [`BackendFailure::kind_of`] finds it.
///
/// Its Display is a fixed short marker. A renderer that wants only the
/// backend's words skips the link by type (`downcast_ref::<BackendFailure>`),
/// never by its text.
#[derive(Debug)]
pub struct BackendFailure {
    kind: FailureKind,
    inner: anyhow::Error,
}

impl BackendFailure {
    pub fn new(kind: FailureKind, inner: anyhow::Error) -> Self {
        Self { kind, inner }
    }

    /// `err` typed as a refused credential ([`FailureKind::Auth`]).
    pub fn auth(err: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self::new(FailureKind::Auth, err))
    }

    /// `err` typed as an operation the host's credential skipped
    /// ([`FailureKind::Skip`]).
    pub fn skip(err: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self::new(FailureKind::Skip, err))
    }

    pub fn kind(&self) -> FailureKind {
        self.kind
    }

    /// The backend's own error, which this one wraps.
    pub fn inner(&self) -> &anyhow::Error {
        &self.inner
    }

    /// The kind `err` carries: [`FailureKind::Other`] unless a
    /// [`BackendFailure`] link says otherwise, at any depth.
    pub fn kind_of(err: &anyhow::Error) -> FailureKind {
        if let Some(f) = err.downcast_ref::<Self>() {
            return f.kind;
        }
        err.chain()
            .find_map(|e| e.downcast_ref::<Self>())
            .map_or(FailureKind::Other, |f| f.kind)
    }
}

impl std::fmt::Display for BackendFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self.kind {
            FailureKind::Auth => "authentication failed",
            FailureKind::Other => "cache backend failure",
            FailureKind::Skip => "skipped by its credential",
        })
    }
}

impl std::error::Error for BackendFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.inner.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;

    #[test]
    fn an_auth_marker_is_found_at_any_depth() {
        let err = Err::<(), _>(BackendFailure::auth(anyhow::anyhow!("403 Forbidden")))
            .context("reading the manifest")
            .unwrap_err();
        assert_eq!(BackendFailure::kind_of(&err), FailureKind::Auth);
        let root = BackendFailure::auth(anyhow::anyhow!("401"));
        assert_eq!(BackendFailure::kind_of(&root), FailureKind::Auth);
        // Further in than anyhow's own context walk reaches: under a foreign
        // error's `source`.
        #[derive(Debug)]
        struct Foreign(anyhow::Error);
        impl std::fmt::Display for Foreign {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("foreign")
            }
        }
        impl std::error::Error for Foreign {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(self.0.as_ref())
            }
        }
        let deep = anyhow::Error::new(Foreign(BackendFailure::auth(anyhow::anyhow!("401"))));
        assert_eq!(BackendFailure::kind_of(&deep), FailureKind::Auth);
        let plain = anyhow::anyhow!("authentication failed").context("x");
        assert_eq!(
            BackendFailure::kind_of(&plain),
            FailureKind::Other,
            "text is never the signal"
        );
    }

    #[test]
    fn the_wrapper_keeps_the_backend_error_as_its_source() {
        let err = BackendFailure::auth(anyhow::anyhow!("token expired").context("refreshing"))
            .context("open remote object k");
        let links: Vec<String> = err.chain().map(ToString::to_string).collect();
        assert_eq!(
            links,
            [
                "open remote object k",
                "authentication failed",
                "refreshing",
                "token expired"
            ]
        );
        let marker = err
            .chain()
            .find_map(|l| l.downcast_ref::<BackendFailure>())
            .expect("the marker is a typed link");
        assert_eq!(marker.kind(), FailureKind::Auth);
        assert_eq!(format!("{:#}", marker.inner()), "refreshing: token expired");
    }

    #[test]
    fn an_option_the_backend_does_not_take_is_refused_by_name() {
        let req = |keys: &[&str]| OpenRequest {
            uri: "blob://user:hunter2@b/p".to_owned(),
            options: keys
                .iter()
                .map(|k| ((*k).to_owned(), "v".to_owned()))
                .collect(),
            ..OpenRequest::default()
        };
        req(&[]).take_only_options(&[]).expect("none set");
        req(&["endpoint"])
            .take_only_options(&["endpoint", "region"])
            .expect("known");
        let err = req(&["endpoint", "zone"])
            .take_only_options(&["endpoint"])
            .expect_err("zone refused");
        let msg = err.to_string();
        assert!(msg.contains("`zone`") && msg.contains("`blob://`"), "{msg}");
        assert!(msg.contains("takes `endpoint`"), "{msg}");
        assert!(!msg.contains("hunter2"), "{msg}");
        let err = req(&["region"]).take_only_options(&[]).expect_err("none");
        assert!(err.to_string().contains("it takes none"), "{err}");
        assert!(!err.to_string().contains("hunter2"), "{err}");
        assert_eq!(req(&["endpoint"]).option("endpoint"), Some("v"));
    }

    #[test]
    fn an_open_request_debug_shows_the_scheme_and_names_only() {
        let secret = |text: &str| format!("{text}hunter2");
        let req = OpenRequest {
            uri: secret("blob://user:"),
            options: [("endpoint".to_owned(), secret("https://u:"))].into(),
            env: vec![("HEPH_OBJSTORE_SECRET".to_owned(), secret(""))],
            ..OpenRequest::default()
        };
        let shown = format!("{req:?}");
        for name in ["\"blob\"", "endpoint", "HEPH_OBJSTORE_SECRET"] {
            assert!(shown.contains(name), "{shown}");
        }
        assert!(!shown.contains("hunter2"), "{shown}");
        // One without a scheme, all of which could be the password.
        for uri in [secret(""), secret("user:") + "@host/?to=a://b"] {
            let req = OpenRequest {
                uri,
                ..OpenRequest::default()
            };
            assert_eq!(req.scheme(), "");
            assert!(!format!("{req:?}").contains("hunter2"));
        }
    }
}
