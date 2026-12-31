//! Remote cache backends the registered plugins provide, by URI scheme.
//!
//! A plugin's [`CacheBackendFactory`] declares the schemes it serves; each
//! scheme belongs to exactly one plugin. Core keeps its own schemes
//! ([`CORE_SCHEMES`]) and refuses a plugin that claims one. The engine knows no
//! backend by name: a scheme no plugin declares is [`MissingCacheBackend`] at
//! startup, whatever the scheme is.
//!
//! A backend also declares the `https://` hosts its store answers on;
//! an `https://` cache on one of them is refused as [`CloudHostUri`], with
//! the URI the backend writes it as. The engine knows no such host itself:
//! with the plugin absent, the URI is a plain HTTP cache.

use crate::engine::plugin_claims::{Claimant, Origin, ReservedClaim};
use crate::engine::remote_cache::BACKEND_OPTION_KEYS;
use crate::engine::{RemoteCacheDef, RemoteCacheSet, UnsignedWriteCache};
use anyhow::Context;
use hplugin::cache_backend::{BackendDecl, CacheBackendFactory, https_host};
use hplugin::credential::source::MaterialKindDecl;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

/// The schemes core serves itself, with no plugin: a local directory, an
/// in-memory store and plain HTTP(S). Not to be added to: a plugin that is built
/// already may serve any other scheme. A later one of heph's begins with `heph`,
/// or is a builtin plugin's, which gives way to a loaded plugin's.
pub(crate) const CORE_SCHEMES: [&str; 4] = ["file", "memory", "http", "https"];

/// One registered backend component.
pub(crate) struct RegisteredBackend {
    /// The plugin it came from.
    pub(crate) plugin: String,
    pub(crate) origin: Origin,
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
#[derive(Debug, Default, Clone)]
pub(crate) struct CacheBackendRegistry {
    by_scheme: HashMap<String, Arc<RegisteredBackend>>,
    /// The backends that claim an `https://` host, for [`Self::claim_https`].
    claiming: Vec<Arc<RegisteredBackend>>,
    /// Of each plugin that is loaded without its backends, why. Which schemes
    /// they would have nobody knows.
    left_out: Vec<String>,
}

/// Where the docs map each cache scheme to the plugin that serves it; the
/// scheme errors below end with it.
const WHO_SERVES_A_SCHEME: &str = "\"Who serves a cache's scheme\" in docs/CREDENTIALS.md";

/// A cache URI on `https://` whose host a registered backend claims
/// ([`BackendDecl::https_hosts`]): read as a plain HTTP cache it would reach
/// that backend's store unsigned, so it is refused, with the URI the backend
/// writes it as. Typed so a caller can tell it from a URI that does not
/// parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CloudHostUri {
    /// The cache URI as an error may quote it
    /// ([`shown_cache_uri`](hconfig::shown_cache_uri)).
    pub uri: String,
    /// The backend component that claims the host (`<plugin>.<local>`).
    pub component: String,
    /// The backend's scheme the URI belongs on, without `://`.
    pub scheme: String,
    /// The cache URI on [`scheme`](Self::scheme), when the URI says enough
    /// to write it.
    pub rewrite: Option<String>,
    /// The cache options the rewrite needs, as `.hephconfig` keys.
    pub options: BTreeMap<String, String>,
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
        for (i, (key, value)) in self.options.iter().enumerate() {
            let sep = if i == 0 { " with" } else { "," };
            write!(f, "{sep} `{key}: {value}`")?;
        }
        write!(
            f,
            ", which the cache backend `{}` serves (`heph tool plugin list` lists the schemes each \
             configured plugin serves; see {WHO_SERVES_A_SCHEME})",
            self.component
        )
    }
}

impl std::error::Error for CloudHostUri {}

/// Whether `suffix` is a host suffix a backend may claim: lower-case labels
/// of `[a-z0-9-]`, dot-separated, none empty.
fn valid_host_suffix(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix.split('.').all(|label| {
            !label.is_empty()
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
}

/// Refuse a backend's malformed `https_hosts`, or a suffix another backend
/// (in `others`) already claims.
fn check_https_hosts<'a>(
    component: &str,
    decl: &BackendDecl,
    others: impl Iterator<Item = &'a RegisteredBackend> + Clone,
) -> anyhow::Result<()> {
    for (i, claimed) in decl.https_hosts.iter().enumerate() {
        let suffix = &claimed.suffix;
        if !valid_host_suffix(suffix) {
            anyhow::bail!(
                "cache backend `{component}` claims the https host suffix {suffix:?}; a suffix \
                 is lower-case host labels"
            );
        }
        if decl.https_hosts.iter().take(i).any(|h| h.suffix == *suffix) {
            anyhow::bail!("cache backend `{component}` claims the https host `{suffix}` twice");
        }
        if let Some(other) = others
            .clone()
            .find(|b| b.decl.https_hosts.iter().any(|h| h.suffix == *suffix))
        {
            anyhow::bail!(
                "cache backends `{}` and `{component}` both claim the https host `{suffix}`; \
                 configure only one of their plugins",
                other.component
            );
        }
        if claimed.rewrites.is_empty() {
            anyhow::bail!(
                "cache backend `{component}` claims the https host `{suffix}` with no rewrite, \
                 so it claims no host under it; a rewrite's host pattern says which hosts are \
                 the store's"
            );
        }
        for rule in &claimed.rewrites {
            if let Err(broken) = https_host::check_host_pattern(&rule.host) {
                anyhow::bail!(
                    "cache backend `{component}` rewrites the host pattern {:?}, which {broken}",
                    rule.host
                );
            }
            let own = decl.schemes.iter().any(|s| {
                rule.uri
                    .strip_prefix(s.as_str())
                    .is_some_and(|r| r.starts_with("://"))
            });
            if !own {
                anyhow::bail!(
                    "cache backend `{component}` rewrites https://{suffix} onto {:?}, which is \
                     not on a scheme it serves",
                    rule.uri
                );
            }
            if let Some(template) = rule.unrenderable() {
                anyhow::bail!(
                    "cache backend `{component}` rewrites https://{suffix} with the template \
                     {template:?}, which names a placeholder its host pattern {:?} does not \
                     capture",
                    rule.host
                );
            }
            if let Some(key) = rule
                .options
                .keys()
                .find(|k| !BACKEND_OPTION_KEYS.contains(&k.as_str()))
            {
                anyhow::bail!(
                    "cache backend `{component}` rewrites https://{suffix} with the option \
                     {key:?}, which a cache cannot set (its options are {})",
                    BACKEND_OPTION_KEYS.join(", ")
                );
            }
        }
    }
    Ok(())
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

/// A configured remote cache whose scheme no registered plugin provides.
/// Raised when the engine starts, never at config parse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingCacheBackend {
    /// The cache's name in `caches:`.
    pub cache: String,
    /// The cache URI's scheme, without `://`.
    pub scheme: String,
    /// Of each plugin that is loaded without its backends, why: one of them
    /// may be the one that serves it.
    pub left_out: Vec<String>,
}

impl std::fmt::Display for MissingCacheBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.headline(), self.remedy())
    }
}

impl std::error::Error for MissingCacheBackend {}

impl MissingCacheBackend {
    /// What is wrong, without the remedy.
    pub fn headline(&self) -> String {
        format!(
            "remote cache `{cache}` uses the scheme `{scheme}://`, which no configured plugin \
             provides{left_out}",
            cache = self.cache,
            scheme = self.scheme,
            left_out = match &*self.left_out {
                [] => String::new(),
                whys => format!(" ({})", whys.join("; ")),
            },
        )
    }

    /// The two ways out. The host knows no plugin by the schemes it would
    /// serve, so it names where the plugin goes, never which plugin.
    fn remedy(&self) -> String {
        format!(
            "add the plugin that provides `{scheme}://` to `plugins:` in `.hephconfig` (its \
             environment variables are read by that plugin once it is configured), or remove \
             the cache `{cache}` from `caches:` (`heph tool plugin list` lists what each configured \
             plugin provides; see {WHO_SERVES_A_SCHEME})",
            cache = self.cache,
            scheme = self.scheme,
        )
    }

    /// The remedy as a typed hint (`add_cache_plugin`): a `--json` client
    /// reads the kind, never the message.
    pub fn hint(&self) -> hcore::diagnostic::Hint {
        hcore::diagnostic::Hint::new(hcore::diagnostic::HintKind::AddCachePlugin, self.remedy())
    }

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
/// command that builds the engine chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MissingBackend {
    /// Refuse to start: every command that builds, runs or fetches.
    Fail,
    /// Leave the cache out with a warning: commands that must work while a
    /// cache's plugin is missing (signing in, querying, the helpers).
    Skip,
}

/// A scheme is `[a-z][a-z0-9+.-]*`, lower case, without `://`.
pub(super) fn valid_scheme(s: &str) -> bool {
    let mut chars = s.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "+.-".contains(c))
}

impl CacheBackendRegistry {
    /// A plugin is loaded without its backends, for the reason `why`.
    pub(crate) fn leave_out(&mut self, why: String) {
        self.left_out.push(why);
    }

    /// The refusal of `cache`, whose `scheme` no backend here serves.
    pub(super) fn missing(&self, cache: &str, scheme: String) -> MissingCacheBackend {
        MissingCacheBackend {
            cache: cache.to_owned(),
            scheme,
            left_out: self.left_out.clone(),
        }
    }

    /// Name and check one plugin's backends without registering any: each
    /// becomes `<plugin>.<local>` via `resolve`, its declaration is read once,
    /// and a scheme core serves, one malformed, one that is heph's
    /// ([`ReservedClaim`]), or one already taken (in this plugin or by another
    /// of the same [`Origin`]) is refused.
    pub(crate) fn prepare<'a>(
        &self,
        by: impl Into<Claimant<'a>>,
        backends: Vec<Arc<dyn CacheBackendFactory>>,
        resolve: impl Fn(&str) -> anyhow::Result<String>,
    ) -> anyhow::Result<Vec<Arc<RegisteredBackend>>> {
        let by = by.into();
        let Claimant { plugin, origin } = by;
        let mut out: Vec<Arc<RegisteredBackend>> = Vec::with_capacity(backends.len());
        for factory in backends {
            let component = resolve(factory.name())?;
            if out.iter().any(|b| b.component == component) {
                anyhow::bail!("plugin {plugin:?} registers the cache backend `{component}` twice");
            }
            let decl = factory.declaration();
            if decl.schemes.is_empty() {
                anyhow::bail!("cache backend `{component}` declares no scheme");
            }
            ReservedClaim::check_schemes(by, &component, &decl.schemes)?;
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
                    .or_else(|| {
                        let registered = self.by_scheme.get(scheme);
                        let registered = registered.filter(|b| b.origin == origin);
                        registered.map(|b| b.plugin.as_str())
                    });
                if let Some(registered) = taken {
                    return Err(anyhow::Error::new(DuplicateBackendScheme {
                        scheme: scheme.clone(),
                        registered: registered.to_owned(),
                        refused: plugin.to_owned(),
                    }))
                    .with_context(|| format!("registering the cache backend `{component}`"));
                }
            }
            let claiming = self.claiming.iter().filter(|b| b.origin == origin);
            let claiming = out.iter().chain(claiming).map(Arc::as_ref);
            check_https_hosts(&component, &decl, claiming)?;
            out.push(Arc::new(RegisteredBackend {
                plugin: plugin.to_owned(),
                origin,
                component,
                factory,
                decl,
            }));
        }
        Ok(out)
    }

    /// Register what [`prepare`](Self::prepare) returned. A scheme that a
    /// builtin and a loaded plugin both serve is the loaded plugin's.
    pub(crate) fn insert(&mut self, prepared: Vec<Arc<RegisteredBackend>>) {
        for b in prepared {
            for scheme in &b.decl.schemes {
                let has = self.by_scheme.get(scheme).map(|b| b.origin);
                if b.origin == Origin::Builtin && has == Some(Origin::Loaded) {
                    continue;
                }
                self.by_scheme.insert(scheme.clone(), Arc::clone(&b));
            }
            if !b.decl.https_hosts.is_empty() {
                self.claiming.push(b);
            }
        }
    }

    /// The backend that serves `scheme` (lower case).
    pub(crate) fn get(&self, scheme: &str) -> Option<&Arc<RegisteredBackend>> {
        self.by_scheme.get(scheme)
    }

    /// The refusal of the `https://` cache `uri` when a registered backend
    /// claims its host. The backend whose claimed suffix is longest says what
    /// the URI is written as; of two with the same suffix, the loaded plugin's
    /// does. `None` for a host no backend claims, which is a plain HTTP cache.
    /// The host of a store whose plugin is not configured is one of these.
    pub(crate) fn claim_https(&self, uri: &str, url: &url::Url) -> Option<CloudHostUri> {
        if url.scheme() != "https" {
            return None;
        }
        let host = url.host_str()?.to_ascii_lowercase();
        let (backend, _) = self
            .claiming
            .iter()
            .filter_map(|b| Some((b, b.decl.https_suffix(&host)?.suffix.len())))
            .max_by_key(|(b, len)| (*len, b.origin == Origin::Loaded))?;
        let claim = backend.decl.claim_https(&host, url.path())?;
        Some(CloudHostUri {
            uri: hconfig::shown_cache_uri(uri).into_owned(),
            component: backend.component.clone(),
            scheme: claim.scheme,
            rewrite: claim.rewrite,
            options: claim.options,
        })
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
    pub(crate) cache_backends: CacheBackendRegistry,
    /// Every registered material kind. A cache with a credential is refused
    /// when its backend accepts a kind that is not one of these. Kept in step
    /// with the presenters' as plugins register.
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
            cache_backends: CacheBackendRegistry::default(),
            kinds: Vec::new(),
        }
    }

    /// Build the set over the registered backends, once: concurrent calls
    /// wait for one build. A later call returns the first's set, except that
    /// [`MissingBackend::Fail`] still refuses a cache no backend serves, or
    /// one that would write unsigned ([`UnsignedWriteCache`]), even when a
    /// lenient build (a first use) already left it out.
    pub(crate) fn finish(&self, missing: MissingBackend) -> anyhow::Result<&Arc<RemoteCacheSet>> {
        if missing == MissingBackend::Fail
            && let Some(err) = self.first_refused()
        {
            return Err(err.context("configure remote caches"));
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
            &self.cache_backends,
            &self.kinds,
            missing,
        )
        .context("configure remote caches")?;
        Ok(self.set.get_or_init(|| built))
    }

    pub(crate) fn is_finished(&self) -> bool {
        self.set.get().is_some()
    }

    /// The first configured cache a lenient build leaves out, as a strict
    /// build would refuse it: its scheme served by no registered backend
    /// ([`MissingCacheBackend`]), or a plugin cache that would write unsigned
    /// ([`UnsignedWriteCache`]).
    fn first_refused(&self) -> Option<anyhow::Error> {
        self.defs.iter().find_map(|def| {
            let scheme = def.plugin_scheme()?;
            match self.cache_backends.get(&scheme) {
                None => Some(self.cache_backends.missing(&def.name, scheme).into()),
                Some(registered) => {
                    UnsignedWriteCache::of(def, &registered.decl.accepts).map(anyhow::Error::new)
                }
            }
        })
    }

    /// Each configured cache's backend kind, for telemetry: the registered
    /// backend's `kind_label`, else core's own (`http`, `file`, `memory`,
    /// `other`). Schemes only, never a URI.
    pub(crate) fn kind_labels(&self) -> Vec<String> {
        self.defs
            .iter()
            .map(|def| match self.cache_backends.get(&def.scheme()) {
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
            cache_backends: CacheBackendRegistry::default(),
            kinds: Vec::new(),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::engine::remote_cache_credential::UnregisteredCacheKind;
    use hplugin::cache_backend::{BackendContext, HostRewrite, HttpsHost, OpenRequest, Opened};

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
        let mut reg = CacheBackendRegistry::default();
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
        let reg = CacheBackendRegistry::default();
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
        let reg = CacheBackendRegistry::default();
        for bad in [&["file"][..], &["https"], &["OBJ"], &["obj://"], &[]] {
            assert!(
                reg.prepare("alpha", vec![decl("store", bad)], named("alpha"))
                    .is_err(),
                "{bad:?} accepted"
            );
        }
    }

    /// Every scheme that begins with `heph` is heph's, so a later heph can
    /// serve any of them.
    #[test]
    fn a_loaded_plugin_may_not_claim_a_scheme_of_hephs() {
        let reg = CacheBackendRegistry::default();
        for scheme in ["heph", "heph-store", "hephaestus"] {
            let backends = || vec![decl("store", &["blob", scheme])];
            let err = reg
                .prepare("x", backends(), named("x"))
                .expect_err("reserved");
            assert_eq!(
                err.to_string(),
                format!(
                    "plugin \"x\" cannot be loaded: its cache backend `x.store` claims the scheme \
                     `{scheme}://`, and every scheme that begins with `heph` is heph's own. Use a \
                     release of \"x\" that claims another name, or remove the plugin from \
                     `plugins:` in `.hephconfig`"
                )
            );
            reg.prepare(Claimant::builtin("x"), backends(), named("x"))
                .expect("heph's own");
        }
        reg.prepare("x", vec![decl("store", &["hep", "xheph"])], named("x"))
            .expect("not heph's");
    }

    /// A builtin may serve a new scheme that is not reserved: where a loaded
    /// plugin serves it too, that plugin has it, in either order. The same
    /// goes for the hosts of its store.
    #[test]
    fn a_loaded_plugins_scheme_holds_against_a_builtins() {
        let hosts = |scheme: &str| {
            let to = format!("{scheme}://{{first}}/{{rest}}");
            let rewrites = vec![rewrite("{acct}.store.example", &to, &[])];
            claims(scheme, "store.example", rewrites)
        };
        let own = Claimant::builtin("own");
        let plugins = [
            (own, vec![decl("a", &["blob", "own"]), hosts("ownhost")]),
            (
                Claimant::loaded("x"),
                vec![decl("a", &["blob"]), hosts("xhost")],
            ),
        ];
        for order in [[0, 1], [1, 0]] {
            let mut reg = CacheBackendRegistry::default();
            for i in order {
                let (by, backends) = &plugins[i];
                let prepared = reg
                    .prepare(*by, backends.clone(), named(by.plugin))
                    .expect("both register");
                reg.insert(prepared);
            }
            let serves = |scheme| reg.get(scheme).expect("served").plugin.as_str();
            assert_eq!(serves("blob"), "x", "{order:?}");
            assert_eq!(serves("own"), "own", "{order:?}");
            let uri = "https://a.store.example/b/c";
            let url = url::Url::parse(uri).expect("a url");
            let claimed = reg.claim_https(uri, &url).expect("claimed");
            assert_eq!(claimed.component, "x.store", "{order:?}");
        }
    }

    #[test]
    fn a_missing_backend_names_the_scheme_and_the_plugins_entry() {
        let e = MissingCacheBackend {
            cache: "ci".into(),
            scheme: "blob".into(),
            left_out: Vec::new(),
        };
        let msg = e.to_string();
        assert!(msg.contains("`blob://`"), "{msg}");
        assert!(
            msg.contains("`plugins:`") && msg.contains(".hephconfig"),
            "{msg}"
        );
        assert!(msg.contains("remove the cache `ci`"), "{msg}");
        assert!(
            msg.ends_with(
                "(`heph tool plugin list` lists what each configured plugin provides; see \
                 \"Who serves a cache's scheme\" in docs/CREDENTIALS.md)"
            ),
            "{msg}"
        );
        // `heph validate --json`'s problem: the headline, and the remedy as
        // its typed hint; together, the message.
        let hint = e.hint();
        assert_eq!(hint.kind, hcore::diagnostic::HintKind::AddCachePlugin);
        assert_eq!(msg, format!("{}: {}", e.headline(), hint.text));
        assert!(!e.headline().contains("`plugins:`"), "{}", e.headline());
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
                left_out: Vec::new(),
            }),
            "{err:#}"
        );
        assert!(slot.finish(MissingBackend::Skip).is_ok());
    }

    /// A factory on `schemes` that claims `https_hosts`, and opens nothing.
    struct Claims {
        schemes: Vec<String>,
        https_hosts: Vec<HttpsHost>,
    }

    #[async_trait::async_trait]
    impl CacheBackendFactory for Claims {
        fn name(&self) -> &str {
            "store"
        }
        fn declaration(&self) -> BackendDecl {
            BackendDecl {
                schemes: self.schemes.clone(),
                https_hosts: self.https_hosts.clone(),
                ..Default::default()
            }
        }
        async fn open(&self, _: Arc<dyn BackendContext>, _: OpenRequest) -> anyhow::Result<Opened> {
            anyhow::bail!("not openable")
        }
    }

    fn rewrite(host: &str, uri: &str, options: &[(&str, &str)]) -> HostRewrite {
        HostRewrite {
            host: host.to_owned(),
            uri: uri.to_owned(),
            options: options
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        }
    }

    fn claims(
        scheme: &str,
        suffix: &str,
        rewrites: Vec<HostRewrite>,
    ) -> Arc<dyn CacheBackendFactory> {
        Arc::new(Claims {
            schemes: vec![scheme.to_owned()],
            https_hosts: vec![HttpsHost {
                suffix: suffix.to_owned(),
                rewrites,
            }],
        })
    }

    /// The `blob` backend claiming `store.example`: `{acct}.store.example/<c>/…`
    /// is `blob://<c>/…` with the endpoint the account's host.
    fn blob_backend() -> Arc<dyn CacheBackendFactory> {
        claims(
            "blob",
            "store.example",
            vec![rewrite(
                "{acct}.store.example",
                "blob://{first}/{rest}",
                &[("endpoint", "https://{host}"), ("region", "{acct}")],
            )],
        )
    }

    fn registry(plugins: Vec<(&str, Arc<dyn CacheBackendFactory>)>) -> CacheBackendRegistry {
        let mut reg = CacheBackendRegistry::default();
        for (plugin, factory) in plugins {
            let prepared = reg
                .prepare(plugin, vec![factory], named(plugin))
                .expect("prepare");
            reg.insert(prepared);
        }
        reg
    }

    fn build(reg: &CacheBackendRegistry, uri: &str) -> anyhow::Result<Arc<RemoteCacheSet>> {
        let dir = tempfile::tempdir().expect("tempdir");
        RemoteCacheSet::build(
            &[RemoteCacheDef {
                name: "ci".into(),
                uri: uri.into(),
                read: true,
                write: true,
                concurrency: hconfig::DEFAULT_CACHE_CONCURRENCY,
                endpoint: None,
                region: None,
                credential: None,
            }],
            dir.path().to_path_buf(),
            false,
            reg,
            &[],
            MissingBackend::Fail,
        )
    }

    /// A credentialed cache whose backend accepts a kind no plugin registered
    /// is refused when the caches are built, typed and naming the kind: no
    /// material could fit it. The same cache with the kinds registered, or
    /// with no credential, builds.
    #[test]
    fn a_credentialed_cache_accepting_an_unregistered_kind_is_refused() {
        let reg = CacheBackendRegistry::default();
        let dir = tempfile::tempdir().expect("tempdir");
        let credential = hmodel::htaddr::parse_addr("//auth:cache").expect("addr");
        let def = RemoteCacheDef {
            name: "ci".into(),
            uri: "https://cache.example/repo".into(),
            read: true,
            write: true,
            concurrency: hconfig::DEFAULT_CACHE_CONCURRENCY,
            endpoint: None,
            region: None,
            credential: Some(credential),
        };
        let build = |def: &RemoteCacheDef, kinds: &[MaterialKindDecl]| {
            RemoteCacheSet::build(
                std::slice::from_ref(def),
                dir.path().to_path_buf(),
                false,
                &reg,
                kinds,
                MissingBackend::Fail,
            )
        };
        let err = build(&def, &[]).err().expect("an unregistered kind");
        assert_eq!(
            err.downcast_ref::<UnregisteredCacheKind>(),
            Some(&UnregisteredCacheKind {
                cache: "ci".into(),
                kind: "bearer".into(),
            }),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("`plugins:`"), "{err:#}");
        let kinds = [
            MaterialKindDecl::new("bearer", &["token"], &[]),
            MaterialKindDecl::new("basic", &["username", "password"], &[]),
        ];
        assert!(build(&def, &kinds).is_ok());
        let anonymous = RemoteCacheDef {
            credential: None,
            ..def.clone()
        };
        assert!(build(&anonymous, &[]).is_ok());
    }

    /// An `https://` cache on a host a backend claims is refused at
    /// startup, typed, with the URI and options that backend writes it as.
    #[test]
    fn a_claimed_https_host_is_refused_with_the_backends_rewrite() {
        let reg = registry(vec![("alpha", blob_backend())]);
        let uri = "https://acct.store.example/container/repo/";
        let err = build(&reg, uri).err().expect("a claimed host is refused");
        let typed = err
            .downcast_ref::<CloudHostUri>()
            .unwrap_or_else(|| panic!("typed: {err:#}"));
        assert_eq!(
            typed,
            &CloudHostUri {
                uri: uri.into(),
                component: "alpha.store".into(),
                scheme: "blob".into(),
                rewrite: Some("blob://container/repo".into()),
                options: BTreeMap::from([
                    ("endpoint".into(), "https://acct.store.example".into()),
                    ("region".into(), "acct".into()),
                ]),
            }
        );
        let msg = format!("{err:#}");
        assert!(msg.contains("configure remote cache `ci`"), "{msg}");
        assert!(
            msg.contains(
                "write it as `blob://container/repo` with `endpoint: \
                 https://acct.store.example`, `region: acct`, which the cache backend \
                 `alpha.store` serves"
            ),
            "{msg}"
        );
        assert!(
            msg.ends_with("see \"Who serves a cache's scheme\" in docs/CREDENTIALS.md)"),
            "{msg}"
        );

        // A store host with no path to rewrite: still refused, naming the
        // backend's scheme.
        let uri = "https://acct.store.example";
        let err = build(&reg, uri).err().expect("still claimed");
        let typed = err.downcast_ref::<CloudHostUri>().expect("typed");
        assert_eq!(typed.rewrite, None, "{uri}");
        assert!(
            format!("{err:#}").contains("`blob://<bucket>/<path>`"),
            "{err:#}"
        );

        // A login in the URI is in neither the error nor what it is typed as.
        let uri = "https://SECRETu:SECRETp@acct.store.example/container/repo?k=SECRETq";
        let err = build(&reg, uri).err().expect("still claimed");
        for text in [format!("{err:#}"), format!("{err:?}")] {
            assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
            assert!(text.contains("https://acct.store.example/container/repo is"));
        }
        let typed = err.downcast_ref::<CloudHostUri>().expect("typed");
        assert_eq!(typed.uri, "https://acct.store.example/container/repo");
    }

    /// A host no backend claims, a lookalike off the label boundary, or a
    /// host under a claimed suffix that none of its patterns matches (the
    /// provider's other services) is an HTTP cache, as without the plugin.
    #[test]
    fn an_unclaimed_host_is_an_http_cache() {
        let reg = registry(vec![("alpha", blob_backend())]);
        for uri in [
            "https://cache.example.com/repo",
            "https://acct.notstore.example/c/r",
            "https://store.example/c",
        ] {
            let set = build(&reg, uri).unwrap_or_else(|e| panic!("{uri}: {e:#}"));
            assert_eq!(set.writable_backends().len(), 1, "{uri}");
        }
    }

    /// The longest claimed suffix wins across backends, whichever plugin
    /// registered first.
    #[test]
    fn the_longest_claimed_suffix_wins_across_backends() {
        let narrow = claims(
            "deep",
            "eu.store.example",
            vec![rewrite("**", "deep://{first}/{rest}", &[])],
        );
        for plugins in [
            vec![("alpha", blob_backend()), ("beta", Arc::clone(&narrow))],
            vec![("beta", Arc::clone(&narrow)), ("alpha", blob_backend())],
        ] {
            let reg = registry(plugins);
            let err = build(&reg, "https://acct.eu.store.example/c/r")
                .err()
                .expect("claimed");
            let typed = err.downcast_ref::<CloudHostUri>().expect("typed");
            assert_eq!(typed.component, "beta.store");
            assert_eq!(typed.rewrite.as_deref(), Some("deep://c/r"));
            // The wider suffix still claims what the narrower one does not.
            let err = build(&reg, "https://acct.store.example/c/r")
                .err()
                .expect("claimed");
            let typed = err.downcast_ref::<CloudHostUri>().expect("typed");
            assert_eq!(typed.component, "alpha.store");
        }
    }

    #[test]
    fn a_suffix_two_plugins_claim_is_refused() {
        let reg = registry(vec![("alpha", blob_backend())]);
        let err = reg
            .prepare(
                "beta",
                vec![claims(
                    "other",
                    "store.example",
                    vec![rewrite("*", "other://{first}", &[])],
                )],
                named("beta"),
            )
            .expect_err("duplicate suffix");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(
                "`alpha.store` and `beta.store` both claim the https host `store.example`"
            ),
            "{msg}"
        );
    }

    #[test]
    fn a_malformed_https_host_claim_is_refused() {
        let reg = CacheBackendRegistry::default();
        let bad = [
            ("a bad suffix", claims("blob", "Store.Example", Vec::new())),
            (
                "an empty label",
                claims("blob", "store..example", Vec::new()),
            ),
            ("an empty suffix", claims("blob", "", Vec::new())),
            (
                "a suffix with no rewrite",
                claims("blob", "store.example", Vec::new()),
            ),
            (
                "a malformed pattern",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("{acct.store.example", "blob://{first}", &[])],
                ),
            ),
            (
                "a foreign scheme",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("*", "https://{host}/{path}", &[])],
                ),
            ),
            (
                "a scheme prefix only",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("*", "blobby://{first}", &[])],
                ),
            ),
            (
                "an unnamed option",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("*", "blob://{first}", &[("", "x")])],
                ),
            ),
            (
                "an option no cache can set",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("*", "blob://{first}", &[("account", "x")])],
                ),
            ),
            (
                "a uri naming a capture its pattern lacks",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite("*.store.example", "blob://{acct}/{path}", &[])],
                ),
            ),
            (
                "an option naming an unknown placeholder",
                claims(
                    "blob",
                    "store.example",
                    vec![rewrite(
                        "*",
                        "blob://{first}",
                        &[("endpoint", "https://{hots}")],
                    )],
                ),
            ),
            (
                "a suffix claimed twice",
                Arc::new(Claims {
                    schemes: vec!["blob".into()],
                    https_hosts: vec![
                        HttpsHost {
                            suffix: "store.example".into(),
                            rewrites: vec![rewrite("*", "blob://{first}", &[])],
                        },
                        HttpsHost {
                            suffix: "store.example".into(),
                            rewrites: vec![rewrite("*", "blob://{first}", &[])],
                        },
                    ],
                }),
            ),
        ];
        for (what, factory) in bad {
            assert!(
                reg.prepare("alpha", vec![factory], named("alpha")).is_err(),
                "{what} accepted"
            );
        }
    }

    /// A malformed host pattern's refusal quotes it and says which rule it
    /// breaks.
    #[test]
    fn a_malformed_host_pattern_is_refused_with_its_rule() {
        let reg = CacheBackendRegistry::default();
        for (host, why) in [
            ("{acct.store.example", "does not close a `{`"),
            ("***.store.example", "holds more than two `*` in a row"),
            ("St.store.example", "holds 'S': outside a capture"),
            ("{}.store.example", "holds a capture with no name, `{}`"),
            (
                "{Acct}.store.example",
                "names a capture \"Acct\": a capture's",
            ),
            (
                "{path}.store.example",
                "names a capture `path`, which a template",
            ),
            ("{a}.{a}.store.example", "names two captures `a`"),
        ] {
            let claim = claims(
                "blob",
                "store.example",
                vec![rewrite(host, "blob://b", &[])],
            );
            let err = reg
                .prepare("alpha", vec![claim], named("alpha"))
                .err()
                .unwrap_or_else(|| panic!("{host} accepted"));
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("the host pattern {host:?}, which {why}")),
                "{msg}"
            );
        }
    }
}
