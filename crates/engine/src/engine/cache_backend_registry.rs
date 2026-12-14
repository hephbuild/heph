//! Remote cache backends the registered plugins provide, by URI scheme (D16).
//!
//! A plugin's [`CacheBackendFactory`] declares the schemes it serves; each
//! scheme belongs to exactly one plugin. Core keeps its own schemes
//! ([`CORE_SCHEMES`]) and refuses a plugin that claims one. The engine knows no
//! backend by name: a scheme no plugin declares is [`MissingCacheBackend`] at
//! startup (D23), whatever the scheme is.

use crate::engine::{RemoteCacheDef, RemoteCacheSet};
use anyhow::Context;
use hplugin::cache_backend::{BackendDecl, CacheBackendFactory};
use hplugin::credential::source::MaterialKindDecl;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The schemes core serves itself, with no plugin: a local directory, an
/// in-memory store and plain HTTP(S).
pub(crate) const CORE_SCHEMES: [&str; 4] = ["file", "memory", "http", "https"];

/// One registered backend component.
pub(crate) struct RegisteredBackend {
    /// The plugin it came from.
    pub(crate) plugin: String,
    /// `<plugin>` or `<plugin>.<local>`.
    pub(crate) component: String,
    pub(crate) factory: Arc<dyn CacheBackendFactory>,
    /// Read once, at registration.
    pub(crate) decl: BackendDecl,
}

impl std::fmt::Debug for RegisteredBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegisteredBackend")
            .field("component", &self.component)
            .field("decl", &self.decl)
            .finish_non_exhaustive()
    }
}

/// Every registered backend, by scheme.
#[derive(Debug, Default)]
pub(crate) struct BackendRegistry {
    by_scheme: HashMap<String, Arc<RegisteredBackend>>,
}

/// Two plugins declare the same cache scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DuplicateBackendScheme {
    pub scheme: String,
    /// The plugin that registered it first.
    pub registered: String,
    /// The plugin refused for it.
    pub refused: String,
}

impl std::fmt::Display for DuplicateBackendScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "plugins {:?} and {:?} both provide the remote cache scheme `{}://`; configure \
             only one of them",
            self.registered, self.refused, self.scheme
        )
    }
}

impl std::error::Error for DuplicateBackendScheme {}

/// A configured remote cache whose scheme no registered plugin provides (D23).
/// Raised when the engine starts, never at config parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCacheBackend {
    /// The cache's name in `caches:`.
    pub cache: String,
    /// The cache URI's scheme, without `://`.
    pub scheme: String,
}

impl std::fmt::Display for MissingCacheBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "remote cache `{cache}` uses the scheme `{scheme}://`, which no configured plugin \
             provides: add the plugin that provides `{scheme}://` to `plugins:` in \
             `.hephconfig` (its environment variables are read by that plugin once it is \
             configured), or remove the cache `{cache}` from `caches:` (`heph tool plugins` \
             lists what each configured plugin provides)",
            cache = self.cache,
            scheme = self.scheme,
        )
    }
}

impl std::error::Error for MissingCacheBackend {}

impl MissingCacheBackend {
    /// The short warning for a cache a lenient command leaves out: the
    /// remedy is the fatal message's, which the commands that need the
    /// cache print.
    pub(crate) fn skipped(&self) -> String {
        format!(
            "remote cache `{cache}` ({scheme}://) skipped: no configured plugin provides \
             {scheme}://",
            cache = self.cache,
            scheme = self.scheme,
        )
    }
}

/// What building the remote caches does with a [`MissingCacheBackend`]. The
/// command that builds the engine chooses (D23).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingBackend {
    /// Refuse to start: every command that builds, runs or fetches.
    Fail,
    /// Leave the cache out with a warning: commands that must work while a
    /// cache's plugin is missing (signing in, querying, the helpers).
    Skip,
}

/// A scheme is `[a-z][a-z0-9+.-]*`, lower case, without `://`.
fn valid_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
}

impl BackendRegistry {
    /// Name and check one plugin's backends without registering any: each
    /// becomes `<plugin>.<local>` via `resolve`, its declaration is read once,
    /// and a scheme core serves, one malformed, or one already taken (in this
    /// plugin or by another) is refused.
    pub(crate) fn prepare(
        &self,
        plugin: &str,
        backends: Vec<Arc<dyn CacheBackendFactory>>,
        resolve: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<Vec<RegisteredBackend>> {
        let mut out: Vec<RegisteredBackend> = Vec::with_capacity(backends.len());
        for factory in backends {
            let component = resolve(factory.name())?;
            if out.iter().any(|b| b.component == component) {
                anyhow::bail!("plugin {plugin:?} registers the cache backend `{component}` twice");
            }
            let decl = factory.declaration();
            if decl.schemes.is_empty() {
                anyhow::bail!("cache backend `{component}` declares no scheme");
            }
            for scheme in &decl.schemes {
                if !valid_scheme(scheme) {
                    anyhow::bail!(
                        "cache backend `{component}` declares the scheme {scheme:?}; a scheme is \
                         lower case, without `://`"
                    );
                }
                if CORE_SCHEMES.contains(&scheme.as_str()) {
                    anyhow::bail!(
                        "cache backend `{component}` declares the scheme `{scheme}://`, which \
                         heph serves itself"
                    );
                }
                let taken = out
                    .iter()
                    .find(|b| b.decl.schemes.contains(scheme))
                    .map(|b| b.plugin.as_str())
                    .or_else(|| self.by_scheme.get(scheme).map(|b| b.plugin.as_str()));
                if let Some(registered) = taken {
                    return Err(anyhow::Error::new(DuplicateBackendScheme {
                        scheme: scheme.clone(),
                        registered: registered.to_owned(),
                        refused: plugin.to_owned(),
                    }))
                    .with_context(|| format!("registering the cache backend `{component}`"));
                }
            }
            out.push(RegisteredBackend {
                plugin: plugin.to_owned(),
                component,
                factory,
                decl,
            });
        }
        Ok(out)
    }

    /// Register what [`prepare`](Self::prepare) returned.
    pub(crate) fn insert(&mut self, prepared: Vec<RegisteredBackend>) {
        for b in prepared {
            let b = Arc::new(b);
            for scheme in &b.decl.schemes {
                self.by_scheme.insert(scheme.clone(), Arc::clone(&b));
            }
        }
    }

    /// The backend that serves `scheme` (lower case).
    pub(crate) fn get(&self, scheme: &str) -> Option<&Arc<RegisteredBackend>> {
        self.by_scheme.get(scheme)
    }
}

/// The engine's remote caches, built once every plugin has registered: a
/// cache's backend may come from any of them, so the set cannot be built in
/// `Engine::new`.
///
/// The command that builds the engine finishes it with
/// [`finish`](Self::finish), choosing what a missing backend does. A slot
/// nobody finished is built on first use, leaving a cache with no backend out
/// with a warning: an embedder that never finishes still gets every cache it
/// can serve.
pub(crate) struct RemoteCacheSlot {
    set: OnceLock<Arc<RemoteCacheSet>>,
    /// Held while the set is built, so two first uses build it once: a
    /// build logs each cache it leaves out.
    building: parking_lot::Mutex<()>,
    defs: Vec<RemoteCacheDef>,
    home: PathBuf,
    allow_http: bool,
    pub(crate) backends: BackendRegistry,
    /// Every registered material kind, which a cache's credential is
    /// checked against (I14). Kept in step with the presenters' as plugins
    /// register.
    pub(crate) kinds: Vec<MaterialKindDecl>,
}

impl RemoteCacheSlot {
    /// Unbuilt: `defs` wait for the plugins.
    pub(crate) fn pending(defs: Vec<RemoteCacheDef>, home: PathBuf, allow_http: bool) -> Self {
        Self {
            set: OnceLock::new(),
            building: parking_lot::Mutex::new(()),
            defs,
            home,
            allow_http,
            backends: BackendRegistry::default(),
            kinds: Vec::new(),
        }
    }

    /// Build the set over the registered backends, once: concurrent calls
    /// wait for one build. A later call returns the first's set, except that
    /// [`MissingBackend::Fail`] still refuses a cache no backend serves, even
    /// when a lenient build (a first use) already left it out.
    pub(crate) fn finish(&self, missing: MissingBackend) -> anyhow::Result<&Arc<RemoteCacheSet>> {
        if missing == MissingBackend::Fail
            && let Some(err) = self.first_missing()
        {
            return Err(anyhow::Error::new(err).context("configure remote caches"));
        }
        if let Some(set) = self.set.get() {
            return Ok(set);
        }
        let _building = self.building.lock();
        if let Some(set) = self.set.get() {
            return Ok(set);
        }
        let built = RemoteCacheSet::build(
            &self.defs,
            self.home.clone(),
            self.allow_http,
            &self.backends,
            &self.kinds,
            missing,
        )
        .context("configure remote caches")?;
        Ok(self.set.get_or_init(|| built))
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.set.get().is_some()
    }

    /// The first configured cache whose scheme no registered backend
    /// serves, as the build would find it.
    fn first_missing(&self) -> Option<MissingCacheBackend> {
        self.defs.iter().find_map(|def| {
            def.plugin_scheme()
                .filter(|s| self.backends.get(s).is_none())
                .map(|scheme| MissingCacheBackend {
                    cache: def.name.clone(),
                    scheme,
                })
        })
    }

    /// Each configured cache's backend kind, for telemetry: the registered
    /// backend's `kind_label`, else core's own (`http`, `file`, `memory`,
    /// `other`). Schemes only, never a URI.
    pub(crate) fn kind_labels(&self) -> Vec<String> {
        self.defs
            .iter()
            .map(|def| match self.backends.get(&def.scheme()) {
                Some(registered) => registered.decl.kind_label.clone(),
                None => def.backend_kind().to_owned(),
            })
            .collect()
    }
}

impl std::ops::Deref for RemoteCacheSlot {
    type Target = Arc<RemoteCacheSet>;

    fn deref(&self) -> &Arc<RemoteCacheSet> {
        if let Some(set) = self.set.get() {
            return set;
        }
        match self.finish(MissingBackend::Skip) {
            Ok(set) => set,
            Err(e) => {
                // Only a config `finish` would have refused at startup reaches
                // here (a bad URI, two caches sharing a namespace): the command
                // runs with no remote cache rather than failing mid-build.
                tracing::error!("remote caches left out: {e:#}");
                self.set
                    .get_or_init(|| RemoteCacheSet::none(self.home.clone()))
            }
        }
    }
}

impl From<Arc<RemoteCacheSet>> for RemoteCacheSlot {
    /// Already built: a test's own set.
    fn from(set: Arc<RemoteCacheSet>) -> Self {
        Self {
            set: OnceLock::from(set),
            building: parking_lot::Mutex::new(()),
            defs: Vec::new(),
            home: PathBuf::new(),
            allow_http: false,
            backends: BackendRegistry::default(),
            kinds: Vec::new(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use hplugin::cache_backend::{BackendContext, OpenRequest, Opened};

    /// A factory that declares `schemes`, accepting `accepts`, and opens
    /// nothing.
    pub(crate) struct DeclOnly {
        pub(crate) name: &'static str,
        pub(crate) schemes: Vec<String>,
        pub(crate) accepts: Vec<String>,
    }

    #[async_trait::async_trait]
    impl CacheBackendFactory for DeclOnly {
        fn name(&self) -> &str {
            self.name
        }
        fn declaration(&self) -> BackendDecl {
            BackendDecl {
                schemes: self.schemes.clone(),
                accepts: self.accepts.clone(),
                ..Default::default()
            }
        }
        async fn open(&self, _: Arc<dyn BackendContext>, _: OpenRequest) -> anyhow::Result<Opened> {
            anyhow::bail!("not openable")
        }
    }

    fn decl(name: &'static str, schemes: &[&str]) -> Arc<dyn CacheBackendFactory> {
        Arc::new(DeclOnly {
            name,
            schemes: schemes.iter().map(|s| (*s).to_owned()).collect(),
            accepts: Vec::new(),
        })
    }

    fn named(plugin: &str) -> impl Fn(&str) -> anyhow::Result<String> + '_ {
        move |local| Ok(format!("{plugin}.{local}"))
    }

    #[test]
    fn a_scheme_two_plugins_declare_is_refused_naming_both() {
        let mut reg = BackendRegistry::default();
        let first = reg
            .prepare("alpha", vec![decl("store", &["blob"])], named("alpha"))
            .expect("first");
        reg.insert(first);
        let err = reg
            .prepare(
                "beta",
                vec![decl("store", &["other", "blob"])],
                named("beta"),
            )
            .expect_err("duplicate");
        let dup = err
            .downcast_ref::<DuplicateBackendScheme>()
            .expect("typed duplicate");
        assert_eq!(
            dup,
            &DuplicateBackendScheme {
                scheme: "blob".into(),
                registered: "alpha".into(),
                refused: "beta".into(),
            }
        );
        let msg = format!("{err:#}");
        assert!(
            msg.contains("\"alpha\"") && msg.contains("\"beta\""),
            "{msg}"
        );
        // Nothing of the refused plugin was registered.
        assert!(reg.get("other").is_none());
    }

    #[test]
    fn a_scheme_declared_twice_by_one_plugin_is_refused() {
        let reg = BackendRegistry::default();
        let err = reg
            .prepare(
                "alpha",
                vec![decl("one", &["blob"]), decl("two", &["blob"])],
                named("alpha"),
            )
            .expect_err("duplicate");
        assert!(
            err.downcast_ref::<DuplicateBackendScheme>().is_some(),
            "{err:#}"
        );
    }

    #[test]
    fn a_core_or_malformed_scheme_is_refused() {
        let reg = BackendRegistry::default();
        for bad in [&["file"][..], &["https"], &["S3"], &["s3://"], &[]] {
            assert!(
                reg.prepare("alpha", vec![decl("store", bad)], named("alpha"))
                    .is_err(),
                "{bad:?} accepted"
            );
        }
    }

    #[test]
    fn a_missing_backend_names_the_scheme_and_the_plugins_entry() {
        let e = MissingCacheBackend {
            cache: "ci".into(),
            scheme: "blob".into(),
        };
        let msg = e.to_string();
        assert!(msg.contains("`blob://`"), "{msg}");
        assert!(
            msg.contains("`plugins:`") && msg.contains(".hephconfig"),
            "{msg}"
        );
        assert!(msg.contains("remove the cache `ci`"), "{msg}");
        assert!(
            msg.ends_with("(`heph tool plugins` lists what each configured plugin provides)"),
            "{msg}"
        );
        assert_eq!(
            e.skipped(),
            "remote cache `ci` (blob://) skipped: no configured plugin provides blob://"
        );
    }

    /// A strict finish after a lenient build (a first use left the cache
    /// out) still refuses the cache no backend serves: it never returns the
    /// lenient set as if the config were whole.
    #[test]
    fn a_strict_finish_after_a_lenient_build_still_refuses_a_missing_backend() {
        let dir = tempfile::tempdir().expect("tempdir");
        let slot = RemoteCacheSlot::pending(
            vec![RemoteCacheDef {
                name: "ci".into(),
                uri: "blob://bucket/repo".into(),
                read: true,
                write: true,
                concurrency: hconfig::DEFAULT_CACHE_CONCURRENCY,
                endpoint: None,
                region: None,
                credential: None,
            }],
            dir.path().to_path_buf(),
            false,
        );
        let lenient: &Arc<RemoteCacheSet> = &slot;
        assert!(lenient.is_empty(), "the first use left the cache out");
        let err = slot
            .finish(MissingBackend::Fail)
            .err()
            .expect("a strict finish refuses the missing backend");
        assert_eq!(
            err.downcast_ref::<MissingCacheBackend>(),
            Some(&MissingCacheBackend {
                cache: "ci".into(),
                scheme: "blob".into(),
            }),
            "{err:#}"
        );
        assert!(slot.finish(MissingBackend::Skip).is_ok());
    }
}
