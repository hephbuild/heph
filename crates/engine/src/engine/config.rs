//! The engine's **resolved** runtime configuration.
//!
//! This is the counterpart to [`ConfigYaml`](crate::engine::config_yaml::ConfigYaml).
//! The YAML layer is all-optional and built up by layering profiles. This layer
//! applies every default exactly once, in [`ConfigYaml::resolve`]. Everything
//! downstream of [`resolve`](ConfigYaml::resolve) sees a fully-populated
//! [`Config`] and never handles defaults.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Context;

use crate::engine::HomeDir;
use crate::engine::RemoteCacheDef;
use crate::engine::config_yaml::config_file_name_at;
use crate::engine::config_yaml::{
    ConfigYaml, FuseConfig, LockBackendConfig, MemCacheConfig, ScratchConfig,
};
use crate::engine::result_lock::LockBackend;
use hexecrunner::machine::settings::MachineConfig;
use hexecrunner::machine::variables::CaVars;

/// Expand a configured scope, resolving `${git:branch}` against `root`.
///
/// Done here so nothing downstream knows about git: a scope reaches the store as
/// a plain string. A workspace that is not a git checkout gets an empty scope
/// (one shared lineage) rather than an error, because a cache policy must never
/// be the reason a build cannot start.
fn expand_scope(raw: &str, root: &Path) -> String {
    const GIT_BRANCH: &str = "${git:branch}";
    if !raw.contains(GIT_BRANCH) {
        return raw.to_string();
    }
    let branch = git_branch(root).unwrap_or_default();
    raw.replace(GIT_BRANCH, &branch)
}

/// The current branch name, or `None` outside a git checkout / on a detached
/// HEAD. It reads `.git/HEAD` directly rather than running `git`. This runs on
/// every engine construction, so a subprocess would cost too much, and `git` may
/// not be installed.
fn git_branch(root: &Path) -> Option<String> {
    let head = std::fs::read_to_string(root.join(".git").join("HEAD")).ok()?;
    // `ref: refs/heads/<branch>` on a branch. A bare sha when detached: nobody
    // means to share a lineage by sha, so it reads as no scope.
    let branch = head.trim().strip_prefix("ref: refs/heads/")?;
    (!branch.is_empty()).then(|| branch.to_string())
}

/// Make a scope safe to use as one path component.
///
/// Branch names often contain `/` (`feature/x`). A raw one would silently nest the
/// store an extra level, and two branches would collide when one is a prefix path
/// of the other. As for env vars, this keeps the unambiguous characters and
/// replaces the rest with `_`.
///
/// The result is also one part of a remote key. If this function returns another
/// name for a branch than before, that branch's scratch directories and snapshots
/// are unreachable.
pub fn sanitize_scope(scope: &str) -> String {
    /// The most bytes of a file's name, and of one part of a cache's key.
    const MAX: usize = 255;
    if scope.is_empty() {
        return "_".to_string();
    }
    // `..` leaves the slot's directory, and `.` is that directory.
    let not_a_name = matches!(scope, "." | "..");
    let mut name: String = scope
        .chars()
        .map(|c| match c {
            '.' if not_a_name => '_',
            c if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') => c,
            _ => '_',
        })
        .collect();
    // ASCII, so every index is a character's.
    if name.len() > MAX {
        let hash = format!("--{:016x}", xxhash_rust::xxh3::xxh3_64(scope.as_bytes()));
        name.truncate(MAX - hash.len());
        name.push_str(&hash);
    }
    name
}

/// `c` is `None` when the config file has no `scratch:` section, which is the
/// common case. It is resolved here too, so that both cases follow the same code.
fn resolve_scratch(c: Option<&ScratchConfig>, root: &Path) -> ScratchOptions {
    let defaults = ScratchOptions::default();
    ScratchOptions {
        scope: c
            .and_then(|c| c.scope.as_deref())
            .map(|s| expand_scope(s, root))
            .unwrap_or(defaults.scope),
        restore_scopes: c.map(|c| c.restore_scopes.clone()).unwrap_or_default(),
        seed_on_fork: c
            .and_then(|c| c.seed_on_fork)
            .unwrap_or(defaults.seed_on_fork),
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub root: PathBuf,
    /// Workspace state/cache directory, resolved once by [`HomeDir::resolve`].
    pub home_dir: HomeDir,
    /// Repo-root-relative directories from the config file's `fs.skip`, pruned by
    /// every plugin that walks the tree. See [`Engine::skip_dirs`].
    ///
    /// [`Engine::skip_dirs`]: crate::engine::Engine::skip_dirs
    pub fs_skip: Vec<String>,
    pub parallelism: Option<usize>,
    /// In-memory tier fronting the durable (SQLite) local cache.
    pub mem_cache: MemCacheOptions,
    /// Mem-only store for tmp/uncacheable revisions ([`LocalCacheTmp`]).
    /// Entries over `per_entry_bytes`, or that would push the store past
    /// `capacity_bytes`, spill to the durable cache.
    ///
    /// [`LocalCacheTmp`]: crate::engine::local_cache_tmp::LocalCacheTmp
    pub tmp_cache: MemCacheOptions,
    pub fuse: FuseConfig,
    /// Backend serializing the execute phase per addr. Defaults to `Fs`.
    pub lock_backend: LockBackend,
    /// Durable blobs strictly larger than this spill to plain files under
    /// `<home>/cache/blobs/` instead of being stored inline in the sqlite DB;
    /// manifests always stay in sqlite. Keeps the DB / WAL small and lets large
    /// artifacts stream from the filesystem. See [`DEFAULT_SPILL_THRESHOLD_BYTES`].
    pub spill_threshold_bytes: u64,
    /// Anonymous usage telemetry. Defaults to `true` (opt-out via config).
    pub telemetry_enabled: bool,
    /// Named remote (shared) caches from the config's `caches:` map. Empty
    /// disables the remote-cache layer entirely. See [`RemoteCacheSet`].
    ///
    /// [`RemoteCacheSet`]: crate::engine::RemoteCacheSet
    pub remote_caches: Vec<RemoteCacheDef>,
    /// Test-only: let an `http://` remote cache talk plaintext HTTP, as
    /// `HEPH_HTTP_ALLOW_HTTP=true` does in a real run. A test's local cache
    /// server sets it on its own engine instead of on the process.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub remote_cache_allow_http: bool,
    /// Which scratch lineage this run reads and writes. See [`ScratchOptions`].
    pub scratch: ScratchOptions,
    /// Whether this engine's requests act on providers' listed facts. Set by
    /// the front end (the CLI, from `HEPH_NO_LISTED_FACTS`); copied into every
    /// request. See [`ListedFactsTrust`].
    ///
    /// [`ListedFactsTrust`]: crate::engine::listed::ListedFactsTrust
    pub listed_facts_trust: crate::engine::listed::ListedFactsTrust,
    /// Leave a failed target's sandbox on disk until the target's next run,
    /// rather than removing it once the failure is recorded (the default).
    /// Set by the front end (`--keep-failed-sandboxes`). A kept sandbox is
    /// outside the `sandbox` pool's bound; a credential target's sandbox is
    /// removed whatever this says.
    pub keep_failed_sandboxes: bool,
    /// Resource pools as written, each with its unit and capacity: the config
    /// file's `resources:`, with the run's overrides (`--resource`, `-j`,
    /// `HEPH_RESOURCE_<NAME>`) laid over it by the front end. A builtin absent
    /// here, or declared with no value, takes the engine's default (`cpu` the
    /// parallelism, `memory` the host's); a custom pool with no value is
    /// unbounded; a percentage is of the default. Resolved in `Engine::new`.
    pub resources: BTreeMap<hplugin::provider::PoolName, hcore::capacity::PoolSpec>,
    /// The home whose `.heph` keeps per-user state: a signing-in credential
    /// source's sign-in states and their locks (`~/.heph/auth-state`). `None`
    /// reads `HOME` when a state is first needed; a test points it at its own
    /// directory.
    pub user_home: Option<PathBuf>,
    /// Where the engine finds the CAs added to this machine, which the commands
    /// of targets get. They reach no cache key. Off by default: the front end
    /// turns this on.
    pub machine: MachineConfig,
    /// The variables that name a file of CAs, for the commands that the engine
    /// starts itself. In a runner's environment, their files are the CAs that it
    /// trusts already. They reach no cache key.
    pub ca_vars: CaVars,
}

/// Resolved scratch-lineage policy. The config's `${git:branch}` is already
/// expanded here, so nothing downstream knows about git.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScratchOptions {
    /// Lineage this run writes to. Empty means one shared lineage.
    pub scope: String,
    /// Lineages to fall back to on read, in order. Never written to.
    pub restore_scopes: Vec<String>,
    /// Seed a new scope from its fallback rather than starting cold.
    pub seed_on_fork: bool,
}

impl Default for ScratchOptions {
    fn default() -> Self {
        Self {
            scope: String::new(),
            restore_scopes: Vec::new(),
            // On, because branch scoping without it makes every switch cold,
            // which is worse than not scoping at all.
            seed_on_fork: true,
        }
    }
}

/// Default spill threshold: 8 MiB. Above a few MB the filesystem has a higher
/// throughput than sqlite blob storage, and big blobs would make the single-file
/// DB and its WAL large. Below it, small indexed reads from sqlite and the mem
/// tier are faster. Tunable via `cache.spillThresholdBytes`.
pub const DEFAULT_SPILL_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;

impl Config {
    /// A config for the workspace at `root` with home `home_dir` and every other
    /// field at its default. There is no `Default`: a config without a resolved
    /// home is not one the engine can run on.
    pub fn new(root: PathBuf, home_dir: HomeDir) -> Self {
        Self {
            root,
            home_dir,
            fs_skip: Vec::new(),
            parallelism: None,
            mem_cache: MemCacheOptions::default(),
            tmp_cache: MemCacheOptions::default_tmp(),
            fuse: FuseConfig::default(),
            lock_backend: LockBackend::default(),
            spill_threshold_bytes: DEFAULT_SPILL_THRESHOLD_BYTES,
            telemetry_enabled: true,
            remote_caches: Vec::new(),
            #[cfg(any(test, feature = "test-support"))]
            remote_cache_allow_http: false,
            scratch: ScratchOptions::default(),
            listed_facts_trust: Default::default(),
            keep_failed_sandboxes: false,
            resources: BTreeMap::new(),
            user_home: None,
            machine: Default::default(),
            ca_vars: Default::default(),
        }
    }

    /// [`Config::new`] for a workspace rooted at `root` (a test's tempdir), with
    /// the default home under it.
    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn for_tests(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let home_dir = HomeDir::resolve(&root, None).expect("resolving a test home dir");
        let user_home = root.join(".heph").join("user-home");
        Self {
            user_home: Some(user_home),
            ..Self::new(root, home_dir)
        }
    }

    /// Whether `http://` caches may talk plaintext HTTP when the environment
    /// does not allow it. Only a test-built engine can say yes.
    pub(crate) fn remote_cache_allow_http(&self) -> bool {
        #[cfg(any(test, feature = "test-support"))]
        return self.remote_cache_allow_http;
        #[cfg(not(any(test, feature = "test-support")))]
        return false;
    }
}

/// Byte limits for one in-memory cache store. Used for both the local-cache mem
/// tier (`mem_cache`) and the tmp store (`tmp_cache`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MemCacheOptions {
    /// Per-entry size cap. For `mem_cache`, larger entries pass through
    /// uncached; for `tmp_cache`, larger entries spill to the durable cache.
    pub per_entry_bytes: usize,
    /// Total byte budget. For `mem_cache`, `0` disables the in-memory layer
    /// entirely; for `tmp_cache`, entries that would exceed it spill to durable.
    pub capacity_bytes: u64,
}

impl Default for MemCacheOptions {
    /// Defaults for the local-cache mem tier.
    fn default() -> Self {
        Self {
            per_entry_bytes: 16 * 1024,
            capacity_bytes: 64 * 1024 * 1024,
        }
    }
}

impl MemCacheOptions {
    /// Defaults for the tmp store: 1 MiB per entry, 64 MiB total budget.
    pub fn default_tmp() -> Self {
        Self {
            per_entry_bytes: 1024 * 1024,
            capacity_bytes: 64 * 1024 * 1024,
        }
    }
}

/// Resolve a [`ConfigYaml`] into the engine's runtime [`Config`].
///
/// [`ConfigYaml`] lives in the `config` crate, which does not depend on the
/// engine. This resolution produces engine-only types ([`Config`],
/// [`LockBackend`], [`RemoteCacheDef`]), so it is an extension trait on the engine
/// side rather than an inherent method. Bring it into scope to call
/// `cfg.resolve(..)`.
pub trait ConfigYamlExt {
    fn resolve(&self, root: &Path) -> anyhow::Result<Config>;
}

impl ConfigYamlExt for ConfigYaml {
    /// Resolve this optional, profile-layered YAML into the engine's runtime
    /// [`Config`], applying every default in one place. This is the single
    /// boundary between the all-optional config file and the fully-populated
    /// config the engine runs on.
    ///
    /// `providers`/`drivers` are intentionally *not* part of [`Config`] (they are
    /// applied to the engine registry separately, post-construction), so they
    /// stay on the [`ConfigYaml`].
    fn resolve(&self, root: &Path) -> anyhow::Result<Config> {
        let mem_cache_opts = |c: &MemCacheConfig| MemCacheOptions {
            per_entry_bytes: c.per_entry_bytes,
            capacity_bytes: c.capacity_bytes,
        };

        // Normalized here exactly as the home is. Walks prune the home by exact
        // path, and they join their paths onto this root. A relative root
        // (`HEPH_CWD=.`) or one spelled with `..` would never compare equal to
        // the home.
        let root = hconfig::normalize(root)
            .with_context(|| format!("normalizing workspace root {}", root.display()))?;
        let home_dir = HomeDir::resolve(&root, self.home_dir.as_deref()).with_context(|| {
            format!(
                "resolving homeDir from {}",
                root.join(config_file_name_at(&root)).display()
            )
        })?;
        let defaults = Config::new(root.clone(), home_dir.clone());
        let root = root.as_path();
        Ok(Config {
            root: root.to_path_buf(),
            home_dir,
            fs_skip: self.fs.as_ref().map(|f| f.skip.clone()).unwrap_or_default(),
            parallelism: None,
            mem_cache: self
                .mem_cache
                .as_ref()
                .map(mem_cache_opts)
                .unwrap_or(defaults.mem_cache),
            tmp_cache: self
                .tmp_cache
                .as_ref()
                .map(mem_cache_opts)
                .unwrap_or(defaults.tmp_cache),
            fuse: self.fuse.unwrap_or(defaults.fuse),
            scratch: resolve_scratch(self.scratch.as_ref(), root),
            // Not workspace policy: the CLI sets it per invocation.
            listed_facts_trust: defaults.listed_facts_trust,
            // A run's choice, like `--fail-fast`: the CLI sets it.
            keep_failed_sandboxes: defaults.keep_failed_sandboxes,
            // Not workspace policy: the user's own `HOME`.
            user_home: defaults.user_home,
            // The front end sets both: an option of a plugin has the names.
            machine: defaults.machine,
            ca_vars: defaults.ca_vars,
            lock_backend: self
                .lock
                .and_then(|l| l.backend)
                .map(|b| match b {
                    LockBackendConfig::Fs => LockBackend::Fs,
                    LockBackendConfig::Mem => LockBackend::Mem,
                })
                .unwrap_or(defaults.lock_backend),
            spill_threshold_bytes: self
                .cache
                .and_then(|c| c.spill_threshold_bytes)
                .unwrap_or(defaults.spill_threshold_bytes),
            telemetry_enabled: self.telemetry_enabled(),
            #[cfg(any(test, feature = "test-support"))]
            remote_cache_allow_http: defaults.remote_cache_allow_http,
            remote_caches: self
                .resolved_caches()?
                .into_iter()
                .map(|(name, c)| {
                    let credential = c
                        .credential
                        .as_deref()
                        .map(|raw| {
                            hmodel::htaddr::parse_addr(raw).with_context(|| {
                                format!("caches.{name}.credential {raw:?} is not a target address")
                            })
                        })
                        .transpose()?;
                    Ok(RemoteCacheDef {
                        name,
                        uri: c.uri,
                        read: c.read,
                        write: c.write,
                        concurrency: c.concurrency,
                        endpoint: c.endpoint,
                        region: c.region,
                        credential,
                    })
                })
                .collect::<anyhow::Result<_>>()?,
            resources: self
                .resources
                .resolve()
                .context("in the config file")?
                .into_iter()
                .map(|(name, spec)| {
                    let pool = hplugin::provider::PoolName::try_from(name.as_str())
                        .with_context(|| format!("resources.{name} in the config file"))?;
                    Ok((pool, spec))
                })
                .collect::<anyhow::Result<_>>()?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::DEFAULT_HOME_DIR;
    use crate::engine::result_lock::LockBackend;

    #[test]
    fn a_scope_without_the_placeholder_is_passed_through() {
        assert_eq!(expand_scope("main", Path::new("/nope")), "main");
        assert_eq!(expand_scope("", Path::new("/nope")), "");
    }

    /// A workspace that is not a git checkout must still build. A cache policy is
    /// never a reason a run cannot start, so an unresolvable branch reads as "no
    /// scope" (one shared lineage) rather than an error.
    #[test]
    fn git_branch_outside_a_checkout_expands_to_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        assert_eq!(expand_scope("${git:branch}", tmp.path()), "");
    }

    #[test]
    fn git_branch_reads_the_current_branch_from_head() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join(".git")).expect("mkdir");
        std::fs::write(
            tmp.path().join(".git").join("HEAD"),
            "ref: refs/heads/feature/x\n",
        )
        .expect("write");
        assert_eq!(expand_scope("${git:branch}", tmp.path()), "feature/x");
        // Composable, so a CI config can namespace a shared bucket.
        assert_eq!(expand_scope("ci-${git:branch}", tmp.path()), "ci-feature/x");
    }

    /// A detached HEAD is a sha, and nobody means to share a lineage by sha.
    #[test]
    fn a_detached_head_expands_to_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir_all(tmp.path().join(".git")).expect("mkdir");
        std::fs::write(
            tmp.path().join(".git").join("HEAD"),
            "9f1027fc595e9705ae0ec764cd6264b07e5271c0\n",
        )
        .expect("write");
        assert_eq!(expand_scope("${git:branch}", tmp.path()), "");
    }

    #[test]
    fn sanitize_scope_keeps_one_path_component() {
        assert_eq!(sanitize_scope("main"), "main");
        assert_eq!(sanitize_scope("feature/x"), "feature_x");
        assert_eq!(sanitize_scope("v1.2-rc_3"), "v1.2-rc_3");
        // The empty scope is the default and still needs a name of its own.
        assert_eq!(sanitize_scope(""), "_");
        // No traversal can come out of a branch name.
        assert_eq!(sanitize_scope("../../etc"), ".._.._etc");
    }

    /// If a branch gets another name than the one pinned here, an upgrade loses
    /// its scratch directories and remote snapshots.
    #[test]
    fn sanitize_scope_keeps_the_names_it_gave() {
        let longest = "b".repeat(255);
        for (scope, name) in [
            ("main", "main"),
            ("release/1.x", "release_1.x"),
            ("user@host=a,b", "user_host_a_b"),
            (".hidden", ".hidden"),
            ("..a", "..a"),
            ("...", "..."),
            ("a--0123456789abcdef", "a--0123456789abcdef"),
            ("fé/ü", "f___"),
            (&longest, &longest),
        ] {
            assert_eq!(sanitize_scope(scope), name);
        }
    }

    /// `..` as a path component is the slot's parent. Kept as is, it would put the
    /// lineage outside of its slot.
    #[test]
    fn sanitize_scope_never_names_a_directory_above() {
        for (scope, name) in [(".", "_"), ("..", "__")] {
            assert_eq!(sanitize_scope(scope), name);
        }
        let home = Path::new("/home");
        let slot = crate::engine::scratch_store::slot_dir(home, "slot");
        let lineage = crate::engine::scratch_store::lineage_dir(home, "slot", "..");
        assert_eq!(lineage, slot.join("__"));
    }

    /// No file system here takes a longer name, and no cache backend a longer
    /// part of a key.
    #[test]
    fn sanitize_scope_cuts_a_long_scope_and_keeps_it_apart() {
        let long = "é/".repeat(200);
        let names = [
            sanitize_scope(&long),
            // The same up to the cut, and the same once sanitized.
            sanitize_scope(&format!("{long}x")),
            sanitize_scope(&"é_".repeat(200)),
        ];
        for name in &names {
            assert_eq!(name.len(), 255, "{name}");
            assert!(name.starts_with("____"), "{name}");
        }
        assert_ne!(names[0], names[1]);
        assert_ne!(names[0], names[2]);
        // On disk and in a remote cache: another value is another lineage.
        let pinned = sanitize_scope(&"b".repeat(256));
        assert_eq!(pinned, format!("{}--3574c2b72deb8059", "b".repeat(237)));
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::create_dir(dir.path().join(&names[0])).expect("a name a file may have");
    }

    #[test]
    fn resolve_applies_defaults_for_empty_yaml() {
        // An empty config resolves to the engine defaults, with home_dir
        // root-joined to the default name.
        let yaml = ConfigYaml::default();
        let root = Path::new("/repo");
        let cfg = yaml.resolve(root).expect("resolve");

        let defaults = Config::for_tests(root);
        assert_eq!(cfg.root, root);
        assert_eq!(cfg.home_dir.as_path(), root.join(DEFAULT_HOME_DIR));
        assert_eq!(cfg.mem_cache, defaults.mem_cache);
        assert_eq!(cfg.tmp_cache, defaults.tmp_cache);
        assert_eq!(cfg.lock_backend, defaults.lock_backend);
        assert_eq!(cfg.spill_threshold_bytes, defaults.spill_threshold_bytes);
        assert!(cfg.telemetry_enabled);
        assert!(cfg.remote_caches.is_empty());
    }

    #[test]
    fn resolve_makes_a_relative_root_absolute() {
        // `HEPH_CWD=.` hands resolve a relative root; the home is absolute, and
        // the walks prune it by exact path against paths joined onto this root.
        let cfg = ConfigYaml::default()
            .resolve(Path::new("."))
            .expect("resolve");
        assert!(cfg.root.is_absolute(), "{}", cfg.root.display());
        assert_eq!(cfg.home_dir.as_path(), cfg.root.join(DEFAULT_HOME_DIR));
    }

    #[test]
    fn resolve_normalizes_the_root_like_the_home() {
        let yaml: ConfigYaml = serde_yaml::from_str("homeDir: state\n").expect("parse");
        let cfg = yaml.resolve(Path::new("/w/x/../ws")).expect("resolve");
        assert_eq!(cfg.root, Path::new("/w/ws"));
        assert_eq!(cfg.home_dir.as_path(), Path::new("/w/ws/state"));
        // What the walks' exact-path prune compares.
        assert_eq!(cfg.root.join("state"), cfg.home_dir.as_path());
    }

    #[test]
    fn resolve_refuses_a_root_home_and_names_the_config() {
        let yaml: ConfigYaml = serde_yaml::from_str("homeDir: .\n").expect("parse");
        let err = yaml
            .resolve(Path::new("/repo"))
            .expect_err("a home at the root must be refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("resolving homeDir from /repo/.hephconfig"),
            "{msg}"
        );
        assert!(msg.contains("workspace root or above it"), "{msg}");
    }

    #[test]
    fn resolve_overrides_present_fields() {
        let yaml: ConfigYaml = serde_yaml::from_str(
            "homeDir: .custom\nlock:\n  backend: mem\ntelemetry:\n  enabled: false\ncaches:\n  r:\n    uri: objstore://b/p\n    write: false\n",
        )
        .expect("parse");
        let cfg = yaml.resolve(Path::new("/repo")).expect("resolve");

        assert_eq!(cfg.home_dir.as_path(), Path::new("/repo/.custom"));
        assert_eq!(cfg.lock_backend, LockBackend::Mem);
        assert!(!cfg.telemetry_enabled);
        assert_eq!(cfg.remote_caches.len(), 1);
        let r = &cfg.remote_caches[0];
        assert_eq!(r.uri, "objstore://b/p");
        assert!(r.read);
        assert!(!r.write);
    }

    #[test]
    fn resolve_carries_cache_endpoint_and_region() {
        let yaml: ConfigYaml = serde_yaml::from_str(concat!(
            "caches:\n",
            "  r:\n",
            "    uri: objstore://b/p\n",
            "    endpoint: https://accountid.store.example\n",
            "    region: auto\n",
        ))
        .expect("parse");
        let cfg = yaml.resolve(Path::new("/repo")).expect("resolve");
        let r = &cfg.remote_caches[0];
        assert_eq!(
            r.endpoint.as_deref(),
            Some("https://accountid.store.example")
        );
        assert_eq!(r.region.as_deref(), Some("auto"));
    }

    #[test]
    fn resolve_errors_on_cache_missing_uri() {
        let yaml: ConfigYaml =
            serde_yaml::from_str("caches:\n  r:\n    write: false\n").expect("parse");
        let err = yaml.resolve(Path::new("/repo")).expect_err("must error");
        assert!(format!("{err:#}").contains("uri"), "{err}");
    }

    /// A config file with no `scratch:` section still resolves a usable lineage
    /// policy, through the same `resolve_scratch` as a config with one.
    #[test]
    fn an_absent_scratch_section_still_resolves_a_lineage_policy() {
        let bare = ConfigYaml::default()
            .resolve(Path::new("/repo"))
            .expect("resolve");
        assert_eq!(bare.scratch, ScratchOptions::default());

        let configured = ConfigYaml {
            scratch: Some(ScratchConfig {
                scope: Some("main".into()),
                restore_scopes: vec!["master".into()],
                seed_on_fork: Some(false),
            }),
            ..Default::default()
        }
        .resolve(Path::new("/repo"))
        .expect("resolve");
        assert_eq!(configured.scratch.scope, "main");
        assert_eq!(
            configured.scratch.restore_scopes,
            vec!["master".to_string()]
        );
        assert!(!configured.scratch.seed_on_fork);
    }
}
