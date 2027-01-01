use anyhow::Context;
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::cache_uri::shown_cache_uri;
use crate::network::NetworkConfig;
use crate::options::Options;

/// Default cap on in-flight requests to one remote cache (object_store
/// `LimitStore`), used when `concurrency` is omitted.
///
/// This is one ceiling shared by the pulls and pushes of *every* target, not a
/// limit per target. The engine's own parallelism already bounds how many
/// targets pull at once. The cap only stops a runaway from opening unbounded
/// connections.
///
/// Do not lower it much. At 10, a wide fan-out of small blobs is very slow, and
/// a few stalled reads can hold all the permits and starve the rest. A high
/// ceiling is safe, because a store on HTTP/2 goes through the
/// `NegotiatingConnector`: many streams over ten connections, each taking 100
/// requests at a time on the large stores.
pub const DEFAULT_CACHE_CONCURRENCY: usize = 256;

/// The `.hephconfig` file. Its [`JsonSchema`] is what `heph tool config-schema`
/// prints for editors ([`config_json_schema`](crate::config_json_schema)); a
/// field's `#[schemars(description)]` replaces a doc comment written for
/// maintainers.
#[derive(Debug, Deserialize, Default, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(
    // yaml-language-server shows this as the hover heading and in type errors
    // (`object(.hephconfig)`). Without it, the user sees the Rust name.
    title = ".hephconfig",
    description = "heph workspace configuration: the base `.hephconfig`, or a profile \
                   (`<profile>.hephconfig`) laid over it."
)]
pub struct ConfigYaml {
    /// The heph version this workspace expects. When it differs from the running
    /// binary, the self-upgrade check downloads that release and re-execs into
    /// it. Omit it to disable self-upgrade for the workspace.
    ///
    /// **Mirrored in [`VersionPin`]**, which is what self-upgrade reads. If the
    /// two differ in name or type, the pin silently reads as absent and the
    /// workspace stays on the wrong binary. Both are a frozen wire contract: read
    /// [`VersionPin`] before you change the type.
    #[schemars(
        description = "The heph version this workspace expects, e.g. `v1.2.3`. When it differs \
                       from the running binary, heph downloads that release and re-execs into \
                       it. Omit to disable self-upgrade for the workspace."
    )]
    #[serde(default)]
    pub version: Option<String>,
    /// Release flavour to pin `version` to, e.g. `debug`. Selects which published
    /// artifact self-upgrade downloads: empty/omitted is the default "std" build
    /// (`heph_<os>_<arch>`); a non-empty flavour downloads `heph_<flavour>_<os>_<arch>`
    /// (e.g. `heph_debug_darwin_arm64`) instead.
    ///
    /// Mirrored in [`VersionPin`]; see the note on [`version`](Self::version).
    #[schemars(
        description = "Release flavour to pin `version` to, e.g. `debug`. Omitted is the default \
                       build (`heph_<os>_<arch>`); a flavour downloads \
                       `heph_<flavour>_<os>_<arch>` instead."
    )]
    #[serde(default)]
    pub version_flavour: Option<String>,
    /// The heph home (cache, sandboxes, credentials, locks, diagnostics). A
    /// relative path is under the workspace root; an absolute one is used as
    /// written. No `~` or `$VAR` expansion. `.` and `..` are resolved lexically,
    /// not against the filesystem: `link/..` is the directory holding `link`,
    /// even when `link` is a symlink elsewhere. Unset means
    /// [`DEFAULT_HOME_DIR`](crate::DEFAULT_HOME_DIR). Resolved by
    /// [`HomeDir::resolve`](crate::HomeDir::resolve), which refuses the root
    /// itself or anything above it.
    #[schemars(
        description = "The heph home (cache, sandboxes, credentials, locks, diagnostics). A \
                       relative path is under the workspace root; an absolute one is used as \
                       written. No `~` or `$VAR` expansion; `.` and `..` resolve lexically. \
                       Default `.heph`. The root itself, or anything above it, is refused."
    )]
    #[serde(default)]
    pub home_dir: Option<PathBuf>,
    /// The plugins, which provide every provider and driver. A `builtin:` entry
    /// selects a compiled-in plugin by name. A `path:` or `url:` entry points at
    /// the `plugin-*.json` manifest of an external one. Each entry has an
    /// `options:` map that is passed to the construction of the plugin.
    #[schemars(
        description = "The plugins this workspace loads: every provider and driver comes from \
                       one. `builtin:` names one compiled into heph; `path:` or `url:` points at \
                       a `plugin-*.json` manifest. Each entry's `options:` is passed to the plugin."
    )]
    #[serde(default)]
    #[schemars(transform = crate::schema::empty_is_null)]
    pub plugins: Vec<PluginSpec>,
    /// Byte limits of the local cache's in-memory tier. `capacityBytes: 0`
    /// disables the tier.
    #[serde(default)]
    pub mem_cache: Option<MemCacheConfig>,
    /// Scratch-cache policy: which lineage a run writes to and which it may read
    /// from. See [`ScratchConfig`].
    #[schemars(
        description = "Scratch-cache policy: which lineage a run writes to, and which it may \
                       read from."
    )]
    #[serde(default)]
    pub scratch: Option<ScratchConfig>,
    /// Byte limits of the in-memory store for uncacheable outputs; an entry that
    /// would exceed `capacityBytes` spills to the durable cache.
    #[serde(default)]
    pub tmp_cache: Option<MemCacheConfig>,
    /// Sandbox FUSE overlay: `enabled: true | false | auto`. Off by default.
    #[serde(default)]
    pub fuse: Option<FuseConfig>,
    /// Execute-phase lock backend: `backend: fs | mem`. Default `fs`.
    #[serde(default)]
    pub lock: Option<LockConfig>,
    /// Filesystem-walk settings shared by every plugin that walks the tree.
    #[serde(default)]
    pub fs: Option<FsConfig>,
    /// Durable local-cache tuning.
    #[serde(default)]
    pub cache: Option<CacheConfig>,
    /// Named remote (shared) caches. Each entry is keyed by a name and carries a
    /// `uri` plus `read`/`write` permissions. Parsed as patches so a profile can
    /// override individual fields; resolve with [`ConfigYaml::resolved_caches`].
    #[schemars(
        description = "Named remote (shared) caches. Each entry has a `uri`, plus `read` and \
                       `write` (both default `true`). A profile may set one field of an entry \
                       and inherit the rest."
    )]
    #[serde(default, deserialize_with = "caches_not_quoted")]
    #[schemars(transform = crate::schema::empty_is_null)]
    pub caches: BTreeMap<String, RemoteCacheConfigPatch>,
    /// Anonymous usage telemetry; on unless `enabled: false`.
    #[serde(default)]
    pub telemetry: Option<TelemetryConfig>,
    /// Resource pools, one entry per pool: `{unit: <count|cpu|bytes>, value:
    /// <amount>}`, or the amount alone for `cpu` (CPUs, or `50%` of the
    /// parallelism), `memory` (a size, or a percentage of the memory this
    /// process may use) and a `count` pool (`licenses: 2`). A pool with no value
    /// is unbounded; `0` declares a pool whose capacity each run sets
    /// (`--resource gpu=<n>` or `HEPH_RESOURCE_GPU=<n>`). A profile overrides
    /// per pool; a pool's unit cannot change across profiles.
    #[serde(default)]
    pub resources: ResourcesConfig,
    /// How the tools of targets learn of the CAs that are added to this machine.
    #[serde(default)]
    pub network: Option<NetworkConfig>,
}

/// `resources:` in `.hephconfig`: pool name to its [`PoolDecl`], as written.
///
/// Parsing checks the names, the units and the shape. It also checks a value
/// against its unit when the file itself fixes the unit (a builtin, or `unit:`
/// written). [`resolve`](Self::resolve) checks every value once the profiles are
/// merged. So a typo fails the config load, not the first target that needs the
/// pool.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ResourcesConfig(pub BTreeMap<String, PoolDecl>);

/// One pool of `resources:` as one file writes it.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PoolDecl {
    /// `None`: not written here (the shorthand, or `{value: …}`).
    pub unit: Option<hcore::capacity::Unit>,
    /// The value as text, `None` when not written (an unbounded pool).
    pub value: Option<String>,
}

impl ResourcesConfig {
    /// Refuse `other` changing the unit of a pool `self` declares. A pool
    /// `self` wrote without a unit has its default one (`slots: 2` is a
    /// `count` pool), so a later `{unit: bytes}` changes it and is refused. A
    /// later value without a unit keeps the unit `self` has.
    pub fn check_merge(&self, other: &Self) -> anyhow::Result<()> {
        for (name, decl) in &other.0 {
            let base = self.0.get(name).map(|d| {
                d.unit
                    .unwrap_or_else(|| hcore::capacity::Unit::default_for(name))
            });
            if let (Some(a), Some(b)) = (base, decl.unit)
                && a != b
            {
                anyhow::bail!(
                    "resources.{name}: unit {b} here, but {a} in an earlier config file: a \
                     pool's unit cannot change across profiles"
                );
            }
        }
        Ok(())
    }

    /// Lay `other` over `self` per pool and per field: a profile that sets
    /// only `value` keeps the base's `unit`. This does not check for a unit
    /// conflict; [`check_merge`](Self::check_merge) does.
    pub fn merge(&mut self, other: Self) {
        for (name, decl) in other.0 {
            let base = self.0.entry(name).or_default();
            base.unit = decl.unit.or(base.unit);
            if decl.value.is_some() {
                base.value = decl.value;
            }
        }
    }

    /// Every pool with its unit and capacity: a missing unit is the pool's
    /// default (a builtin's own, else `count`), each value parsed in it.
    pub fn resolve(&self) -> anyhow::Result<BTreeMap<String, hcore::capacity::PoolSpec>> {
        self.0
            .iter()
            .map(|(name, d)| {
                let spec =
                    hcore::capacity::PoolSpec::from_written(name, d.unit, d.value.as_deref())
                        .with_context(|| format!("resources.{name}"))?;
                Ok((name.clone(), spec))
            })
            .collect()
    }
}

impl<'de> Deserialize<'de> for ResourcesConfig {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = ResourcesConfig;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(
                    "a map of pool name to declaration, e.g. {cpu: 8, memory: 24G, gpu: {unit: count, value: 2}}",
                )
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut map: A,
            ) -> Result<Self::Value, A::Error> {
                use serde::de::Error as _;
                let mut out = BTreeMap::new();
                while let Some(name) = map.next_key::<String>()? {
                    if !hcore::capacity::is_pool_name(&name) {
                        return Err(A::Error::custom(format!(
                            "resources: {name:?} is not a valid pool name: a lowercase ASCII \
                             letter followed by at most {} lowercase letters, digits or `_`",
                            hcore::capacity::MAX_POOL_NAME_LEN - 1
                        )));
                    }
                    let raw: PoolValue = map
                        .next_value()
                        .map_err(|e| A::Error::custom(format!("resources.{name}: {e}")))?;
                    let decl = raw
                        .into_decl(&name)
                        .map_err(|e| A::Error::custom(format!("resources.{name}: {e:#}")))?;
                    if out.insert(name.clone(), decl).is_some() {
                        return Err(A::Error::custom(format!(
                            "resources: pool {name} is given twice"
                        )));
                    }
                }
                Ok(ResourcesConfig(out))
            }
        }
        d.deserialize_map(Visitor)
    }
}

/// One pool as YAML spells it: the amount alone, or `{unit, value}`.
enum PoolValue {
    Scalar(Scalar),
    Full(FullDecl),
}

const POOL_VALUE_EXPECTING: &str =
    "an amount (2, 0.5, \"24G\", \"50%\") or {unit: <count|cpu|bytes>, value: <amount>}";

// Handwritten rather than `untagged`: a mapping is always the `{unit, value}`
// form, so its own error (an unknown field, by name) reaches the user instead
// of untagged's "matched no variant".
//
// A sequence must load too, because older configs may hold one: `[count, 2]` is
// `{unit: count, value: 2}`, and `[]` sets neither.
impl<'de> Deserialize<'de> for PoolValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let value = serde_yaml::Value::deserialize(d)?;
        if value.is_mapping() {
            return serde_yaml::from_value(value)
                .map(Self::Full)
                .map_err(D::Error::custom);
        }
        // The error says what was expected, which helps more than which form
        // failed.
        let expecting = |_: serde_yaml::Error| D::Error::custom(POOL_VALUE_EXPECTING);
        match value {
            // A `Value` reads a struct only from a mapping, so a
            // `SeqDeserializer` gives the sequence to the struct. A third
            // element is refused.
            serde_yaml::Value::Sequence(items) => {
                let seq = serde::de::value::SeqDeserializer::<_, serde_yaml::Error>::new(
                    items.into_iter(),
                );
                FullDecl::deserialize(seq)
                    .map(Self::Full)
                    .map_err(expecting)
            }
            other => serde_yaml::from_value(other)
                .map(Self::Scalar)
                .map_err(expecting),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FullDecl {
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    value: Option<Scalar>,
}

/// An amount as YAML spells it: an int, a decimal, or a string.
#[derive(Deserialize)]
#[serde(untagged)]
enum Scalar {
    Int(u64),
    Float(f64),
    Text(String),
}

impl Scalar {
    fn into_text(self) -> String {
        match self {
            Self::Int(n) => n.to_string(),
            // `Display` for `f64` never uses an exponent.
            Self::Float(f) => f.to_string(),
            Self::Text(s) => s,
        }
    }
}

impl PoolValue {
    fn into_decl(self, name: &str) -> anyhow::Result<PoolDecl> {
        let (unit, value) = match self {
            Self::Scalar(s) => (None, Some(s.into_text())),
            Self::Full(FullDecl { unit, value }) => {
                let unit = unit
                    .map(|u| {
                        hcore::capacity::Unit::from_name(&u).ok_or_else(|| {
                            anyhow::anyhow!(
                                "unknown unit {u:?}: one of {}",
                                hcore::capacity::Unit::ALL.map(|u| u.name()).join(", ")
                            )
                        })
                    })
                    .transpose()?;
                (unit, value.map(Scalar::into_text))
            }
        };
        // Check the value here only when this file fixes the unit. The unit of a
        // custom pool in shorthand may come from another file, so `resolve`
        // checks that value.
        if unit.is_some() || hcore::capacity::Unit::of_builtin(name).is_some() {
            hcore::capacity::PoolSpec::from_written(name, unit, value.as_deref())?;
        }
        Ok(PoolDecl { unit, value })
    }
}

/// One resolved named remote cache: `caches: { name: { uri, read, write } }`.
///
/// `uri` selects the backend by scheme. The core serves `http(s)://`, plus
/// `memory://` and `file://` for tests/local use. Every other scheme is served
/// by the plugin backend that declares it, which must be listed under
/// `plugins:` (`heph tool plugin list` lists the schemes each configured plugin
/// serves). Parsing never checks that: a scheme no plugin declares fails when
/// the engine starts. `read` says whether lookups consult the cache, and `write`
/// whether writes push to it. Both default to `true`.
///
/// A plugin backend reads its credentials from the environment, in the
/// plugin, not here. The ambient environment may belong to something other than
/// the cache, for example a cloud key that the build itself needs. The
/// credentials can then come from one of heph's own namespaces:
///
/// - The namespace of the backend kind, for every cache of that kind. The plugin
///   declares it; it is `HEPH_HTTP_*` for `http(s)://`.
/// - `HEPH_CACHE_<NAME>_*`, for this one cache. `<NAME>` is its key here in
///   uppercase, with `_` for each character a shell name cannot hold. Use it for
///   two caches of the same kind in two different accounts.
///
/// Only the most specific namespace that sets anything configures the store. The
/// sources never merge, so a leftover session token cannot be combined with a
/// static key pair. `endpoint`/`region` below still win over all of them.
///
/// `endpoint`/`region` reach the cache's backend plugin as the options of the
/// same names, read as that plugin documents. For a compatible service on
/// another host, the URI still names the bucket and prefix, and the endpoint
/// names the host to talk to. A backend that takes no such option refuses
/// the cache; core's own schemes take neither.
///
/// Produced from one or more layered [`RemoteCacheConfigPatch`]es, see
/// [`ConfigYaml::resolved_caches`].
#[derive(Clone, PartialEq, Eq)]
pub struct RemoteCacheConfig {
    pub uri: String,
    pub read: bool,
    pub write: bool,
    /// Max in-flight requests to this cache (object_store `LimitStore`). Caps how
    /// many connections a wide build fan-out opens at once. Defaults to
    /// [`DEFAULT_CACHE_CONCURRENCY`].
    pub concurrency: usize,
    /// The backend's `endpoint` option: the base URL of the service to talk
    /// to, e.g. `http://localhost:9000`. Passed to the cache's backend plugin;
    /// see its docs (`heph tool plugin list`).
    pub endpoint: Option<String>,
    /// The backend's `region` option: the region to sign requests for.
    /// Passed to the cache's backend plugin; see its docs.
    pub region: Option<String>,
    /// The address of a credential (`//auth:cache`) whose material signs this
    /// cache's requests. Fetched at the cache's first remote lookup, not at
    /// startup. A cache whose credential cannot be acquired is skipped for the
    /// run and the build goes on. But if a target that the credential needs
    /// fails to build, the build stops. When unset, the credentials come from
    /// the environment, as described on this type.
    pub credential: Option<String>,
}

/// Shows the URI and the endpoint without the parts that may be a password
/// ([`shown_cache_uri`]).
impl fmt::Debug for RemoteCacheConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            uri,
            read,
            write,
            concurrency,
            endpoint,
            region,
            credential,
        } = self;
        f.debug_struct("RemoteCacheConfig")
            .field("uri", &shown_cache_uri(uri))
            .field("read", read)
            .field("write", write)
            .field("concurrency", concurrency)
            .field("endpoint", &endpoint.as_deref().map(shown_cache_uri))
            .field("region", region)
            .field("credential", credential)
            .finish()
    }
}

/// Hides what may be a password, as for [`RemoteCacheConfig`].
impl fmt::Debug for RemoteCacheConfigPatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            uri,
            read,
            write,
            concurrency,
            endpoint,
            region,
            credential,
        } = self;
        f.debug_struct("RemoteCacheConfigPatch")
            .field("uri", &uri.as_deref().map(shown_cache_uri))
            .field("read", read)
            .field("write", write)
            .field("concurrency", concurrency)
            .field("endpoint", &endpoint.as_deref().map(shown_cache_uri))
            .field("region", region)
            .field("credential", credential)
            .finish()
    }
}

/// Reads [`ConfigYaml::caches`]. A likely mistake is a URI where an entry or the
/// whole map belongs. It is refused here, because serde's own error quotes the
/// string, which may hold a password.
fn caches_not_quoted<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<BTreeMap<String, RemoteCacheConfigPatch>, D::Error> {
    struct Settings<T>(T);
    struct SettingsVisitor<T>(std::marker::PhantomData<T>);

    impl<'de, T: Deserialize<'de> + Default> Deserialize<'de> for Settings<T> {
        fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            d.deserialize_any(SettingsVisitor(std::marker::PhantomData))
        }
    }

    impl<'de, T: Deserialize<'de> + Default> serde::de::Visitor<'de> for SettingsVisitor<T> {
        type Value = Settings<T>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a mapping, each cache under its name with its `uri`")
        }

        fn visit_str<E: serde::de::Error>(
            self,
            _may_hold_a_password: &str,
        ) -> Result<Self::Value, E> {
            Err(E::custom(
                "invalid type: string (not shown: it may hold a password), expected a mapping: \
                 write each cache under its name with its `uri`, as in \
                 `caches: { <name>: { uri: … } }`",
            ))
        }

        // `caches:` and `<name>:` with nothing after them set nothing.
        fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
            Ok(Settings(T::default()))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            T::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Settings)
        }
    }

    let Settings(caches) = Settings::<BTreeMap<String, Settings<_>>>::deserialize(d)?;
    Ok(caches
        .into_iter()
        .map(|(name, Settings(cache))| (name, cache))
        .collect())
}

/// One named cache as one file writes it. Every field is optional so a profile
/// can change a single setting (e.g. `write`) without repeating `uri`.
/// [`merge`](Self::merge) merges the layers field by field, then
/// [`resolve`](Self::resolve) turns the result into a [`RemoteCacheConfig`].
#[derive(Deserialize, Clone, PartialEq, Eq, Default, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(
    description = "One named remote cache. A profile may set a single field and inherit the rest.",
    // `remote:` with nothing after it loads as an entry that sets nothing.
    transform = crate::schema::empty_is_null
)]
pub struct RemoteCacheConfigPatch {
    /// The backend, by scheme: `http(s)://`, `memory://`, `file://`, or a
    /// scheme a configured plugin serves (e.g. `<scheme>://bucket/prefix`).
    /// Required once the profiles are merged.
    #[serde(default)]
    pub uri: Option<String>,
    /// Consult this cache on lookups. Default `true`.
    #[serde(default)]
    pub read: Option<bool>,
    /// Push to this cache on writes. Default `true`.
    #[serde(default)]
    pub write: Option<bool>,
    /// Max in-flight requests to this cache. Default 256.
    #[serde(default)]
    pub concurrency: Option<usize>,
    /// Passed to the cache's backend plugin as its `endpoint` option, e.g. the
    /// base URL of a compatible service on another host. See the plugin's
    /// docs (`heph tool plugin list`); core's own schemes take none.
    #[serde(default)]
    pub endpoint: Option<String>,
    /// Passed to the cache's backend plugin as its `region` option, e.g. the
    /// region to sign requests for. See the plugin's docs; core's own schemes
    /// take none.
    #[serde(default)]
    pub region: Option<String>,
    /// A credential target, e.g. `//auth:cache`, whose material signs this
    /// cache's requests. The cache's backend must accept the kind of material: a
    /// plugin backend declares its own kinds, and `http(s)://` takes a bearer
    /// token or a username and password. Fetched at the cache's first remote
    /// lookup. If it cannot be acquired, the cache is skipped for the run. But if
    /// a target that it needs fails to build, the build stops.
    #[serde(default)]
    pub credential: Option<String>,
}

impl RemoteCacheConfigPatch {
    /// Apply `other` on top of self. Each field present in `other` wins, and the
    /// rest are left untouched. So a profile can change `read`/`write` and
    /// inherit the base `uri`.
    fn merge(&mut self, other: RemoteCacheConfigPatch) {
        if other.uri.is_some() {
            self.uri = other.uri;
        }
        if other.read.is_some() {
            self.read = other.read;
        }
        if other.write.is_some() {
            self.write = other.write;
        }
        if other.concurrency.is_some() {
            self.concurrency = other.concurrency;
        }
        if other.endpoint.is_some() {
            self.endpoint = other.endpoint;
        }
        if other.region.is_some() {
            self.region = other.region;
        }
        if other.credential.is_some() {
            self.credential = other.credential;
        }
    }

    /// Finalize into a [`RemoteCacheConfig`], applying defaults for omitted
    /// fields. Errors if `uri` was never set across the base + any profiles.
    fn resolve(&self, name: &str) -> anyhow::Result<RemoteCacheConfig> {
        let uri = self
            .uri
            .clone()
            .with_context(|| format!("cache `{name}` is missing required `uri`"))?;
        Ok(RemoteCacheConfig {
            uri,
            read: self.read.unwrap_or(true),
            write: self.write.unwrap_or(true),
            concurrency: self.concurrency.unwrap_or(DEFAULT_CACHE_CONCURRENCY),
            endpoint: self.endpoint.clone(),
            region: self.region.clone(),
            credential: self.credential.clone(),
        })
    }
}

/// Durable local-cache tuning. `cache: { spillThresholdBytes: N }`.
#[derive(Debug, Deserialize, Default, Clone, Copy, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CacheConfig {
    /// Blobs strictly larger than this spill to plain files under
    /// `<home>/cache/blobs/` instead of being stored inline in the sqlite DB.
    /// Manifests always stay in sqlite. Omit to use the engine default.
    #[schemars(
        description = "Blobs strictly larger than this many bytes spill to plain files under \
                       `<home>/cache/blobs/` instead of being stored inline in the cache \
                       database. Omit for heph's default."
    )]
    #[serde(default)]
    pub spill_threshold_bytes: Option<u64>,
}

/// Scratch-cache policy (`scratch:` in `.hephconfig`).
///
/// A target declares what a scratch cache holds. This policy says which
/// **lineage** a run reads and writes. A scope names a lineage, and the usual
/// scope is the branch. Work done on one branch stays there, and a new branch
/// starts from the lineage of another instead of from nothing.
///
/// This is a policy of the repository or of its CI, so it is here and not in a
/// BUILD file. An override per target would let one BUILD file opt out of the
/// isolation that the repository configured.
#[derive(Debug, Deserialize, Clone, PartialEq, Eq, Default, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(
    description = "Scratch-cache policy: which lineage a run writes to (`scope`), and which \
                   lineages it may read from when its own has nothing (`restoreScopes`)."
)]
pub struct ScratchConfig {
    /// The lineage this run **writes** to. Supports `${git:branch}`, which heph
    /// resolves itself, so a developer gets one scope per branch with no other
    /// setup. CI overrides it with the name of the branch there.
    ///
    /// Empty (the default) means one shared lineage, which is right for a single
    /// long-lived branch.
    #[schemars(
        description = "The lineage this run writes to, e.g. `${git:branch}` (heph resolves the \
                       current branch). Omitted is one lineage shared by every run."
    )]
    #[serde(default)]
    pub scope: Option<String>,
    /// Lineages this run may **read** from when its own scope has nothing, tried
    /// in order. `["master"]` is the usual value. More levels work too, such as
    /// `feature` -> `develop` -> `master`.
    ///
    /// A run never writes to them. Without that isolation, scratch caches would
    /// not be safe in the CI of untrusted PRs.
    #[schemars(
        description = "Lineages this run may read from when its own `scope` has nothing, tried \
                       in order, e.g. `[master]`. A run never writes to them."
    )]
    #[serde(default)]
    #[schemars(transform = crate::schema::empty_is_null)]
    pub restore_scopes: Vec<String>,
    /// Copy the fallback lineage's directory into this scope on the first build
    /// after a scope change, instead of starting cold.
    ///
    /// The copy happens once per (slot, scope), and every later build in that
    /// scope benefits from it. Defaults to on. Without it, the first build on
    /// each new branch is cold, which is worse than having no scopes. Turn it off
    /// if a slot is large and the filesystem has no reflink.
    #[schemars(
        description = "On the first build in a new `scope`, start from a copy of the lineage \
                       it restores from instead of cold. Default `true`; turn it off when a \
                       scratch cache is large and the filesystem has no reflink."
    )]
    #[serde(default)]
    pub seed_on_fork: Option<bool>,
}

impl ConfigYaml {
    /// Whether anonymous usage telemetry is enabled. Opt-out: enabled unless the
    /// config explicitly sets `telemetry.enabled: false`.
    pub fn telemetry_enabled(&self) -> bool {
        self.telemetry.map(|t| t.enabled).unwrap_or(true)
    }

    /// Finalize the layered cache patches into resolved configs, applying field
    /// defaults. Errors if any cache never had its required `uri` set.
    pub fn resolved_caches(&self) -> anyhow::Result<BTreeMap<String, RemoteCacheConfig>> {
        self.caches
            .iter()
            .map(|(name, patch)| Ok((name.clone(), patch.resolve(name)?)))
            .collect()
    }

    /// [`merge`](Self::merge), but refuses an overlay that changes the unit of a
    /// resource pool. The profile loader uses this one.
    pub fn try_merge(&mut self, other: ConfigYaml) -> anyhow::Result<()> {
        self.resources.check_merge(&other.resources)?;
        self.merge(other);
        Ok(())
    }

    /// Apply `other` on top of `self`, in place: how a profile is laid over the
    /// base `.hephconfig` (see [`load_from_root`]).
    ///
    /// An optional field overrides only when it is present in `other`. `caches`
    /// merge by key and then by field, so a profile can change `read`/`write` and
    /// inherit the base `uri`. `resources` merge by pool and then by field.
    /// `network.caVariables` keeps the names of both, each once.
    /// `plugins` merge by identifier: a matching entry is replaced, and new ones
    /// are appended in order.
    pub fn merge(&mut self, other: ConfigYaml) {
        if other.version.is_some() {
            self.version = other.version;
        }
        if other.version_flavour.is_some() {
            self.version_flavour = other.version_flavour;
        }
        if other.home_dir.is_some() {
            self.home_dir = other.home_dir;
        }
        if other.mem_cache.is_some() {
            self.mem_cache = other.mem_cache;
        }
        if other.tmp_cache.is_some() {
            self.tmp_cache = other.tmp_cache;
        }
        if other.fuse.is_some() {
            self.fuse = other.fuse;
        }
        if other.lock.is_some() {
            self.lock = other.lock;
        }
        if other.fs.is_some() {
            self.fs = other.fs;
        }
        if other.cache.is_some() {
            self.cache = other.cache;
        }
        if other.telemetry.is_some() {
            self.telemetry = other.telemetry;
        }

        for (name, patch) in other.caches {
            self.caches.entry(name).or_default().merge(patch);
        }
        // This does not refuse a unit conflict; `try_merge` does.
        self.resources.merge(other.resources);
        if let Some(network) = other.network {
            self.network.get_or_insert_default().merge(network);
        }

        merge_plugins(&mut self.plugins, other.plugins);
    }
}

/// Merge `inc` plugin entries into `base` by `identifier`: an entry whose
/// identifier already exists replaces it in place; a new one is appended,
/// preserving order. Lets a profile override a plugin's options.
fn merge_plugins(base: &mut Vec<PluginSpec>, inc: Vec<PluginSpec>) {
    for entry in inc {
        match base.iter_mut().find(|e| e.identifier == entry.identifier) {
            Some(existing) => *existing = entry,
            None => base.push(entry),
        }
    }
}

/// Anonymous usage telemetry. `telemetry: { enabled: false }` opts out; omitting
/// the block (or the field) leaves telemetry on. No data here identifies a user:
/// only os/arch/version and aggregate run counters are ever reported.
#[derive(Debug, Deserialize, Clone, Copy, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TelemetryConfig {
    /// `false` turns anonymous usage telemetry off. Default `true`.
    #[serde(default = "default_telemetry_enabled")]
    pub enabled: bool,
}

fn default_telemetry_enabled() -> bool {
    true
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            enabled: default_telemetry_enabled(),
        }
    }
}

/// Filesystem-walk config shared across plugins. `fs: { skip: [dir, ...] }`.
/// Each `skip` entry is a directory path or a glob, relative to the workspace
/// root. The engine gives them to every plugin that walks the tree (the built-in
/// `fs` plugin, the buildfile/go providers), so every walk prunes the same
/// directories.
#[derive(Debug, Deserialize, Default, Clone, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(description = "Filesystem-walk settings shared by every plugin that walks the tree.")]
pub struct FsConfig {
    /// Root-relative directories and globs no tree walk enters: package
    /// discovery, `fs` globs and the Go provider alike.
    ///
    /// `.git` is always skipped too, and so is every directory named `.heph*`
    /// ([`HEPH_DIR_PREFIX`](crate::HEPH_DIR_PREFIX)). That name is reserved for
    /// heph's own state (the home, a leftover `.heph3`, tool caches such as
    /// `.heph-gocache`), so such a directory is never source. A `BUILD` file
    /// inside one is not a package, and an address in one does not resolve.
    #[schemars(
        description = "Root-relative directories and globs no tree walk enters: package \
                       discovery, `fs` globs and the Go provider alike. `.git` and every \
                       directory named `.heph*` are always skipped. The Go provider still \
                       builds a package in a skipped directory for one outside that imports \
                       it, if its files can be read: `vendor` leaves them readable, \
                       `vendor/**` hides them too."
    )]
    #[serde(default)]
    #[schemars(transform = crate::schema::empty_is_null)]
    pub skip: Vec<String>,
}

/// Byte limits for one in-memory cache store. Shared shape for `mem_cache`
/// (the local-cache mem tier) and `tmp_cache` (the tmp/uncacheable store).
#[derive(Debug, Deserialize, Clone, Copy, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
#[schemars(description = "Byte limits of one in-memory cache store. Both fields are required.")]
pub struct MemCacheConfig {
    /// The largest single entry the store keeps, in bytes.
    pub per_entry_bytes: usize,
    /// Total byte budget. For `mem_cache`, `0` disables the layer entirely; for
    /// `tmp_cache`, entries that would exceed it spill to the durable cache.
    #[schemars(
        description = "Total byte budget. Under `memCache`, `0` disables the tier; under \
                       `tmpCache`, an entry that would exceed it spills to the durable cache."
    )]
    pub capacity_bytes: u64,
}

/// The resolved decision about the FUSE overlay, independent of the YAML shape.
/// [`FuseConfig::mode`] returns it, and the managed-driver bridge acts on it
/// through the re-export in `hdriver_bridge::fuseconfig`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuseMode {
    /// Forced on. Probe must succeed; mount errors propagate.
    On,
    /// Forced off.
    Off,
    /// Engine decides per-target by walking inputs.
    Auto,
}

/// Sandbox FUSE-overlay mode. `fuse: { enabled: true | false | auto }`
/// selects mode explicitly. Omit `enabled` (or the entire `fuse:` block) to
/// default to off; FUSE is opt-in.
#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FuseConfig {
    /// `true`, `false`, or `auto` (decided per target from its inputs).
    /// Default off.
    #[serde(default)]
    pub enabled: Option<FuseEnabled>,
}

/// Tri-state config value. Parses YAML `true`, `false`, or `"auto"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FuseEnabled {
    On,
    Off,
    Auto,
}

impl<'de> serde::Deserialize<'de> for FuseEnabled {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error as DeError, Visitor};
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = FuseEnabled;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                write!(f, "true, false, or \"auto\"")
            }
            fn visit_bool<E: DeError>(self, v: bool) -> Result<FuseEnabled, E> {
                Ok(if v { FuseEnabled::On } else { FuseEnabled::Off })
            }
            fn visit_str<E: DeError>(self, v: &str) -> Result<FuseEnabled, E> {
                match v {
                    "auto" => Ok(FuseEnabled::Auto),
                    "true" | "on" => Ok(FuseEnabled::On),
                    "false" | "off" => Ok(FuseEnabled::Off),
                    other => Err(E::custom(format!(
                        "expected true/false/auto, got {other:?}"
                    ))),
                }
            }
        }
        d.deserialize_any(V)
    }
}

impl FuseConfig {
    /// Resolve the YAML config to the bridge's decision enum.
    pub fn mode(&self) -> FuseMode {
        match self.enabled {
            Some(FuseEnabled::On) => FuseMode::On,
            Some(FuseEnabled::Auto) => FuseMode::Auto,
            Some(FuseEnabled::Off) | None => FuseMode::Off,
        }
    }

    /// Whether FUSE is off (explicit `enabled: false` or omitted).
    pub fn is_off(&self) -> bool {
        matches!(self.mode(), FuseMode::Off)
    }

    /// Whether the config forces FUSE on.
    pub fn is_on(&self) -> bool {
        matches!(self.mode(), FuseMode::On)
    }
}

/// Execute-phase lock backend. `lock: { backend: fs | mem }`. Omit the block (or
/// `backend`) to default to the filesystem backend.
#[derive(Debug, Deserialize, Default, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct LockConfig {
    /// `fs` (default) or `mem`.
    #[serde(default)]
    pub backend: Option<LockBackendConfig>,
}

/// YAML spelling of the lock backend. Maps to `engine::LockBackend`.
#[derive(Debug, Deserialize, Clone, Copy, PartialEq, Eq, JsonSchema)]
#[serde(rename_all = "lowercase")]
#[schemars(description = "Execute-phase lock backend.")]
pub enum LockBackendConfig {
    /// Lock files under the heph home: shared with other heph processes.
    Fs,
    /// In-process locks: this process only.
    Mem,
}

/// One `plugins:` entry. In YAML the plugin source is given inline as one of
/// `builtin:` / `path:` / `url:` at the top of the entry, plus an optional
/// `options:` config map passed to construction:
///
/// ```yaml
/// plugins:
///   - builtin: buildfile
///     options: { patterns: [BUILD] }
///   - path: tools/plugin-go.json
///   - url: https://…/plugin-go.json
///     checksum: sha256:9f86d0…
/// ```
///
/// The source collapses to an internal [`PluginIdentifier`]; `identifier` is not
/// a YAML key.
///
/// `checksum` pins the *manifest* fetched from a `url:` source (format
/// `sha256:<hex>`), and a `url:` entry must have one. It is refused beside
/// `builtin:` and `path:`, which download no manifest. The manifest pins the
/// checksum of each asset in turn, so the config pins everything a `url:` plugin
/// downloads.
///
/// `remote_cache_writes: true` (on a `path:` entry only) keeps remote-cache
/// writes on although this plugin has a `local` asset, which no cache key
/// covers. Without it, such a plugin turns them off if it provides drivers or
/// runners, or the host of a plugin that does.
///
/// A `host:` key is refused: the manifest names the host each entry runs on,
/// never the user.
#[derive(Debug, Clone, PartialEq)]
pub struct PluginSpec {
    pub identifier: PluginIdentifier,
    pub options: Options,
    /// Expected checksum of the downloaded manifest (`sha256:<hex>`): required
    /// for `url:` sources, refused for the others.
    pub checksum: Option<String>,
    /// Keep remote-cache writes on although this plugin has a `local` asset. Only
    /// a `path:` entry may set it.
    pub remote_cache_writes: bool,
}

/// The message for a `url:` entry with no `checksum:`. It shows `url` redacted.
pub fn url_without_checksum_message(url: &str) -> String {
    let shown = hcore::redact::redact_url(url);
    format!(
        "plugins entry {shown} has no checksum; run heph tool plugin add {shown}, or copy the \
         checksum from the release's .sha256 file, or remove the entry"
    )
}

impl PluginSpec {
    /// The url of a `url:` entry with no checksum, which every such entry must
    /// have. Only [`load_lenient`] and [`load_from_root_lenient`] return such an
    /// entry, and no engine loads its plugin.
    pub fn url_without_checksum(&self) -> Option<&str> {
        match (&self.identifier, &self.checksum) {
            (PluginIdentifier::Url(url), None) => Some(url),
            _ => None,
        }
    }
}

// Handwritten so that the source key (builtin/path/url) is at the top of the
// entry beside `options`, and so that parsing refuses unknown keys and any
// number of source keys but one.
impl<'de> Deserialize<'de> for PluginSpec {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        let mut map: BTreeMap<String, serde_yaml::Value> = BTreeMap::deserialize(d)?;

        let options = match map.remove("options") {
            Some(v) => serde_yaml::from_value(v)
                .map_err(|e| D::Error::custom(format!("plugin `options`: {e}")))?,
            None => Options::default(),
        };

        let checksum = match map.remove("checksum") {
            Some(v) => Some(serde_yaml::from_value::<String>(v).map_err(|e| {
                D::Error::custom(format!("plugin `checksum` must be a string: {e}"))
            })?),
            None => None,
        };

        let remote_cache_writes = match map.remove("remote_cache_writes") {
            Some(v) => serde_yaml::from_value::<bool>(v).map_err(|e| {
                D::Error::custom(format!(
                    "plugin `remote_cache_writes` must be a boolean: {e}"
                ))
            })?,
            None => false,
        };

        if map.contains_key("host") {
            return Err(D::Error::custom(
                "plugin `host` is not a .hephconfig key: a plugin's manifest names the host each \
                 of its entries runs on",
            ));
        }

        let mut source: Option<PluginIdentifier> = None;
        for (key, value) in map {
            let id = match key.as_str() {
                "builtin" | "path" | "url" => {
                    let s: String = serde_yaml::from_value(value).map_err(|e| {
                        D::Error::custom(format!("plugin `{key}` must be a string: {e}"))
                    })?;
                    match key.as_str() {
                        "builtin" => PluginIdentifier::Builtin(s),
                        "path" => PluginIdentifier::Path(s),
                        _ => PluginIdentifier::Url(s),
                    }
                }
                other => {
                    return Err(D::Error::custom(format!(
                        "unknown plugin field `{other}` (expected \
                         builtin/path/url/options/checksum/remote_cache_writes)"
                    )));
                }
            };
            if source.replace(id).is_some() {
                return Err(D::Error::custom(
                    "plugin entry must set exactly one of builtin/path/url",
                ));
            }
        }

        let identifier = source
            .ok_or_else(|| D::Error::custom("plugin entry must set one of builtin/path/url"))?;
        // `checksum` pins a downloaded manifest, so it only applies to `url:`.
        // A missing one is not refused here but in `parse_strict`, because
        // `heph tool plugin add` must read a config without it.
        if checksum.is_some() && !matches!(identifier, PluginIdentifier::Url(_)) {
            return Err(D::Error::custom(
                "plugin `checksum` is only valid with a `url:` source",
            ));
        }
        // Only a `path:` manifest can load code from a `local` asset; on any
        // other entry the opt-in would mean nothing.
        if remote_cache_writes && !matches!(identifier, PluginIdentifier::Path(_)) {
            return Err(D::Error::custom(
                "plugin `remote_cache_writes` is only valid with a `path:` source: only a \
                 `path:` manifest can load a plugin from a `local` asset",
            ));
        }
        Ok(PluginSpec {
            identifier,
            options,
            checksum,
            remote_cache_writes,
        })
    }
}

/// What plugin to load: the `builtin:`/`path:`/`url:` source of an entry (see
/// [`PluginSpec`]).
/// - `builtin`: a compiled-in plugin by name (e.g. `buildfile`, `exec`).
/// - `path`: a local `plugin-*.json` manifest (relative to the workspace root).
/// - `url`: a remote `plugin-*.json` manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginIdentifier {
    Builtin(String),
    Path(String),
    Url(String),
}

/// Canonical filename of the per-workspace config, located at the repo root.
/// New workspaces should use this name.
pub const CONFIG_FILE_NAME: &str = ".hephconfig";

/// Migration filename written when porting a legacy repo into this version of
/// heph. While present it takes precedence over [`CONFIG_FILE_NAME`], so a repo
/// mid-migration runs against the ported config until the legacy file is removed.
pub const CONFIG_FILE_NAME_LEGACY: &str = ".hephconfig2";

/// Candidate config filenames in priority order. [`load_from_root`] and the root
/// discovery in [`get_root`] both use this list. The migration `.hephconfig2`
/// wins when both exist. The chosen name also decides the names of the profile
/// files (see [`load_with_profiles`]).
pub const CONFIG_FILE_NAMES: &[&str] = &[CONFIG_FILE_NAME_LEGACY, CONFIG_FILE_NAME];

/// Pick the config filename present at `root`, preferring the migration
/// [`CONFIG_FILE_NAME_LEGACY`] over the canonical [`CONFIG_FILE_NAME`]. Falls back
/// to [`CONFIG_FILE_NAME`] when neither exists so callers still get a sensible
/// path for error messages.
pub fn config_file_name_at(root: &Path) -> &'static str {
    CONFIG_FILE_NAMES
        .iter()
        .copied()
        .find(|name| root.join(name).exists())
        .unwrap_or(CONFIG_FILE_NAME)
}

/// Env var naming the comma-separated list of config profiles to layer on top of
/// the base config, in order. See [`load_from_root`].
pub const PROFILES_ENV: &str = "HEPH_PROFILES";

/// Profiles requested via `HEPH_PROFILES`, in order. Empty/whitespace entries are
/// dropped, so `HEPH_PROFILES=a,,b ` yields `["a", "b"]`.
///
/// Public so that the self-upgrade check can read the environment once, at its
/// entry, and pass the profile list as an argument. Its tests then do not touch
/// the process environment.
pub fn profiles_from_env() -> Vec<String> {
    std::env::var(PROFILES_ENV)
        .ok()
        .map(|v| {
            v.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Load the workspace config from `<root>/.hephconfig2` when present (the
/// migration file), otherwise the canonical `<root>/.hephconfig`, then layer each
/// profile named in `HEPH_PROFILES` on top.
///
/// Profiles apply in the order listed: `HEPH_PROFILES=a,b` loads the base config,
/// then applies `a<suffix>`, then `b<suffix>`, each merged over the accumulated
/// config via [`ConfigYaml::try_merge`] (so e.g. a cache entry is overridden by
/// its key). The suffix is the name of the base file that was chosen, so a legacy
/// `.hephconfig2` workspace gets `a.hephconfig2` profiles. A named profile file
/// that is missing or invalid is a hard error.
pub fn load_from_root(root: &Path) -> anyhow::Result<ConfigYaml> {
    load_with_profiles(root, &profiles_from_env())
}

/// Core of [`load_from_root`], with the profile list passed in so it can be
/// exercised without touching the process environment.
fn load_with_profiles(root: &Path, profiles: &[impl AsRef<str>]) -> anyhow::Result<ConfigYaml> {
    load_layered(root, profiles, parse_strict, ConfigYaml::try_merge)
}

/// [`load_from_root`] that keeps a `url:` entry with no checksum, which older
/// hephs allowed. `heph tool plugin add` and `list` use it, because a user
/// repairs such a config with them. The telemetry opt-out uses it too. A build
/// refuses such a config.
pub fn load_from_root_lenient(root: &Path) -> anyhow::Result<ConfigYaml> {
    load_layered(
        root,
        &profiles_from_env(),
        parse_yaml,
        ConfigYaml::try_merge,
    )
}

/// The version pin alone, parsed **leniently**: every other key is skipped, even
/// one that is unknown to this binary or malformed for it.
///
/// The self-upgrade check reads this before the engine starts, to decide *which
/// binary should be running*. The full [`ConfigYaml`] cannot serve for that. It
/// is `deny_unknown_fields`, because a typo in a key must be an error, and the
/// binary that reads the pin may not understand a config written for the pinned
/// version:
///
/// - **Upgrade**: the workspace pins version N and uses a key that N introduced.
///   N-1 cannot parse it, but N-1 has to read the pin to hand over to N.
/// - **Downgrade**: the workspace pins N-1 and uses a key that N *dropped*. The
///   running N cannot parse it, but N has to hand over to N-1.
///
/// So this struct knows only `version` and `versionFlavour`. Once the right
/// binary is running, any command that builds the engine loads the config in full
/// and reports what it does not understand.
///
/// These two fields are a **frozen wire contract**. Every heph that will ever run
/// against this workspace has to read them, so they must stay plain YAML strings.
/// With another type (a mapping, say), older binaries fail at startup and cannot
/// upgrade.
#[derive(Debug, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct VersionPin {
    /// See [`ConfigYaml::version`].
    #[serde(default)]
    pub version: Option<String>,
    /// See [`ConfigYaml::version_flavour`].
    #[serde(default)]
    pub version_flavour: Option<String>,
}

impl VersionPin {
    /// Apply `other` on top of `self`: each field present in `other` wins. It must
    /// match [`ConfigYaml::merge`] for these two fields, so that a profile pins
    /// the same version for the lenient loader and the full one.
    pub fn merge(&mut self, other: VersionPin) {
        if other.version.is_some() {
            self.version = other.version;
        }
        if other.version_flavour.is_some() {
            self.version_flavour = other.version_flavour;
        }
    }
}

/// Read just the version pin from the workspace, with the same base-file choice
/// and profile layering as [`load_from_root`]. [`VersionPin`] says why this
/// lenient path exists.
///
/// `profiles` is an argument (callers use [`profiles_from_env`]), so tests of the
/// self-upgrade do not touch the process environment.
pub fn load_version_pin(root: &Path, profiles: &[impl AsRef<str>]) -> anyhow::Result<VersionPin> {
    load_layered(
        root,
        profiles,
        parse_yaml,
        |pin: &mut VersionPin, overlay| {
            pin.merge(overlay);
            Ok(())
        },
    )
}

/// The file of each profile, in order. `base_name` has the leading dot, so it
/// is `<profile>.hephconfig` (or `<profile>.hephconfig2` for a legacy
/// workspace).
fn profile_files(base_name: &str, profiles: &[impl AsRef<str>]) -> impl Iterator<Item = String> {
    (profiles.iter()).map(move |profile| format!("{}{base_name}", profile.as_ref()))
}

/// The names of the files that make up the config at `root`, each once: the
/// base file, then the profiles' in the order [`load_from_root`] applies them.
pub fn layer_files(root: &Path, profiles: &[impl AsRef<str>]) -> Vec<String> {
    let base_name = config_file_name_at(root);
    let mut files = vec![base_name.to_owned()];
    for file in profile_files(base_name, profiles) {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files
}

/// The files of [`layer_files`] that have a `plugins:` entry for `url`. Several
/// can have one, since a profile overrides an entry by repeating its url. A file
/// that does not load is left out.
pub fn files_with_plugin_url(root: &Path, profiles: &[impl AsRef<str>], url: &str) -> Vec<String> {
    let mut files = layer_files(root, profiles);
    files.retain(|file| {
        load_lenient(&root.join(file)).is_ok_and(|config| {
            (config.plugins.iter())
                .any(|p| matches!(&p.identifier, PluginIdentifier::Url(u) if u == url))
        })
    });
    files
}

/// Layers the profiles over the base file. The full config loader and the lenient
/// [`VersionPin`] one share it, so they always agree on *which* files make up the
/// config and in what order they apply. `parse` reads one file, and `merge`
/// applies an overlay.
fn load_layered<T: Default>(
    root: &Path,
    profiles: &[impl AsRef<str>],
    parse: fn(&[u8]) -> anyhow::Result<T>,
    merge: fn(&mut T, T) -> anyhow::Result<()>,
) -> anyhow::Result<T> {
    let base_name = config_file_name_at(root);
    let mut cfg: T = load_file(&root.join(base_name), parse)?;
    for file_name in profile_files(base_name, profiles) {
        tracing::debug!(file = %file_name, "applying config profile");
        let overlay: T = load_file(&root.join(&file_name), parse)
            .with_context(|| format!("loading config profile {file_name}"))?;
        merge(&mut cfg, overlay).with_context(|| format!("applying config profile {file_name}"))?;
    }
    Ok(cfg)
}

pub fn load(path: &Path) -> anyhow::Result<ConfigYaml> {
    load_file(path, parse_strict)
}

/// [`load`], but keeps a `url:` entry with no checksum, as
/// [`load_from_root_lenient`] does.
pub fn load_lenient(path: &Path) -> anyhow::Result<ConfigYaml> {
    load_file(path, parse_yaml)
}

fn load_file<T: Default>(path: &Path, parse: fn(&[u8]) -> anyhow::Result<T>) -> anyhow::Result<T> {
    let bytes =
        std::fs::read(path).with_context(|| format!("reading config file {}", path.display()))?;
    if bytes.is_empty() {
        return Ok(T::default());
    }
    parse(&bytes).with_context(|| format!("parsing YAML config {}", path.display()))
}

/// serde's error for an unknown key lists every expected key, so the user can
/// pick the right name. No code may read the text of that error.
fn parse_yaml<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> anyhow::Result<T> {
    Ok(serde_yaml::from_slice(bytes)?)
}

/// The config of one file. A `url:` entry with no checksum is refused. Any other
/// error in the file is reported first.
pub(crate) fn parse_strict(bytes: &[u8]) -> anyhow::Result<ConfigYaml> {
    let config: ConfigYaml = parse_yaml(bytes)?;
    match (config.plugins.iter()).find_map(PluginSpec::url_without_checksum) {
        Some(url) => anyhow::bail!(url_without_checksum_message(url)),
        None => Ok(config),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{decode_opt, deny_unknown};

    #[test]
    fn parses_full_example() {
        let yaml = r#"
homeDir: .heph2
memCache:
  perEntryBytes: 16384
  capacityBytes: 67108864
tmpCache:
  perEntryBytes: 1048576
  capacityBytes: 134217728
plugins:
  - builtin: buildfile
    options:
      patterns:
        - BUILD2
        - "*.BUILD2"
  - builtin: exec
    options:
      path:
        - /usr/sbin
        - /usr/bin
  - path: .heph3/plugin-go.json
    options:
      gotool: //tools/heph:go
"#;
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".heph2")));
        let mc = cfg.mem_cache.expect("mem_cache present");
        assert_eq!(mc.per_entry_bytes, 16384);
        assert_eq!(mc.capacity_bytes, 67108864);
        let tc = cfg.tmp_cache.expect("tmp_cache present");
        assert_eq!(tc.per_entry_bytes, 1048576);
        assert_eq!(tc.capacity_bytes, 134217728);
        assert_eq!(cfg.plugins.len(), 3);
        assert_eq!(
            cfg.plugins[0].identifier,
            PluginIdentifier::Builtin("buildfile".into())
        );
        let patterns: Vec<String> = decode_opt(&cfg.plugins[0].options, "buildfile", "patterns")
            .expect("decode")
            .expect("present");
        assert_eq!(patterns, vec!["BUILD2".to_string(), "*.BUILD2".to_string()]);
        assert_eq!(
            cfg.plugins[2].identifier,
            PluginIdentifier::Path(".heph3/plugin-go.json".into())
        );
    }

    #[test]
    fn parses_version_field() {
        let cfg: ConfigYaml = serde_yaml::from_str("version: v1.2.3\n").expect("parse");
        assert_eq!(cfg.version.as_deref(), Some("v1.2.3"));
    }

    #[test]
    fn version_omitted_is_none() {
        let cfg: ConfigYaml = serde_yaml::from_str("homeDir: .heph3\n").expect("parse");
        assert!(cfg.version.is_none());
    }

    #[test]
    fn parses_version_flavour_field() {
        let cfg: ConfigYaml = serde_yaml::from_str("versionFlavour: debug\n").expect("parse");
        assert_eq!(cfg.version_flavour.as_deref(), Some("debug"));
    }

    #[test]
    fn version_flavour_omitted_is_none() {
        let cfg: ConfigYaml = serde_yaml::from_str("homeDir: .heph3\n").expect("parse");
        assert!(cfg.version_flavour.is_none());
    }

    #[test]
    fn merge_overrides_version_flavour_only_when_present() {
        let mut base: ConfigYaml =
            serde_yaml::from_str("versionFlavour: debug\n").expect("parse base");
        let overlay: ConfigYaml = serde_yaml::from_str("homeDir: .prof\n").expect("parse overlay");
        base.merge(overlay);
        assert_eq!(base.version_flavour.as_deref(), Some("debug"));

        let overlay2: ConfigYaml =
            serde_yaml::from_str("versionFlavour: \"\"\n").expect("parse o2");
        base.merge(overlay2);
        assert_eq!(base.version_flavour.as_deref(), Some(""));
    }

    #[test]
    fn merge_overrides_version_only_when_present() {
        let mut base: ConfigYaml = serde_yaml::from_str("version: v1.0.0\n").expect("parse base");
        // Overlay without `version` leaves the base pin untouched.
        let overlay: ConfigYaml = serde_yaml::from_str("homeDir: .prof\n").expect("parse overlay");
        base.merge(overlay);
        assert_eq!(base.version.as_deref(), Some("v1.0.0"));

        // Overlay with `version` wins.
        let overlay2: ConfigYaml = serde_yaml::from_str("version: v2.0.0\n").expect("parse o2");
        base.merge(overlay2);
        assert_eq!(base.version.as_deref(), Some("v2.0.0"));
    }

    #[test]
    fn parses_cache_spill_threshold() {
        let yaml = "cache:\n  spillThresholdBytes: 104857600\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let c = cfg.cache.expect("cache present");
        assert_eq!(c.spill_threshold_bytes, Some(104857600));
    }

    #[test]
    fn cache_config_omitted_is_none() {
        let cfg: ConfigYaml = serde_yaml::from_str("homeDir: .heph3\n").expect("parse");
        assert!(cfg.cache.is_none());
    }

    #[test]
    fn rejects_unknown_cache_field() {
        let err = serde_yaml::from_str::<ConfigYaml>("cache:\n  bogus: 1\n").expect_err("reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn parses_named_caches() {
        let yaml = r#"
caches:
  remote:
    uri: objstore://my-bucket/heph
    read: true
    write: false
  local:
    uri: file:///tmp/heph-cache
"#;
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(cfg.caches.len(), 2);
        let caches = cfg.resolved_caches().expect("resolve");
        let remote = caches.get("remote").expect("remote present");
        assert_eq!(remote.uri, "objstore://my-bucket/heph");
        assert!(remote.read);
        assert!(!remote.write);
        // read/write/concurrency default when omitted.
        let local = caches.get("local").expect("local present");
        assert!(local.read);
        assert!(local.write);
        assert_eq!(local.concurrency, DEFAULT_CACHE_CONCURRENCY);
    }

    #[test]
    fn cache_concurrency_is_configurable() {
        let yaml = "caches:\n  c:\n    uri: objstore://b/p\n    concurrency: 32\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let caches = cfg.resolved_caches().expect("resolve");
        assert_eq!(caches.get("c").expect("present").concurrency, 32);
    }

    #[test]
    fn cache_endpoint_and_region_are_configurable() {
        // A compatible service on another host: the uri still names the bucket
        // and prefix, and the endpoint names the host.
        let yaml = concat!(
            "caches:\n",
            "  remote:\n",
            "    uri: objstore://my-bucket/heph\n",
            "    endpoint: https://accountid.store.example\n",
            "    region: auto\n",
        );
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let caches = cfg.resolved_caches().expect("resolve");
        let remote = caches.get("remote").expect("present");
        assert_eq!(
            remote.endpoint.as_deref(),
            Some("https://accountid.store.example")
        );
        assert_eq!(remote.region.as_deref(), Some("auto"));
    }

    #[test]
    fn a_cache_names_its_credential_and_a_profile_can_patch_it() {
        let mut base: ConfigYaml = serde_yaml::from_str(concat!(
            "caches:\n",
            "  remote:\n",
            "    uri: https://cache.example.com/heph\n",
            "    credential: //auth:cache\n",
        ))
        .expect("parse base");
        assert_eq!(
            base.resolved_caches().expect("resolve")["remote"]
                .credential
                .as_deref(),
            Some("//auth:cache")
        );
        let overlay: ConfigYaml =
            serde_yaml::from_str("caches:\n  remote:\n    credential: //auth:ci\n")
                .expect("parse overlay");
        base.merge(overlay);
        let caches = base.resolved_caches().expect("resolve");
        let remote = caches.get("remote").expect("present");
        assert_eq!(remote.uri, "https://cache.example.com/heph");
        assert_eq!(remote.credential.as_deref(), Some("//auth:ci"));
    }

    #[test]
    fn cache_endpoint_and_region_default_to_unset() {
        let cfg: ConfigYaml =
            serde_yaml::from_str("caches:\n  c:\n    uri: objstore://b/p\n").expect("parse");
        let caches = cfg.resolved_caches().expect("resolve");
        let c = caches.get("c").expect("present");
        assert_eq!(c.endpoint, None);
        assert_eq!(c.region, None);
    }

    #[test]
    fn resolved_caches_errors_on_missing_uri() {
        // A cache that only ever sets read/write (no base uri) cannot resolve.
        let cfg: ConfigYaml =
            serde_yaml::from_str("caches:\n  c:\n    read: false\n").expect("parse");
        let err = cfg.resolved_caches().expect_err("must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("`c`") && msg.contains("uri"), "{msg}");
    }

    #[test]
    fn caches_omitted_is_empty() {
        let cfg: ConfigYaml = serde_yaml::from_str("homeDir: .heph3\n").expect("parse");
        assert!(cfg.caches.is_empty());
    }

    /// A cache's URI and endpoint may hold a password. The error of a config
    /// that does not parse never quotes it, and neither does the debug output of
    /// one that does.
    #[test]
    fn a_cache_is_never_shown_with_its_uris_secrets() {
        let uri = "https://SECRETu:SECRETp@h/p?k=SECRETq";
        // A likely mistake: the URI where the entry, or the map, belongs.
        for yaml in [
            format!("caches: {{ corp: \"{uri}\" }}\n"),
            format!("caches: \"{uri}\"\n"),
        ] {
            let e = serde_yaml::from_str::<ConfigYaml>(&yaml).expect_err("no cache");
            let text = format!("{e} {e:?}");
            assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
            assert!(text.contains("`uri`"), "{text}");
        }

        let cfg: ConfigYaml = serde_yaml::from_str(&format!(
            "caches:\n  corp:\n    uri: {uri}\n    endpoint: {uri}\n"
        ))
        .expect("parse");
        let resolved = cfg.resolved_caches().expect("resolve");
        for text in [format!("{cfg:?}"), format!("{resolved:?}")] {
            assert!(!text.to_ascii_uppercase().contains("SECRET"), "{text}");
            assert!(text.contains("corp") && text.contains("https://h/p"));
        }
    }

    #[test]
    fn rejects_unknown_cache_entry_field() {
        let yaml = "caches:\n  r:\n    uri: memory:///r\n    bogus: 1\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn parses_fs_skip() {
        // `skip` mixes literal dirs and glob patterns.
        let yaml = "fs:\n  skip: [vendor, \"**/node_modules/**\"]\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let fs = cfg.fs.expect("fs config present");
        assert_eq!(
            fs.skip,
            vec!["vendor".to_string(), "**/node_modules/**".to_string()]
        );
    }

    #[test]
    fn fs_config_defaults_absent() {
        let cfg: ConfigYaml = serde_yaml::from_str("homeDir: .heph3\n").expect("parse");
        assert!(cfg.fs.is_none());
    }

    #[test]
    fn rejects_unknown_fs_field() {
        let err = serde_yaml::from_str::<ConfigYaml>("fs:\n  bogus: 1\n").expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn empty_file_is_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".hephconfig2");
        std::fs::write(&path, b"").expect("write");
        let cfg = load(&path).expect("load");
        assert!(cfg.home_dir.is_none());
        assert!(cfg.plugins.is_empty());
        assert!(cfg.version_flavour.is_none());
    }

    #[test]
    fn rejects_unknown_top_level_field() {
        let yaml = "bogus: 1\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn deny_unknown_errors_on_extra_keys() {
        let mut opts = Options::new();
        opts.insert("foo".to_string(), serde_yaml::Value::Bool(true));
        let err = deny_unknown("test", &opts, &["bar"]).expect_err("must error");
        let msg = err.to_string();
        assert!(msg.contains("unknown option `foo`"), "{msg}");
        assert!(msg.contains("allowed: bar"), "{msg}");
    }

    #[test]
    fn deny_unknown_passes_on_allowed_keys() {
        let mut opts = Options::new();
        opts.insert("bar".to_string(), serde_yaml::Value::Bool(true));
        deny_unknown("test", &opts, &["bar", "baz"]).expect("ok");
    }

    #[test]
    fn fuse_config_enabled_true() {
        let yaml = "fuse:\n  enabled: true\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let f = cfg.fuse.expect("fuse present");
        assert_eq!(f.mode(), FuseMode::On);
    }

    #[test]
    fn fuse_config_enabled_false() {
        let yaml = "fuse:\n  enabled: false\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let f = cfg.fuse.expect("fuse present");
        assert_eq!(f.mode(), FuseMode::Off);
    }

    #[test]
    fn fuse_config_defaults_when_omitted() {
        let yaml = "fuse: {}\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let f = cfg.fuse.expect("fuse present");
        assert_eq!(f.mode(), FuseMode::Off);
        assert!(f.is_off());
        assert!(!f.is_on());
    }

    #[test]
    fn fuse_config_rejects_unknown_field() {
        let yaml = "fuse:\n  bogus: 1\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn fuse_config_enabled_auto() {
        let yaml = "fuse:\n  enabled: auto\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let f = cfg.fuse.expect("fuse present");
        assert_eq!(f.mode(), FuseMode::Auto);
        assert!(!f.is_off());
        assert!(!f.is_on());
    }

    #[test]
    fn fuse_config_enabled_rejects_unknown_string() {
        let yaml = "fuse:\n  enabled: maybe\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("maybe"), "{err}");
    }

    #[test]
    fn fuse_config_default_struct_is_off() {
        let f = FuseConfig::default();
        assert_eq!(f.mode(), FuseMode::Off);
        assert!(f.is_off());
    }

    #[test]
    fn lock_config_backend_mem() {
        let yaml = "lock:\n  backend: mem\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        let l = cfg.lock.expect("lock present");
        assert_eq!(l.backend, Some(LockBackendConfig::Mem));
    }

    #[test]
    fn lock_config_backend_fs() {
        let yaml = "lock:\n  backend: fs\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(
            cfg.lock.expect("lock present").backend,
            Some(LockBackendConfig::Fs)
        );
    }

    #[test]
    fn lock_config_omitted_is_none() {
        let yaml = "plugins: []\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert!(cfg.lock.is_none());
    }

    #[test]
    fn lock_config_rejects_unknown_backend() {
        let yaml = "lock:\n  backend: sqlite\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("sqlite"), "{err}");
    }

    #[test]
    fn lock_config_rejects_unknown_field() {
        let yaml = "lock:\n  bogus: 1\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn telemetry_defaults_enabled_when_omitted() {
        // Telemetry is opt-out: with no `telemetry:` block it stays on.
        let cfg: ConfigYaml = serde_yaml::from_str("plugins: []\n").expect("parse");
        assert!(cfg.telemetry.is_none());
        assert!(cfg.telemetry_enabled());
    }

    #[test]
    fn telemetry_can_be_disabled() {
        let cfg: ConfigYaml =
            serde_yaml::from_str("telemetry:\n  enabled: false\n").expect("parse");
        assert!(!cfg.telemetry_enabled());
    }

    #[test]
    fn telemetry_empty_block_defaults_enabled() {
        let cfg: ConfigYaml = serde_yaml::from_str("telemetry: {}\n").expect("parse");
        assert!(cfg.telemetry_enabled());
    }

    #[test]
    fn telemetry_rejects_unknown_field() {
        let yaml = "telemetry:\n  bogus: 1\n";
        let err = serde_yaml::from_str::<ConfigYaml>(yaml).expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn merge_overrides_caches_by_key() {
        let mut base: ConfigYaml = serde_yaml::from_str(
            "caches:\n  a:\n    uri: objstore://base/a\n  b:\n    uri: objstore://base/b\n",
        )
        .expect("parse base");
        let overlay: ConfigYaml = serde_yaml::from_str(
            "caches:\n  b:\n    uri: objstore://prof/b\n  c:\n    uri: objstore://prof/c\n",
        )
        .expect("parse overlay");

        base.merge(overlay);

        let caches = base.resolved_caches().expect("resolve");
        assert_eq!(caches.len(), 3);
        // Untouched key keeps its base value.
        assert_eq!(caches.get("a").expect("a").uri, "objstore://base/a");
        // Shared key's uri is overridden by the overlay.
        assert_eq!(caches.get("b").expect("b").uri, "objstore://prof/b");
        // New key is added.
        assert_eq!(caches.get("c").expect("c").uri, "objstore://prof/c");
    }

    #[test]
    fn merge_deep_merges_cache_endpoint_and_region() {
        // A profile can re-point a cache at a different compatible service
        // (e.g. a local MinIO) while inheriting the base bucket and prefix.
        let mut base: ConfigYaml = serde_yaml::from_str(concat!(
            "caches:\n",
            "  remote:\n",
            "    uri: objstore://bucket/heph\n",
            "    endpoint: https://accountid.store.example\n",
            "    region: auto\n",
        ))
        .expect("parse base");
        let overlay: ConfigYaml =
            serde_yaml::from_str("caches:\n  remote:\n    endpoint: http://localhost:9000\n")
                .expect("parse overlay");

        base.merge(overlay);

        let caches = base.resolved_caches().expect("resolve");
        let remote = caches.get("remote").expect("present");
        assert_eq!(remote.uri, "objstore://bucket/heph");
        assert_eq!(remote.endpoint.as_deref(), Some("http://localhost:9000"));
        // Untouched by the overlay, so the base value survives.
        assert_eq!(remote.region.as_deref(), Some("auto"));
    }

    #[test]
    fn merge_deep_merges_cache_fields() {
        // The base sets only uri, and the profile sets only write.
        let mut base: ConfigYaml =
            serde_yaml::from_str("caches:\n  remote:\n    uri: objstore://base/remote\n")
                .expect("parse base");
        let overlay: ConfigYaml =
            serde_yaml::from_str("caches:\n  remote:\n    write: false\n").expect("parse overlay");

        base.merge(overlay);

        let remote = base
            .resolved_caches()
            .expect("resolve")
            .remove("remote")
            .expect("remote present");
        // uri inherited from base, write patched by profile, read still default.
        assert_eq!(remote.uri, "objstore://base/remote");
        assert!(remote.read);
        assert!(!remote.write);
    }

    #[test]
    fn merge_overrides_scalars_only_when_present() {
        let mut base: ConfigYaml =
            serde_yaml::from_str("homeDir: .base\nlock:\n  backend: fs\n").expect("parse base");
        // The overlay sets homeDir but omits lock, so lock must survive.
        let overlay: ConfigYaml = serde_yaml::from_str("homeDir: .prof\n").expect("parse overlay");

        base.merge(overlay);

        assert_eq!(base.home_dir.as_deref(), Some(Path::new(".prof")));
        assert_eq!(
            base.lock.expect("lock survives").backend,
            Some(LockBackendConfig::Fs)
        );
    }

    #[test]
    fn merge_plugins_by_identity() {
        let mut base: ConfigYaml = serde_yaml::from_str(
            "plugins:\n  - builtin: buildfile\n    options:\n      patterns: [BUILD]\n  - builtin: go\n",
        )
        .expect("parse base");
        let overlay: ConfigYaml = serde_yaml::from_str(
            "plugins:\n  - builtin: buildfile\n    options:\n      patterns: [BUILD2]\n  - builtin: rust\n",
        )
        .expect("parse overlay");

        base.merge(overlay);

        // buildfile is replaced, go is kept, rust is appended, in that order.
        let ids: Vec<PluginIdentifier> =
            base.plugins.iter().map(|p| p.identifier.clone()).collect();
        assert_eq!(
            ids,
            vec![
                PluginIdentifier::Builtin("buildfile".into()),
                PluginIdentifier::Builtin("go".into()),
                PluginIdentifier::Builtin("rust".into()),
            ]
        );
        let patterns: Vec<String> = decode_opt(&base.plugins[0].options, "buildfile", "patterns")
            .expect("decode")
            .expect("present");
        assert_eq!(patterns, vec!["BUILD2".to_string()]);
    }

    #[test]
    fn load_with_profiles_layers_in_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join(".hephconfig"),
            "homeDir: .base\ncaches:\n  shared:\n    uri: objstore://base/shared\n",
        )
        .expect("write base");
        std::fs::write(
            root.join("a.hephconfig"),
            "caches:\n  shared:\n    uri: objstore://a/shared\n",
        )
        .expect("write a");
        std::fs::write(
            root.join("b.hephconfig"),
            "homeDir: .b\ncaches:\n  shared:\n    uri: objstore://b/shared\n",
        )
        .expect("write b");

        let cfg = load_with_profiles(root, &["a", "b"]).expect("load");

        // Last profile wins per key / scalar.
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".b")));
        let caches = cfg.resolved_caches().expect("resolve");
        assert_eq!(
            caches.get("shared").expect("shared").uri,
            "objstore://b/shared"
        );
    }

    /// Only the files that make up the config are searched, each once. A file that
    /// does not load is left out.
    #[test]
    fn files_with_plugin_url_follows_the_layers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |file: &str, text: &str| {
            std::fs::write(dir.path().join(file), text).expect("write");
        };
        let sum = "0".repeat(64);
        let pin = format!("plugins:\n- url: https://x/m.json\n  checksum: sha256:{sum}\n");
        write(".hephconfig", &pin);
        write("a.hephconfig", "homeDir: .a\n");
        write("b.hephconfig", &pin);
        write("c.hephconfig", &format!("{pin}nope: 1\n"));

        let files = |profiles: &[&str], url| files_with_plugin_url(dir.path(), profiles, url);
        let url = "https://x/m.json";
        assert_eq!(files(&[], url), [".hephconfig"]);
        assert_eq!(
            files(&["b", "a", "c", "b"], url),
            [".hephconfig", "b.hephconfig"]
        );
        assert!(files(&["b"], "https://x/m").is_empty());

        write(".hephconfig2", "homeDir: .b\n");
        write("b.hephconfig2", &pin);
        assert_eq!(files(&["b"], url), ["b.hephconfig2"]);
    }

    #[test]
    fn load_with_profiles_no_profiles_is_base() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "homeDir: .base\n").expect("write base");

        let cfg = load_with_profiles(root, &[] as &[&str]).expect("load");
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".base")));
    }

    #[test]
    fn load_with_profiles_missing_profile_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "homeDir: .base\n").expect("write base");

        let err = load_with_profiles(root, &["missing"]).expect_err("must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("missing.hephconfig"), "{msg}");
    }

    #[test]
    fn version_layered_by_profile() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "version: v1.0.0\n").expect("write base");
        std::fs::write(root.join("ci.hephconfig"), "version: v2.0.0\n").expect("write profile");

        let cfg = load_with_profiles(root, &["ci"]).expect("load");
        assert_eq!(cfg.version.as_deref(), Some("v2.0.0"));
    }

    #[test]
    fn config_file_name_prefers_legacy_then_canonical() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();

        // Neither present: fall back to the canonical name for error paths.
        assert_eq!(config_file_name_at(root), ".hephconfig");

        // Only canonical present: pick it.
        std::fs::write(root.join(".hephconfig"), "homeDir: .canonical\n").expect("write canonical");
        assert_eq!(config_file_name_at(root), ".hephconfig");

        // Both present: the migration `.hephconfig2` wins.
        std::fs::write(root.join(".hephconfig2"), "homeDir: .legacy\n").expect("write legacy");
        assert_eq!(config_file_name_at(root), ".hephconfig2");
    }

    #[test]
    fn load_from_canonical_config_when_legacy_absent() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "homeDir: .canonical\n").expect("write canonical");

        let cfg = load_with_profiles(root, &[] as &[&str]).expect("load");
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".canonical")));
    }

    #[test]
    fn load_prefers_legacy_when_both_present() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "homeDir: .canonical\n").expect("write canonical");
        std::fs::write(root.join(".hephconfig2"), "homeDir: .legacy\n").expect("write legacy");

        let cfg = load_with_profiles(root, &[] as &[&str]).expect("load");
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".legacy")));
    }

    #[test]
    fn legacy_base_uses_legacy_profile_suffix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig2"), "homeDir: .base\n").expect("write base");
        // Profile must follow the chosen base name: `.hephconfig2`, not `.hephconfig`.
        std::fs::write(root.join("a.hephconfig2"), "homeDir: .a\n").expect("write a");

        let cfg = load_with_profiles(root, &["a"]).expect("load");
        assert_eq!(cfg.home_dir.as_deref(), Some(Path::new(".a")));
    }

    // The lenient loader of the version pin. With it, the running binary can
    // always find out *which* binary should be running, even when it cannot parse
    // the rest of the config (see [`VersionPin`]).

    #[test]
    fn version_pin_ignores_fields_this_binary_does_not_know() {
        // This binary knows no key below `version`/`versionFlavour`: an unknown
        // top-level key, an unknown key nested inside a block it *does* know, and
        // an unknown key in a plugin entry (whose handwritten deserializer
        // refuses unknown keys on its own).
        let yaml = r#"
version: v2.0.0
versionFlavour: debug
fromTheFuture:
  deeply:
    nested: [1, 2, {a: b}]
cache:
  aKeyThisBinaryDropped: 1
plugins:
  - builtin: buildfile
    futureKnob: true
"#;
        // Read through the strict shape, this config would block the upgrade.
        assert!(
            serde_yaml::from_str::<ConfigYaml>(yaml).is_err(),
            "fixture must be rejected by the strict shape, else it proves nothing"
        );

        let pin: VersionPin = serde_yaml::from_str(yaml).expect("pin parses leniently");
        assert_eq!(pin.version.as_deref(), Some("v2.0.0"));
        assert_eq!(pin.version_flavour.as_deref(), Some("debug"));
    }

    #[test]
    fn version_pin_absent_fields_are_none() {
        let pin: VersionPin = serde_yaml::from_str("fromTheFuture: 1\n").expect("parse");
        assert_eq!(pin, VersionPin::default());
    }

    #[test]
    fn version_pin_reads_the_same_keys_as_the_full_config() {
        // `VersionPin` repeats two of `ConfigYaml`'s fields, and the compiler does
        // not tie them together. If one is renamed on `ConfigYaml` alone, the pin
        // loader silently reads `None`, self-upgrade does nothing, and the
        // workspace stays on the wrong binary. Parsing one document through both
        // shapes makes that fail here.
        let yaml = "version: v1.2.3\nversionFlavour: debug\n";
        let full: ConfigYaml = serde_yaml::from_str(yaml).expect("full parse");
        let pin: VersionPin = serde_yaml::from_str(yaml).expect("pin parse");

        assert_eq!(pin.version, full.version);
        assert_eq!(pin.version_flavour, full.version_flavour);
        assert_eq!(pin.version.as_deref(), Some("v1.2.3"));
        assert_eq!(pin.version_flavour.as_deref(), Some("debug"));
    }

    #[test]
    fn version_pin_merges_like_the_full_config() {
        // An omitted field must keep the base value, and a present one must win.
        // If the two merges differed, a profile would pin the version for the
        // engine but not for the self-upgrade check.
        let base_yaml = "version: v1.0.0\nversionFlavour: debug\n";
        let overlay_yaml = "version: v2.0.0\n";

        let mut full: ConfigYaml = serde_yaml::from_str(base_yaml).expect("full base");
        full.merge(serde_yaml::from_str(overlay_yaml).expect("full overlay"));
        let mut pin: VersionPin = serde_yaml::from_str(base_yaml).expect("pin base");
        pin.merge(serde_yaml::from_str(overlay_yaml).expect("pin overlay"));

        assert_eq!(pin.version, full.version);
        assert_eq!(pin.version_flavour, full.version_flavour);
        assert_eq!(pin.version.as_deref(), Some("v2.0.0"));
        assert_eq!(pin.version_flavour.as_deref(), Some("debug"));
    }

    #[test]
    fn version_pin_layered_load_ignores_unknown_fields() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join(".hephconfig"),
            "version: v1.2.3\nfromTheFuture: 1\n",
        )
        .expect("write base");

        let pin = load_version_pin(root, &[] as &[&str]).expect("load pin");
        assert_eq!(pin.version.as_deref(), Some("v1.2.3"));
        // The strict loader rejects the same tree and names the unknown key.
        // Checking the message makes sure that no other error passes the test.
        let err = load_with_profiles(root, &[] as &[&str]).expect_err("strict loader must reject");
        assert!(format!("{err:#}").contains("fromTheFuture"), "{err:#}");
    }

    #[test]
    fn version_pin_empty_config_is_default() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), b"").expect("write base");

        let pin = load_version_pin(root, &[] as &[&str]).expect("load pin");
        assert_eq!(pin, VersionPin::default());
    }

    #[test]
    fn version_pin_layers_profiles_like_the_full_config() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join(".hephconfig"),
            "version: v1.0.0\nversionFlavour: debug\nfromTheFuture: 1\n",
        )
        .expect("write base");
        // The profile changes the version and not the flavour. It also has its
        // own unknown key.
        std::fs::write(
            root.join("ci.hephconfig"),
            "version: v2.0.0\nalsoFromTheFuture: [1]\n",
        )
        .expect("write profile");

        let pin = load_version_pin(root, &["ci"]).expect("load pin");
        assert_eq!(pin.version.as_deref(), Some("v2.0.0"));
        assert_eq!(pin.version_flavour.as_deref(), Some("debug"));
    }

    #[test]
    fn version_pin_follows_the_legacy_base_and_its_profile_suffix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        // `.hephconfig2` wins over `.hephconfig`, and profiles follow the chosen
        // base. The pin loader must do the same as the full loader here.
        std::fs::write(root.join(".hephconfig"), "version: v1.0.0\n").expect("write canonical");
        std::fs::write(root.join(".hephconfig2"), "version: v2.0.0\nfuture: 1\n")
            .expect("write legacy");
        std::fs::write(root.join("a.hephconfig2"), "version: v3.0.0\n").expect("write profile");

        let pin = load_version_pin(root, &["a"]).expect("load pin");
        assert_eq!(pin.version.as_deref(), Some("v3.0.0"));
    }

    #[test]
    fn version_pin_still_reports_broken_yaml() {
        // The loader is lenient about *unknown fields*, not about a file that is
        // not YAML. If it read such a file as having no pin, the workspace would
        // stay on the wrong binary. The error must name the file.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "version: [unterminated\n").expect("write base");

        let err = load_version_pin(root, &[] as &[&str]).expect_err("must error");
        let msg = format!("{err:#}");
        assert!(msg.contains(".hephconfig"), "{msg}");
    }

    #[test]
    fn version_pin_missing_profile_errors() {
        // As in the full loader, a named profile that is missing is a hard error,
        // since nothing can tell which pin it would set.
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join(".hephconfig"), "version: v1.0.0\n").expect("write base");

        let err = load_version_pin(root, &["missing"]).expect_err("must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("missing.hephconfig"), "{msg}");
    }

    #[test]
    fn parses_plugin_identifier_variants() {
        let yaml = r#"
plugins:
  - builtin: buildfile
    options: { patterns: [BUILD] }
  - path: .heph3/plugin-go.json
  - url: https://example.com/plugin-go.json
    checksum: sha256:00
"#;
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(
            cfg.plugins[0].identifier,
            PluginIdentifier::Builtin("buildfile".into())
        );
        assert_eq!(
            cfg.plugins[1].identifier,
            PluginIdentifier::Path(".heph3/plugin-go.json".into())
        );
        assert_eq!(
            cfg.plugins[2].identifier,
            PluginIdentifier::Url("https://example.com/plugin-go.json".into())
        );
    }

    #[test]
    fn plugin_parses_url_checksum() {
        let yaml = "plugins:\n  - url: https://e/x.json\n    checksum: sha256:abc123\n";
        let cfg: ConfigYaml = serde_yaml::from_str(yaml).expect("parse");
        assert_eq!(cfg.plugins[0].checksum.as_deref(), Some("sha256:abc123"));
    }

    /// A `url:` entry without `checksum:` is refused; a `path:` entry needs none.
    #[test]
    fn url_manifest_needs_checksum() {
        let err = parse_strict(b"plugins:\n  - url: https://e/x.json\n")
            .expect_err("a url needs its checksum");
        assert!(err.to_string().contains("has no checksum"), "{err}");
        let cfg = parse_strict(b"plugins:\n  - path: x.json\n").expect("a path needs none");
        assert!(cfg.plugins[0].checksum.is_none());
    }

    /// The strict loads refuse a file with such an entry even if another layer
    /// gives the checksum. The lenient loads keep the entry. Both refuse any
    /// other error in the file, and the strict ones report it before the missing
    /// checksum.
    #[test]
    fn only_the_lenient_load_keeps_a_url_without_checksum() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bare = "plugins:\n  - url: https://e/x.json\n";
        let pinned = "plugins:\n  - url: https://e/x.json\n    checksum: sha256:00\n";
        let write = |file: &str, text: &str| {
            std::fs::write(dir.path().join(file), text).expect("write");
        };
        let strict = |profiles: &[&str]| {
            load_with_profiles(dir.path(), profiles).map_err(|e| format!("{e:#}"))
        };
        write("ci.hephconfig", pinned);
        write(CONFIG_FILE_NAME, bare);
        for profiles in [&[][..], &["ci"]] {
            let err = strict(profiles).expect_err("the base file has none");
            assert!(err.contains("https://e/x.json has no checksum"), "{err}");
            assert!(err.contains("parsing YAML config"), "{err}");
        }
        write(CONFIG_FILE_NAME, pinned);
        write("ci.hephconfig", bare);
        strict(&[]).expect("the profile is not in use");
        let err = strict(&["ci"]).expect_err("the profile has none");
        assert!(err.contains("loading config profile ci"), "{err}");

        let path = dir.path().join("ci.hephconfig");
        let kept = load_lenient(&path).expect("loads");
        assert_eq!(
            kept.plugins[0].url_without_checksum(),
            Some("https://e/x.json")
        );
        write("ci.hephconfig", &format!("{bare}bogus: 1\n"));
        for load in [load, load_lenient] {
            let err = format!("{:#}", load(&path).expect_err("broken"));
            assert!(err.contains("bogus") && !err.contains("checksum;"), "{err}");
        }
    }

    /// The message names `heph tool plugin add` and the `.sha256` file, and
    /// quotes the url redacted. `schema::tests::REJECTED` checks that the schema
    /// refuses the entry too.
    #[test]
    fn url_entry_without_checksum_message() {
        let err =
            parse_strict(b"plugins:\n  - url: https://u:s3cr3t@e.example/x.json?sig=s3cr3t\n")
                .expect_err("refused");
        assert_eq!(
            err.to_string(),
            "plugins entry https://e.example/x.json has no checksum; run heph \
             tool plugin add https://e.example/x.json, or copy the checksum from the \
             release's .sha256 file, or remove the entry"
        );
    }

    /// The user never names a plugin's host; the manifest does.
    #[test]
    fn hephconfig_refuses_host_key() {
        for entry in [
            "path: p.json\n    host: core.native",
            "builtin: exec\n    host: core.native",
            "url: https://e/x.json\n    checksum: sha256:00\n    host: core.native",
        ] {
            let err = serde_yaml::from_str::<ConfigYaml>(&format!("plugins:\n  - {entry}\n"))
                .expect_err("host is refused");
            assert!(
                err.to_string()
                    .contains("plugin `host` is not a .hephconfig key"),
                "{entry}: {err}"
            );
        }
    }

    /// `remote_cache_writes` is a boolean on a `path:` entry, refused on any
    /// other.
    #[test]
    fn remote_cache_writes_only_on_path() {
        let cfg: ConfigYaml = serde_yaml::from_str(
            "plugins:\n  - path: p.json\n    remote_cache_writes: true\n  - path: q.json\n",
        )
        .expect("parse");
        assert!(cfg.plugins[0].remote_cache_writes);
        assert!(!cfg.plugins[1].remote_cache_writes);
        for entry in [
            "url: https://e/x.json\n    checksum: sha256:00",
            "builtin: exec",
        ] {
            let err = serde_yaml::from_str::<ConfigYaml>(&format!(
                "plugins:\n  - {entry}\n    remote_cache_writes: true\n"
            ))
            .expect_err("meaningless off a path entry");
            assert!(
                err.to_string()
                    .contains("`remote_cache_writes` is only valid with a `path:` source"),
                "{entry}: {err}"
            );
        }
        let err = serde_yaml::from_str::<ConfigYaml>(
            "plugins:\n  - path: p.json\n    remote_cache_writes: yes please\n",
        )
        .expect_err("not a boolean");
        assert!(err.to_string().contains("must be a boolean"), "{err}");
    }

    #[test]
    fn plugin_rejects_checksum_without_url() {
        // checksum pins a downloaded manifest, so it is only valid with `url:`.
        let err = serde_yaml::from_str::<ConfigYaml>(
            "plugins:\n  - path: ./x.json\n    checksum: sha256:abc\n",
        )
        .expect_err("must reject");
        assert!(
            err.to_string().contains("only valid with a `url:`"),
            "{err}"
        );
    }

    #[test]
    fn plugin_rejects_multiple_source_keys() {
        let err = serde_yaml::from_str::<ConfigYaml>("plugins:\n  - builtin: go\n    path: /a\n")
            .expect_err("must reject");
        assert!(err.to_string().contains("exactly one"), "{err}");
    }

    #[test]
    fn plugin_rejects_missing_source() {
        let err = serde_yaml::from_str::<ConfigYaml>("plugins:\n  - options: { x: 1 }\n")
            .expect_err("must reject");
        assert!(err.to_string().contains("builtin/path/url"), "{err}");
    }

    #[test]
    fn plugin_rejects_unknown_field() {
        let err = serde_yaml::from_str::<ConfigYaml>("plugins:\n  - bogus: x\n")
            .expect_err("must reject");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    fn resources(yaml: &str) -> anyhow::Result<BTreeMap<String, hcore::capacity::PoolSpec>> {
        serde_yaml::from_str::<ConfigYaml>(yaml)?
            .resources
            .resolve()
    }

    fn capacity(
        r: &BTreeMap<String, hcore::capacity::PoolSpec>,
        pool: &str,
    ) -> Option<hcore::capacity::Capacity> {
        r.get(pool).and_then(|s| s.capacity)
    }

    /// Every shape `resources:` takes: the shorthand, `{unit, value}`, a unit
    /// alone (unbounded), and the refusals.
    #[test]
    fn resources_config_parse_table() {
        use hcore::capacity::Capacity::Amount;
        use hcore::capacity::Unit;
        const CPU: u64 = hcore::capacity::MICROS_PER_CPU;
        let ok: &[(&str, &str, Unit, Option<hcore::capacity::Capacity>)] = &[
            // 0 declares a pool whose capacity the run sets, for any pool.
            ("resources: {cpu: 0}", "cpu", Unit::Cpu, Some(Amount(0))),
            ("resources: {gpu: 0}", "gpu", Unit::Count, Some(Amount(0))),
            (
                "resources: {cpu: 8}",
                "cpu",
                Unit::Cpu,
                Some(Amount(8 * CPU)),
            ),
            (
                "resources: {cpu: 1.5}",
                "cpu",
                Unit::Cpu,
                Some(Amount(CPU * 3 / 2)),
            ),
            (
                "resources: {memory: 32G}",
                "memory",
                Unit::Bytes,
                Some(Amount(32 << 30)),
            ),
            (
                "resources: {memory: \"32G\"}",
                "memory",
                Unit::Bytes,
                Some(Amount(32 << 30)),
            ),
            (
                "resources: {memory: 4096}",
                "memory",
                Unit::Bytes,
                Some(Amount(4096)),
            ),
            ("resources: {gpu: 2}", "gpu", Unit::Count, Some(Amount(2))),
            // The full form, in any unit for a custom pool.
            (
                "resources: {gpu: {unit: count, value: 2}}",
                "gpu",
                Unit::Count,
                Some(Amount(2)),
            ),
            (
                "resources: {vram: {unit: bytes, value: 24G}}",
                "vram",
                Unit::Bytes,
                Some(Amount(24 << 30)),
            ),
            (
                "resources: {slots: {unit: cpu, value: 0.5}}",
                "slots",
                Unit::Cpu,
                Some(Amount(CPU / 2)),
            ),
            (
                "resources: {cpu: {unit: cpu, value: 4}}",
                "cpu",
                Unit::Cpu,
                Some(Amount(4 * CPU)),
            ),
            (
                "resources: {gpu: {value: 3}}",
                "gpu",
                Unit::Count,
                Some(Amount(3)),
            ),
            // No value: unbounded.
            ("resources: {gpu: {unit: count}}", "gpu", Unit::Count, None),
            (
                "resources: {vram: {unit: bytes}}",
                "vram",
                Unit::Bytes,
                None,
            ),
            ("resources: {gpu: {}}", "gpu", Unit::Count, None),
            // `sandbox` sized by the user, as a count or a percentage.
            (
                "resources: {sandbox: 8}",
                "sandbox",
                Unit::Count,
                Some(Amount(8)),
            ),
            (
                "resources: {sandbox: \"10%\"}",
                "sandbox",
                Unit::Count,
                Some(hcore::capacity::Capacity::Percent(10)),
            ),
            // 0 means that the run sets it, for `sandbox` as for `gpu`.
            (
                "resources: {sandbox: 0}",
                "sandbox",
                Unit::Count,
                Some(Amount(0)),
            ),
            (
                "resources: {sandbox: {value: 0}}",
                "sandbox",
                Unit::Count,
                Some(Amount(0)),
            ),
            // `[unit, value]`, which older configs may hold.
            (
                "resources: {gpu: [count, 2]}",
                "gpu",
                Unit::Count,
                Some(Amount(2)),
            ),
            ("resources: {gpu: []}", "gpu", Unit::Count, None),
            ("resources: {vram: [bytes]}", "vram", Unit::Bytes, None),
        ];
        for (yaml, pool, unit, want) in ok {
            let got = resources(yaml).unwrap_or_else(|e| panic!("{yaml}: {e:#}"));
            let spec = got
                .get(*pool)
                .unwrap_or_else(|| panic!("{yaml}: no {pool}"));
            assert_eq!((spec.unit, spec.capacity), (*unit, *want), "{yaml}");
        }
        assert!(resources("homeDir: .h\n").unwrap().is_empty());

        let err: &[(&str, &str)] = &[
            ("resources: {cpu: all}", "cpu"),
            ("resources: {cpu: -1}", "cpu"),
            ("resources: {gpu: -1}", "gpu"),
            ("resources: {gpu: 1.5}", "gpu"),
            ("resources: {cpu: true}", "cpu"),
            ("resources: {memory: \"4 G\"}", "memory"),
            ("resources: {cpu: 1, cpu: 2}", "twice"),
            ("resources:\n  cpu: 1\n  cpu: 2\n", "cpu"),
            ("resources: {Cpu: 1}", "pool name"),
            ("resources: {\"gpu \": 1}", "pool name"),
            ("resources: [cpu]", "map"),
            ("resources: {gpu: {unit: gpus, value: 1}}", "unknown unit"),
            ("resources: {gpu: {unit: count, value: 24G}}", "gpu"),
            ("resources: {gpu: {unit: count, valu: 1}}", "gpu"),
            ("resources: {cpu: {unit: count, value: 2}}", "builtin"),
            ("resources: {memory: {unit: cpu}}", "builtin"),
            // `sandbox` belongs to the engine. For a user pool of that name in
            // another unit, the error says to rename it.
            (
                "resources: {sandbox: {unit: bytes, value: 1G}}",
                "rename it",
            ),
            ("resources: {sandbox: {unit: cpu}}", "rename it"),
            ("resources: {gpu: [count, 2, 3]}", "an amount"),
            ("resources: {gpu: [gpus, 2]}", "unknown unit"),
            ("resources: {cpu: [count, 2]}", "builtin"),
        ];
        for (yaml, needle) in err {
            let e = resources(yaml).expect_err(yaml);
            assert!(format!("{e:#}").contains(needle), "{yaml}: {e:#}");
        }
    }

    #[test]
    fn resources_merge_per_pool_across_profiles() {
        use hcore::capacity::Capacity::Amount;
        use hcore::capacity::Unit;
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(
            root.join(".hephconfig"),
            "resources:\n  cpu: 8\n  memory: 24G\n  fpga: 2\n  slots: {unit: cpu, value: 2}\n",
        )
        .expect("write base");
        // A profile's shorthand value keeps the base's unit.
        std::fs::write(
            root.join("ci.hephconfig"),
            "resources:\n  cpu: 4\n  slots: 0.5\n",
        )
        .expect("write ci");

        let cfg = load_with_profiles(root, &["ci"]).expect("load");
        let r = cfg.resources.resolve().expect("resolve");
        assert_eq!(
            capacity(&r, "cpu"),
            Some(Amount(4 * hcore::capacity::MICROS_PER_CPU))
        );
        assert_eq!(capacity(&r, "memory"), Some(Amount(24 << 30)));
        assert_eq!(capacity(&r, "fpga"), Some(Amount(2)));
        let slots = r.get("slots").expect("slots");
        assert_eq!(slots.unit, Unit::Cpu);
        assert_eq!(slots.capacity, Some(Amount(500_000)));
    }

    /// A pool's unit is fixed by the first file that writes it, a default
    /// unit included: `slots: 2` is a `count` pool, as if written.
    #[test]
    fn resources_unit_cannot_change_across_profiles() {
        // (base, profile, refused)
        let rows: &[(&str, &str, bool)] = &[
            (
                "slots: {unit: cpu, value: 2}",
                "slots: {unit: count, value: 2}",
                true,
            ),
            ("slots: 2", "slots: {unit: bytes}", true),
            ("slots: {value: 2}", "slots: {unit: cpu, value: 1}", true),
            ("memory: 8G", "memory: {unit: bytes, value: 4G}", false),
            ("slots: 2", "slots: {unit: count, value: 3}", false),
            ("slots: {unit: bytes, value: 2G}", "slots: 4G", false),
        ];
        for (base, profile, refused) in rows {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path();
            std::fs::write(root.join(".hephconfig"), format!("resources:\n  {base}\n"))
                .expect("write base");
            std::fs::write(
                root.join("ci.hephconfig"),
                format!("resources:\n  {profile}\n"),
            )
            .expect("write ci");
            let got = load_with_profiles(root, &["ci"]);
            if *refused {
                let msg = format!("{:#}", got.expect_err(profile));
                assert!(msg.contains("cannot change"), "{base} + {profile}: {msg}");
            } else {
                let cfg = got.unwrap_or_else(|e| panic!("{base} + {profile}: {e:#}"));
                cfg.resources
                    .resolve()
                    .unwrap_or_else(|e| panic!("{base} + {profile}: {e:#}"));
            }
        }
    }

    /// Percentages in the config. The test of the same name in
    /// `src/commands/global.rs` covers the CLI; both go through
    /// `hcore::capacity`.
    #[test]
    fn percent_capacity_parse_table() {
        use hcore::capacity::Capacity::Percent;
        let r = resources("resources: {cpu: 50%, memory: 75%}").expect("parse");
        assert_eq!(capacity(&r, "cpu"), Some(Percent(50)));
        assert_eq!(capacity(&r, "memory"), Some(Percent(75)));
        assert_eq!(
            capacity(
                &resources("resources: {cpu: 150%}").expect("overcommit"),
                "cpu"
            ),
            Some(Percent(150))
        );
        for bad in [
            "resources: {cpu: 0%}",
            "resources: {cpu: -50%}",
            "resources: {cpu: \"50 %\"}",
            "resources: {cpu: \"%\"}",
            "resources: {cpu: 50%%}",
            "resources: {gpu: 50%}",
            "resources: {vram: {unit: bytes, value: 50%}}",
        ] {
            resources(bad).expect_err(bad);
        }
    }
}
